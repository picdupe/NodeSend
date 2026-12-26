use super::{
    browser,
    peers::{Endpoint, PeerStore},
    protocol::{self, Request, Response},
    tls,
};
use crate::{
    error::{AppError, AppResult},
    service::AppService,
    transfer::TransferService,
};
use sha2::{Digest, Sha256};
use std::{
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::Semaphore,
};

pub struct Channel {
    pub reader: Box<dyn AsyncRead + Unpin + Send>,
    pub writer: Box<dyn AsyncWrite + Unpin + Send>,
    pub kind: &'static str,
    pub peer_id: String,
    pub link_speed_bps: Option<u64>,
    _endpoint: Option<quinn::Endpoint>,
    _connection: Option<quinn::Connection>,
}

/// Hash received payload bytes as the network reader fills the chunk buffer.
/// This overlaps SHA-256 work with socket reads instead of adding a serial
/// full-chunk hash pass after the payload has already arrived.
struct HashingReader<'a> {
    inner: &'a mut (dyn AsyncRead + Unpin + Send),
    hasher: &'a mut Sha256,
}

impl AsyncRead for HashingReader<'_> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let this = self.get_mut();
        let filled_before = buf.filled().len();
        let result = Pin::new(&mut *this.inner).poll_read(cx, buf);
        if matches!(&result, Poll::Ready(Ok(()))) {
            this.hasher.update(&buf.filled()[filled_before..]);
        }
        result
    }
}

impl Channel {
    pub fn quic_connection_stats(&self) -> Option<quinn::ConnectionStats> {
        self._connection.as_ref().map(quinn::Connection::stats)
    }

    pub async fn request(&mut self, r: &Request) -> AppResult<Response> {
        protocol::write_frame(&mut *self.writer, r).await?;
        let timeout = match r {
            Request::Commit { .. } | Request::RecoveryProbe { .. } => {
                crate::tuning::COMMIT_ACK_TIMEOUT
            }
            // 接收端按条处理清单，慢盘上可能远超默认 IO 超时。
            Request::Offer { .. }
            | Request::ManifestChunk { .. }
            | Request::ManifestDone { .. } => protocol::MANIFEST_TIMEOUT,
            _ => protocol::IO_TIMEOUT,
        };
        match protocol::read_frame_with_timeout(&mut *self.reader, timeout).await? {
            Response::Error { message } if matches!(r, Request::Hello { .. }) => {
                Ok(Response::Error { message })
            }
            Response::Error { message } => Err(AppError::Other(message)),
            response => Ok(response),
        }
    }
    pub async fn response(&mut self) -> AppResult<Response> {
        match protocol::read_frame(&mut *self.reader).await? {
            Response::Error { message } => Err(AppError::Other(message)),
            other => Ok(other),
        }
    }
    pub async fn chunk(&mut self, r: &Request, data: &[u8]) -> AppResult<Response> {
        self.write_chunk(r, data).await?;
        self.response().await
    }

    /// Write a chunk request and payload without waiting for its ordered response.
    /// Multiple calls may be pipelined on one bidirectional stream; responses are
    /// read later in request order.
    pub async fn write_chunk(&mut self, r: &Request, data: &[u8]) -> AppResult<()> {
        protocol::write_frame_with_payload(&mut *self.writer, r, data).await
    }

    /// 发送不需要逐文件往返确认的结束标记；后续同连接请求可作为处理屏障。
    pub async fn notify(&mut self, request: &Request) -> AppResult<()> {
        protocol::write_frame(&mut *self.writer, request).await
    }
}
pub struct Listeners {
    pub tcp: TcpListener,
    pub quic: quinn::Endpoint,
    pub tcp_port: u16,
    pub quic_port: u16,
}
fn bind_tcp(addr: SocketAddr) -> std::io::Result<TcpListener> {
    use socket2::{Domain, Protocol, Socket, Type};
    let tcp = Socket::new(
        if addr.is_ipv6() {
            Domain::IPV6
        } else {
            Domain::IPV4
        },
        Type::STREAM,
        Some(Protocol::TCP),
    )?;
    if addr.is_ipv6() {
        tcp.set_only_v6(false)?;
    }
    tcp.set_nonblocking(true)?;
    tcp.bind(&addr.into())?;
    tcp.listen(128)?;
    let std_tcp: std::net::TcpListener = tcp.into();
    TcpListener::from_std(std_tcp)
}

pub fn bind(app: &AppService, addr: SocketAddr) -> AppResult<Listeners> {
    {
        use socket2::{Domain, Protocol, Socket, Type};
        let tcp = bind_tcp(addr)?;
        let tcp_port = tcp.local_addr()?.port();
        let udp = Socket::new(
            if addr.is_ipv6() {
                Domain::IPV6
            } else {
                Domain::IPV4
            },
            Type::DGRAM,
            Some(Protocol::UDP),
        )?;
        if addr.is_ipv6() {
            udp.set_only_v6(false)?;
        }
        configure_quic_udp_buffers(&udp);
        udp.set_nonblocking(true)?;
        udp.bind(&SocketAddr::new(addr.ip(), 0).into())?;
        let (endpoint, quic_port) = make_quic_endpoint(app, udp.into())?;
        Ok(Listeners {
            tcp,
            quic: endpoint,
            tcp_port,
            quic_port,
        })
    }
}
fn make_quic_endpoint(
    app: &AppService,
    udp: std::net::UdpSocket,
) -> AppResult<(quinn::Endpoint, u16)> {
    let crypto =
        quinn::crypto::rustls::QuicServerConfig::try_from(tls::server(app)?).map_err(other)?;
    let mut config = quinn::ServerConfig::with_crypto(Arc::new(crypto));
    config.transport_config(quic_options());
    let endpoint = quinn::Endpoint::new(
        quinn::EndpointConfig::default(),
        Some(config),
        udp,
        Arc::new(quinn::TokioRuntime),
    )?;
    let port = endpoint.local_addr()?.port();
    Ok((endpoint, port))
}

fn configure_quic_udp_buffers(socket: &socket2::Socket) {
    let size = crate::tuning::QUIC_UDP_SOCKET_BUFFER_SIZE;
    if let Err(error) = socket.set_recv_buffer_size(size) {
        tracing::warn!(%error, requested_bytes = size, "Could not enlarge the QUIC UDP receive buffer");
    }
    if let Err(error) = socket.set_send_buffer_size(size) {
        tracing::warn!(%error, requested_bytes = size, "Could not enlarge the QUIC UDP send buffer");
    }
    match (socket.recv_buffer_size(), socket.send_buffer_size()) {
        (Ok(receive_bytes), Ok(send_bytes)) => tracing::info!(
            receive_bytes,
            send_bytes,
            "QUIC UDP socket buffers configured"
        ),
        (receive, send) => tracing::debug!(
            ?receive,
            ?send,
            "Could not inspect the QUIC UDP socket buffers"
        ),
    }
}

fn quic_options() -> Arc<quinn::TransportConfig> {
    let mut config = quinn::TransportConfig::default();
    config.keep_alive_interval(Some(crate::tuning::QUIC_KEEPALIVE));
    config.max_idle_timeout(Some(crate::tuning::QUIC_IDLE_TIMEOUT.try_into().unwrap()));
    config.max_concurrent_bidi_streams(8u32.into());
    config.max_concurrent_uni_streams(0u32.into());
    config.stream_receive_window(crate::tuning::QUIC_STREAM_RECEIVE_WINDOW.into());
    config.receive_window(crate::tuning::QUIC_CONNECTION_RECEIVE_WINDOW.into());
    config.send_window(crate::tuning::QUIC_SEND_WINDOW);
    Arc::new(config)
}
fn other(e: impl std::fmt::Display) -> AppError {
    AppError::Other(e.to_string())
}
pub(super) enum PresenceProbe {
    Online(tokio_rustls::client::TlsStream<TcpStream>),
    Refused,
    Busy,
    Unconfirmed,
}

pub(super) async fn probe_presence(
    app: &AppService,
    endpoint: &Endpoint,
    id: &str,
) -> PresenceProbe {
    let Ok(transfer) = endpoint.socket(false) else {
        return PresenceProbe::Unconfirmed;
    };
    let address = transfer;
    let stream = match TcpStream::connect(address).await {
        Ok(stream) => stream,
        Err(error) if error.kind() == std::io::ErrorKind::ConnectionRefused => {
            return PresenceProbe::Refused;
        }
        Err(_) => return PresenceProbe::Unconfirmed,
    };
    let Ok(config) = tls::client(app, Some(id.to_owned())) else {
        return PresenceProbe::Unconfirmed;
    };
    let connector = tokio_rustls::TlsConnector::from(Arc::new(config));
    let Ok(mut stream) = connector
        .connect(
            rustls::pki_types::ServerName::try_from("nodesend.local").unwrap(),
            stream,
        )
        .await
    else {
        return PresenceProbe::Unconfirmed;
    };
    match presence_heartbeat(&mut stream).await {
        PresenceHeartbeat::Ack => PresenceProbe::Online(stream),
        PresenceHeartbeat::Busy => PresenceProbe::Busy,
        PresenceHeartbeat::Failed => PresenceProbe::Unconfirmed,
    }
}

pub(super) enum PresenceHeartbeat {
    Ack,
    Busy,
    Failed,
}

pub(super) async fn presence_heartbeat(
    stream: &mut tokio_rustls::client::TlsStream<TcpStream>,
) -> PresenceHeartbeat {
    if protocol::write_frame(
        stream,
        &Request::Presence {
            version: protocol::VERSION,
        },
    )
    .await
    .is_err()
    {
        return PresenceHeartbeat::Failed;
    }
    match protocol::read_frame(stream).await {
        Ok(Response::Ack) => PresenceHeartbeat::Ack,
        Ok(Response::Error { message }) if message == "PRESENCE_BUSY" => PresenceHeartbeat::Busy,
        _ => PresenceHeartbeat::Failed,
    }
}

pub async fn connect(
    app: &AppService,
    endpoint: &Endpoint,
    expected: Option<&str>,
    prefer_tcp: bool,
    allow_public: bool,
) -> AppResult<Channel> {
    let address = endpoint.socket(false)?;
    if !allow_public && !is_local(address.ip()) {
        return Err(AppError::Forbidden(format!(
            "PUBLIC_PATH_CONFIRM_REQUIRED:{}",
            endpoint.address
        )));
    }
    let mut quic_error = None;
    if !prefer_tcp && endpoint.quic_port != 0 {
        match tokio::time::timeout(
            crate::tuning::QUIC_HANDSHAKE_TIMEOUT,
            connect_quic(app, endpoint, expected),
        )
        .await
        {
            Ok(Ok(channel)) => {
                tracing::info!(remote = %endpoint.address, quic = endpoint.quic_port, peer_id = %channel.peer_id, "Native QUIC connection established");
                return Ok(channel);
            }
            Ok(Err(err)) => {
                tracing::debug!(remote = %endpoint.address, quic = endpoint.quic_port, %err, "QUIC connection failed; falling back to TCP");
                quic_error = Some(err.to_string());
            }
            Err(_) => {
                tracing::debug!(remote = %endpoint.address, quic = endpoint.quic_port, "QUIC handshake timed out; falling back to TCP");
                quic_error = Some("QUIC handshake timed out".into());
            }
        }
    }
    let stream = match tokio::time::timeout(
        crate::tuning::TCP_CONNECT_TIMEOUT,
        TcpStream::connect(address),
    )
    .await
    {
        Ok(Ok(stream)) => stream,
        Ok(Err(err)) => {
            let reason = match err.kind() {
                std::io::ErrorKind::ConnectionRefused => {
                    "Could not connect to the device: it may be offline, NodeSend may not be running, or the port may be closed. Check the peer and try again.".to_string()
                }
                _ => format!("Network connection failed: {err}"),
            };
            tracing::warn!(%address, error = %reason, "TCP connection failed");
            return Err(other(reason));
        }
        Err(_) => {
            tracing::warn!(%address, "TCP connection timed out (peer is online but the port is not responding)");
            return Err(other(
                "Connection timed out; check whether the peer is online and reachable",
            ));
        }
    };
    stream.set_nodelay(true)?;
    tracing::debug!(%address, "TCP connected; starting TLS handshake");
    let connector =
        tokio_rustls::TlsConnector::from(Arc::new(tls::client(app, expected.map(str::to_owned))?));
    let secured = match tokio::time::timeout(
        crate::tuning::TLS_HANDSHAKE_TIMEOUT,
        connector.connect(
            rustls::pki_types::ServerName::try_from("nodesend.local").unwrap(),
            stream,
        ),
    )
    .await
    {
        Ok(Ok(secured)) => secured,
        Ok(Err(error)) => {
            let quic = quic_error.unwrap_or_else(|| "Not attempted".into());
            tracing::warn!(%address, %error, quic = %quic, "TLS handshake failed");
            return Err(other(format!("TCP TLS: {error}; QUIC: {quic}")));
        }
        Err(_) => {
            let quic = quic_error.unwrap_or_else(|| "Not attempted".into());
            tracing::warn!(%address, quic = %quic, "TLS handshake timed out: the port accepted the connection but did not complete the NodeSend handshake");
            return Err(other(format!(
                "TCP TLS handshake timed out: the peer accepted the connection but did not complete the NodeSend handshake. Common causes include NodeSend not running or being stuck on the peer, the port being occupied, or a firewall/security tool allowing the handshake but blocking data. QUIC: {quic}"
            )));
        }
    };
    let peer_id = tls::remember(app, secured.get_ref().1.peer_certificates().unwrap_or(&[]))?;
    tracing::info!(%address, peer_id = %peer_id, "Native TCP connection established");
    let link_speed_bps = crate::network::link_speed::transmit_bps(address);
    let (reader, writer) = tokio::io::split(secured);
    Ok(Channel {
        reader: Box::new(reader),
        writer: Box::new(writer),
        kind: "tcp",
        peer_id,
        link_speed_bps,
        _endpoint: None,
        _connection: None,
    })
}
async fn connect_quic(
    app: &AppService,
    remote: &Endpoint,
    expected: Option<&str>,
) -> AppResult<Channel> {
    let addr = remote.socket(true)?;
    let link_speed_bps = crate::network::link_speed::transmit_bps(addr);
    let local_addr = SocketAddr::new(
        if addr.is_ipv6() {
            IpAddr::V6(Ipv6Addr::UNSPECIFIED)
        } else {
            IpAddr::V4(Ipv4Addr::UNSPECIFIED)
        },
        0,
    );
    let socket = socket2::Socket::new(
        if local_addr.is_ipv6() {
            socket2::Domain::IPV6
        } else {
            socket2::Domain::IPV4
        },
        socket2::Type::DGRAM,
        Some(socket2::Protocol::UDP),
    )
    .map_err(other)?;
    if local_addr.is_ipv6() {
        socket.set_only_v6(false).map_err(other)?;
    }
    configure_quic_udp_buffers(&socket);
    socket.set_nonblocking(true).map_err(other)?;
    socket.bind(&local_addr.into()).map_err(other)?;
    let socket: std::net::UdpSocket = socket.into();
    let mut endpoint = quinn::Endpoint::new(
        quinn::EndpointConfig::default(),
        None,
        socket,
        Arc::new(quinn::TokioRuntime),
    )
    .map_err(other)?;
    let crypto = quinn::crypto::rustls::QuicClientConfig::try_from(tls::client(
        app,
        expected.map(str::to_owned),
    )?)
    .map_err(other)?;
    let mut config = quinn::ClientConfig::new(Arc::new(crypto));
    config.transport_config(quic_options());
    endpoint.set_default_client_config(config);
    let connection = endpoint
        .connect(addr, "nodesend.local")
        .map_err(other)?
        .await
        .map_err(other)?;
    let identity = connection
        .peer_identity()
        .ok_or_else(|| other("Peer certificate is missing"))?
        .downcast::<Vec<rustls::pki_types::CertificateDer<'static>>>()
        .map_err(|_| other("Peer certificate is invalid"))?;
    let peer_id = tls::remember(app, &identity)?;
    let (writer, reader) = connection.open_bi().await.map_err(other)?;
    Ok(Channel {
        reader: Box::new(reader),
        writer: Box::new(writer),
        kind: "quic",
        peer_id,
        link_speed_bps,
        _endpoint: Some(endpoint),
        _connection: Some(connection),
    })
}
pub async fn hello(
    channel: &mut Channel,
    app: &AppService,
) -> AppResult<(String, String, u16, u16)> {
    tracing::info!(
        transport = channel.kind,
        sent_protocol_version = protocol::VERSION,
        peer_id = %channel.peer_id,
        "Sending NodeSend HELLO"
    );
    let response = match channel
        .request(&Request::Hello {
            version: protocol::VERSION,
            node_id: app.identity.node_id.clone(),
            display_name: display_name(app),
            device_type: local_device_type().into(),
        })
        .await
    {
        Ok(response) => response,
        Err(error) => {
            tracing::warn!(
                transport = channel.kind,
                local_protocol_version = protocol::VERSION,
                peer_id = %channel.peer_id,
                error = %error,
                "NodeSend HELLO failed before a response was received; peer protocol version is unknown"
            );
            return Err(error);
        }
    };
    match response {
        Response::Hello {
            version,
            node_id,
            display_name,
            device_type,
            tcp_port,
            quic_port,
        } => {
            tracing::info!(
                transport = channel.kind,
                local_protocol_version = protocol::VERSION,
                peer_protocol_version = version,
                peer_id = %node_id,
                "Received NodeSend HELLO response"
            );
            if version != protocol::VERSION {
                tracing::warn!(
                    transport = channel.kind,
                    local_protocol_version = protocol::VERSION,
                    peer_protocol_version = version,
                    peer_id = %node_id,
                    "NodeSend protocol version mismatch"
                );
                return Err(AppError::Forbidden(format!(
                    "Protocol version mismatch: local {}, peer {}",
                    protocol::VERSION,
                    version
                )));
            }
            if node_id != channel.peer_id {
                tracing::warn!(
                    transport = channel.kind,
                    expected_peer_id = %channel.peer_id,
                    received_peer_id = %node_id,
                    "NodeSend HELLO identity mismatch"
                );
                return Err(AppError::Forbidden(
                    "Node identity does not match the TLS peer".into(),
                ));
            }
            Ok((display_name, device_type, tcp_port, quic_port))
        }
        Response::Error { message } => {
            tracing::warn!(
                transport = channel.kind,
                local_protocol_version = protocol::VERSION,
                peer_id = %channel.peer_id,
                peer_error = %message,
                "Received NodeSend HELLO error response; peer protocol version is unavailable"
            );
            Err(AppError::Other(message))
        }
        _ => Err(AppError::Forbidden(
            "Unexpected response to NodeSend HELLO".into(),
        )),
    }
}

fn local_device_type() -> &'static str {
    #[cfg(target_os = "android")]
    {
        "android"
    }
    #[cfg(target_os = "ios")]
    {
        "ios"
    }
    #[cfg(target_os = "windows")]
    {
        "windows"
    }
    #[cfg(target_os = "macos")]
    {
        "macos"
    }
    #[cfg(target_os = "linux")]
    {
        "linux"
    }
    #[cfg(not(any(
        target_os = "android",
        target_os = "ios",
        target_os = "windows",
        target_os = "macos",
        target_os = "linux"
    )))]
    {
        "unknown"
    }
}
#[cfg(target_os = "windows")]
fn windows_device_name() -> Option<String> {
    #[link(name = "kernel32")]
    extern "system" {
        fn GetComputerNameExW(kind: i32, buffer: *mut u16, size: *mut u32) -> i32;
    }
    let mut buffer = [0u16; 256];
    let mut size = buffer.len() as u32;
    let success = unsafe { GetComputerNameExW(1, buffer.as_mut_ptr(), &mut size) };
    if success == 0 || size as usize > buffer.len() {
        return None;
    }
    String::from_utf16(&buffer[..size as usize])
        .ok()
        .filter(|name| !name.trim().is_empty())
}

#[cfg(target_os = "linux")]
fn linux_device_name() -> Option<String> {
    // Desktop launchers need not export HOSTNAME. Read the kernel hostname.
    let name = std::fs::read_to_string("/proc/sys/kernel/hostname").ok()?;
    let name = name.trim();
    (!name.is_empty()).then(|| name.to_owned())
}

pub fn display_name(app: &AppService) -> String {
    app.get_setting("display_name")
        .ok()
        .flatten()
        .filter(|name| !name.trim().is_empty())
        .unwrap_or_else(|| {
            #[cfg(target_os = "windows")]
            if let Some(name) = windows_device_name() {
                return name;
            }
            #[cfg(target_os = "linux")]
            if let Some(name) = linux_device_name() {
                return name;
            }
            #[cfg(target_os = "android")]
            {
                return std::env::var("NODESEND_ANDROID_DEVICE_NAME")
                    .ok()
                    .filter(|name| !name.trim().is_empty())
                    .unwrap_or_else(|| "Android".into());
            }
            #[cfg(not(target_os = "android"))]
            std::env::var("COMPUTERNAME")
                .or_else(|_| std::env::var("HOSTNAME"))
                .unwrap_or_else(|_| "NodeSend".into())
        })
}
pub fn is_local(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v) => v.is_private() || v.is_loopback() || v.is_link_local(),
        IpAddr::V6(v) => {
            if let Some(v) = v.to_ipv4_mapped() {
                is_local(IpAddr::V4(v))
            } else {
                v.is_loopback()
                    || (v.segments()[0] & 0xfe00) == 0xfc00
                    || (v.segments()[0] & 0xffc0) == 0xfe80
            }
        }
    }
}
pub async fn serve(listeners: Listeners, transfers: Arc<TransferService>, peers: Arc<PeerStore>) {
    let acceptor = match tls::server(&transfers.app) {
        Ok(c) => tokio_rustls::TlsAcceptor::from(Arc::new(c)),
        Err(e) => {
            tracing::error!(%e,"TLS initialization failed");
            return;
        }
    };
    let slots = Arc::new(Semaphore::new(crate::tuning::MAX_SESSIONS));
    let handshakes = Arc::new(Semaphore::new(crate::tuning::MAX_SESSIONS));
    let presence = Arc::new(Semaphore::new(crate::tuning::MAX_SESSIONS));
    let mut children = tokio::task::JoinSet::new();
    let ports = (listeners.tcp_port, listeners.quic_port);
    loop {
        tokio::select! {
            _ = transfers.shutdown.cancelled() => break,
            Some(_) = children.join_next(), if !children.is_empty() => {}
            result = listeners.tcp.accept() => {
                let Ok((stream, remote)) = result else { break };
                match acquire_slot(&handshakes, SessionKind::Tcp, remote) {
                    Some(permit) => {
                        let state = SessionState {
                            acceptor: acceptor.clone(),
                            transfers: transfers.clone(),
                            peers: peers.clone(),
                            ports,
                        };
                        let transfer_slots = slots.clone();
                        let presence_slots = presence.clone();
                        children.spawn(async move {
                            serve_tcp_session(state, stream, remote, permit, transfer_slots, presence_slots).await;
                        });
                    }
                    None => drop(stream),
                }
            }
            Some(incoming) = listeners.quic.accept() => {
                let remote = incoming.remote_address();
                match acquire_slot(&slots, SessionKind::Quic, remote) {
                    Some(permit) => {
                        let state = SessionState {
                            acceptor: acceptor.clone(),
                            transfers: transfers.clone(),
                            peers: peers.clone(),
                            ports,
                        };
                        children.spawn(async move {
                            let _permit = permit;
                            serve_quic_session(state, incoming, remote).await;
                        });
                    }
                    None => incoming.refuse(),
                }
            }
        }
    }
    children.abort_all();
    while children.join_next().await.is_some() {}
    listeners.quic.close(0u32.into(), b"shutdown");
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SessionKind {
    Tcp,
    Quic,
}

impl SessionKind {
    fn label(self) -> &'static str {
        match self {
            SessionKind::Tcp => "TCP",
            SessionKind::Quic => "QUIC",
        }
    }
}

/// 每个新会话所需的共享句柄。避免在 `select!` 分支里逐个 `clone()` 造成噪声。
struct SessionState {
    acceptor: tokio_rustls::TlsAcceptor,
    transfers: Arc<TransferService>,
    peers: Arc<PeerStore>,
    ports: (u16, u16),
}

/// 取一个会话许可。达到上限时记录日志并拒绝（静默丢弃会让对端只看到
/// "连不上、需要重启本机"，必须留下可诊断的日志）。
fn acquire_slot(
    slots: &Arc<Semaphore>,
    kind: SessionKind,
    remote: SocketAddr,
) -> Option<tokio::sync::OwnedSemaphorePermit> {
    match slots.clone().try_acquire_owned() {
        Ok(permit) => Some(permit),
        Err(_) => {
            tracing::warn!(
                %remote,
                permits = slots.available_permits(),
                "Connection limit reached; rejecting new {} session",
                kind.label()
            );
            None
        }
    }
}

/// 完成对端证书登记（写库）并给出对端 Node ID。
///
/// 身份登记是同步数据库写入：任何长期占用数据库锁的线程都会让这里无限等待，
/// 进而让对端卡在"连接检测"、并且一直占着一个连接许可。因此放到阻塞线程池
/// 并加超时——宁可放弃这次会话，也不把自身拖死。
async fn register_identity(
    transfers: &Arc<TransferService>,
    certificates: Vec<rustls::pki_types::CertificateDer<'static>>,
    remote: SocketAddr,
    kind: SessionKind,
) -> Option<String> {
    let app = transfers.app.clone();
    let remembered = tokio::time::timeout(
        crate::tuning::IDENTITY_RECORD_TIMEOUT,
        tokio::task::spawn_blocking(move || tls::remember(&app, &certificates)),
    )
    .await;
    match remembered {
        Ok(Ok(Ok(peer_id))) => Some(peer_id),
        Ok(Ok(Err(error))) => {
            tracing::warn!(%remote, %error, "{} session identity registration failed", kind.label());
            None
        }
        Ok(Err(error)) => {
            tracing::warn!(%remote, %error, "{} session identity registration task panicked", kind.label());
            None
        }
        Err(_) => {
            tracing::warn!(
                %remote,
                "{} session identity registration timed out (the database lock may be held); abandoning this session",
                kind.label()
            );
            None
        }
    }
}

async fn serve_tcp_session(
    state: SessionState,
    stream: TcpStream,
    remote: SocketAddr,
    handshake: tokio::sync::OwnedSemaphorePermit,
    transfer_slots: Arc<Semaphore>,
    presence_slots: Arc<Semaphore>,
) {
    let Ok(Ok(mut stream)) =
        tokio::time::timeout(crate::tuning::ACCEPT_TIMEOUT, state.acceptor.accept(stream)).await
    else {
        return;
    };
    let Ok(mut first) = protocol::read_frame::<_, Request>(&mut stream).await else {
        return;
    };
    drop(handshake);
    if matches!(first, Request::Presence { .. }) {
        let Ok(_permit) = presence_slots.try_acquire_owned() else {
            let _ = protocol::write_frame(
                &mut stream,
                &Response::Error {
                    message: "PRESENCE_BUSY".into(),
                },
            )
            .await;
            return;
        };
        let Some(id) = stream
            .get_ref()
            .1
            .peer_certificates()
            .and_then(|certs| certs.first())
            .and_then(|cert| tls::certificate_node_id(cert.as_ref()).ok())
        else {
            return;
        };
        let Some(lease) = state.peers.claim_presence(&id, true) else {
            let _ = protocol::write_frame(
                &mut stream,
                &Response::Error {
                    message: "PRESENCE_BUSY".into(),
                },
            )
            .await;
            return;
        };
        loop {
            if !matches!(first, Request::Presence { version } if version == protocol::VERSION) {
                return;
            }
            let busy = state.transfers.has_presence_blocking_tasks();
            let response = if busy {
                Response::Error {
                    message: "PRESENCE_BUSY".into(),
                }
            } else {
                Response::Ack
            };
            if protocol::write_frame(&mut stream, &response).await.is_err() || busy {
                return;
            }
            let next = tokio::select! {
                next = protocol::read_frame(&mut stream) => next,
                _ = lease.token.cancelled() => return,
                _ = async {
                    let mut tick = tokio::time::interval(std::time::Duration::from_secs(1));
                    loop {
                        tick.tick().await;
                        if state.transfers.has_presence_blocking_tasks() {
                            break;
                        }
                    }
                } => {
                    let _ = protocol::write_frame(&mut stream, &Response::Error {
                        message: "PRESENCE_BUSY".into(),
                    }).await;
                    return;
                }
            };
            let Ok(next) = next else {
                return;
            };
            first = next;
        }
    }
    let Some(_permit) = acquire_slot(&transfer_slots, SessionKind::Tcp, remote) else {
        return;
    };
    let certificates = stream
        .get_ref()
        .1
        .peer_certificates()
        .unwrap_or(&[])
        .to_vec();
    let Some(peer_id) =
        register_identity(&state.transfers, certificates, remote, SessionKind::Tcp).await
    else {
        return;
    };
    let (reader, writer) = tokio::io::split(stream);
    let mut channel = Channel {
        reader: Box::new(reader),
        writer: Box::new(writer),
        peer_id,
        kind: "tcp",
        link_speed_bps: None,
        _endpoint: None,
        _connection: None,
    };
    finish_session(
        &mut channel,
        state.transfers.clone(),
        state.peers.clone(),
        remote,
        state.ports.0,
        state.ports.1,
        Some(first),
    )
    .await;
}

async fn serve_quic_session(state: SessionState, incoming: quinn::Incoming, remote: SocketAddr) {
    let Ok(Ok(connection)) = tokio::time::timeout(crate::tuning::ACCEPT_TIMEOUT, incoming).await
    else {
        return;
    };
    let Some(identity) = connection.peer_identity().and_then(|value| {
        value
            .downcast::<Vec<rustls::pki_types::CertificateDer<'static>>>()
            .ok()
    }) else {
        return;
    };
    let Some(peer_id) =
        register_identity(&state.transfers, *identity, remote, SessionKind::Quic).await
    else {
        return;
    };
    let Ok(Ok((writer, reader))) =
        tokio::time::timeout(crate::tuning::ACCEPT_TIMEOUT, connection.accept_bi()).await
    else {
        return;
    };
    let mut channel = Channel {
        reader: Box::new(reader),
        writer: Box::new(writer),
        peer_id,
        kind: "quic",
        link_speed_bps: None,
        _endpoint: None,
        _connection: Some(connection),
    };
    finish_session(
        &mut channel,
        state.transfers.clone(),
        state.peers.clone(),
        remote,
        state.ports.0,
        state.ports.1,
        None,
    )
    .await;
}
async fn finish_session(
    channel: &mut Channel,
    transfers: std::sync::Arc<TransferService>,
    peers: std::sync::Arc<PeerStore>,
    remote: SocketAddr,
    tcp_port: u16,
    quic_port: u16,
    first: Option<Request>,
) {
    if let Err(error) = session(
        channel, transfers, peers, remote, tcp_port, quic_port, first,
    )
    .await
    {
        tracing::debug!(peer_id = %channel.peer_id, transport = channel.kind, %remote, %error, "Native session ended");
    }
    let _ = tokio::time::timeout(
        crate::tuning::SHUTDOWN_FLUSH_TIMEOUT,
        channel.writer.shutdown(),
    )
    .await;
}

async fn session(
    channel: &mut Channel,
    transfers: std::sync::Arc<TransferService>,
    peers: std::sync::Arc<PeerStore>,
    remote: SocketAddr,
    tcp_port: u16,
    quic_port: u16,
    first: Option<Request>,
) -> AppResult<()> {
    let request: Request = if let Some(first) = first {
        first
    } else {
        protocol::read_frame(&mut *channel.reader)
        .await
        .map_err(|error| {
            tracing::warn!(
                peer_id = %channel.peer_id,
                transport = channel.kind,
                %error,
                "Transport channel established, but failed to read the first NodeSend HELLO request"
            );
            error
        })?
    };
    let (peer_name, peer_device_type) = match request {
        Request::Hello {
            version,
            node_id,
            display_name,
            device_type,
        } if version == protocol::VERSION
            && node_id == channel.peer_id
            && display_name.len() <= 128 =>
        {
            (display_name, device_type)
        }
        _ => return Err(AppError::Forbidden("Invalid HELLO".into())),
    };
    protocol::write_frame(
        &mut *channel.writer,
        &Response::Hello {
            version: protocol::VERSION,
            node_id: transfers.app.identity.node_id.clone(),
            display_name: display_name(&transfers.app),
            device_type: local_device_type().into(),
            tcp_port,
            quic_port,
        },
    )
    .await?;
    let mut persistent = false;
    loop {
        let request: Request = tokio::select! {
            _ = transfers.shutdown.cancelled() => return Ok(()),
            request = async {
                if persistent {
                    protocol::read_event(&mut *channel.reader).await
                } else {
                    protocol::read_frame(&mut *channel.reader).await
                }
            } => match request {
                Ok(request) => request,
                Err(error) if matches!(&error, AppError::Io(io) if io.kind() == std::io::ErrorKind::UnexpectedEof) => return Ok(()),
                Err(error) => return Err(error),
            },
        };
        persistent |= matches!(
            &request,
            Request::Offer { .. }
                | Request::Poll { .. }
                | Request::WatchTask { .. }
                | Request::Chunk { .. }
                | Request::ManifestChunk { .. }
                | Request::FileEnd { .. }
        );
        // 清单路径帧只在调试级记录，避免大量小文件产生逐条日志写入；提交与摘要帧保留常规日志。
        match &request {
            Request::ManifestChunk { first, entries, .. } => {
                tracing::debug!(
                    peer = %channel.peer_id,
                    transport = channel.kind,
                    first,
                    entries = entries.len(),
                    "Received manifest chunk"
                );
            }
            Request::ManifestDone {
                file_count,
                total_size,
                ..
            } => {
                tracing::info!(
                    peer = %channel.peer_id,
                    transport = channel.kind,
                    file_count,
                    total_size,
                    "Received manifest end frame"
                );
            }
            Request::Offer { .. } => {
                tracing::info!(peer = %channel.peer_id, transport = channel.kind, "Received manifest summary (Offer)");
            }
            Request::Commit { .. } => {
                tracing::info!(peer = %channel.peer_id, transport = channel.kind, "Received commit request");
            }
            _ => {}
        }
        match &request {
            Request::WatchTask {
                id,
                revision: last_revision,
            } => {
                let id = transfers.task_id_for_peer_wire(&channel.peer_id, id)?;
                protocol::write_frame(&mut *channel.writer, &Response::Ack).await?;
                return super::state::serve(channel, transfers, peers, &id, *last_revision).await;
            }
            Request::RegisterPeer {
                tcp_port,
                quic_port,
            } => {
                if *tcp_port == 0 || channel.peer_id == transfers.app.identity.node_id {
                    return Err(AppError::BadRequest("Invalid peer registration".into()));
                }
                let registered = peers.upsert(
                    channel.peer_id.clone(),
                    peer_name.clone(),
                    vec![Endpoint {
                        address: super::endpoint_address(remote),
                        tcp_port: *tcp_port,
                        quic_port: *quic_port,
                        source: "peer-registration".into(),
                        last_seen: chrono::Utc::now().timestamp(),
                        error: None,
                        presence_offline_since: None,
                        presence_probe_at: None,
                        presence_online: false,
                        presence_verified: false,
                        presence_revision: 0,
                        mdns_seen: None,
                    }],
                    true,
                );
                let response = match registered {
                    Ok(()) => Response::Ack,
                    Err(error) => Response::Error {
                        message: error.to_string(),
                    },
                };
                protocol::write_frame(&mut *channel.writer, &response).await?;
                continue;
            }
            Request::Addresses => {
                let addresses = if_addrs::get_if_addrs()?
                    .into_iter()
                    .filter(|i| !i.is_loopback() && !i.ip().is_unspecified())
                    .map(|i| i.ip().to_string())
                    .collect::<std::collections::BTreeSet<_>>()
                    .into_iter()
                    .collect();
                protocol::write_frame(
                    &mut *channel.writer,
                    &Response::Addresses {
                        addresses,
                        tcp_port,
                        quic_port,
                    },
                )
                .await?;
                continue;
            }
            Request::Browse {
                share_id,
                path,
                token,
            } => {
                let response = browser::browse(
                    &transfers.app,
                    &channel.peer_id,
                    share_id.clone(),
                    path.clone(),
                    token.clone(),
                )
                .unwrap_or_else(|e| Response::Error {
                    message: e.to_string(),
                });
                protocol::write_frame(&mut *channel.writer, &response).await?;
                continue;
            }
            Request::Fetch {
                share_id,
                path,
                token,
                offset,
            } => {
                match browser::fetch(
                    &transfers.app,
                    &channel.peer_id,
                    share_id,
                    path,
                    token.clone(),
                    *offset,
                )
                .await
                {
                    Ok((mut file, length)) => {
                        protocol::write_frame(&mut *channel.writer, &Response::File { length })
                            .await?;
                        let copied = tokio::io::copy(&mut file, &mut *channel.writer).await?;
                        if copied != length {
                            return Err(AppError::Other(
                                "Source file changed while being read".into(),
                            ));
                        }
                        channel.writer.flush().await?;
                    }
                    Err(e) => {
                        protocol::write_frame(
                            &mut *channel.writer,
                            &Response::Error {
                                message: e.to_string(),
                            },
                        )
                        .await?
                    }
                }
                continue;
            }
            Request::Put {
                share_id,
                path,
                length,
                token,
            } => {
                match browser::put_target(
                    &transfers.app,
                    &channel.peer_id,
                    share_id,
                    path,
                    token.clone(),
                )
                .await
                {
                    Ok((mut file, target)) => {
                        protocol::write_frame(&mut *channel.writer, &Response::Ready).await?;
                        let copied =
                            tokio::io::copy(&mut (&mut *channel.reader).take(*length), &mut file)
                                .await;
                        match copied {
                            Ok(n) if n == *length => {
                                file.flush().await?;
                                protocol::write_frame(&mut *channel.writer, &Response::Ack).await?;
                            }
                            _ => {
                                drop(file);
                                let _ = tokio::fs::remove_file(target).await;
                                return Err(AppError::Other(
                                    "NodeSend upload was interrupted".into(),
                                ));
                            }
                        }
                    }
                    Err(e) => {
                        protocol::write_frame(
                            &mut *channel.writer,
                            &Response::Error {
                                message: e.to_string(),
                            },
                        )
                        .await?
                    }
                }
                continue;
            }
            _ => {}
        }
        let request_label = request_label(&request);
        let no_response = matches!(&request, Request::FileEnd { .. });
        let restart_send = matches!(&request, Request::TaskState { status, .. } if status == "resumed" || status == "accepted")
            || matches!(&request, Request::ResumeTask { .. });
        let request_id = match &request {
            Request::TaskState { id, .. } | Request::ResumeTask { id, .. } => {
                transfers.task_id_for_peer_wire(&channel.peer_id, id).ok()
            }
            _ => None,
        };
        let result = match request {
            Request::Chunk {
                id,
                index,
                file,
                offset,
                length,
                sha256,
            } => {
                if length as u64 > crate::transfer::CHUNK_SIZE {
                    return Err(AppError::BadRequest("Chunk is too large".into()));
                }
                let mut data = vec![0; length];
                let task_id = crate::transfer::model::incoming_id(&channel.peer_id, &id);
                let verify_hash = transfers.verify_hash_of(&task_id).unwrap_or(false);
                let computed_hash = if verify_hash {
                    let mut hasher = Sha256::new();
                    {
                        let mut reader = HashingReader {
                            inner: &mut *channel.reader,
                            hasher: &mut hasher,
                        };
                        tokio::time::timeout(protocol::IO_TIMEOUT, reader.read_exact(&mut data))
                            .await
                            .map_err(|_| other("Chunk read timed out"))??;
                    }
                    Some(format!("{:x}", hasher.finalize()))
                } else {
                    tokio::time::timeout(
                        protocol::IO_TIMEOUT,
                        channel.reader.read_exact(&mut data),
                    )
                    .await
                    .map_err(|_| other("Chunk read timed out"))??;
                    None
                };
                transfers
                    .receive_chunk(
                        &task_id,
                        index,
                        file,
                        offset,
                        data,
                        sha256,
                        computed_hash,
                        channel.kind,
                    )
                    .await
            }
            Request::ResumeTask { id, revision } => {
                let task_id = transfers.task_id_for_peer_wire(&channel.peer_id, &id)?;
                let task = transfers.record(&task_id)?;
                if task.direction != "send" {
                    return Err(AppError::Conflict("Task is not a send task".into()));
                }
                if task.status == "offline" {
                    return Err(AppError::Conflict(
                        "The peer is offline; the task cannot be resumed yet".into(),
                    ));
                }
                if revision < task.remote_state_revision {
                    return Err(AppError::Conflict(
                        "Received a stale task state revision".into(),
                    ));
                }
                transfers.action(&task_id, "resume").await?;
                Ok(Response::Ack)
            }
            other => {
                transfers
                    .control(
                        &channel.peer_id,
                        &peer_name,
                        &peer_device_type,
                        other,
                        channel.kind,
                    )
                    .await
            }
        };
        if no_response {
            if let Err(error) = result {
                tracing::warn!(
                    peer = %channel.peer_id,
                    transport = channel.kind,
                    %error,
                    "File-end notification failed; the final commit will request repair if needed"
                );
            }
            continue;
        }
        let response = match result {
            Ok(r) => r,
            Err(e) => {
                // 接收端必须记录"收到了什么请求、为什么失败"：否则对端只看到
                // 静默等待（清单分片不回执），无法区分"没收到"和"处理失败"。
                tracing::warn!(
                    peer = %channel.peer_id,
                    transport = channel.kind,
                    request = request_label,
                    %e,
                    "Session request failed; an error frame was returned"
                );
                Response::Error {
                    message: e.to_string(),
                }
            }
        };
        protocol::write_frame(&mut *channel.writer, &response).await?;
        if restart_send {
            if let Some(id) = request_id {
                let service = transfers.clone();
                let peer_store = peers.clone();
                tokio::spawn(async move {
                    while service.is_active(&id) {
                        tokio::select! {
                            _ = service.shutdown.cancelled() => return,
                            _ = tokio::time::sleep(std::time::Duration::from_millis(100)) => {}
                        }
                    }
                    if service
                        .record(&id)
                        .is_ok_and(|task| task.direction == "send" && task.status == "queued")
                    {
                        service.start_task(peer_store, id);
                    }
                });
            }
        }
    }
}

/// 请求类型简称：用于日志（`Request` 的 Debug 对清单分片会打印上千条条目）。
fn request_label(request: &Request) -> &'static str {
    match request {
        Request::FileEnd { .. } => "FileEnd",
        Request::RecoveryProbe { .. } => "RecoveryProbe",
        Request::RecoveryAck { .. } => "RecoveryAck",
        Request::SourceIssue { .. } => "SourceIssue",
        Request::SkipFile { .. } => "SkipFile",
        Request::Addresses => "Addresses",
        Request::Presence { .. } => "Presence",
        Request::RegisterPeer { .. } => "RegisterPeer",
        Request::Hello { .. } => "Hello",
        Request::Offer { .. } => "Offer",
        Request::Reconnect { .. } => "Reconnect",
        Request::ResumeTask { .. } => "ResumeTask",
        Request::ManifestChunk { .. } => "ManifestChunk",
        Request::ManifestDone { .. } => "ManifestDone",
        Request::Poll { .. } => "Poll",
        Request::WatchTask { .. } => "WatchTask",
        Request::Chunk { .. } => "Chunk",
        Request::Commit { .. } => "Commit",
        Request::Pause { .. } => "Pause",
        Request::Resume { .. } => "Resume",
        Request::TaskState { .. } => "TaskState",
        Request::Browse { .. } => "Browse",
        Request::Fetch { .. } => "Fetch",
        Request::Put { .. } => "Put",
    }
}

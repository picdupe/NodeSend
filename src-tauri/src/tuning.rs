//! 文件功能：传输与网络调参集中处。
//!
//! - 所有超时、批量、容量阈值都在这里命名并写明理由，避免散落在各模块的
//!   魔术数字（同一语义在不同文件里写出不同数值是历史 bug 的来源之一）；
//! - 只放"跨模块共享或需要解释"的值；纯局部常量仍留在各自模块内。

use std::time::Duration;

// --- 协议帧与应答 ---

/// 单个协议帧的读写超时（普通请求：Hello/Poll/Chunk 等）。
pub(crate) const FRAME_IO_TIMEOUT: Duration = Duration::from_secs(20);
/// 清单类请求（Offer/ManifestChunk/ManifestDone）的应答超时：接收端逐条落库，
/// 大清单 + 慢盘可能耗时很久，因此远大于普通帧。
pub(crate) const MANIFEST_ACK_TIMEOUT: Duration = Duration::from_secs(300);
/// Commit 应答超时：接收端可能要把几十万个文件从缓存盘搬到目标盘。
pub(crate) const COMMIT_ACK_TIMEOUT: Duration = Duration::from_secs(1800);
/// 单个帧的最大长度（含清单分片）。超过即认为报文非法。
pub(crate) const MAX_FRAME: usize = 8 * 1024 * 1024;

// --- 连接建立 ---

/// TCP 建连超时。
pub(crate) const TCP_CONNECT_TIMEOUT: Duration = Duration::from_secs(4);
/// TLS 握手超时（TCP 通道）。
pub(crate) const TLS_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(4);
/// QUIC 握手超时；失败即回退 TCP。
pub(crate) const QUIC_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(2);
/// Buffer UDP bursts so virtual adapters do not drop QUIC datagrams under load.
pub(crate) const QUIC_UDP_SOCKET_BUFFER_SIZE: usize = 8 * 1024 * 1024;
/// Let each QUIC stream absorb several 4 MiB chunks before receiver flow control stalls it.
pub(crate) const QUIC_STREAM_RECEIVE_WINDOW: u32 = 128 * 1024 * 1024;
/// Cap aggregate receive buffering across streams on one QUIC connection.
pub(crate) const QUIC_CONNECTION_RECEIVE_WINDOW: u32 = 128 * 1024 * 1024;
/// Bound application bytes retained by QUIC while a chunk window is in flight.
pub(crate) const QUIC_SEND_WINDOW: u64 = 128 * 1024 * 1024;
/// 服务端 accept 单个连接/流的超时。
pub(crate) const ACCEPT_TIMEOUT: Duration = Duration::from_secs(5);
/// 会话建立后写入对端证书（身份登记）的超时：这一步要写数据库，
/// 长时间等不到说明数据库锁被别的线程占住，宁可放弃这次会话也不拖死自己。
pub(crate) const IDENTITY_RECORD_TIMEOUT: Duration = Duration::from_secs(10);
/// QUIC 保活与空闲超时。
pub(crate) const QUIC_KEEPALIVE: Duration = Duration::from_secs(5);
pub(crate) const QUIC_IDLE_TIMEOUT: Duration = Duration::from_secs(30);
/// 关闭写半连接时的等待上限（尽力而为，不阻塞退出）。
pub(crate) const SHUTDOWN_FLUSH_TIMEOUT: Duration = Duration::from_secs(2);

// --- 清单与分块 ---

/// 协议版本：帧格式变更必须同步提升，两端不一致时 HELLO 会直接拒绝。
/// v10：路径清单和 FileEnd 文件结束帧。
pub(crate) const PROTOCOL_VERSION: u16 = 10;
/// 清单**落库批次**：扫描结果累计到该条数再一次性写数据库，减少事务次数；
/// 仅影响数据库摊销，不作为发送前的元数据扫描批次。
pub(crate) const MANIFEST_PAGE: usize = 5000;
/// 选择目录后的预览提示阈值（含目录条目）：扫描过程中一旦超过该条数，
/// 界面改提示"文件数量过多 · 发送时逐步扫描"（后台仍继续扫描到结束）；
/// 扫完后一律显示最终的文件数与总大小。
pub(crate) const PREVIEW_SCAN_LIMIT: usize = 10_000;
/// 后台预览扫描每次向扫描器索取的条数（只影响进度刷新粒度）。
pub(crate) const PREVIEW_BATCH: usize = 2000;
/// 临时基准：256 KiB 让 1.8 MiB 小文件产生多个块，以实际进入并行分块发送路径。
pub(crate) const CHUNK_SIZE: u64 = 8 * 1024 * 1024;
/// 接收端同时处理的待处理请求上限（超过直接拒绝，避免无界堆积）。
pub(crate) const MAX_PENDING_REQUESTS: usize = 128;
/// 会话并发上限：达到上限时拒绝新连接并打 WARN。
pub(crate) const MAX_SESSIONS: usize = 64;
/// 同时进行的发送任务上限；超出任务在调度器中等待空位。
pub(crate) const MAX_ACTIVE_SENDS: usize = 10;
/// 活动发送任务共享的文件级并发预算。单任务最多同时发送 16 个文件；
/// 单个大文件的分块连接数由 large_file_connections 按链路速率选择。
pub(crate) const SEND_WORKER_BUDGET: usize = 16;

// --- 发送端 ---

/// 等待接收端状态的轮询间隔。
pub(crate) const SEND_POLL_INTERVAL: Duration = Duration::from_millis(750);
/// 连接中断后的重试等待与冷却时间。
pub(crate) const SEND_RETRY_DELAY: Duration = Duration::from_secs(2);
/// 发送端保留的读句柄上限：机械盘顺序读需要复用句柄，但不能无界累积。
pub(crate) const SEND_HANDLES_LIMIT: usize = 32;
/// Per-connection in-flight chunk window for a single file. 32 × 4 MiB = 128 MiB,
/// enough to cover network and receiver queue delays without opening more QUIC connections.
pub(crate) const SEND_CHUNK_WINDOW: usize = 32;
/// Batch sender-side durable ACK checkpoints across small files to avoid one
/// SQLite transaction per file. The receiver's persisted chunk map remains the
/// authoritative source when a task resumes.
pub(crate) const SEND_CHECKPOINT_BATCH_SIZE: usize = 64;
pub(crate) const LARGE_FILE_THRESHOLD: u64 = 256 * 1024 * 1024;
pub(crate) const LARGE_FILE_CONNECTION_WINDOW: usize = 32;
/// Previous 4-lane QUIC runs did not fill multi-gigabit links; TCP did better.
pub(crate) const LARGE_FILE_TCP_THRESHOLD_BPS: u64 = 2_500_000_000;
pub(crate) fn large_file_prefers_tcp(link_speed_bps: Option<u64>) -> bool {
    link_speed_bps.is_some_and(|speed| speed >= LARGE_FILE_TCP_THRESHOLD_BPS)
}
/// Small-file workers also use TCP on multi-gigabit routes: many short
/// request/ack cycles expose QUIC's per-stream latency more than bulk files do.
pub(crate) fn small_file_prefers_tcp(link_speed_bps: Option<u64>) -> bool {
    large_file_prefers_tcp(link_speed_bps)
}
/// Choose parallel lanes from the transmit link speed to the selected peer.
/// The 2/4/8 tiers follow the measured scaling from 2 to 4 lanes and reserve
/// 8 lanes for multi-gigabit links. Unknown speeds use the measured 4-lane
/// QUIC baseline.
pub(crate) fn large_file_connections(link_speed_bps: Option<u64>) -> usize {
    match link_speed_bps {
        Some(speed) if speed < 1_000_000_000 => 2,
        Some(speed) if speed < LARGE_FILE_TCP_THRESHOLD_BPS => 4,
        Some(_) => 8,
        None => 4,
    }
}
/// Group received chunk-state records so concurrent network lanes share one SQLite commit.
pub(crate) const RECEIVE_STATE_BATCH_SIZE: usize = 32;
pub(crate) const RECEIVE_STATE_BATCH_DELAY: Duration = Duration::from_millis(3);
/// 单次请求耗时超过该值就打 WARN，便于区分"慢"与"卡死"。
pub(crate) const SLOW_REQUEST_WARN: Duration = Duration::from_secs(5);

// --- 接收端与写盘 ---

/// 全局写队列容量（块）。4 MiB × 64 ≈ 256 MiB；减少网络侧因写入器短暂忙碌
/// 产生的往返停顿，同时仍保持有界内存。
pub(crate) const QUEUE_CHUNKS: usize = 64;
/// 不同文件的接收写入并行度；同一文件固定进入同一 lane，保持块顺序。
pub(crate) const RECEIVE_WRITE_LANES: usize = 8;
/// 队列满时等待空间的上限（等待期间不持有任务锁）。
pub(crate) const QUEUE_WAIT_TIMEOUT: Duration = Duration::from_secs(300);
/// 后台写入/转写巡检间隔。
pub(crate) const WRITE_TICK: Duration = Duration::from_millis(200);
/// 等待本任务已入队块落盘的上限。
pub(crate) const AWAIT_WRITES_TIMEOUT: Duration = Duration::from_secs(30);
// --- 发现与巡检 ---

/// 单次 UDP 探测等待应答的时间。
pub(crate) const DISCOVERY_PROBE_TIMEOUT: Duration = Duration::from_secs(2);
/// 周期性重新发现设备的时间间隔。
pub(crate) const DISCOVERY_TICK: Duration = Duration::from_secs(3);

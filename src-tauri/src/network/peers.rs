use crate::locks::MutexExt;
use crate::{
    error::{AppError, AppResult},
    service::AppService,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    net::{IpAddr, SocketAddr},
    sync::{Arc, Mutex},
};

const ADDRESS_RETENTION_SECONDS: i64 = 24 * 60 * 60;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Endpoint {
    pub address: String,
    pub tcp_port: u16,
    pub quic_port: u16,
    pub source: String,
    pub last_seen: i64,
    pub error: Option<String>,
    #[serde(default)]
    pub presence_offline_since: Option<i64>,
    #[serde(skip)]
    pub presence_probe_at: Option<std::time::Instant>,
    #[serde(default)]
    pub presence_revision: u64,
    #[serde(skip)]
    pub presence_online: bool,
    #[serde(default)]
    pub presence_verified: bool,
    #[serde(skip)]
    pub mdns_seen: Option<i64>,
}

pub(crate) fn endpoint_matches_address(endpoint: &Endpoint, address: &str) -> bool {
    let address = address.trim();
    let Ok(socket) = endpoint.socket(false) else {
        return false;
    };
    if let Ok(requested) = address.parse::<SocketAddr>() {
        return requested.ip().to_canonical() == socket.ip().to_canonical()
            && match (requested, socket) {
                (SocketAddr::V6(a), SocketAddr::V6(b)) => a.scope_id() == b.scope_id(),
                _ => true,
            };
    }
    let host = address
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(address);
    if let Ok(ip) = host.parse::<IpAddr>() {
        return ip.to_canonical() == socket.ip().to_canonical();
    }
    host == endpoint.address
}
impl Endpoint {
    fn advance_presence_revision(&mut self) {
        let now = chrono::Utc::now().timestamp_micros().max(0) as u64;
        self.presence_revision = self.presence_revision.saturating_add(1).max(now);
    }

    pub(super) fn is_manual(&self) -> bool {
        self.source.starts_with("manual") || self.source == "peer-registration"
    }

    pub(super) fn supports_presence(&self) -> bool {
        self.is_manual() || self.source == "send-refresh"
    }

    pub(super) fn probe_due(&self) -> bool {
        self.presence_offline_since.is_none()
            || self
                .presence_probe_at
                .is_some_and(|at| std::time::Instant::now() >= at)
    }

    fn defer_presence(&mut self) {
        self.presence_offline_since = Some(chrono::Utc::now().timestamp());
        self.presence_probe_at = Some(next_presence_probe());
    }
    pub fn socket(&self, quic: bool) -> AppResult<SocketAddr> {
        let port = if quic { self.quic_port } else { self.tcp_port };
        let raw = if self.address.contains(':') {
            format!("[{}]:{port}", self.address)
        } else {
            format!("{}:{port}", self.address)
        };
        raw.parse()
            .map_err(|_| AppError::BadRequest("Endpoint address is invalid".into()))
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Peer {
    pub node_id: String,
    pub display_name: String,
    pub endpoints: Vec<Endpoint>,
    pub online: bool,
    pub trusted: bool,
    pub verified: bool,
}
#[derive(Clone, Serialize, Deserialize)]
struct PendingPresenceSave {
    id: String,
    address: String,
    tcp_port: u16,
    #[serde(default)]
    revision: u64,
    since: Option<i64>,
    #[serde(default)]
    verified: bool,
    #[serde(default, skip_serializing)]
    previous: Option<i64>,
}

pub struct PeerStore {
    startup_probe_hold: std::time::Instant,
    restored_offline_addresses: std::collections::HashSet<(String, String, u16, u64)>,
    pending_presence_saves: Mutex<Vec<PendingPresenceSave>>,
    presence: Arc<Mutex<HashMap<String, (bool, tokio_util::sync::CancellationToken)>>>,
    app: Arc<AppService>,
    peers: Mutex<HashMap<String, Peer>>,
}
pub(super) struct PresenceLease {
    active: Arc<Mutex<HashMap<String, (bool, tokio_util::sync::CancellationToken)>>>,
    id: String,
    pub(super) token: tokio_util::sync::CancellationToken,
}
impl Drop for PresenceLease {
    fn drop(&mut self) {
        self.active.lock_or_recover().remove(&self.id);
    }
}
impl PeerStore {
    pub fn new(app: Arc<AppService>) -> AppResult<Arc<Self>> {
        let values: Vec<String> = app.db.with_conn(|conn| {
            let mut stmt = conn.prepare("SELECT record FROM nodes")?;
            let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
            Ok(rows.collect::<Result<Vec<_>, _>>()?)
        })?;
        let mut peers = HashMap::new();
        for value in values {
            let mut peer: Peer = serde_json::from_str(&value)?;
            // 全新 ID 格式不兼容旧版：无法规整的记录直接跳过，
            // 等对端重新广播后再以规范 ID 入库。
            let Some(node_id) = crate::identity::node_identity::normalize_node_id(&peer.node_id)
            else {
                tracing::warn!(stored = %peer.node_id, "Stored peer has an invalid Node ID");
                continue;
            };
            peer.node_id = node_id;
            peer.online = false;
            for ep in &mut peer.endpoints {
                if ep.supports_presence()
                    && ep.error.as_deref() == Some("Manual connection offline")
                {
                    ep.presence_offline_since.get_or_insert(ep.last_seen);
                }
                ep.error = Some("Waiting to reconnect".into());
            }
            peers.insert(peer.node_id.clone(), peer);
        }
        let journal = app.paths.data_dir.join("pending-presence.json");
        let mut pending: Vec<PendingPresenceSave> = match std::fs::read(journal) {
            Ok(bytes) => serde_json::from_slice(&bytes)?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(error) => return Err(error.into()),
        };
        for entry in &mut pending {
            if let Some(endpoint) = peers.get_mut(&entry.id).and_then(|peer| {
                peer.endpoints.iter_mut().find(|ep| {
                    ep.supports_presence()
                        && ep.address == entry.address
                        && ep.tcp_port == entry.tcp_port
                })
            }) {
                if entry.revision == 0
                    && endpoint.presence_revision == 0
                    && entry.since.is_some()
                    && endpoint.presence_offline_since == entry.previous
                {
                    entry.revision = 1;
                    entry.verified = endpoint.presence_verified;
                }
                if entry.revision > endpoint.presence_revision {
                    endpoint.presence_revision = entry.revision;
                    endpoint.presence_offline_since = entry.since;
                    endpoint.presence_verified = entry.verified;
                    endpoint.presence_online = false;
                }
            }
        }
        // An unwritable journal cannot record that its latest update was lost.
        // A restored offline timer may have missed a newer deferral. An address
        // without a timer can be checked immediately because it cannot be deleted
        // on its first failure.
        let restored_offline_addresses = peers
            .values()
            .flat_map(|peer| {
                peer.endpoints
                    .iter()
                    .filter(|ep| ep.supports_presence() && ep.presence_offline_since.is_some())
                    .map(|ep| {
                        (
                            peer.node_id.clone(),
                            ep.address.clone(),
                            ep.tcp_port,
                            ep.presence_revision,
                        )
                    })
            })
            .collect();
        let startup_probe_hold = next_presence_probe();
        for peer in peers.values_mut() {
            for ep in &mut peer.endpoints {
                if ep.presence_offline_since.is_some() {
                    ep.presence_probe_at = Some(startup_probe_hold);
                }
            }
        }
        Ok(Arc::new(Self {
            startup_probe_hold,
            restored_offline_addresses,
            pending_presence_saves: Mutex::new(pending),
            presence: Default::default(),
            app,
            peers: Mutex::new(peers),
        }))
    }
    pub(super) fn claim_presence(&self, id: &str, incoming: bool) -> Option<PresenceLease> {
        let mut active = self.presence.lock_or_recover();
        if let Some((old_incoming, token)) = active.get(id) {
            let prefer_incoming = id < self.app.identity.node_id.as_str();
            if incoming == *old_incoming || incoming != prefer_incoming {
                return None;
            }
            token.cancel();
            return None;
        }
        let token = tokio_util::sync::CancellationToken::new();
        active.insert(id.to_owned(), (incoming, token.clone()));
        Some(PresenceLease {
            active: self.presence.clone(),
            id: id.to_owned(),
            token,
        })
    }

    pub(super) fn has_incoming_presence(&self, id: &str) -> bool {
        self.presence
            .lock_or_recover()
            .get(id)
            .is_some_and(|(incoming, token)| *incoming && !token.is_cancelled())
    }
    pub fn upsert(
        &self,
        node_id: String,
        name: String,
        endpoints: Vec<Endpoint>,
        verified: bool,
    ) -> AppResult<()> {
        // 发现报文允许大小写与 I/L/O 等易混字符；统一规整为规范的
        // `XXXX-XXXX-XXXX-XXXX-XX`，保证去重、信任与数据库键值一致。
        let Some(node_id) = crate::identity::node_identity::normalize_node_id(&node_id) else {
            return Err(AppError::BadRequest("Invalid Node ID".into()));
        };
        if node_id == self.app.identity.node_id {
            return Ok(());
        }
        if name.len() > 128 {
            return Err(AppError::BadRequest(
                "Node discovery packet is invalid".into(),
            ));
        }
        let mut peers = crate::locks::lock(&self.peers);
        let now = chrono::Utc::now().timestamp();
        if peers.len() >= 2048 && !peers.contains_key(&node_id) {
            self.prune_expired(&mut peers, now)?;
        }
        if peers.len() >= 2048 && !peers.contains_key(&node_id) {
            return Err(AppError::Forbidden(
                "Discovered device count exceeded the limit".into(),
            ));
        }
        let previous = peers.get(&node_id).cloned();
        if let Some(endpoint) = endpoints.iter().find(|ep| ep.source == "peer-registration") {
            if endpoint.tcp_port == 0 || endpoint.socket(false).is_err() {
                return Err(AppError::BadRequest(
                    "Invalid reciprocal peer address".into(),
                ));
            }
            if previous.as_ref().is_some_and(|peer| {
                peer.endpoints
                    .iter()
                    .filter(|ep| retain_previous_address(ep, now))
                    .count()
                    >= 32
                    && !peer.endpoints.iter().any(|ep| {
                        ep.address == endpoint.address && retain_previous_address(ep, now)
                    })
            }) {
                return Err(AppError::Conflict("RECIPROCAL_PEER_ADDRESS_LIMIT".into()));
            }
        }
        let peer = peers.entry(node_id.clone()).or_insert(Peer {
            node_id: node_id.clone(),
            display_name: name.clone(),
            endpoints: vec![],
            online: true,
            trusted: false,
            verified: false,
        });
        if verified || !peer.verified {
            peer.display_name = name;
        }
        peer.verified |= verified;
        peer.endpoints.retain(|e| retain_previous_address(e, now));
        let mut recovered = Vec::new();
        for mut ep in endpoints {
            if ep.source == "mdns" {
                ep.mdns_seen = Some(now);
            }
            if ep.socket(false).is_err() || ep.tcp_port == 0 {
                continue;
            }
            if let Some(existing) = peer.endpoints.iter_mut().find(|v| v.address == ep.address) {
                if ep.source == "mdns" && existing.supports_presence() {
                    existing.mdns_seen = Some(ep.last_seen);
                    if existing.presence_offline_since.take().is_some() {
                        existing.presence_probe_at = None;
                        existing.advance_presence_revision();
                        recovered.push(Self::presence_entry(&node_id, existing));
                    }
                    existing.presence_online = false;
                } else if !existing.supports_presence() || ep.is_manual() {
                    let mut ep = ep;
                    if ep.source != "mdns" {
                        ep.mdns_seen = existing.mdns_seen;
                    }
                    if ep.supports_presence() {
                        ep.presence_revision = existing.presence_revision;
                    }
                    if existing.supports_presence()
                        && ep.supports_presence()
                        && ep.tcp_port == existing.tcp_port
                    {
                        ep.presence_online = existing.presence_online;
                        ep.presence_verified = existing.presence_verified;
                        ep.presence_offline_since = existing.presence_offline_since;
                        ep.presence_probe_at = existing.presence_probe_at;
                    } else if ep.supports_presence() {
                        ep.advance_presence_revision();
                    }
                    *existing = ep;
                }
            } else if peer.endpoints.len() < 32 {
                if ep.supports_presence() {
                    ep.advance_presence_revision();
                }
                peer.endpoints.push(ep);
            }
        }
        if !recovered.is_empty() {
            return self.persist_presence_changes(peer, recovered);
        }
        let json = serde_json::to_string(peer)?;
        if let Err(error) = self.app.db.with_conn(|conn| {
            conn.execute("INSERT INTO nodes(node_id,record) VALUES(?1,?2) ON CONFLICT(node_id) DO UPDATE SET record=excluded.record",rusqlite::params![peer.node_id, json])?;
            Ok(())
        }) {
            if let Some(previous) = previous {
                peers.insert(node_id, previous);
            } else {
                peers.remove(&node_id);
            }
            return Err(error);
        }
        Ok(())
    }
    pub(super) fn mdns_removed(&self, id: &str) {
        if let Some(peer) = self.peers.lock_or_recover().get_mut(id) {
            for ep in &mut peer.endpoints {
                ep.mdns_seen = None;
                if ep.source == "mdns" {
                    ep.error = Some("mDNS service removed".into());
                }
            }
        }
    }

    pub(super) fn manual_peers(&self) -> Vec<Peer> {
        let peers = self.peers.lock_or_recover();
        let pending = self.pending_presence_saves.lock_or_recover();
        let startup_hold = std::time::Instant::now() < self.startup_probe_hold;
        peers
            .values()
            .filter(|peer| {
                peer.endpoints.iter().any(Endpoint::is_manual)
                    && !has_recent_mdns(peer, chrono::Utc::now().timestamp())
            })
            .filter_map(|peer| {
                let mut peer = peer.clone();
                peer.endpoints.retain(|ep| {
                    ep.supports_presence()
                        && !(startup_hold
                            && self.restored_offline_addresses.contains(&(
                                peer.node_id.clone(),
                                ep.address.clone(),
                                ep.tcp_port,
                                ep.presence_revision,
                            )))
                        && !pending.iter().any(|entry| {
                            entry.id == peer.node_id
                                && entry.address == ep.address
                                && entry.tcp_port == ep.tcp_port
                        })
                });
                (!peer.endpoints.is_empty()).then_some(peer)
            })
            .collect()
    }

    pub(super) fn presence_probe_is_current(&self, id: &str, candidate: &Endpoint) -> bool {
        self.manual_peers().iter().any(|peer| {
            peer.node_id == id
                && peer.endpoints.iter().any(|ep| {
                    ep.address == candidate.address
                        && ep.tcp_port == candidate.tcp_port
                        && ep.presence_revision == candidate.presence_revision
                        && ep.probe_due()
                })
        })
    }

    pub(super) fn manual_endpoint_exists(&self, id: &str, candidate: &Endpoint) -> bool {
        self.peers.lock_or_recover().get(id).is_some_and(|peer| {
            !has_recent_mdns(peer, chrono::Utc::now().timestamp())
                && peer.endpoints.iter().any(Endpoint::is_manual)
                && peer.endpoints.iter().any(|ep| {
                    ep.supports_presence()
                        && ep.address == candidate.address
                        && ep.tcp_port == candidate.tcp_port
                })
        })
    }

    pub fn list(&self) -> Vec<Peer> {
        let trusted = match crate::registry::list(&self.app.db) {
            Ok(trusted) => Some(trusted),
            Err(error) => {
                tracing::error!(%error, "Failed to read the trusted-device list; retaining the known Trust state");
                None
            }
        };
        let now = chrono::Utc::now().timestamp();
        let mut peers = {
            let mut stored = self.peers.lock_or_recover();
            if let Err(error) = self.prune_expired(&mut stored, now) {
                tracing::warn!(%error, "Failed to remove expired discovered devices");
            }
            stored
                .values()
                .filter(|p| !peer_expired(p, now))
                .cloned()
                .collect::<Vec<_>>()
        };
        for p in &mut peers {
            p.endpoints.retain(|e| retain_previous_address(e, now));
            p.online = self.has_incoming_presence(&p.node_id)
                || has_recent_mdns(p, now)
                || p.endpoints.iter().any(|ep| {
                    if ep.supports_presence() {
                        ep.presence_online
                    } else {
                        ep.error.is_none() && now.saturating_sub(ep.last_seen) < 300
                    }
                });
            if let Some(trusted) = &trusted {
                p.trusted = trusted.iter().any(|t| t.node_id == p.node_id);
            }
            p.endpoints
                .sort_by_key(|e| (e.error.is_some(), std::cmp::Reverse(e.last_seen)));
        }
        peers.sort_by_key(|p| (!p.online, p.display_name.clone()));
        peers
    }
    fn prune_expired(&self, peers: &mut HashMap<String, Peer>, now: i64) -> AppResult<()> {
        let expired: Vec<_> = peers
            .values()
            .filter(|peer| peer_expired(peer, now))
            .map(|peer| peer.node_id.clone())
            .collect();
        if expired.is_empty() {
            return Ok(());
        }
        self.app.db.with_transaction(|tx| {
            let mut delete = tx.prepare("DELETE FROM nodes WHERE node_id=?1")?;
            for id in &expired {
                delete.execute([id])?;
            }
            Ok(())
        })?;
        for id in expired {
            peers.remove(&id);
        }
        Ok(())
    }
    pub fn get(&self, id: &str) -> AppResult<Peer> {
        self.list()
            .into_iter()
            .find(|p| p.node_id == id)
            .ok_or_else(|| {
                AppError::NotFound(
                    "Target Node has not been discovered; add its address manually".into(),
                )
            })
    }
    pub fn refresh_addresses(&self, id: &str, endpoints: Vec<Endpoint>) -> AppResult<()> {
        let mut peers = crate::locks::lock(&self.peers);
        let Some(peer) = peers.get_mut(id) else {
            return Ok(());
        };
        let previous = peer.clone();
        let now = chrono::Utc::now().timestamp();
        peer.endpoints.retain(|e| retain_previous_address(e, now));
        for endpoint in endpoints {
            if let Some(old) = peer
                .endpoints
                .iter_mut()
                .find(|e| e.address == endpoint.address)
            {
                if !old.is_manual() || endpoint.is_manual() {
                    let mut endpoint = endpoint;
                    endpoint.mdns_seen = old.mdns_seen;
                    if old.supports_presence()
                        && endpoint.supports_presence()
                        && old.tcp_port == endpoint.tcp_port
                    {
                        endpoint.presence_revision = old.presence_revision;
                        endpoint.presence_offline_since = old.presence_offline_since;
                        endpoint.presence_probe_at = old.presence_probe_at;
                        endpoint.presence_online = old.presence_online;
                        endpoint.presence_verified = old.presence_verified;
                    } else if endpoint.supports_presence() {
                        endpoint.advance_presence_revision();
                    }
                    *old = endpoint;
                }
            } else {
                peer.endpoints.push(endpoint);
            }
        }
        let json = serde_json::to_string(peer)?;
        if let Err(error) = self.app.db.with_conn(|conn| {
            conn.execute(
                "UPDATE nodes SET record=?1 WHERE node_id=?2",
                rusqlite::params![json, id],
            )?;
            Ok(())
        }) {
            peers.insert(id.to_string(), previous);
            return Err(error);
        }
        Ok(())
    }
    pub fn failure(&self, id: &str, ep: &Endpoint, error: String) {
        if let Some(p) = crate::locks::lock(&self.peers).get_mut(id) {
            if let Some(e) = p
                .endpoints
                .iter_mut()
                .find(|e| e.address == ep.address && e.tcp_port == ep.tcp_port)
            {
                if !e.supports_presence() {
                    e.error = Some(error);
                }
            }
        }
    }
    pub(super) fn clear_presence(&self, id: &str, candidate: &Endpoint) {
        if let Some(peer) = self.peers.lock_or_recover().get_mut(id) {
            if let Some(ep) = peer.endpoints.iter_mut().find(|ep| {
                ep.supports_presence()
                    && ep.address == candidate.address
                    && ep.tcp_port == candidate.tcp_port
            }) {
                ep.presence_online = false;
            }
        }
    }

    pub(super) fn defer_presence_probe(
        &self,
        id: &str,
        candidate: &Endpoint,
        reconnected: bool,
    ) -> AppResult<()> {
        let mut peers = self.peers.lock_or_recover();
        if let Some(peer) = peers.get_mut(id) {
            if has_recent_mdns(peer, chrono::Utc::now().timestamp()) {
                return Ok(());
            }
            if let Some(ep) = peer.endpoints.iter_mut().find(|ep| {
                ep.supports_presence()
                    && ep.address == candidate.address
                    && ep.tcp_port == candidate.tcp_port
                    && ep.presence_offline_since
                        == if reconnected {
                            None
                        } else {
                            candidate.presence_offline_since
                        }
            }) {
                ep.defer_presence();
                ep.presence_online = false;
                ep.advance_presence_revision();
                let entry = Self::presence_entry(id, ep);
                self.persist_presence_changes(peer, [entry])?;
            }
        }
        Ok(())
    }

    pub(super) fn update_presence(
        &self,
        id: &str,
        candidate: &Endpoint,
        online: bool,
        remove: bool,
    ) -> AppResult<()> {
        let mut peers = self.peers.lock_or_recover();
        let Some(peer) = peers.get_mut(id) else {
            return Ok(());
        };
        if has_recent_mdns(peer, chrono::Utc::now().timestamp()) {
            for ep in &mut peer.endpoints {
                ep.presence_online = false;
            }
            return Ok(());
        }
        let Some(index) = peer.endpoints.iter().position(|ep| {
            ep.supports_presence()
                && ep.address == candidate.address
                && ep.tcp_port == candidate.tcp_port
                && (!remove || ep.presence_revision == candidate.presence_revision)
        }) else {
            return Ok(());
        };
        if remove {
            let mut updated = peer.clone();
            updated.endpoints.remove(index);
            self.save_presence(&updated)?;
            *peer = updated;
        } else {
            let ep = &mut peer.endpoints[index];
            ep.presence_online = online;
            ep.presence_verified |= online;
            if online {
                ep.presence_offline_since = None;
                ep.presence_probe_at = None;
            } else if ep.presence_offline_since.is_none() || ep.presence_probe_at.is_none() {
                ep.defer_presence();
            }
            ep.advance_presence_revision();
            let entry = Self::presence_entry(id, ep);
            self.persist_presence_changes(peer, [entry])?;
        }
        Ok(())
    }

    fn presence_entry(id: &str, ep: &Endpoint) -> PendingPresenceSave {
        PendingPresenceSave {
            id: id.to_owned(),
            address: ep.address.clone(),
            tcp_port: ep.tcp_port,
            revision: ep.presence_revision,
            since: ep.presence_offline_since,
            verified: ep.presence_verified,
            previous: None,
        }
    }

    fn persist_presence_changes(
        &self,
        peer: &Peer,
        entries: impl IntoIterator<Item = PendingPresenceSave>,
    ) -> AppResult<()> {
        let mut pending = self.pending_presence_saves.lock_or_recover();
        for entry in entries {
            pending.retain(|old| {
                old.id != entry.id || old.address != entry.address || old.tcp_port != entry.tcp_port
            });
            pending.push(entry);
        }
        self.write_presence_journal(&pending)?;
        if let Err(error) = self.save_presence(peer) {
            tracing::warn!(%error, id = %peer.node_id, "Could not save presence state to database");
            return Ok(());
        }
        let mut remaining = pending.clone();
        remaining.retain(|entry| entry.id != peer.node_id);
        self.write_presence_journal(&remaining)?;
        *pending = remaining;
        Ok(())
    }

    fn save_presence(&self, peer: &Peer) -> AppResult<()> {
        let json = serde_json::to_string(peer)?;
        self.app.db.with_conn(|conn| {
            conn.execute(
                "UPDATE nodes SET record=?1 WHERE node_id=?2",
                rusqlite::params![json, peer.node_id],
            )?;
            Ok(())
        })
    }

    fn write_presence_journal(&self, pending: &[PendingPresenceSave]) -> AppResult<()> {
        let dir = &self.app.paths.data_dir;
        let mut file = tempfile::NamedTempFile::new_in(dir)?;
        serde_json::to_writer(file.as_file_mut(), pending)?;
        file.as_file().sync_all()?;
        file.persist(dir.join("pending-presence.json"))
            .map_err(|error| error.error)?;
        #[cfg(unix)]
        std::fs::File::open(dir)?.sync_all()?;
        Ok(())
    }

    pub(super) fn retry_pending_presence_saves(&self) {
        let peers = self.peers.lock_or_recover();
        let mut pending = self.pending_presence_saves.lock_or_recover();
        if pending.is_empty() {
            return;
        }
        if let Err(error) = self.write_presence_journal(&pending) {
            tracing::warn!(%error, "Could not persist pending presence records");
            return;
        }
        let ids: std::collections::HashSet<_> =
            pending.iter().map(|entry| entry.id.clone()).collect();
        let mut remaining = pending.clone();
        for id in ids {
            if let Some(peer) = peers.get(&id) {
                if let Err(error) = self.save_presence(peer) {
                    tracing::warn!(%error, %id, "Could not save deferred presence probe");
                    continue;
                }
            }
            remaining.retain(|entry| entry.id != id);
        }
        match self.write_presence_journal(&remaining) {
            Ok(()) => *pending = remaining,
            Err(error) => tracing::warn!(%error, "Could not update the pending presence journal"),
        }
    }
    pub fn seen(&self, id: &str, ep: &Endpoint) {
        if let Some(peer) = crate::locks::lock(&self.peers).get_mut(id) {
            if let Some(current) = peer
                .endpoints
                .iter_mut()
                .find(|e| e.address == ep.address && e.tcp_port == ep.tcp_port)
            {
                current.last_seen = chrono::Utc::now().timestamp();
                current.error = None;
            }
        }
    }
    pub fn remove(&self, id: &str) -> AppResult<()> {
        self.app.db.with_transaction(|tx| {
            tx.execute("DELETE FROM nodes WHERE node_id=?1", [id])?;
            tx.execute("DELETE FROM trusted_nodes WHERE node_id=?1", [id])?;
            tx.execute("DELETE FROM node_certificates WHERE node_id=?1", [id])?;
            Ok(())
        })?;
        crate::locks::lock(&self.peers).remove(id);
        Ok(())
    }
}
pub fn valid_id(id: &str) -> bool {
    crate::identity::node_identity::is_node_id(id)
}
fn has_recent_mdns(peer: &Peer, _now: i64) -> bool {
    peer.endpoints.iter().any(|ep| ep.mdns_seen.is_some())
}

fn next_presence_probe() -> std::time::Instant {
    std::time::Instant::now() + std::time::Duration::from_secs(ADDRESS_RETENTION_SECONDS as u64)
}

fn retain_previous_address(endpoint: &Endpoint, now: i64) -> bool {
    endpoint.tcp_port != 0
        && endpoint.socket(false).is_ok()
        && (endpoint.supports_presence()
            || endpoint.mdns_seen.is_some()
            || address_is_recent(endpoint, now))
}

fn address_is_recent(endpoint: &Endpoint, now: i64) -> bool {
    now.saturating_sub(endpoint.last_seen) < ADDRESS_RETENTION_SECONDS
}

fn peer_expired(peer: &Peer, now: i64) -> bool {
    !peer
        .endpoints
        .iter()
        .any(|endpoint| retain_previous_address(endpoint, now))
}

pub fn address(ip: IpAddr) -> String {
    match ip {
        IpAddr::V6(v) => v
            .to_ipv4_mapped()
            .map(|v| v.to_string())
            .unwrap_or_else(|| v.to_string()),
        _ => ip.to_string(),
    }
}

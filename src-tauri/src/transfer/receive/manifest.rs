use super::super::{
    model::{incoming_id, ConflictPolicy, Manifest, OfferSummary, TaskRecord},
    TransferService,
};
use crate::{
    error::{AppError, AppResult},
    network::protocol::Response,
};
use std::collections::BTreeSet;

impl TransferService {
    pub(crate) async fn offer(
        &self,
        peer: &str,
        name: &str,
        device_type: &str,
        wire: &str,
        summary: OfferSummary,
        transport: &str,
    ) -> AppResult<Response> {
        if wire.len() != 32 || !wire.bytes().all(|c| c.is_ascii_hexdigit()) {
            return Err(AppError::BadRequest("Invalid task ID".into()));
        }
        let id = incoming_id(peer, wire);
        let gate = self.gate(&id);
        let _guard = gate.lock().await;
        if self.status_of(&id).is_ok() {
            let mut existing_status = self.status_of(&id)?;
            let (digest, received) = self.manifest_received(&id)?;
            let existing = self.record(&id)?;
            if (!summary.streaming && digest != summary.digest)
                || existing.top_level_fingerprint != summary.top_level_fingerprint
            {
                return Err(AppError::Conflict(
                    "Created task contents cannot be changed".into(),
                ));
            }
            if existing_status == "interrupted" && existing.destination.is_some() {
                self.edit(&id, |task| {
                    task.status = "accepted".into();
                    task.error = None;
                    task.event("The accepted receive task resumed after reconnecting");
                })?;
                existing_status = "accepted".into();
            }
            if !received {
                if [
                    "accepted",
                    "transferring",
                    "paused",
                    "remote_paused",
                    "interrupted",
                ]
                .contains(&existing_status.as_str())
                {
                    let recovered_count = existing.manifest.entries.len();
                    if recovered_count != existing.file_count {
                        self.update_scan_progress(
                            &id,
                            recovered_count,
                            existing
                                .manifest
                                .entries
                                .iter()
                                .filter(|entry| entry.directory)
                                .count(),
                            existing.manifest.total(),
                            existing.manifest.chunk_count(),
                            existing
                                .manifest
                                .entries
                                .last()
                                .map(|entry| entry.path.as_str())
                                .unwrap_or_default(),
                        )?;
                    }
                    return Ok(Response::ManifestResume {
                        next_index: recovered_count,
                    });
                }
                self.clear_entries(&id)?;
                return Ok(Response::Ready);
            }
            return self.remote_state(&id);
        }
        if self
            .snapshots()
            .iter()
            .filter(|t| t.direction == "receive" && t.status == "waiting")
            .count()
            >= crate::tuning::MAX_PENDING_REQUESTS
        {
            return Err(AppError::Forbidden("Pending request limit reached".into()));
        }
        let now = chrono::Utc::now().to_rfc3339();
        let task = TaskRecord {
            id: id.clone(),
            wire_id: wire.into(),
            peer_id: peer.into(),
            peer_name: name.into(),
            file_name: String::new(),
            peer_device_type: device_type.into(),
            preferred_address: None,
            direction: "receive".into(),
            status: "waiting".into(),
            sources: vec![],
            destination: None,
            conflict: ConflictPolicy::Rename,
            transport: Some(transport.into()),
            error: None,
            events: vec![format!(
                "{} Sender identity verified. Receiving the file manifest",
                chrono::Local::now().to_rfc3339()
            )],
            updated_at: now.clone(),
            created_at: now,
            allow_public: false,
            chunk_size: summary.chunk_size,
            verify_hash: summary.verify_hash,
            android_media_library: false,
            receive_directories: BTreeSet::new(),
            // `file_count` 保持为已收到路径的游标；预扫描汇总单独放在
            // `scan_progress_*` 和 `total_size`，用于扫描过程中展示完整数量与总量。
            file_count: 0,
            directory_count: 0,
            total_size: summary.total_size,
            chunk_count: 0,
            top_level_count: summary.top_level_count,
            completed_count: 0,
            completed_bytes: 0,
            skipped_bytes: 0,
            skipped_paths: vec![],
            resume_requested: false,
            source_issue: None,
            recovery_epoch: 0,
            remote_recovery_epoch: 0,
            checked_epoch: 0,
            abandoned_files: std::collections::BTreeSet::new(),
            repair_files: std::collections::BTreeSet::new(),
            state_revision: 0,
            remote_state_revision: 0,
            digest: summary.digest,
            top_level_fingerprint: summary.top_level_fingerprint,
            scan_last_seq: 0,
            scan_last_path: String::new(),
            scan_complete: false,
            scan_progress_count: summary.file_count,
            scan_progress_directories: summary.directory_count,
            manifest: Manifest::default(),
            completed: BTreeSet::new(),
            targets: vec![],
            skipped_files: BTreeSet::new(),
        };
        self.insert(task)?;
        Ok(Response::Ready)
    }

    pub(crate) async fn auto_accept_if_trusted(&self, peer: &str, id: &str) -> bool {
        if !matches!(self.status_of(id).as_deref(), Ok("waiting")) {
            return false;
        }
        let policy = self
            .app
            .get_setting("receive_policy")
            .ok()
            .flatten()
            .unwrap_or_else(|| "ask".into());
        let per_peer = self
            .app
            .get_setting(&format!("auto_receive_{peer}"))
            .ok()
            .flatten()
            .as_deref()
            == Some("true");
        if policy != "trusted" && !per_peer {
            return false;
        }
        let trusted = match crate::registry::list(&self.app.db) {
            Ok(nodes) => nodes.iter().any(|node| node.node_id == peer),
            Err(error) => {
                tracing::warn!(%peer, %error, "Failed to read trusted devices; automatic receive safely fell back to manual confirmation");
                return false;
            }
        };
        if !trusted {
            return false;
        }
        let destination = self.default_destination();
        if let Err(error) = std::fs::create_dir_all(&destination) {
            tracing::warn!(%peer, %error, "Could not create the trusted-device receive directory; keeping manual confirmation enabled");
            return false;
        }
        match self
            .decide(id, true, Some(destination), ConflictPolicy::Rename, None)
            .await
        {
            Ok(()) => {
                tracing::info!(%peer, task = %id, "Manifest received from trusted device; accepting automatically");
                true
            }
            Err(error) => {
                tracing::warn!(%peer, task = %id, %error, "Automatic receive from a trusted device failed; keeping manual confirmation enabled");
                false
            }
        }
    }

    pub(crate) async fn manifest_done(
        &self,
        peer: &str,
        wire: &str,
        file_count: usize,
        total_size: u64,
        digest: String,
    ) -> AppResult<Response> {
        let id = incoming_id(peer, wire);
        let gate = self.gate(&id);
        let guard = gate.lock().await;
        let initial_status = self.status_of(&id)?;
        if ![
            "waiting",
            "accepted",
            "transferring",
            "paused",
            "remote_paused",
        ]
        .contains(&initial_status.as_str())
        {
            return self.remote_state(&id);
        }
        let task = self.record(&id)?;
        let actual_file_count = task.manifest.entries.len();
        let actual_digest = task.manifest.digest();
        if file_count != actual_file_count {
            tracing::warn!(
                task = %id,
                announced_files = file_count,
                actual_files = actual_file_count,
                "Manifest end-frame count differs from the received path list"
            );
        }
        if digest != actual_digest || (!task.digest.is_empty() && task.digest != digest) {
            return Err(AppError::Conflict(
                "File manifest validation failed (fingerprint mismatch)".into(),
            ));
        }
        task.manifest.validate()?;
        self.edit(&id, |record| {
            record.file_count = actual_file_count;
            record.refresh_file_name();
            record.directory_count = record
                .manifest
                .entries
                .iter()
                .filter(|entry| entry.directory)
                .count();
            // 汇总总量来自发送端初次扫描；路径清单本身不携带文件大小。
            record.total_size = total_size;
            record.chunk_count = record.manifest.chunk_count();
            record.digest = digest.clone();
            record.scan_complete = true;
        })?;
        drop(guard);
        if initial_status == "waiting" {
            let policy = self
                .app
                .get_setting("receive_policy")?
                .unwrap_or_else(|| "ask".into());
            if policy == "reject" {
                self.decide(&id, false, None, ConflictPolicy::Rename, None)
                    .await?;
            } else {
                self.auto_accept_if_trusted(peer, &id).await;
            }
        }
        self.remote_state(&id)
    }
}

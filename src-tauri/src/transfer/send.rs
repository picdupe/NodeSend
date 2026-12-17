use super::{
    model::{Manifest, ManifestDigest, TaskRecord},
    source, TransferService, MANIFEST_PAGE,
};
use crate::{
    error::{AppError, AppResult},
    network::{
        peers::PeerStore,
        protocol::{Request, Response},
        transport::{self, Channel},
    },
};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, VecDeque},
    sync::{
        atomic::{AtomicI64, Ordering},
        Arc,
    },
};
use tokio::sync::Mutex;
/// 流式扫描的共享状态。
///
/// 两条入口——"全新发送"与"接收端已有该任务时补齐剩余扫描"——此前各写了一份
/// 结构相同、细节略有差异的循环（改一处漏一处是隐患）。现在统一走
/// [`TransferService::stream_scan`]，差异只用下面的开关表达。
struct ScanStream {
    /// 已交付接收端的清单前缀长度；小于它的分片不再重发（续传）。
    resume_manifest_at: usize,
    /// 扫描过程中是否顺带发送已就绪文件的数据（补齐扫描时为 false：数据早前已发）。
    send_data: bool,
    entries: Vec<super::model::FileEntry>,
    chunk_count: usize,
    total_size: u64,
    directories: usize,
    digest: ManifestDigest,
    /// 已扫描但尚未落库的条目：按批次保存，避免每个文件都单独提交数据库事务。
    db_buffer: Vec<super::model::FileEntry>,
    /// `db_buffer` 首条在清单中的下标。
    db_buffer_start: usize,
    pending_repairs: Option<Vec<usize>>,
}

type StreamingFile = (usize, usize, super::model::FileEntry);
type StreamingPayload = (usize, u64, Vec<u8>, Option<String>);
impl TransferService {
    async fn source_read_failed(
        &self,
        control: &mut Channel,
        task: &TaskRecord,
        file: usize,
        error: AppError,
    ) -> AppError {
        let kind = match &error {
            AppError::Conflict(_) => "changed",
            AppError::Io(e) if e.kind() == std::io::ErrorKind::NotFound => "missing",
            _ => "unavailable",
        };
        if let Err(e) = self.set_source_issue(&task.id, file, kind) {
            return e;
        }
        let _ = control
            .request(&Request::SourceIssue {
                id: task.wire_id.clone(),
                file,
                kind: kind.into(),
            })
            .await;
        let _ = self.wait_remote_resume(&task.id).await;
        if self
            .status_of(&task.id)
            .is_ok_and(|s| s == "partial_completed")
        {
            let runtime = self.runtime(&task.id);
            let mut updates = runtime.state_updates.subscribe();
            let revision = self.record(&task.id).map(|t| t.state_revision).unwrap_or(0);
            let _ = tokio::time::timeout(std::time::Duration::from_secs(5), async {
                while runtime.state_sent_revision.load(Ordering::SeqCst) < revision
                    && runtime.state_sessions.load(Ordering::SeqCst) > 0
                {
                    if updates.changed().await.is_err() {
                        break;
                    }
                }
            })
            .await;
        }
        AppError::Conflict(error.to_string())
    }

    fn flush_scan_buffer(
        &self,
        task: &TaskRecord,
        state: &mut ScanStream,
        next_index: usize,
    ) -> AppResult<()> {
        if state.db_buffer.is_empty() {
            return Ok(());
        }
        let start = state.db_buffer_start;
        let buffered = std::mem::take(&mut state.db_buffer);
        state.db_buffer_start = next_index;
        self.append_source_batch(
            &task.id,
            start,
            &buffered,
            state.directories,
            state.total_size,
            state.chunk_count,
        )
    }

    /// 从 `scanner`（已定位到 `first` 之前）逐条扫描并增量交付清单，
    /// 直到扫完；返回扫描结束时的条目游标。
    ///
    /// 每个条目都先发给接收端并累加摘要/计数；发送端清单按批次落库，数据文件在
    /// 路径确认后立即进入有界并行发送队列。
    /// 任何一步发现任务被停止都会立即返回。
    async fn stream_scan(
        self: &Arc<Self>,
        control: &mut Channel,
        task: &TaskRecord,
        state: &mut ScanStream,
        mut scanner: source::SourceScanner,
        mut first: usize,
        workers: &mut tokio::task::JoinSet<Result<Option<Vec<usize>>, AppError>>,
        peers: Arc<PeerStore>,
        cooldown: Arc<AtomicI64>,
    ) -> AppResult<usize> {
        let mut file_tx = None;
        let mut path_batch_size = crate::tuning::SEND_WORKER_BUDGET;
        let prefer_tcp = crate::tuning::small_file_prefers_tcp(control.link_speed_bps);
        if state.send_data && task.scan_progress_count > task.scan_progress_directories {
            let active_sends = crate::tuning::MAX_ACTIVE_SENDS
                .saturating_sub(self.scheduler.available_permits())
                .max(1);
            let file_count = task
                .scan_progress_count
                .saturating_sub(task.scan_progress_directories)
                .max(1);
            let concurrency = (crate::tuning::SEND_WORKER_BUDGET / active_sends)
                .clamp(1, crate::tuning::SEND_WORKER_BUDGET)
                .min(file_count);
            path_batch_size = concurrency;
            // 只允许至多一个 worker 批次的条目排队，避免扫描器领先太多，
            // 在机械盘上提前读取大量尚未发送文件的元数据。
            let (tx, rx) = tokio::sync::mpsc::channel::<StreamingFile>(concurrency);
            let rx = Arc::new(Mutex::new(rx));
            for _ in 0..concurrency {
                let service = self.clone();
                let peers = peers.clone();
                let task = task.clone();
                let cooldown = cooldown.clone();
                let prefer_tcp = prefer_tcp;
                let rx = rx.clone();
                workers.spawn(async move {
                    let mut channel = service
                        .channel_with_options(&peers, &task, &cooldown, true, prefer_tcp)
                        .await?;
                    loop {
                        if !service.wait_remote_resume(&task.id).await? {
                            break;
                        }
                        let next = rx.lock().await.recv().await;
                        let Some((file, first_chunk, entry)) = next else {
                            break;
                        };
                        let sent = service
                            .send_streaming_file_with_parallel_connections(
                                &mut channel,
                                &peers,
                                &cooldown,
                                &task,
                                file,
                                first_chunk,
                                &entry,
                            )
                            .await;
                        match sent {
                            Ok(Some(files)) => return Ok(Some(files)),
                            Ok(None) => {}
                            Err(error) => return Err(error),
                        }
                    }
                    let _ = channel
                        .request(&Request::Poll {
                            id: task.wire_id.clone(),
                        })
                        .await?;
                    Ok(None)
                });
            }
            file_tx = Some(tx);
        }
        loop {
            if ["paused", "remote_paused"].contains(&self.status_of(&task.id)?.as_str()) {
                self.wait_remote_resume(&task.id).await?;
            }
            if self.stopped(&task.id)? {
                self.flush_scan_buffer(task, state, first)?;

                return Ok(first);
            }
            let next = tokio::task::spawn_blocking(move || {
                let entries = scanner.next_batch(path_batch_size)?;
                Ok::<_, AppError>((scanner, entries))
            })
            .await
            .map_err(|e| AppError::Other(e.to_string()))??;
            scanner = next.0;
            let page = next.1;
            if page.is_empty() {
                break;
            }
            let send_offset = state
                .resume_manifest_at
                .saturating_sub(first)
                .min(page.len());
            if send_offset < page.len() {
                let request = Request::ManifestChunk {
                    id: task.wire_id.clone(),
                    first: first + send_offset,
                    entries: page[send_offset..]
                        .iter()
                        .map(super::model::wire_manifest_path)
                        .collect(),
                };
                let requested = std::time::Instant::now();
                let response = control.request(&request).await?;
                let elapsed = requested.elapsed();
                if elapsed >= crate::tuning::SLOW_REQUEST_WARN {
                    tracing::warn!(
                        task = %task.wire_id,
                        first = first + send_offset,
                        entries = page.len() - send_offset,
                        elapsed_ms = elapsed.as_millis() as u64,
                        "Receiver is taking a long time to process manifest chunks"
                    );
                }
                match response {
                    Response::ManifestAck => {}
                    Response::State { status, .. }
                        if ["cancelled", "rejected"].contains(&status.as_str()) =>
                    {
                        self.edit(&task.id, |t| t.status = status)?;
                        return Ok(first);
                    }
                    _ => {
                        return Err(AppError::Other(
                            "Receiver did not confirm the manifest chunk".into(),
                        ))
                    }
                }
            }
            let mut next_chunk = state.chunk_count;
            for (page_offset, entry) in page.iter().enumerate() {
                let file_index = first + page_offset;
                let first_chunk = next_chunk;
                state.digest.update(entry);
                state.total_size = state.total_size.saturating_add(entry.size);
                state.directories += usize::from(entry.directory);
                if !entry.directory && entry.size > 0 {
                    next_chunk += entry.size.div_ceil(task.chunk_size) as usize;
                }
                if state.send_data
                    && !entry.directory
                    && ["accepted", "transferring"].contains(&self.status_of(&task.id)?.as_str())
                {
                    if let Some(tx) = &file_tx {
                        tx.send((file_index, first_chunk, entry.clone()))
                            .await
                            .map_err(|_| {
                                AppError::Other("Streaming send workers have stopped".into())
                            })?;
                    }
                }
            }
            state.chunk_count = next_chunk;
            state.entries.extend(page.iter().cloned());
            state.db_buffer.extend(page.iter().cloned());
            first += page.len();
            self.update_live_scan_progress(&task.id, first, state.directories)?;
            // 扫满一个落库批次才写数据库，避免逐条事务拖慢清单扫描。
            if state.db_buffer.len() >= MANIFEST_PAGE {
                let start = state.db_buffer_start;
                let buffered = std::mem::take(&mut state.db_buffer);
                state.db_buffer_start = first;
                self.append_source_batch(
                    &task.id,
                    start,
                    &buffered,
                    state.directories,
                    state.total_size,
                    state.chunk_count,
                )?;
            }
            if ["paused", "remote_paused"].contains(&self.status_of(&task.id)?.as_str()) {
                self.wait_remote_resume(&task.id).await?;
            }
            if self.stopped(&task.id)? {
                self.flush_scan_buffer(task, state, first)?;

                return Ok(first);
            }
            if state.send_data {
                while let Some(result) = workers.try_join_next() {
                    match result.map_err(|e| AppError::Other(e.to_string()))? {
                        Ok(Some(files)) => {
                            state.pending_repairs = Some(files);
                            workers.abort_all();
                            while workers.join_next().await.is_some() {}
                            return Ok(first);
                        }
                        Ok(None) => {}
                        Err(error) => {
                            workers.abort_all();
                            while workers.join_next().await.is_some() {}
                            return Err(error);
                        }
                    }
                }
            }
        }
        // 收尾：把不足一个落库批次的剩余条目写库，游标推进到扫描终点。
        if !state.db_buffer.is_empty() {
            let start = state.db_buffer_start;
            let buffered = std::mem::take(&mut state.db_buffer);
            state.db_buffer_start = first;
            self.append_source_batch(
                &task.id,
                start,
                &buffered,
                state.directories,
                state.total_size,
                state.chunk_count,
            )?;
        }
        drop(file_tx);
        Ok(first)
    }
    pub fn start_task(self: &Arc<Self>, peers: Arc<PeerStore>, id: String) {
        if self.runtime(&id).active.swap(true, Ordering::SeqCst) {
            return;
        }
        let service = self.clone();
        tokio::spawn(async move {
            let run = async {
                let _permit = service
                    .scheduler
                    .clone()
                    .acquire_owned()
                    .await
                    .map_err(|e| AppError::Other(e.to_string()))?;
                let cooldown = Arc::new(AtomicI64::new(0));
                let mut attempt = 0u32;
                let mut state_session = None;
                loop {
                    if service.stopped(&id)? {
                        if ["paused", "remote_paused"].contains(&service.status_of(&id)?.as_str()) {
                            if !service.wait_remote_resume(&id).await? {
                                return Ok::<(), AppError>(());
                            }
                            continue;
                        }
                        return Ok(());
                    }
                    match service
                        .send_once(peers.clone(), &id, cooldown.clone(), &mut state_session)
                        .await
                    {
                        Ok(()) if service.status_of(&id)? == "queued" => continue,
                        Ok(())
                            if ["paused", "remote_paused"]
                                .contains(&service.status_of(&id)?.as_str()) =>
                        {
                            if !service.wait_remote_resume(&id).await? {
                                return Ok(());
                            }
                        }
                        Ok(()) => return Ok(()),
                        Err(err) => {
                            if matches!(err, AppError::Conflict(_))
                                && service
                                    .record(&id)?
                                    .source_issue
                                    .as_ref()
                                    .is_some_and(|i| i.accepted)
                            {
                                service.edit(&id, |t| t.status = "queued".into())?;
                                continue;
                            }
                            if ["paused", "remote_paused"]
                                .contains(&service.status_of(&id)?.as_str())
                            {
                                if !service.wait_remote_resume(&id).await? {
                                    return Ok(());
                                }
                                continue;
                            }
                            if service.stopped(&id)? {
                                return Ok(());
                            }
                            let retry = matches!(err, AppError::Io(_) | AppError::Other(_));
                            if !retry {
                                service.edit(&id, |task| {
                                    if ![
                                        "cancelled",
                                        "completed",
                                        "partial_completed",
                                        "rejected",
                                        "incompatible",
                                    ]
                                    .contains(&task.status.as_str())
                                    {
                                        task.status = "paused".into();
                                        task.error = Some(err.to_string());
                                    }
                                })?;
                                if !service.wait_remote_resume(&id).await? {
                                    return Ok(());
                                }
                                continue;
                            }
                            cooldown.store(i64::MAX, Ordering::Relaxed);
                            attempt = attempt.saturating_add(1);
                            service.edit(&id, |t| {
                                if t.status != "interrupted" {
                                    t.recovery_epoch = t.recovery_epoch.saturating_add(1);
                                }
                                if t.status != "interrupted" {
                                    t.status = "connecting".into();
                                }
                                t.error = Some(err.to_string());
                                t.event(format!(
                                    "Transfer connection lost. Retrying in {:?} (attempt {attempt})",
                                    crate::tuning::SEND_RETRY_DELAY
                                ));
                            })?;
                            tokio::time::sleep(crate::tuning::SEND_RETRY_DELAY).await;
                        }
                    }
                }
            };
            let result = tokio::select! {r=run=>r,_=service.shutdown.cancelled()=>Ok(())};
            if let Err(err) = result {
                let _ = service.edit(&id, |t| {
                    if ![
                        "cancelled",
                        "paused",
                        "completed",
                        "partial_completed",
                        "rejected",
                        "incompatible",
                    ]
                    .contains(&t.status.as_str())
                    {
                        t.status = "paused".into();
                        t.error = Some(err.to_string());
                        t.event("The device is temporarily offline. The task is paused; resume when it is online");
                    }
                });
            }
            // 任务结束（含暂停/取消/完成）：释放发送端读句柄，避免常驻占用。
            service.release_send_files(&id);
            // 终态（完成/取消/被拒）时整体释放运行期资源；暂停保留，续传时复用。
            let terminal = service
                .status_of(&id)
                .map(|status| {
                    [
                        "completed",
                        "cancelled",
                        "rejected",
                        "partial_completed",
                        "incompatible",
                    ]
                    .contains(&status.as_str())
                })
                .unwrap_or(false);
            if terminal {
                service.release_runtime(&id);
            } else {
                service.runtime(&id).active.store(false, Ordering::SeqCst);
            }
        });
    }
    fn stopped(&self, id: &str) -> AppResult<bool> {
        Ok([
            "paused",
            "remote_paused",
            "remote_offline",
            "offline",
            "cancelling",
            "cancelled",
            "rejected",
            "completed",
            "partial_completed",
            "incompatible",
            "finishing",
        ]
        .contains(&self.status_of(id)?.as_str()))
    }
    fn queue_for_file_repair(&self, id: &str, files: &[usize]) -> AppResult<()> {
        let task = self.record(id)?;
        if !super::recovery::processing(&task.status) || task.status == "finishing" {
            tracing::debug!(
                task = %id,
                status = %task.status,
                repair_files = files.len(),
                "Ignored a late file repair request for a task that is no longer active"
            );
            return Ok(());
        }
        let mut ranges = Vec::with_capacity(files.len());
        for file in files {
            let entry = task.manifest.entries.get(*file).ok_or_else(|| {
                AppError::BadRequest("Receiver requested an invalid file index".into())
            })?;
            let start = task.manifest.file_base(*file);
            ranges.push((
                start,
                start.saturating_add(entry.size.div_ceil(task.chunk_size) as usize),
            ));
        }
        let mut queued = false;
        self.edit(id, |task| {
            if !super::recovery::processing(&task.status) || task.status == "finishing" {
                return;
            }
            queued = true;
            task.completed.retain(|index| {
                !ranges
                    .iter()
                    .any(|(start, end)| index >= start && index < end)
            });
            task.completed_count = task.completed.len();
            task.completed_bytes = task
                .completed
                .iter()
                .filter_map(|index| task.manifest.chunk(*index))
                .map(|chunk| chunk.length as u64)
                .sum();
            task.status = "queued".into();
            task.error = None;
            task.event(format!(
                "Receiver requested retransmission of {} files",
                ranges.len()
            ));
        })?;
        if !queued {
            tracing::debug!(
                task = %id,
                repair_files = files.len(),
                "Ignored a file repair request that arrived after task completion"
            );
            return Ok(());
        }
        self.save_decision(id)?;
        Ok(())
    }
    async fn channel(
        &self,
        peers: &PeerStore,
        task: &TaskRecord,
        cooldown: &AtomicI64,
        prefer_requested_address: bool,
    ) -> AppResult<Channel> {
        self.channel_with_options(peers, task, cooldown, prefer_requested_address, false)
            .await
    }

    async fn channel_with_options(
        &self,
        peers: &PeerStore,
        task: &TaskRecord,
        cooldown: &AtomicI64,
        prefer_requested_address: bool,
        prefer_tcp: bool,
    ) -> AppResult<Channel> {
        let mut peer = peers.get(&task.peer_id)?;
        if prefer_requested_address {
            if let Some(address) = task.preferred_address.as_deref() {
                peer.endpoints.retain(|endpoint| {
                    crate::network::peers::endpoint_matches_address(endpoint, address)
                });
                if peer.endpoints.is_empty() {
                    return Err(AppError::NotFound(format!(
                        "Requested peer address is no longer available: {address}"
                    )));
                }
            }
        }
        let mut last = "No usable Endpoint".to_string();
        for endpoint in &peer.endpoints {
            match transport::connect(
                &self.app,
                endpoint,
                Some(&task.peer_id),
                prefer_tcp || chrono::Utc::now().timestamp() < cooldown.load(Ordering::Relaxed),
                task.allow_public,
            )
            .await
            {
                Ok(mut channel) => {
                    if let Err(quic_error) = transport::hello(&mut channel, &self.app).await {
                        if channel.kind != "quic" {
                            last = quic_error.to_string();
                            peers.failure(&task.peer_id, endpoint, last.clone());
                            continue;
                        }
                        tracing::warn!(
                            peer_id = %task.peer_id,
                            address = %endpoint.address,
                            error = %quic_error,
                            "QUIC HELLO/read failed; retry immediately over TCP"
                        );
                        cooldown.store(i64::MAX, Ordering::Relaxed);
                        let mut tcp_channel = match transport::connect(
                            &self.app,
                            endpoint,
                            Some(&task.peer_id),
                            true,
                            task.allow_public,
                        )
                        .await
                        {
                            Ok(channel) => channel,
                            Err(tcp_error) => {
                                last = format!(
                                    "QUIC read failed: {quic_error}; TCP fallback failed: {tcp_error}"
                                );
                                peers.failure(&task.peer_id, endpoint, last.clone());
                                continue;
                            }
                        };
                        if let Err(tcp_error) = transport::hello(&mut tcp_channel, &self.app).await
                        {
                            last = format!(
                                "QUIC read failed: {quic_error}; TCP HELLO failed: {tcp_error}"
                            );
                            peers.failure(&task.peer_id, endpoint, last.clone());
                            continue;
                        }
                        channel = tcp_channel;
                    }
                    peers.seen(&task.peer_id, endpoint);
                    self.edit(&task.id, |t| {
                        if t.transport.as_deref() != Some(channel.kind) {
                            t.event(format!(
                                "Using {} + TLS 1.3 via {}",
                                channel.kind.to_uppercase(),
                                endpoint.address
                            ));
                        }
                        t.transport = Some(channel.kind.into());
                    })?;
                    return Ok(channel);
                }
                Err(err) => {
                    last = err.to_string();
                    peers.failure(&task.peer_id, endpoint, last.clone());
                }
            }
        }
        Err(AppError::Other(last))
    }
    /// 补齐未完成的清单扫描（恢复/重试路径）。
    ///
    /// Offer 返回 `Ready` 才会走上面的流式扫描；接收端已经存在同名任务时返回
    /// 的是状态帧，扫描阶段被跳过，`scan_complete` 会一直是 false；小任务可能在
    /// 数据已传完后仍缺少最终清单摘要，大目录则无法结束清单。这里按持久化游标
    /// 继续读取剩余元数据，最后发送 `ManifestDone` 并落 `scan_complete`。
    async fn complete_source_scan(
        self: &Arc<Self>,
        control: &mut Channel,
        id: &str,
        peers: Arc<PeerStore>,
        cooldown: Arc<AtomicI64>,
    ) -> AppResult<()> {
        let task = self.record(id)?;
        if task.manifest.entries.is_empty() && task.sources.is_empty() {
            return Ok(());
        }
        let wire_id = task.wire_id.clone();
        let selected = task
            .sources
            .iter()
            .map(|root| root.path.clone())
            .collect::<Vec<_>>();
        let cursor = task.file_count;
        let last_path = task.scan_last_path.clone();
        let directories = task.directory_count;
        let total_size = task.total_size;
        let chunk_count = task.chunk_count;
        tracing::info!(task = %id, cursor, "Manifest scan is incomplete; continuing with remaining entries");
        self.edit(id, |t| {
            t.event(format!(
                "The receiver already has this task. Continuing the remaining manifest from entry {cursor}"
            ))
        })?;
        let cutoff = chrono::DateTime::parse_from_rfc3339(&task.created_at)
            .map(|t| t.timestamp_millis() as u64)
            .unwrap_or(u64::MAX);
        let scanner = tokio::task::spawn_blocking(move || {
            let mut scanner = source::SourceScanner::new(selected)?;
            scanner.set_cutoff(cutoff);
            scanner.resume_after(cursor, &last_path)?;
            Ok::<_, AppError>(scanner)
        })
        .await
        .map_err(|e| AppError::Other(e.to_string()))??;
        // 与全新发送共用同一段扫描循环（send_data=false：数据早已发出）。
        let mut stream = ScanStream {
            resume_manifest_at: cursor,
            send_data: false,
            entries: Vec::new(),
            chunk_count,
            total_size,
            directories,
            digest: ManifestDigest::new(),
            db_buffer: Vec::new(),
            db_buffer_start: cursor,
            pending_repairs: None,
        };
        let mut workers = tokio::task::JoinSet::new();
        let _ = self
            .stream_scan(
                control,
                &task,
                &mut stream,
                scanner,
                cursor,
                &mut workers,
                peers,
                cooldown,
            )
            .await?;
        if self.stopped(id)? {
            return Ok(());
        }
        let digest = self.record(id)?.manifest.digest();
        self.finish_source_scan(id, digest)?;
        let complete = self.record(id)?;
        let final_file_count = complete.manifest.entries.len();
        let final_total_size = complete.manifest.total();
        tracing::info!(
            task = %id,
            files = complete.file_count,
            total = complete.total_size,
            "Manifest scan completed with repaired entries"
        );
        // 结束帧的响应由调用方的 Poll 统一处理；这里只把错误向上抛。
        let _ = control
            .request(&Request::ManifestDone {
                id: wire_id,
                file_count: final_file_count,
                total_size: final_total_size,
                digest: complete.digest.clone(),
            })
            .await?;
        Ok(())
    }
    async fn next_streaming_payload(
        &self,
        task: &TaskRecord,
        file: usize,
        first_chunk: usize,
        entry: &super::model::FileEntry,
        next_local: &mut usize,
        end_local: usize,
    ) -> AppResult<Option<StreamingPayload>> {
        let chunk_count = entry.size.div_ceil(task.chunk_size) as usize;
        while *next_local < end_local.min(chunk_count) {
            let local_index = *next_local;
            *next_local += 1;
            let index = first_chunk + local_index;
            if self.is_completed(&task.id, index) {
                continue;
            }
            let offset = local_index as u64 * task.chunk_size;
            let length = task.chunk_size.min(entry.size - offset) as usize;
            let bytes = match self
                .read_chunk_entry(task, file, entry, offset, length)
                .await
            {
                Ok(bytes) => bytes,
                Err(error) => return Err(error),
            };
            let sha256 = task
                .verify_hash
                .then(|| format!("{:x}", Sha256::digest(&bytes)));
            return Ok(Some((index, offset, bytes, sha256)));
        }
        Ok(None)
    }

    async fn write_streaming_payload(
        channel: &mut Channel,
        task: &TaskRecord,
        file: usize,
        payload: &StreamingPayload,
    ) -> AppResult<()> {
        let (index, offset, bytes, sha256) = payload;
        channel
            .write_chunk(
                &Request::Chunk {
                    id: task.wire_id.clone(),
                    index: *index,
                    file,
                    offset: *offset,
                    length: bytes.len(),
                    sha256: sha256.clone(),
                },
                bytes,
            )
            .await
    }

    async fn send_streaming_file_with_parallel_connections(
        self: &Arc<Self>,
        channel: &mut Channel,
        peers: &PeerStore,
        cooldown: &AtomicI64,
        task: &TaskRecord,
        file: usize,
        first_chunk: usize,
        entry: &super::model::FileEntry,
    ) -> AppResult<Option<Vec<usize>>> {
        let chunk_count = entry.size.div_ceil(task.chunk_size) as usize;
        let large_single_file = task.file_count == 1
            && entry.size >= crate::tuning::LARGE_FILE_THRESHOLD
            && chunk_count >= 2;
        if large_single_file
            && channel.kind == "quic"
            && crate::tuning::large_file_prefers_tcp(channel.link_speed_bps)
        {
            let link_speed_bps = channel.link_speed_bps;
            match self
                .channel_with_options(peers, task, cooldown, true, true)
                .await
            {
                Ok(tcp_channel) => {
                    *channel = tcp_channel;
                    tracing::info!(
                        task = %task.id,
                        file,
                        link_speed_bps = ?link_speed_bps,
                        "Using TCP for a multi-gigabit route because prior QUIC runs did not fill the link"
                    );
                    return self
                        .send_parallel_connections_on_channel(
                            channel,
                            peers,
                            cooldown,
                            task,
                            file,
                            first_chunk,
                            entry,
                        )
                        .await;
                }
                Err(error) => tracing::warn!(
                    task = %task.id,
                    file,
                    %error,
                    "TCP could not be established on a multi-gigabit route; continuing over the existing QUIC channel"
                ),
            }
        }
        self.send_parallel_connections_on_channel(
            channel,
            peers,
            cooldown,
            task,
            file,
            first_chunk,
            entry,
        )
        .await
    }

    async fn send_parallel_connections_on_channel(
        self: &Arc<Self>,
        channel: &mut Channel,
        peers: &PeerStore,
        cooldown: &AtomicI64,
        task: &TaskRecord,
        file: usize,
        first_chunk: usize,
        entry: &super::model::FileEntry,
    ) -> AppResult<Option<Vec<usize>>> {
        let chunk_count = entry.size.div_ceil(task.chunk_size) as usize;
        let large_single_file = task.file_count == 1
            && entry.size >= crate::tuning::LARGE_FILE_THRESHOLD
            && chunk_count >= 2;
        let transport = channel.kind;
        if (transport != "quic" && transport != "tcp") || !large_single_file {
            return self
                .send_streaming_file(channel, task, file, first_chunk, entry)
                .await;
        }
        let link_speed_bps = channel.link_speed_bps;
        let connection_count = crate::tuning::large_file_connections(link_speed_bps);
        if chunk_count < connection_count * 2 {
            return self
                .send_streaming_file(channel, task, file, first_chunk, entry)
                .await;
        }

        // Poll switches the receiver to persistent framing before the data lanes
        // take over. FileEnd and the worker's final Poll reuse this connection.
        channel
            .request(&Request::Poll {
                id: task.wire_id.clone(),
            })
            .await?;
        let mut channels = Vec::with_capacity(connection_count);
        for _ in 0..connection_count {
            let prefer_tcp = transport == "tcp";
            match self
                .channel_with_options(peers, task, cooldown, true, prefer_tcp)
                .await
            {
                Ok(extra) if extra.kind == transport => channels.push(extra),
                Ok(_) => {
                    tracing::warn!(task = %task.id, file, transport, "Parallel connection negotiated a different transport; using the existing single connection");
                    return self
                        .send_streaming_file(channel, task, file, first_chunk, entry)
                        .await;
                }
                Err(error) => {
                    tracing::warn!(task = %task.id, file, transport, %error, "Could not open parallel data connections; using the existing single connection");
                    return self
                        .send_streaming_file(channel, task, file, first_chunk, entry)
                        .await;
                }
            }
        }

        tracing::info!(
            task = %task.id,
            file,
            transport,
            connections = connection_count,
            link_speed_bps = ?link_speed_bps,
            chunk_count,
            "Selected large-file parallelism from the route link speed"
        );
        let wave_window = crate::tuning::LARGE_FILE_CONNECTION_WINDOW.max(connection_count);
        let lane_window = (wave_window / connection_count).max(1);
        let mut channels = channels.into_iter().map(Some).collect::<Vec<_>>();
        // Advance in bounded waves. Each connection gets one contiguous slice
        // of the wave, so the receiver never buffers an unbounded gap while
        // later ranges outrun the first range.
        for wave_start in (0..chunk_count).step_by(wave_window) {
            let mut workers = tokio::task::JoinSet::new();
            for lane in 0..connection_count {
                let start = wave_start + lane * lane_window;
                let end = (start + lane_window).min(chunk_count);
                if start >= end {
                    continue;
                }
                let mut lane_channel = channels[lane]
                    .take()
                    .expect("parallel data lane retains its channel between waves");
                let service = Arc::clone(self);
                let task = task.clone();
                let entry = entry.clone();
                workers.spawn(async move {
                    let result = service
                        .send_streaming_file_range(
                            &mut lane_channel,
                            &task,
                            file,
                            first_chunk,
                            &entry,
                            start,
                            end,
                            lane_window,
                        )
                        .await;
                    (lane, lane_channel, result)
                });
            }
            while let Some(result) = workers.join_next().await {
                let (lane, lane_channel, result) = match result {
                    Ok(value) => value,
                    Err(error) => {
                        workers.abort_all();
                        while workers.join_next().await.is_some() {}
                        return Err(AppError::Other(error.to_string()));
                    }
                };
                channels[lane] = Some(lane_channel);
                match result {
                    Ok(Some(files)) => {
                        workers.abort_all();
                        while workers.join_next().await.is_some() {}
                        return Ok(Some(files));
                    }
                    Ok(None) => {}
                    Err(error) => {
                        workers.abort_all();
                        while workers.join_next().await.is_some() {}
                        return Err(error);
                    }
                }
            }
        }
        if !self.wait_remote_resume(&task.id).await? {
            return Ok(None);
        }
        channel
            .notify(&Request::FileEnd {
                id: task.wire_id.clone(),
                file,
            })
            .await?;
        Ok(None)
    }

    async fn send_streaming_file(
        self: &Arc<Self>,
        channel: &mut Channel,
        task: &TaskRecord,
        file: usize,
        first_chunk: usize,
        entry: &super::model::FileEntry,
    ) -> AppResult<Option<Vec<usize>>> {
        let chunk_count = entry.size.div_ceil(task.chunk_size) as usize;
        let result = self
            .send_streaming_file_range(
                channel,
                task,
                file,
                first_chunk,
                entry,
                0,
                chunk_count,
                crate::tuning::SEND_CHUNK_WINDOW,
            )
            .await?;
        if result.is_some() || !self.wait_remote_resume(&task.id).await? {
            return Ok(result);
        }
        channel
            .notify(&Request::FileEnd {
                id: task.wire_id.clone(),
                file,
            })
            .await?;
        Ok(None)
    }

    async fn send_streaming_file_range(
        self: &Arc<Self>,
        channel: &mut Channel,
        task: &TaskRecord,
        file: usize,
        first_chunk: usize,
        entry: &super::model::FileEntry,
        start_local: usize,
        end_local: usize,
        chunk_window: usize,
    ) -> AppResult<Option<Vec<usize>>> {
        if self.is_skipped(&task.id, file) {
            return Ok(None);
        }

        // Most small files fit in one chunk. A per-file prefetch task and its
        // channel cannot overlap any I/O in that case, so read and send the
        // single payload directly on the existing worker instead.
        if entry.size > 0 && entry.size <= task.chunk_size && start_local == 0 {
            let mut next_local = 0;
            if let Some(payload) = self
                .next_streaming_payload(task, file, first_chunk, entry, &mut next_local, end_local)
                .await?
            {
                loop {
                    if !self.wait_remote_resume(&task.id).await? {
                        return Ok(None);
                    }
                    Self::write_streaming_payload(channel, task, file, &payload).await?;
                    match channel.response().await? {
                        Response::Ack => {
                            if self.mark_sent_chunk_in_memory(
                                &task.id,
                                payload.0,
                                payload.2.len() as u64,
                            )? {
                                self.persist_sent_chunks(&task.id, &[payload.0])?;
                            }
                            break;
                        }
                        Response::Repair { files } => return Ok(Some(files)),
                        Response::State {
                            status, revision, ..
                        } if ["paused", "remote_paused"].contains(&status.as_str()) => {
                            if status == "paused" {
                                self.apply_remote_state(
                                    &task.peer_id,
                                    &task.wire_id,
                                    revision,
                                    "paused",
                                )
                                .await?;
                            }
                        }
                        Response::State { status, .. }
                            if ["cancelled", "rejected"].contains(&status.as_str()) =>
                        {
                            self.edit(&task.id, |record| record.status = status)?;
                            return Ok(None);
                        }
                        _ => {
                            return Err(AppError::Other(
                                "Unexpected response while sending a file".into(),
                            ));
                        }
                    }
                }
            }
            if !self.wait_remote_resume(&task.id).await? {
                return Ok(None);
            }
            channel
                .notify(&Request::FileEnd {
                    id: task.wire_id.clone(),
                    file,
                })
                .await?;
            return Ok(None);
        }

        let mut retries = VecDeque::<StreamingPayload>::new();
        let mut window_started = std::time::Instant::now();
        let mut window_bytes = 0u64;
        let mut window_chunks = 0usize;
        let mut prefetch_wait = std::time::Duration::ZERO;
        let mut network_write = std::time::Duration::ZERO;
        let mut response_wait = std::time::Duration::ZERO;
        let mut pending_ack_checkpoints = Vec::with_capacity(64);
        // Read-ahead runs independently from the network loop. The queue is
        // deliberately small: it overlaps sequential disk reads with TCP/TLS
        // writes without buffering a substantial fraction of a large file.
        let (payload_tx, mut payload_rx) =
            tokio::sync::mpsc::channel::<AppResult<StreamingPayload>>(4);
        let mut prefetch = tokio::task::JoinSet::new();
        let service = Arc::clone(self);
        let task_for_read = task.clone();
        let entry_for_read = entry.clone();
        prefetch.spawn(async move {
            let mut next_local = start_local;
            loop {
                let payload = match service
                    .next_streaming_payload(
                        &task_for_read,
                        file,
                        first_chunk,
                        &entry_for_read,
                        &mut next_local,
                        end_local,
                    )
                    .await
                {
                    Ok(Some(payload)) => payload,
                    Ok(None) => break,
                    Err(error) => {
                        let _ = payload_tx.send(Err(error)).await;
                        break;
                    }
                };
                if payload_tx.send(Ok(payload)).await.is_err() {
                    return Ok::<(), AppError>(());
                }
            }
            Ok::<(), AppError>(())
        });
        loop {
            if !self.wait_remote_resume(&task.id).await? {
                prefetch.abort_all();
                return Ok(None);
            }
            let mut inflight = VecDeque::with_capacity(crate::tuning::SEND_CHUNK_WINDOW);
            while inflight.len() < chunk_window {
                let payload = if let Some(retry) = retries.pop_front() {
                    Some(retry)
                } else {
                    let waiting = std::time::Instant::now();
                    match payload_rx.recv().await {
                        Some(Ok(payload)) => {
                            prefetch_wait += waiting.elapsed();
                            Some(payload)
                        }
                        Some(Err(error)) => {
                            prefetch_wait += waiting.elapsed();
                            return Err(self.source_read_failed(channel, task, file, error).await);
                        }
                        None => {
                            prefetch_wait += waiting.elapsed();
                            None
                        }
                    }
                };
                let Some(payload) = payload else {
                    break;
                };
                let writing = std::time::Instant::now();
                Self::write_streaming_payload(channel, task, file, &payload).await?;
                network_write += writing.elapsed();
                inflight.push_back(payload);
            }
            if inflight.is_empty() {
                if payload_rx.is_closed() && retries.is_empty() {
                    break;
                }
                continue;
            }

            // Keep a bounded sliding window in flight: after each ACK, replenish
            // one chunk immediately instead of waiting for the slowest ACK in a batch.
            let mut retry_batch = Vec::new();
            let mut repair = None;
            let mut cancelled = false;
            let mut stop_refilling = false;
            while let Some(payload) = inflight.pop_front() {
                let waiting = std::time::Instant::now();
                let response = channel.response().await?;
                response_wait += waiting.elapsed();
                let index = payload.0;
                match response {
                    Response::Repair { files } => {
                        repair = Some(files);
                        stop_refilling = true;
                    }
                    Response::Ack => {
                        if self.mark_sent_chunk_in_memory(
                            &task.id,
                            index,
                            payload.2.len() as u64,
                        )? {
                            pending_ack_checkpoints.push(index);
                        }
                        window_bytes = window_bytes.saturating_add(payload.2.len() as u64);
                        window_chunks += 1;
                    }
                    Response::State {
                        status, revision, ..
                    } if ["paused", "remote_paused"].contains(&status.as_str()) => {
                        if status == "paused" {
                            self.apply_remote_state(
                                &task.peer_id,
                                &task.wire_id,
                                revision,
                                "paused",
                            )
                            .await?;
                        }
                        retry_batch.push(payload);
                        stop_refilling = true;
                    }
                    Response::State { status, .. }
                        if ["cancelled", "rejected"].contains(&status.as_str()) =>
                    {
                        self.edit(&task.id, |record| record.status = status)?;
                        cancelled = true;
                        stop_refilling = true;
                    }
                    _ => {
                        return Err(AppError::Other(
                            "Unexpected response while sending a file".into(),
                        ))
                    }
                }
                if window_chunks >= 64 {
                    self.persist_sent_chunks(&task.id, &pending_ack_checkpoints)?;
                    pending_ack_checkpoints.clear();
                    tracing::info!(
                        task = %task.id,
                        file,
                        bytes = window_bytes,
                        elapsed_ms = window_started.elapsed().as_millis() as u64,
                        prefetch_wait_ms = prefetch_wait.as_millis() as u64,
                        network_write_ms = network_write.as_millis() as u64,
                        response_wait_ms = response_wait.as_millis() as u64,
                        "Large-file transfer timing"
                    );
                    window_started = std::time::Instant::now();
                    window_bytes = 0;
                    window_chunks = 0;
                    prefetch_wait = std::time::Duration::ZERO;
                    network_write = std::time::Duration::ZERO;
                    response_wait = std::time::Duration::ZERO;
                }
                if !stop_refilling {
                    let next = if let Some(retry) = retries.pop_front() {
                        Some(retry)
                    } else {
                        let waiting = std::time::Instant::now();
                        match payload_rx.recv().await {
                            Some(Ok(payload)) => {
                                prefetch_wait += waiting.elapsed();
                                Some(payload)
                            }
                            Some(Err(error)) => {
                                prefetch_wait += waiting.elapsed();
                                return Err(self
                                    .source_read_failed(channel, task, file, error)
                                    .await);
                            }
                            None => {
                                prefetch_wait += waiting.elapsed();
                                None
                            }
                        }
                    };
                    if let Some(next) = next {
                        let writing = std::time::Instant::now();
                        Self::write_streaming_payload(channel, task, file, &next).await?;
                        network_write += writing.elapsed();
                        inflight.push_back(next);
                    }
                }
            }
            self.persist_sent_chunks(&task.id, &pending_ack_checkpoints)?;
            pending_ack_checkpoints.clear();
            if let Some(files) = repair {
                prefetch.abort_all();
                return Ok(Some(files));
            }
            if cancelled {
                prefetch.abort_all();
                return Ok(None);
            }
            if !retry_batch.is_empty() {
                if !self.wait_remote_resume(&task.id).await? {
                    prefetch.abort_all();
                    return Ok(None);
                }
                for retry in retry_batch.into_iter().rev() {
                    retries.push_front(retry);
                }
            }
        }
        if !self.wait_remote_resume(&task.id).await? {
            prefetch.abort_all();
            return Ok(None);
        }
        if window_chunks > 0 {
            tracing::info!(
                task = %task.id,
                file,
                bytes = window_bytes,
                elapsed_ms = window_started.elapsed().as_millis() as u64,
                prefetch_wait_ms = prefetch_wait.as_millis() as u64,
                network_write_ms = network_write.as_millis() as u64,
                response_wait_ms = response_wait.as_millis() as u64,
                "Large-file transfer timing"
            );
        }
        self.persist_sent_chunks(&task.id, &pending_ack_checkpoints)?;
        if let Some(stats) = channel.quic_connection_stats() {
            tracing::info!(task = %task.id, file, ?stats, "QUIC connection statistics after file payload");
        }
        prefetch.abort_all();
        Ok(None)
    }
    async fn wait_remote_resume(&self, id: &str) -> AppResult<bool> {
        let runtime = self.runtime(id);
        let mut updates = runtime.state_updates.subscribe();
        loop {
            match self.status_of(id)?.as_str() {
                "paused" | "remote_paused" | "waiting" | "finishing" => {}
                "interrupted" => {
                    return Err(AppError::Other("Transfer task was interrupted".into()))
                }
                "offline" | "remote_offline" | "cancelled" | "cancelling" | "rejected"
                | "completed" | "partial_completed" | "incompatible" => return Ok(false),
                _ => return Ok(true),
            }
            tokio::select! {
                _ = self.shutdown.cancelled() => return Ok(false),
                changed = updates.changed() => { changed.map_err(|_| AppError::Other("Task state event stream closed".into()))?; }
            }
        }
    }
    async fn send_once(
        self: &Arc<Self>,
        peers: Arc<PeerStore>,
        id: &str,
        cooldown: Arc<AtomicI64>,
        state_session: &mut Option<crate::network::state::StateSession>,
    ) -> AppResult<()> {
        let mut task = self.edit(id, |t| {
            t.status = "connecting".into();
            t.error = None;
        })?;
        let mut control = self.channel(&peers, &task, &cooldown, true).await?;
        let prefer_tcp_for_files = crate::tuning::small_file_prefers_tcp(control.link_speed_bps);
        if prefer_tcp_for_files {
            tracing::info!(
                task = %task.wire_id,
                link_speed_bps = ?control.link_speed_bps,
                "Using TCP data channels for small files on a multi-gigabit route"
            );
        }
        if let Some(issue) = task
            .source_issue
            .clone()
            .filter(|issue| issue.accepted && issue.kind == "changed")
        {
            let mut entry = task.manifest.entries[issue.file].clone();
            let path = source::source_path_from_roots(&task.sources, &entry.path)?;
            let meta = std::fs::metadata(path)?;
            entry.size = meta.len();
            entry.modified_ms = source::modified(&meta);
            self.replace_file_entry(id, issue.file, entry)?;
            task = self.record(id)?;
        }

        // 先用摘要 + 指纹建立接收任务：重复 Offer 返回当前状态，`Ready` 表示需继续发分片清单。
        let mut offer_summary = task.manifest.offer_summary();
        offer_summary.streaming = true;
        // 首次扫描的汇总只用于接收端进度展示；逐文件清单仍只发送路径。
        offer_summary.file_count = task.scan_progress_count.max(task.file_count);
        offer_summary.directory_count = task.scan_progress_directories.max(task.directory_count);
        offer_summary.total_size = task.total_size;
        offer_summary.chunk_count = 0;
        offer_summary.digest.clear();
        offer_summary.top_level_fingerprint = task.top_level_fingerprint.clone();
        let mut state = control
            .request(&Request::Offer {
                id: task.wire_id.clone(),
                summary: offer_summary,
            })
            .await?;
        if let Err(err) = control
            .request(&Request::Reconnect {
                id: task.wire_id.clone(),
            })
            .await
        {
            tracing::warn!(task = %task.wire_id, error = %err, "Failed to send automatic recovery signal; will continue recovery through the Offer/resume handshake");
        }
        if self.record(id)?.resume_requested {
            let _ = control
                .request(&Request::Resume {
                    id: task.wire_id.clone(),
                })
                .await;
            state = control
                .request(&Request::Poll {
                    id: task.wire_id.clone(),
                })
                .await?;
            self.edit(id, |record| record.resume_requested = false)?;
        }
        if state_session
            .as_ref()
            .map_or(true, |session| session.is_finished())
        {
            *state_session = None;
            let mut state_channel = self.channel(&peers, &task, &cooldown, true).await?;
            if !matches!(
                state_channel
                    .request(&Request::WatchTask {
                        id: task.wire_id.clone(),
                        revision: task.remote_state_revision,
                    })
                    .await?,
                Response::Ack
            ) {
                return Err(AppError::Other(
                    "Receiver did not acknowledge the task state subscription".into(),
                ));
            }
            *state_session = Some(crate::network::state::spawn(
                state_channel,
                self.clone(),
                peers.clone(),
                id.to_string(),
                0,
            ));
        }
        let mut resume_manifest_at = 0usize;
        state = match state {
            Response::ManifestResume { next_index } => {
                resume_manifest_at = next_index;
                Response::Ready
            }
            other => other,
        };
        if !matches!(&state, Response::Ready) {
            self.edit(id, |t| {
                t.event(
                    "The receiver already has this task. Synchronizing status before completing the manifest",
                )
            })?;
        }
        let mut streaming_workers = tokio::task::JoinSet::new();
        if matches!(state, Response::Ready) {
            let mut entries = task.manifest.entries.clone();
            let mut digest = ManifestDigest::new();
            let mut total_size = 0u64;
            let mut directories = 0usize;
            let mut chunk_count = 0usize;
            for entry in &entries {
                digest.update(entry);
                total_size = total_size.saturating_add(entry.size);
                directories += usize::from(entry.directory);
                if !entry.directory && entry.size > 0 {
                    chunk_count += entry.size.div_ceil(task.chunk_size) as usize;
                }
            }
            for (page_index, page) in entries
                .get(resume_manifest_at.min(entries.len())..)
                .unwrap_or_default()
                .chunks(MANIFEST_PAGE)
                .enumerate()
            {
                let first = resume_manifest_at + page_index * MANIFEST_PAGE;
                let requested = std::time::Instant::now();
                let response = control
                    .request(&Request::ManifestChunk {
                        id: task.wire_id.clone(),
                        first,
                        entries: page.iter().map(super::model::wire_manifest_path).collect(),
                    })
                    .await?;
                let elapsed = requested.elapsed();
                if elapsed >= crate::tuning::SLOW_REQUEST_WARN {
                    tracing::warn!(
                        task = %task.wire_id,
                        first,
                        entries = page.len(),
                        elapsed_ms = elapsed.as_millis() as u64,
                        "Receiver is taking a long time to process manifest chunks"
                    );
                } else {
                    tracing::info!(
                        task = %task.wire_id,
                        first,
                        entries = page.len(),
                        elapsed_ms = elapsed.as_millis() as u64,
                        "Manifest chunk confirmed"
                    );
                }
                match response {
                    Response::ManifestAck => {}
                    Response::State { status, .. }
                        if ["cancelled", "rejected"].contains(&status.as_str()) =>
                    {
                        self.edit(id, |t| t.status = status)?;
                        return Ok(());
                    }
                    _ => {
                        return Err(AppError::Other(
                            "Receiver did not confirm the top-level manifest".into(),
                        ))
                    }
                }
            }

            if ["paused", "remote_paused"].contains(&self.status_of(id)?.as_str()) {
                self.wait_remote_resume(id).await?;
            }
            if self.stopped(id)? {
                return Ok(());
            }
            let selected = task.sources.iter().map(|root| root.path.clone()).collect();
            let roots_count = entries.len();
            let last_root = entries
                .last()
                .map(|entry| entry.path.clone())
                .unwrap_or_default();
            tracing::info!(task = %task.wire_id, roots = roots_count, "Manifest phase: top-level entries sent; continuing directory scan");
            let cutoff = chrono::DateTime::parse_from_rfc3339(&task.created_at)
                .map(|t| t.timestamp_millis() as u64)
                .unwrap_or(u64::MAX);
            let scanner = tokio::task::spawn_blocking(move || {
                let mut scanner = source::SourceScanner::new(selected)?;
                scanner.set_cutoff(cutoff);
                scanner.resume_after(roots_count, &last_root)?;
                Ok::<_, AppError>(scanner)
            })
            .await
            .map_err(|e| AppError::Other(e.to_string()))??;
            tracing::info!(task = %task.wire_id, "Manifest phase: scanner is ready; reading metadata as files are sent");
            // 与"补齐剩余扫描"共用同一段循环：这里 send_data=true（边扫边传）。
            let mut stream = ScanStream {
                resume_manifest_at,
                send_data: true,
                entries: std::mem::take(&mut entries),
                chunk_count,
                total_size,
                directories,
                digest,
                db_buffer: Vec::new(),
                db_buffer_start: roots_count,
                pending_repairs: None,
            };
            let first = self
                .stream_scan(
                    &mut control,
                    &task,
                    &mut stream,
                    scanner,
                    roots_count,
                    &mut streaming_workers,
                    peers.clone(),
                    cooldown.clone(),
                )
                .await?;
            if let Some(files) = stream.pending_repairs {
                self.queue_for_file_repair(id, &files)?;
                return Ok(());
            }
            if ["paused", "remote_paused"].contains(&self.status_of(id)?.as_str()) {
                self.wait_remote_resume(id).await?;
            }
            if self.stopped(id)? {
                return Ok(());
            }
            let ScanStream {
                entries, digest, ..
            } = stream;
            let final_digest = digest.finish();
            let manifest = Manifest::new(entries, task.chunk_size, task.verify_hash);
            manifest.validate()?;
            drop(manifest);
            tracing::info!(task = %task.wire_id, entries = first, "Manifest phase: scan ended; sending manifest end frame");
            self.finish_source_scan(id, final_digest)?;
            task = self.record(id)?;
            let final_file_count = task.manifest.entries.len();
            let final_total_size = task.manifest.total();
            state = control
                .request(&Request::ManifestDone {
                    id: task.wire_id.clone(),
                    file_count: final_file_count,
                    total_size: final_total_size,
                    digest: task.digest.clone(),
                })
                .await?;
        }
        // The receiver may have restarted while the path manifest was still
        // streaming. Its recovery map can then contain file indexes beyond
        // the sender's currently persisted manifest. Resume and finish the
        // manifest first so both sides validate recovery indexes against the
        // same complete file list.
        task = self.record(id)?;
        if let Response::RecoveryFiles { epoch, files } = control
            .request(&Request::RecoveryProbe {
                id: task.wire_id.clone(),
                epoch: task.recovery_epoch,
            })
            .await?
        {
            let mut repair = Vec::new();
            for (file, remote_size) in files {
                let entry = task.manifest.entries.get(file).ok_or_else(|| {
                    AppError::BadRequest("Invalid file index in recovery response".into())
                })?;
                let manifest_size = entry.size.to_string();
                if remote_size.as_deref() != Some(manifest_size.as_str()) {
                    repair.push(file);
                }
            }
            if !matches!(
                control
                    .request(&Request::RecoveryAck {
                        id: task.wire_id.clone(),
                        epoch,
                        repair: repair.clone()
                    })
                    .await?,
                Response::Ack
            ) {
                return Err(AppError::Conflict(
                    "Receiver did not acknowledge the recovery response".into(),
                ));
            }
            if !repair.is_empty() {
                self.queue_for_file_repair(id, &repair)?;
                return Ok(());
            }
        }
        loop {
            if !task.scan_complete
                && matches!(
                    &state,
                    Response::State { status, .. }
                        if ["accepted", "transferring", "completed"].contains(&status.as_str())
                )
            {
                self.complete_source_scan(&mut control, id, peers.clone(), cooldown.clone())
                    .await?;
                task = self.record(id)?;
                state = control
                    .request(&Request::Poll {
                        id: task.wire_id.clone(),
                    })
                    .await?;
                continue;
            }
            if ["paused", "remote_paused"].contains(&self.status_of(id)?.as_str()) {
                if !self.wait_remote_resume(id).await? {
                    return Ok(());
                }
                state = control
                    .request(&Request::Poll {
                        id: task.wire_id.clone(),
                    })
                    .await?;
            }
            if self.stopped(id)? {
                return Ok(());
            }
            match state {
                Response::State {
                    status, completed, ..
                } if ["accepted", "transferring", "completed"].contains(&status.as_str()) => {
                    if !streaming_workers.is_empty() && status != "completed" {
                        self.edit(id, |record| {
                            if ["queued", "connecting", "waiting"].contains(&record.status.as_str())
                            {
                                record.status = "transferring".into();
                            }
                        })?;
                        while let Some(result) = streaming_workers.join_next().await {
                            match result.map_err(|e| AppError::Other(e.to_string()))? {
                                Ok(Some(files)) => {
                                    self.queue_for_file_repair(id, &files)?;
                                    return Ok(());
                                }
                                Ok(None) => {}
                                Err(error) => return Err(error),
                            }
                        }
                        self.flush_sent_chunks(id)?;
                        task = self.record(id)?;
                        state = control
                            .request(&Request::Poll {
                                id: task.wire_id.clone(),
                            })
                            .await?;
                        continue;
                    }
                    let count = task.manifest.chunk_count().max(task.chunk_count);
                    if let Some(last) = completed.max().filter(|last| *last >= count) {
                        return Err(AppError::BadRequest(format!(
                    "Peer reported completed chunks beyond the local manifest (maximum chunk {last}, manifest chunks {count})"
                )));
                    }
                    self.edit(id, |t| {
                        // 接收端的 completed 是已经落盘并持久化的权威进度。
                        // 发送端本地记录的是收到 Ack 的块；接收端可能在 Ack 后写盘失败，
                        // 若只做并集，发送端会把该块永久视为完成，进度 100% 后提交就会
                        // 一直报「仍有未提交 Chunk」。因此每次开始发送/续传时必须对齐，
                        // 丢弃接收端尚未确认落盘的本地完成记录，让这些块重新进入发送队列。
                        t.completed = completed.iter().collect();
                        t.completed_count = t.completed.len();
                        t.completed_bytes = t
                            .completed
                            .iter()
                            .filter_map(|index| t.manifest.chunk(*index))
                            .filter(|chunk| !t.skipped_files.contains(&chunk.file))
                            .map(|chunk| chunk.length as u64)
                            .sum();
                        t.status = if status == "completed" {
                            "completed"
                        } else {
                            "transferring"
                        }
                        .into();
                    })?;
                    if status == "completed" {
                        return Ok(());
                    }
                    break;
                }
                Response::State { status, .. }
                    if ["rejected", "cancelled"].contains(&status.as_str()) =>
                {
                    self.edit(id, |t| {
                        if !["cancelled", "rejected"].contains(&t.status.as_str()) {
                            let cancelled = status == "cancelled";
                            t.status = status;
                            t.event(if cancelled {
                                "The receiver cancelled the task"
                            } else {
                                "The receiver declined the task"
                            });
                        }
                    })?;
                    return Ok(());
                }
                Response::State { status, .. }
                    if ["waiting", "paused", "interrupted"].contains(&status.as_str()) =>
                {
                    self.edit(id, |t| {
                        if !t.resume_requested {
                            t.status = match status.as_str() {
                                "paused" => "remote_paused",
                                "interrupted" => "interrupted",
                                _ => "waiting",
                            }
                            .into();
                        }
                        t.event(if status == "paused" {
                            "The receiver paused the task. Waiting for it to resume"
                        } else {
                            "Waiting for the receiver to continue"
                        });
                    })?;
                    if self.wait_remote_resume(id).await? {
                        self.edit(id, |task| task.resume_requested = false)?;
                        state = control
                            .request(&Request::Poll {
                                id: task.wire_id.clone(),
                            })
                            .await?;
                    } else {
                        return Ok(());
                    }
                }
                // 接收端仍停留在"发送方已暂停"的旧认知，而本地已经在传输：
                // 直接重新下发 Resume 让对端回到接收态。这里不能报错，也不能
                // 等对端的状态事件——事件可能已在这次重连中丢失。
                Response::State { status, .. } if status == "remote_paused" => {
                    self.edit(id, |t| {
                        t.event(
                            "The receiver has not received the resume notice. Synchronizing again",
                        )
                    })?;
                    state = control
                        .request(&Request::Resume {
                            id: task.wire_id.clone(),
                        })
                        .await?;
                }
                _ => return Err(AppError::Other("Unexpected receiver state response".into())),
            }
        }
        let chunks = task.manifest.chunks();
        // 按清单顺序分组。同一文件的块按偏移发送，不需要缓存整文件或随机写盘。
        let mut pending_by_file = BTreeMap::<usize, VecDeque<(usize, super::model::Chunk)>>::new();
        let mut first_chunk_by_file = vec![0usize; task.manifest.entries.len()];
        let mut next_chunk_index = 0usize;
        for (file, entry) in task.manifest.entries.iter().enumerate() {
            first_chunk_by_file[file] = next_chunk_index;
            if !entry.directory {
                pending_by_file.entry(file).or_default();
                next_chunk_index =
                    next_chunk_index.saturating_add(entry.size.div_ceil(task.chunk_size) as usize);
            }
        }
        for (index, chunk) in chunks.iter().enumerate() {
            if !self.is_completed(id, index) {
                pending_by_file
                    .entry(chunk.file)
                    .or_default()
                    .push_back((index, *chunk));
            }
        }
        let pending = pending_by_file.into_iter().collect::<VecDeque<_>>();
        // 文件之间并发传输，单个文件仍由一个 worker 按块偏移顺序发送。
        // 将连接数随活动发送任务数分摊，避免多任务同时发送时压满会话上限。
        let active_sends = crate::tuning::MAX_ACTIVE_SENDS
            .saturating_sub(self.scheduler.available_permits())
            .max(1);
        let per_task_workers = (crate::tuning::SEND_WORKER_BUDGET / active_sends)
            .clamp(1, crate::tuning::SEND_WORKER_BUDGET);
        let concurrency = pending.len().min(per_task_workers);
        let queue = Arc::new(Mutex::new(pending));
        let first_chunk_by_file = Arc::new(first_chunk_by_file);
        let mut workers = tokio::task::JoinSet::new();
        for _ in 0..concurrency {
            let service = self.clone();
            let peers = peers.clone();
            let task = task.clone();
            let cooldown = cooldown.clone();
            let queue = queue.clone();
            let first_chunk_by_file = first_chunk_by_file.clone();
            let prefer_tcp = prefer_tcp_for_files;
            workers.spawn(async move {
                let mut channel = service
                    .channel_with_options(&peers, &task, &cooldown, true, prefer_tcp)
                    .await?;
                loop {
                    if !service.wait_remote_resume(&task.id).await? {
                        return Ok::<_, AppError>(None);
                    }
                    let Some((file, _file_chunks)) = queue.lock().await.pop_front() else {
                        break;
                    };
                    if service.is_skipped(&task.id, file) {
                        continue;
                    }
                    let entry = task.manifest.entries.get(file).ok_or_else(|| {
                        AppError::Other("Manifest entry is missing during send".into())
                    })?;
                    let first_chunk = first_chunk_by_file.get(file).copied().ok_or_else(|| {
                        AppError::Other("Manifest chunk offset is missing during send".into())
                    })?;
                    if let Some(files) = service
                        .send_streaming_file_with_parallel_connections(
                            &mut channel,
                            &peers,
                            &cooldown,
                            &task,
                            file,
                            first_chunk,
                            entry,
                        )
                        .await?
                    {
                        return Ok(Some(files));
                    }
                }
                let _ = channel
                    .request(&Request::Poll {
                        id: task.wire_id.clone(),
                    })
                    .await?;
                Ok(None)
            });
        }
        let mut repair_requested = None;
        while let Some(result) = workers.join_next().await {
            match result.map_err(|e| AppError::Other(e.to_string()))? {
                Ok(Some(files)) => {
                    repair_requested = Some(files);
                    workers.abort_all();
                    while workers.join_next().await.is_some() {}
                    break;
                }
                Ok(None) => {}
                Err(err) => {
                    workers.abort_all();
                    while workers.join_next().await.is_some() {}
                    return Err(err);
                }
            }
        }
        self.flush_sent_chunks(id)?;
        if let Some(files) = repair_requested {
            self.queue_for_file_repair(id, &files)?;
            return Ok(());
        }
        loop {
            if !self.wait_remote_resume(id).await? {
                return Ok(());
            }
            match control
                .request(&Request::Commit {
                    id: task.wire_id.clone(),
                })
                .await?
            {
                Response::Repair { files } => {
                    if files.is_empty() {
                        return Err(AppError::Conflict(
                            "Receiver requested an empty file repair list".into(),
                        ));
                    }
                    self.queue_for_file_repair(id, &files)?;
                    return Ok(());
                }
                Response::Ack => {
                    self.edit(id, |t| {
                        t.status = "completed".into();
                        t.error = None;
                        t.event("Received the receiver’s file-write receipt");
                    })?;
                    return Ok(());
                }
                Response::State {
                    status, revision, ..
                } if ["paused", "remote_paused", "accepted", "transferring"]
                    .contains(&status.as_str()) =>
                {
                    if status == "paused" {
                        self.apply_remote_state(&task.peer_id, &task.wire_id, revision, "paused")
                            .await?;
                    }
                    if ["paused", "remote_paused"].contains(&status.as_str()) {
                        if !self.wait_remote_resume(id).await? {
                            return Ok(());
                        }
                        continue;
                    }
                    // 提交可能要对几十万文件做 rename，接收端会持续报告 transferring；
                    // 这里必须继续等待回执，不能当成错误结束。
                    self.edit(id, |t| {
                        if t.status == "waiting" {
                            t.status = "transferring".into();
                        }
                    })?;
                    tokio::time::sleep(crate::tuning::SEND_POLL_INTERVAL).await;
                }
                Response::State { status, .. }
                    if ["cancelled", "rejected"].contains(&status.as_str()) =>
                {
                    self.edit(id, |t| t.status = status)?;
                    return Ok(());
                }
                _ => {
                    return Err(AppError::Other(
                        "Receiver has not finished committing the file".into(),
                    ))
                }
            }
        }
    }
}

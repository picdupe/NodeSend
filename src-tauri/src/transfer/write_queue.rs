//! 接收端写入队列与后台写入任务。
//!
//! 目的：把「接收网络块」与「写盘」解耦，让机械盘获得连续、按偏移顺序的写入流，
//! 且不把磁盘延迟带进 ACK 往返路径。
//!
//! 数据经内存队列顺序写入目标暂存文件。
//!
//! 结构：
//! - `WriteCommand`：数据块或文件结束标记；两者按任务与文件分流到同一 lane。
//! - `QUEUE_CHUNKS`：有界队列容量；满时接收路径 `send().await` 背压等待。
//! - 多个写入 lane：按任务与文件固定分流，同一文件始终在同一 lane 顺序写入；
//!   FileEnd 排在该文件的数据块之后，写完这个文件就立即发布到最终路径。
//!
//! 恢复与完整性：
//! - 网络块校验（若启用）在内存数据上完成；确认收到后只登记在 `TaskRuntime`；
//! - 块写盘只更新内存状态；文件写完后立即发布，整个任务提交时统一检查文件元数据；
//! - 暂停期间已确认块继续排空，进程内恢复时可复用内存收到状态；
//! - 进程重启后，部分文件按 manifest 从头覆盖重传；已发布文件按文件数和元数据恢复。

use super::{paths, TransferService};
#[cfg(target_os = "android")]
use crate::error::AppError;
use crate::error::AppResult;
#[cfg(target_os = "android")]
use std::os::fd::FromRawFd;
use std::{
    collections::{BTreeMap, HashMap},
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::{AsyncSeekExt, AsyncWriteExt},
    sync::{mpsc, Mutex as AsyncMutex},
};

/// 有界写入队列容量（单位：块）。见 [`crate::tuning::QUEUE_CHUNKS`]。
pub(crate) const QUEUE_CHUNKS: usize = crate::tuning::QUEUE_CHUNKS;

/// 入队等待上限：队列满时最多等这么久（等待期间不持有任务锁）。
/// 超过则返回可诊断错误，避免慢盘把会话无限期挂住、进而耗尽连接许可。
pub(crate) const QUEUE_WAIT_TIMEOUT: Duration = crate::tuning::QUEUE_WAIT_TIMEOUT;

const LANES: usize = crate::tuning::RECEIVE_WRITE_LANES;
const LANE_QUEUE_CHUNKS: usize = 2;

/// 后台任务巡检间隔：继续写入已到达的连续块并检查文件是否完整。
const TICK: Duration = crate::tuning::WRITE_TICK;

/// 队列中的单个待写入块。
pub(crate) struct PendingChunk {
    pub task_id: String,
    pub file: usize,
    pub index: usize,
    pub offset: u64,
    pub data: Vec<u8>,
}

/// FileEnd marker shares the same per-file lane as chunks, so publication can
/// happen as soon as all preceding writes for that file have drained.
pub(crate) enum WriteCommand {
    Chunk(PendingChunk),
    FileEnd { task_id: String, file: usize },
}

/// 单个文件的待写缓冲。
struct FileBuffer {
    /// 已到达但尚未写入的块，按偏移排序（同时天然完成按偏移去重）。
    ready: BTreeMap<u64, PendingChunk>,
    /// 期望的下一个连续写入偏移，用于识别乱序缺口。
    next_offset: u64,
    handle: Arc<AsyncMutex<tokio::fs::File>>,
}

/// 已入队（已向发送端 Ack）的块是否应放弃落盘。
///
/// 暂停**不丢弃**已收块：这些块已对发送端确认，发送端据此记为完成；若在此丢弃，
/// 接收端会永久缺失这些块而发送端不会重传（发送端以 Ack 为准），导致提交时报
/// 「仍有未提交 Chunk」。暂停期间 `receive_chunk` 已拒绝新块，因此不会新增。
/// 只有取消 / 拒绝 / 完成等终态才放弃这些块。
fn abandon(status: &str) -> bool {
    [
        "cancelling",
        "cancelled",
        "rejected",
        "completed",
        "partial_completed",
        "incompatible",
    ]
    .contains(&status)
}

/// 取已登记的共享文件句柄（复用任务运行期资源里的句柄，避免重复 open）。
fn reused_handle(
    service: &Arc<TransferService>,
    task_id: &str,
    file: usize,
) -> Option<Arc<AsyncMutex<tokio::fs::File>>> {
    let runtime = service.runtime_if_exists(task_id)?;
    let handle = crate::locks::lock(&runtime.receive_files)
        .get(&file)
        .cloned();
    handle
}

/// 后台写入器：独占持有全部文件的待写缓冲，因此同文件写入天然不会交叉。
#[derive(Default)]
struct Writer {
    files: HashMap<(String, usize), FileBuffer>,
}

/// 按任务与文件分流到有界 lane。每个 lane 独占自己的文件缓冲；lane 之间并行。
pub(crate) fn spawn(service: Arc<TransferService>, mut rx: mpsc::Receiver<WriteCommand>) {
    tokio::spawn(async move {
        let mut lane_senders = Vec::with_capacity(LANES);
        let mut workers = tokio::task::JoinSet::new();
        for _ in 0..LANES {
            let (tx, mut lane_rx) = mpsc::channel::<WriteCommand>(LANE_QUEUE_CHUNKS);
            lane_senders.push(tx);
            let service = Arc::clone(&service);
            workers.spawn(async move {
                let mut writer = Writer::default();
                loop {
                    tokio::select! {
                        _ = service.shutdown.cancelled() => break,
                        item = lane_rx.recv() => {
                            let Some(command) = item else { break };
                            writer.accept_command(&service, command).await;
                        }
                        _ = tokio::time::sleep(TICK) => writer.tick(&service).await,
                    }
                }
            });
        }
        loop {
            tokio::select! {
                _ = service.shutdown.cancelled() => break,
                item = rx.recv() => {
                    let Some(command) = item else { break };
                    let (task_id, file) = match &command {
                        WriteCommand::Chunk(chunk) => (&chunk.task_id, chunk.file),
                        WriteCommand::FileEnd { task_id, file } => (task_id, *file),
                    };
                    let lane = lane_for(task_id, file);
                    if lane_senders[lane].send(command).await.is_err() {
                        break;
                    }
                }
            }
        }
        drop(lane_senders);
        while workers.join_next().await.is_some() {}
        // 进程级关闭：丢弃未落盘块和运行期收到状态；重连时由发送端与接收端清单重新对齐。
        service.clear_all_write_pending();
    });
}

fn lane_for(task_id: &str, file: usize) -> usize {
    let mut hash = 0xcbf29ce484222325u64;
    for byte in task_id.bytes().chain(file.to_le_bytes()) {
        hash ^= byte as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    (hash as usize) % LANES
}

impl Writer {
    async fn accept_command(&mut self, service: &Arc<TransferService>, command: WriteCommand) {
        match command {
            WriteCommand::Chunk(chunk) => self.accept(service, chunk).await,
            WriteCommand::FileEnd { task_id, file } => {
                if let Err(err) = self.finish_file(service, &task_id, file).await {
                    let incomplete = matches!(
                        &err,
                        crate::error::AppError::Conflict(message)
                            if message == "FileEnd arrived before all file data was written"
                                || message == "FileEnd arrived while file chunks are still pending"
                    );
                    if incomplete {
                        tracing::warn!(task = %task_id, file, "FileEnd found an incomplete receive; scheduling this file for retransmission: {err}");
                        self.files.remove(&(task_id.clone(), file));
                        service.release_receive_file(&task_id, file);
                        if let Err(repair_error) = service.invalidate_file(&task_id, file) {
                            tracing::error!(task = %task_id, file, "Could not reset incomplete receive for retransmission: {repair_error}");
                            fail_task(service, &task_id, &repair_error);
                        }
                    } else {
                        tracing::error!(task = %task_id, file, "Receive file publication failed: {err}");
                        fail_task(service, &task_id, &err);
                    }
                }
                service.clear_file_end_pending(&task_id, file);
            }
        }
    }

    async fn finish_file(
        &mut self,
        service: &Arc<TransferService>,
        task_id: &str,
        file: usize,
    ) -> AppResult<()> {
        let key = (task_id.to_string(), file);
        self.drain(service, &key).await?;
        if let Some(buffer) = self.files.get(&key) {
            if !buffer.ready.is_empty() {
                return Err(crate::error::AppError::Conflict(
                    "FileEnd arrived before all file data was written".into(),
                ));
            }
        }
        if service.file_write_pending(task_id, file)? {
            return Err(crate::error::AppError::Conflict(
                "FileEnd arrived while file chunks are still pending".into(),
            ));
        }
        self.files.remove(&key);
        service.release_receive_file(task_id, file);
        service.commit_ready_file(task_id, file).await
    }

    /// 接收一个块：任务不可写时丢弃，否则只按连续偏移顺序写出。
    async fn accept(&mut self, service: &Arc<TransferService>, chunk: PendingChunk) {
        let task_id = chunk.task_id.clone();
        if let Err(err) = self.store(service, chunk).await {
            tracing::error!(task = %task_id, "Receive write failed: {err}");
            self.files.retain(|(t, _), _| t != &task_id);
            fail_task(service, &task_id, &err);
        }
    }

    async fn store(
        &mut self,
        service: &Arc<TransferService>,
        chunk: PendingChunk,
    ) -> AppResult<()> {
        // 热路径：只用 O(1) 访问器判断可写与跳过，不加载/克隆清单明细。
        let status = service.status_of(&chunk.task_id)?;
        // 仅在终态（取消/拒绝/完成）放弃已收块；暂停仍写完已确认的块（见 `abandon`）。
        if abandon(&status) || service.is_skipped(&chunk.task_id, chunk.file) {
            discard_one(service, &chunk.task_id, chunk.index, chunk.file);
            return Ok(());
        }
        let key = (chunk.task_id.clone(), chunk.file);
        if self.files.contains_key(&key)
            && reused_handle(service, &chunk.task_id, chunk.file).is_none()
        {
            self.files.remove(&key);
        }
        if !self.files.contains_key(&key) {
            let Some(buffer) =
                open_buffer(service, &chunk.task_id, chunk.file, chunk.offset).await?
            else {
                discard_one(service, &chunk.task_id, chunk.index, chunk.file);
                return Ok(());
            };
            self.files.insert(key.clone(), buffer);
        }
        let buffer = self.files.get_mut(&key).expect("Buffer just inserted");
        let waiting_for_gap = chunk.offset > buffer.next_offset;
        buffer.ready.insert(chunk.offset, chunk);
        if waiting_for_gap
            && self
                .files
                .values()
                .map(|buffer| buffer.ready.len())
                .sum::<usize>()
                > QUEUE_CHUNKS
        {
            return Err(crate::error::AppError::Conflict(
                "Out-of-order receive buffer limit reached; retry the transfer".into(),
            ));
        }
        self.drain(service, &key).await
    }

    /// 按偏移严格顺序写出。遇到缺口就保留在内存等待，不以随机写盘绕过缺口。
    async fn drain(
        &mut self,
        service: &Arc<TransferService>,
        key: &(String, usize),
    ) -> AppResult<()> {
        loop {
            if !self.files.contains_key(key) {
                return Ok(());
            }
            let next_offset = self
                .files
                .get(key)
                .and_then(|buffer| buffer.ready.keys().next().copied());
            let Some(offset) = next_offset else {
                let (task_id, file) = key;
                let complete = service.file_chunks_received(task_id, *file)?
                    && !service.file_write_pending(task_id, *file)?;
                if complete {
                    self.files.remove(key);
                    service.release_receive_file(task_id, *file);
                    service.commit_ready_file(task_id, *file).await?;
                }
                return Ok(());
            };
            let buffer = self.files.get_mut(key).expect("Buffer checked above");
            if offset > buffer.next_offset {
                return Ok(());
            }
            let chunk = buffer
                .ready
                .remove(&offset)
                .expect("Just removed the lowest offset");
            if offset < buffer.next_offset {
                discard_one(service, &chunk.task_id, chunk.index, chunk.file);
                continue;
            }
            let end = offset + chunk.data.len() as u64;
            {
                let mut file = buffer.handle.lock().await;
                file.write_all(&chunk.data).await?;
            }
            buffer.next_offset = end;
            // 直写块在 write_all 成功后释放队列背压状态；不做块级同步或数据库写入。
            discard_one(service, &chunk.task_id, chunk.index, chunk.file);
            // 文件全部写入暂存文件后关闭句柄，再立即发布最终文件。
            let complete = service.file_chunks_received(&chunk.task_id, chunk.file)?
                && !service.file_write_pending(&chunk.task_id, chunk.file)?
                && buffer.ready.is_empty();
            if complete {
                self.files.remove(key);
                service.release_receive_file(&chunk.task_id, chunk.file);
                service
                    .commit_ready_file(&chunk.task_id, chunk.file)
                    .await?;
                return Ok(());
            }
        }
    }

    /// 巡检：任务进入终态则丢弃未写块；否则继续按序排空已到达的数据。
    /// 暂停不丢块——已确认的块继续写完，避免发送端与接收端进度永久不一致。
    async fn tick(&mut self, service: &Arc<TransferService>) {
        for key in self.files.keys().cloned().collect::<Vec<_>>() {
            let abandon_now = service
                .status_of(&key.0)
                .map(|status| abandon(&status))
                .unwrap_or(true);
            if abandon_now {
                if let Some(buffer) = self.files.remove(&key) {
                    for chunk in buffer.ready.values() {
                        discard_one(service, &chunk.task_id, chunk.index, chunk.file);
                    }
                }
                continue;
            }
            if let Err(err) = self.drain(service, &key).await {
                tracing::error!(task = %key.0, "Receive write failed: {err}");
                self.files.remove(&key);
                fail_task(service, &key.0, &err);
            }
        }
    }
}

/// 建立缓冲：复用（或新建）文件句柄，起点取「该文件第一个未完成块」的偏移。
async fn open_buffer(
    service: &Arc<TransferService>,
    id: &str,
    file: usize,
    next_offset: u64,
) -> AppResult<Option<FileBuffer>> {
    let (_, _, _direct_download) = service.file_write_plan(id, file)?;
    #[cfg(target_os = "android")]
    if _direct_download {
        let task = service.record(id)?;
        let request = service.android_download_request(&task, file)?;
        let opened =
            tokio::task::spawn_blocking(move || crate::android_import::open_download_file(request))
                .await
                .map_err(|error| AppError::Other(error.to_string()))?
                .map_err(AppError::Other)?;
        if opened.skipped {
            service.mark_conflict_skipped(id, file)?;
            return Ok(None);
        }
        let handle = match reused_handle(service, id, file) {
            Some(handle) => handle,
            None => {
                let raw = unsafe { std::fs::File::from_raw_fd(opened.fd) };
                let opened = tokio::fs::File::from_std(raw);
                let handle = Arc::new(AsyncMutex::new(opened));
                crate::locks::lock(&service.runtime(id).receive_files).insert(file, handle.clone());
                handle
            }
        };
        let next_offset = {
            let mut opened = handle.lock().await;
            let next_offset = next_offset.min(opened.metadata().await?.len());
            if next_offset == 0 {
                opened.set_len(0).await?;
            }
            opened.seek(std::io::SeekFrom::Start(next_offset)).await?;
            next_offset
        };
        return Ok(Some(FileBuffer {
            ready: BTreeMap::new(),
            next_offset,
            handle,
        }));
    }
    let stage = service.stage_dir(id)?;
    std::fs::create_dir_all(&stage)?;
    paths::ensure_plain(&stage)?;
    let part = stage.join(format!("{file}.part"));
    paths::ensure_plain(&part)?;
    let handle = match reused_handle(service, id, file) {
        Some(handle) => handle,
        None => {
            let opened = tokio::fs::OpenOptions::new()
                .create(true)
                .truncate(false)
                .read(true)
                .write(true)
                .open(&part)
                .await?;
            let handle = Arc::new(AsyncMutex::new(opened));
            crate::locks::lock(&service.runtime(id).receive_files).insert(file, handle.clone());
            handle
        }
    };
    let next_offset = {
        let mut opened = handle.lock().await;
        // The first chunk observed by the writer may come from any QUIC lane.
        // Its offset is not a safe starting position: lower offsets can still
        // be in flight. Resume only from bytes already present in the staged
        // file, which the ordered writer grows contiguously.
        let next_offset = next_offset.min(opened.metadata().await?.len());
        if next_offset == 0 {
            opened.set_len(0).await?;
        }
        opened.seek(std::io::SeekFrom::Start(next_offset)).await?;
        next_offset
    };
    Ok(Some(FileBuffer {
        ready: BTreeMap::new(),
        next_offset,
        handle,
    }))
}

/// 从待写登记中移除一个块（丢弃或已落盘后调用）。
fn discard_one(service: &Arc<TransferService>, task_id: &str, index: usize, file: usize) {
    service.clear_write_pending(task_id, index, file);
}

/// 写入失败清理：丢弃该任务运行期收到状态（续传时重传），
/// 避免 `commit` 永久等待，并把错误上报到任务。
fn fail_task(service: &Arc<TransferService>, task_id: &str, err: &crate::error::AppError) {
    if let Some(runtime) = service.runtime_if_exists(task_id) {
        crate::locks::lock(&runtime.write_pending).clear();
        crate::locks::lock(&runtime.write_pending_per_file).clear();
        crate::locks::lock(&runtime.file_end_pending).clear();
    }
    // 写盘失败后不再继续复用句柄：释放目标盘句柄（调用方已移除文件缓冲）。
    service.release_files(task_id);
    let _ = service.edit(task_id, |t| {
        t.status = "paused".into();
        t.state_revision = t.state_revision.wrapping_add(1);
        t.error = Some(err.to_string());
        t.event(format!("Write failed: {err}"));
    });
}

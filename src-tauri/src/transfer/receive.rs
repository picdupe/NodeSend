use super::{
    model::{incoming_id, FileEntry, Manifest},
    paths, TransferService,
};
use crate::{
    error::{AppError, AppResult},
    network::protocol::Response,
};
use rusqlite::OptionalExtension;
use sha2::{Digest, Sha256};
use std::path::PathBuf;
pub(super) mod commit;
mod control;
mod manifest;

fn planned_receive_roots(
    entries: &[FileEntry],
    targets: &[Option<String>],
) -> std::collections::HashMap<String, PathBuf> {
    let mut roots = std::collections::HashMap::new();
    for (index, entry) in entries.iter().enumerate() {
        let Some(raw_target) = targets.get(index).and_then(Option::as_deref) else {
            continue;
        };
        let (top, tail) = entry
            .path
            .split_once('/')
            .unwrap_or((entry.path.as_str(), ""));
        roots.entry(top.to_string()).or_insert_with(|| {
            let mut root = PathBuf::from(raw_target);
            for _ in tail.split('/').filter(|part| !part.is_empty()) {
                root.pop();
            }
            root
        });
    }
    roots
}

impl TransferService {
    pub(crate) async fn receive_file_end(&self, id: &str, file: usize) -> AppResult<Response> {
        let gate = self.gate(id);
        let _guard = gate.lock().await;
        let status = self.status_of(id)?;
        if status == "completed" {
            return Ok(Response::Ack);
        }
        if !["accepted", "transferring", "paused", "remote_paused"].contains(&status.as_str()) {
            return self.remote_state(id);
        }
        self.ensure_bulk(id)?;
        let target = {
            let tasks = crate::locks::lock(&self.tasks);
            let task = tasks
                .get(id)
                .ok_or_else(|| AppError::NotFound("Receive task not found".into()))?;
            let entry = task
                .manifest
                .entries
                .get(file)
                .ok_or_else(|| AppError::BadRequest("Invalid file index".into()))?;
            if entry.directory {
                return Err(AppError::BadRequest(
                    "FileEnd cannot target a directory".into(),
                ));
            }
            if task.skipped_files.contains(&file) {
                return Ok(Response::Ack);
            }
            let target = task.targets.get(file).cloned().flatten();
            if target.is_none() {
                return Err(AppError::Conflict(format!("Missing receive target: {}", entry.path)));
            }
            target
        };
        // Publish a pending marker while still holding the task gate. Commit
        // waits for this marker, so the per-file DB work can run without
        // serializing every FileEnd notification behind the task-wide gate.
        self.mark_file_end_pending(id, file);
        drop(_guard);
        let result: AppResult<()> = async {
            let size = self.app.db.with_conn(|db| {
                Ok(db.query_row(
                    "SELECT COALESCE(SUM(length),0) FROM task_chunk_map WHERE task_id=?1 AND file_index=?2",
                    rusqlite::params![id, file as i64],
                    |row| row.get::<_, i64>(0),
                )? as u64)
            })?;

            // The offer already carries the initial total size. FileEnd only
            // needs this entry's actual size for recovery and final comparison.
            {
                let mut tasks = crate::locks::lock(&self.tasks);
                let task = tasks
                    .get_mut(id)
                    .ok_or_else(|| AppError::NotFound("Receive task not found".into()))?;
                let chunk_size = task.chunk_size;
                let verify_hash = task.verify_hash;
                let mut entries = std::mem::take(&mut task.manifest.entries);
                let Some(entry) = entries.get_mut(file) else {
                    task.manifest = Manifest::new(entries, chunk_size, verify_hash);
                    return Err(AppError::BadRequest("Invalid file index".into()));
                };
                entry.size = size;
                task.manifest = Manifest::new(entries, chunk_size, verify_hash);
            }
            self.app.db.with_transaction(|tx| {
                let order: i64 = tx.query_row(
                    "SELECT COALESCE(MAX(publish_order),0)+1 FROM transfer_file_journal",
                    [],
                    |row| row.get(0),
                )?;
                tx.execute(
                    "UPDATE task_entries SET size=?1 WHERE task_id=?2 AND index_no=?3",
                    rusqlite::params![size as i64, id, file as i64],
                )?;
                tx.execute(
                    "INSERT INTO transfer_file_journal(task_id,file_index,size,state,target,publish_order)
                     VALUES(?1,?2,?3,'received',?4,?5)
                     ON CONFLICT(task_id,file_index) DO UPDATE SET
                     size=excluded.size,state='received',target=COALESCE(excluded.target,target),publish_order=excluded.publish_order",
                    rusqlite::params![id, file as i64, size as i64, target, order],
                )?;
                Ok(())
            })?;
            let command = super::write_queue::WriteCommand::FileEnd {
                task_id: id.to_string(),
                file,
            };
            match tokio::time::timeout(
                super::write_queue::QUEUE_WAIT_TIMEOUT,
                self.write_tx.send(command),
            )
            .await
            {
                Ok(Ok(())) => Ok(()),
                Ok(Err(_)) => Err(AppError::Other("Receive write queue is closed".into())),
                Err(_) => Err(AppError::Conflict(
                    "Receive write queue has no space for too long; check the target disk write speed".into(),
                )),
            }
        }
        .await;
        if let Err(error) = result {
            self.clear_file_end_pending(id, file);
            return Err(error);
        }
        Ok(Response::Ack)
    }

    pub(crate) async fn commit_ready_file(&self, id: &str, file: usize) -> AppResult<()> {
        let _writer = self.destination_writer.read().await;
        let (entry, target, conflict, repair, root, stage) = {
            let tasks = crate::locks::lock(&self.tasks);
            let task = tasks
                .get(id)
                .ok_or_else(|| AppError::NotFound("Receive task not found".into()))?;
            if task.direction != "receive"
                || task.destination.is_none()
                || !super::recovery::processing(&task.status)
            {
                return Ok(());
            }
            let Some(entry) = task.manifest.entries.get(file) else {
                return Ok(());
            };
            let Some(target) = task.targets.get(file).and_then(Option::as_ref) else {
                return Ok(());
            };
            if entry.directory {
                return Ok(());
            }
            (
                entry.clone(),
                PathBuf::from(target),
                task.conflict.clone(),
                task.repair_files.contains(&file),
                PathBuf::from(task.destination.as_deref().unwrap()),
                paths::stage(task)?,
            )
        };
        let file_writer = self.destination_file_writer(&target);
        let _file_writer = file_writer.lock().await;
        if !self.file_chunks_received(id, file)? {
            return Ok(());
        }
        #[cfg(target_os = "android")]
        {
            let task = self.record(id)?;
            if self.is_android_direct_receive(&task) {
                let request = self.android_download_request(&task, file)?;
                tokio::task::spawn_blocking(move || {
                    crate::android_import::publish_download_file(request)
                })
                .await
                .map_err(|error| AppError::Other(error.to_string()))?
                .map_err(AppError::Other)?;
                return Ok(());
            }
        }
        tokio::task::spawn_blocking(move || {
            std::fs::create_dir_all(&stage)?;
            TransferService::commit_staged_file_entry(
                &conflict, repair, &entry, &target, &root, &stage, file,
            )
        })
        .await
        .map_err(|error| AppError::Other(error.to_string()))??;
        Ok(())
    }

    /// 将已经完整落到目标盘暂存区的文件逐个发布到最终目录；不等待整个文件夹结束。
    /// 依据进程内收到的块清单发布已完整接收的文件。
    #[allow(dead_code)]
    pub(crate) async fn commit_ready_files(&self, id: &str) -> AppResult<()> {
        let task = self.record(id)?;
        if task.direction != "receive"
            || task.destination.is_none()
            || !super::recovery::processing(&task.status)
        {
            return Ok(());
        }
        if !self.begin_commit(id) {
            return Ok(());
        }
        let result = async {
            let task = self.record(id)?;
            if task.direction != "receive"
                || task.destination.is_none()
                || !super::recovery::processing(&task.status)
            {
                return Ok(());
            }
            let root = PathBuf::from(task.destination.as_deref().unwrap());
            let stage = paths::stage(&task)?;
            let mut ready = Vec::new();
            for (file, entry) in task.manifest.entries.iter().enumerate() {
                if entry.directory || task.targets.get(file).and_then(Option::as_ref).is_none() {
                    continue;
                }
                let complete = self.file_chunks_received(id, file)?;
                if complete {
                    ready.push(file);
                }
            }
            if ready.is_empty() {
                return Ok(());
            }
            tokio::task::spawn_blocking(move || {
                std::fs::create_dir_all(&stage)?;
                for file in ready {
                    TransferService::commit_staged_file(&task, &root, &stage, file)?;
                }
                Ok::<(), AppError>(())
            })
            .await
            .map_err(|error| AppError::Other(error.to_string()))??;
            Ok::<(), AppError>(())
        }
        .await;
        self.finish_commit(id);
        result
    }

    /// 接收一段清单分片：逐片写入 `task_entries`（边收边落库，不驻留内存），返回确认。
    pub(crate) async fn manifest_chunk(
        &self,
        peer: &str,
        wire: &str,
        first: usize,
        paths_received: Vec<String>,
    ) -> AppResult<Response> {
        let entries = paths_received
            .into_iter()
            .map(|wire_path| {
                let directory = wire_path.ends_with('/');
                let path = wire_path.trim_end_matches('/').to_string();
                let name = path.rsplit('/').next().unwrap_or_default().to_string();
                FileEntry {
                    path,
                    size: 0,
                    modified_ms: 0,
                    directory,
                    name,
                }
            })
            .collect::<Vec<_>>();
        let id = incoming_id(peer, wire);
        let gate = self.gate(&id);
        let guard = gate.lock().await;
        let started = std::time::Instant::now();
        let status = self.status_of(&id)?;
        if ![
            "waiting",
            "accepted",
            "transferring",
            "paused",
            "remote_paused",
        ]
        .contains(&status.as_str())
        {
            tracing::info!(task = %id, first, status = %status, "Manifest chunk arrived after the task ended; acknowledging it");
            return Ok(Response::ManifestAck);
        }
        let (
            current,
            mut total_size,
            mut directory_count,
            mut chunk_count,
            chunk_size,
            top_level_count,
        ) = {
            let tasks = crate::locks::lock(&self.tasks);
            let task = tasks
                .get(&id)
                .ok_or_else(|| AppError::NotFound("Receive task not found".into()))?;
            (
                task.file_count,
                task.total_size,
                task.directory_count,
                task.chunk_count,
                task.chunk_size,
                task.top_level_count,
            )
        };
        if first < current && first.saturating_add(entries.len()) <= current {
            tracing::debug!(task = %id, first, current, entries = entries.len(), "Manifest chunk was already received; acknowledging it");
            return Ok(Response::ManifestAck);
        }
        if first != current {
            return Err(AppError::Conflict(
                "Manifest chunks are out of order".into(),
            ));
        }
        if status != "waiting" {
            self.ensure_bulk(&id)?;
            {
                let mut map = crate::locks::lock(&self.tasks);
                let task = map
                    .get_mut(&id)
                    .ok_or_else(|| AppError::NotFound("Receive task not found".into()))?;
                if task.manifest.entries.len() != first || task.targets.len() != first {
                    return Err(AppError::Conflict("Receive manifest and targets are out of sync".into()));
                }
                let destination = PathBuf::from(task.destination.as_deref().ok_or_else(|| {
                    AppError::Conflict("Receive target has not been selected".into())
                })?);
                // A selected directory is not necessarily represented by an
                // explicit top-level manifest entry. Derive its planned target
                // from any already planned descendant instead of assuming the
                // first path component has its own entry (for example, the
                // manifest may contain `set-a/file.bin` and
                // `set-a/empty-dir/`, but no `set-a/`).
                let mut roots = planned_receive_roots(&task.manifest.entries, &task.targets);
                let mut used_roots = roots
                    .values()
                    .filter_map(|path| path.file_name())
                    .map(|name| name.to_string_lossy().to_lowercase())
                    .collect::<std::collections::HashSet<_>>();
                let mut skipped_roots = std::collections::HashSet::new();
                // 顶层目标数量很少：这里保留完整校验（含符号链接/重解析点），
                // 子条目的逐条校验改用词法检查，避免每帧数千次 canonicalize。
                for root_target in roots.values() {
                    paths::ensure_under(&destination, root_target)?;
                }
                let mut next_chunk = task.chunk_count;
                let mut completed_to_save = Vec::new();
                let mut target_rows = Vec::new();
                for entry in &entries {
                    paths::ensure_relative_safe(&entry.path)?;
                    let (top, tail) = entry
                        .path
                        .split_once('/')
                        .unwrap_or((entry.path.as_str(), ""));
                    let root = if let Some(root) = roots.get(top) {
                        Some(root.clone())
                    } else if skipped_roots.contains(top) {
                        None
                    } else {
                        match paths::plan_streaming_root(
                            &destination,
                            top,
                            entry.directory || entry.path.contains('/'),
                            &task.conflict,
                            &mut used_roots,
                        )? {
                            Some(root) => {
                                roots.insert(top.to_string(), root.clone());
                                Some(root)
                            }
                            None => {
                                skipped_roots.insert(top.to_string());
                                None
                            }
                        }
                    };
                    let target = root.map(|root| {
                        if tail.is_empty() {
                            root
                        } else {
                            root.join(tail)
                        }
                    });
                    // Root targets were checked above; this per-entry check is
                    // lexical only and does not touch the destination disk.
                    let file_index = task.file_count;
                    if let Some(path) = target.as_ref() {
                        target_rows.push((file_index, path.to_string_lossy().into_owned()));
                        task.targets.push(Some(path.to_string_lossy().into_owned()));
                        if !entry.directory {
                            #[cfg(target_os = "android")]
                            if task.android_media_library {
                                task.receive_directories.insert(
                                    paths::android_media_directory(&entry.path).to_string(),
                                );
                            }
                        }
                    } else {
                        task.targets.push(None);
                        task.skipped_files.insert(file_index);
                    }
                    let count = if entry.directory {
                        0
                    } else {
                        entry.size.div_ceil(task.chunk_size) as usize
                    };
                    if target.is_none() {
                        for index in next_chunk..next_chunk + count {
                            if task.completed.insert(index) {
                                completed_to_save.push(index);
                                task.completed_bytes = task.completed_bytes.saturating_add(
                                    task.chunk_size.min(entry.size.saturating_sub(
                                        (index - next_chunk) as u64 * task.chunk_size,
                                    )),
                                );
                            }
                        }
                    }
                    next_chunk += count;
                    task.directory_count += usize::from(entry.directory);
                    task.total_size = task.total_size.saturating_add(entry.size);
                    task.file_count += 1;
                }
                let mut all_entries = std::mem::take(&mut task.manifest.entries);
                all_entries.extend(entries.iter().cloned());
                task.manifest = Manifest::new(all_entries, task.chunk_size, task.verify_hash);
                task.chunk_count = next_chunk;
                task.completed_count = task.completed.len();
                task.scan_last_seq = task.file_count;
                task.scan_last_path = entries
                    .last()
                    .map(|entry| entry.path.clone())
                    .unwrap_or_default();
                task.updated_at = chrono::Utc::now().to_rfc3339();
                // `with_transaction` 内部持有唯一连接守卫，闭包拿不到连接，
                // 因此"持连接再取连接"这种非重入死锁在这里写不出来。
                self.app.db.with_transaction(|tx| {
                {
                    let mut stmt = tx.prepare("INSERT OR REPLACE INTO task_entries(task_id,index_no,path,size,modified_ms,directory,name) VALUES(?1,?2,?3,?4,?5,?6,?7)")?;
                    for (offset, entry) in entries.iter().enumerate() {
                        stmt.execute(rusqlite::params![
                            id,
                            (first + offset) as i64,
                            entry.path,
                            entry.size as i64,
                            entry.modified_ms as i64,
                            entry.directory as i64,
                            entry.name
                        ])?;
                    }
                }
                for index in task.skipped_files.range(first..task.file_count) {
                    tx.execute(
                        "INSERT OR IGNORE INTO task_skipped(task_id,file_index) VALUES(?1,?2)",
                        rusqlite::params![id, *index as i64],
                    )?;
                }
                for (index, path) in target_rows {
                    tx.execute(
                        "INSERT OR REPLACE INTO task_targets(task_id,file_index,target) VALUES(?1,?2,?3)",
                        rusqlite::params![id, index as i64, path],
                    )?;
                }
                for index in completed_to_save {
                    tx.execute(
                        "INSERT OR IGNORE INTO task_chunks(task_id,chunk_index) VALUES(?1,?2)",
                        rusqlite::params![id, index as i64],
                    )?;
                }
                Ok(())
            })?;
                self.persist(task)?;
            }
            log_manifest_chunk(&id, first, entries.len(), started.elapsed(), true);
            return Ok(Response::ManifestAck);
        }
        self.append_entries(&id, first, &entries)?;
        for entry in &entries {
            total_size = total_size.saturating_add(entry.size);
            directory_count += usize::from(entry.directory);
            if !entry.directory {
                chunk_count += entry.size.div_ceil(chunk_size) as usize;
            }
        }
        self.update_scan_progress(
            &id,
            current + entries.len(),
            directory_count,
            total_size,
            chunk_count,
            entries
                .last()
                .map(|entry| entry.path.as_str())
                .unwrap_or_default(),
        )?;
        // 顶层清单已到齐：信任设备的自动接收在这里就该发生，不能等整份递归清单
        // 扫描结束（几十万文件时那是几十分钟之后）。必须先释放任务锁再 decide。
        let roots_ready = top_level_count > 0 && current + entries.len() >= top_level_count;
        drop(guard);
        log_manifest_chunk(&id, first, entries.len(), started.elapsed(), false);
        if roots_ready {
            let decided = self.auto_accept_if_trusted(peer, &id).await;
            // 自动接收是"清单阶段"里唯一会做较多工作的一步，单独记时：
            // 卡在这一步和卡在分片处理需要区分开。
            tracing::info!(
                task = %id,
                accepted = decided,
                elapsed_ms = started.elapsed().as_millis() as u64,
                "Top-level manifest processing completed and was acknowledged"
            );
        }
        Ok(Response::ManifestAck)
    }

    pub(crate) fn remote_state(&self, id: &str) -> AppResult<Response> {
        let (status, completed, revision) = self.status_and_completed(id)?;
        Ok(Response::State {
            status,
            completed,
            revision,
        })
    }
    pub(crate) async fn receive_chunk(
        &self,
        id: &str,
        index: usize,
        file: usize,
        offset: u64,
        data: Vec<u8>,
        hash: Option<String>,
        computed_hash: Option<String>,
        transport: &str,
    ) -> AppResult<Response> {
        self.ensure_bulk(id)?;
        let (entry, chunk_size) = {
            let tasks = crate::locks::lock(&self.tasks);
            let task = tasks
                .get(id)
                .ok_or_else(|| AppError::NotFound("Receive task not found".into()))?;
            let entry = task
                .manifest
                .entries
                .get(file)
                .cloned()
                .ok_or_else(|| AppError::BadRequest("Invalid file index".into()))?;
            (entry, task.chunk_size)
        };
        if entry.directory || offset % chunk_size != 0 {
            return Err(AppError::BadRequest("Invalid file chunk position".into()));
        }
        let gate = self.gate(id);
        let lock = gate.lock().await;
        let status = self.status_of(id)?;
        if status == "completed" {
            return Ok(Response::Ack);
        }
        if !["accepted", "transferring"].contains(&status.as_str()) {
            return self.remote_state(id);
        }
        if self.is_skipped(id, file) {
            return Ok(Response::Ack);
        }
        if data.is_empty() || data.len() as u64 > chunk_size {
            return Err(AppError::BadRequest("Invalid chunk length".into()));
        }
        if self.verify_hash_of(id)? {
            let computed_hash =
                computed_hash.unwrap_or_else(|| format!("{:x}", Sha256::digest(&data)));
            if hash.as_deref() != Some(computed_hash.as_str()) {
                return Err(AppError::Conflict(
                    "Chunk SHA-256 verification failed".into(),
                ));
            }
        }
        let runtime = self.runtime(id);
        // 已持久化到块状态清单的重复块直接确认。
        if self.is_received(id, index) {
            let same = self.app.db.with_conn(|db| {
                let mapped = db.query_row(
                    "SELECT file_index,offset,length FROM task_chunk_map WHERE task_id=?1 AND chunk_index=?2",
                    rusqlite::params![id, index as i64],
                    |row| {
                        Ok((
                            row.get::<_, i64>(0)? as usize,
                            row.get::<_, i64>(1)? as u64,
                            row.get::<_, i64>(2)? as u64,
                        ))
                    },
                ).optional()?;
                Ok(mapped == Some((file, offset, data.len() as u64)))
            })?;
            if same {
                return Ok(Response::Ack);
            }
            return Err(AppError::Conflict(
                "Chunk index does not match its recorded file position".into(),
            ));
        }
        if crate::locks::lock(&runtime.write_pending).contains(&index) {
            return Err(AppError::Conflict(
                "The chunk is already being queued; retry the request".into(),
            ));
        }
        self.validate_receive_chunk_order(id, file, index, offset, data.len())?;
        self.mark_transferring(id, transport)?;
        let chunk_bytes = data.len() as u64;
        if !self.mark_write_pending(id, index, file) {
            return Err(AppError::Conflict(
                "The chunk is already being queued; retry the request".into(),
            ));
        }
        // 数据进入有界内存队列后，保存块状态再确认收到；不等待后台写盘。
        let pending = super::write_queue::WriteCommand::Chunk(super::write_queue::PendingChunk {
            task_id: id.to_string(),
            file,
            index,
            offset,
            data,
        });
        // 关键：等待队列空间前必须释放任务锁。否则一个慢盘任务会把任务锁长期
        // 占住，同一任务的所有会话一起阻塞，连接许可被逐个耗尽，最终表现为
        // "运行一段时间后掉线、必须重启对端才能连上"。
        drop(lock);
        match tokio::time::timeout(
            super::write_queue::QUEUE_WAIT_TIMEOUT,
            self.write_tx.send(pending),
        )
        .await
        {
            Ok(Ok(())) => {
                if let Err(error) = self
                    .persist_received_chunk(id, index, file, offset, chunk_bytes)
                    .await
                {
                    self.clear_write_pending(id, index, file);
                    return Err(error);
                }
                Ok(Response::Ack)
            }
            Ok(Err(_)) => {
                self.clear_write_pending(id, index, file);
                Err(AppError::Other("Receive write queue is closed".into()))
            }
            Err(_) => {
                self.clear_write_pending(id, index, file);
                tracing::warn!(task = %id, index, "Write queue had no space for too long; abandoning this enqueue attempt");
                Err(AppError::Conflict(
                    "Receive write queue has no space for too long; check the target disk write speed".into(),
                ))
            }
        }
    }
    /// 等待本任务所有已入队块完成顺序写入。
    /// 超时说明写入任务异常或存在长期缺口，改由调用方报错，避免永久阻塞。
    pub(crate) async fn await_writes(&self, id: &str) -> AppResult<()> {
        let deadline = tokio::time::Instant::now() + crate::tuning::AWAIT_WRITES_TIMEOUT;
        let runtime = self.runtime(id);
        loop {
            let busy = !crate::locks::lock(&runtime.write_pending).is_empty()
                || !crate::locks::lock(&runtime.file_end_pending).is_empty();
            if !busy {
                return Ok(());
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(AppError::Conflict(
                    "Some chunks are still being written; retry the commit shortly".into(),
                ));
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }
    pub(crate) async fn commit(&self, id: &str) -> AppResult<Response> {
        {
            let gate = self.gate(id);
            let _lock = gate.lock().await;
            let task = self.record(id)?;
            if task.status == "completed" {
                return Ok(Response::Ack);
            }
            if !super::recovery::processing(&task.status) {
                return self.remote_state(id);
            }
            if !task.scan_complete {
                return Err(AppError::Conflict(
                    "Sender is still scanning the manifest; submission is not available yet".into(),
                ));
            }
            // 提交是本任务最长的收尾步骤（等落盘、等转写、逐文件 rename，
            // 几十万文件时可达数十分钟）。绝不能占着任务锁：否则同一任务的
            // 新会话全部堵死，连接许可被逐个耗尽，表现为"对端必须重启才能连上"。
            if !self.begin_commit(id) {
                // 已有提交在进行：返回当前状态让对端稍后重试。
                return self.remote_state(id);
            }
        }
        let result = self.commit_files(id).await;
        self.finish_commit(id);
        result
    }
    /// 提交的文件落盘部分；不持有任务锁，由 `commit` 用 committing 标记保证唯一性。
    async fn commit_files(&self, id: &str) -> AppResult<Response> {
        // 整个任务的块清单齐全后排空写队列，补齐空文件等未发布条目，再统一核对目标元数据。
        self.await_writes(id).await?;
        self.release_files(id);
        let task = self.record(id)?;
        let mut files = Vec::new();
        let received_files = self.received_file_indices(id)?;
        for (file, entry) in task.manifest.entries.iter().enumerate() {
            if task.skipped_files.contains(&file) {
                continue;
            }
            if task.targets.get(file).and_then(Option::as_ref).is_none() {
                return Err(AppError::Conflict(format!("Missing receive target: {}", entry.path)));
            }
            if !entry.directory
                && !received_files.contains(&file)
            {
                files.push(file);
            }
        }
        if !files.is_empty() {
            return Ok(Response::Repair { files });
        }
        #[cfg(target_os = "android")]
        if self.is_android_direct_receive(&task) {
            let requests = task
                .manifest
                .entries
                .iter()
                .enumerate()
                .filter(|(file, entry)| {
                    !entry.directory && task.targets.get(*file).and_then(Option::as_ref).is_some()
                })
                .map(|(file, _)| self.android_download_request(&task, file))
                .collect::<AppResult<Vec<_>>>()?;
            tokio::task::spawn_blocking(move || {
                for request in requests {
                    crate::android_import::publish_download_file(request)?;
                }
                Ok::<(), String>(())
            })
            .await
            .map_err(|error| AppError::Other(error.to_string()))?
            .map_err(AppError::Other)?;
            self.edit(id, |t| {
                t.status = "completed".into();
                t.error = None;
                t.event("All files were saved and committed. Transfer completion was acknowledged");
            })?;
            self.release_files(id);
            if let Ok(stage) = paths::stage(&task) {
                let _ = std::fs::remove_dir_all(stage);
            }
            self.release_runtime(id);
            return Ok(Response::Ack);
        }
        let root = PathBuf::from(task.destination.as_ref().unwrap());
        let stage = paths::stage(&task)?;
        // 逐文件提交全是同步文件系统调用（create_dir_all / rename / exists）：
        // 几十万个文件会把 tokio 工作线程阻塞很久，因此整体丢到
        // 阻塞线程池执行；这里也统一为"只用同步 API"，不再同步异步混用。
        let broken = {
            let _writer = self.destination_writer.write().await;
            let task = task.clone();
            let root = root.clone();
            let stage = stage.clone();
            tokio::task::spawn_blocking(move || {
                let mut broken = Vec::new();
                for file in 0..task.manifest.entries.len() {
                    let Some(target) = task.targets.get(file).and_then(Option::as_ref) else {
                        continue;
                    };
                    let entry = &task.manifest.entries[file];
                    let staged = stage.join(format!("{file}.part")).exists();
                    let needs_empty_file = !entry.directory
                        && entry.size == 0
                        && !std::fs::metadata(target)
                            .is_ok_and(|metadata| metadata.is_file() && metadata.len() == 0);
                    if !entry.directory && !staged && !needs_empty_file {
                        continue;
                    }
                    match Self::commit_staged_file(&task, &root, &stage, file) {
                        Ok(()) => {}
                        Err(AppError::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => {
                            broken.push(file)
                        }
                        Err(AppError::Conflict(_)) => broken.push(file),
                        Err(e) => return Err(e),
                    }
                }
                Ok::<_, AppError>(broken)
            })
            .await
            .map_err(|error| AppError::Other(error.to_string()))??
        };
        if !broken.is_empty() {
            for file in &broken {
                self.invalidate_file(id, *file)?;
            }
            return Ok(Response::Repair { files: broken });
        }
        let current = self.record(id)?;
        let mut files = Vec::new();
        let received_files = self.received_file_indices(id)?;
        for (file, entry) in current.manifest.entries.iter().enumerate() {
            if !entry.directory
                && current.targets.get(file).and_then(Option::as_ref).is_some()
                && !received_files.contains(&file)
            {
                files.push(file);
            }
        }
        if !files.is_empty() {
            return Ok(Response::Repair { files });
        }
        let missing = self.missing_published_files(id).await?;
        if !missing.is_empty() {
            for file in &missing {
                self.invalidate_file(id, *file)?;
            }
            return Ok(Response::Repair { files: missing });
        }
        #[cfg(target_os = "android")]
        if let Err(error) = crate::android_import::export_received(task.clone()).await {
            self.edit(id, |t| {
                t.error = Some(error.clone());
                t.event("Saving to the selected folder failed. Files remain in the app and can be saved again");
            })?;
            return Err(AppError::Other(error));
        }
        self.edit(id, |t| {
            t.status = "completed".into();
            t.error = None;
            t.event("All files were saved and committed. Transfer completion was acknowledged");
        })?;
        // 传输已结束：释放本任务登记的目标盘句柄，避免最终文件被长时间占用。
        self.release_files(id);
        if paths::ensure_under(&root, &stage).is_ok() {
            if let Err(error) = std::fs::remove_dir_all(&stage) {
                tracing::warn!(
                    task = %id,
                    path = %stage.display(),
                    %error,
                    "Failed to remove receive staging directory after publishing all files"
                );
            }
        }
        // 任务已终态：整体释放运行期资源（门锁、句柄、标志）。
        self.release_runtime(id);
        Ok(Response::Ack)
    }
}

/// 清单分片处理耗时日志：慢盘上单帧可能要数秒，超过阈值升级为警告，
/// 便于把"扫描慢"与"连接断了"区分开（发送端超时会报"网络读取超时"）。
fn log_manifest_chunk(
    id: &str,
    first: usize,
    entries: usize,
    elapsed: std::time::Duration,
    accepted: bool,
) {
    if elapsed >= crate::tuning::SLOW_REQUEST_WARN {
        tracing::warn!(
            task = %id,
            first,
            entries,
            accepted,
            elapsed_ms = elapsed.as_millis() as u64,
            "Manifest chunk processing is taking a long time (database write and target planning)"
        );
    } else {
        // INFO 级：确认接收后每个分片是否真的在推进，需要能从默认日志看出来。
        tracing::info!(
            task = %id,
            first,
            entries,
            accepted,
            elapsed_ms = elapsed.as_millis() as u64,
            "Manifest chunk processed"
        );
    }
}

#[cfg(test)]
mod target_tests {
    use super::*;

    #[test]
    fn derives_root_target_without_explicit_top_level_directory_entry() {
        let entries = vec![FileEntry {
            path: "set-a/file.bin".into(),
            size: 1,
            modified_ms: 0,
            directory: false,
            name: "file.bin".into(),
        }];
        let targets = vec![Some("destination/set-a/file.bin".into())];

        let roots = planned_receive_roots(&entries, &targets);

        assert_eq!(
            roots.get("set-a"),
            Some(&PathBuf::from("destination/set-a"))
        );
    }
}

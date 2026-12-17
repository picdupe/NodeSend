use super::TransferService;
use crate::error::{AppError, AppResult};
use rusqlite::params;

pub(crate) fn processing(status: &str) -> bool {
    ![
        "cancelling",
        "cancelled",
        "rejected",
        "completed",
        "partial_completed",
        "failed",
        "incompatible",
    ]
    .contains(&status)
}

#[cfg(test)]
pub(crate) fn hash_file(path: &std::path::Path) -> AppResult<String> {
    use sha2::{Digest, Sha256};
    use std::io::Read;
    let mut source = std::fs::File::open(path)?;
    let mut hash = Sha256::new();
    let mut buffer = vec![0; 1024 * 1024];
    loop {
        let len = source.read(&mut buffer)?;
        if len == 0 {
            break;
        }
        hash.update(&buffer[..len]);
    }
    Ok(format!("{:x}", hash.finalize()))
}

impl TransferService {
    pub(crate) fn init_file_journal(&self) -> AppResult<()> {
        self.app.db.with_transaction(|db| {
            let exists: bool = db.query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='transfer_file_journal')",
                [],
                |row| row.get(0),
            )?;
            if exists {
                let columns = {
                    let mut statement = db.prepare("PRAGMA table_info(transfer_file_journal)")?;
                    let rows = statement.query_map([], |row| row.get::<_, String>(1))?;
                    rows.collect::<Result<std::collections::HashSet<_>, _>>()?
                };
                if columns.contains("receive_reserved") || columns.contains("assemble_reserved") {
                    db.execute_batch("DROP INDEX IF EXISTS transfer_active_receive;
                        DROP INDEX IF EXISTS transfer_publication_order;
                        DROP INDEX IF EXISTS transfer_recent_files;
                        ALTER TABLE transfer_file_journal RENAME TO transfer_file_journal_cache_legacy;
                        CREATE TABLE transfer_file_journal (
                            task_id TEXT NOT NULL, file_index INTEGER NOT NULL, size INTEGER NOT NULL,
                            state TEXT NOT NULL, target TEXT,
                            publish_order INTEGER NOT NULL DEFAULT 0,
                            PRIMARY KEY(task_id,file_index));
                        INSERT INTO transfer_file_journal(task_id,file_index,size,state,target,publish_order)
                        SELECT task_id,file_index,size,state,target,publish_order
                        FROM transfer_file_journal_cache_legacy;
                        DROP TABLE transfer_file_journal_cache_legacy;")?;
                }
            }
            db.execute_batch("CREATE TABLE IF NOT EXISTS transfer_file_journal (
                task_id TEXT NOT NULL, file_index INTEGER NOT NULL, size INTEGER NOT NULL,
                state TEXT NOT NULL, target TEXT,
                publish_order INTEGER NOT NULL DEFAULT 0,
                PRIMARY KEY(task_id,file_index));
                CREATE TABLE IF NOT EXISTS transfer_file_repairs(task_id TEXT NOT NULL,file_index INTEGER NOT NULL,attempts INTEGER NOT NULL,PRIMARY KEY(task_id,file_index));
                CREATE INDEX IF NOT EXISTS transfer_publication_order ON transfer_file_journal(publish_order);
                CREATE INDEX IF NOT EXISTS transfer_recent_files ON transfer_file_journal(task_id,state,publish_order DESC);")?;
            Ok(())
        })?;
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn journal_transition(
        &self,
        id: &str,
        file: usize,
        size: u64,
        state: &str,
        target: Option<&str>,
    ) -> AppResult<()> {
        self.app.db.with_transaction(|db| {
            let order: i64 = if state == "published" || state == "received" {
                db.query_row("SELECT COALESCE(MAX(publish_order),0)+1 FROM transfer_file_journal", [], |r| r.get(0))?
            } else { 0 };
            db.execute("INSERT INTO transfer_file_journal(task_id,file_index,size,state,target,publish_order)
                VALUES(?1,?2,?3,?4,?5,?6) ON CONFLICT(task_id,file_index) DO UPDATE SET
                state=excluded.state,
                target=COALESCE(excluded.target,target),publish_order=MAX(publish_order,excluded.publish_order)",
                params![id,file as i64,size as i64,state,target,order])?;
            Ok(())
        })
    }

    pub(crate) async fn recovery_probe(
        &self,
        id: &str,
    ) -> AppResult<crate::network::protocol::Response> {
        let _writer = self.destination_writer.write().await;
        let task = self.record(id)?;
        if !processing(&task.status) || task.status == "finishing" {
            return Ok(crate::network::protocol::Response::RecoveryFiles {
                epoch: task.recovery_epoch,
                files: vec![],
            });
        }
        if task.recovery_epoch <= task.checked_epoch {
            return Ok(crate::network::protocol::Response::RecoveryFiles {
                epoch: task.recovery_epoch,
                files: vec![],
            });
        }
        let (recent, partial): (Vec<(usize, u64)>, Vec<usize>) = self.app.db.with_conn(|db| {
            let mut query = db.prepare("SELECT file_index,size FROM transfer_file_journal WHERE task_id=?1 AND state='received' ORDER BY publish_order DESC")?;
            let rows = query.query_map([id], |row| {
                Ok((row.get::<_, i64>(0)? as usize, row.get::<_, i64>(1)? as u64))
            })?;
            let recent = rows.collect::<Result<Vec<_>, _>>()?;
            let mut query = db.prepare("SELECT DISTINCT m.file_index FROM task_chunk_map m
                WHERE m.task_id=?1 AND NOT EXISTS (
                    SELECT 1 FROM transfer_file_journal j
                    WHERE j.task_id=m.task_id AND j.file_index=m.file_index AND j.state='received'
                ) ORDER BY m.file_index")?;
            let rows = query.query_map([id], |row| row.get::<_, i64>(0))?;
            let partial = rows
                .collect::<Result<Vec<_>, _>>()?
                .into_iter()
                .map(|file| file as usize)
                .collect();
            Ok((recent, partial))
        })?;
        let epoch = task.recovery_epoch;
        let mut files = recent
            .into_iter()
            .map(|(file, size)| (file, Some(size.to_string())))
            .collect::<Vec<_>>();
        files.extend(partial.into_iter().map(|file| (file, None)));
        Ok(crate::network::protocol::Response::RecoveryFiles { epoch, files })
    }

    pub(crate) async fn finish_partial(&self, id: &str) -> AppResult<()> {
        let task = self.record(id)?;
        if task.status == "partial_completed" {
            return Ok(());
        }
        if task
            .source_issue
            .as_ref()
            .is_none_or(|i| i.kind != "missing")
        {
            return Err(AppError::Conflict(
                "Partial completion requires a missing source file".into(),
            ));
        }
        self.edit(id, |t| {
            t.status = "finishing".into();
            t.error = None;
        })?;
        let result = async {
            if task.direction == "receive" {
                tracing::info!(task = %id, "Partial completion is waiting for queued writes");
                self.await_writes(id).await?;
                self.release_files(id);
                tracing::info!(task = %id, "Partial completion drained queued writes");
                tracing::info!(task = %id, "Partial completion is committing direct-write files");
                for (file, entry) in task.manifest.entries.iter().enumerate() {
                    if entry.directory
                        || task.targets.get(file).and_then(Option::as_ref).is_none()
                    {
                        continue;
                    }
                    if !self.file_chunks_received(id, file)? {
                        continue;
                    }
                    self.commit_ready_file(id, file).await?;
                }
                tracing::info!(task = %id, "Partial completion is scanning published files");
                let abandoned = self.missing_published_files(id).await?;
                tracing::info!(task = %id, abandoned = abandoned.len(), "Partial completion finished published-file scan");
                self.edit(id, |t| {
                    t.abandoned_files = abandoned.into_iter().collect();
                })?;
                let task = self.record(id)?;
                tracing::info!(task = %id, abandoned = task.abandoned_files.len(), "Partial completion is writing unreceived-file list");
                write_abandoned_manifest(&task)?;
                tracing::info!(task = %id, "Partial completion wrote unreceived-file list");
                self.release_files(id);
                super::paths::cleanup_stage(&self.record(id)?)?;
                tracing::info!(task = %id, "Partial completion cleaned receive staging state");
            } else {
                self.edit(id, |t| {
                    t.abandoned_files = t
                        .manifest
                        .entries
                        .iter()
                        .enumerate()
                        .filter_map(|(file, e)| {
                            let base = t.manifest.file_base(file);
                            let count = e.size.div_ceil(t.chunk_size) as usize;
                            (!e.directory
                                && !(base..base + count).all(|i| t.completed.contains(&i)))
                            .then_some(file)
                        })
                        .collect();
                })?;
            }
            self.edit(id, |t| {
                t.status = "partial_completed".into();
                t.error = None;
                t.state_revision = t.state_revision.wrapping_add(1);
                t.event("Available files were kept. The task is partially complete; unreceived files are listed as abandoned");
            })?;
            Ok(())
        }
        .await;
        if let Err(error) = &result {
            self.edit(id, |t| {
                t.status = "paused".into();
                t.error = Some(format!("Could not finish the received files: {error}"));
            })?;
        }
        result
    }

    pub(crate) fn set_source_issue(&self, id: &str, file: usize, kind: &str) -> AppResult<()> {
        if !["changed", "missing", "unavailable"].contains(&kind) {
            return Err(AppError::BadRequest("Invalid source file status".into()));
        }
        let task = self.record(id)?;
        let entry = task
            .manifest
            .entries
            .get(file)
            .ok_or_else(|| AppError::BadRequest("Invalid file index".into()))?;
        let message = match kind {
            "changed" => "The source file changed. Resuming will retransmit the current version",
            "missing" => {
                "The source file is missing. You can finish with the received files or cancel"
            }
            _ => "The source file is temporarily unavailable. Resume to try again",
        };
        tracing::warn!(task = %id, file_index = file, path = %entry.path, issue = kind, "Source file requires attention");
        self.edit(id, |t| {
            t.source_issue = Some(super::model::SourceIssue {
                file,
                kind: kind.into(),
                accepted: false,
            });
            t.status = "paused".into();
            t.error = Some(format!("{message}: {}", entry.path));
            t.state_revision = t.state_revision.wrapping_add(1);
            t.event(format!("{message}: {}", entry.path));
        })?;
        Ok(())
    }

    pub(crate) fn replace_file_entry(
        &self,
        id: &str,
        file: usize,
        entry: super::model::FileEntry,
    ) -> AppResult<()> {
        let mut task = self.record(id)?;
        let old = task
            .manifest
            .entries
            .get(file)
            .ok_or_else(|| AppError::BadRequest("Invalid file index".into()))?;
        if old.path != entry.path || old.directory || entry.directory {
            return Err(AppError::BadRequest(
                "A replacement must refer to the same regular file path".into(),
            ));
        }
        let base = task.manifest.file_base(file);
        let preserved_name = old.name.clone();
        let old_count = old.size.div_ceil(task.chunk_size) as usize;
        let new_count = entry.size.div_ceil(task.chunk_size) as usize;
        let mut completed = std::collections::BTreeSet::new();
        for index in &task.completed {
            if *index < base {
                completed.insert(*index);
            } else if *index >= base + old_count {
                completed.insert(index - old_count + new_count);
            }
        }
        let mut entries = std::mem::take(&mut task.manifest.entries);
        entries[file] = {
            let mut replacement = entry.clone();
            replacement.name = preserved_name;
            replacement
        };
        task.manifest = super::model::Manifest::new(entries, task.chunk_size, task.verify_hash);
        if task.direction == "send" {
            task.total_size = task.manifest.total();
            task.chunk_count = task.manifest.chunk_count();
        }
        task.digest = task.manifest.digest();
        task.completed = completed;
        task.completed_count = task.completed.len();
        task.completed_bytes = task
            .completed
            .iter()
            .filter_map(|i| task.manifest.chunk(*i))
            .map(|c| c.length as u64)
            .sum();
        task.source_issue = None;
        task.error = None;
        // 接收端是因为「源文件版本问题」被暂停的：新版本已确认并替换，
        // 必须同时恢复接收状态，否则它会停在 paused，发送方持续等用户操作。
        let unpaused = task.direction == "receive" && task.status == "paused";
        if unpaused {
            task.status = if task.destination.is_some() {
                "accepted"
            } else {
                "waiting"
            }
            .into();
            task.state_revision = task.state_revision.wrapping_add(1);
            task.event("A newer source file replaced the previous version. Receiving continues");
        }
        task.repair_files.insert(file);
        self.release_send_files(id);
        if let Some(runtime) = self.runtime_if_exists(id) {
            crate::locks::lock(&runtime.receive_files).remove(&file);
        }
        if task.direction == "receive" {
            let stage = super::paths::stage(&task)?;
            for suffix in ["part", "committed"] {
                let path = stage.join(format!("{file}.{suffix}"));
                if path.exists() {
                    std::fs::remove_file(path)?;
                }
            }
        }
        let json = serde_json::to_string(&task)?;
        self.app.db.with_transaction(|db| {
            db.execute(
                "UPDATE task_entries SET size=?1,modified_ms=?2 WHERE task_id=?3 AND index_no=?4",
                params![entry.size as i64, entry.modified_ms as i64, id, file as i64],
            )?;
            db.execute("DELETE FROM task_chunks WHERE task_id=?1", [id])?;
            db.execute(
                "DELETE FROM task_chunk_map WHERE task_id=?1 AND file_index=?2",
                params![id, file as i64],
            )?;
            for i in &task.completed {
                db.execute(
                    "INSERT INTO task_chunks(task_id,chunk_index) VALUES(?1,?2)",
                    params![id, *i as i64],
                )?;
            }
            db.execute(
                "DELETE FROM transfer_file_journal WHERE task_id=?1 AND file_index=?2",
                params![id, file as i64],
            )?;
            db.execute(
                "UPDATE transfer_tasks SET record=?1 WHERE id=?2",
                params![json, id],
            )?;
            Ok(())
        })?;
        crate::locks::lock(&self.tasks).insert(id.to_string(), task.clone());
        // 状态从 paused 恢复必须立即通知控制会话，否则发送方仍停在"对端已暂停"。
        if unpaused {
            self.runtime(id).state_updates.send_replace(());
            if let Some(status) = Self::control_status(&task) {
                self.runtime(id)
                    .control_events
                    .send_replace(Some((task.state_revision, status.into())));
            }
        }
        Ok(())
    }
    pub(crate) fn invalidate_file(&self, id: &str, file: usize) -> AppResult<()> {
        self.reset_file_for_retry(id, file, true).map(|_| ())
    }

    fn reset_file_for_retry(&self, id: &str, file: usize, count_repair: bool) -> AppResult<bool> {
        let task = self.record(id)?;
        if !processing(&task.status) || task.status == "finishing" {
            tracing::debug!(
                task = %id,
                file,
                status = %task.status,
                "Ignored a file retry request for a task that is no longer repairable"
            );
            return Ok(false);
        }
        let entry = task
            .manifest
            .entries
            .get(file)
            .ok_or_else(|| AppError::BadRequest("Invalid file index".into()))?;
        if count_repair {
            let attempts: i64 = self.app.db.with_transaction(|db| {
                db.execute("INSERT INTO transfer_file_repairs(task_id,file_index,attempts) VALUES(?1,?2,1) ON CONFLICT(task_id,file_index) DO UPDATE SET attempts=attempts+1",params![id,file as i64])?;
                Ok(db.query_row("SELECT attempts FROM transfer_file_repairs WHERE task_id=?1 AND file_index=?2",params![id,file as i64],|r| r.get(0))?)
            })?;
            if attempts > 3 {
                self.edit(id, |t| {
                    t.status = "failed".into();
                    t.error =
                        Some("The received file could not be restored after three attempts".into());
                })?;
                return Err(AppError::Conflict(
                    "The received file could not be restored after three attempts".into(),
                ));
            }
        }
        let received_file_chunks = if task.direction == "receive" {
            self.app.db.with_conn(|db| {
                let mut statement = db.prepare_cached(
                    "SELECT chunk_index FROM task_chunk_map WHERE task_id=?1 AND file_index=?2",
                )?;
                let rows =
                    statement.query_map(params![id, file as i64], |row| row.get::<_, i64>(0))?;
                Ok(rows
                    .collect::<Result<Vec<_>, _>>()?
                    .into_iter()
                    .map(|index| index as usize)
                    .collect::<std::collections::HashSet<_>>())
            })?
        } else {
            std::collections::HashSet::new()
        };
        let receive_completed_bytes = if task.direction == "receive" {
            self.app.db.with_conn(|db| {
                Ok(db.query_row(
                    "SELECT COALESCE(SUM(length),0) FROM task_chunk_map WHERE task_id=?1 AND file_index<>?2",
                    params![id, file as i64],
                    |row| row.get::<_, i64>(0),
                )? as u64)
            })?
        } else {
            0
        };
        let base = task.manifest.file_base(file);
        let end = base + entry.size.div_ceil(task.chunk_size) as usize;
        let mut reset = false;
        self.edit(id, |t| {
            if !processing(&t.status) || t.status == "finishing" {
                return;
            }
            reset = true;
            t.repair_files.insert(file);
            if t.direction == "receive" {
                t.completed
                    .retain(|index| !received_file_chunks.contains(index));
                let chunk_size = t.chunk_size;
                let verify_hash = t.verify_hash;
                let mut entries = std::mem::take(&mut t.manifest.entries);
                if let Some(entry) = entries.get_mut(file) {
                    // Receive manifests learn sizes only from FileEnd. Clear a
                    // failed size so retransmitted chunks are not rejected
                    // against a truncated size from the previous attempt.
                    entry.size = 0;
                }
                t.manifest = super::model::Manifest::new(entries, chunk_size, verify_hash);
                t.completed_bytes = receive_completed_bytes;
            } else {
                t.completed.retain(|index| *index < base || *index >= end);
                t.completed_bytes = t
                    .completed
                    .iter()
                    .filter_map(|index| t.manifest.chunk(*index))
                    .map(|c| c.length as u64)
                    .sum();
            }
            t.completed_count = t.completed.len();
            t.error = None;
            t.event(format!("File needs to be retransferred: {}", entry.path));
        })?;
        if !reset {
            return Ok(false);
        }
        self.save_decision(id)?;
        self.app.db.with_conn(|db| {
            if task.direction == "receive" {
                db.execute(
                    "UPDATE task_entries SET size=0 WHERE task_id=?1 AND index_no=?2",
                    params![id, file as i64],
                )?;
                db.execute(
                    "DELETE FROM task_chunk_map WHERE task_id=?1 AND file_index=?2",
                    params![id, file as i64],
                )?;
            }
            db.execute(
                "DELETE FROM transfer_file_journal WHERE task_id=?1 AND file_index=?2",
                params![id, file as i64],
            )?;
            Ok(())
        })?;
        Ok(true)
    }

    pub(crate) async fn missing_published_files(&self, id: &str) -> AppResult<Vec<usize>> {
        let task = self.record(id)?;
        tokio::task::spawn_blocking(move || {
            let mut missing = Vec::new();
            for (file, entry) in task.manifest.entries.iter().enumerate() {
                let Some(target) = task.targets.get(file).and_then(Option::as_ref) else {
                    if task.skipped_files.contains(&file) || task.abandoned_files.contains(&file) {
                        continue;
                    }
                    return Err(AppError::Conflict(format!("Missing receive target: {}", entry.path)));
                };
                if entry.directory {
                    if !std::fs::metadata(target).is_ok_and(|m| m.is_dir()) {
                        missing.push(file);
                    }
                    continue;
                }
                if !std::fs::metadata(target).is_ok_and(|m| m.is_file() && m.len() == entry.size) {
                    missing.push(file);
                }
            }
            Ok(missing)
        })
        .await
        .map_err(|e| AppError::Other(e.to_string()))?
    }
}

fn write_abandoned_manifest(task: &super::model::TaskRecord) -> AppResult<()> {
    if task.abandoned_files.is_empty() {
        return Ok(());
    }
    let destination = task
        .destination
        .as_deref()
        .ok_or_else(|| AppError::Other("Missing receive destination".into()))?;
    let output_dir = if task.top_level_count == 1 {
        task.manifest
            .entries
            .first()
            .filter(|entry| entry.directory)
            .and_then(|_| task.targets.first().and_then(Option::as_deref))
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| std::path::PathBuf::from(destination))
    } else {
        std::path::PathBuf::from(destination)
    };
    std::fs::create_dir_all(&output_dir)?;
    let mut paths = task
        .abandoned_files
        .iter()
        .filter_map(|index| task.manifest.entries.get(*index))
        .filter(|entry| !entry.directory)
        .map(|entry| entry.path.replace('\\', "/"))
        .collect::<Vec<_>>();
    paths.sort();
    let name = format!(
        "NodeSend-unreceived-files-{}.txt",
        super::paths::safe_component(&task.id)
    );
    std::fs::write(output_dir.join(name), format!("{}\n", paths.join("\n")))?;
    Ok(())
}

#[cfg(test)]
mod tests;

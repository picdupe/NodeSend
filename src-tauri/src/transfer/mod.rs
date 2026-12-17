pub mod model;
pub mod paths;
mod receive;
mod receive_state;
pub(crate) mod recovery;
mod send;
pub mod source;
mod write_queue;
use crate::locks::MutexExt;
use crate::{
    error::{AppError, AppResult},
    locks,
    service::AppService,
};
use model::{random_id, ConflictPolicy, FileEntry, Manifest, TaskRecord, TaskSnapshot};
#[cfg(target_os = "android")]
use std::path::Path;
use std::{
    collections::{BTreeSet, HashMap, HashSet},
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        Arc, Mutex, Weak,
    },
};
use tokio::sync::{mpsc, Mutex as AsyncMutex, RwLock as AsyncRwLock, Semaphore};

/// 清单落库批次（累计多少条写一次数据库）。见 [`crate::tuning::MANIFEST_PAGE`]。
pub(crate) const MANIFEST_PAGE: usize = crate::tuning::MANIFEST_PAGE;

/// 传输分块大小。见 [`crate::tuning::CHUNK_SIZE`]。
pub(crate) const CHUNK_SIZE: u64 = crate::tuning::CHUNK_SIZE;

/// 发送端同时保留的读句柄上限。见 [`crate::tuning::SEND_HANDLES_LIMIT`]。
pub(crate) const SEND_HANDLES_LIMIT: usize = crate::tuning::SEND_HANDLES_LIMIT;

/// 单个任务的运行期状态（持久化记录之外的运行时资源）。
///
/// 以前这些是 7 张按任务 ID 索引的独立集合（gates / active / write_pending /
/// committing / send_files / receive_files），各自清理、各自成键，
/// 生命周期与锁顺序只能靠人记。现在收敛成一个结构体：任务结束调用
/// [`TransferService::release_runtime`] 即整体释放。
pub(crate) struct TaskRuntime {
    pub(crate) control_events: tokio::sync::watch::Sender<Option<(u64, String)>>,
    pub(crate) state_updates: tokio::sync::watch::Sender<()>,
    pub(crate) state_sessions: AtomicUsize,
    pub(crate) state_sent_revision: AtomicU64,
    /// 串行化该任务的会话、决策与提交操作。
    pub(crate) gate: Arc<AsyncMutex<()>>,
    /// 是否有发送任务正在运行该任务。
    pub(crate) active: AtomicBool,
    /// 已入队但尚未落盘的块下标。
    /// 用于接收路径去重和 `commit` 等待本任务排空；持久化完成状态单独记录。
    pub(crate) write_pending: Mutex<HashSet<usize>>,
    pub(crate) write_pending_per_file: Mutex<HashMap<usize, usize>>,
    /// File-end messages waiting for their write lane to close and publish the file.
    pub(crate) file_end_pending: Mutex<HashMap<usize, usize>>,
    /// 是否正在执行提交。提交要对每个文件做 rename，可能持续很久，
    /// 因此提交期间**不持有**任务锁，只用该标志避免并发重复提交。
    pub(crate) committing: AtomicBool,
    /// 发送端读句柄（文件序号 → File）。同一文件的连续分块复用同一句柄，
    /// 机械盘才能保持顺序预读；总量有上限，超出即按任务回收。
    pub(crate) send_files: Mutex<HashMap<usize, Arc<AsyncMutex<source::SourceReadHandle>>>>,
    /// 已确认发送块的本地续传检查点；跨文件批量写入 SQLite。
    pub(crate) sent_chunk_checkpoints: Mutex<Vec<usize>>,
    /// 接收端目标盘写句柄（文件序号 → File）。
    pub(crate) receive_files: Mutex<HashMap<usize, Arc<AsyncMutex<tokio::fs::File>>>>,
}

impl Default for TaskRuntime {
    fn default() -> Self {
        Self {
            control_events: tokio::sync::watch::channel(None).0,
            state_updates: tokio::sync::watch::channel(()).0,
            state_sessions: AtomicUsize::new(0),
            state_sent_revision: AtomicU64::new(0),
            gate: Arc::default(),
            active: AtomicBool::new(false),
            write_pending: Mutex::default(),
            write_pending_per_file: Mutex::default(),
            file_end_pending: Mutex::default(),
            committing: AtomicBool::new(false),
            send_files: Mutex::default(),
            sent_chunk_checkpoints: Mutex::default(),
            receive_files: Mutex::default(),
        }
    }
}

pub struct TransferService {
    pub(crate) app: Arc<AppService>,
    tasks: Mutex<HashMap<String, TaskRecord>>,
    /// 按任务 ID 的运行期资源；随任务结束释放。
    runtime: Mutex<HashMap<String, Arc<TaskRuntime>>>,
    scheduler: Arc<Semaphore>,
    /// Allows unrelated files to publish concurrently while task-wide recovery,
    /// cancellation, and commit operations retain exclusive filesystem access.
    pub(crate) destination_writer: AsyncRwLock<()>,
    /// File-level publication locks prevent concurrent tasks from racing on a
    /// shared target path without serializing unrelated files.
    destination_file_writers: Mutex<HashMap<PathBuf, Weak<AsyncMutex<()>>>>,
    pub(crate) shutdown: tokio_util::sync::CancellationToken,
    /// 接收写入队列（有界，满时背压接收路径）。见 `write_queue` 模块。
    pub(crate) write_tx: mpsc::Sender<write_queue::WriteCommand>,
    pub(crate) receive_state_tx: mpsc::Sender<receive_state::PendingChunkState>,
}
impl TransferService {
    pub(crate) fn destination_file_writer(&self, target: &std::path::Path) -> Arc<AsyncMutex<()>> {
        let target = if cfg!(windows) {
            PathBuf::from(target.to_string_lossy().to_lowercase())
        } else {
            target.to_path_buf()
        };
        let mut writers = locks::lock(&self.destination_file_writers);
        writers.retain(|_, writer| writer.strong_count() > 0);
        if let Some(writer) = writers.get(&target).and_then(Weak::upgrade) {
            return writer;
        }
        let writer = Arc::new(AsyncMutex::new(()));
        writers.insert(target, Arc::downgrade(&writer));
        writer
    }

    pub fn new(app: Arc<AppService>) -> AppResult<Arc<Self>> {
        let records: Vec<String> = app.db.with_conn(|conn| {
            let mut stmt = conn.prepare("SELECT record FROM transfer_tasks")?;
            let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
            Ok(rows.collect::<Result<Vec<_>, _>>()?)
        })?;
        let mut tasks = HashMap::new();
        for json in records {
            // 单条记录反序列化失败（例如旧版本不兼容的字段）不应中断启动：
            // 跳过该任务，避免整个应用无法启动。
            let mut task: TaskRecord = match serde_json::from_str(&json) {
                Ok(task) => task,
                Err(err) => {
                    tracing::warn!("Skipped invalid transfer task record: {err}");
                    continue;
                }
            };
            if task.file_name.is_empty() {
                let paths = app.db.with_conn(|conn| {
                    let mut stmt = conn.prepare(
                        "SELECT path FROM task_entries WHERE task_id=?1 ORDER BY index_no",
                    )?;
                    let rows = stmt.query_map([task.id.as_str()], |row| row.get::<_, String>(0))?;
                    Ok(rows.collect::<Result<Vec<_>, _>>()?)
                })?;
                task.file_name = TaskRecord::file_name_from_paths(paths.iter().map(String::as_str));
                if task.file_name.is_empty() {
                    let legacy_paths = serde_json::from_str::<serde_json::Value>(&json)
                        .ok()
                        .and_then(|value| value.get("manifest").cloned())
                        .and_then(|manifest| manifest.get("entries").cloned())
                        .and_then(|entries| entries.as_array().cloned())
                        .unwrap_or_default()
                        .into_iter()
                        .filter_map(|entry| {
                            entry
                                .get("path")
                                .and_then(|path| path.as_str())
                                .map(str::to_string)
                        })
                        .collect::<Vec<_>>();
                    task.file_name =
                        TaskRecord::file_name_from_paths(legacy_paths.iter().map(String::as_str));
                }
                if !task.file_name.is_empty() {
                    let mut persisted = serde_json::from_str::<serde_json::Value>(&json)
                        .unwrap_or_else(|_| serde_json::json!({}));
                    persisted["file_name"] = serde_json::Value::String(task.file_name.clone());
                    let serialized = serde_json::to_string(&persisted)?;
                    app.db.with_conn(|conn| {
                        conn.execute(
                            "UPDATE transfer_tasks SET record=?1 WHERE id=?2",
                            rusqlite::params![serialized, task.id],
                        )?;
                        Ok(())
                    })?;
                }
            }
            if task.status == "offline" {
                task.status = "paused".into();
                task.error = None;
                task.state_revision = task.state_revision.wrapping_add(1);
                task.event("Task paused after the previous shutdown");
            }
            if [
                "connecting",
                "transferring",
                "interrupted",
                "accepted",
                "queued",
                "manual_reconnecting",
            ]
            .contains(&task.status.as_str())
            {
                task.recovery_epoch = task.recovery_epoch.saturating_add(1);
                task.status = "interrupted".into();
                task.error = None;
                task.event(
                    "The process ended unexpectedly. Waiting to restore the task connection",
                );
            }
            tasks.insert(task.id.clone(), task);
        }
        let (write_tx, write_rx) = mpsc::channel(write_queue::QUEUE_CHUNKS);
        let (receive_state_tx, receive_state_rx) = mpsc::channel(crate::tuning::QUEUE_CHUNKS);
        let service = Arc::new(Self {
            app,
            tasks: Mutex::new(tasks),
            runtime: Mutex::new(HashMap::new()),
            scheduler: Arc::new(Semaphore::new(crate::tuning::MAX_ACTIVE_SENDS)),
            destination_writer: AsyncRwLock::new(()),
            destination_file_writers: Mutex::default(),
            shutdown: tokio_util::sync::CancellationToken::new(),
            write_tx,
            receive_state_tx,
        });
        service.init_file_journal()?;
        write_queue::spawn(Arc::clone(&service), write_rx);
        receive_state::spawn(Arc::clone(&service), receive_state_rx);
        Ok(service)
    }
    pub fn snapshots(&self) -> Vec<TaskSnapshot> {
        let tasks = self
            .tasks
            .lock_or_recover()
            .values()
            .map(|task| (task.snapshot(), task.status == "completed"))
            .collect::<Vec<_>>();
        let mut tasks = tasks
            .into_iter()
            .map(|(mut snapshot, is_completed)| {
                if is_completed {
                    snapshot.completed_bytes = snapshot.total_bytes;
                }
                snapshot
            })
            .collect::<Vec<_>>();
        tasks.sort_by(|a, b| b.created_at.cmp(&a.created_at));
        tasks
    }
    #[cfg(desktop)]
    pub(crate) fn mark_live_tasks_offline(&self) {
        for task in self.snapshots() {
            if [
                "connecting",
                "queued",
                "waiting",
                "accepted",
                "transferring",
                "interrupted",
                "manual_reconnecting",
                "paused",
                "remote_paused",
            ]
            .contains(&task.status.as_str())
            {
                let _ = self.edit(&task.id, |record| {
                    record.status = "offline".into();
                    record.error = None;
                    record.event("The user exited from the tray. The task is offline and can be resumed manually");
                });
            }
        }
    }
    /// 读取任务（含运行期 bulk）：首次访问时从明细表载入并缓存回内存，
    /// 之后同一任务不再重复读库。
    ///
    /// 注意：`record()` 会克隆整份清单明细，因此**不要**在「每块/每轮巡检」的热路径里调用；
    /// 热路径请改用下面的 O(1) 访问器与增量写入方法。
    pub fn record(&self, id: &str) -> AppResult<TaskRecord> {
        self.ensure_bulk(id)?;
        let map = locks::lock(&self.tasks);
        map.get(id)
            .cloned()
            .ok_or_else(|| AppError::NotFound("Transfer task not found".into()))
    }
    pub(crate) fn insert(&self, task: TaskRecord) -> AppResult<()> {
        {
            let map = locks::lock(&self.tasks);
            if map.contains_key(&task.id) {
                return Err(AppError::Conflict("Task already exists".into()));
            }
        }
        let json = serde_json::to_string(&task)?;
        self.app.db.with_transaction(|tx| {
            tx.execute(
                "INSERT INTO transfer_tasks(id,record) VALUES(?1,?2) ON CONFLICT(id) DO UPDATE SET record=excluded.record",
                rusqlite::params![task.id, json],
            )?;
            if !task.manifest.entries.is_empty() {
                let mut stmt = tx.prepare("INSERT OR REPLACE INTO task_entries(task_id,index_no,path,size,modified_ms,directory,name) VALUES(?1,?2,?3,?4,?5,?6,?7)")?;
                for (i, entry) in task.manifest.entries.iter().enumerate() {
                    stmt.execute(rusqlite::params![
                        task.id,
                        i as i64,
                        entry.path,
                        entry.size as i64,
                        entry.modified_ms as i64,
                        entry.directory as i64,
                        entry.name
                    ])?;
                }
            }
            Ok(())
        })?;
        locks::lock(&self.tasks).insert(task.id.clone(), task);
        Ok(())
    }
    fn persist(&self, task: &TaskRecord) -> AppResult<()> {
        // 只序列化标量字段（bulk 字段标了 #[serde(skip)]），因此开销与文件数无关。
        let json = serde_json::to_string(task)?;
        self.app.db.with_conn(|conn| {
            conn.execute(
                "INSERT INTO transfer_tasks(id,record) VALUES(?1,?2) ON CONFLICT(id) DO UPDATE SET record=excluded.record",
                rusqlite::params![task.id, json],
            )?;
            Ok(())
        })
    }
    /// 增量追加一段清单明细（接收端边收边落库，不驻留内存）。`first` 为该片首条下标。
    pub(crate) fn append_entries(
        &self,
        id: &str,
        first: usize,
        entries: &[FileEntry],
    ) -> AppResult<()> {
        self.app.db.with_transaction(|tx| {
            let mut stmt = tx.prepare("INSERT OR REPLACE INTO task_entries(task_id,index_no,path,size,modified_ms,directory,name) VALUES(?1,?2,?3,?4,?5,?6,?7)")?;
            for (i, e) in entries.iter().enumerate() {
                stmt.execute(rusqlite::params![
                    id,
                    (first + i) as i64,
                    e.path,
                    e.size as i64,
                    e.modified_ms as i64,
                    e.directory as i64,
                    e.name
                ])?;
            }
            Ok(())
        })?;
        Ok(())
    }
    pub(crate) fn update_scan_progress(
        &self,
        id: &str,
        count: usize,
        directories: usize,
        total_size: u64,
        chunk_count: usize,
        last_path: &str,
    ) -> AppResult<()> {
        let mut map = locks::lock(&self.tasks);
        let task = map
            .get_mut(id)
            .ok_or_else(|| AppError::NotFound("Transfer task not found".into()))?;
        let previous = (
            task.file_count,
            task.directory_count,
            task.scan_progress_count,
            task.scan_progress_directories,
            task.total_size,
            task.chunk_count,
            task.scan_last_seq,
            task.scan_last_path.clone(),
            task.updated_at.clone(),
        );
        task.file_count = count;
        task.directory_count = directories;
        task.scan_progress_count = task.scan_progress_count.max(count);
        task.scan_progress_directories = task.scan_progress_directories.max(directories);
        task.total_size = total_size;
        task.chunk_count = chunk_count;
        task.scan_last_seq = count;
        task.scan_last_path = last_path.to_string();
        task.updated_at = chrono::Utc::now().to_rfc3339();
        if let Err(error) = self.persist(task) {
            task.file_count = previous.0;
            task.directory_count = previous.1;
            task.scan_progress_count = previous.2;
            task.scan_progress_directories = previous.3;
            task.total_size = previous.4;
            task.chunk_count = previous.5;
            task.scan_last_seq = previous.6;
            task.scan_last_path = previous.7;
            task.updated_at = previous.8;
            return Err(error);
        }
        Ok(())
    }
    pub(crate) fn update_live_scan_progress(
        &self,
        id: &str,
        count: usize,
        directories: usize,
    ) -> AppResult<()> {
        let mut map = locks::lock(&self.tasks);
        let task = map
            .get_mut(id)
            .ok_or_else(|| AppError::NotFound("Transfer task not found".into()))?;
        task.scan_progress_count = task.scan_progress_count.max(count);
        task.scan_progress_directories = task.scan_progress_directories.max(directories);
        Ok(())
    }
    pub(crate) fn append_source_batch(
        &self,
        id: &str,
        first: usize,
        entries: &[FileEntry],
        directories: usize,
        total_size: u64,
        chunk_count: usize,
    ) -> AppResult<()> {
        // bulk 明细在锁外载入（见 ensure_bulk），避免读几十万行时占住任务锁。
        self.ensure_bulk(id)?;
        let mut map = locks::lock(&self.tasks);
        self.load_bulk_locked(&mut map, id)?;
        let task = map
            .get_mut(id)
            .ok_or_else(|| AppError::NotFound("Send task not found".into()))?;
        if task.manifest.entries.len() != first {
            return Err(AppError::Conflict(
                "Local manifest cursor does not match persisted entries".into(),
            ));
        }
        let previous = (
            task.file_count,
            task.directory_count,
            task.scan_progress_count,
            task.scan_progress_directories,
            task.total_size,
            task.chunk_count,
            task.scan_last_seq,
            task.scan_last_path.clone(),
            task.updated_at.clone(),
        );
        let mut all = std::mem::take(&mut task.manifest.entries);
        all.extend(entries.iter().cloned());
        task.manifest = Manifest::new(all, task.chunk_size, task.verify_hash);
        task.file_count = first + entries.len();
        task.directory_count = directories;
        task.scan_progress_count = task.scan_progress_count.max(task.file_count);
        task.scan_progress_directories = task.scan_progress_directories.max(directories);
        // Keep the pre-scan total stable while the detailed manifest is streamed;
        // the final manifest replaces it in `finish_source_scan`.
        task.total_size = task.total_size.max(total_size);
        task.chunk_count = chunk_count;
        task.scan_last_seq = task.file_count;
        task.scan_last_path = entries
            .last()
            .map(|entry| entry.path.clone())
            .unwrap_or_default();
        task.updated_at = chrono::Utc::now().to_rfc3339();
        let json = serde_json::to_string(&*task)?;
        let persisted = self.app.db.with_transaction(|tx| {
            let mut stmt = tx.prepare("INSERT OR REPLACE INTO task_entries(task_id,index_no,path,size,modified_ms,directory) VALUES(?1,?2,?3,?4,?5,?6)")?;
            for (i, entry) in entries.iter().enumerate() {
                stmt.execute(rusqlite::params![
                    id,
                    (first + i) as i64,
                    entry.path,
                    entry.size as i64,
                    entry.modified_ms as i64,
                    entry.directory as i64
                ])?;
            }
            tx.execute(
                "UPDATE transfer_tasks SET record=?1 WHERE id=?2",
                rusqlite::params![json, id],
            )?;
            Ok(())
        });
        if let Err(error) = persisted {
            let mut entries = std::mem::take(&mut task.manifest.entries);
            entries.truncate(first);
            task.manifest = Manifest::new(entries, task.chunk_size, task.verify_hash);
            task.file_count = previous.0;
            task.directory_count = previous.1;
            task.scan_progress_count = previous.2;
            task.scan_progress_directories = previous.3;
            task.total_size = previous.4;
            task.chunk_count = previous.5;
            task.scan_last_seq = previous.6;
            task.scan_last_path = previous.7;
            task.updated_at = previous.8;
            return Err(error);
        }
        Ok(())
    }
    pub(crate) fn finish_source_scan(&self, id: &str, digest: String) -> AppResult<()> {
        let mut map = locks::lock(&self.tasks);
        let task = map
            .get_mut(id)
            .ok_or_else(|| AppError::NotFound("Send task not found".into()))?;
        let previous = (
            task.file_count,
            task.directory_count,
            task.scan_progress_count,
            task.scan_progress_directories,
            task.total_size,
            task.chunk_count,
            task.digest.clone(),
            task.scan_last_seq,
            task.scan_last_path.clone(),
            task.scan_complete,
            task.updated_at.clone(),
        );
        task.file_count = task.manifest.entries.len();
        task.directory_count = task
            .manifest
            .entries
            .iter()
            .filter(|entry| entry.directory)
            .count();
        task.scan_progress_count = task.file_count;
        task.scan_progress_directories = task.directory_count;
        task.total_size = task.manifest.total();
        task.chunk_count = task.manifest.chunk_count();
        task.digest = digest;
        task.scan_last_seq = task.file_count;
        task.scan_last_path = task
            .manifest
            .entries
            .last()
            .map(|entry| entry.path.clone())
            .unwrap_or_default();
        task.scan_complete = true;
        task.updated_at = chrono::Utc::now().to_rfc3339();
        if let Err(error) = self.persist(task) {
            task.file_count = previous.0;
            task.directory_count = previous.1;
            task.scan_progress_count = previous.2;
            task.scan_progress_directories = previous.3;
            task.total_size = previous.4;
            task.chunk_count = previous.5;
            task.digest = previous.6;
            task.scan_last_seq = previous.7;
            task.scan_last_path = previous.8;
            task.scan_complete = previous.9;
            task.updated_at = previous.10;
            return Err(error);
        }
        Ok(())
    }
    fn load_bulk_locked(&self, map: &mut HashMap<String, TaskRecord>, id: &str) -> AppResult<()> {
        let Some(base) = map.get(id) else {
            return Ok(());
        };
        if base.bulk_loaded() {
            return Ok(());
        }
        let loaded = self.read_bulk(base)?;
        map.insert(id.to_string(), loaded);
        Ok(())
    }
    /// 确保运行期 bulk 已载入，且**读库过程不持有任务锁**。
    ///
    /// `read_bulk` 要读几十万行明细（1 TB/20 万文件场景），若在锁内执行，
    /// UI 每秒一次的状态快照会被整段卡住。这里的顺序是：
    /// 锁内只取标量快照 → 锁外读库装配 → 再锁一次写回；期间若别的线程已经
    /// 装配完成，则保留它的结果（避免覆盖更新的状态字段）。
    ///
    /// 注意：DB 是明细与汇总标量的唯一权威（条目先落库、游标后推进），因此
    /// 由 `read_bulk` 重算的标量可以整体采用。
    fn ensure_bulk(&self, id: &str) -> AppResult<()> {
        let base = {
            let map = locks::lock(&self.tasks);
            let task = map
                .get(id)
                .ok_or_else(|| AppError::NotFound("Transfer task not found".into()))?;
            if task.bulk_loaded() {
                return Ok(());
            }
            task.clone()
        };
        let loaded = self.read_bulk(&base)?;
        let mut map = locks::lock(&self.tasks);
        let Some(current) = map.get_mut(id) else {
            return Ok(());
        };
        if current.bulk_loaded() {
            return Ok(());
        }
        // A manifest page or receive decision may have advanced while reading SQLite.
        if current.file_count != base.file_count
            || current.state_revision != base.state_revision
            || current.updated_at != base.updated_at
        {
            return self.load_bulk_locked(&mut map, id);
        }
        // 只采用明细与由明细重算的标量；其它字段（状态、错误、事件、决策）保持当前值。
        current.manifest = loaded.manifest;
        if current.file_name.is_empty() {
            current.file_name = loaded.file_name;
        }
        current.targets = loaded.targets;
        current.completed = loaded.completed;
        current.skipped_files = loaded.skipped_files;
        current.file_count = loaded.file_count;
        current.directory_count = loaded.directory_count;
        current.total_size = loaded.total_size;
        current.chunk_count = loaded.chunk_count;
        current.completed_count = loaded.completed_count;
        current.completed_bytes = loaded.completed_bytes;
        current.skipped_bytes = loaded.skipped_bytes;
        Ok(())
    }
    /// 从明细表读取运行期 bulk，并据表内容重算汇总标量（表为唯一权威）。
    fn read_bulk(&self, base: &TaskRecord) -> AppResult<TaskRecord> {
        let mut task = base.clone();
        let entries = self.app.db.with_conn(|conn| {
            let mut stmt = conn.prepare("SELECT path,size,modified_ms,directory,name FROM task_entries WHERE task_id=?1 ORDER BY index_no")?;
            let rows = stmt.query_map([base.id.as_str()], |r| {
                Ok(FileEntry {
                    path: r.get(0)?,
                    size: r.get::<_, i64>(1)? as u64,
                    modified_ms: r.get::<_, i64>(2)? as u64,
                    directory: r.get::<_, i64>(3)? != 0,
                    name: r.get(4)?,
                })
            })?;
            let mut entries = Vec::new();
            for row in rows {
                entries.push(row?);
            }
            Ok(entries)
        })?;
        task.manifest = Manifest::new(entries, base.chunk_size, base.verify_hash);
        if task.file_name.is_empty() {
            task.refresh_file_name();
        }
        // 汇总标量：**仅在清单完整时**按明细重算。残缺清单（清单传输中断）不得覆盖
        // 标量，否则 `file_count` 会被截断成已收片段数，导致「是否收齐」被误判。
        if task.manifest.entries.len() == base.file_count {
            task.file_count = task.manifest.entries.len();
            task.directory_count = task.manifest.entries.iter().filter(|e| e.directory).count();
            if base.direction == "send" {
                task.total_size = task.manifest.total();
                task.chunk_count = task.manifest.chunk_count();
            } else {
                // 接收端路径清单不含单文件大小；总量来自发送端扫描摘要，块数在收块时增长。
                task.total_size = base.total_size;
                task.chunk_count = base.chunk_count;
            }
        }
        let (completed, skipped, targets) = self.app.db.with_conn(|conn| {
            let mut completed = BTreeSet::new();
            {
                let mut stmt =
                    conn.prepare("SELECT chunk_index FROM task_chunks WHERE task_id=?1")?;
                let rows = stmt.query_map([base.id.as_str()], |r| r.get::<_, i64>(0))?;
                for row in rows {
                    completed.insert(row? as usize);
                }
            }
            let mut skipped = BTreeSet::new();
            {
                let mut stmt =
                    conn.prepare("SELECT file_index FROM task_skipped WHERE task_id=?1")?;
                let rows = stmt.query_map([base.id.as_str()], |r| r.get::<_, i64>(0))?;
                for row in rows {
                    skipped.insert(row? as usize);
                }
            }
            let mut targets: Vec<Option<String>> = vec![
                None;
                base.file_count
                    .max(task.manifest.entries.len())
                    .max(task.targets.len())
            ];
            {
                let mut stmt =
                    conn.prepare("SELECT file_index,target FROM task_targets WHERE task_id=?1")?;
                let rows = stmt.query_map([base.id.as_str()], |r| {
                    Ok((r.get::<_, i64>(0)? as usize, r.get::<_, String>(1)?))
                })?;
                for row in rows {
                    let (i, target) = row?;
                    if let Some(slot) = targets.get_mut(i) {
                        *slot = Some(target);
                    }
                }
            }
            Ok((completed, skipped, targets))
        })?;
        task.completed = completed;
        task.skipped_files = skipped;
        task.targets = targets;
        // 汇总标量一律按表重算，避免与明细不一致。
        task.completed_count = task.completed.len();
        task.completed_bytes = if task.direction == "receive" {
            self.app.db.with_conn(|conn| {
                Ok(conn.query_row(
                    "SELECT COALESCE(SUM(length),0) FROM task_chunk_map m
                     WHERE m.task_id=?1 AND NOT EXISTS (
                         SELECT 1 FROM task_skipped s WHERE s.task_id=m.task_id AND s.file_index=m.file_index
                     )",
                    [base.id.as_str()],
                    |row| row.get::<_, i64>(0),
                )? as u64)
            })?
        } else {
            task.completed
                .iter()
                .filter_map(|i| task.manifest.chunk(*i))
                .filter(|c| !task.skipped_files.contains(&c.file))
                .map(|c| c.length as u64)
                .sum()
        };
        task.skipped_bytes = task
            .skipped_files
            .iter()
            .filter_map(|i| task.manifest.entries.get(*i))
            .map(|e| e.size)
            .sum();
        Ok(task)
    }
    /// 记录一个已发送块：内存去重 + 增量写 `task_chunks` + 推进进度标量。
    #[cfg(test)]
    pub(crate) fn mark_chunk_done(&self, id: &str, index: usize, bytes: u64) -> AppResult<bool> {
        self.ensure_bulk(id)?;
        let mut map = locks::lock(&self.tasks);
        self.load_bulk_locked(&mut map, id)?;
        let task = map
            .get_mut(id)
            .ok_or_else(|| AppError::NotFound("Task not found".into()))?;
        let old_status = task.status.clone();
        let old_count = task.completed_count;
        let old_bytes = task.completed_bytes;
        let old_updated_at = task.updated_at.clone();
        let inserted = task.completed.insert(index);
        let mut changed = inserted;
        if inserted {
            task.completed_count = task.completed.len();
            task.completed_bytes = task.completed_bytes.saturating_add(bytes);
        }
        if task.status == "accepted" {
            task.status = "transferring".into();
            changed = true;
        }
        if !changed {
            return Ok(false);
        }
        task.updated_at = chrono::Utc::now().to_rfc3339();
        let json = serde_json::to_string(&*task)?;
        let persisted = self.app.db.with_transaction(|tx| {
            if inserted {
                tx.execute(
                    "INSERT OR IGNORE INTO task_chunks(task_id,chunk_index) VALUES(?1,?2)",
                    rusqlite::params![id, index as i64],
                )?;
            }
            tx.execute(
                "UPDATE transfer_tasks SET record=?1 WHERE id=?2",
                rusqlite::params![json, id],
            )?;
            Ok(())
        });
        if let Err(error) = persisted {
            if inserted {
                task.completed.remove(&index);
            }
            task.completed_count = old_count;
            task.completed_bytes = old_bytes;
            task.status = old_status;
            task.updated_at = old_updated_at;
            return Err(error);
        }
        Ok(true)
    }

    /// Update sender progress for an acknowledged chunk without synchronously writing SQLite.
    /// The receiver's persisted chunk map is authoritative during resume; callers batch these
    /// sender-side checkpoints and persist them before the file-end/commit barrier.
    pub(crate) fn mark_sent_chunk_in_memory(
        &self,
        id: &str,
        index: usize,
        bytes: u64,
    ) -> AppResult<bool> {
        self.ensure_bulk(id)?;
        let mut map = locks::lock(&self.tasks);
        self.load_bulk_locked(&mut map, id)?;
        let task = map
            .get_mut(id)
            .ok_or_else(|| AppError::NotFound("Task not found".into()))?;
        if !task.completed.insert(index) {
            return Ok(false);
        }
        task.completed_count = task.completed.len();
        task.completed_bytes = task.completed_bytes.saturating_add(bytes);
        if ["queued", "connecting", "waiting", "accepted"].contains(&task.status.as_str()) {
            task.status = "transferring".into();
            task.event("File data transfer started");
        }
        Ok(true)
    }

    /// Persist a batch of sender ACK checkpoints with one SQLite transaction.
    pub(crate) fn persist_sent_chunks(&self, id: &str, indices: &[usize]) -> AppResult<()> {
        self.persist_sent_chunks_inner(id, indices, false)
    }

    /// Persist the remaining sender checkpoints at the end of a successful send phase.
    pub(crate) fn flush_sent_chunks(&self, id: &str) -> AppResult<()> {
        self.persist_sent_chunks_inner(id, &[], true)
    }

    fn persist_sent_chunks_inner(&self, id: &str, indices: &[usize], force: bool) -> AppResult<()> {
        self.ensure_bulk(id)?;
        let runtime = self.runtime(id);
        let batch = {
            let mut pending = locks::lock(&runtime.sent_chunk_checkpoints);
            pending.extend_from_slice(indices);
            if !force && pending.len() < crate::tuning::SEND_CHECKPOINT_BATCH_SIZE {
                return Ok(());
            }
            std::mem::take(&mut *pending)
        };
        if batch.is_empty() {
            return Ok(());
        }

        let result = (|| {
            let mut map = locks::lock(&self.tasks);
            self.load_bulk_locked(&mut map, id)?;
            let task = map
                .get_mut(id)
                .ok_or_else(|| AppError::NotFound("Task not found".into()))?;
            task.updated_at = chrono::Utc::now().to_rfc3339();
            let json = serde_json::to_string(&*task)?;
            self.app.db.with_transaction(|tx| {
                for index in &batch {
                    tx.execute(
                        "INSERT OR IGNORE INTO task_chunks(task_id,chunk_index) VALUES(?1,?2)",
                        rusqlite::params![id, *index as i64],
                    )?;
                }
                tx.execute(
                    "UPDATE transfer_tasks SET record=?1 WHERE id=?2",
                    rusqlite::params![json, id],
                )?;
                Ok(())
            })?;
            Ok(())
        })();
        if let Err(error) = result {
            locks::lock(&runtime.sent_chunk_checkpoints).extend(batch);
            return Err(error);
        }
        Ok(())
    }

    /// 接收数据块完成内存校验并进入有界队列后，立即持久化该块的续传状态。
    pub(crate) async fn persist_received_chunk(
        &self,
        id: &str,
        index: usize,
        file: usize,
        offset: u64,
        bytes: u64,
    ) -> AppResult<bool> {
        let (reply, result) = tokio::sync::oneshot::channel();
        self.receive_state_tx
            .send(receive_state::PendingChunkState {
                task_id: id.to_string(),
                index,
                file,
                offset,
                bytes,
                reply,
            })
            .await
            .map_err(|_| AppError::Other("Receive state queue is closed".into()))?;
        result
            .await
            .map_err(|_| AppError::Other("Receive state writer stopped".into()))?
            .map_err(AppError::Other)
    }

    fn persist_received_chunks_batch(
        &self,
        chunks: &[receive_state::ChunkStateRecord],
    ) -> AppResult<Vec<bool>> {
        let mut task_ids = chunks
            .iter()
            .map(|chunk| chunk.task_id.as_str())
            .collect::<Vec<_>>();
        task_ids.sort_unstable();
        task_ids.dedup();
        for id in &task_ids {
            self.ensure_bulk(id)?;
        }

        let mut tasks = locks::lock(&self.tasks);
        for id in &task_ids {
            self.load_bulk_locked(&mut tasks, id)?;
        }
        let mut inserted = Vec::with_capacity(chunks.len());
        for chunk in chunks {
            let task = tasks
                .get(&chunk.task_id)
                .ok_or_else(|| AppError::NotFound("Task not found".into()))?;
            if chunk.file >= task.manifest.entries.len()
                || task.manifest.entries[chunk.file].directory
            {
                return Err(AppError::BadRequest("Invalid file index".into()));
            }
            inserted.push(!task.completed.contains(&chunk.index));
        }

        self.app.db.with_transaction(|tx| {
            let mut chunk_stmt = tx.prepare_cached(
                "INSERT OR IGNORE INTO task_chunks(task_id,chunk_index) VALUES(?1,?2)",
            )?;
            let mut map_stmt = tx.prepare_cached(
                "INSERT INTO task_chunk_map(task_id,chunk_index,file_index,offset,length) VALUES(?1,?2,?3,?4,?5)",
            )?;
            for (chunk, is_new) in chunks.iter().zip(&inserted) {
                if !is_new {
                    continue;
                }
                chunk_stmt.execute(rusqlite::params![chunk.task_id, chunk.index as i64])?;
                map_stmt.execute(rusqlite::params![
                    chunk.task_id,
                    chunk.index as i64,
                    chunk.file as i64,
                    chunk.offset as i64,
                    chunk.bytes as i64
                ])?;
            }
            Ok(())
        })?;

        let updated_at = chrono::Utc::now().to_rfc3339();
        for (chunk, is_new) in chunks.iter().zip(&inserted) {
            if !is_new {
                continue;
            }
            let task = tasks
                .get_mut(&chunk.task_id)
                .expect("validated task remains present while locked");
            task.completed.insert(chunk.index);
            task.completed_count = task.completed.len();
            task.chunk_count = task.chunk_count.max(chunk.index.saturating_add(1));
            if !task.skipped_files.contains(&chunk.file) {
                task.completed_bytes = task.completed_bytes.saturating_add(chunk.bytes);
            }
            task.updated_at.clone_from(&updated_at);
        }
        Ok(inserted)
    }

    pub(crate) fn mark_skipped(&self, id: &str, file: usize) -> AppResult<()> {
        self.mark_skipped_with_reason(id, file, "Source file changed")
    }
    #[cfg(target_os = "android")]
    pub(crate) fn mark_conflict_skipped(&self, id: &str, file: usize) -> AppResult<()> {
        self.mark_skipped_with_reason(
            id,
            file,
            "A file with the same name already exists in the destination",
        )
    }
    fn mark_skipped_with_reason(&self, id: &str, file: usize, reason: &str) -> AppResult<()> {
        self.ensure_bulk(id)?;
        let mut map = locks::lock(&self.tasks);
        self.load_bulk_locked(&mut map, id)?;
        let task = map
            .get_mut(id)
            .ok_or_else(|| AppError::NotFound("Task not found".into()))?;
        let entry = task
            .manifest
            .entries
            .get(file)
            .cloned()
            .ok_or_else(|| AppError::BadRequest("Invalid file index".into()))?;
        let base = task.manifest.file_base(file);
        let count = if entry.directory {
            0
        } else {
            entry.size.div_ceil(task.chunk_size) as usize
        };
        let old_count = task.completed_count;
        let old_skipped_bytes = task.skipped_bytes;
        let old_skipped_paths = task.skipped_paths.clone();
        let old_events = task.events.clone();
        let old_updated_at = task.updated_at.clone();
        let old_target = task.targets.get(file).cloned();
        let was_skipped = task.skipped_files.contains(&file);
        let mut added = Vec::new();
        for index in base..base + count {
            if task.completed.insert(index) {
                added.push(index);
            }
        }
        task.completed_count = task.completed.len();
        if task.targets.len() > file {
            task.targets[file] = None;
        }
        let newly = !was_skipped;
        task.note_skipped(file, entry.size, &entry.path);
        #[cfg(target_os = "android")]
        if task.android_media_library {
            task.receive_directories = task
                .manifest
                .entries
                .iter()
                .enumerate()
                .filter(|(index, entry)| {
                    !entry.directory
                        && task.targets.get(*index).and_then(Option::as_ref).is_some()
                        && !task.skipped_files.contains(index)
                })
                .map(|(_, entry)| paths::android_media_directory(&entry.path).to_string())
                .collect();
        }
        if newly {
            task.event(format!("{reason}, skipped: {}", entry.path));
        }
        let json = serde_json::to_string(&*task)?;
        let persisted = self.app.db.with_transaction(|tx| {
            {
                let mut stmt = tx.prepare(
                    "INSERT OR IGNORE INTO task_chunks(task_id,chunk_index) VALUES(?1,?2)",
                )?;
                for index in &added {
                    stmt.execute(rusqlite::params![id, *index as i64])?;
                }
            }
            tx.execute(
                "INSERT OR IGNORE INTO task_skipped(task_id,file_index) VALUES(?1,?2)",
                rusqlite::params![id, file as i64],
            )?;
            tx.execute(
                "DELETE FROM task_targets WHERE task_id=?1 AND file_index=?2",
                rusqlite::params![id, file as i64],
            )?;
            tx.execute(
                "UPDATE transfer_tasks SET record=?1 WHERE id=?2",
                rusqlite::params![json, id],
            )?;
            Ok(())
        });
        if let Err(error) = persisted {
            for index in added {
                task.completed.remove(&index);
            }
            task.completed_count = old_count;
            task.skipped_bytes = old_skipped_bytes;
            task.skipped_paths = old_skipped_paths;
            task.events = old_events;
            task.updated_at = old_updated_at;
            if !was_skipped {
                task.skipped_files.remove(&file);
            }
            if let Some(target) = task.targets.get_mut(file) {
                if let Some(previous_target) = old_target {
                    *target = previous_target;
                }
            }
            return Err(error);
        }
        drop(map);
        Ok(())
    }
    /// `decide` 后把内存中的「目标路径 + 已完成集合 + 转写目标字节数」整体写回明细表。
    pub(crate) fn save_decision(&self, id: &str) -> AppResult<()> {
        let mut map = locks::lock(&self.tasks);
        self.load_bulk_locked(&mut map, id)?;
        let task = map.get(id).ok_or_else(|| AppError::NotFound("Task not found".into()))?;
        self.persist_decision(task)
    }

    fn persist_decision(&self, task: &TaskRecord) -> AppResult<()> {
        let id = task.id.as_str();
        let json = serde_json::to_string(task)?;
        self.app.db.with_transaction(|tx| {
            tx.execute("UPDATE transfer_tasks SET record=?2 WHERE id=?1", [id, json.as_str()])?;
            for file in &task.skipped_files {
                tx.execute(
                    "INSERT OR IGNORE INTO task_skipped(task_id,file_index) VALUES(?1,?2)",
                    rusqlite::params![id, *file as i64],
                )?;
            }
            tx.execute("DELETE FROM task_targets WHERE task_id=?1", [id])?;
            tx.execute("DELETE FROM task_chunks WHERE task_id=?1", [id])?;
            {
                let mut stmt = tx.prepare(
                    "INSERT OR REPLACE INTO task_targets(task_id,file_index,target) VALUES(?1,?2,?3)",
                )?;
                for (i, target) in task.targets.iter().enumerate() {
                    if let Some(value) = target {
                        stmt.execute(rusqlite::params![id, i as i64, value])?;
                    }
                }
            }
            {
                let mut stmt =
                    tx.prepare("INSERT OR IGNORE INTO task_chunks(task_id,chunk_index) VALUES(?1,?2)")?;
                for index in &task.completed {
                    stmt.execute(rusqlite::params![id, *index as i64])?;
                }
            }
            Ok(())
        })?;
        Ok(())
    }
    /// 只读的状态（热路径用，不加载明细）。
    pub(crate) fn status_of(&self, id: &str) -> AppResult<String> {
        locks::lock(&self.tasks)
            .get(id)
            .map(|t| t.status.clone())
            .ok_or_else(|| AppError::NotFound("Task not found".into()))
    }
    /// 清单是否已完整收齐（`task_entries` 行数 == 标量 `file_count`）与清单指纹。
    /// 不加载明细，供重复 `Offer` 判定「清单是否需重新传输」。
    pub(crate) fn manifest_received(&self, id: &str) -> AppResult<(String, bool)> {
        let (digest, expected, task_complete) = {
            let map = locks::lock(&self.tasks);
            let task = map
                .get(id)
                .ok_or_else(|| AppError::NotFound("Task not found".into()))?;
            (task.digest.clone(), task.file_count, task.scan_complete)
        };
        let count: i64 = self.app.db.with_conn(|conn| {
            Ok(conn.query_row(
                "SELECT COUNT(*) FROM task_entries WHERE task_id=?1",
                [id],
                |r| r.get(0),
            )?)
        })?;
        Ok((digest, task_complete && count as usize == expected))
    }
    /// 清空某任务已收的清单片段（清单传输中断后重传前调用），并让内存缓存失效，
    /// 使后续 `record()` 从明细表重新载入完整清单。
    pub(crate) fn clear_entries(&self, id: &str) -> AppResult<()> {
        let mut map = locks::lock(&self.tasks);
        if let Some(task) = map.get_mut(id) {
            let previous_manifest = std::mem::replace(&mut task.manifest, Manifest::default());
            let previous = (
                task.file_count,
                task.directory_count,
                task.scan_progress_count,
                task.scan_progress_directories,
                task.total_size,
                task.chunk_count,
                task.scan_last_seq,
                task.scan_last_path.clone(),
                task.scan_complete,
                task.updated_at.clone(),
            );
            task.file_count = 0;
            task.directory_count = 0;
            task.scan_progress_count = 0;
            task.scan_progress_directories = 0;
            task.total_size = 0;
            task.chunk_count = 0;
            task.scan_last_seq = 0;
            task.scan_last_path.clear();
            task.scan_complete = false;
            task.updated_at = chrono::Utc::now().to_rfc3339();
            let json = serde_json::to_string(&*task)?;
            let persisted = self.app.db.with_transaction(|tx| {
                tx.execute("DELETE FROM task_entries WHERE task_id=?1", [id])?;
                tx.execute("DELETE FROM task_chunks WHERE task_id=?1", [id])?;
                tx.execute("DELETE FROM task_chunk_map WHERE task_id=?1", [id])?;
                tx.execute(
                    "UPDATE transfer_tasks SET record=?1 WHERE id=?2",
                    rusqlite::params![json, id],
                )?;
                Ok(())
            });
            if let Err(error) = persisted {
                task.manifest = previous_manifest;
                task.file_count = previous.0;
                task.directory_count = previous.1;
                task.scan_progress_count = previous.2;
                task.scan_progress_directories = previous.3;
                task.total_size = previous.4;
                task.chunk_count = previous.5;
                task.scan_last_seq = previous.6;
                task.scan_last_path = previous.7;
                task.scan_complete = previous.8;
                task.updated_at = previous.9;
                return Err(error);
            }
        }
        Ok(())
    }
    /// 按需分页读取清单明细（供 IPC：避免把整份清单一次传到前端）。返回该页明细与总数。
    pub fn entries_page(
        &self,
        id: &str,
        offset: usize,
        limit: usize,
    ) -> AppResult<(Vec<FileEntry>, usize)> {
        let limit = limit.clamp(1, 1000);
        self.app.db.with_conn(|conn| {
            let total: i64 = conn.query_row(
                "SELECT COUNT(*) FROM task_entries WHERE task_id=?1",
                [id],
                |r| r.get(0),
            )?;
            let mut stmt = conn.prepare("SELECT path,size,modified_ms,directory,name FROM task_entries WHERE task_id=?1 ORDER BY index_no LIMIT ?2 OFFSET ?3")?;
            let rows = stmt.query_map(rusqlite::params![id, limit as i64, offset as i64], |r| {
                Ok(FileEntry {
                    path: r.get(0)?,
                    size: r.get::<_, i64>(1)? as u64,
                    modified_ms: r.get::<_, i64>(2)? as u64,
                    directory: r.get::<_, i64>(3)? != 0,
                    name: r.get(4)?,
                })
            })?;
            let mut entries = Vec::new();
            for row in rows {
                entries.push(row?);
            }
            Ok((entries, total as usize))
        })
    }
    /// 已持久化的块状态：用于恢复、进度和完成判定。
    pub(crate) fn is_completed(&self, id: &str, index: usize) -> bool {
        self.tasks
            .lock_or_recover()
            .get(id)
            .map(|t| t.completed.contains(&index))
            .unwrap_or(false)
    }
    pub(crate) fn verify_hash_of(&self, id: &str) -> AppResult<bool> {
        locks::lock(&self.tasks)
            .get(id)
            .map(|task| task.verify_hash)
            .ok_or_else(|| AppError::NotFound("Task not found".into()))
    }
    pub(crate) fn is_received(&self, id: &str, index: usize) -> bool {
        self.is_completed(id, index)
    }
    pub(crate) fn file_chunks_received(&self, id: &str, file: usize) -> AppResult<bool> {
        self.ensure_bulk(id)?;
        self.app.db.with_conn(|db| {
            Ok(db.query_row(
                "SELECT EXISTS(SELECT 1 FROM transfer_file_journal WHERE task_id=?1 AND file_index=?2 AND state='received')",
                rusqlite::params![id, file as i64],
                |row| row.get(0),
            )?)
        })
    }
    pub(crate) fn received_file_indices(&self, id: &str) -> AppResult<HashSet<usize>> {
        self.app.db.with_conn(|db| {
            let mut stmt = db.prepare_cached(
                "SELECT file_index FROM transfer_file_journal WHERE task_id=?1 AND state='received'",
            )?;
            let rows = stmt.query_map([id], |row| row.get::<_, i64>(0))?;
            Ok(rows
                .collect::<Result<Vec<_>, _>>()?
                .into_iter()
                .map(|index| index as usize)
                .collect())
        })
    }
    pub(crate) fn validate_receive_chunk_order(
        &self,
        id: &str,
        file: usize,
        _index: usize,
        offset: u64,
        length: usize,
    ) -> AppResult<()> {
        self.ensure_bulk(id)?;
        let (valid_file, chunk_size, file_size) = {
            let tasks = locks::lock(&self.tasks);
            let task = tasks
                .get(id)
                .ok_or_else(|| AppError::NotFound("Task not found".into()))?;
            let entry = task
                .manifest
                .entries
                .get(file)
                .ok_or_else(|| AppError::BadRequest("Invalid file index".into()))?;
            (!entry.directory, task.chunk_size, entry.size)
        };
        if !valid_file {
            return Err(AppError::Conflict(
                "Cannot receive chunks for a directory".into(),
            ));
        }
        if chunk_size == 0
            || length == 0
            || length as u64 > chunk_size
            || offset % chunk_size != 0
            || (file_size > 0 && offset >= file_size)
        {
            return Err(AppError::BadRequest("Invalid file chunk range".into()));
        }
        if file_size > 0 {
            let expected_length = (file_size - offset).min(chunk_size);
            if length as u64 != expected_length {
                return Err(AppError::Conflict(
                    "Chunk length does not match its file position".into(),
                ));
            }
        }
        // The receiver learns file sizes only from FileEnd, and file chunks are
        // sent concurrently. Therefore the sender's global chunk index cannot
        // be recomputed from this path-only manifest. Persisting the index and
        // the unique (file, offset) constraint provide the resume/dedup checks.
        Ok(())
    }
    pub(crate) fn file_write_pending(&self, id: &str, file: usize) -> AppResult<bool> {
        self.ensure_bulk(id)?;
        {
            let tasks = locks::lock(&self.tasks);
            let task = tasks
                .get(id)
                .ok_or_else(|| AppError::NotFound("Task not found".into()))?;
            if file >= task.manifest.entries.len() {
                return Err(AppError::BadRequest("Invalid file index".into()));
            }
        }
        let runtime = self.runtime_if_exists(id);
        let Some(runtime) = runtime else {
            return Ok(false);
        };
        let pending = locks::lock(&runtime.write_pending_per_file)
            .get(&file)
            .copied()
            .unwrap_or_default()
            > 0;
        Ok(pending)
    }
    pub(crate) fn mark_write_pending(&self, id: &str, index: usize, file: usize) -> bool {
        let runtime = self.runtime(id);
        if locks::lock(&runtime.write_pending).insert(index) {
            *locks::lock(&runtime.write_pending_per_file)
                .entry(file)
                .or_default() += 1;
            true
        } else {
            false
        }
    }
    pub(crate) fn clear_write_pending(&self, id: &str, index: usize, file: usize) {
        let Some(runtime) = self.runtime_if_exists(id) else {
            return;
        };
        if locks::lock(&runtime.write_pending).remove(&index) {
            let mut pending = locks::lock(&runtime.write_pending_per_file);
            if let Some(count) = pending.get_mut(&file) {
                *count = count.saturating_sub(1);
                if *count == 0 {
                    pending.remove(&file);
                }
            }
        }
    }
    pub(crate) fn mark_file_end_pending(&self, id: &str, file: usize) {
        *locks::lock(&self.runtime(id).file_end_pending)
            .entry(file)
            .or_default() += 1;
    }
    pub(crate) fn clear_file_end_pending(&self, id: &str, file: usize) {
        let Some(runtime) = self.runtime_if_exists(id) else {
            return;
        };
        let mut pending = locks::lock(&runtime.file_end_pending);
        if let Some(count) = pending.get_mut(&file) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                pending.remove(&file);
            }
        }
    }
    pub(crate) fn is_skipped(&self, id: &str, file: usize) -> bool {
        self.tasks
            .lock_or_recover()
            .get(id)
            .map(|t| t.skipped_files.contains(&file))
            .unwrap_or(false)
    }
    /// 返回接收文件的续传偏移、大小和平台直接写入标记。
    pub(crate) fn file_write_plan(&self, id: &str, file: usize) -> AppResult<(u64, u64, bool)> {
        // bulk 明细在锁外载入（见 ensure_bulk），避免读几十万行时占住任务锁。
        self.ensure_bulk(id)?;
        let (size, chunk_size, count, persisted_count, direct_download) = {
            let mut map = locks::lock(&self.tasks);
            self.load_bulk_locked(&mut map, id)?;
            let task = map
                .get(id)
                .ok_or_else(|| AppError::NotFound("Task not found".into()))?;
            let entry = task
                .manifest
                .entries
                .get(file)
                .ok_or_else(|| AppError::BadRequest("Invalid file index".into()))?;
            let count = if entry.directory {
                0
            } else {
                entry.size.div_ceil(task.chunk_size) as usize
            };
            let base = task.manifest.file_base(file);
            let persisted_count = task.completed.range(base..base + count).count();
            #[cfg(target_os = "android")]
            let direct_download = self.is_android_direct_receive(task);
            #[cfg(not(target_os = "android"))]
            let direct_download = false;
            (
                entry.size,
                task.chunk_size,
                count,
                persisted_count,
                direct_download,
            )
        };
        let next_offset = (persisted_count.min(count) as u64 * chunk_size).min(size);
        Ok((next_offset, size, direct_download))
    }
    /// 任务的目标暂存目录（只用标量字段，O(1)）。
    pub(crate) fn stage_dir(&self, id: &str) -> AppResult<PathBuf> {
        let map = locks::lock(&self.tasks);
        let task = map
            .get(id)
            .ok_or_else(|| AppError::NotFound("Task not found".into()))?;
        paths::stage(task)
    }
    /// 状态与已完成块集合（供 `Response::State` 使用）：区间编码，避免每次
    /// 轮询回传整份块号列表。
    pub(crate) fn status_and_completed(
        &self,
        id: &str,
    ) -> AppResult<(String, crate::network::protocol::CompletedRanges, u64)> {
        self.ensure_bulk(id)?;
        let map = locks::lock(&self.tasks);
        let task = map
            .get(id)
            .ok_or_else(|| AppError::NotFound("Task not found".into()))?;
        let mut ranges = Vec::<[usize; 2]>::new();
        for index in task.completed.iter().copied() {
            match ranges.last_mut() {
                Some(last) if index <= last[1].saturating_add(1) => last[1] = index,
                _ => ranges.push([index, index]),
            }
        }
        Ok((
            task.status.clone(),
            crate::network::protocol::CompletedRanges::from_ranges(ranges),
            task.state_revision,
        ))
    }
    /// 状态流转为 transferring（幂等：无变化则跳过写库）。
    pub(crate) fn mark_transferring(&self, id: &str, transport: &str) -> AppResult<()> {
        let mut map = locks::lock(&self.tasks);
        let mut task = map
            .get(id)
            .cloned()
            .ok_or_else(|| AppError::NotFound("Task not found".into()))?;
        if task.status == "transferring" && task.transport.as_deref() == Some(transport) {
            return Ok(());
        }
        task.status = "transferring".into();
        task.error = None;
        task.transport = Some(transport.into());
        task.updated_at = chrono::Utc::now().to_rfc3339();
        let json = serde_json::to_string(&task)?;
        self.app.db.with_conn(|conn| {
            conn.execute(
                "UPDATE transfer_tasks SET record=?1 WHERE id=?2",
                rusqlite::params![json, id],
            )?;
            Ok(())
        })?;
        map.insert(id.to_string(), task);
        Ok(())
    }
    pub(crate) fn edit(
        &self,
        id: &str,
        change: impl FnOnce(&mut TaskRecord),
    ) -> AppResult<TaskRecord> {
        self.edit_with(id, change, Self::persist)
    }

    fn edit_with(
        &self,
        id: &str,
        change: impl FnOnce(&mut TaskRecord),
        save: fn(&Self, &TaskRecord) -> AppResult<()>,
    ) -> AppResult<TaskRecord> {
        // bulk 明细在锁外载入（见 ensure_bulk），避免读几十万行时占住任务锁。
        self.ensure_bulk(id)?;
        let mut map = locks::lock(&self.tasks);
        // `edit` 会克隆整份任务，因此先确保运行期 bulk 已载入（首次访问读一次库并缓存）。
        // 热路径（每块/每轮巡检）不得调用本方法，请改用下面的增量写入方法。
        self.load_bulk_locked(&mut map, id)?;
        let mut task = map
            .get(id)
            .cloned()
            .ok_or_else(|| AppError::NotFound("Task not found".into()))?;
        change(&mut task);
        save(self, &task)?;
        let control_changed = map
            .get(id)
            .is_some_and(|old| old.state_revision != task.state_revision);
        map.insert(id.to_string(), task.clone());
        drop(map);
        self.runtime(id).state_updates.send_replace(());
        if control_changed {
            if let Some(status) = Self::control_status(&task) {
                self.runtime(id)
                    .control_events
                    .send_replace(Some((task.state_revision, status.into())));
            }
        }
        Ok(task)
    }
    pub(crate) fn control_status(task: &TaskRecord) -> Option<&'static str> {
        match task.status.as_str() {
            "paused" => Some("paused"),
            "partial_completed" => Some("finish"),
            "offline" => Some("offline"),
            "cancelling" | "cancelled" => Some("cancelled"),
            "rejected" => Some("rejected"),
            "accepted" if task.direction == "receive" => Some("accepted"),
            "accepted" | "transferring" | "waiting" | "queued" => Some("resumed"),
            _ => None,
        }
    }
    /// 取（必要时新建）某任务的运行期资源。任务结束时用 `release_runtime` 释放。
    pub(crate) fn runtime(&self, id: &str) -> Arc<TaskRuntime> {
        let mut map = locks::lock(&self.runtime);
        if let Some(runtime) = map.get(id) {
            return runtime.clone();
        }
        let runtime = Arc::new(TaskRuntime::default());
        map.insert(id.to_string(), runtime.clone());
        runtime
    }
    /// 已存在则返回；不存在不创建（用于只读查询，避免为已结束任务留下垃圾条目）。
    pub(crate) fn runtime_if_exists(&self, id: &str) -> Option<Arc<TaskRuntime>> {
        locks::lock(&self.runtime).get(id).cloned()
    }
    /// 任务结束：释放该任务的全部运行期资源（门锁、句柄、标志）。
    pub(crate) fn release_runtime(&self, id: &str) {
        locks::lock(&self.runtime).remove(id);
    }
    /// 进程级关闭：丢弃全部任务的未落盘块登记（不记录完成，续传时重传）。
    pub(crate) fn clear_all_write_pending(&self) {
        let runtimes = locks::lock(&self.runtime)
            .values()
            .cloned()
            .collect::<Vec<_>>();
        for runtime in runtimes {
            locks::lock(&runtime.write_pending).clear();
            locks::lock(&runtime.write_pending_per_file).clear();
            locks::lock(&runtime.file_end_pending).clear();
        }
    }
    pub(crate) fn gate(&self, id: &str) -> Arc<AsyncMutex<()>> {
        self.runtime(id).gate.clone()
    }
    /// 标记本任务开始提交；已有提交在进行时返回 false（对端稍后重试提交）。
    pub(crate) fn begin_commit(&self, id: &str) -> bool {
        !self.runtime(id).committing.swap(true, Ordering::SeqCst)
    }
    pub(crate) fn finish_commit(&self, id: &str) {
        if let Some(runtime) = self.runtime_if_exists(id) {
            runtime.committing.store(false, Ordering::SeqCst);
        }
    }
    pub async fn create_outgoing(
        &self,
        peer_id: String,
        peer_name: String,
        peer_device_type: String,
        paths: Vec<String>,
        verify_hash: bool,
        allow_public: bool,
        preferred_address: Option<String>,
    ) -> AppResult<String> {
        // Reuse the completed count/size preview so starting a transfer does not
        // repeat the first disk walk. If it is still running, let that pass finish.
        let preview_key = paths.join("\n");
        let preview = loop {
            let snapshot = {
                let slot = locks::lock(&PREVIEW_JOB);
                slot.as_ref()
                    .filter(|job| job.key == preview_key)
                    .map(|job| locks::lock(&job.status).clone())
            };
            match snapshot {
                Some(status) if status.scanning => {
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                }
                other => break other,
            }
        };
        // Avoid the preview thread competing with the actual manifest/data scan.
        TransferService::preview_cancel();
        let mut scanner = tokio::task::spawn_blocking(move || source::SourceScanner::new(paths))
            .await
            .map_err(|e| AppError::Other(e.to_string()))??;
        let sources = scanner.roots().to_vec();
        let root_entries = scanner.next_batch(sources.len().max(1))?;
        if root_entries.is_empty() {
            return Err(AppError::BadRequest(
                "Select at least one regular file or directory".into(),
            ));
        }
        let manifest = Manifest::new(root_entries, CHUNK_SIZE, verify_hash);
        // Establish stable progress totals before opening the transfer session.
        // This pass reads sizes only; the full manifest (including modified times)
        // is still assembled incrementally by the sender.
        let (expected_entries, expected_directories, expected_total_size) =
            if let Some(preview) = preview {
                (
                    preview.file_count + preview.directory_count,
                    preview.directory_count,
                    preview.total_size,
                )
            } else {
                let mut entries = manifest.entries.len();
                let mut directories = manifest
                    .entries
                    .iter()
                    .filter(|entry| entry.directory)
                    .count();
                let mut total_size = manifest.total();
                loop {
                    let (files, folders, bytes, _) =
                        scanner.next_count_batch(crate::tuning::PREVIEW_BATCH)?;
                    if files + folders == 0 {
                        break;
                    }
                    entries += files + folders;
                    directories += folders;
                    total_size = total_size.saturating_add(bytes);
                }
                (entries, directories, total_size)
            };
        let wire_id = random_id();
        let id = format!("out-{wire_id}");
        let now = chrono::Utc::now().to_rfc3339();
        let top_level_count = sources.len();
        let mut task = TaskRecord {
            id: id.clone(),
            wire_id,
            peer_id,
            peer_name,
            file_name: String::new(),
            peer_device_type,
            preferred_address,
            direction: "send".into(),
            status: "queued".into(),
            sources,
            destination: None,
            conflict: ConflictPolicy::Rename,
            transport: None,
            error: None,
            events: vec![],
            updated_at: now.clone(),
            created_at: now,
            allow_public,
            chunk_size: 0,
            verify_hash: false,
            android_media_library: false,
            receive_directories: BTreeSet::new(),
            file_count: 0,
            directory_count: 0,
            total_size: 0,
            chunk_count: 0,
            top_level_count,
            completed_count: 0,
            completed_bytes: 0,
            skipped_bytes: 0,
            skipped_paths: vec![],
            resume_requested: false,
            source_issue: None,
            recovery_epoch: 0,
            remote_recovery_epoch: 0,
            checked_epoch: 0,
            abandoned_files: BTreeSet::new(),
            repair_files: BTreeSet::new(),
            state_revision: 0,
            remote_state_revision: 0,
            digest: String::new(),
            top_level_fingerprint: String::new(),
            scan_last_seq: 0,
            scan_last_path: String::new(),
            scan_complete: false,
            scan_progress_count: 0,
            scan_progress_directories: 0,
            manifest: Manifest::default(),
            completed: BTreeSet::new(),
            targets: vec![],
            skipped_files: BTreeSet::new(),
        };
        task.attach_manifest(manifest);
        task.scan_progress_count = expected_entries;
        task.scan_progress_directories = expected_directories;
        task.total_size = expected_total_size;
        task.top_level_fingerprint = source::top_level_fingerprint(&task.sources);
        task.scan_last_seq = task.manifest.entries.len();
        task.scan_last_path = task
            .manifest
            .entries
            .last()
            .map(|entry| entry.path.clone())
            .unwrap_or_default();
        // `expected_total_size` 来自首次扫描，必须保留为稳定的进度分母；
        // 后续清单扫描完成时再用实际总量校准。
        task.file_count = task.manifest.entries.len();
        task.directory_count = task
            .manifest
            .entries
            .iter()
            .filter(|entry| entry.directory)
            .count();
        task.chunk_count = task.manifest.chunk_count();
        self.insert(task)?;
        Ok(id)
    }
    pub async fn decide(
        &self,
        id: &str,
        accepted: bool,
        destination: Option<String>,
        conflict: ConflictPolicy,
        selected: Option<Vec<String>>,
    ) -> AppResult<()> {
        // 发送端先发 `Offer`、再流式发送清单分页，因此用户可能在第一批条目
        // 落库前就点了「接收」。此时直接规划目标会得到空清单并误报
        // 「未选中可接收的文件」。这里在**拿任务门闩之前**等第一批条目，
        // 否则会和 `ManifestChunk` 的处理互相阻塞。
        if accepted {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            loop {
                let (received, complete) = {
                    let map = crate::locks::lock(&self.tasks);
                    match map.get(id) {
                        Some(task) => (task.file_count, task.scan_complete),
                        None => return Err(AppError::NotFound("Transfer task not found".into())),
                    }
                };
                if received > 0 || complete || std::time::Instant::now() >= deadline {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        }
        let gate = self.gate(id);
        let _guard = gate.lock().await;
        let task = self.record(id)?;
        if task.direction != "receive" || task.status != "waiting" {
            return Err(AppError::Conflict("Receive request processed".into()));
        }
        if !accepted {
            self.edit(id, |t| {
                t.status = "rejected".into();
                t.state_revision = t.state_revision.wrapping_add(1);
                t.event("The receiver declined the transfer");
            })?;
            return Ok(());
        }
        #[cfg(target_os = "android")]
        if crate::android_import::api_level().is_some_and(|level| level < 29) {
            let requested = destination.as_deref().unwrap_or_else(|| "");
            let default = self.builtin_destination();
            let uses_default = requested.is_empty()
                || requested == default
                || matches!(
                    (Path::new(requested).canonicalize(), Path::new(&default).canonicalize()),
                    (Ok(requested), Ok(default)) if requested == default
                );
            if uses_default {
                return Err(AppError::BadRequest(
                    "On Android 9 and earlier, tap Change to choose a save folder, then confirm receipt.".into(),
                ));
            }
        }
        let folder = destination.unwrap_or_else(|| self.default_destination());
        // 目标路径解析是同步文件系统调用（网络盘上可能明显阻塞），放到阻塞线程池。
        // 目录可能尚未创建：直到这里（确认接收/开始任务）才按需创建。
        let root = tokio::task::spawn_blocking(move || paths::destination_for_use(&folder))
            .await
            .map_err(|error| AppError::Other(error.to_string()))??;
        if task.manifest.entries.len() != task.file_count {
            return Err(AppError::Conflict("Receive manifest is incomplete".into()));
        }
        let targets = paths::plan_targets(&task, &root, &conflict, selected.as_deref())?;
        if targets.iter().all(Option::is_none) {
            return Err(AppError::BadRequest(
                "No files selected for receiving".into(),
            ));
        }
        let required: u64 = task
            .manifest
            .entries
            .iter()
            .zip(&targets)
            .filter(|(_, p)| p.is_some())
            .map(|(e, _)| e.size)
            .sum();
        let reserved: u64 = self
            .tasks
            .lock_or_recover()
            .values()
            .filter(|t| {
                t.direction == "receive"
                    && t.destination.as_deref() == Some(root.to_string_lossy().as_ref())
                    && ["accepted", "transferring", "paused"].contains(&t.status.as_str())
            })
            .map(|t| t.total_size.saturating_sub(t.completed_bytes))
            .sum();
        let free = {
            let root = root.clone();
            tokio::task::spawn_blocking(move || Ok::<_, AppError>(fs2::available_space(&root)?))
                .await
                .map_err(|error| AppError::Other(error.to_string()))??
        };
        if free < required.saturating_add(reserved) {
            return Err(AppError::Conflict(
                "Insufficient receive-directory space, including reservations from other tasks"
                    .into(),
            ));
        }
        let skipped = task
            .manifest
            .chunks()
            .iter()
            .enumerate()
            .filter(|(_, c)| targets[c.file].is_none())
            .map(|(i, _)| i)
            .collect();
        #[cfg(target_os = "android")]
        let media_direct = matches!(
            (
                root.canonicalize(),
                std::path::Path::new(&self.builtin_destination()).canonicalize()
            ),
            (Ok(actual), Ok(expected)) if actual == expected
        );
        #[cfg(target_os = "android")]
        let android_media_library = self.media_library_enabled()
            && crate::android_import::api_level().is_some_and(|level| level >= 29);
        #[cfg(not(target_os = "android"))]
        let android_media_library = false;
        #[cfg(target_os = "android")]
        let receive_directories = if android_media_library {
            task.manifest
                .entries
                .iter()
                .zip(&targets)
                .filter(|(entry, target)| !entry.directory && target.is_some())
                .map(|(entry, _)| paths::android_media_directory(&entry.path).to_string())
                .collect::<BTreeSet<_>>()
        } else {
            BTreeSet::new()
        };
        #[cfg(not(target_os = "android"))]
        let receive_directories = BTreeSet::new();
        self.edit_with(id, |t| {
            t.skipped_files.extend(targets.iter().enumerate().filter_map(|(i, target)| {
                target.is_none().then_some(i)
            }));
            t.targets = targets;
            t.destination = Some(root.to_string_lossy().into_owned());
            t.conflict = conflict;
            // 未选中的文件：其全部块标记为已完成（不参与传输），并据此刻度推进汇总标量，
            // 语义与拆分前一致（未选中的字节同时计入 total 与 completed）。
            t.completed = skipped;
            t.completed_count = t.completed.len();
            t.completed_bytes = t
                .completed
                .iter()
                .filter_map(|i| t.manifest.chunk(*i))
                .filter(|c| !t.skipped_files.contains(&c.file))
                .map(|c| c.length as u64)
                .sum();
            t.status = "accepted".into();
            t.state_revision = t.state_revision.wrapping_add(1);
            t.android_media_library = android_media_library;
            t.receive_directories = receive_directories.clone();
            #[cfg(target_os = "android")]
            t.event(if !t.scan_complete {
                "Scanning the manifest".to_string()
            } else if android_media_library {
                "The receiver confirmed the save location and conflict policy (direct write to MediaStore media)".to_string()
            } else if media_direct {
                "The receiver confirmed the save location and conflict policy (direct write to MediaStore downloads)".to_string()
            } else {
                "The receiver confirmed the save location and conflict policy (using app storage)".to_string()
            });
            #[cfg(not(target_os = "android"))]
            t.event("The receiver confirmed the save location and conflict policy (writing directly to destination)");
            t.event("Acceptance confirmed. Receiving started");
        }, Self::persist_decision)?;
        Ok(())
    }
    pub async fn action(&self, id: &str, action: &str) -> AppResult<()> {
        let gate = self.gate(id);
        let _guard = gate.lock().await;
        let task = self.record(id)?;
        if action == "finish" {
            drop(_guard);
            return self.finish_partial(id).await;
        }
        if ["resume", "retry"].contains(&action)
            && (task.sources.iter().any(|root| root.legacy_format) || task.chunk_size == 0)
        {
            return Err(AppError::Conflict(
                "This task is from an older version and cannot be continued; the task record and original paths have been preserved.".into(),
            ));
        }
        if action == "cancel" && task.direction == "receive" && task.status == "cancelled" {
            self.cleanup_receive(&task).await;
            return Ok(());
        }
        if [
            "completed",
            "cancelled",
            "rejected",
            "partial_completed",
            "incompatible",
        ]
        .contains(&task.status.as_str())
            && !(action == "cancel" && task.direction == "receive" && task.status == "completed")
        {
            return Err(AppError::Conflict("Task has ended".into()));
        }
        if ["resume", "retry"].contains(&action) {
            self.app.db.with_conn(|db| {
                db.execute("DELETE FROM transfer_file_repairs WHERE task_id=?1", [id])?;
                Ok(())
            })?;
        }
        if ["resume", "retry"].contains(&action)
            && task
                .source_issue
                .as_ref()
                .is_some_and(|i| i.kind == "missing")
        {
            return Err(AppError::Conflict("Task has ended".into()));
        }
        let state = match action {
            "pause" => "paused",
            "remote_pause" => "remote_paused",
            "cancel" if task.direction == "receive" => "cancelling",
            "cancel" => "cancelled",
            "resume" | "retry" => {
                if task.direction == "send" {
                    if self.is_active(id)
                        && self.runtime(id).state_sessions.load(Ordering::SeqCst) > 0
                    {
                        "transferring"
                    } else {
                        "queued"
                    }
                } else if task.destination.is_some() {
                    "accepted"
                } else {
                    "waiting"
                }
            }
            _ => return Err(AppError::BadRequest("Unknown task action".into())),
        };
        self.edit(id, |t| {
            t.status = state.into();
            if ["resume", "retry"].contains(&action) {
                if t.source_issue
                    .as_ref()
                    .is_some_and(|i| i.kind == "unavailable")
                {
                    t.source_issue = None;
                }
                if let Some(issue) = t.source_issue.as_mut() {
                    issue.accepted = true;
                }
            }
            t.error = None;
            t.state_revision = t.state_revision.wrapping_add(1);
            if t.direction == "send" {
                t.resume_requested = action == "resume" || action == "retry";
            }
            t.event(format!("User action: {action}"));
        })?;
        if action == "cancel" && task.direction == "receive" {
            self.cleanup_receive(&task).await;
            self.edit(id, |t| {
                t.status = "cancelled".into();
                t.event("Cancellation cleanup completed");
            })?;
        }
        Ok(())
    }
    pub(crate) async fn apply_remote_state(
        &self,
        peer: &str,
        wire_id: &str,
        revision: u64,
        status: &str,
    ) -> AppResult<()> {
        if ![
            "paused",
            "resumed",
            "accepted",
            "cancelled",
            "rejected",
            "offline",
            "finish",
        ]
        .contains(&status)
        {
            return Err(AppError::BadRequest(
                "Invalid task status synchronization value".into(),
            ));
        }
        let id = self.task_id_for_peer_wire(peer, wire_id)?;
        let gate = self.gate(&id);
        let _guard = gate.lock().await;
        let task = self.record(&id)?;
        if status == "finish" {
            if revision <= task.remote_state_revision {
                return Ok(());
            }
            drop(_guard);
            self.finish_partial(&id).await?;
            self.edit(&id, |t| {
                t.remote_state_revision = revision;
            })?;
            return Ok(());
        }
        if revision <= task.remote_state_revision
            || [
                "cancelled",
                "rejected",
                "partial_completed",
                "finishing",
                "incompatible",
            ]
            .contains(&task.status.as_str())
            || (task.status == "completed"
                && !(status == "cancelled" && task.direction == "receive"))
        {
            if status == "cancelled" && task.direction == "receive" && task.status == "cancelling" {
                self.cleanup_receive(&task).await;
                self.edit(&id, |t| {
                    t.status = "cancelled".into();
                    t.event("Cancellation cleanup completed");
                })?;
            }
            return Ok(());
        }
        let next = match (task.direction.as_str(), status) {
            (_, "cancelled") if task.direction == "receive" => "cancelling",
            (_, "cancelled") => "cancelled",
            (_, "rejected") => "rejected",
            ("receive", "offline") => "remote_offline",
            ("send", "offline") => "remote_offline",
            (_, "paused") if task.source_issue.is_some() => "paused",
            (_, "paused") => "remote_paused",
            ("receive", "resumed") if task.destination.is_some() => "accepted",
            ("receive", "resumed") => "waiting",
            ("send", "accepted")
                if self.is_active(&id)
                    && self.runtime(&id).state_sessions.load(Ordering::SeqCst) > 0 =>
            {
                "transferring"
            }
            ("send", "accepted") => "queued",
            ("send", "resumed")
                if self.is_active(&id)
                    && self.runtime(&id).state_sessions.load(Ordering::SeqCst) > 0 =>
            {
                "transferring"
            }
            ("send", "resumed") => "queued",
            _ => return Err(AppError::BadRequest("Invalid task direction".into())),
        };
        self.edit(&id, |t| {
            if revision <= t.remote_state_revision {
                return;
            }
            t.remote_state_revision = revision;
            if status == "resumed" || status == "accepted" {
                if let Some(issue) = t.source_issue.as_mut() {
                    issue.accepted = true;
                }
            }
            t.status = next.into();
            if t.source_issue.is_none() || status == "resumed" || status == "accepted" {
                t.error = None;
            }
            t.resume_requested = t.direction == "send" && status == "resumed";
            t.event(match status {
                "accepted" => "The receiver accepted the transfer".to_string(),
                "cancelled" => "The receiver cancelled the task".to_string(),
                "rejected" => "The receiver declined the task".to_string(),
                _ => format!("Synchronized peer task status: {status}"),
            });
        })?;
        if status == "cancelled" && task.direction == "receive" {
            if let Ok(current) = self.record(&id) {
                self.cleanup_receive(&current).await;
                self.edit(&id, |t| {
                    t.status = "cancelled".into();
                    t.event("Cancellation cleanup completed");
                })?;
            }
        }
        Ok(())
    }
    pub(crate) fn task_id_for_peer_wire(&self, peer: &str, wire_id: &str) -> AppResult<String> {
        let receive_id = model::incoming_id(peer, wire_id);
        for id in [receive_id, format!("out-{wire_id}")] {
            if let Ok(task) = self.record(&id) {
                if task.peer_id == peer && task.wire_id == wire_id {
                    return Ok(id);
                }
            }
        }
        Err(AppError::NotFound(
            "The corresponding transfer task does not exist on the peer".into(),
        ))
    }
    /// 取消/删除接收任务的完整清理顺序：
    async fn cleanup_receive(&self, task: &TaskRecord) {
        let id = task.id.clone();
        let runtime = self.runtime(&id);
        // 等所有正在落盘/转写/提交的操作退出。不能先清空 write_pending：
        // 队列中的写入仍可能正在执行，过早清空会造成删除与写入竞态。
        loop {
            if !runtime.committing.load(Ordering::SeqCst)
                && locks::lock(&runtime.write_pending).is_empty()
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        // 等待期间转写器可能刚发布了文件；回滚必须使用最新的发布进度，不能沿用取消前的快照。
        let task = self.record(&id).unwrap_or_else(|_| task.clone());
        // 关闭直写模式复用的目标盘句柄。
        self.release_files(&id);
        #[cfg(target_os = "android")]
        if self.is_android_direct_receive(&task) {
            loop {
                let task_id = id.clone();
                match tokio::task::spawn_blocking(move || {
                    crate::android_import::discard_download_files(task_id)
                })
                .await
                {
                    Ok(Ok(())) => break,
                    Ok(Err(error)) => {
                        tracing::warn!(task = %id, %error, "Failed to clean downloaded files during cancellation; will retry")
                    }
                    Err(error) => {
                        tracing::warn!(task = %id, %error, "Failed to start the download cleanup worker during cancellation; will retry")
                    }
                }
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            }
        }
        // 回滚已增量发布到最终目录的文件，并恢复覆盖前的文件；仅操作本任务
        // 的提交标记，用户后来修改过的文件不会被直接删除。
        if let Ok(stage) = paths::stage(&task) {
            let root = PathBuf::from(task.destination.as_deref().unwrap_or_default());
            loop {
                let task_for_rollback = task.clone();
                let root_for_rollback = root.clone();
                let stage_for_rollback = stage.clone();
                match tokio::task::spawn_blocking(move || {
                    Self::rollback_committed_files(
                        &task_for_rollback,
                        &root_for_rollback,
                        &stage_for_rollback,
                    )
                })
                .await
                {
                    Ok(Ok(())) => break,
                    Ok(Err(err)) => {
                        tracing::warn!(task = %id, "Cancellation rollback is incomplete; retrying: {err}")
                    }
                    Err(err) => {
                        tracing::warn!(task = %id, "Failed to start cancellation rollback worker; will retry: {err}")
                    }
                }
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            }
            loop {
                match tokio::fs::remove_dir_all(&stage).await {
                    Ok(()) => break,
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => break,
                    Err(err) => {
                        tracing::warn!(task = %id, dir = %stage.display(), "Waiting for the staging directory to be released before retrying cancellation: {err}");
                        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                    }
                }
            }
        }
        // 任务已终态：整体释放运行期资源（门锁、句柄、标志）。
        self.release_runtime(&id);
    }
    /// 释放某任务在 `receive_files` 中登记的目标盘句柄。
    ///
    /// 直写模式复用句柄会一直留在该 map 里，若不显式释放，任务结束后句柄仍指向
    /// 已 rename 到最终位置的接收文件，进程常驻托盘期间一直被占用。
    /// 只在任务进入终态（`completed`/`cancelled`/`rejected`）或写盘失败时调用；
    /// `paused` 保留句柄，续传时复用（见 `write_queue::open_buffer`）。
    pub(crate) fn release_files(&self, id: &str) {
        if let Some(runtime) = self.runtime_if_exists(id) {
            locks::lock(&runtime.receive_files).clear();
        }
    }
    /// 发送端按文件取（或建立）读句柄。上限固定：超出即清掉本任务的旧句柄，
    /// 代价只是重新 open，避免长任务持续累积句柄。
    pub(crate) async fn send_handle(
        &self,
        task_id: &str,
        file: usize,
        roots: &[model::SourceRoot],
        entry: &model::FileEntry,
    ) -> AppResult<Arc<AsyncMutex<source::SourceReadHandle>>> {
        let runtime = self.runtime(task_id);
        if let Some(handle) = locks::lock(&runtime.send_files).get(&file).cloned() {
            return Ok(handle);
        }
        let path = source::source_path_from_roots(roots, &entry.path)?;
        let opened_file = tokio::task::spawn_blocking(move || {
            let mut options = std::fs::OpenOptions::new();
            options.read(true);
            #[cfg(windows)]
            {
                use std::os::windows::fs::OpenOptionsExt;
                options.share_mode(1); // FILE_SHARE_READ: deny write/delete while this handle lives.
                options.custom_flags(0x0800_0000); // FILE_FLAG_SEQUENTIAL_SCAN
            }
            options.open(path)
        })
        .await
        .map_err(|e| AppError::Other(e.to_string()))??;
        let opened = Arc::new(AsyncMutex::new(source::SourceReadHandle::new(
            tokio::fs::File::from_std(opened_file),
        )));
        let mut map = locks::lock(&runtime.send_files);
        if map.len() >= SEND_HANDLES_LIMIT {
            map.clear();
        }
        map.insert(file, opened.clone());
        Ok(opened)
    }
    /// 发送端读取某个文件的某个分块（复用句柄，保持顺序读）。
    pub(crate) async fn read_chunk_entry(
        &self,
        task: &TaskRecord,
        file: usize,
        entry: &model::FileEntry,
        offset: u64,
        length: usize,
    ) -> AppResult<Vec<u8>> {
        let handle = self
            .send_handle(&task.id, file, &task.sources, entry)
            .await?;
        source::read_entry_chunk_with(Some(&handle), &task.sources, entry, offset, length).await
    }
    /// 任务结束时释放发送端读句柄。
    pub(crate) fn release_send_files(&self, id: &str) {
        if let Some(runtime) = self.runtime_if_exists(id) {
            locks::lock(&runtime.send_files).clear();
        }
    }
    pub(crate) fn release_receive_file(&self, id: &str, file: usize) {
        if let Some(runtime) = self.runtime_if_exists(id) {
            locks::lock(&runtime.receive_files).remove(&file);
        }
    }
    /// 发送端读取一个分块，复用打开的文件句柄保持顺序预读。
    #[cfg(test)]
    pub(crate) async fn read_chunk(
        &self,
        task: &TaskRecord,
        chunk: model::Chunk,
    ) -> AppResult<Vec<u8>> {
        let entry = task
            .manifest
            .entries
            .get(chunk.file)
            .ok_or_else(|| AppError::NotFound("Chunk does not belong to a file".into()))?
            .clone();
        let handle = self
            .send_handle(&task.id, chunk.file, &task.sources, &entry)
            .await?;
        source::read_entry_chunk_with(
            Some(&handle),
            &task.sources,
            &entry,
            chunk.offset,
            chunk.length,
        )
        .await
    }
    pub fn default_destination(&self) -> String {
        self.app
            .get_setting("receive_directory")
            .ok()
            .flatten()
            .unwrap_or_else(|| self.builtin_destination())
    }
    pub fn builtin_destination(&self) -> String {
        #[cfg(target_os = "android")]
        let download = self.app.paths.data_dir.clone();
        #[cfg(not(target_os = "android"))]
        let download = dirs::download_dir().unwrap_or_else(|| self.app.paths.data_dir.clone());
        download.join("NodeSend").to_string_lossy().into_owned()
    }
    #[cfg(target_os = "android")]
    pub(crate) fn is_default_android_download(&self, task: &TaskRecord) -> bool {
        let Some(destination) = task.destination.as_deref() else {
            return false;
        };
        let expected = self.builtin_destination();
        if destination == expected {
            return true;
        }
        matches!(
            (Path::new(destination).canonicalize(), Path::new(&expected).canonicalize()),
            (Ok(destination), Ok(expected)) if destination == expected
        )
    }
    #[cfg(target_os = "android")]
    pub(crate) fn media_library_enabled(&self) -> bool {
        self.app
            .get_setting("android_save_to_gallery")
            .ok()
            .flatten()
            .as_deref()
            == Some("true")
    }
    #[cfg(target_os = "android")]
    pub(crate) fn is_android_direct_receive(&self, task: &TaskRecord) -> bool {
        crate::android_import::api_level().is_some_and(|level| level >= 29)
            && (task.android_media_library || self.is_default_android_download(task))
    }
    #[cfg(target_os = "android")]
    pub(crate) fn android_download_request(
        &self,
        task: &TaskRecord,
        file: usize,
    ) -> AppResult<crate::android_import::OpenDownloadRequest> {
        let entry = task
            .manifest
            .entries
            .get(file)
            .ok_or_else(|| AppError::BadRequest("Invalid file index".into()))?;
        let conflict = match task.conflict {
            ConflictPolicy::Rename => "rename",
            ConflictPolicy::Skip => "skip",
            ConflictPolicy::Overwrite => "overwrite",
        };
        Ok(crate::android_import::OpenDownloadRequest {
            task_id: task.id.clone(),
            file_index: file,
            relative_path: entry.path.clone(),
            expected_size: entry.size,
            conflict: conflict.into(),
            save_to_gallery: task.android_media_library,
        })
    }
    pub fn is_active(&self, id: &str) -> bool {
        self.runtime_if_exists(id)
            .is_some_and(|runtime| runtime.active.load(Ordering::SeqCst))
    }

    pub fn recoverable(&self) -> Vec<String> {
        self.tasks
            .lock_or_recover()
            .values()
            .filter(|t| t.direction == "send" && ["queued"].contains(&t.status.as_str()))
            .map(|t| t.id.clone())
            .collect()
    }
    /// 发送前预览：立即返回当前快照，并在后台继续扫描（不阻塞发送）。
    ///
    /// 同一批路径重复调用不会重启扫描；路径变化时取消旧扫描、启动新的。
    pub fn preview_start(paths: Vec<String>) -> AppResult<PreviewStatus> {
        let key = paths.join("\n");
        {
            let slot = locks::lock(&PREVIEW_JOB);
            if let Some(job) = slot.as_ref() {
                if job.key == key {
                    return Ok(locks::lock(&job.status).clone());
                }
            }
        }
        TransferService::preview_cancel();
        if paths.is_empty() {
            return Ok(PreviewStatus::default());
        }
        let scanner = source::SourceScanner::new(paths)?;
        let roots = scanner.roots().to_vec();
        let status = Arc::new(Mutex::new(PreviewStatus {
            scanning: true,
            exceeded: false,
            top_level_count: roots.len(),
            file_count: 0,
            directory_count: 0,
            total_size: 0,
            chunk_count: 0,
            chunk_size: CHUNK_SIZE,
        }));
        let cancel = tokio_util::sync::CancellationToken::new();
        let worker_status = status.clone();
        let worker_cancel = cancel.clone();
        // 用独立线程而不是阻塞线程池：预览可能持续几分钟，占用阻塞池会挤占
        // 数据库/提交等真正的阻塞任务；这里也让它不依赖 Tokio 运行时上下文。
        std::thread::Builder::new()
            .name("nodesend-preview-scan".into())
            .spawn(move || preview_scan(scanner, worker_status, worker_cancel))
            .map_err(|error| {
                AppError::Other(format!("Failed to start preview scanning thread: {error}"))
            })?;
        let snapshot = locks::lock(&status).clone();
        *locks::lock(&PREVIEW_JOB) = Some(PreviewJob {
            key,
            status,
            cancel,
        });
        Ok(snapshot)
    }

    /// 当前预览快照（界面轮询）。没有进行中的预览时返回 `None`。
    pub fn preview_status() -> Option<PreviewStatus> {
        locks::lock(&PREVIEW_JOB)
            .as_ref()
            .map(|job| locks::lock(&job.status).clone())
    }

    /// 结束预览扫描（选择清空或发送已开始：避免与真正的发送扫描抢同一块磁盘）。
    pub fn preview_cancel() {
        if let Some(job) = locks::lock(&PREVIEW_JOB).take() {
            job.cancel.cancel();
        }
    }
}
/// 选择目录后的**后台预览扫描**快照（IPC 用）。
///
/// 预览只服务界面：选择后立即返回"正在扫描"，后台持续把整个选择扫完，
/// 期间不断更新计数。扫描过程中一旦超过 [`crate::tuning::PREVIEW_SCAN_LIMIT`]
/// 就置 `exceeded`，界面据此把提示改成"文件数量过多 · 发送时逐步扫描"——
/// 但**扫描不会停止**；扫完后 `scanning = false`，界面直接显示最终的文件数与总大小。
/// 预览不参与发送：发送端有自己独立的流式扫描（见 `send::stream_scan`）。
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct PreviewStatus {
    /// 是否仍在扫描。
    pub scanning: bool,
    /// 扫描过程中是否已超过"文件数量过多"的提示阈值（不影响继续扫描）。
    pub exceeded: bool,
    pub top_level_count: usize,
    pub file_count: usize,
    pub directory_count: usize,
    pub total_size: u64,
    pub chunk_count: usize,
    pub chunk_size: u64,
}

struct PreviewJob {
    /// 产生该扫描的路径集合（拼接后比较，路径变化即重启扫描）。
    key: String,
    status: Arc<Mutex<PreviewStatus>>,
    cancel: tokio_util::sync::CancellationToken,
}

/// 当前预览扫描任务。预览天然是"当前选择"的单例，因此进程内只保留一个。
static PREVIEW_JOB: std::sync::LazyLock<Mutex<Option<PreviewJob>>> =
    std::sync::LazyLock::new(|| Mutex::new(None));

/// 后台预览扫描：扫完整个选择，边扫边更新快照。
///
/// 超过提示阈值只置 `exceeded`，**继续扫描**（"扫到一万时提示但继续扫描"）。
fn preview_scan(
    mut scanner: source::SourceScanner,
    status: Arc<Mutex<PreviewStatus>>,
    cancel: tokio_util::sync::CancellationToken,
) {
    let (mut files, mut directories, mut total_size, mut chunk_count) =
        (0usize, 0usize, 0u64, 0usize);
    loop {
        if cancel.is_cancelled() {
            return;
        }
        let batch = match scanner.next_count_batch(crate::tuning::PREVIEW_BATCH) {
            Ok(batch) => batch,
            Err(error) => {
                tracing::warn!("Preview scan was interrupted: {error}");
                break;
            }
        };
        if batch == (0, 0, 0, 0) {
            break;
        }
        files += batch.0;
        directories += batch.1;
        total_size = total_size.saturating_add(batch.2);
        chunk_count += batch.3;
        let mut snapshot = locks::lock(&status);
        snapshot.file_count = files;
        snapshot.directory_count = directories;
        snapshot.total_size = total_size;
        snapshot.chunk_count = chunk_count;
        snapshot.exceeded = files + directories > crate::tuning::PREVIEW_SCAN_LIMIT;
    }
    let mut snapshot = locks::lock(&status);
    snapshot.scanning = false;
    snapshot.file_count = files;
    snapshot.directory_count = directories;
    snapshot.total_size = total_size;
    snapshot.chunk_count = chunk_count;
    snapshot.exceeded = files + directories > crate::tuning::PREVIEW_SCAN_LIMIT;
}
#[cfg(test)]
mod preview_tests {
    use super::*;

    /// 预览必须"立即返回正在扫描"，并在后台扫完后给出最终计数；
    /// 超过提示阈值只置 `exceeded`，扫描继续（不提前停止）。
    #[test]
    fn preview_scans_in_background_to_completion() {
        let base = std::env::temp_dir().join(format!(
            "nodesend-preview-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let root = base.join("folder");
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::write(root.join("a.txt"), b"aaa").unwrap();
        std::fs::write(root.join("b.txt"), b"bb").unwrap();
        std::fs::write(root.join("sub").join("c.txt"), b"c").unwrap();

        let first = TransferService::preview_start(vec![root.to_string_lossy().into_owned()])
            .expect("preview should start");
        assert!(
            first.scanning,
            "Selection should immediately return a scanning state"
        );
        assert_eq!(first.top_level_count, 1);

        let mut last = first;
        for _ in 0..500 {
            let status = TransferService::preview_status().expect("preview status");
            if !status.scanning {
                last = status;
                break;
            }
            last = status;
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(
            !last.scanning,
            "Preview should finish scanning in the background"
        );
        assert_eq!(last.file_count, 3, "Three files");
        assert_eq!(last.directory_count, 2, "Root directory + subdirectory");
        assert_eq!(last.total_size, 6, "aaa + bb + c");
        assert!(!last.exceeded);
        TransferService::preview_cancel();
        let _ = std::fs::remove_dir_all(&base);
    }
}

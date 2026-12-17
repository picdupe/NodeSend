use super::{
    model::{FileEntry, Manifest, SourceRoot, TaskRecord},
    paths, CHUNK_SIZE, MANIFEST_PAGE,
};
use crate::error::{AppError, AppResult};
use sha2::{Digest, Sha256};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::{Instant, UNIX_EPOCH},
};

/// Reused sender handle with its logical read cursor. Sequential chunks can
/// continue without issuing a filesystem seek for every chunk.
pub(crate) struct SourceReadHandle {
    pub(crate) file: tokio::fs::File,
    position: Option<u64>,
}

impl SourceReadHandle {
    pub(crate) fn new(file: tokio::fs::File) -> Self {
        Self {
            file,
            position: Some(0),
        }
    }
}

pub fn modified(meta: &std::fs::Metadata) -> u64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

///
pub struct SourceScanner {
    roots: Vec<SourceRoot>,
    next_root: usize,
    stack: Vec<(PathBuf, String, usize, bool, Option<bool>)>,
    roots_expanded: bool,
    cutoff_ms: u64,
}

impl SourceScanner {
    pub fn new(selected: Vec<String>) -> AppResult<Self> {
        if selected.is_empty() {
            return Err(AppError::BadRequest("Select files or directories".into()));
        }
        let mut roots = Vec::with_capacity(selected.len());
        for raw in selected {
            let path = Path::new(&raw);
            paths::ensure_plain(path)?;
            let meta = std::fs::symlink_metadata(path)?;
            paths::ensure_plain_meta(&meta)?;
            if !meta.is_file() && !meta.is_dir() {
                return Err(AppError::BadRequest(
                    "Only regular files and directories are supported".into(),
                ));
            }
            let name = path
                .file_name()
                .and_then(|n| n.to_str())
                .ok_or_else(|| AppError::BadRequest("Cannot send a disk root directly".into()))?
                .to_string();
            roots.push(SourceRoot {
                name: name.clone(),
                path: path.canonicalize()?.to_string_lossy().into_owned(),
                directory: meta.is_dir(),
                size: meta.len(),
                modified_ms: modified(&meta),
                legacy_format: false,
            });
        }
        Ok(Self {
            roots,
            next_root: 0,
            stack: Vec::new(),
            roots_expanded: false,
            cutoff_ms: std::time::SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis() as u64,
        })
    }

    pub(crate) fn set_cutoff(&mut self, cutoff_ms: u64) {
        self.cutoff_ms = cutoff_ms;
    }

    pub fn roots(&self) -> &[SourceRoot] {
        &self.roots
    }

    pub fn resume_after(&mut self, last_seq: usize, last_path: &str) -> AppResult<()> {
        if last_seq == 0 {
            if !last_path.is_empty() {
                return Err(AppError::BadRequest(
                    "An empty scan cursor cannot include a path".into(),
                ));
            }
            return Ok(());
        }
        if last_path.is_empty() {
            return Err(AppError::BadRequest(
                "Scan cursor is missing its last path".into(),
            ));
        }
        for seq in 1..=last_seq {
            let entry = self.next_entry()?.ok_or_else(|| {
                AppError::Conflict(
                    "Source directory changed; cannot restore the manifest scan position".into(),
                )
            })?;
            if seq == last_seq && entry.path != last_path {
                return Err(AppError::Conflict(
                    "Deterministic scan order of the source directory changed; cannot restore the manifest scan position".into(),
                ));
            }
        }
        Ok(())
    }

    pub fn next_batch(&mut self, limit: usize) -> AppResult<Vec<FileEntry>> {
        if limit == 0 || limit > 5000 {
            return Err(AppError::BadRequest(
                "Manifest batch size must be between 1 and 5000".into(),
            ));
        }
        let mut batch = Vec::with_capacity(limit);
        while batch.len() < limit {
            match self.next_entry()? {
                Some(entry) => batch.push(entry),
                None => break,
            }
        }
        Ok(batch)
    }

    /// 统计文件数、目录数和总大小；不读取修改时间或构建发送清单。
    pub fn next_count_batch(&mut self, limit: usize) -> AppResult<(usize, usize, u64, usize)> {
        if limit == 0 || limit > 5000 {
            return Err(AppError::BadRequest(
                "Manifest batch size must be between 1 and 5000".into(),
            ));
        }
        let (mut files, mut directories, mut total_size, mut chunk_count) =
            (0usize, 0usize, 0u64, 0usize);
        while files + directories < limit {
            let Some((relative, is_directory, cached_size)) = self.next_count_entry()? else {
                break;
            };
            if is_directory {
                directories += 1;
            } else {
                files += 1;
                let size = if let Some(size) = cached_size {
                    size
                } else {
                    let path = source_path_from_roots(&self.roots, &relative)?;
                    let meta = std::fs::symlink_metadata(path)?;
                    paths::ensure_plain_meta(&meta)?;
                    if !meta.is_file() {
                        return Err(AppError::Conflict(format!(
                            "Source file changed type during the count scan: {relative}"
                        )));
                    }
                    meta.len()
                };
                total_size = total_size.saturating_add(size);
                chunk_count += size.div_ceil(CHUNK_SIZE) as usize;
            }
        }
        Ok((files, directories, total_size, chunk_count))
    }

    /// Advance the deterministic tree walk using directory-entry types only.
    fn next_count_entry(&mut self) -> AppResult<Option<(String, bool, Option<u64>)>> {
        if self.next_root < self.roots.len() {
            let root = &self.roots[self.next_root];
            self.next_root += 1;
            return Ok(Some((
                root.name.clone(),
                root.directory,
                (!root.directory).then_some(root.size),
            )));
        }

        if !self.roots_expanded {
            for root in self.roots.iter().rev() {
                if root.directory {
                    self.stack
                        .push((PathBuf::from(&root.path), root.name.clone(), 0, false, None));
                }
            }
            self.roots_expanded = true;
        }

        while let Some((path, relative, depth, emit, is_directory)) = self.stack.pop() {
            if depth > 64 {
                return Err(AppError::BadRequest(
                    "Directory nesting exceeds the limit".into(),
                ));
            }
            if !emit {
                let mut children = std::fs::read_dir(&path)?.collect::<Result<Vec<_>, _>>()?;
                children.sort_unstable_by_key(|entry| entry.file_name());
                for child in children.into_iter().rev() {
                    let name = child
                        .file_name()
                        .into_string()
                        .map_err(|_| AppError::BadRequest("Filename is not valid UTF-8".into()))?;
                    let file_type = child.file_type()?;
                    if file_type.is_symlink() || (!file_type.is_file() && !file_type.is_dir()) {
                        return Err(AppError::BadRequest(
                            "Only regular files and directories are supported".into(),
                        ));
                    }
                    self.stack.push((
                        child.path(),
                        format!("{relative}/{name}"),
                        depth + 1,
                        true,
                        Some(file_type.is_dir()),
                    ));
                }
                continue;
            }

            let name = relative.rsplit('/').next().unwrap_or("");
            paths::validate_component(name)?;
            let is_directory = is_directory.ok_or_else(|| {
                AppError::Other("Directory scan entry is missing its cached type".into())
            })?;
            if is_directory {
                self.stack
                    .push((path, relative.clone(), depth, false, None));
            }
            return Ok(Some((relative, is_directory, None)));
        }
        Ok(None)
    }

    pub fn next_entry(&mut self) -> AppResult<Option<FileEntry>> {
        if self.next_root < self.roots.len() {
            let root = &self.roots[self.next_root];
            self.next_root += 1;
            return Ok(Some(FileEntry {
                path: root.name.clone(),
                size: if root.directory { 0 } else { root.size },
                modified_ms: root.modified_ms,
                directory: root.directory,
                ..Default::default()
            }));
        }

        if !self.roots_expanded {
            for root in self.roots.iter().rev() {
                if root.directory {
                    self.stack
                        .push((PathBuf::from(&root.path), root.name.clone(), 0, false, None));
                }
            }
            self.roots_expanded = true;
        }

        while let Some((path, relative, depth, emit, _is_directory)) = self.stack.pop() {
            if depth > 64 {
                return Err(AppError::BadRequest(
                    "Directory nesting exceeds the limit".into(),
                ));
            }
            if !emit {
                let mut children = std::fs::read_dir(&path)?.collect::<Result<Vec<_>, _>>()?;
                children.sort_unstable_by_key(|entry| entry.file_name());
                for child in children.into_iter().rev() {
                    let name = child
                        .file_name()
                        .into_string()
                        .map_err(|_| AppError::BadRequest("Filename is not valid UTF-8".into()))?;
                    self.stack.push((
                        child.path(),
                        format!("{relative}/{name}"),
                        depth + 1,
                        true,
                        None,
                    ));
                }
                continue;
            }

            let name = relative.rsplit('/').next().unwrap_or("");
            paths::validate_component(name)?;
            let meta = std::fs::symlink_metadata(&path)?;
            paths::ensure_plain_meta(&meta)?;
            if meta.is_file() && modified(&meta) > self.cutoff_ms {
                continue;
            }
            if !meta.is_file() && !meta.is_dir() {
                return Err(AppError::BadRequest(
                    "Only regular files and directories are supported".into(),
                ));
            }
            if meta.is_dir() {
                self.stack
                    .push((path.clone(), relative.clone(), depth, false, None));
            }
            return Ok(Some(FileEntry {
                path: relative,
                size: if meta.is_file() { meta.len() } else { 0 },
                modified_ms: modified(&meta),
                directory: meta.is_dir(),
                ..Default::default()
            }));
        }
        Ok(None)
    }
}

pub fn top_level_fingerprint(roots: &[SourceRoot]) -> String {
    let mut hasher = Sha256::new();
    for root in roots {
        for value in [root.name.as_bytes(), root.path.as_bytes()] {
            hasher.update((value.len() as u64).to_le_bytes());
            hasher.update(value);
        }
        hasher.update([root.directory as u8]);
        hasher.update(root.size.to_le_bytes());
        hasher.update(root.modified_ms.to_le_bytes());
    }
    format!("{:x}", hasher.finalize())
}

pub fn verify_top_level_fingerprint(task: &TaskRecord) -> AppResult<()> {
    if task.top_level_fingerprint.is_empty() {
        return Ok(());
    }
    let mut current = Vec::with_capacity(task.sources.len());
    for root in &task.sources {
        let path = Path::new(&root.path);
        let meta = std::fs::symlink_metadata(path)?;
        paths::ensure_plain_meta(&meta)?;
        current.push(SourceRoot {
            name: root.name.clone(),
            path: root.path.clone(),
            directory: meta.is_dir(),
            size: meta.len(),
            modified_ms: modified(&meta),
            legacy_format: false,
        });
    }
    if top_level_fingerprint(&current) != task.top_level_fingerprint {
        return Err(AppError::Conflict(
            "Selected top-level files or directories changed. The old manifest cannot be resumed; select them again and resend.".into(),
        ));
    }
    Ok(())
}
/// 一次性采集整份清单（含递归遍历）。
///
/// 生产发送路径不调用它：发送走 `SourceScanner` 流式扫描（边扫边发）。
/// 这里保留给"需要一份完整清单"的场景（集成测试、小规模校验），
/// 分块大小统一取 [`CHUNK_SIZE`]，不再各自维护一套策略。
pub fn collect(selected: Vec<String>, verify_hash: bool) -> AppResult<(Manifest, Vec<SourceRoot>)> {
    if selected.is_empty() {
        return Err(AppError::BadRequest("Select files or directories".into()));
    }
    let started = Instant::now();
    let mut scanner = SourceScanner::new(selected)?;
    let roots = scanner.roots().to_vec();
    let mut entries = Vec::new();
    loop {
        let batch = scanner.next_batch(MANIFEST_PAGE)?;
        if batch.is_empty() {
            break;
        }
        entries.extend(batch);
    }
    let manifest = Manifest::new(entries, CHUNK_SIZE, verify_hash);
    manifest.validate()?;
    tracing::info!(
        entries = manifest.entries.len(),
        elapsed_ms = started.elapsed().as_millis() as u64,
        "Collected the complete send manifest"
    );
    Ok((manifest, roots))
}
/// 由「顶层来源映射 + 条目相对路径」拼出磁盘上的真实来源路径。
///
/// 顶层名唯一（重复路径会被 `Manifest::validate` 拒绝），因此按名匹配不会歧义。
pub fn source_path(task: &TaskRecord, relative: &str) -> AppResult<PathBuf> {
    source_path_from_roots(&task.sources, relative)
}
pub fn source_path_from_roots(
    roots: &[super::model::SourceRoot],
    relative: &str,
) -> AppResult<PathBuf> {
    let root = roots
        .iter()
        .find(|r| relative == r.name || relative.starts_with(&format!("{}/", r.name)))
        .ok_or_else(|| AppError::Other(format!("Source file location is missing: {relative}")))?;
    let mut path = PathBuf::from(&root.path);
    for part in relative[root.name.len()..]
        .split('/')
        .filter(|p| !p.is_empty())
    {
        path.push(part);
    }
    Ok(path)
}
/// 读取一个分块。`reused` 为发送端复用的读句柄（同一文件的连续分块复用同一
/// 句柄）：机械盘上每次 open/seek 都会打断顺序预读，复用句柄是持续吞吐的前提。
/// 文件元数据只在清单扫描时读取；传输阶段不再逐文件重复查询或核对。
pub(crate) async fn read_entry_chunk_with(
    reused: Option<&Arc<tokio::sync::Mutex<SourceReadHandle>>>,
    roots: &[super::model::SourceRoot],
    entry: &FileEntry,
    offset: u64,
    length: usize,
) -> AppResult<Vec<u8>> {
    use tokio::io::{AsyncReadExt, AsyncSeekExt};
    let path = source_path_from_roots(roots, &entry.path)?;
    let mut data = vec![0; length];
    let short_read = |error: std::io::Error| -> AppResult<Vec<u8>> {
        if error.kind() == std::io::ErrorKind::UnexpectedEof {
            Err(AppError::Conflict(format!(
                "Source file changed while being read: {}",
                entry.path
            )))
        } else {
            Err(error.into())
        }
    };
    match reused {
        Some(handle) => {
            let mut handle = handle.lock().await;
            if handle.position != Some(offset) {
                handle.position = None;
                handle.file.seek(std::io::SeekFrom::Start(offset)).await?;
                handle.position = Some(offset);
            }
            if let Err(error) = handle.file.read_exact(&mut data).await {
                handle.position = None;
                return short_read(error);
            }
            handle.position = Some(offset.saturating_add(length as u64));
        }
        None => {
            let mut file = tokio::fs::File::open(&path).await?;
            if offset != 0 {
                file.seek(std::io::SeekFrom::Start(offset)).await?;
            }
            if let Err(error) = file.read_exact(&mut data).await {
                return short_read(error);
            }
        }
    }
    Ok(data)
}

#[cfg(test)]
mod fingerprint_tests {
    use super::{top_level_fingerprint, SourceRoot, SourceScanner};
    use std::{
        fs,
        time::{SystemTime, UNIX_EPOCH},
    };

    fn root(modified_ms: u64) -> SourceRoot {
        SourceRoot {
            name: "folder".into(),
            path: "D:/data/folder".into(),
            directory: true,
            size: 4096,
            modified_ms,
            legacy_format: false,
        }
    }

    #[test]
    fn top_level_fingerprint_uses_only_root_metadata() {
        assert_eq!(
            top_level_fingerprint(&[root(10)]),
            top_level_fingerprint(&[root(10)])
        );
        assert_ne!(
            top_level_fingerprint(&[root(10)]),
            top_level_fingerprint(&[root(11)])
        );
    }

    #[test]
    fn scanner_emits_all_roots_before_sorted_descendants() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let base =
            std::env::temp_dir().join(format!("nodesend-scan-{}-{nonce}", std::process::id()));
        let first = base.join("first");
        let second = base.join("second.txt");
        fs::create_dir_all(first.join("dir")).unwrap();
        fs::write(first.join("b.txt"), b"b").unwrap();
        fs::write(first.join("a.txt"), b"a").unwrap();
        fs::write(first.join("dir").join("c.txt"), b"c").unwrap();
        fs::write(&second, b"second").unwrap();

        let mut scanner = SourceScanner::new(vec![
            first.to_string_lossy().into_owned(),
            second.to_string_lossy().into_owned(),
        ])
        .unwrap();
        let mut paths = Vec::new();
        while let Some(entry) = scanner.next_entry().unwrap() {
            paths.push(entry.path);
        }
        assert_eq!(
            paths,
            [
                "first",
                "second.txt",
                "first/a.txt",
                "first/b.txt",
                "first/dir",
                "first/dir/c.txt",
            ]
        );
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn scanner_resumes_after_a_verified_deterministic_cursor() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let base =
            std::env::temp_dir().join(format!("nodesend-resume-{}-{nonce}", std::process::id()));
        let first = base.join("first");
        fs::create_dir_all(first.join("dir")).unwrap();
        fs::write(first.join("a.txt"), b"a").unwrap();
        fs::write(first.join("b.txt"), b"b").unwrap();
        fs::write(first.join("dir").join("c.txt"), b"c").unwrap();

        let selected = vec![first.to_string_lossy().into_owned()];
        let mut scanner = SourceScanner::new(selected.clone()).unwrap();
        let committed = scanner.next_batch(2).unwrap();
        assert_eq!(committed.last().unwrap().path, "first/a.txt");

        let mut full_scan = SourceScanner::new(selected.clone()).unwrap();
        let mut expected = Vec::new();
        while let Some(entry) = full_scan.next_entry().unwrap() {
            expected.push(entry.path);
        }
        let mut resumed = SourceScanner::new(selected).unwrap();
        resumed.resume_after(2, "first/a.txt").unwrap();
        let mut suffix = Vec::new();
        while let Some(entry) = resumed.next_entry().unwrap() {
            suffix.push(entry.path);
        }
        assert_eq!(
            suffix,
            expected[2..],
            "After resuming from the persisted cursor, the remaining manifest must match the suffix of a full scan"
        );
        assert_eq!(
            2 + suffix.len(),
            expected.len(),
            "Recovery scan must not omit or add entries"
        );

        let mut invalid = SourceScanner::new(vec![first.to_string_lossy().into_owned()]).unwrap();
        assert!(invalid.resume_after(2, "first/not-a.txt").is_err());
        fs::remove_dir_all(base).unwrap();
    }
}

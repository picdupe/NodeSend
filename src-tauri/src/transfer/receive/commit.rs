use super::super::model::ConflictPolicy;
use super::super::{model::TaskRecord, paths, TransferService};
use crate::error::{AppError, AppResult};
use std::path::Path;

fn remove_published_file(path: &Path) -> AppResult<()> {
    let mut last_error = None;
    for attempt in 0..6 {
        match std::fs::remove_file(path) {
            Ok(()) => return Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => {
                last_error = Some(error);
                if attempt < 5 {
                    std::thread::sleep(std::time::Duration::from_millis(40 * (attempt + 1)));
                }
            }
        }
    }
    Err(last_error
        .expect("remove_file attempted at least once")
        .into())
}

impl TransferService {
    pub(in crate::transfer) fn commit_staged_file(
        task: &TaskRecord,
        root: &Path,
        stage: &Path,
        i: usize,
    ) -> AppResult<()> {
        let Some(entry) = task.manifest.entries.get(i) else {
            return Ok(());
        };
        let Some(target) = task.targets.get(i).and_then(Option::as_ref) else {
            return Ok(());
        };
        Self::commit_staged_file_entry(
            &task.conflict,
            task.repair_files.contains(&i),
            entry,
            Path::new(target),
            root,
            stage,
            i,
        )
    }

    pub(in crate::transfer) fn commit_staged_file_entry(
        conflict: &ConflictPolicy,
        repair: bool,
        entry: &super::super::model::FileEntry,
        target: &Path,
        root: &Path,
        stage: &Path,
        i: usize,
    ) -> AppResult<()> {
        paths::ensure_under(root, target)?;
        if entry.directory {
            std::fs::create_dir_all(target)?;
            return Ok(());
        }
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let part = stage.join(format!("{i}.part"));
        paths::ensure_under(root, &part)?;
        // FileEnd is replayed after reconnects. An empty file has no chunks, so a
        // repeated FileEnd must recognize its already-published target before
        // creating another empty staging file.
        if entry.size == 0
            && std::fs::metadata(target)
                .is_ok_and(|metadata| metadata.is_file() && metadata.len() == 0)
        {
            return Ok(());
        }
        // 非空文件没有暂存文件时，表示它已发布；最终统一元数据扫描负责核对目标。
        if entry.size > 0 && !part.exists() {
            return Ok(());
        }
        if !part.exists() && entry.size == 0 {
            std::fs::create_dir_all(stage)?;
            std::fs::File::create(&part)?;
        }
        if target.exists() {
            if same_file::is_same_file(&part, target).unwrap_or(false) {
                return Ok(());
            }
            if repair {
                remove_published_file(target)?;
            } else if matches!(conflict, &ConflictPolicy::Overwrite) {
                let backup = stage.join(format!("{i}.previous"));
                if !backup.exists() {
                    std::fs::rename(target, &backup)?;
                } else {
                    return Err(AppError::Conflict(
                        "Target changed again during recovery; check the conflicting file".into(),
                    ));
                }
            } else if matches!(conflict, &ConflictPolicy::Skip) {
                return Ok(());
            } else {
                return Err(AppError::Conflict(format!(
                    "The target appeared during save: {}",
                    entry.path
                )));
            }
        }
        if let Err(err) = std::fs::rename(&part, target) {
            let backup = stage.join(format!("{i}.previous"));
            if backup.exists() && !target.exists() {
                let _ = std::fs::rename(backup, target);
            }
            return Err(AppError::Io(err));
        }
        Ok(())
    }

    pub(crate) fn rollback_committed_files(
        task: &TaskRecord,
        root: &Path,
        stage: &Path,
    ) -> AppResult<()> {
        paths::ensure_under(root, stage)?;
        for (i, entry) in task.manifest.entries.iter().enumerate().rev() {
            let Some(raw_target) = task.targets.get(i).and_then(Option::as_ref) else {
                continue;
            };
            let target = Path::new(raw_target);
            paths::ensure_under(root, target)?;
            if entry.directory {
                if target.is_dir() {
                    match std::fs::remove_dir(target) {
                        Ok(()) => {}
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                        Err(error) if error.kind() == std::io::ErrorKind::DirectoryNotEmpty => {}
                        Err(error) => return Err(error.into()),
                    }
                }
                continue;
            }
            let backup = stage.join(format!("{i}.previous"));
            let owned = target.exists() && Self::looks_fully_received(task, i, target, entry);
            if backup.exists() {
                if target.exists() && owned {
                    remove_published_file(target)?;
                }
                if !target.exists() {
                    std::fs::rename(&backup, target)?;
                } else {
                    let name = target
                        .file_name()
                        .and_then(|v| v.to_str())
                        .unwrap_or("recovered");
                    let mut recovery = target.with_file_name(format!(
                        "{name}.nodesend-recovered-{}-{i}",
                        paths::safe_component(&task.id)
                    ));
                    let mut suffix = 1usize;
                    while recovery.exists() {
                        recovery = target.with_file_name(format!(
                            "{name}.nodesend-recovered-{}-{i}-{suffix}",
                            paths::safe_component(&task.id)
                        ));
                        suffix += 1;
                    }
                    std::fs::rename(&backup, &recovery)?;
                    tracing::warn!(path = %recovery.display(), "Target changed before cancellation; original file was saved as a recovery copy");
                }
            } else if owned {
                remove_published_file(target)?;
            }
        }
        for (i, entry) in task.manifest.entries.iter().enumerate().rev() {
            if !entry.directory {
                continue;
            }
            let Some(raw_target) = task.targets.get(i).and_then(Option::as_ref) else {
                continue;
            };
            let target = Path::new(raw_target);
            paths::ensure_under(root, target)?;
            if target.is_dir() {
                let _ = std::fs::remove_dir(target);
            }
        }
        Ok(())
    }

    fn looks_fully_received(
        task: &TaskRecord,
        file: usize,
        target: &Path,
        entry: &super::super::model::FileEntry,
    ) -> bool {
        let Ok(metadata) = std::fs::metadata(target) else {
            return false;
        };
        if !metadata.is_file() || metadata.len() != entry.size {
            return false;
        }
        let count = entry.size.div_ceil(task.chunk_size) as usize;
        let first = task.manifest.file_base(file);
        (first..first.saturating_add(count)).all(|index| task.completed.contains(&index))
    }
}

//! 文件功能：数据库迁移执行器。
//!
//! - 基线 §18：Schema 只能通过 Migration 修改，迁移必须版本化；
//! - 使用 SQLite `PRAGMA user_version` 记录已应用版本；
//! - 每个迁移在独立事务中执行，成功后提升版本号；失败则整体回滚，不破坏原有数据；
//! - 迁移 SQL 在编译期通过 include_str! 内嵌，避免运行时找不到文件。
use super::Db;
use crate::error::{AppError, AppResult};

/// 有序迁移列表：(版本号, 迁移 SQL)。新增变更时追加新版本文件，禁止修改旧文件。
const MIGRATIONS: &[(u32, &str)] = &[
    (1, include_str!("../../migrations/0001_init.sql")),
    (2, include_str!("../../migrations/0002_p2p.sql")),
    (3, include_str!("../../migrations/0003_browser.sql")),
    (4, include_str!("../../migrations/0004_share_protocols.sql")),
    (5, include_str!("../../migrations/0005_task_streaming.sql")),
    (
        6,
        include_str!("../../migrations/0006_file_cache_names.sql"),
    ),
    (7, include_str!("../../migrations/0007_web_downloads.sql")),
    (
        8,
        include_str!("../../migrations/0008_protocol_share_names.sql"),
    ),
    (
        9,
        include_str!("../../migrations/0009_remove_share_name_unique.sql"),
    ),
    (10, include_str!("../../migrations/0010_share_bind_ips.sql")),
    (
        11,
        include_str!("../../migrations/0011_explicit_share_ports.sql"),
    ),
    (
        12,
        include_str!("../../migrations/0012_share_requested_ports.sql"),
    ),
    (
        13,
        include_str!("../../migrations/0013_remove_transfer_cache.sql"),
    ),
    (
        14,
        include_str!("../../migrations/0014_receive_chunk_map.sql"),
    ),
];

pub fn run_migrations(db: &Db) -> AppResult<()> {
    let current: u32 = db.with_conn(|conn| {
        Ok(conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap_or(0))
    })?;

    for (version, sql) in MIGRATIONS {
        if *version <= current {
            continue;
        }
        db.with_transaction(|tx| {
            tx.execute_batch(sql).map_err(|err| {
                AppError::Other(format!(
                    "Migration {version:04} failed and was rolled back: {err}"
                ))
            })?;
            // user_version 无法在事务内用参数绑定，版本号来自代码常量，安全。
            tx.execute_batch(&format!("PRAGMA user_version = {version}"))?;
            Ok(())
        })?;
        tracing::info!(version = version, "Database migration applied");
    }
    crate::share::repository::initialize_protocol_share_names(db)?;
    Ok(())
}

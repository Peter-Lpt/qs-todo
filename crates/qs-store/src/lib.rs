//! qs-todo 存储层（ADR-0005 / ADR-0006）。
//!
//! 本 crate 是工作区**唯一**可以依赖 `rusqlite` 的地方；`qs-core` 不得依赖它。
//! 包含：连接与 pragma、双库 schema migration、批次写入（幂等 + undo）。

use std::path::Path;
use std::time::Duration;

pub mod chain;
pub mod events;
pub mod executions;
pub mod ingest;
pub mod migrate;
pub mod mutation;
pub mod query;
pub mod reconcile;
pub mod settings;
pub mod sources;
pub mod subscriptions;

use thiserror::Error;

/// 存储层错误（不直接暴露 SQL 细节给上层）。
#[derive(Debug, Error)]
pub enum StoreError {
    #[error("sqlite: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("core: {0}")]
    Core(#[from] qs_core::QsError),
}

/// 存储结果别名。
pub type Result<T> = std::result::Result<T, StoreError>;

/// rusqlite 错误 → 内部错误（不把 SQL 细节暴露给上层）。
pub(crate) fn db_err(error: rusqlite::Error) -> qs_core::QsError {
    qs_core::QsError::new(
        qs_core::ErrorCode::InternalError,
        format!("storage error: {error}"),
    )
}

/// 单个 SQLite 连接（qs.db 或 local.db）。
pub struct Db {
    conn: rusqlite::Connection,
}

impl Db {
    /// 打开内存库（测试用）。
    pub fn open_in_memory() -> Result<Self> {
        let conn = rusqlite::Connection::open_in_memory()?;
        Self::configure(&conn)?;
        Ok(Self { conn })
    }

    /// 打开/创建文件库（父目录由调用方保证存在）。
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let conn = rusqlite::Connection::open(path)?;
        Self::configure(&conn)?;
        Ok(Self { conn })
    }

    /// 统一 pragma：WAL、外键、5s busy timeout（ADR-0005 / ADR-0009）。
    fn configure(conn: &rusqlite::Connection) -> Result<()> {
        conn.busy_timeout(Duration::from_secs(5))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "foreign_keys", true)?;
        Ok(())
    }

    /// 只读访问连接（migration 与查询共用）。
    pub fn conn(&self) -> &rusqlite::Connection {
        &self.conn
    }

    /// 当前 schema 版本（用于 migration 判定）。
    pub fn schema_version(&self) -> Result<i64> {
        let v: i64 = self
            .conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))?;
        Ok(v)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opens_memory_db_with_wal_and_foreign_keys() {
        let db = Db::open_in_memory().expect("open");
        let journal: String = db
            .conn()
            .query_row("PRAGMA journal_mode", [], |row| row.get(0))
            .expect("journal_mode");
        assert_eq!(
            journal.to_lowercase(),
            "memory",
            "内存库的 journal_mode 为 memory"
        );
        let fk: i64 = db
            .conn()
            .query_row("PRAGMA foreign_keys", [], |row| row.get(0))
            .expect("foreign_keys");
        assert_eq!(fk, 1);
        assert_eq!(db.schema_version().expect("version"), 0);
    }
}

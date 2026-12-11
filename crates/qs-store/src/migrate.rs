//! Schema migration（qs.db / local.db 各自独立，ADR-0005）。
//!
//! 版本号存 `PRAGMA user_version`；迁移脚本内嵌编译（`include_str!`），
//! 每条迁移在自己的事务里执行：失败 → 版本与表结构都不变（I5-4）。

use crate::{Db, Result};

/// qs.db（领域库）当前 schema 版本。
pub const QS_SCHEMA_VERSION: i64 = 8;
/// local.db（设备库）当前 schema 版本。
pub const LOCAL_SCHEMA_VERSION: i64 = 5;

const QS_MIGRATIONS: &[(i64, &str)] = &[
    (1, include_str!("../migrations/qs/0001_init.sql")),
    (2, include_str!("../migrations/qs/0002_item_canonical.sql")),
    (
        3,
        include_str!("../migrations/qs/0003_execution_runtime.sql"),
    ),
    (4, include_str!("../migrations/qs/0004_trigger_chain.sql")),
    (5, include_str!("../migrations/qs/0005_task_url.sql")),
    (
        6,
        include_str!("../migrations/qs/0006_task_description.sql"),
    ),
    (7, include_str!("../migrations/qs/0007_task_bundle.sql")),
    (8, include_str!("../migrations/qs/0008_source_state.sql")),
];
const LOCAL_MIGRATIONS: &[(i64, &str)] = &[
    (1, include_str!("../migrations/local/0001_init.sql")),
    (
        2,
        include_str!("../migrations/local/0002_sources_integration.sql"),
    ),
    (
        3,
        include_str!("../migrations/local/0003_serve_settings.sql"),
    ),
    (
        4,
        include_str!("../migrations/local/0004_serve_settings_common.sql"),
    ),
    (
        5,
        include_str!("../migrations/local/0005_source_plugin.sql"),
    ),
];

/// 把 qs.db 迁到最新版本；返回迁移后的版本。
pub fn migrate_qs(db: &Db) -> Result<i64> {
    apply(db, QS_MIGRATIONS)
}

/// 把 local.db 迁到最新版本；返回迁移后的版本。
pub fn migrate_local(db: &Db) -> Result<i64> {
    apply(db, LOCAL_MIGRATIONS)
}

fn apply(db: &Db, migrations: &[(i64, &str)]) -> Result<i64> {
    let current = db.schema_version()?;
    for (version, sql) in migrations {
        if *version <= current {
            continue;
        }
        let tx = db.conn().unchecked_transaction()?;
        tx.execute_batch(sql)?;
        tx.pragma_update(None, "user_version", *version)?;
        tx.commit()?;
    }
    db.schema_version()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table_names(db: &Db) -> Vec<String> {
        let mut stmt = db
            .conn()
            .prepare("SELECT name FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%' ORDER BY name")
            .expect("prepare");
        stmt.query_map([], |row| row.get::<_, String>(0))
            .expect("query")
            .collect::<std::result::Result<Vec<_>, _>>()
            .expect("collect")
    }

    fn column_names(db: &Db, table: &str) -> Vec<String> {
        let mut stmt = db
            .conn()
            .prepare(&format!("PRAGMA table_info({table})"))
            .expect("prepare");
        stmt.query_map([], |row| row.get::<_, String>(1))
            .expect("query")
            .collect::<std::result::Result<Vec<_>, _>>()
            .expect("collect")
    }

    #[test]
    fn migrates_empty_qs_db_to_v1() {
        let db = Db::open_in_memory().expect("open");
        assert_eq!(db.schema_version().expect("version"), 0);
        assert_eq!(migrate_qs(&db).expect("migrate"), QS_SCHEMA_VERSION);
        let tables = table_names(&db);
        for expected in [
            "tasks",
            "groups",
            "dimensions",
            "items",
            "triage",
            "dispatches",
            "summaries",
            "executions",
            "subscriptions",
            "mutations",
            "changes",
            "settings",
            "triggers",
            "logs",
        ] {
            assert!(tables.contains(&expected.to_owned()), "missing {expected}");
        }
    }

    #[test]
    fn migrates_empty_local_db_to_v1() {
        let db = Db::open_in_memory().expect("open");
        assert_eq!(migrate_local(&db).expect("migrate"), LOCAL_SCHEMA_VERSION);
        let tables = table_names(&db);
        for expected in [
            "meta",
            "cursors",
            "execution_heartbeats",
            "sources",
            "page_state",
            "usage_samples",
            "system_samples",
            "serve_settings",
        ] {
            assert!(tables.contains(&expected.to_owned()), "missing {expected}");
        }
    }

    #[test]
    fn upgrades_v1_db_to_latest() {
        let db = Db::open_in_memory().expect("open");
        let tx = db.conn().unchecked_transaction().expect("tx");
        tx.execute_batch(QS_MIGRATIONS[0].1).expect("v1");
        tx.pragma_update(None, "user_version", 1).expect("set v1");
        tx.commit().expect("commit");
        assert_eq!(db.schema_version().expect("version"), 1);
        assert_eq!(migrate_qs(&db).expect("upgrade"), QS_SCHEMA_VERSION);
        // 旧库升级后新列可用
        db.conn()
            .execute(
                "INSERT INTO items (id, source_id, external_id, kind, title, summary, source_updated_at, received_at, created_at, updated_at) \
                 VALUES ('it-1', 'script:cron', 'n-1', 'message', 't', 's', '2026-12-08T00:00:00.000Z', '2026-12-08T00:00:00.000Z', '2026-12-08T00:00:00.000Z', '2026-12-08T00:00:00.000Z')",
                [],
            )
            .expect("insert with new columns");
        let columns = column_names(&db, "tasks");
        assert!(
            columns.contains(&"url".to_owned()),
            "v5 migration should add tasks.url"
        );
        assert!(
            columns.contains(&"description".to_owned()),
            "v6 migration should add tasks.description"
        );
    }

    #[test]
    fn migrates_tasks_to_latest_with_new_columns() {
        let db = Db::open_in_memory().expect("open");
        assert_eq!(migrate_qs(&db).expect("migrate"), QS_SCHEMA_VERSION);
        let columns = column_names(&db, "tasks");
        for expected in [
            "url",
            "source_id",
            "external_id",
            "tags",
            "description",
            "sort",
            "bundle_id",
        ] {
            assert!(
                columns.contains(&expected.to_owned()),
                "missing tasks.{expected}: {columns:?}"
            );
        }
        db.conn()
            .execute(
                "INSERT INTO tasks (id, title, url, created_at, updated_at) \
                 VALUES ('t-1', 't', 'https://example.com/x', '2026-12-08T00:00:00.000Z', '2026-12-08T00:00:00.000Z')",
                [],
            )
            .expect("insert with url");
        db.conn()
            .execute(
                "INSERT INTO tasks (id, title, description, created_at, updated_at) \
                 VALUES ('t-2', 't', '一段描述', '2026-12-08T00:00:00.000Z', '2026-12-08T00:00:00.000Z')",
                [],
            )
            .expect("insert with description");
    }

    #[test]
    fn migration_is_idempotent() {
        let db = Db::open_in_memory().expect("open");
        migrate_qs(&db).expect("first");
        let again = migrate_qs(&db).expect("second");
        assert_eq!(again, QS_SCHEMA_VERSION);
    }
}

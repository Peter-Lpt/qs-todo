//! 服务端行为设置（local.db，设备本地）：GUI/HTTP 改、qs-serve 热读。
//!
//! 只有 `poll_interval_seconds`（0 = 关闭自动拉取）；单行表 `serve_settings` 固定 id=1。
//! 写入按字段部分更新（PATCH 语义）：没给的字段保持原值，未知字段忽略（向前兼容）。

use qs_core::{ErrorCode, QsError};
use rusqlite::{OptionalExtension, params};
use serde_json::{Value, json};

use crate::{Db, Result, StoreError};

/// 响应版本（与 `qs.*.v1` 同风格）。
pub const VERSION: &str = "qs.settings.v1";
/// 自动拉取关闭。
pub const POLL_DISABLED: i64 = 0;
/// 自动拉取间隔上限（一天）。
pub const MAX_POLL_INTERVAL_SECONDS: i64 = 86_400;

/// serve 侧设置。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ServeSettings {
    /// 后台轮询间隔秒数；0 = 关闭。
    pub poll_interval_seconds: i64,
}

impl Default for ServeSettings {
    fn default() -> Self {
        Self {
            poll_interval_seconds: POLL_DISABLED,
        }
    }
}

impl ServeSettings {
    /// API 响应体：`{"version":"qs.settings.v1","poll_interval_seconds":300}`。
    pub fn to_json(self) -> Value {
        json!({
            "version": VERSION,
            "poll_interval_seconds": self.poll_interval_seconds,
        })
    }
}

/// 读取设置；还没有写入过时返回默认值（关闭）。
pub fn get(local: &Db) -> Result<ServeSettings> {
    let seconds = local
        .conn()
        .query_row(
            "SELECT poll_interval_seconds FROM serve_settings WHERE id = 1",
            [],
            |row| row.get::<_, i64>(0),
        )
        .optional()?;
    Ok(ServeSettings {
        poll_interval_seconds: seconds.unwrap_or(POLL_DISABLED),
    })
}

/// 是否已有落库的设置行（用于「环境变量只做首次初值」的兼容逻辑）。
pub fn is_configured(local: &Db) -> Result<bool> {
    let found: Option<i64> = local
        .conn()
        .query_row(
            "SELECT poll_interval_seconds FROM serve_settings WHERE id = 1",
            [],
            |row| row.get(0),
        )
        .optional()?;
    Ok(found.is_some())
}

/// PATCH 语义的部分更新：校验后落库，返回更新后的完整设置。
pub fn update(local: &Db, body: &Value) -> Result<ServeSettings> {
    let Some(object) = body.as_object() else {
        return Err(invalid_argument(
            "settings body must be an object",
            json!({ "field": "body" }),
        ));
    };
    let mut next = get(local)?;
    if let Some(value) = object.get("poll_interval_seconds") {
        let Some(seconds) = value.as_i64() else {
            return Err(invalid_argument(
                "poll_interval_seconds must be an integer",
                json!({ "field": "poll_interval_seconds" }),
            ));
        };
        if !(POLL_DISABLED..=MAX_POLL_INTERVAL_SECONDS).contains(&seconds) {
            return Err(invalid_argument(
                format!(
                    "poll_interval_seconds must be between {POLL_DISABLED} and {MAX_POLL_INTERVAL_SECONDS}"
                ),
                json!({
                    "field": "poll_interval_seconds",
                    "min": POLL_DISABLED,
                    "max": MAX_POLL_INTERVAL_SECONDS,
                }),
            ));
        }
        next.poll_interval_seconds = seconds;
    }
    write(local, next.poll_interval_seconds)?;
    Ok(next)
}

/// 直接写间隔（启动时用 `QS_POLL_INTERVAL_S` 引导；越界拒绝）。
pub fn set_poll_interval(local: &Db, seconds: i64) -> Result<()> {
    if !(POLL_DISABLED..=MAX_POLL_INTERVAL_SECONDS).contains(&seconds) {
        return Err(invalid_argument(
            format!(
                "poll_interval_seconds must be between {POLL_DISABLED} and {MAX_POLL_INTERVAL_SECONDS}"
            ),
            json!({ "field": "poll_interval_seconds" }),
        ));
    }
    write(local, seconds)
}

fn write(local: &Db, seconds: i64) -> Result<()> {
    local.conn().execute(
        "INSERT INTO serve_settings (id, poll_interval_seconds, updated_at)
         VALUES (1, ?1, ?2)
         ON CONFLICT(id) DO UPDATE SET
             poll_interval_seconds = excluded.poll_interval_seconds,
             updated_at = excluded.updated_at",
        params![seconds, qs_core::now_ts()],
    )?;
    Ok(())
}

fn invalid_argument(message: impl Into<String>, details: Value) -> StoreError {
    StoreError::Core(QsError::with_details(
        ErrorCode::InvalidArgument,
        message,
        details,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::migrate::migrate_local;

    fn db() -> Db {
        let db = Db::open_in_memory().expect("open");
        migrate_local(&db).expect("migrate");
        db
    }

    #[test]
    fn defaults_to_disabled_with_empty_table() {
        let db = db();
        assert_eq!(get(&db).expect("get"), ServeSettings::default());
        assert_eq!(get(&db).expect("get").poll_interval_seconds, 0);
    }

    #[test]
    fn patch_persists_and_returns_whole_settings() {
        let db = db();
        let updated = update(&db, &json!({ "poll_interval_seconds": 300 })).expect("update");
        assert_eq!(updated.poll_interval_seconds, 300);
        assert_eq!(get(&db).expect("get"), updated);
        assert_eq!(updated.to_json()["version"], VERSION);

        // 部分更新：只给 poll_interval_seconds 时返回完整对象。
        let zero = update(&db, &json!({ "poll_interval_seconds": 0 })).expect("update");
        assert_eq!(zero.poll_interval_seconds, 0);
        assert_eq!(zero.to_json()["poll_interval_seconds"], 0);
    }

    #[test]
    fn unknown_fields_are_ignored_for_forward_compat() {
        let db = db();
        let updated = update(
            &db,
            &json!({ "poll_interval_seconds": 60, "future_flag": true }),
        )
        .expect("update");
        assert_eq!(updated.poll_interval_seconds, 60);
    }

    #[test]
    fn rejects_out_of_range_and_wrong_types() {
        let db = db();
        for body in [
            json!({ "poll_interval_seconds": -1 }),
            json!({ "poll_interval_seconds": MAX_POLL_INTERVAL_SECONDS + 1 }),
            json!({ "poll_interval_seconds": 1.5 }),
            json!({ "poll_interval_seconds": "300" }),
            json!({ "poll_interval_seconds": null }),
        ] {
            let error = update(&db, &body).expect_err("invalid");
            let StoreError::Core(error) = error else {
                panic!("expected core error");
            };
            assert_eq!(error.code, ErrorCode::InvalidArgument, "{body}");
        }
        assert_eq!(
            get(&db).expect("get").poll_interval_seconds,
            0,
            "失败不改库"
        );
        assert!(update(&db, &json!([1, 2])).is_err(), "body 必须是对象");
        assert!(set_poll_interval(&db, MAX_POLL_INTERVAL_SECONDS + 1).is_err());
    }

    #[test]
    fn accepts_boundaries_and_survives_reopen() {
        let dir = std::env::temp_dir().join(format!(
            "qs-serve-settings-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("dir");
        let path = dir.join("local.db");
        {
            let db = Db::open(&path).expect("open");
            migrate_local(&db).expect("migrate");
            set_poll_interval(&db, MAX_POLL_INTERVAL_SECONDS).expect("max");
        }
        {
            let db = Db::open(&path).expect("reopen");
            assert_eq!(
                get(&db).expect("get").poll_interval_seconds,
                MAX_POLL_INTERVAL_SECONDS
            );
            set_poll_interval(&db, POLL_DISABLED).expect("off");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}

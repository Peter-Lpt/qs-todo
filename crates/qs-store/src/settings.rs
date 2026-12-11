//! 服务端行为设置（local.db，设备本地）：GUI/HTTP 改、qs-serve 热读。
//!
//! 两个字段：`poll_interval_seconds`（0 = 关闭自动拉取）与 `integration_common`
//! （集成通用配置，键的语义见 `qs_integrations::config::common_schema`）。
//! 单行表 `serve_settings` 固定 id=1；写入按字段部分更新（PATCH 语义）：
//! 没给的字段保持原值，未知字段忽略（向前兼容）。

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
#[derive(Debug, Clone, PartialEq)]
pub struct ServeSettings {
    /// 后台轮询间隔秒数；0 = 关闭。
    pub poll_interval_seconds: i64,
    /// 集成通用配置（JSON object；键的语义由 `qs-integrations` 解释）。
    pub integration_common: Value,
}

impl Default for ServeSettings {
    fn default() -> Self {
        Self {
            poll_interval_seconds: POLL_DISABLED,
            integration_common: json!({}),
        }
    }
}

impl ServeSettings {
    /// API 响应体：`{"version":"qs.settings.v1","poll_interval_seconds":300,"integration_common":{…}}`。
    pub fn to_json(&self) -> Value {
        json!({
            "version": VERSION,
            "poll_interval_seconds": self.poll_interval_seconds,
            "integration_common": self.integration_common,
        })
    }
}

/// 读取设置；还没有写入过时返回默认值（关闭 + 空通用配置）。
pub fn get(local: &Db) -> Result<ServeSettings> {
    let row: Option<(i64, String)> = local
        .conn()
        .query_row(
            "SELECT poll_interval_seconds, integration_common FROM serve_settings WHERE id = 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let Some((seconds, common)) = row else {
        return Ok(ServeSettings::default());
    };
    let integration_common: Value = serde_json::from_str(&common).map_err(|error| {
        StoreError::Core(QsError::new(
            ErrorCode::InternalError,
            format!("serve_settings.integration_common is not valid JSON: {error}"),
        ))
    })?;
    Ok(ServeSettings {
        poll_interval_seconds: seconds,
        integration_common,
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
///
/// `integration_common` 同样按 PATCH 合并：给的键覆盖，值为 `null` 表示删掉该键。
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
    if let Some(value) = object.get("integration_common") {
        next.integration_common = merge_common_patch(&next.integration_common, value)?;
    }
    write(local, &next)?;
    Ok(next)
}

/// 直接写间隔（启动时用项目配置 `server.poll_interval_seconds` 初值；越界拒绝）。
pub fn set_poll_interval(local: &Db, seconds: i64) -> Result<()> {
    if !(POLL_DISABLED..=MAX_POLL_INTERVAL_SECONDS).contains(&seconds) {
        return Err(invalid_argument(
            format!(
                "poll_interval_seconds must be between {POLL_DISABLED} and {MAX_POLL_INTERVAL_SECONDS}"
            ),
            json!({ "field": "poll_interval_seconds" }),
        ));
    }
    let mut next = get(local)?;
    next.poll_interval_seconds = seconds;
    write(local, &next)
}

/// 整体替换集成通用配置（启动时由项目配置引导）。
pub fn set_common(local: &Db, common: &Value) -> Result<()> {
    let mut next = get(local)?;
    next.integration_common = merge_common_patch(&json!({}), common)?;
    write(local, &next)
}

fn write(local: &Db, settings: &ServeSettings) -> Result<()> {
    local.conn().execute(
        "INSERT INTO serve_settings (id, poll_interval_seconds, integration_common, updated_at)
         VALUES (1, ?1, ?2, ?3)
         ON CONFLICT(id) DO UPDATE SET
             poll_interval_seconds = excluded.poll_interval_seconds,
             integration_common = excluded.integration_common,
             updated_at = excluded.updated_at",
        params![
            settings.poll_interval_seconds,
            serde_json::to_string(&settings.integration_common).map_err(|error| {
                StoreError::Core(QsError::new(
                    ErrorCode::InternalError,
                    format!("serialize integration_common: {error}"),
                ))
            })?,
            qs_core::now_ts()
        ],
    )?;
    Ok(())
}

/// 通用配置的 PATCH 合并：只接受标量值（字符串/数字/布尔），`null` 删除键。
fn merge_common_patch(current: &Value, patch: &Value) -> Result<Value> {
    let Some(patch) = patch.as_object() else {
        return Err(invalid_argument(
            "integration_common must be an object",
            json!({ "field": "integration_common" }),
        ));
    };
    let mut merged = current.as_object().cloned().unwrap_or_default();
    for (key, value) in patch {
        match value {
            Value::Null => {
                merged.remove(key);
            }
            Value::String(_) | Value::Number(_) | Value::Bool(_) => {
                merged.insert(key.clone(), value.clone());
            }
            Value::Object(_) | Value::Array(_) => {
                return Err(invalid_argument(
                    format!("integration_common.{key} must be a scalar"),
                    json!({ "field": format!("integration_common.{key}") }),
                ));
            }
        }
    }
    Ok(Value::Object(merged))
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
        assert_eq!(get(&db).expect("get").integration_common, json!({}));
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
    fn patch_merges_common_keys_and_deletes_with_null() {
        let db = db();
        let updated = update(
            &db,
            &json!({ "integration_common": {"python": "python3", "timeout_ms": 20000} }),
        )
        .expect("update");
        assert_eq!(updated.integration_common["python"], json!("python3"));

        let updated = update(
            &db,
            &json!({ "integration_common": {"timeout_ms": 5000, "pif_script": "/s.py"} }),
        )
        .expect("update");
        assert_eq!(updated.integration_common["timeout_ms"], json!(5000));
        assert_eq!(updated.integration_common["python"], json!("python3"));

        let updated =
            update(&db, &json!({ "integration_common": {"python": null} })).expect("update");
        assert!(updated.integration_common.get("python").is_none());
        assert_eq!(
            updated.to_json()["integration_common"]["pif_script"],
            json!("/s.py")
        );
    }

    #[test]
    fn set_common_replaces_whole_object() {
        let db = db();
        update(&db, &json!({ "integration_common": {"python": "python3"} })).expect("update");
        set_common(&db, &json!({ "wps_cli": "/bin/wps365" })).expect("set");
        let settings = get(&db).expect("get");
        assert_eq!(
            settings.integration_common,
            json!({ "wps_cli": "/bin/wps365" })
        );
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
            json!({ "integration_common": "python3" }),
            json!({ "integration_common": {"nested": {"a": 1}} }),
        ] {
            let error = update(&db, &body).expect_err("invalid");
            let StoreError::Core(error) = error else {
                panic!("expected core error");
            };
            assert_eq!(error.code, ErrorCode::InvalidArgument, "{body}");
        }
        let settings = get(&db).expect("get");
        assert_eq!(settings.poll_interval_seconds, 0, "失败不改库");
        assert_eq!(settings.integration_common, json!({}), "失败不改库");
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
            set_common(&db, &json!({ "python": "python3.11" })).expect("common");
        }
        {
            let db = Db::open(&path).expect("reopen");
            let settings = get(&db).expect("get");
            assert_eq!(settings.poll_interval_seconds, MAX_POLL_INTERVAL_SECONDS);
            assert_eq!(settings.integration_common["python"], json!("python3.11"));
            set_poll_interval(&db, POLL_DISABLED).expect("off");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}

//! 集成配置契约（I9 / ADR-0012）：注册表读写 + schema 校验 + 凭据引用 + 测连。
//!
//! 敏感值只落「引用」，文件 `0600`；响应/日志永不回明文。
//! v1 只有框架：不写 scheduler、不写任何具体集成网络代码；测连按 kind 给结构化结果。

use std::fs;
use std::path::{Path, PathBuf};

use qs_core::{ErrorCode, QsError};
use rusqlite::{OptionalExtension, params};
use serde_json::{Value, json};

use crate::{Db, Result, StoreError};

/// 凭据文件目录（在 qs 数据目录下，`0600`）。
pub fn creds_dir(data_dir: &Path) -> PathBuf {
    data_dir.join("creds")
}

/// 列出集成（不含任何明文凭据，只给 `has_credential`）。
pub fn list(local: &Db) -> Result<Vec<Value>> {
    let mut stmt = local.conn().prepare(
        "SELECT id, plugin_id, kind, name, enabled, config_schema, config, credential_ref, status,
                created_at, updated_at
         FROM sources ORDER BY id",
    )?;
    let rows = stmt.query_map([], row_to_json)?;
    Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
}

/// 读取单个集成；不存在 → `None`（API 层 404）。
pub fn get(local: &Db, id: &str) -> Result<Option<Value>> {
    let row = local
        .conn()
        .query_row(
            "SELECT id, plugin_id, kind, name, enabled, config_schema, config, credential_ref, status,
                    created_at, updated_at
             FROM sources WHERE id = ?1",
            [id],
            row_to_json,
        )
        .optional()?;
    Ok(row)
}

/// 新建集成（设备库；不产 changes/事件，ADR-0012 规则 5）。
pub fn create(local: &Db, body: &Value, data_dir: &Path) -> Result<Value> {
    let id = required_str(body, "id")?;
    if !id
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | ':' | '.'))
    {
        return Err(invalid_config(
            format!("invalid integration id: {id}"),
            json!({ "field": "id" }),
        ));
    }
    if get(local, &id)?.is_some() {
        return Err(StoreError::Core(QsError::with_details(
            ErrorCode::InvalidArgument,
            format!("integration already exists: {id}"),
            json!({ "entity": "integration", "id": id }),
        )));
    }
    let kind = required_str(body, "kind")?;
    // 新客户端传 plugin_id；旧客户端只传 kind，二者都当插件 id 用。
    let plugin_id = body
        .get("plugin_id")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .unwrap_or(kind);
    let schema = body
        .get("config_schema")
        .cloned()
        .unwrap_or_else(|| json!({ "type": "object", "properties": {} }));
    validate_schema(&schema)?;
    let config = body.get("config").cloned().unwrap_or_else(|| json!({}));
    validate_config(&schema, &config)?;
    let now = qs_core::now_ts();
    local.conn().execute(
        "INSERT INTO sources
           (id, plugin_id, kind, name, enabled, config_schema, config, credential_ref, status,
            created_at, updated_at)
         VALUES (?1, ?2, ?2, ?3, ?4, ?5, ?6, NULL, '{}', ?7, ?7)",
        params![
            id,
            plugin_id,
            body["name"].as_str().unwrap_or(&id),
            body["enabled"].as_bool().unwrap_or(false) as i64,
            schema.to_string(),
            config.to_string(),
            now,
        ],
    )?;
    let credential_ref = store_credentials(local, &id, body.get("credentials"), data_dir)?;
    if let Some(reference) = credential_ref {
        local.conn().execute(
            "UPDATE sources SET credential_ref = ?1 WHERE id = ?2",
            params![reference, id],
        )?;
    }
    get(local, &id)?.ok_or_else(|| internal("integration vanished after insert"))
}

/// 更新集成（部分字段；没给的保持原值）。
pub fn update(local: &Db, id: &str, body: &Value, data_dir: &Path) -> Result<Value> {
    let current = get(local, id)?.ok_or_else(|| not_found(id))?;
    let schema = body
        .get("config_schema")
        .cloned()
        .unwrap_or_else(|| current["config_schema"].clone());
    validate_schema(&schema)?;
    let config = body
        .get("config")
        .cloned()
        .unwrap_or_else(|| current["config"].clone());
    validate_config(&schema, &config)?;
    let plugin_id = body
        .get("plugin_id")
        .and_then(Value::as_str)
        .or_else(|| body.get("kind").and_then(Value::as_str))
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| {
            current["plugin_id"]
                .as_str()
                .or_else(|| current["kind"].as_str())
                .expect("plugin id is always a string in db")
                .to_owned()
        });
    let name = body["name"].as_str().unwrap_or_else(|| {
        current["name"]
            .as_str()
            .expect("name is always a string in db")
    });
    let enabled = body["enabled"]
        .as_bool()
        .unwrap_or_else(|| current["enabled"].as_bool().unwrap_or(false));
    let now = qs_core::now_ts();
    local.conn().execute(
        "UPDATE sources SET plugin_id = ?1, kind = ?1, name = ?2, enabled = ?3,
                            config_schema = ?4, config = ?5, updated_at = ?6
         WHERE id = ?7",
        params![
            plugin_id,
            name,
            enabled as i64,
            schema.to_string(),
            config.to_string(),
            now,
            id
        ],
    )?;
    if let Some(reference) = store_credentials(local, id, body.get("credentials"), data_dir)? {
        local.conn().execute(
            "UPDATE sources SET credential_ref = ?1 WHERE id = ?2",
            params![reference, id],
        )?;
    }
    get(local, id)?.ok_or_else(|| not_found(id))
}

/// 启停（设备态；不产 changes/事件）。
pub fn set_enabled(local: &Db, id: &str, enabled: bool) -> Result<Value> {
    if get(local, id)?.is_none() {
        return Err(not_found(id));
    }
    local.conn().execute(
        "UPDATE sources SET enabled = ?1, updated_at = ?2 WHERE id = ?3",
        params![enabled as i64, qs_core::now_ts(), id],
    )?;
    get(local, id)?.ok_or_else(|| not_found(id))
}

/// 删除集成（设备库）：注册表行 + 游标 + 凭据文件一起清掉，`false` = 本来就不存在。
///
/// 已入库的 items/tasks 保留（历史不可变，ADR-0012 规则 5：注册表变更不产 changes/事件）。
pub fn delete(local: &Db, id: &str, data_dir: &Path) -> Result<bool> {
    let removed = local
        .conn()
        .execute("DELETE FROM sources WHERE id = ?1", [id])?;
    if removed == 0 {
        return Ok(false);
    }
    local
        .conn()
        .execute("DELETE FROM cursors WHERE source_id = ?1", [id])?;
    // 凭据文件按 id 命名（store_credentials），meta 里只存引用；删不到不算错。
    // id 来自服务端，只删凭据目录下的普通文件，挡掉 ../ 之类的路径。
    if id.contains('/') || id.contains('\\') || id.contains("..") {
        return Ok(true);
    }
    let path = creds_dir(data_dir).join(format!("{id}.json"));
    match fs::remove_file(&path) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(StoreError::Io(error)),
    }
    Ok(true)
}

/// 写回集成状态（测连/poll 用；只动 `status` 与 `updated_at`，不产 changes/事件）。
pub fn set_status(local: &Db, id: &str, status: &Value) -> Result<()> {
    let affected = local.conn().execute(
        "UPDATE sources SET status = ?1, updated_at = ?2 WHERE id = ?3",
        params![status.to_string(), qs_core::now_ts(), id],
    )?;
    if affected == 0 {
        return Err(not_found(id));
    }
    Ok(())
}

fn row_to_json(row: &rusqlite::Row<'_>) -> rusqlite::Result<Value> {
    let plugin_id: String = row.get("plugin_id")?;
    let kind: String = row.get("kind")?;
    // 旧行 plugin_id 为空时回落到 kind（migration 已回填，双保险）。
    let plugin_id = if plugin_id.is_empty() {
        kind
    } else {
        plugin_id
    };
    let config_schema: String = row.get("config_schema")?;
    let config: String = row.get("config")?;
    let status: String = row.get("status")?;
    Ok(json!({
        "id": row.get::<_, String>("id")?,
        "plugin_id": plugin_id,
        // 旧客户端只认 kind：对外保持 kind == 插件 id。
        "kind": plugin_id.clone(),
        "name": row.get::<_, String>("name")?,
        "enabled": row.get::<_, i64>("enabled")? != 0,
        "config_schema": serde_json::from_str(&config_schema).unwrap_or(Value::Null),
        "config": serde_json::from_str(&config).unwrap_or(Value::Null),
        "has_credential": row.get::<_, Option<String>>("credential_ref")?.is_some(),
        "status": serde_json::from_str(&status).unwrap_or(Value::Null),
        "created_at": row.get::<_, String>("created_at")?,
        "updated_at": row.get::<_, String>("updated_at")?,
    }))
}

// ---------- schema 子集校验（type/properties/required/enum/default/description/x-secret） ----------

fn validate_schema(schema: &Value) -> Result<()> {
    let Some(object) = schema.as_object() else {
        return Err(invalid_config(
            "config_schema must be an object",
            json!({ "field": "config_schema" }),
        ));
    };
    if object.get("type").and_then(Value::as_str) != Some("object") {
        return Err(invalid_config(
            "config_schema.type must be object",
            json!({ "field": "config_schema.type" }),
        ));
    }
    if let Some(properties) = object.get("properties") {
        let Some(properties) = properties.as_object() else {
            return Err(invalid_config(
                "config_schema.properties must be an object",
                json!({ "field": "config_schema.properties" }),
            ));
        };
        for (name, prop) in properties {
            let kind = prop["type"].as_str().unwrap_or_default();
            if !matches!(kind, "string" | "integer" | "number" | "boolean") {
                return Err(invalid_config(
                    format!("unsupported property type: {name}: {kind}"),
                    json!({ "field": format!("config_schema.properties.{name}.type") }),
                ));
            }
        }
    }
    if let Some(required) = object.get("required") {
        let Some(required) = required.as_array() else {
            return Err(invalid_config(
                "config_schema.required must be an array",
                json!({ "field": "config_schema.required" }),
            ));
        };
        let known = object
            .get("properties")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        for field in required {
            let Some(field) = field.as_str() else {
                return Err(invalid_config(
                    "config_schema.required entries must be strings",
                    json!({ "field": "config_schema.required" }),
                ));
            };
            if !known.contains_key(field) {
                return Err(invalid_config(
                    format!("required field not declared in properties: {field}"),
                    json!({ "field": format!("config_schema.required.{field}") }),
                ));
            }
        }
    }
    Ok(())
}

fn validate_config(schema: &Value, config: &Value) -> Result<()> {
    let Some(config) = config.as_object() else {
        return Err(invalid_config(
            "config must be an object",
            json!({ "field": "config" }),
        ));
    };
    let properties = schema["properties"]
        .as_object()
        .cloned()
        .unwrap_or_default();
    // 外部插件可以不带 schema：字段由插件自己校验，这里只保证是对象。
    if properties.is_empty() {
        return Ok(());
    }
    let allow_unknown = schema["x-allow-unknown"].as_bool().unwrap_or(false);
    for (key, value) in config {
        // 插件 schema 可声明 x-allow-unknown：扩展字段透传（ADR-0024）；
        // 用户自定义 schema 默认严格，避免拼写错误静默吞掉。
        let Some(property) = properties.get(key) else {
            if allow_unknown {
                continue;
            }
            return Err(invalid_config(
                format!("unknown config field: {key}"),
                json!({ "field": key }),
            ));
        };
        if property["x-secret"].as_bool().unwrap_or(false) {
            return Err(invalid_config(
                format!("secret field {key} must be sent via credentials, not config"),
                json!({ "field": key }),
            ));
        }
        if property["x-locator"].as_bool().unwrap_or(false) {
            return Err(invalid_config(
                format!("locator field {key} belongs to machine config, not source config"),
                json!({ "field": key }),
            ));
        }
        if !value_matches(property["type"].as_str().unwrap_or("string"), value) {
            return Err(invalid_config(
                format!("config field {key} has wrong type"),
                json!({ "field": key }),
            ));
        }
        if let Some(options) = properties[key]["enum"].as_array()
            && !options.contains(value)
        {
            return Err(invalid_config(
                format!("config field {key} not in enum"),
                json!({ "field": key, "allowed": options }),
            ));
        }
    }
    if let Some(required) = schema["required"].as_array() {
        for field in required.iter().filter_map(Value::as_str) {
            // 敏感字段走 credentials（不在 config），required 由测连的 needs_auth 兜底。
            if properties
                .get(field)
                .map(|prop| prop["x-secret"].as_bool().unwrap_or(false))
                .unwrap_or(false)
            {
                continue;
            }
            // 通用字段（ADR-0020）的值在 `integrations.common`，注册时不要求出现在源配置里；
            // 真正缺值由 adapter 在 fetch 前用合并后的配置校验。
            if properties
                .get(field)
                .map(|prop| prop["x-common"].as_bool().unwrap_or(false))
                .unwrap_or(false)
            {
                continue;
            }
            if properties
                .get(field)
                .map(|prop| prop["x-locator"].as_bool().unwrap_or(false))
                .unwrap_or(false)
            {
                continue;
            }
            if !config.contains_key(field) {
                return Err(invalid_config(
                    format!("missing required config field: {field}"),
                    json!({ "field": field }),
                ));
            }
        }
    }
    Ok(())
}

fn value_matches(kind: &str, value: &Value) -> bool {
    match kind {
        "string" => value.is_string(),
        "integer" => value.as_i64().is_some() || value.as_u64().is_some(),
        "number" => value.is_number(),
        "boolean" => value.is_boolean(),
        _ => true,
    }
}

// ---------- 凭据引用（只存引用；文件 0600） ----------

/// 读凭据明文（只在一次调用内存里活；调用方负责不回显、不落日志）。
pub fn read_credential(data_dir: &Path, id: &str) -> Result<Option<Value>> {
    if id.contains('/') || id.contains('\\') || id.contains("..") {
        return Ok(None);
    }
    let path = creds_dir(data_dir).join(format!("{id}.json"));
    let raw = match fs::read_to_string(&path) {
        Ok(raw) => raw,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(StoreError::Io(error)),
    };
    serde_json::from_str(&raw)
        .map(Some)
        .map_err(|error| internal(&format!("credential file is not valid JSON: {error}")))
}

fn store_credentials(
    local: &Db,
    id: &str,
    credentials: Option<&Value>,
    data_dir: &Path,
) -> Result<Option<String>> {
    let Some(credentials) = credentials else {
        return Ok(None);
    };
    let Some(secrets) = credentials.as_object() else {
        return Err(invalid_config(
            "credentials must be an object",
            json!({ "field": "credentials" }),
        ));
    };
    if secrets.is_empty() {
        return Ok(None);
    }
    let schema: String = local
        .conn()
        .query_row(
            "SELECT config_schema FROM sources WHERE id = ?1",
            [id],
            |row| row.get(0),
        )
        .optional()?
        .unwrap_or_else(|| "{}".to_owned());
    let schema: Value = serde_json::from_str(&schema).unwrap_or_else(|_| json!({}));
    let secret_properties: Vec<&str> = schema["properties"]
        .as_object()
        .map(|props| {
            props
                .iter()
                .filter(|(_, prop)| prop["x-secret"].as_bool().unwrap_or(false))
                .map(|(name, _)| name.as_str())
                .collect()
        })
        .unwrap_or_default();
    for key in secrets.keys() {
        // 外部插件没有 schema 时不限制键名，只要求值是字符串。
        if !secret_properties.is_empty() && !secret_properties.contains(&key.as_str()) {
            return Err(invalid_config(
                format!("unknown credential field: {key}"),
                json!({ "field": format!("credentials.{key}") }),
            ));
        }
        if !secrets[key].is_string() {
            return Err(invalid_config(
                format!("credential field {key} must be a string"),
                json!({ "field": format!("credentials.{key}") }),
            ));
        }
    }

    let dir = creds_dir(data_dir);
    fs::create_dir_all(&dir).map_err(StoreError::Io)?;
    let path = dir.join(format!("{id}.json"));
    // 编辑表单「留空保持不变」：只传了部分凭据字段时，与已保存文件合并而不是整文件覆盖。
    let mut merged = fs::read_to_string(&path)
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .and_then(|value| value.as_object().cloned())
        .unwrap_or_default();
    for (key, value) in secrets {
        merged.insert(key.clone(), value.clone());
    }
    let body = Value::Object(merged);
    fs::write(&path, body.to_string()).map_err(StoreError::Io)?;
    // 0600：只有当前用户可读（ADR-0012 N2）。
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).map_err(StoreError::Io)?;
    }
    Ok(Some(format!("file:{}", path.display())))
}

fn required_str(body: &Value, field: &str) -> Result<String> {
    body[field]
        .as_str()
        .map(str::to_owned)
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| invalid_config(format!("missing field: {field}"), json!({ "field": field })))
}

fn invalid_config(message: impl Into<String>, details: Value) -> StoreError {
    StoreError::Core(QsError::with_details(
        ErrorCode::InvalidConfig,
        message,
        details,
    ))
}

fn not_found(id: &str) -> StoreError {
    StoreError::Core(QsError::with_details(
        ErrorCode::NotFound,
        "integration not found",
        json!({ "entity": "integration", "id": id }),
    ))
}

fn internal(message: &str) -> StoreError {
    StoreError::Core(QsError::new(ErrorCode::InternalError, message))
}

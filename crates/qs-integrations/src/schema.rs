//! 配置 schema 子集校验（ADR-0012：`type/properties/required/enum/default/description/x-secret`）。
//!
//! 刻意不依赖 `qs-store`：适配层不许持有存储库类型（ci/check-deps.sh 的分层规则）。
//! 语义与 `qs-store::sources` 的校验保持一致；新增 property 类型必须两边同时改，
//! 否则配置页渲染得出来、保存却被拒。ADR-0016 记录了这个重复的代价。

use serde_json::Value;

use crate::error::AdapterError;

/// 校验 schema 本身合法（集成注册/测试时用）。
pub fn validate_schema(schema: &Value) -> Result<(), AdapterError> {
    let Some(object) = schema.as_object() else {
        return Err(AdapterError::config("config_schema must be an object"));
    };
    if object.get("type").and_then(Value::as_str) != Some("object") {
        return Err(AdapterError::config("config_schema.type must be object"));
    }
    if let Some(properties) = object.get("properties") {
        let Some(properties) = properties.as_object() else {
            return Err(AdapterError::config(
                "config_schema.properties must be an object",
            ));
        };
        for (name, prop) in properties {
            let kind = prop["type"].as_str().unwrap_or_default();
            if !matches!(kind, "string" | "integer" | "number" | "boolean") {
                return Err(AdapterError::config(format!(
                    "unsupported property type: {name}: {kind}"
                )));
            }
        }
    }
    if let Some(required) = object.get("required") {
        let Some(required) = required.as_array() else {
            return Err(AdapterError::config(
                "config_schema.required must be an array",
            ));
        };
        let known = object
            .get("properties")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        for field in required {
            let Some(field) = field.as_str() else {
                return Err(AdapterError::config(
                    "config_schema.required entries must be strings",
                ));
            };
            if !known.contains_key(field) {
                return Err(AdapterError::config(format!(
                    "required field not declared in properties: {field}"
                )));
            }
        }
    }
    Ok(())
}

/// 校验配置值符合 schema：拒绝未知字段、类型不符、枚举不符、缺必填。
///
/// 敏感字段（`x-secret: true`）不进 `config`（ADR-0012 规则 2），出现即报错；
/// 其「必填」由测连的 `needs_auth` 兜底，因此这里跳过 required 检查。
pub fn validate_config(schema: &Value, config: &Value) -> Result<(), AdapterError> {
    let Some(config) = config.as_object() else {
        return Err(AdapterError::config("config must be an object"));
    };
    let properties = schema["properties"]
        .as_object()
        .cloned()
        .unwrap_or_default();
    for (key, value) in config {
        let Some(prop) = properties.get(key) else {
            return Err(AdapterError::config(format!("unknown config field: {key}")));
        };
        if prop["x-secret"].as_bool().unwrap_or(false) {
            return Err(AdapterError::config(format!(
                "secret field {key} must be sent via credentials, not config"
            )));
        }
        if !value_matches(prop["type"].as_str().unwrap_or("string"), value) {
            return Err(AdapterError::config(format!(
                "config field {key} has wrong type"
            )));
        }
        if let Some(options) = prop["enum"].as_array()
            && !options.contains(value)
        {
            return Err(AdapterError::config(format!(
                "config field {key} not in enum"
            )));
        }
    }
    if let Some(required) = schema["required"].as_array() {
        for field in required.iter().filter_map(Value::as_str) {
            let is_secret = properties
                .get(field)
                .map(|prop| prop["x-secret"].as_bool().unwrap_or(false))
                .unwrap_or(false);
            if is_secret {
                continue;
            }
            if !config.contains_key(field) {
                let hint = properties
                    .get(field)
                    .filter(|prop| prop["x-common"].as_bool().unwrap_or(false))
                    .map(|_| "（通用配置里也没配）")
                    .unwrap_or("");
                return Err(AdapterError::config(format!(
                    "missing required config field: {field}{hint}"
                )));
            }
        }
    }
    Ok(())
}

/// schema 里声明为敏感（`x-secret: true`）的字段名。
pub fn secret_fields(schema: &Value) -> Vec<String> {
    schema["properties"]
        .as_object()
        .map(|props| {
            props
                .iter()
                .filter(|(_, prop)| prop["x-secret"].as_bool().unwrap_or(false))
                .map(|(name, _)| name.clone())
                .collect()
        })
        .unwrap_or_default()
}

/// 是否声明了敏感字段（测连据此判断「凭据未配置」）。
pub fn requires_secret(schema: &Value) -> bool {
    !secret_fields(schema).is_empty()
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

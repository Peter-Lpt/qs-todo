//! 配置 schema：JSON Schema 子集（type/properties/required/enum/default + x-secret/x-locator）。
//!
//! 职责边界（ADR-0021/ADR-0023）：
//! - 插件 schema 是唯一事实源；这里只做**形状/类型/枚举/必填**校验，不解释业务字段；
//! - `x-secret` 字段不进 config（凭据只走凭据通道），required 校验时跳过；
//! - `x-locator` 字段属于机器层：源实例配置里出现即报错，机器层由内核合并后按普通字段校验。

use serde_json::{Map, Value, json};

use crate::error::AdapterError;

/// 机器层 locator 字段描述（GUI 渲染 + 启动自检用）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocatorField {
    /// 字段名（同时也是 manifest.requires.locator 的键）。
    pub name: String,
    /// 展示名。
    pub title: String,
    /// 说明。
    pub description: Option<String>,
    /// 默认值（通常是解释器名，如 `python3`）。
    pub default: Option<String>,
}

/// 校验 schema 自身是否合法（插件加载时调用）。
pub fn validate_schema(schema: &Value) -> Result<(), AdapterError> {
    let object = as_object(schema, "schema")?;
    match object.get("type").and_then(Value::as_str) {
        Some("object") => {}
        _ => return Err(AdapterError::config("schema.type 必须是 object")),
    }
    let properties = match object.get("properties") {
        Some(properties) => as_object(properties, "schema.properties")?,
        None => return Err(AdapterError::config("schema 缺少 properties")),
    };
    for (name, property) in properties {
        let property = as_object(property, &format!("properties.{name}"))?;
        let kind = property.get("type").and_then(Value::as_str);
        if !matches!(kind, Some("string" | "integer" | "number" | "boolean")) {
            return Err(AdapterError::config(format!(
                "properties.{name}.type 只支持 string/integer/number/boolean"
            )));
        }
        if let Some(enum_values) = property.get("enum") {
            let values = enum_values.as_array().ok_or_else(|| {
                AdapterError::config(format!("properties.{name}.enum 必须是数组"))
            })?;
            if values.is_empty() {
                return Err(AdapterError::config(format!(
                    "properties.{name}.enum 不能为空"
                )));
            }
        }
        if let Some(default) = property.get("default")
            && !value_matches(&Value::Object(property.clone()), default)
        {
            return Err(AdapterError::config(format!(
                "properties.{name}.default 与 type 不一致"
            )));
        }
        if let Some(flag) = property.get("x-secret")
            && !flag.is_boolean()
        {
            return Err(AdapterError::config(format!(
                "properties.{name}.x-secret 必须是布尔值"
            )));
        }
        if let Some(flag) = property.get("x-locator")
            && !flag.is_boolean()
        {
            return Err(AdapterError::config(format!(
                "properties.{name}.x-locator 必须是布尔值"
            )));
        }
    }
    if let Some(required) = object.get("required") {
        let required = required
            .as_array()
            .ok_or_else(|| AdapterError::config("schema.required 必须是数组"))?;
        for field in required {
            let name = field
                .as_str()
                .ok_or_else(|| AdapterError::config("schema.required 元素必须是字符串"))?;
            if !properties.contains_key(name) {
                return Err(AdapterError::config(format!(
                    "required 里的 {name} 不在 properties 中"
                )));
            }
        }
    }
    Ok(())
}

/// schema 默认值（只收 properties 里声明了 default 的键）。
pub fn defaults(schema: &Value) -> Value {
    let mut out = Map::new();
    let Some(properties) = schema.get("properties").and_then(Value::as_object) else {
        return Value::Object(out);
    };
    for (name, property) in properties {
        if let Some(default) = property.get("default") {
            out.insert(name.clone(), default.clone());
        }
    }
    Value::Object(out)
}

/// 声明为凭据的字段。
pub fn secret_fields(schema: &Value) -> Vec<String> {
    let Some(properties) = schema.get("properties").and_then(Value::as_object) else {
        return Vec::new();
    };
    properties
        .iter()
        .filter(|(_, property)| is_true(property, "x-secret"))
        .map(|(name, _)| name.clone())
        .collect()
}

/// 是否需要凭据。
pub fn requires_secret(schema: &Value) -> bool {
    !secret_fields(schema).is_empty()
}

/// 声明为机器层路径的字段。
pub fn locator_fields(schema: &Value) -> Vec<LocatorField> {
    let Some(properties) = schema.get("properties").and_then(Value::as_object) else {
        return Vec::new();
    };
    properties
        .iter()
        .filter(|(_, property)| is_true(property, "x-locator"))
        .map(|(name, property)| LocatorField {
            name: name.clone(),
            title: property
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or(name)
                .to_owned(),
            description: property
                .get("description")
                .and_then(Value::as_str)
                .map(str::to_owned),
            default: property
                .get("default")
                .and_then(Value::as_str)
                .map(str::to_owned),
        })
        .collect()
}

/// 校验「源实例层」配置：在 [`validate_config`] 基础上拒收 `x-locator` 字段。
pub fn validate_source(schema: &Value, config: &Value) -> Result<(), AdapterError> {
    validate_config(schema, config)?;
    let Some(properties) = schema.get("properties").and_then(Value::as_object) else {
        return Ok(());
    };
    if let Some(object) = config.as_object() {
        for (name, property) in properties {
            if is_true(property, "x-locator") && object.contains_key(name) {
                return Err(AdapterError::config(format!(
                    "配置项 {name} 是本机路径，必须写进 machine.json 的 locators，不能进项目/源配置"
                )));
            }
        }
    }
    Ok(())
}

/// 校验配置（合并后的 effective config）。
///
/// 规则：未知键拒绝；`x-secret` 不得出现在 config；类型/enum 匹配；required 跳过 `x-secret`
/// 与空字符串（空串按未填处理，错误信息指向字段名）。
pub fn validate_config(schema: &Value, config: &Value) -> Result<(), AdapterError> {
    let schema_object = as_object(schema, "schema")?;
    let properties = schema_object
        .get("properties")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let object = config
        .as_object()
        .ok_or_else(|| AdapterError::config("配置必须是 JSON object"))?;

    // 未知键不报错：新版插件/配置里的扩展字段要能透传（ADR-0024）。
    for (name, property) in &properties {
        if is_true(property, "x-secret") && object.contains_key(name) {
            return Err(AdapterError::config(format!(
                "配置项 {name} 是凭据，不能写进配置（用凭据接口/凭据文件）"
            )));
        }
        let Some(value) = object.get(name) else {
            continue;
        };
        if value.is_null() || value.as_str().is_some_and(str::is_empty) {
            continue;
        }
        if !value_matches(property, value) {
            return Err(AdapterError::config(format!(
                "配置项 {name} 类型不匹配（期望 {}）",
                property
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown")
            )));
        }
    }
    if let Some(required) = schema_object.get("required").and_then(Value::as_array) {
        for field in required {
            let Some(name) = field.as_str() else { continue };
            let property = properties.get(name);
            // 凭据（x-secret）、本机路径（x-locator）、通用值（x-common）都不要求出现在源配置里。
            if property.is_some_and(|p| {
                is_true(p, "x-secret") || is_true(p, "x-locator") || is_true(p, "x-common")
            }) {
                continue;
            }
            let filled = object.get(name).is_some_and(|value| {
                !value.is_null() && !value.as_str().is_some_and(str::is_empty)
            });
            if !filled {
                return Err(AdapterError::config(format!("缺少必填配置项 {name}")));
            }
        }
    }
    Ok(())
}

fn as_object<'a>(value: &'a Value, what: &str) -> Result<&'a Map<String, Value>, AdapterError> {
    value
        .as_object()
        .ok_or_else(|| AdapterError::config(format!("{what} 必须是 object")))
}

fn is_true(property: &Value, key: &str) -> bool {
    property.get(key).and_then(Value::as_bool).unwrap_or(false)
}

fn value_matches(property: &Value, value: &Value) -> bool {
    let kind = property.get("type").and_then(Value::as_str).unwrap_or("");
    let type_ok = match kind {
        "string" => value.is_string(),
        "integer" => value.is_i64() || value.is_u64(),
        "number" => value.is_number(),
        "boolean" => value.is_boolean(),
        _ => false,
    };
    if !type_ok {
        return false;
    }
    if let Some(enum_values) = property.get("enum").and_then(Value::as_array) {
        return enum_values.contains(value);
    }
    true
}

/// 把单值配置对象转成字符串（供 GUI/日志用，非敏感）。
pub fn scalar_to_string(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Bool(flag) => flag.to_string(),
        Value::Number(number) => number.to_string(),
        other => other.to_string(),
    }
}

/// 机器层覆盖：只允许 `x-locator` 字段（其他键被忽略，返回被忽略的键）。
pub fn merge_locators(
    schema: &Value,
    config: &mut Value,
    locators: &crate::plugin::Locators,
) -> Vec<String> {
    let mut ignored = Vec::new();
    let Some(properties) = schema.get("properties").and_then(Value::as_object) else {
        return ignored;
    };
    let Some(object) = config.as_object_mut() else {
        return ignored;
    };
    for (name, property) in properties {
        if !is_true(property, "x-locator") {
            continue;
        }
        let value = locators
            .get(name)
            .map(String::as_str)
            .filter(|text| !text.trim().is_empty())
            .or_else(|| property.get("default").and_then(Value::as_str))
            .filter(|text| !text.trim().is_empty());
        if let Some(value) = value {
            object.insert(name.clone(), json!(value));
        }
    }
    for key in locators.keys() {
        if !properties.get(key).is_some_and(|p| is_true(p, "x-locator")) {
            ignored.push(key.clone());
        }
    }
    ignored
}

#[cfg(test)]
mod tests {
    use super::*;

    fn schema() -> Value {
        json!({
            "type": "object",
            "properties": {
                "a": { "type": "string" },
                "n": { "type": "integer", "default": 3 },
                "mode": { "type": "string", "enum": ["x", "y"] },
                "token": { "type": "string", "x-secret": true },
                "script": { "type": "string", "x-locator": true, "default": "py" }
            },
            "required": ["a", "token"]
        })
    }

    #[test]
    fn validates_source_layer() {
        validate_source(&schema(), &json!({ "a": "v" })).expect("token 是凭据，跳过 required");
        assert!(validate_source(&schema(), &json!({ "a": "v", "token": "t" })).is_err());
        assert!(validate_source(&schema(), &json!({ "a": "v", "script": "/x" })).is_err());
        validate_source(&schema(), &json!({ "a": "v", "unknown": 1 }))
            .expect("未知键透传（ADR-0024）");
        assert!(validate_source(&schema(), &json!({ "a": "v", "mode": "z" })).is_err());
        assert!(validate_source(&schema(), &json!({})).is_err());
    }

    #[test]
    fn merges_locators_only_for_x_locator_fields() {
        let mut config = json!({ "a": "v" });
        let locators = crate::plugin::Locators::from([
            ("script".to_owned(), "python3".to_owned()),
            ("a".to_owned(), "evil".to_owned()),
        ]);
        let ignored = merge_locators(&schema(), &mut config, &locators);
        assert_eq!(config["script"], "python3");
        assert_eq!(config["a"], "v");
        assert_eq!(ignored, vec!["a".to_owned()]);
    }

    #[test]
    fn lists_locator_and_secret_fields() {
        assert_eq!(secret_fields(&schema()), vec!["token".to_owned()]);
        let locators = locator_fields(&schema());
        assert_eq!(locators.len(), 1);
        assert_eq!(locators[0].name, "script");
        assert_eq!(locators[0].default.as_deref(), Some("py"));
        assert_eq!(defaults(&schema())["n"], 3);
    }
}

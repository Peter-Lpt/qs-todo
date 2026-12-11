//! 配置值与凭据容器。
//!
//! 配置（`sources.config`）只放非敏感值（URL/项目/分页/超时）；凭据（token）由调用方
//! 在运行时注入（ADR-0012 规则 2），adapter 只接受内存中的 `Credentials`，永不落盘、永不打印。

use std::collections::BTreeMap;
use std::fmt;

use serde_json::Value;

use crate::error::AdapterError;

/// 非敏感配置（`sources.config` 的 JSON object 原样传入）。
pub type Config = Value;

/// 运行时凭据（`credential_ref` 解析后的明文，只在内存里活一次调用）。
#[derive(Clone, PartialEq, Eq)]
pub struct Credentials {
    entries: BTreeMap<String, String>,
}

impl Credentials {
    /// 从 JSON object 构造；值必须是字符串（ADR-0012 凭据只存字符串）。
    pub fn from_json(value: &Value) -> Result<Self, AdapterError> {
        let Some(object) = value.as_object() else {
            return Err(AdapterError::config("credentials must be an object"));
        };
        let mut entries = BTreeMap::new();
        for (key, value) in object {
            let Some(text) = value.as_str() else {
                return Err(AdapterError::config(format!(
                    "credential field {key} must be a string"
                )));
            };
            entries.insert(key.clone(), text.to_owned());
        }
        Ok(Self { entries })
    }

    /// 从键值对构造（测试/调用方直接注入）。
    pub fn from_pairs<K, V>(pairs: impl IntoIterator<Item = (K, V)>) -> Self
    where
        K: Into<String>,
        V: Into<String>,
    {
        Self {
            entries: pairs
                .into_iter()
                .map(|(key, value)| (key.into(), value.into()))
                .collect(),
        }
    }

    /// 取一个凭据字段。
    pub fn get(&self, field: &str) -> Option<&str> {
        self.entries.get(field).map(String::as_str)
    }

    /// 是否为空（没存过凭据）。
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// 字段名列表（不含值；用于校验未知字段，可安全日志）。
    pub fn field_names(&self) -> Vec<&str> {
        self.entries.keys().map(String::as_str).collect()
    }
}

impl fmt::Debug for Credentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // 永远不打印值：日志/错误里出现 token 即泄露（ADR-0012 N2）。
        write!(f, "Credentials(<{} fields redacted>)", self.entries.len())
    }
}

/// 取必填字符串配置字段。
pub fn require_string(config: &Config, field: &str) -> Result<String, AdapterError> {
    let value = config[field]
        .as_str()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| AdapterError::config(format!("missing string config field: {field}")))?;
    Ok(value.to_owned())
}

/// 取可选字符串配置字段（缺省用 `default`）。
pub fn string_or(config: &Config, field: &str, default: &str) -> String {
    config[field]
        .as_str()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or(default)
        .to_owned()
}

/// 取整数配置字段；缺省用 `default`，类型不符报配置错。
pub fn integer_or(config: &Config, field: &str, default: i64) -> Result<i64, AdapterError> {
    match config.get(field) {
        None | Some(Value::Null) => Ok(default),
        Some(value) => value
            .as_i64()
            .ok_or_else(|| AdapterError::config(format!("config field {field} must be integer"))),
    }
}

/// 取必填整数配置字段。
pub fn require_integer(config: &Config, field: &str) -> Result<i64, AdapterError> {
    config[field]
        .as_i64()
        .ok_or_else(|| AdapterError::config(format!("missing integer config field: {field}")))
}

/// 把整数夹到闭区间（schema 的 enum 表达不了范围，范围约束只能代码兜底）。
pub fn clamp(value: i64, min: i64, max: i64) -> i64 {
    value.clamp(min, max)
}

impl Credentials {
    /// 序列化给外部 command 插件（只经 stdin，不落盘）。
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::Value::Object(
            self.entries
                .iter()
                .map(|(key, value)| (key.clone(), serde_json::Value::String(value.clone())))
                .collect(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn credentials_debug_never_leaks_values() {
        let credentials = Credentials::from_pairs([("token", "glpat-super-secret")]);
        let debug = format!("{credentials:?}");
        assert!(!debug.contains("glpat"));
        assert!(debug.contains("1 fields redacted"));
    }

    #[test]
    fn credentials_reject_non_string_values() {
        let error = Credentials::from_json(&json!({ "token": 42 })).expect_err("must reject");
        assert_eq!(error.kind, crate::error::FailureKind::Config);
    }

    #[test]
    fn credentials_serialize_without_debug_leak() {
        let credentials = Credentials::from_pairs([("token", "t")]);
        assert_eq!(credentials.to_json(), json!({ "token": "t" }));
    }
}

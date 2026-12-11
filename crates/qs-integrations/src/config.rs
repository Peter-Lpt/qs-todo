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

// ---------------------------------------------------------------------------
// 集成通用配置（项目配置 `integrations.common`）
// ---------------------------------------------------------------------------

/// 通用配置键 → 适配器字段名；`None` 表示该 kind 不吃这个键。
///
/// 用语义键（如 `pif_script`）而不是字段名，是因为禅道 Bug 与 PIF 的脚本在各自源里都叫
/// `script`，而通用段里必须能分开配。
pub fn common_merge_keys(kind: &str) -> &'static [(&'static str, &'static str)] {
    match kind {
        "pif" => &[
            ("timeout_ms", "timeout_ms"),
            ("python", "python"),
            ("pif_script", "script"),
        ],
        "zentao_bugs" => &[
            ("timeout_ms", "timeout_ms"),
            ("python", "python"),
            ("zentao_bugs_script", "script"),
        ],
        "wps" => &[
            ("timeout_ms", "timeout_ms"),
            ("python", "python"),
            ("wps_cli", "cli"),
            ("wps_resolve_script", "resolve_script"),
        ],
        _ => &[("timeout_ms", "timeout_ms")],
    }
}

/// 通用配置的 schema（GUI 的「集成通用配置」区直接渲染这几个字段）。
///
/// 标 `x-common` 的字段同样出现在各 adapter 的 schema 里：GUI 用这个标记把
/// 它们在「单个源」表单里隐藏，值统一从通用段来。
pub fn common_schema() -> Value {
    serde_json::json!({
        "type": "object",
        "properties": {
            "timeout_ms": {
                "type": "integer",
                "title": "调用超时（毫秒）",
                "default": 10000,
                "x-common": true,
                "description": "HTTP 请求与本机命令的超时上限；单个源里显式配了就以源为准。"
            },
            "python": {
                "type": "string",
                "title": "python3 解释器",
                "default": "python3",
                "x-common": true,
                "description": "本机脚本（PIF / 禅道 / WPS）统一用它执行。"
            },
            "pif_script": {
                "type": "string",
                "title": "PIF 拉取脚本",
                "x-common": true,
                "description": "AWS PIF 的 python 脚本路径。"
            },
            "zentao_bugs_script": {
                "type": "string",
                "title": "禅道 Bug 脚本",
                "x-common": true,
                "description": "「我的 Bug」的 python 脚本路径。"
            },
            "wps_cli": {
                "type": "string",
                "title": "WPS CLI 路径",
                "x-common": true,
                "description": "wps365 命令行可执行文件路径。"
            },
            "wps_resolve_script": {
                "type": "string",
                "title": "WPS 解析脚本",
                "x-common": true,
                "description": "把分享链接解析成文档 id 的脚本路径。"
            }
        }
    })
}

/// 通用配置的默认值（只取显式写了 `default` 的键）。
pub fn common_defaults() -> Value {
    let schema = common_schema();
    let mut defaults = serde_json::Map::new();
    if let Some(properties) = schema["properties"].as_object() {
        for (key, spec) in properties {
            if let Some(default) = spec.get("default") {
                defaults.insert(key.clone(), default.clone());
            }
        }
    }
    Value::Object(defaults)
}

/// 把通用配置合并进某个源的配置：源里显式的（非空）值优先，其余由通用段补齐。
///
/// 合并发生在 fetch/test 之前，adapter 仍然只看一份完整配置，不需要知道通用段存在。
pub fn merge_common(kind: &str, config: &Value, common: &Value) -> Value {
    let mut merged = config.as_object().cloned().unwrap_or_default();
    for (common_key, field) in common_merge_keys(kind) {
        if merged.get(*field).is_some_and(|value| !is_blank(value)) {
            continue;
        }
        if let Some(value) = common.get(*common_key).filter(|value| !is_blank(value)) {
            merged.insert((*field).to_owned(), value.clone());
        }
    }
    Value::Object(merged)
}

/// 把源配置里的通用字段上移进 `common`，返回剩余的专有配置（生成项目配置文件时用）。
///
/// 通用段已有的键不覆盖；多个源取值不同时只有第一个源的取值会被上移，
/// 其余源保留自己的字段，行为不变。
pub fn hoist_common(
    kind: &str,
    config: &Value,
    common: &mut serde_json::Map<String, Value>,
) -> Value {
    let mut remaining = config.as_object().cloned().unwrap_or_default();
    for (common_key, field) in common_merge_keys(kind) {
        if common.contains_key(*common_key) {
            continue;
        }
        let Some(value) = remaining.get(*field).filter(|value| !is_blank(value)) else {
            continue;
        };
        common.insert((*common_key).to_owned(), value.clone());
        remaining.remove(*field);
    }
    Value::Object(remaining)
}

fn is_blank(value: &Value) -> bool {
    match value {
        Value::Null => true,
        Value::String(text) => text.trim().is_empty(),
        _ => false,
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
    fn common_merge_lets_source_override() {
        let common = json!({ "timeout_ms": 20000, "python": "python3", "pif_script": "/s/a.py" });
        let config = json!({ "state": "待办", "timeout_ms": 5000 });
        let merged = merge_common("pif", &config, &common);
        assert_eq!(merged["timeout_ms"], json!(5000));
        assert_eq!(merged["python"], json!("python3"));
        assert_eq!(merged["script"], json!("/s/a.py"));
        assert_eq!(merged["state"], json!("待办"));

        let blank = json!({ "script": "  " });
        let merged = merge_common("pif", &blank, &common);
        assert_eq!(merged["script"], json!("/s/a.py"), "空白值视为未配置");
    }

    #[test]
    fn common_merge_keys_are_shared_across_scripts() {
        let common = json!({ "pif_script": "/pif.py", "zentao_bugs_script": "/bugs.py" });
        let pif = merge_common("pif", &json!({}), &common);
        let bugs = merge_common("zentao_bugs", &json!({}), &common);
        assert_eq!(pif["script"], json!("/pif.py"));
        assert_eq!(bugs["script"], json!("/bugs.py"));

        let zentao = merge_common("zentao", &json!({}), &common);
        assert!(zentao.get("script").is_none(), "REST 类源不吃脚本键");
        assert!(zentao.get("timeout_ms").is_none());
    }

    #[test]
    fn hoist_common_moves_fields_out_of_source() {
        let mut common = serde_json::Map::new();
        let config = json!({ "python": "python3", "cli": "/bin/wps365", "link": "https://x" });
        let remaining = hoist_common("wps", &config, &mut common);
        assert_eq!(remaining, json!({ "link": "https://x" }));
        assert_eq!(common["python"], json!("python3"));
        assert_eq!(common["wps_cli"], json!("/bin/wps365"));
        assert!(
            common.get("wps_resolve_script").is_none(),
            "未配置的键不写入"
        );

        let config = json!({ "resolve_script": "/r.py" });
        let remaining = hoist_common("wps", &config, &mut common);
        assert_eq!(remaining, json!({}));
        assert_eq!(common["wps_cli"], json!("/bin/wps365"));
        assert_eq!(common["wps_resolve_script"], json!("/r.py"));

        let again = hoist_common("wps", &json!({ "cli": "/other" }), &mut common);
        assert_eq!(again, json!({ "cli": "/other" }), "通用段已有的键不覆盖");
    }

    #[test]
    fn common_schema_defaults_match_schema() {
        let schema = common_schema();
        for key in ["timeout_ms", "python", "pif_script", "zentao_bugs_script"] {
            assert_eq!(
                schema["properties"][key]["x-common"],
                json!(true),
                "{key} 必须标 x-common"
            );
        }
        let defaults = common_defaults();
        assert_eq!(defaults["timeout_ms"], json!(10000));
        assert!(
            defaults.get("pif_script").is_none(),
            "没有 default 的键不出现"
        );
    }

    #[test]
    fn integer_or_defaults_and_rejects_wrong_type() {
        let config = json!({});
        assert_eq!(integer_or(&config, "per_page", 20).expect("default"), 20);
        let config = json!({ "per_page": "20" });
        assert!(integer_or(&config, "per_page", 20).is_err());
        let config = json!({ "per_page": 50 });
        assert_eq!(integer_or(&config, "per_page", 20).expect("value"), 50);
    }
}

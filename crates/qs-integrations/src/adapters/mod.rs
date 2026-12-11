//! 内置 adapter 实现。
//!
//! 每个 adapter 一个文件；只做「拼请求 → 解析 → 映射 canonical item → 推进 cursor」。
//! 字段来源必须在注释里标官方文档 URL（不许编造未核实字段）。

pub mod bridge;
pub mod gitlab;
pub mod pif;
pub mod wps;
pub mod zentao;
pub mod zentao_bugs;

use std::sync::{Arc, OnceLock};
use std::time::Duration;

use serde_json::{Value, json};

use crate::config::{Config, clamp, integer_or};
use crate::error::AdapterError;
use crate::http::{HttpConfig, ReqwestTransport, Transport};
use crate::item::{CanonicalItem, DroppedItem};

/// 默认单次 HTTP 超时（ADR-0011：适配器单次运行 ≤30s，HTTP 留 10s 余量）。
pub const DEFAULT_TIMEOUT_MS: i64 = 10_000;
/// 超时下限（测试要能快速触发超时，同时不至于把请求当必失败）。
pub const MIN_TIMEOUT_MS: i64 = 100;
/// 超时上限（ADR-0011 单次 ≤30s）。
pub const MAX_TIMEOUT_MS: i64 = 30_000;

/// 从配置读超时并夹到 [100ms, 30s]。
pub(crate) fn http_timeout(config: &Config) -> Result<Duration, AdapterError> {
    let ms = integer_or(config, "timeout_ms", DEFAULT_TIMEOUT_MS)?;
    Ok(Duration::from_millis(
        clamp(ms, MIN_TIMEOUT_MS, MAX_TIMEOUT_MS) as u64,
    ))
}

/// 解析外部命令路径：配置值（界面填的） > 环境变量 > 明确报错。
///
/// 命令真正的执行在 `bridge::run`，`~` 前缀在那里展开（`Command` 不经过 shell）。
pub(crate) fn external_path(
    config: &Config,
    field: &str,
    env: &str,
) -> Result<String, AdapterError> {
    external_path_or(config, field, std::env::var(env).ok().as_deref(), env)
}

/// `external_path` 的纯函数版本（单测用它，不碰真实进程环境）。
fn external_path_or(
    config: &Config,
    field: &str,
    env_value: Option<&str>,
    env: &str,
) -> Result<String, AdapterError> {
    if let Some(value) = config
        .get(field)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        return Ok(value.to_owned());
    }
    if let Some(value) = env_value.map(str::trim).filter(|value| !value.is_empty()) {
        return Ok(value.to_owned());
    }
    Err(AdapterError::config(format!(
        "未配置 {field}（外部命令路径）：请在集成配置里填写，或设置环境变量 {env}；两者都缺无法执行（支持 ~ 展开）"
    )))
}

/// 三份本机 CLI 桥接 schema 共用的 `python` 字段。
pub(crate) fn python_property() -> Value {
    json!({
        "type": "string",
        "x-common": true,
        "description": "Python 解释器（脚本用标准库，python3 即可）",
        "default": "python3"
    })
}

/// 三份 schema 共用的 `timeout_ms` 字段；`hint` 描述单次调用的语义。
pub(crate) fn timeout_property(default: i64, hint: &str) -> Value {
    json!({
        "type": "integer",
        "x-common": true,
        "description": format!("{hint}（毫秒），默认 {default}，夹到 [100, 30000]"),
        "default": default
    })
}

/// 外部命令路径字段：默认留空，运行时回落到环境变量；两者都缺时报配置错。
pub(crate) fn external_path_property(hint: &str, env: &str) -> Value {
    json!({
        "type": "string",
        "x-common": true,
        "description": format!("{hint}：留空读环境变量 {env}；两者都缺则报配置错（支持 ~ 展开）"),
        "default": ""
    })
}

/// 进程级共享传输层：`reqwest::blocking::Client` 自带 tokio runtime，
/// 若在异步上下文中析构会 panic（"Cannot drop a runtime ..."），因此只建一次、永不析构。
static SHARED_TRANSPORT: OnceLock<Arc<dyn Transport>> = OnceLock::new();

/// 取传输层：测试注入优先，否则复用进程级共享的 `reqwest`（避免每次轮询重建并触发析构 panic）。
pub(crate) fn transport(
    bound: &Option<Arc<dyn Transport>>,
) -> Result<Arc<dyn Transport>, AdapterError> {
    if let Some(transport) = bound {
        return Ok(transport.clone());
    }
    if let Some(shared) = SHARED_TRANSPORT.get() {
        return Ok(shared.clone());
    }
    let built: Arc<dyn Transport> = Arc::new(
        ReqwestTransport::new(&HttpConfig::default()).map_err(|err| {
            AdapterError::config(format!("HTTP 客户端初始化失败: {}", err.message))
        })?,
    );
    // 并发首建时可能有人先 set：以先到者为准。
    let _ = SHARED_TRANSPORT.set(built.clone());
    Ok(SHARED_TRANSPORT.get().cloned().unwrap_or(built))
}

/// 把上游状态码映射为失败态（ADR-0012：401/403 → needs_auth；404 → 配置错；5xx/429 → 可重试）。
pub(crate) fn classify_status(service: &str, status: u16) -> AdapterError {
    match status {
        401 => AdapterError::needs_auth(format!("{service} 返回 401：token 无效或已过期")),
        403 => AdapterError::needs_auth(format!("{service} 返回 403：token 权限不足或被禁用")),
        404 => AdapterError::config(format!(
            "{service} 返回 404：base_url/项目 id 可能不对，或 token 无权限"
        )),
        429 => AdapterError::retryable(format!("{service} 返回 429：触发限流，稍后重试")),
        status if (500..600).contains(&status) => {
            AdapterError::retryable(format!("{service} 返回 {status}：服务端错误，可重试"))
        }
        status if (400..500).contains(&status) => {
            AdapterError::config(format!("{service} 返回 {status}：请求不被接受（检查配置）"))
        }
        status => AdapterError::retryable(format!("{service} 返回 {status}")),
    }
}

/// 传输层错误 → 可重试（ADR-0011 退出码 1）。
pub(crate) fn transport_error(service: &str, error: crate::http::TransportError) -> AdapterError {
    let reason = match error.kind {
        crate::http::TransportErrorKind::Timeout => "请求超时",
        crate::http::TransportErrorKind::Connect => "连接失败（DNS/证书/地址不可达）",
        crate::http::TransportErrorKind::Other => "请求失败",
    };
    AdapterError::retryable(format!("{service} {reason}: {}", error.message))
}

/// 值 → 字符串 id（上游 id 可能是数字或字符串）。
pub(crate) fn json_id(value: &Value) -> Option<String> {
    match value {
        Value::Number(number) => Some(number.to_string()),
        Value::String(text) if !text.trim().is_empty() => Some(text.clone()),
        _ => None,
    }
}

/// 取可选字符串字段（空串视为缺失，避免把空标题写进库）。
pub(crate) fn opt_str(object: &Value, field: &str) -> Option<String> {
    object
        .get(field)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}

/// 带 id 的丢弃项。
pub(crate) fn drop_item(external_id: impl Into<String>, field: &str) -> DroppedItem {
    DroppedItem::new(external_id, format!("schema:{field}"))
}

/// 单元格 → 文本：字符串/数字/布尔直接取，对象取 `object_keys` 里第一个展示字段，数组用逗号连接。
pub(crate) fn cell_text(value: &Value, object_keys: &[&str]) -> Option<String> {
    match value {
        Value::String(text) => {
            let text = text.trim();
            (!text.is_empty()).then(|| text.to_owned())
        }
        Value::Number(number) => Some(number.to_string()),
        Value::Bool(flag) => Some(flag.to_string()),
        Value::Object(object) => object_keys
            .iter()
            .find_map(|key| object.get(*key).and_then(Value::as_str))
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(str::to_owned),
        Value::Array(items) => {
            let parts: Vec<String> = items
                .iter()
                .filter_map(|item| cell_text(item, object_keys))
                .collect();
            (!parts.is_empty()).then(|| parts.join(", "))
        }
        Value::Null => None,
    }
}

/// CLI 输出取记录数组：裸数组与 `{items:[...]}` 两种信封都收（脚本演进时向后兼容）。
pub(crate) fn rows_of(body: &Value, label: &str) -> Result<Vec<Value>, AdapterError> {
    if let Some(rows) = body.as_array() {
        return Ok(rows.clone());
    }
    if let Some(rows) = body.get("items").and_then(Value::as_array) {
        return Ok(rows.clone());
    }
    Err(AdapterError::config(format!(
        "{label} 输出既不是数组也没有 items 数组（检查 CLI 版本）"
    )))
}

/// 校验 canonical item 的最小必填（external_id/title/received_at）。
///
/// adapter 自己的映射逻辑应保证成立；这里兜底，坏条目进 `dropped` 而不是整批失败
/// （ADR-0011 G6）。
pub(crate) fn check_item(item: &CanonicalItem) -> Result<(), DroppedItem> {
    if item.external_id.trim().is_empty() {
        return Err(drop_item("?", "external_id"));
    }
    if item.title.trim().is_empty() {
        return Err(drop_item(item.external_id.clone(), "title"));
    }
    if crate::ts::normalize_ts(&item.received_at).is_none() {
        return Err(drop_item(item.external_id.clone(), "received_at"));
    }
    Ok(())
}

/// 本机 CLI 的时间串（禅道 `deadline` 只有日期；WPS/PIF 多为 `YYYY-MM-DD HH:MM:SS`）。
///
/// 源侧不带时区，按 UTC 口径直接标注（不做时区换算，也不猜「当天结束」）；
/// 解析失败返回 `None`，原值仍留在 `ext`，不把坏时间塞进 `due_at`/`source_updated_at`。
pub(crate) fn local_ts(raw: &str) -> Option<String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    if let Some(normalized) = crate::ts::normalize_ts(raw) {
        return Some(normalized);
    }
    let normalized = raw.replace('/', "-");
    let (date, clock) = match normalized.split_once(' ') {
        Some((date, clock)) => (date, Some(clock.trim())),
        None => (normalized.as_str(), None),
    };
    let mut parts = date.split('-');
    let year: i32 = parts.next()?.parse().ok()?;
    let month: u8 = parts.next()?.parse().ok()?;
    let day: u8 = parts.next()?.parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    let date =
        time::Date::from_calendar_date(year, time::Month::try_from(month).ok()?, day).ok()?;
    let (hour, minute, second) = match clock {
        Some(clock) => {
            let mut parts = clock.split(':');
            let hour: u8 = parts.next()?.parse().ok()?;
            let minute: u8 = parts.next()?.parse().ok()?;
            let second: u8 = parts
                .next()
                .map(|value| value.split('.').next().unwrap_or(value))
                .unwrap_or("0")
                .parse()
                .ok()?;
            (hour, minute, second)
        }
        None => (0, 0, 0),
    };
    let time = time::Time::from_hms(hour, minute, second).ok()?;
    Some(crate::ts::format_ts(
        time::PrimitiveDateTime::new(date, time).assume_utc(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::FailureKind;

    #[test]
    fn external_path_prefers_config_then_env_then_errors() {
        let env = "QS_TEST_ONLY_SCRIPT";
        assert_eq!(
            external_path_or(
                &json!({ "script": " /a/b.py " }),
                "script",
                Some("~/env.py"),
                env
            )
            .expect("config wins"),
            "/a/b.py"
        );
        assert_eq!(
            external_path_or(&json!({ "script": "" }), "script", Some("~/env.py"), env)
                .expect("env fallback"),
            "~/env.py"
        );
        let error = external_path_or(&json!({}), "script", None, env).expect_err("must fail");
        assert_eq!(error.kind, FailureKind::Config);
        assert!(error.message.contains(env), "message: {}", error.message);
    }

    #[test]
    fn cell_text_handles_scalars_objects_and_arrays() {
        let keys = ["nickName", "displayValue"];
        assert_eq!(
            cell_text(&json!(" 写周报 "), &keys).as_deref(),
            Some("写周报")
        );
        assert_eq!(cell_text(&json!(42), &keys).as_deref(), Some("42"));
        assert_eq!(
            cell_text(&json!({ "nickName": "李四" }), &keys).as_deref(),
            Some("李四")
        );
        assert_eq!(
            cell_text(&json!([{"nickName": "A"}, "B"]), &keys).as_deref(),
            Some("A, B")
        );
        assert!(cell_text(&json!("  "), &keys).is_none());
    }

    #[test]
    fn rows_of_accepts_bare_array_and_items_envelope() {
        assert_eq!(rows_of(&json!([{"id": 1}]), "CLI").expect("array").len(), 1);
        assert_eq!(
            rows_of(&json!({"items": [{"id": 1}, {"id": 2}]}), "CLI")
                .expect("items")
                .len(),
            2
        );
        assert_eq!(
            rows_of(&json!({"nope": 1}), "CLI")
                .expect_err("neither")
                .kind,
            FailureKind::Config
        );
    }
}

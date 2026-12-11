//! 禅道集成（REST API v1.0，`/api.php/v1`）。
//!
//! 端点/字段来源（官方文档，2026-12-08 核对）：
//! - API v1 配置（base 为 `/api.php/v1`，认证头 `Token`）：
//!   <https://www.zentao.net/book/api/1397.html>
//! - 获取执行任务列表 `GET /executions/{id}/tasks`，响应 `{page,total,limit,tasks[]}`、
//!   分页参数 `limit`/`page`（文档页评论里官方给了 `?limit=200&page=1` 用法）：
//!   <https://www.zentao.net/book/api/715.html>
//! - 测连 `GET /user`（响应 `{profile:{account,realname,...}}`）：
//!   <https://www.zentao.net/book/api/665.html>
//! - 任务字段：`id/name/desc/status/pri/deadline/openedDate/assignedTo/openedBy` 见 715 响应表；
//!   `lastEditedDate` 只出现在 715 的官方响应示例里、未列入字段表 → 代码按「存在才用」处理，
//!   缺失时退回 `openedDate`（文档表列出的字段），并在 ADR-0016 记为未完全核实项。
//!
//! 注意：API v1 **没有**「全局任务列表」端点（文档目录只有按执行/按项目取任务），
//! 因此配置要求 `execution_id`；要并行拉多个执行 = 注册多个 source。多执行聚合、
//! 「我的任务」这类条件查询在 API v1 未文档化，不猜。

use std::sync::Arc;
use std::time::Instant;

use serde_json::{Value, json};

use super::{
    classify_status, drop_item, http_timeout, json_id, opt_str, transport, transport_error,
};
use crate::adapter::Adapter;
use crate::config::{Config, Credentials, clamp, integer_or, require_integer, require_string};
use crate::cursor::PageCursor;
use crate::error::{AdapterError, TestOutcome};
use crate::http::{HttpRequest, Transport, url_with_query};
use crate::item::{CanonicalItem, DroppedItem, PollBatch};
use crate::schema;

/// 单页默认任务数（文档响应示例 `limit: 100`）。
const DEFAULT_LIMIT: i64 = 100;
/// 单页上限：与内核单批 500 条留余量（ADR-0011 单批 ≤500）。
const MAX_LIMIT: i64 = 200;

/// 禅道 adapter。
#[derive(Default)]
pub struct ZentaoAdapter {
    /// 测试注入；`None` 时按默认策略构造 reqwest。
    transport: Option<Arc<dyn Transport>>,
}

impl ZentaoAdapter {
    /// 生产构造（延迟建客户端）。
    pub fn new() -> Self {
        Self::default()
    }

    /// 测试构造：注入自定义传输层（本地 mock server）。
    pub fn with_transport(transport: Arc<dyn Transport>) -> Self {
        Self {
            transport: Some(transport),
        }
    }

    /// 配置 schema（与 `integrations/zentao/schema.json` 必须一致，测试会断言）。
    pub fn schema() -> Value {
        json!({
            "type": "object",
            "properties": {
                "base_url": {
                    "type": "string",
                    "description": "禅道地址（含协议与端口，不含 /api.php），如 http://zentao.example.com"
                },
                "execution_id": {
                    "type": "integer",
                    "description": "执行（sprint/阶段）ID；API v1 以执行为单位返回任务（文档 2.13.1）"
                },
                "limit": {
                    "type": "integer",
                    "description": "单页任务数（服务端可能在响应 limit 里给出实际值）",
                    "default": DEFAULT_LIMIT
                },
                "timeout_ms": {
                    "type": "integer",
                    "x-common": true,
                    "description": "单次 HTTP 超时（毫秒），上限 30000（ADR-0011 适配器单次运行 ≤30s）",
                    "default": 10_000
                },
                "token": {
                    "type": "string",
                    "description": "禅道 API Token（Token 头；获取方式见文档 2.2.1 获取Token）",
                    "x-secret": true
                }
            },
            "required": ["base_url", "execution_id", "token"]
        })
    }

    fn api_base(config: &Config) -> Result<String, AdapterError> {
        let base_url = require_string(config, "base_url")?;
        Ok(format!("{}/api.php/v1", base_url.trim_end_matches('/')))
    }

    fn timeout(&self, config: &Config) -> Result<std::time::Duration, AdapterError> {
        http_timeout(config)
    }

    fn test_inner(
        &self,
        config: &Config,
        credential: Option<&Credentials>,
    ) -> Result<String, AdapterError> {
        schema::validate_config(&Self::schema(), config)?;
        let token = crate::adapter::require_credential(credential, "token")?;
        let timeout = self.timeout(config)?;
        let transport = transport(&self.transport)?;
        let url = format!("{}/user", Self::api_base(config)?);
        let headers = [("Token", token)];
        let response = transport
            .get(
                &HttpRequest {
                    url: &url,
                    headers: &headers,
                },
                timeout,
            )
            .map_err(|error| transport_error("禅道", error))?;
        if !response.is_success() {
            return Err(classify_status("禅道", response.status));
        }
        let body = parse_json(&response.body)?;
        if let Some(error) = body_error(&body) {
            return Err(error);
        }
        let profile = &body["profile"];
        let account = profile["account"].as_str().unwrap_or("");
        let realname = profile["realname"].as_str().unwrap_or("");
        if account.is_empty() {
            return Err(AdapterError::config(
                "禅道 /user 响应缺少 profile.account 字段，无法确认实例类型",
            ));
        }
        Ok(if realname.is_empty() {
            format!("禅道用户 {account}")
        } else {
            format!("禅道用户 {realname}（{account}）")
        })
    }

    fn poll_inner(
        &self,
        config: &Config,
        credential: Option<&Credentials>,
        cursor: Option<&str>,
    ) -> Result<PollBatch, AdapterError> {
        schema::validate_config(&Self::schema(), config)?;
        let token = crate::adapter::require_credential(credential, "token")?;
        let timeout = self.timeout(config)?;
        let transport = transport(&self.transport)?;

        let mut cursor = PageCursor::decode(cursor);
        let requested_limit = clamp(integer_or(config, "limit", DEFAULT_LIMIT)?, 1, MAX_LIMIT);
        let execution_id = require_integer(config, "execution_id")?;
        let limit_text = requested_limit.to_string();
        let page_text = cursor.page.to_string();
        let url = url_with_query(
            &Self::api_base(config)?,
            &format!("executions/{execution_id}/tasks"),
            &[("limit", limit_text.as_str()), ("page", page_text.as_str())],
        );
        let headers = [("Token", token)];
        let response = transport
            .get(
                &HttpRequest {
                    url: &url,
                    headers: &headers,
                },
                timeout,
            )
            .map_err(|error| transport_error("禅道", error))?;
        if !response.is_success() {
            return Err(classify_status("禅道", response.status));
        }
        let body = parse_json(&response.body)?;
        if let Some(error) = body_error(&body) {
            return Err(error);
        }
        let tasks = body["tasks"]
            .as_array()
            .ok_or_else(|| AdapterError::retryable("禅道任务响应缺少 tasks 数组"))?;

        // API v1 没有 updated_after 过滤参数（715 的字段表/参数里都没有），
        // 增量只能客户端过滤：水位之前的任务视为未变化，不重复产出。
        let watermark = cursor.watermark().map(str::to_owned);
        let mut batch = PollBatch::default();
        let mut seen_timestamps = Vec::with_capacity(tasks.len());
        for task in tasks {
            let updated_at = task_timestamp(task);
            if let Some(updated_at) = &updated_at {
                seen_timestamps.push(updated_at.clone());
            }
            if let (Some(watermark), Some(updated_at)) =
                (watermark.as_deref(), updated_at.as_deref())
                && let Some(normalized) = crate::ts::normalize_ts(updated_at)
                && normalized.as_str() < watermark
            {
                // 水位之前 = 上一轮已经推过；不算 dropped（不是坏数据，是增量语义）。
                // 时间解析失败的条目照常产出：宁重不丢（去重键兜底）。
                continue;
            }
            match map_task(task) {
                Ok(item) => match super::check_item(&item) {
                    Ok(()) => batch.items.push(item),
                    Err(dropped) => batch.dropped.push(dropped),
                },
                Err(dropped) => batch.dropped.push(dropped),
            }
        }

        // 分页：优先用响应自己的 page/limit/total（文档字段）；缺失时按「满页」兜底。
        let page_echo = body["page"].as_i64().unwrap_or(cursor.page as i64);
        let limit_echo = body["limit"]
            .as_i64()
            .filter(|limit| *limit > 0)
            .unwrap_or(requested_limit);
        let total = body["total"].as_i64();
        let has_more = match total {
            Some(total) => page_echo.saturating_mul(limit_echo) < total,
            None => tasks.len() as i64 >= limit_echo,
        };
        cursor.advance(has_more, &seen_timestamps);
        batch.next_cursor = Some(cursor.encode());
        Ok(batch)
    }
}

impl Adapter for ZentaoAdapter {
    fn kind(&self) -> &'static str {
        "zentao"
    }

    fn config_schema(&self) -> Value {
        Self::schema()
    }

    fn test_connection(&self, config: &Config, credential: Option<&Credentials>) -> TestOutcome {
        let started = Instant::now();
        match self.test_inner(config, credential) {
            Ok(detail) => TestOutcome::ok(started.elapsed().as_millis() as u64, detail),
            Err(error) => TestOutcome::failed(started.elapsed().as_millis() as u64, error),
        }
    }

    fn poll(
        &self,
        config: &Config,
        credential: Option<&Credentials>,
        cursor: Option<&str>,
    ) -> Result<PollBatch, AdapterError> {
        self.poll_inner(config, credential, cursor)
    }
}

/// 解析响应体；非 JSON 视为可重试（反代/登录页）。
fn parse_json(body: &str) -> Result<Value, AdapterError> {
    serde_json::from_str(body).map_err(|_| {
        AdapterError::retryable("禅道响应不是 JSON（检查 base_url / 反代是否返回 HTML）")
    })
}

/// 禅道可能在 HTTP 200 里用 `errcode` 表示错误（文档评论里的 401 示例）；按码映射失败态。
fn body_error(body: &Value) -> Option<AdapterError> {
    let code = body.get("errcode").and_then(Value::as_i64)?;
    if code == 0 {
        return None;
    }
    let message = body["errmsg"].as_str().unwrap_or("未给出错误信息");
    Some(match code {
        401 => AdapterError::needs_auth(format!("禅道 errcode 401：{message}")),
        403 => AdapterError::needs_auth(format!("禅道 errcode 403：{message}")),
        400 | 404 => AdapterError::config(format!("禅道 errcode {code}：{message}")),
        _ => AdapterError::retryable(format!("禅道 errcode {code}：{message}")),
    })
}

/// 任务的时间键：`lastEditedDate`（官方示例字段）优先，缺失退回 `openedDate`（字段表字段）。
fn task_timestamp(task: &Value) -> Option<String> {
    opt_str(task, "lastEditedDate").or_else(|| opt_str(task, "openedDate"))
}

/// 任务 JSON → canonical item。
fn map_task(task: &Value) -> Result<CanonicalItem, DroppedItem> {
    let Some(id) = task.get("id").and_then(json_id) else {
        return Err(drop_item("?", "id"));
    };
    let Some(name) = task
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty())
    else {
        return Err(drop_item(id, "name"));
    };
    let mut item = CanonicalItem::new(id, "task", name);
    item.summary = opt_str(task, "desc");
    // 任务页 URL 模板不在 API v1 文档里 → 不拼 URL（不编造）。
    item.url = None;
    item.status = opt_str(task, "status");
    item.priority = task.get("pri").and_then(json_id);
    item.actor = account_name(task.get("assignedTo"));
    item.source_updated_at = task_timestamp(task).and_then(|raw| crate::ts::normalize_ts(&raw));
    item.ext = json!({
        "project": task.get("project").cloned().unwrap_or(Value::Null),
        "execution": task.get("execution").cloned().unwrap_or(Value::Null),
        "type": task.get("type").cloned().unwrap_or(Value::Null),
        "estimate": task.get("estimate").cloned().unwrap_or(Value::Null),
        "consumed": task.get("consumed").cloned().unwrap_or(Value::Null),
        "left": task.get("left").cloned().unwrap_or(Value::Null),
        // 日期无时间，不映射 due_at。
        "deadline": task.get("deadline").cloned().unwrap_or(Value::Null),
        "assignedTo": task.get("assignedTo").cloned().unwrap_or(Value::Null),
        "openedBy": task.get("openedBy").cloned().unwrap_or(Value::Null),
        "lastEditedDate": task.get("lastEditedDate").cloned().unwrap_or(Value::Null),
    });
    item.raw = task.clone();
    Ok(item)
}

/// `assignedTo`/`openedBy` 在文档示例里是对象（`{account,...}`）也可能是账号字符串。
fn account_name(value: Option<&Value>) -> Option<String> {
    let value = value?;
    match value {
        Value::String(account) if !account.trim().is_empty() => Some(account.clone()),
        Value::Object(_) => value
            .get("account")
            .and_then(Value::as_str)
            .map(str::to_owned),
        _ => None,
    }
}

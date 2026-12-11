//! GitLab 集成（公开 REST v4）。
//!
//! 字段/端点来源（均为官方文档，2026-12-08 核对）：
//! - 项目 issues 列表（`state`/`updated_after`/`order_by`/`sort`/`page`/`per_page`）：
//!   <https://docs.gitlab.com/api/issues/#list-all-project-issues>
//! - 分页头 `x-next-page` 等与 `page`/`per_page`（per_page 上限 100）：
//!   <https://docs.gitlab.com/api/rest/#offset-based-pagination>
//! - 路径段需 URL 编码（`group/project` → `group%2Fproject`）：
//!   <https://docs.gitlab.com/api/rest/#namespaced-paths>
//! - 测连用当前用户 `GET /user`、令牌头 `PRIVATE-TOKEN`：
//!   <https://docs.gitlab.com/api/users/#retrieve-the-current-user>
//!
//! 未映射字段（不猜）：issue 的 `due_date` 只有日期没有时间（示例 `"2016-07-22"`），
//! 不塞 `due_at`（canonical 时间必须可解析），只留在 `ext`；`weight` 是 Premium/Ultimate
//! 数值、非优先级枚举，也不映射 `priority`。

use std::sync::Arc;
use std::time::Instant;

use serde_json::{Value, json};

use super::{
    classify_status, drop_item, http_timeout, json_id, opt_str, transport, transport_error,
};
use crate::adapter::Adapter;
use crate::config::{Config, Credentials, clamp, integer_or, require_string, string_or};
use crate::cursor::PageCursor;
use crate::error::{AdapterError, TestOutcome};
use crate::http::{HttpRequest, Transport, encode_component, url_with_query};
use crate::item::{CanonicalItem, DroppedItem, PollBatch};
use crate::schema;

/// GitLab 实例限制：`per_page` 最大 100（分页文档）。
const MAX_PER_PAGE: i64 = 100;
/// 单页默认条数（GitLab 默认 20）。
const DEFAULT_PER_PAGE: i64 = 20;

/// GitLab adapter。
#[derive(Default)]
pub struct GitLabAdapter {
    /// 测试注入；`None` 时按默认策略构造 reqwest。
    transport: Option<Arc<dyn Transport>>,
}

impl GitLabAdapter {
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

    /// 配置 schema（与 `integrations/gitlab/schema.json` 必须一致，测试会断言）。
    pub fn schema() -> Value {
        json!({
            "type": "object",
            "properties": {
                "base_url": {
                    "type": "string",
                    "description": "GitLab 实例根地址（不含 /api/v4），如 https://gitlab.example.com",
                    "default": "https://gitlab.example.com"
                },
                "project_id": {
                    "type": "string",
                    "description": "项目 ID（数字）或命名空间/项目路径（如 group/project，适配器负责 URL 编码）"
                },
                "state": {
                    "type": "string",
                    "description": "issue 状态过滤（GitLab state 参数）",
                    "enum": ["opened", "closed", "all"],
                    "default": "opened"
                },
                "per_page": {
                    "type": "integer",
                    "description": "单页条数，GitLab 上限 100",
                    "default": DEFAULT_PER_PAGE
                },
                "timeout_ms": {
                    "type": "integer",
                    "x-common": true,
                    "description": "单次 HTTP 超时（毫秒），上限 30000（ADR-0011 适配器单次运行 ≤30s）",
                    "default": 10_000
                },
                "token": {
                    "type": "string",
                    "description": "Personal/Project Access Token（PRIVATE-TOKEN 头；scope 至少 api）",
                    "x-secret": true
                }
            },
            "required": ["base_url", "project_id", "token"]
        })
    }

    fn timeout(&self, config: &Config) -> Result<std::time::Duration, AdapterError> {
        http_timeout(config)
    }

    fn api_base(config: &Config) -> Result<String, AdapterError> {
        let base_url = require_string(config, "base_url")?;
        Ok(format!("{}/api/v4", base_url.trim_end_matches('/')))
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
        let headers = [("PRIVATE-TOKEN", token)];
        let response = transport
            .get(
                &HttpRequest {
                    url: &url,
                    headers: &headers,
                },
                timeout,
            )
            .map_err(|error| transport_error("GitLab", error))?;
        if !response.is_success() {
            return Err(classify_status("GitLab", response.status));
        }
        let body: Value = serde_json::from_str(&response.body).map_err(|_| {
            AdapterError::config(
                "GitLab /user 响应不是 JSON：base_url 可能不是 GitLab 实例（或被反代到登录页）",
            )
        })?;
        let username = body["username"].as_str().unwrap_or("");
        let name = body["name"].as_str().unwrap_or("");
        if username.is_empty() {
            return Err(AdapterError::config(
                "GitLab /user 响应缺少 username 字段，无法确认实例类型",
            ));
        }
        Ok(if name.is_empty() {
            format!("GitLab 用户 @{username}")
        } else {
            format!("GitLab 用户 @{username}（{name}）")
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
        let per_page = clamp(
            integer_or(config, "per_page", DEFAULT_PER_PAGE)?,
            1,
            MAX_PER_PAGE,
        );
        let state = string_or(config, "state", "opened");
        let project_id = require_string(config, "project_id")?;
        let project_segment = encode_component(&project_id);

        let per_page_text = per_page.to_string();
        let page_text = cursor.page.to_string();
        let mut query: Vec<(&str, &str)> = vec![
            ("state", state.as_str()),
            ("order_by", "updated_at"),
            ("sort", "asc"),
            ("per_page", per_page_text.as_str()),
            ("page", page_text.as_str()),
        ];
        if let Some(watermark) = cursor.watermark() {
            query.push(("updated_after", watermark));
        }
        let url = url_with_query(
            &Self::api_base(config)?,
            &format!("projects/{project_segment}/issues"),
            &query,
        );
        let headers = [("PRIVATE-TOKEN", token)];
        let response = transport
            .get(
                &HttpRequest {
                    url: &url,
                    headers: &headers,
                },
                timeout,
            )
            .map_err(|error| transport_error("GitLab", error))?;
        if !response.is_success() {
            return Err(classify_status("GitLab", response.status));
        }
        let body: Value = serde_json::from_str(&response.body).map_err(|_| {
            AdapterError::retryable(
                "GitLab issues 响应不是 JSON（检查 base_url 是否指向 GitLab 实例 / 反代是否返回 HTML）",
            )
        })?;
        let issues = body
            .as_array()
            .ok_or_else(|| AdapterError::retryable("GitLab issues 响应不是 JSON 数组"))?;

        let mut batch = PollBatch::default();
        let mut seen_timestamps = Vec::with_capacity(issues.len());
        for issue in issues {
            if let Some(updated_at) = issue.get("updated_at").and_then(Value::as_str) {
                seen_timestamps.push(updated_at.to_owned());
            }
            match map_issue(issue) {
                Ok(item) => match super::check_item(&item) {
                    Ok(()) => batch.items.push(item),
                    Err(dropped) => batch.dropped.push(dropped),
                },
                Err(dropped) => batch.dropped.push(dropped),
            }
        }

        // 分页判定：优先用文档化的 x-next-page；头缺失时用「本页满页」兜底。
        let has_more = match response.header("x-next-page") {
            Some(next_page) => !next_page.is_empty() && next_page != "0",
            None => issues.len() as i64 >= per_page,
        };
        cursor.advance(has_more, &seen_timestamps);
        batch.next_cursor = Some(cursor.encode());
        Ok(batch)
    }
}

impl Adapter for GitLabAdapter {
    fn kind(&self) -> &'static str {
        "gitlab"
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

/// issue JSON → canonical item（字段见文件头文档链接；不可解析的进 `dropped`）。
fn map_issue(issue: &Value) -> Result<CanonicalItem, DroppedItem> {
    let Some(id) = issue.get("id").and_then(json_id) else {
        return Err(drop_item("?", "id"));
    };
    let Some(title) = issue
        .get("title")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|title| !title.is_empty())
    else {
        return Err(drop_item(id, "title"));
    };
    let mut item = CanonicalItem::new(id, "issue", title);
    item.summary = opt_str(issue, "description");
    item.url = opt_str(issue, "web_url");
    item.status = opt_str(issue, "state");
    item.actor = issue
        .get("author")
        .and_then(|author| author.get("username"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    item.tags = issue
        .get("labels")
        .and_then(Value::as_array)
        .map(|labels| {
            labels
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    item.source_updated_at = issue
        .get("updated_at")
        .and_then(Value::as_str)
        .and_then(crate::ts::normalize_ts);
    item.ext = json!({
        "project_id": issue.get("project_id").cloned().unwrap_or(Value::Null),
        "iid": issue.get("iid").cloned().unwrap_or(Value::Null),
        "author": item.actor,
        "assignees": issue
            .get("assignees")
            .and_then(Value::as_array)
            .map(|assignees| {
                assignees
                    .iter()
                    .filter_map(|assignee| assignee.get("username"))
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default(),
        "labels": item.tags,
        // 日期无时间，不映射 due_at（canonical 时间必须可解析）。
        "due_date": issue.get("due_date").cloned().unwrap_or(Value::Null),
        "web_url": item.url,
    });
    item.raw = issue.clone();
    Ok(item)
}

//! GitHub 集成（REST v3）。
//!
//! 字段/端点来源（官方文档，2026-12-11 核对）：
//! - 仓库 issues 列表（`state`/`since`/`per_page`/`page`/`sort`/`direction`）：
//!   <https://docs.github.com/en/rest/issues/issues#list-repository-issues>
//! - 分页用 `Link` 响应头 rel="next"：<https://docs.github.com/en/rest/using-the-rest-api/using-pagination-in-the-rest-api>
//! - 鉴权 `Authorization: Bearer <token>`：<https://docs.github.com/en/rest/authentication/authenticating-to-the-rest-api>
//!
//! 与 GitLab 的差异：issues 列表里混有 PR（带 `pull_request` 字段），PR 不是 issue，直接跳过；
//! 时间字段是 `updated_at`；`due_at` GitHub issue 没有（milestone 有 due_on，语义不同，只进 ext）。

use std::sync::Arc;
use std::time::Instant;

use serde_json::{Value, json};

use super::{classify_status, drop_item, json_id, opt_str, transport, transport_error};
use crate::adapter::{Adapter, require_credential};
use crate::config::{Config, Credentials, clamp, integer_or, require_string, string_or};
use crate::cursor::PageCursor;
use crate::error::{AdapterError, TestOutcome};
use crate::http::{HttpRequest, Transport, encode_component, url_with_query};
use crate::item::{CanonicalItem, DroppedItem, PollBatch};
use crate::plugin::Manifest;
use crate::schema;

/// 单页上限。
const MAX_PER_PAGE: i64 = 100;
/// 默认单页条数。
const DEFAULT_PER_PAGE: i64 = 100;

/// GitHub adapter。
#[derive(Default)]
pub struct GitHubAdapter {
    /// 测试注入；`None` 时用进程级共享 reqwest。
    transport: Option<Arc<dyn Transport>>,
}

impl GitHubAdapter {
    /// 生产构造。
    pub fn new() -> Self {
        Self::default()
    }

    /// 测试构造。
    pub fn with_transport(transport: Arc<dyn Transport>) -> Self {
        Self {
            transport: Some(transport),
        }
    }

    /// 配置 schema：唯一事实源是 `integrations/github.issues/schema.json`。
    pub fn schema() -> Value {
        serde_json::from_str(include_str!(
            "../../../../integrations/github.issues/schema.json"
        ))
        .expect("schema.json 必须合法")
    }

    fn timeout(config: &Config) -> Result<std::time::Duration, AdapterError> {
        super::http_timeout(config)
    }

    fn api_base(config: &Config) -> Result<String, AdapterError> {
        let base_url = require_string(config, "base_url")?;
        Ok(base_url.trim_end_matches('/').to_owned())
    }

    fn test_inner(
        &self,
        config: &Config,
        credential: Option<&Credentials>,
    ) -> Result<String, AdapterError> {
        schema::validate_config(&Self::schema(), config)?;
        let token = require_credential(credential, "token")?;
        let timeout = Self::timeout(config)?;
        let transport = transport(&self.transport)?;
        let url = format!("{}/user", Self::api_base(config)?);
        let auth = format!("Bearer {token}");
        let headers = [
            ("Authorization", auth.as_str()),
            ("Accept", "application/vnd.github+json"),
        ];
        let response = transport
            .get(
                &HttpRequest {
                    url: &url,
                    headers: &headers,
                },
                timeout,
            )
            .map_err(|error| transport_error("GitHub", error))?;
        if !response.is_success() {
            return Err(classify_status("GitHub", response.status));
        }
        let body: Value = serde_json::from_str(&response.body).map_err(|_| {
            AdapterError::config(
                "GitHub /user 响应不是 JSON：base_url 可能不是 GitHub API（或被反代到登录页）",
            )
        })?;
        let login = body["login"].as_str().unwrap_or("");
        if login.is_empty() {
            return Err(AdapterError::config(
                "GitHub /user 响应缺少 login 字段，无法确认实例类型",
            ));
        }
        Ok(format!("GitHub 用户 @{login}"))
    }

    fn poll_inner(
        &self,
        config: &Config,
        credential: Option<&Credentials>,
        cursor: Option<&str>,
    ) -> Result<PollBatch, AdapterError> {
        schema::validate_config(&Self::schema(), config)?;
        let token = require_credential(credential, "token")?;
        let timeout = Self::timeout(config)?;
        let transport = transport(&self.transport)?;

        let mut cursor = PageCursor::decode(cursor);
        let per_page = clamp(
            integer_or(config, "per_page", DEFAULT_PER_PAGE)?,
            1,
            MAX_PER_PAGE,
        );
        let state = string_or(config, "state", "open");
        let repo = require_string(config, "repo")?;
        let (owner, name) = repo
            .split_once('/')
            .filter(|(owner, name)| !owner.is_empty() && !name.is_empty())
            .ok_or_else(|| AdapterError::config("repo 必须是 owner/name 形式"))?;

        let per_page_text = per_page.to_string();
        let page_text = cursor.page.to_string();
        let mut query: Vec<(&str, &str)> = vec![
            ("state", state.as_str()),
            ("sort", "updated"),
            ("direction", "asc"),
            ("per_page", per_page_text.as_str()),
            ("page", page_text.as_str()),
        ];
        if let Some(watermark) = cursor.watermark() {
            query.push(("since", watermark));
        }
        let labels = opt_str(config, "labels");
        if let Some(labels) = labels.as_deref() {
            query.push(("labels", labels));
        }
        let url = url_with_query(
            &Self::api_base(config)?,
            &format!(
                "repos/{}/{}/issues",
                encode_component(owner),
                encode_component(name)
            ),
            &query,
        );
        let auth = format!("Bearer {token}");
        let headers = [
            ("Authorization", auth.as_str()),
            ("Accept", "application/vnd.github+json"),
        ];
        let response = transport
            .get(
                &HttpRequest {
                    url: &url,
                    headers: &headers,
                },
                timeout,
            )
            .map_err(|error| transport_error("GitHub", error))?;
        if !response.is_success() {
            return Err(classify_status("GitHub", response.status));
        }
        let body: Value = serde_json::from_str(&response.body).map_err(|_| {
            AdapterError::retryable("GitHub issues 响应不是 JSON（检查 base_url/反代）")
        })?;
        let issues = body
            .as_array()
            .ok_or_else(|| AdapterError::retryable("GitHub issues 响应不是 JSON 数组"))?;

        let mut batch = PollBatch::default();
        let mut seen_timestamps = Vec::with_capacity(issues.len());
        for issue in issues {
            if issue.get("pull_request").is_some() {
                continue; // PR 不是 issue，静默跳过（不算 dropped，避免噪声）。
            }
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

        let has_more = response
            .header("link")
            .is_some_and(|link| link.contains("rel=\"next\""));
        cursor.advance(has_more, &seen_timestamps);
        batch.next_cursor = Some(cursor.encode());
        Ok(batch)
    }
}

impl Adapter for GitHubAdapter {
    fn manifest(&self) -> Manifest {
        crate::plugin::Manifest::builtin("github.issues", "GitHub Issue", "github", Self::schema())
            .with_description("GitHub REST v3：按更新时间增量拉取仓库 issue（跳过 PR）")
            .with_status_map(&[("open", "open"), ("closed", "closed")])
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

/// 单条 issue → canonical item。
fn map_issue(issue: &Value) -> Result<CanonicalItem, DroppedItem> {
    let Some(id) = issue.get("number").and_then(json_id) else {
        return Err(drop_item("?", "number"));
    };
    let Some(title) = opt_str(issue, "title") else {
        return Err(drop_item(id, "title"));
    };
    let mut item = CanonicalItem::new(id.clone(), "issue", title);
    item.summary = opt_str(issue, "body");
    item.url = opt_str(issue, "html_url");
    item.status = opt_str(issue, "state");
    item.actor = issue
        .get("user")
        .and_then(|user| user.get("login"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    if let Some(labels) = issue.get("labels").and_then(Value::as_array) {
        item.tags = labels
            .iter()
            .filter_map(|label| label.get("name").and_then(Value::as_str))
            .map(str::to_owned)
            .collect();
    }
    item.source_updated_at = opt_str(issue, "updated_at");
    item.ext = json!({
        "repo": issue.get("repository_url").and_then(Value::as_str).map(|url| url.rsplit('/').next().unwrap_or(url)),
        "number": issue.get("number").cloned().unwrap_or(Value::Null),
        "state_reason": issue.get("state_reason").cloned().unwrap_or(Value::Null),
        "labels": issue.get("labels").cloned().unwrap_or(Value::Null),
        "assignees": issue.get("assignees").cloned().unwrap_or(Value::Null),
        "milestone": issue.get("milestone").cloned().unwrap_or(Value::Null),
        "comments": issue.get("comments").cloned().unwrap_or(Value::Null),
    });
    item.raw = issue.clone();
    Ok(item)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Value {
        json!({
            "number": 42,
            "title": "修一个 bug",
            "body": "steps",
            "html_url": "https://github.com/o/r/issues/42",
            "state": "open",
            "user": { "login": "octocat" },
            "labels": [{ "name": "bug" }],
            "updated_at": "2026-12-11T01:00:00Z",
            "repository_url": "https://api.github.com/repos/o/r"
        })
    }

    #[test]
    fn maps_issue() {
        let item = map_issue(&sample()).expect("item");
        assert_eq!(item.external_id, "42");
        assert_eq!(item.kind, "issue");
        assert_eq!(item.status.as_deref(), Some("open"));
        assert_eq!(item.tags, vec!["bug".to_owned()]);
        assert_eq!(
            item.source_updated_at.as_deref(),
            Some("2026-12-11T01:00:00Z")
        );
    }

    #[test]
    fn drops_issue_without_title() {
        let mut issue = sample();
        issue["title"] = json!("  ");
        let dropped = map_issue(&issue).expect_err("drop");
        assert_eq!(dropped.reason, "schema:title");
    }
}

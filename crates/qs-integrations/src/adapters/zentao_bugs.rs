//! 禅道「我的 Bug」集成（本机 CLI 桥接）。
//!
//! 不新增密钥：调用本机禅道 CLI 脚本（示例：`python3 <script> --raw`），它复用本机禅道
//! 登录态（环境变量 / shell rc 里的账号密码），adapter 只传查询参数。
//! 外部命令路径：配置项 `script` > 环境变量 `QS_ZENTAO_BUGS_SCRIPT` > 配置错。
//!
//! 数据来源与字段（`--raw --limit 3` 口径）：
//! - 脚本输出是**裸 JSON 数组**，每项字段与原站 Bug 详情一致：
//!   `id/title/status/pri/severity/product/module/productName/assignedTo/openedBy/
//!   openedDate/assignedDate/lastEditedDate/deadline/steps`；
//! - `--type` 取值 `assignedTo|createdBy|resolvedBy|closedBy`（脚本 `TYPE_TITLE` 口径）；
//! - `--module` 按模块名含关键词或模块 ID 过滤（脚本内部消化，不在这里重算）。
//!
//! URL 需要服务端地址，而 `--raw` 不输出 server → schema 里留可选的 `base_url`
//! （不填就不生成链接，不猜地址）。

use std::time::Instant;

use serde_json::{Value, json};

use super::{
    bridge, check_item, drop_item, external_path, external_path_property, http_timeout, json_id,
    local_ts, opt_str, python_property, rows_of, timeout_property,
};
use crate::adapter::Adapter;
use crate::config::{Config, Credentials, clamp, integer_or, string_or};
use crate::cursor::PageCursor;
use crate::error::{AdapterError, TestOutcome};
use crate::item::{CanonicalItem, DroppedItem, PollBatch};
use crate::schema;

/// 默认只取 50 条（脚本默认取全量，个人 Bug 列表通常几十条）。
const DEFAULT_LIMIT: i64 = 50;
/// 单批上限：内核单批 ≤500（ADR-0011）。
const MAX_LIMIT: i64 = 500;
/// 默认超时：CLI 内部要登录 + 翻页，比纯 HTTP 慢。
const DEFAULT_TIMEOUT_MS: i64 = 20_000;

/// 禅道「我的 Bug」adapter。
#[derive(Default)]
pub struct ZentaoBugsAdapter;

impl ZentaoBugsAdapter {
    /// 配置 schema（与 `integrations/zentao_bugs/schema.json` 必须一致）。
    pub fn schema() -> Value {
        json!({
            "type": "object",
            "properties": {
                "python": python_property(),
                "script": external_path_property(
                    "「我的 Bug」拉取脚本的路径（用 python3 执行）",
                    "QS_ZENTAO_BUGS_SCRIPT"
                ),
                "type": {
                    "type": "string",
                    "description": "查询口径：指派给我/由我创建/由我解决/由我关闭",
                    "enum": ["assignedTo", "createdBy", "resolvedBy", "closedBy"],
                    "default": "assignedTo"
                },
                "module": {
                    "type": "string",
                    "description": "可选：只看模块名含该关键词（或模块 ID 等于该值）的 Bug"
                },
                "base_url": {
                    "type": "string",
                    "description": "可选：禅道根地址（如 http://zentao.example.com/zentao），用于生成 Bug 链接；不填则不生成"
                },
                "limit": {
                    "type": "integer",
                    "description": "最多拉取条数，默认 50，上限 500（内核单批上限）",
                    "default": DEFAULT_LIMIT
                },
                "timeout_ms": timeout_property(DEFAULT_TIMEOUT_MS, "单次命令超时")
            },
            "required": ["script"]
        })
    }

    /// 调用脚本拿原始 Bug 数组；`limit` 覆盖配置里的条数（测连只取 1 条）。
    fn fetch(&self, config: &Config, limit: i64) -> Result<Vec<Value>, AdapterError> {
        schema::validate_config(&Self::schema(), config)?;
        let timeout = http_timeout(config)?;
        let python = string_or(config, "python", "python3");
        let script = external_path(config, "script", "QS_ZENTAO_BUGS_SCRIPT")?;
        let bug_type = string_or(config, "type", "assignedTo");
        let mut args = vec![
            script,
            "--raw".to_owned(),
            "--type".to_owned(),
            bug_type,
            "--limit".to_owned(),
            limit.to_string(),
        ];
        if let Some(module) = opt_str(config, "module") {
            args.push("--module".to_owned());
            args.push(module);
        }
        let body = bridge::run_json(&python, &args, timeout)?;
        rows_of(&body, "禅道 CLI")
    }
}

impl Adapter for ZentaoBugsAdapter {
    fn kind(&self) -> &'static str {
        "zentao_bugs"
    }

    fn config_schema(&self) -> Value {
        Self::schema()
    }

    fn test_connection(&self, config: &Config, _credential: Option<&Credentials>) -> TestOutcome {
        let started = Instant::now();
        match self.fetch(config, 1) {
            Ok(rows) => TestOutcome::ok(
                started.elapsed().as_millis() as u64,
                format!("禅道「我的 Bug」可读，试取 {} 条", rows.len()),
            ),
            Err(error) => TestOutcome::failed(started.elapsed().as_millis() as u64, error),
        }
    }

    fn poll(
        &self,
        config: &Config,
        _credential: Option<&Credentials>,
        cursor: Option<&str>,
    ) -> Result<PollBatch, AdapterError> {
        let limit = clamp(integer_or(config, "limit", DEFAULT_LIMIT)?, 1, MAX_LIMIT);
        let rows = self.fetch(config, limit)?;
        let base_url = opt_str(config, "base_url");

        let mut batch = PollBatch::default();
        let mut seen = Vec::with_capacity(rows.len());
        for bug in rows.iter().take(limit as usize) {
            // 水位用规范化后的 RFC3339（`PageCursor::advance` 只认标准格式）。
            if let Some(updated) = bug_timestamp(bug).as_deref().and_then(local_ts) {
                seen.push(updated);
            }
            match map_bug(bug, base_url.as_deref()) {
                Ok(item) => match check_item(&item) {
                    Ok(()) => batch.items.push(item),
                    Err(dropped) => batch.dropped.push(dropped),
                },
                Err(dropped) => batch.dropped.push(dropped),
            }
        }

        // CLI 每轮都返回当前列表，没有服务端分页；推进一次 sweep 建立水位，
        // 让内核的后台轮询（只续跑已有 cursor 的源）能接上。
        let mut cursor = PageCursor::decode(cursor);
        cursor.advance(false, &seen);
        batch.next_cursor = Some(cursor.encode());
        Ok(batch)
    }
}

/// Bug 的源更新时间：`lastEditedDate` → `assignedDate` → `openedDate`。
fn bug_timestamp(bug: &Value) -> Option<String> {
    ["lastEditedDate", "assignedDate", "openedDate"]
        .iter()
        .find_map(|field| opt_str(bug, field))
}

/// 单条 Bug → canonical item；缺 id/标题进 `dropped`。
fn map_bug(bug: &Value, base_url: Option<&str>) -> Result<CanonicalItem, DroppedItem> {
    let Some(id) = bug.get("id").and_then(json_id) else {
        return Err(drop_item("?", "id"));
    };
    let Some(title) = opt_str(bug, "title") else {
        return Err(drop_item(id, "title"));
    };
    let mut item = CanonicalItem::new(id.clone(), "bug", title);
    item.summary = opt_str(bug, "steps");
    item.status = opt_str(bug, "status");
    item.priority = bug.get("pri").and_then(json_id);
    item.actor = opt_str(bug, "assignedTo").or_else(|| opt_str(bug, "openedBy"));
    let deadline = opt_str(bug, "deadline");
    item.due_at = deadline.as_deref().and_then(local_ts);
    item.url = base_url.map(|base| {
        format!(
            "{}/index.php?m=bug&f=view&bugID={id}",
            base.trim_end_matches('/')
        )
    });
    item.source_updated_at = bug_timestamp(bug).as_deref().and_then(local_ts);
    item.ext = json!({
        "product": bug.get("product").cloned().unwrap_or(Value::Null),
        "productName": bug.get("productName").cloned().unwrap_or(Value::Null),
        "module": bug.get("module").cloned().unwrap_or(Value::Null),
        "severity": bug.get("severity").cloned().unwrap_or(Value::Null),
        "status": bug.get("status").cloned().unwrap_or(Value::Null),
        "type": bug.get("type").cloned().unwrap_or(Value::Null),
        "pri": bug.get("pri").cloned().unwrap_or(Value::Null),
        "deadline": bug.get("deadline").cloned().unwrap_or(Value::Null),
        "assignedTo": bug.get("assignedTo").cloned().unwrap_or(Value::Null),
        "openedBy": bug.get("openedBy").cloned().unwrap_or(Value::Null),
        "openedDate": bug.get("openedDate").cloned().unwrap_or(Value::Null),
        "lastEditedDate": bug.get("lastEditedDate").cloned().unwrap_or(Value::Null),
    });
    item.raw = bug.clone();
    Ok(item)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Value {
        json!({
            "id": 73383,
            "title": "修改任务截止日期",
            "product": 9,
            "productName": "示例产品",
            "module": 1203,
            "severity": 3,
            "pri": 3,
            "type": "codeerror",
            "status": "active",
            "assignedTo": "user-a",
            "openedBy": "user-b",
            "openedDate": "2026-12-09 09:48:18",
            "assignedDate": "2026-12-09 09:48:18",
            "lastEditedDate": "",
            "deadline": "2026-12-20"
        })
    }

    #[test]
    fn maps_bug_fields_and_url() {
        let item = map_bug(&sample(), Some("http://zentao.example.com/zentao/")).expect("item");
        assert_eq!(item.external_id, "73383");
        assert_eq!(item.kind, "bug");
        assert_eq!(item.title, "修改任务截止日期");
        assert_eq!(item.status.as_deref(), Some("active"));
        assert_eq!(item.priority.as_deref(), Some("3"));
        assert_eq!(item.actor.as_deref(), Some("user-a"));
        assert_eq!(item.due_at.as_deref(), Some("2026-12-20T00:00:00.000Z"));
        // 禅道时间戳是 `YYYY-MM-DD HH:MM:SS`（无时区），按 UTC 口径规范化。
        assert_eq!(
            item.source_updated_at.as_deref(),
            Some("2026-12-09T09:48:18.000Z")
        );
        assert_eq!(
            item.url.as_deref(),
            Some("http://zentao.example.com/zentao/index.php?m=bug&f=view&bugID=73383")
        );
        assert_eq!(item.ext["product"], json!(9));
        assert_eq!(item.ext["module"], json!(1203));
        assert_eq!(item.ext["severity"], json!(3));
    }

    #[test]
    fn missing_title_is_dropped_and_url_is_optional() {
        let mut bug = sample();
        bug["title"] = json!("  ");
        let dropped = map_bug(&bug, None).expect_err("drop");
        assert_eq!(dropped.reason, "schema:title");

        let item = map_bug(&sample(), None).expect("item");
        assert!(item.url.is_none());
    }

    #[test]
    fn empty_deadline_does_not_produce_due_at() {
        let mut bug = sample();
        bug["deadline"] = json!("");
        assert!(map_bug(&bug, None).expect("item").due_at.is_none());
    }

    #[test]
    fn accepts_array_or_items_envelope() {
        assert_eq!(
            rows_of(&json!([{"id": 1}]), "禅道 CLI")
                .expect("array")
                .len(),
            1
        );
        assert_eq!(
            rows_of(&json!({"items": [{"id": 1}, {"id": 2}]}), "禅道 CLI")
                .expect("items")
                .len(),
            2
        );
        assert!(rows_of(&json!({"nope": 1}), "禅道 CLI").is_err());
    }
}

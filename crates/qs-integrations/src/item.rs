//! canonical item 与轮询批次（ADR-0011 / `contracts/v1/ingest.json` 的 `qs.item.v1` 形状）。
//!
//! `poll` 只产出这些结构，不碰数据库；去重、stale 判定、cursor 落库都在内核。

use serde_json::{Value, json};

use crate::ts::now_ts;

/// canonical item。字段集与 ADR-0011「字段归属」一致。
///
/// 不含 `source`：`source` 由 ingest 信封给（`/v1/ingest` 的 `source` 字段），
/// item 里若带了个与注册表不一致的值，内核会整条 `dropped(source_mismatch)`。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CanonicalItem {
    /// 源侧稳定 id（去重键 `(source, external_id)` 的一半，必须单调稳定）。
    pub external_id: String,
    /// item 种类：`issue`（GitLab）/ `task`（禅道）；内核不枚举，视图可过滤。
    pub kind: String,
    /// 标题（必填）。
    pub title: String,
    /// 摘要/正文。
    pub summary: Option<String>,
    /// 原站链接。
    pub url: Option<String>,
    /// 源侧状态（原样，如 `opened` / `doing`）。
    pub status: Option<String>,
    /// canonical 外部状态（`open|closed|cancelled|other`）：插件/内核按 manifest.status_map 映射。
    pub state: Option<String>,
    /// 优先级（源侧字符串，如 `3`；不映射成内核枚举）。
    pub priority: Option<String>,
    /// 截止时间（RFC3339；源侧只有日期时不猜时间）。
    pub due_at: Option<String>,
    /// 相关人（作者/指派人，源侧账号名）。
    pub actor: Option<String>,
    /// 标签。
    pub tags: Vec<String>,
    /// 收到时间（适配器拉取时刻，RFC3339）。
    pub received_at: String,
    /// 源侧更新时间（stale 判定用；解析失败时为 `None`，走 last-write-wins）。
    pub source_updated_at: Option<String>,
    /// 分组提示（源侧分组 id/路径；内核不解释）。
    pub group_hint: Option<String>,
    /// 源特有字段（ADR-0011：`ext.source`）。
    pub ext: Value,
    /// 源侧原始 JSON（存档/排错用）。
    pub raw: Value,
}

impl CanonicalItem {
    /// 生成新 item，`received_at` 取当前 UTC。
    pub fn new(
        external_id: impl Into<String>,
        kind: impl Into<String>,
        title: impl Into<String>,
    ) -> Self {
        Self {
            external_id: external_id.into(),
            kind: kind.into(),
            title: title.into(),
            received_at: now_ts(),
            ext: json!({}),
            ..Self::default()
        }
    }

    /// 从插件 stdout 的 item JSON 还原（形状见 `qs.item.v1`；`version` 可缺省）。
    pub fn from_json(value: &Value) -> Result<Self, String> {
        let external_id = value
            .get("external_id")
            .and_then(Value::as_str)
            .filter(|text| !text.trim().is_empty())
            .ok_or_else(|| "schema:external_id".to_owned())?;
        let title = value
            .get("title")
            .and_then(Value::as_str)
            .filter(|text| !text.trim().is_empty())
            .ok_or_else(|| "schema:title".to_owned())?;
        let mut item = Self::new(
            external_id,
            value.get("kind").and_then(Value::as_str).unwrap_or("task"),
            title,
        );
        item.summary = optional_text(value, "summary");
        item.url = optional_text(value, "url");
        item.status = optional_text(value, "status");
        item.state = optional_text(value, "state");
        item.priority = optional_text(value, "priority");
        item.due_at = optional_text(value, "due_at");
        item.actor = optional_text(value, "actor");
        item.source_updated_at = optional_text(value, "source_updated_at");
        item.group_hint = optional_text(value, "group_hint");
        if let Some(tags) = value.get("tags").and_then(Value::as_array) {
            item.tags = tags
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect();
        }
        if let Some(received_at) = optional_text(value, "received_at") {
            item.received_at = received_at;
        }
        if let Some(ext) = value.get("ext") {
            if !ext.is_object() {
                return Err("schema:ext".to_owned());
            }
            item.ext = ext.clone();
        }
        if let Some(raw) = value.get("raw") {
            item.raw = raw.clone();
        }
        Ok(item)
    }

    /// 序列化为 `qs.item.v1` JSON（POST /v1/ingest 的 items 元素）。
    pub fn to_json(&self) -> Value {
        json!({
            "version": "qs.item.v1",
            "external_id": self.external_id,
            "kind": self.kind,
            "title": self.title,
            "summary": self.summary,
            "url": self.url,
            "status": self.status,
            "state": self.state,
            "priority": self.priority,
            "due_at": self.due_at,
            "actor": self.actor,
            "tags": self.tags,
            "received_at": self.received_at,
            "source_updated_at": self.source_updated_at,
            "group_hint": self.group_hint,
            "ext": self.ext,
        })
    }
}

/// 被 adapter 判为不合法的条目（ADR-0011 `dropped`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DroppedItem {
    /// 源侧条目 id（取不到时用 `?`）。
    pub external_id: String,
    /// 原因（`schema:<field>`）。
    pub reason: String,
}

impl DroppedItem {
    /// 构造丢弃项。
    pub fn new(external_id: impl Into<String>, reason: impl Into<String>) -> Self {
        Self {
            external_id: external_id.into(),
            reason: reason.into(),
        }
    }

    /// 序列化为 ingest 的 `dropped` 元素。
    pub fn to_json(&self) -> Value {
        json!({ "external_id": self.external_id, "reason": self.reason })
    }
}

/// 一次轮询的产出（`poll` 的返回）。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PollBatch {
    /// 本页 canonical item。
    pub items: Vec<CanonicalItem>,
    /// 下一页 cursor（ADR-0011：必须输出，首轮可为 `None` 后的编码串）。
    pub next_cursor: Option<String>,
    /// 本页被丢弃的条目。
    pub dropped: Vec<DroppedItem>,
    /// 无法拉取时的说明（push-only / 已知限制）。调用方必须展示，不得静默。
    pub note: Option<String>,
}

impl PollBatch {
    /// push-only 源的空批次：没有 items、cursor 不前进，但把原因说清楚。
    pub fn push_only(reason: impl Into<String>) -> Self {
        Self {
            items: Vec::new(),
            next_cursor: None,
            dropped: Vec::new(),
            note: Some(reason.into()),
        }
    }

    /// 序列化（便于接进 `/v1/ingest` 请求体）。
    pub fn to_json(&self) -> Value {
        json!({
            "items": self.items.iter().map(CanonicalItem::to_json).collect::<Vec<_>>(),
            "next_cursor": self.next_cursor,
            "dropped": self.dropped.iter().map(DroppedItem::to_json).collect::<Vec<_>>(),
            "note": self.note,
        })
    }
}

fn optional_text(value: &Value, key: &str) -> Option<String> {
    value.get(key).and_then(Value::as_str).map(str::to_owned)
}

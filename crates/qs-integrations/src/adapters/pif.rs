//! AWS PIF 集成（本机 CLI 桥接）。
//!
//! 不新增密钥：调用本机已登录的 AWS 助手 CLI（示例：`python3 <script> pif --json`），
//! 复用本机登录态（sid 过期由 CLI 自己重登；密码/授权码由用户终端输入，adapter 不接触）。
//! 外部命令路径：配置项 `script` > 环境变量 `QS_PIF_SCRIPT` > 配置错。
//!
//! 输出形状（`{command:"pif", count, items:[{pif_no,title,state,app_id,process_inst_id,
//!   form_open_url,fields{标签:值},opinions[],files[]}]}`；空列表也算成功，不伪造条目）。
//!
//! 字段映射是防御式的：`fields` 的键是中文标签，不同应用可能缺项；缺 `pif_no`
//! 与 `process_inst_id` 才丢弃，其余缺字段留空，不 panic。

use std::time::Instant;

use serde_json::{Value, json};

use super::{
    bridge, cell_text, check_item, drop_item, external_path, external_path_property, http_timeout,
    local_ts, opt_str, python_property, rows_of, timeout_property,
};
use crate::adapter::Adapter;
use crate::config::{Config, Credentials, clamp, integer_or, string_or};
use crate::cursor::PageCursor;
use crate::error::{AdapterError, TestOutcome};
use crate::item::{CanonicalItem, DroppedItem, PollBatch};
use crate::schema;

/// 默认最多拉 50 条（CLI 没有 `--limit`，在 adapter 侧截断）。
const DEFAULT_LIMIT: i64 = 50;
/// 单批上限：内核单批 ≤500（ADR-0011）。
const MAX_LIMIT: i64 = 500;
/// 默认超时：CLI 可能先跑一次静默重登。
const DEFAULT_TIMEOUT_MS: i64 = 25_000;
/// PIF 单元格对象的展示字段（中文标签 → 值可能被包成对象）。
const OBJECT_KEYS: [&str; 4] = ["displayValue", "text", "name", "value"];

/// AWS PIF adapter。
#[derive(Default)]
pub struct PifAdapter;

impl PifAdapter {
    /// 配置 schema（与 `integrations/pif/schema.json` 必须一致）。
    pub fn schema() -> Value {
        json!({
            "type": "object",
            "properties": {
                "python": python_property(),
                "script": external_path_property("PIF 拉取脚本的路径（用 python3 执行）", "QS_PIF_SCRIPT"),
                "state": {
                    "type": "string",
                    "description": "读取状态过滤：未读 / 全部",
                    "enum": ["unread", "all"],
                    "default": "all"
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

    /// 调用脚本拿 PIF 条目（脚本本身没有条数参数，limit 在 poll 里截断）。
    fn fetch(&self, config: &Config) -> Result<Vec<Value>, AdapterError> {
        schema::validate_config(&Self::schema(), config)?;
        let timeout = http_timeout(config)?;
        let python = string_or(config, "python", "python3");
        let script = external_path(config, "script", "QS_PIF_SCRIPT")?;
        let state = string_or(config, "state", "all");
        let args = vec![
            script,
            "pif".to_owned(),
            "--json".to_owned(),
            "--state".to_owned(),
            state,
        ];
        let body = bridge::run_json(&python, &args, timeout)?;
        rows_of(&body, "PIF CLI")
    }
}

impl Adapter for PifAdapter {
    fn kind(&self) -> &'static str {
        "pif"
    }

    fn config_schema(&self) -> Value {
        Self::schema()
    }

    fn test_connection(&self, config: &Config, _credential: Option<&Credentials>) -> TestOutcome {
        let started = Instant::now();
        match self.fetch(config) {
            Ok(rows) => TestOutcome::ok(
                started.elapsed().as_millis() as u64,
                format!("AWS PIF 可读，当前 {} 条", rows.len()),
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
        let rows = self.fetch(config)?;

        let mut batch = PollBatch::default();
        let mut seen = Vec::with_capacity(rows.len());
        for pif in rows.iter().take(limit as usize) {
            // 水位用规范化后的 RFC3339（`PageCursor::advance` 只认标准格式）。
            if let Some(updated) = pif_timestamp(pif).as_deref().and_then(local_ts) {
                seen.push(updated);
            }
            match map_pif(pif) {
                Ok(item) => match check_item(&item) {
                    Ok(()) => batch.items.push(item),
                    Err(dropped) => batch.dropped.push(dropped),
                },
                Err(dropped) => batch.dropped.push(dropped),
            }
        }

        // 每轮返回完整当前列表，无服务端分页；推进 sweep 建立水位供后台轮询续跑。
        let mut cursor = PageCursor::decode(cursor);
        cursor.advance(false, &seen);
        batch.next_cursor = Some(cursor.encode());
        Ok(batch)
    }
}

/// 取 `fields` 里第一个有值的标签（标签是中文，不同应用可能缺项）。
fn field_text(fields: Option<&Value>, keys: &[&str]) -> Option<String> {
    let fields = fields?;
    keys.iter().find_map(|key| {
        let value = fields.get(*key)?;
        cell_text(value, &OBJECT_KEYS)
    })
}

/// PIF 的源更新时间：`fields.最近更新`（`UPDATEDATE`）。
fn pif_timestamp(pif: &Value) -> Option<String> {
    field_text(pif.get("fields"), &["最近更新", "UPDATEDATE", "更新时间"])
}

/// 单条 PIF → canonical item；编号优先 `pif_no`，退回 `process_inst_id`。
fn map_pif(pif: &Value) -> Result<CanonicalItem, DroppedItem> {
    let fields = pif.get("fields");
    let Some(external_id) = opt_str(pif, "pif_no").or_else(|| opt_str(pif, "process_inst_id"))
    else {
        return Err(drop_item("?", "pif_no"));
    };
    let Some(title) = opt_str(pif, "title").or_else(|| field_text(fields, &["标题", "CASENAME"]))
    else {
        return Err(drop_item(external_id, "title"));
    };
    let mut item = CanonicalItem::new(external_id.clone(), "pif", title);
    item.url = opt_str(pif, "form_open_url");
    item.status = field_text(fields, &["案件状态", "PIFSTATUS"]).or_else(|| opt_str(pif, "state"));
    item.priority = field_text(fields, &["优先级", "CASEPRIORITY"]);
    item.actor = field_text(
        fields,
        &["提交人", "PIF提交人", "负责人", "OWNERUSER", "CLOSEUID"],
    )
    .or_else(|| opt_str(pif, "submitter"));
    let timeline = field_text(fields, &["客户要求时间", "TIMELINE"]);
    item.due_at = timeline.as_deref().and_then(local_ts);
    item.source_updated_at = pif_timestamp(pif).as_deref().and_then(local_ts);
    item.ext = json!({
        "pif_no": pif.get("pif_no").cloned().unwrap_or(Value::Null),
        "app_id": pif.get("app_id").cloned().unwrap_or(Value::Null),
        "process_inst_id": pif.get("process_inst_id").cloned().unwrap_or(Value::Null),
        "state": pif.get("state").cloned().unwrap_or(Value::Null),
        "customer_due": timeline,
        "fields": fields.cloned().unwrap_or(Value::Null),
        "opinions": pif.get("opinions").and_then(Value::as_array).map_or(0, Vec::len),
        "files": pif.get("files").and_then(Value::as_array).map_or(0, Vec::len),
    });
    item.raw = pif.clone();
    Ok(item)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Value {
        json!({
            "pif_no": "PIF202612090001",
            "title": "登录页偶发白屏",
            "state": "unread",
            "app_id": "com.actionsoft.apps.pif",
            "process_inst_id": "1.234.567",
            "form_open_url": "https://example.com/form/open?id=1",
            "fields": {
                "标题": "登录页偶发白屏",
                "案件状态": "处理中",
                "优先级": "高",
                "负责人": "张三",
                "客户要求时间": "2026-12-20 18:00:00",
                "最近更新": "2026-12-09 10:00:00"
            },
            "opinions": [],
            "files": [{"fileName": "a.png"}]
        })
    }

    #[test]
    fn maps_pif_number_title_owner_and_due() {
        let item = map_pif(&sample()).expect("item");
        assert_eq!(item.external_id, "PIF202612090001");
        assert_eq!(item.kind, "pif");
        assert_eq!(item.title, "登录页偶发白屏");
        assert_eq!(item.actor.as_deref(), Some("张三"));
        assert_eq!(item.status.as_deref(), Some("处理中"));
        assert_eq!(item.priority.as_deref(), Some("高"));
        assert_eq!(item.due_at.as_deref(), Some("2026-12-20T18:00:00.000Z"));
        assert_eq!(
            item.url.as_deref(),
            Some("https://example.com/form/open?id=1")
        );
        assert_eq!(item.ext["files"], json!(1));
    }

    #[test]
    fn falls_back_to_process_instance_and_survives_missing_fields() {
        let mut pif = sample();
        pif["pif_no"] = json!("");
        pif["fields"] = json!({});
        let item = map_pif(&pif).expect("item");
        assert_eq!(item.external_id, "1.234.567");
        assert_eq!(item.title, "登录页偶发白屏");
        assert!(item.actor.is_none());
        assert!(item.due_at.is_none());
    }

    #[test]
    fn empty_list_is_success_not_error() {
        let rows =
            rows_of(&json!({"command":"pif","count":0,"items":[]}), "PIF CLI").expect("items");
        assert!(rows.is_empty());
        assert!(rows_of(&json!({"count": 0}), "PIF CLI").is_err());
    }
}

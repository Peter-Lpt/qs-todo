//! AWS PIF 集成（项目内置脚本桥接）。
//!
//! 不新增密钥：默认用项目内置的精简脚本（`integrations/aws.pif/pif.py`，编译期内嵌），
//! 复用本机 `~/.aws-assistant` 登录态（sid 过期会静默重登）。
//! 调试/测试时可用 `aws_pif_script` 配置或 `QS_PIF_SCRIPT` 环境变量覆盖脚本。
//!
//! 输出形状（`{command:"pif", count, items:[{pif_no,title,state,app_id,process_inst_id,
//!   form_open_url,fields{标签:值}}]}`；空列表也算成功，不伪造条目）。
//!
//! 字段映射是防御式的：`fields` 的键是中文标签，不同应用可能缺项；缺 `pif_no`
//! 与 `process_inst_id` 才丢弃，其余缺字段留空，不 panic。

use std::time::Instant;

use serde_json::{Value, json};

use super::{bridge, cell_text, check_item, drop_item, http_timeout, local_ts, opt_str, rows_of};
use crate::adapter::Adapter;
use crate::config::{Config, Credentials, clamp, integer_or, string_or};
use crate::cursor::PageCursor;
use crate::error::{AdapterError, TestOutcome};
use crate::item::{CanonicalItem, DroppedItem, PollBatch};
use crate::plugin::Manifest;
use crate::schema;

/// 默认最多拉 50 条（CLI 没有 `--limit`，在 adapter 侧截断）。
const DEFAULT_LIMIT: i64 = 50;
/// 项目自带的精简 PIF 脚本；编译期内嵌，不依赖个人 skill 目录。
const PIF_SCRIPT: &str = include_str!("../../../../integrations/aws.pif/pif.py");
/// 单批上限：内核单批 ≤500（ADR-0011）。
const MAX_LIMIT: i64 = 500;
/// PIF 单元格对象的展示字段（中文标签 → 值可能被包成对象）。
const OBJECT_KEYS: [&str; 4] = ["displayValue", "text", "name", "value"];
/// CLI 条目标题里的流程/任务前缀（待办无前缀，已办带 `(处理)` 等）。
const TITLE_PREFIXES: [&str; 6] = [
    "(协同)",
    "（协同）",
    "(处理)",
    "（处理）",
    "(阅办)",
    "（阅办）",
];

/// AWS PIF adapter。
#[derive(Default)]
pub struct PifAdapter;

impl PifAdapter {
    /// 配置 schema：唯一事实源是 `integrations/aws.pif/schema.json`（编译期内嵌）。
    pub fn schema() -> Value {
        serde_json::from_str(include_str!("../../../../integrations/aws.pif/schema.json"))
            .expect("schema.json 必须合法")
    }

    /// 调 CLI 的 `pif` 命令；`extra` 是命令参数（脚本本身没有条数参数）。
    fn run(&self, config: &Config, extra: &[String]) -> Result<Vec<Value>, AdapterError> {
        schema::validate_config(&Self::schema(), config)?;
        let timeout = http_timeout(config)?;
        let python = string_or(config, "python", "python3");
        let mut args = vec!["pif".to_owned(), "--json".to_owned()];
        args.extend(extra.iter().cloned());
        let body = match script_override(config) {
            Some(script) => {
                // 测试/调试覆盖：仍然按普通脚本文件执行。
                let mut file_args = vec![script];
                file_args.extend(args);
                bridge::run_json(&python, &file_args, timeout)?
            }
            None => {
                // 内置脚本走 stdin（`python3 -`），不落临时文件、不依赖本机 skill 路径。
                let mut stdin_args = vec!["-".to_owned()];
                stdin_args.extend(args);
                bridge::run_json_with_stdin(&python, &stdin_args, PIF_SCRIPT, timeout)?
            }
        };
        rows_of(&body, "PIF CLI")
    }

    /// 拉当前待办里的 PIF 条目。
    fn fetch(&self, config: &Config) -> Result<Vec<Value>, AdapterError> {
        let state = string_or(config, "state", "all");
        self.run(config, &["--state".to_owned(), state])
    }

    /// 查已办盒子：按 PIF 编号回查已经被我从待办里处理掉的条目。
    fn fetch_history(
        &self,
        config: &Config,
        external_ids: &[String],
    ) -> Result<Vec<Value>, AdapterError> {
        let mut extra = vec![
            "--state".to_owned(),
            "all".to_owned(),
            "--history".to_owned(),
        ];
        extra.extend(external_ids.iter().cloned());
        self.run(config, &extra)
    }
}

/// 可选脚本覆盖：配置 `aws_pif_script` > 环境变量 `QS_PIF_SCRIPT`；都没有就用内置脚本。
fn script_override(config: &Config) -> Option<String> {
    let configured = config
        .get("aws_pif_script")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(bridge::expand_tilde);
    configured.or_else(|| {
        std::env::var("QS_PIF_SCRIPT")
            .ok()
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
            .map(|value| bridge::expand_tilde(&value))
    })
}

impl Adapter for PifAdapter {
    fn manifest(&self) -> Manifest {
        crate::plugin::Manifest::builtin("aws.pif", "AWS PIF", "aws_pif", Self::schema())
            .with_description("项目内置精简脚本：复用本机 aws-assistant 登录态")
            .with_status_map(&[
                // PIF 字典 CS.PIF.STATUS（ActionSoft 平台内置）：只有 Closed/Cancel 是终态，
                // Finash 是「待关闭」，仍可能在待办里等用户确认。
                ("New", "open"),
                ("Accept", "open"),
                ("Execute", "open"),
                ("Proof", "open"),
                ("Finash", "open"),
                ("Closed", "closed"),
                ("Cancel", "cancelled"),
                ("待办", "open"),
                ("办理中", "open"),
                ("未读", "open"),
                ("进行中", "open"),
                ("已完成", "closed"),
                ("已办结", "closed"),
                ("已结束", "closed"),
                ("已关闭", "closed"),
                ("已取消", "cancelled"),
                ("作废", "cancelled"),
            ])
            .with_locators(&["python", "aws_pif_script"])
            .with_default_limit(50)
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

    /// 按 PIF 编号回查已办盒子：处理后的 PIF 会从待办列表消失，但会出现在「已办」。
    ///
    /// 已办 = 我的处理节点已提交，PIF 流程本身可能还在验证/待关闭（Proof/Finash）；
    /// 对本地待办而言它已经不需要我再处理，因此直接标成 `closed` 交给对账。
    fn refresh(
        &self,
        config: &Config,
        _credential: Option<&Credentials>,
        external_ids: &[String],
    ) -> Result<Vec<CanonicalItem>, AdapterError> {
        if external_ids.is_empty() {
            return Ok(Vec::new());
        }
        let rows = self.fetch_history(config, external_ids)?;
        let mut items = Vec::new();
        let mut seen = Vec::new();
        for pif in &rows {
            let Ok(mut item) = map_pif(pif) else {
                continue;
            };
            if !external_ids.iter().any(|id| id == &item.external_id)
                || seen.contains(&item.external_id)
                || check_item(&item).is_err()
            {
                continue;
            }
            item.state = Some("closed".to_owned());
            seen.push(item.external_id.clone());
            items.push(item);
        }
        Ok(items)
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
    let raw_title = opt_str(pif, "title").or_else(|| field_text(fields, &["标题", "CASENAME"]));
    let pif_no = opt_str(pif, "pif_no");
    // CLI 详情缺 PIFNO 时用「标题前 20 字」兜底（如 `(协同)PIF202601230042-[`）：
    // 编号只认 `PIF<数字>`，坏值从标题里取，避免同一单被当成新条目再建一条待办。
    let external_id = pif_no
        .as_deref()
        .and_then(pif_number)
        .or_else(|| raw_title.as_deref().and_then(pif_number))
        .or(pif_no)
        .or_else(|| opt_str(pif, "process_inst_id"));
    let Some(external_id) = external_id else {
        return Err(drop_item("?", "pif_no"));
    };
    let Some(raw_title) = raw_title else {
        return Err(drop_item(external_id, "title"));
    };
    let title = clean_pif_title(&raw_title);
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
    });
    item.raw = pif.clone();
    Ok(item)
}

/// 从文本里找 `PIF<至少 6 位数字>`（CLI 兜底值、标题里都可能出现）。
fn pif_number(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    for index in 0..bytes.len().saturating_sub(2) {
        if !bytes[index..].starts_with(b"PIF") {
            continue;
        }
        let digits: String = text[index + 3..]
            .chars()
            .take_while(|c| c.is_ascii_digit())
            .collect();
        if digits.len() >= 6 {
            return Some(format!("PIF{digits}"));
        }
    }
    None
}

/// 标题去掉来源前缀：`(协同)PIF202601230042-[2026-01-23]-正文` → `正文`。
/// 编号已在 `#PIF…` 徽标里、日期已在 `due_at` 里，标题只留人能读的部分。
fn clean_pif_title(title: &str) -> String {
    let mut text = title.trim();
    // 已办任务标题会叠 `(协同)(处理)` 等前缀，逐个剥掉再处理 PIF 编号前缀。
    loop {
        let rest = TITLE_PREFIXES
            .iter()
            .find_map(|prefix| text.strip_prefix(prefix));
        match rest {
            Some(stripped) => text = stripped.trim_start(),
            None => break,
        }
    }
    if let Some(rest) = strip_pif_prefix(text) {
        text = rest;
    }
    if text.is_empty() {
        title.trim().to_owned()
    } else {
        text.to_owned()
    }
}

/// 只处理紧贴标题开头的 `PIF…` 前缀；紧随的 `[YYYY-MM-DD]` 段也一起去掉。
fn strip_pif_prefix(text: &str) -> Option<&str> {
    if !text.starts_with("PIF") {
        return None;
    }
    let digits = text[3..].chars().take_while(|c| c.is_ascii_digit()).count();
    if digits < 6 {
        return None;
    }
    let mut rest = &text[3 + digits..];
    rest = rest.trim_start_matches(['-', '—', '–']).trim_start();
    if let Some(stripped) = rest.strip_prefix('[')
        && let Some(end) = stripped.find(']')
        && is_date(&stripped[..end])
    {
        rest = stripped[end + 1..]
            .trim_start_matches(['-', '—', '–'])
            .trim_start();
    }
    Some(rest)
}

fn is_date(text: &str) -> bool {
    text.len() == 10 && text.chars().all(|c| c.is_ascii_digit() || c == '-')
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
            }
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
    fn recovers_truncated_pif_no_and_strips_title_prefix() {
        // CLI 详情缺 PIFNO 时的兜底值 = 标题前 20 字（见 aws.py pifdetail.render）。
        let mut pif = sample();
        pif["pif_no"] = json!("(协同)PIF202601230042-[");
        pif["title"] = json!("(协同)PIF202601230042-[2026-01-23]-页面样式不生效-示例客户");
        let item = map_pif(&pif).expect("item");
        assert_eq!(item.external_id, "PIF202601230042");
        assert_eq!(
            item.title, "页面样式不生效-示例客户",
            "编号在 #PIF 徽标里，标题只留正文"
        );
    }

    #[test]
    fn keeps_plain_title_and_non_pif_number() {
        let mut pif = sample();
        pif["pif_no"] = json!("1.234.567");
        pif["title"] = json!("登录页偶发白屏");
        let item = map_pif(&pif).expect("item");
        assert_eq!(item.external_id, "1.234.567");
        assert_eq!(item.title, "登录页偶发白屏");
    }

    #[test]
    fn strips_processed_prefix_from_history_title() {
        let mut pif = sample();
        pif["title"] = json!("(协同)(处理)PIF202601230042-[2026-01-23]-页面样式不生效-示例客户");
        let item = map_pif(&pif).expect("item");
        assert_eq!(item.title, "页面样式不生效-示例客户");
    }

    #[test]
    fn maps_platform_pif_status_dictionary() {
        let manifest = PifAdapter.manifest();
        for status in ["New", "Accept", "Execute", "Proof", "Finash"] {
            assert_eq!(
                manifest.external_state(Some(status)),
                "open",
                "{status} 不是终态"
            );
        }
        assert_eq!(manifest.external_state(Some("Closed")), "closed");
        assert_eq!(manifest.external_state(Some("Cancel")), "cancelled");
        assert_eq!(manifest.external_state(Some("unknown")), "other");
    }

    #[test]
    fn empty_list_is_success_not_error() {
        let rows =
            rows_of(&json!({"command":"pif","count":0,"items":[]}), "PIF CLI").expect("items");
        assert!(rows.is_empty());
        assert!(rows_of(&json!({"count": 0}), "PIF CLI").is_err());
    }
}

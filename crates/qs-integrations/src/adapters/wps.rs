//! WPS 365 多维表格待办集成（本机 CLI 桥接）。
//!
//! 不新增密钥：调用本机已登录的 WPS CLI（token 由 CLI 自己维护）+ 一个链接解析脚本
//! 把分享链接解析成 drive_id/file_id；adapter 只读、不写远端。
//! 外部命令路径：配置项 `cli`/`resolve_script` > 环境变量 `QS_WPS_CLI`/`QS_WPS_RESOLVE_SCRIPT`
//! > 配置错。
//!
//! 取数链路：
//! 1. 解析脚本 `<resolve_script> <link> --json` → `{drive_id, file_id, name}`；
//! 2. `<cli> dbsheet schema get <file_id> -o json` → 选表（按 sheet 名/ID，
//!    缺省取第一张 `xlEtDataBaseSheet`）；
//! 3. `<cli> dbsheet record list <file_id> <sheet_id> --page-size N -o json`
//!    → `data.records[].fields`（**字符串化 JSON**，需二次解析）。
//!
//! 行 → item 按列名取：`title_column` 必填列、`due_column`/`status_column` 可选；
//! 列名对不上时该行 `dropped(schema:title)`，不整批失败。
//!
//! 真实待办表格链接尚未提供 → 映射逻辑用假数据单测覆盖，链路用假 CLI 脚本跑通。

use std::time::Instant;

use serde_json::{Value, json};

use super::{
    bridge, cell_text, check_item, drop_item, external_path, external_path_property, http_timeout,
    json_id, local_ts, opt_str, python_property, timeout_property,
};
use crate::adapter::Adapter;
use crate::config::{Config, Credentials, clamp, integer_or, require_string, string_or};
use crate::cursor::PageCursor;
use crate::error::{AdapterError, TestOutcome};
use crate::item::{CanonicalItem, DroppedItem, PollBatch};
use crate::schema;

/// 默认条数（记录接口按页取，100 是文档示例值）。
const DEFAULT_LIMIT: i64 = 100;
/// 单页上限（WPS 记录接口按页返回，保持 100）。
const MAX_LIMIT: i64 = 100;
/// 默认超时：链路有 3 次 CLI 调用。
const DEFAULT_TIMEOUT_MS: i64 = 25_000;
/// 联系人/多选等单元格对象的展示字段。
const OBJECT_KEYS: [&str; 5] = ["nickName", "displayValue", "text", "name", "value"];

/// 选中的表与文件。
#[derive(Debug, Clone, PartialEq, Eq)]
struct SheetTarget {
    drive_id: Option<String>,
    file_id: String,
    sheet_id: String,
    sheet_name: String,
}

/// WPS 365 表格待办 adapter。
#[derive(Default)]
pub struct WpsAdapter;

impl WpsAdapter {
    /// 配置 schema（与 `integrations/wps/schema.json` 必须一致）。
    pub fn schema() -> Value {
        json!({
            "type": "object",
            "properties": {
                "cli": external_path_property("WPS CLI 可执行文件的路径", "QS_WPS_CLI"),
                "python": python_property(),
                "resolve_script": external_path_property(
                    "链接解析脚本的路径（把分享链接换成 drive_id/file_id）",
                    "QS_WPS_RESOLVE_SCRIPT"
                ),
                "link": {
                    "type": "string",
                    "description": "待办表格的 kdocs.cn 链接（/l/ 分享链接或带 fileId 的工作空间链接）"
                },
                "sheet": {
                    "type": "string",
                    "description": "可选：数据表名或 ID；不填取第一张多维表"
                },
                "title_column": {
                    "type": "string",
                    "description": "标题列名（该列为空的行会被丢弃）",
                    "default": "标题"
                },
                "due_column": {
                    "type": "string",
                    "description": "截止时间列名（可留空；日期无时区的按 UTC 标注）",
                    "default": "截止时间"
                },
                "status_column": {
                    "type": "string",
                    "description": "状态列名（可留空）",
                    "default": "状态"
                },
                "limit": {
                    "type": "integer",
                    "description": "单次最多拉取行数，默认 100，上限 100（记录接口按页取）",
                    "default": DEFAULT_LIMIT
                },
                "timeout_ms": timeout_property(DEFAULT_TIMEOUT_MS, "单次 CLI 调用超时")
            },
            "required": ["link"]
        })
    }

    /// 解析链接 + 选表（不读记录）。
    fn resolve_target(&self, config: &Config) -> Result<SheetTarget, AdapterError> {
        schema::validate_config(&Self::schema(), config)?;
        let timeout = http_timeout(config)?;
        let python = string_or(config, "python", "python3");
        let resolve_script = external_path(config, "resolve_script", "QS_WPS_RESOLVE_SCRIPT")?;
        let link = require_string(config, "link")?;
        let cli = external_path(config, "cli", "QS_WPS_CLI")?;

        let resolved = bridge::run_json(
            &python,
            &[resolve_script, link, "--json".to_owned()],
            timeout,
        )?;
        let file_id = json_id(
            resolved
                .get("file_id")
                .ok_or_else(|| AdapterError::config("resolve_link.py 输出缺少 file_id"))?,
        )
        .ok_or_else(|| AdapterError::config("resolve_link.py 的 file_id 不是字符串/数字"))?;
        let drive_id = resolved.get("drive_id").and_then(json_id);

        let schema_body = bridge::run_json(
            &cli,
            &[
                "dbsheet".to_owned(),
                "schema".to_owned(),
                "get".to_owned(),
                file_id.clone(),
                "-o".to_owned(),
                "json".to_owned(),
            ],
            timeout,
        )?;
        bridge::ensure_success(&schema_body, "WPS dbsheet schema")?;
        let data = schema_body.get("data").unwrap_or(&schema_body);
        let sheets = data
            .get("sheets")
            .and_then(Value::as_array)
            .filter(|sheets| !sheets.is_empty())
            .ok_or_else(|| AdapterError::config("WPS 表格 schema 里没有数据表"))?;

        let wanted = opt_str(config, "sheet");
        let sheet = match wanted {
            Some(wanted) => sheets
                .iter()
                .find(|sheet| sheet_matches(sheet, &wanted))
                .ok_or_else(|| {
                    let names: Vec<&str> = sheets
                        .iter()
                        .filter_map(|sheet| sheet["name"].as_str())
                        .collect();
                    AdapterError::config(format!(
                        "WPS 表格里找不到 sheet「{wanted}」（可选：{}）",
                        names.join(" / ")
                    ))
                })?,
            None => sheets
                .iter()
                .find(|sheet| sheet["sheet_type"].as_str() == Some("xlEtDataBaseSheet"))
                .unwrap_or(&sheets[0]),
        };
        let sheet_id = sheet
            .get("id")
            .and_then(json_id)
            .ok_or_else(|| AdapterError::config("WPS 数据表缺少 id"))?;
        let sheet_name = sheet["name"].as_str().unwrap_or_default().to_owned();
        Ok(SheetTarget {
            drive_id,
            file_id,
            sheet_id,
            sheet_name,
        })
    }

    /// 读一页记录行。
    fn fetch_rows(
        &self,
        config: &Config,
        limit: i64,
    ) -> Result<(SheetTarget, Vec<Value>), AdapterError> {
        let target = self.resolve_target(config)?;
        let timeout = http_timeout(config)?;
        let cli = external_path(config, "cli", "QS_WPS_CLI")?;
        let body = bridge::run_json(
            &cli,
            &[
                "dbsheet".to_owned(),
                "record".to_owned(),
                "list".to_owned(),
                target.file_id.clone(),
                target.sheet_id.clone(),
                "--page-size".to_owned(),
                limit.to_string(),
                "-o".to_owned(),
                "json".to_owned(),
            ],
            timeout,
        )?;
        bridge::ensure_success(&body, "WPS dbsheet records")?;
        let data = body.get("data").unwrap_or(&body);
        let records = data
            .get("records")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        Ok((target, records))
    }
}

/// sheet 配置可以写 ID 也可以写名字。
fn sheet_matches(sheet: &Value, wanted: &str) -> bool {
    sheet["name"].as_str() == Some(wanted)
        || sheet.get("id").and_then(json_id).as_deref() == Some(wanted)
}

impl Adapter for WpsAdapter {
    fn kind(&self) -> &'static str {
        "wps"
    }

    fn config_schema(&self) -> Value {
        Self::schema()
    }

    fn test_connection(&self, config: &Config, _credential: Option<&Credentials>) -> TestOutcome {
        let started = Instant::now();
        match self.resolve_target(config) {
            Ok(target) => TestOutcome::ok(
                started.elapsed().as_millis() as u64,
                format!(
                    "WPS 表格可读：{}（file {} / sheet {} {}）",
                    target.sheet_name, target.file_id, target.sheet_id, target.sheet_name
                ),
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
        let (target, records) = self.fetch_rows(config, limit)?;
        let title_column = string_or(config, "title_column", "标题");
        let due_column = string_or(config, "due_column", "截止时间");
        let status_column = string_or(config, "status_column", "状态");
        let link = opt_str(config, "link");

        let mut batch = PollBatch::default();
        for record in records.iter().take(limit as usize) {
            match map_row(
                record,
                &target,
                &title_column,
                &due_column,
                &status_column,
                link.as_deref(),
            ) {
                Ok(item) => match check_item(&item) {
                    Ok(()) => batch.items.push(item),
                    Err(dropped) => batch.dropped.push(dropped),
                },
                Err(dropped) => batch.dropped.push(dropped),
            }
        }

        // 表格行没有统一的源更新时间列 → 水位不前进，cursor 只用于让后台轮询能续跑。
        let mut cursor = PageCursor::decode(cursor);
        cursor.advance(false, &[]);
        batch.next_cursor = Some(cursor.encode());
        Ok(batch)
    }
}

/// 记录行 → canonical item。`fields` 是字符串化 JSON（文档实测），也兼容已解析对象。
fn map_row(
    record: &Value,
    target: &SheetTarget,
    title_column: &str,
    due_column: &str,
    status_column: &str,
    link: Option<&str>,
) -> Result<CanonicalItem, DroppedItem> {
    let fields = match record.get("fields") {
        Some(Value::String(text)) => {
            serde_json::from_str::<Value>(text).map_err(|_| drop_item("?", "fields"))?
        }
        Some(value) => value.clone(),
        None => Value::Null,
    };
    let Some(title) = cell(fields.get(title_column)) else {
        return Err(drop_item("?", "title"));
    };
    let external_id = record
        .get("id")
        .and_then(json_id)
        .or_else(|| fields.get("ID").and_then(json_id))
        .unwrap_or_else(|| title.clone());
    let mut item = CanonicalItem::new(external_id, "task", title);
    item.status = cell(fields.get(status_column));
    let due = cell(fields.get(due_column));
    item.due_at = due.as_deref().and_then(local_ts);
    item.url = link.map(str::to_owned);
    item.group_hint = Some(target.sheet_name.clone());
    item.ext = json!({
        "sheet": target.sheet_name,
        "sheet_id": target.sheet_id,
        "file_id": target.file_id,
        "drive_id": target.drive_id,
        "due_raw": due,
        "fields": fields,
    });
    item.raw = record.clone();
    Ok(item)
}

/// 单元格 → 文本（WPS 值可能是字符串/数字/联系人对象/多选数组）。
fn cell(value: Option<&Value>) -> Option<String> {
    value.and_then(|value| cell_text(value, &OBJECT_KEYS))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target() -> SheetTarget {
        SheetTarget {
            drive_id: Some("drive-1".to_owned()),
            file_id: "file-1".to_owned(),
            sheet_id: "1".to_owned(),
            sheet_name: "待办".to_owned(),
        }
    }

    fn record(fields: Value) -> Value {
        json!({ "id": "r1", "fields": fields.to_string() })
    }

    #[test]
    fn maps_row_by_configured_columns() {
        let record = record(json!({
            "标题": "写周报",
            "截止时间": "2026-12-12 18:00:00",
            "状态": "未开始",
            "负责人": {"nickName": "李四"}
        }));
        let item = map_row(
            &record,
            &target(),
            "标题",
            "截止时间",
            "状态",
            Some("https://kdocs.cn/l/x"),
        )
        .expect("item");
        assert_eq!(item.external_id, "r1");
        assert_eq!(item.title, "写周报");
        assert_eq!(item.status.as_deref(), Some("未开始"));
        assert_eq!(item.due_at.as_deref(), Some("2026-12-12T18:00:00.000Z"));
        assert_eq!(item.url.as_deref(), Some("https://kdocs.cn/l/x"));
        assert_eq!(item.ext["sheet"], json!("待办"));
        assert_eq!(item.ext["fields"]["负责人"]["nickName"], json!("李四"));
    }

    #[test]
    fn drops_row_when_title_column_missing() {
        let record = record(json!({ "名称": "写周报" }));
        let dropped =
            map_row(&record, &target(), "标题", "截止时间", "状态", None).expect_err("must drop");
        assert_eq!(dropped.reason, "schema:title");
    }

    #[test]
    fn accepts_object_fields_and_numeric_sheet_id() {
        let record = json!({ "id": 42, "fields": {"标题": "评审"} });
        let item = map_row(&record, &target(), "标题", "截止时间", "状态", None).expect("item");
        assert_eq!(item.external_id, "42");
        assert!(item.due_at.is_none());
        assert!(sheet_matches(&json!({"id": 1, "name": "待办"}), "1"));
        assert!(sheet_matches(&json!({"id": 1, "name": "待办"}), "待办"));
        assert!(!sheet_matches(&json!({"id": 1, "name": "待办"}), "其它"));
    }
}

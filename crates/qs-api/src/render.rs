//! 视图渲染（ADR-0004）：同一投影编码为 md / text，字段集合与 json 完全一致。
//!
//! 渲染器只接收「已投影的行 + 字段顺序」，不读实体定义，保证三种格式同字段集合。

use serde_json::{Map, Value};

/// 单元格文本：`null` → 空串；标量原样；数组/对象 → 紧凑 JSON。
pub fn cell(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.to_string(),
        other => other.to_string(),
    }
}

/// 渲染 Markdown 表格（表头 + 分隔行 + 数据行，末尾换行）。
pub fn render_md(fields: &[&str], rows: &[Map<String, Value>]) -> String {
    let mut out = String::new();
    out.push_str("| ");
    out.push_str(&fields.join(" | "));
    out.push_str(" |\n|");
    for _ in fields {
        out.push_str("---|");
    }
    out.push('\n');
    for row in rows {
        out.push_str("| ");
        for field in fields {
            out.push_str(&cell(row.get(*field).unwrap_or(&Value::Null)));
            out.push_str(" | ");
        }
        // 去掉每行末尾多出的一个空格，保持 `| a | b |` 形状
        out.truncate(out.len() - 1);
        out.push('\n');
    }
    out
}

/// 渲染制表符分隔纯文本（首行字段名，后续为值行，末尾换行）。
pub fn render_text(fields: &[&str], rows: &[Map<String, Value>]) -> String {
    let mut out = String::new();
    out.push_str(&fields.join("\t"));
    out.push('\n');
    for row in rows {
        let cells: Vec<String> = fields
            .iter()
            .map(|f| cell(row.get(*f).unwrap_or(&Value::Null)))
            .collect();
        out.push_str(&cells.join("\t"));
        out.push('\n');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn fixture_row() -> Map<String, Value> {
        json!({
            "id": "01930f00-0000-7000-8000-000000000001",
            "rev": 3,
            "title": "写周报",
            "status": "todo",
            "priority": "P2",
            "due_at": "2026-12-09T02:00:00.000Z",
            "group_id": "g_work",
            "updated_at": "2026-12-08T09:00:00.000Z",
            "executing": false
        })
        .as_object()
        .expect("object")
        .clone()
    }

    const FIELDS: &[&str] = &[
        "id",
        "rev",
        "title",
        "status",
        "priority",
        "due_at",
        "group_id",
        "updated_at",
        "executing",
    ];

    #[test]
    fn md_matches_contract_fixture() {
        let out = render_md(FIELDS, &[fixture_row()]);
        assert_eq!(
            out,
            "| id | rev | title | status | priority | due_at | group_id | updated_at | executing |\n\
             |---|---|---|---|---|---|---|---|---|\n\
             | 01930f00-0000-7000-8000-000000000001 | 3 | 写周报 | todo | P2 | 2026-12-09T02:00:00.000Z | g_work | 2026-12-08T09:00:00.000Z | false |\n"
        );
    }

    #[test]
    fn text_matches_contract_fixture() {
        let out = render_text(FIELDS, &[fixture_row()]);
        assert_eq!(
            out,
            "id\trev\ttitle\tstatus\tpriority\tdue_at\tgroup_id\tupdated_at\texecuting\n\
             01930f00-0000-7000-8000-000000000001\t3\t写周报\ttodo\tP2\t2026-12-09T02:00:00.000Z\tg_work\t2026-12-08T09:00:00.000Z\tfalse\n"
        );
    }

    #[test]
    fn null_cell_is_empty() {
        assert_eq!(cell(&Value::Null), "");
    }
}

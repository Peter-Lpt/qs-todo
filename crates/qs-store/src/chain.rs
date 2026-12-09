//! 触发链 v1（ADR-0015）：触发器条件匹配、plan 模板渲染、dry-run 预览。
//!
//! 本模块只做纯计算与只读查询；真正的写盘仍走 `Mutations::apply`（ADR-0002 单写入口）。

use qs_core::{ErrorCode, QsError, time};
use rusqlite::{OptionalExtension, params};
use serde_json::{Map, Value, json};

use crate::Db;

/// 一条触发器配置（从 `triggers` 表读出）。
#[derive(Debug, Clone)]
pub struct TriggerRow {
    pub id: String,
    pub name: String,
    pub enabled: bool,
    pub dry_run: bool,
    pub when: Value,
    pub then: Value,
    pub cooldown_s: i64,
    pub max_per_batch: i64,
    pub last_fired_at: Option<String>,
    pub fire_count: i64,
    pub ok_count: i64,
}

/// 触发器条件求值：source 相等 + conditions 全部 AND（ADR-0015 §3）。
pub fn matches(when: &Value, item: &Value) -> bool {
    if let Some(source) = when["source"].as_str()
        && item["source_id"].as_str() != Some(source)
    {
        return false;
    }
    let Some(conditions) = when["conditions"].as_array() else {
        return true;
    };
    conditions.iter().all(|cond| match_condition(cond, item))
}

fn match_condition(cond: &Value, item: &Value) -> bool {
    let field = cond["field"].as_str().unwrap_or_default();
    let op = cond["op"].as_str().unwrap_or("eq");
    let expected = cond.get("value").cloned().unwrap_or(Value::Null);
    let actual = field_value(item, field);
    let actual_str = json_str(&actual);
    match op {
        "eq" => actual_str == json_str(&expected),
        "ne" => actual_str != json_str(&expected),
        "contains" | "like" => actual_str.contains(&json_str(&expected)),
        _ => false,
    }
}

/// 支持 `a.b` 形式的嵌套取值。
fn field_value(item: &Value, field: &str) -> Value {
    let mut cursor = item;
    for part in field.split('.') {
        match cursor.get(part) {
            Some(next) => cursor = next,
            None => return Value::Null,
        }
    }
    cursor.clone()
}

fn json_str(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

/// 模板变量替换：`{{item.title}}` / `{{trigger.name}}` / `{{now}}`。
fn substitute(template: &str, item: &Value, trigger: &TriggerRow, now: &str) -> String {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(start) = rest.find("{{") {
        out.push_str(&rest[..start]);
        let tail = &rest[start + 2..];
        let Some(end) = tail.find("}}") else {
            out.push_str(&rest[start..]);
            return out;
        };
        let key = tail[..end].trim();
        let value = match key.strip_prefix("item.") {
            Some(path) => json_str(&field_value(item, path)),
            None => match key {
                "trigger.id" => trigger.id.clone(),
                "trigger.name" => trigger.name.clone(),
                "now" => now.to_owned(),
                _ => String::new(),
            },
        };
        out.push_str(&value);
        rest = &tail[end + 2..];
    }
    out.push_str(rest);
    out
}

/// 渲染一条命中项的计划（不落库）。
///
/// 返回形状：`{"action":"create_todo","task":{…}}` 或
/// `{"action":"dispatch","task":{…}|null,"dispatch":{…}}`。
pub fn plan_for(then: &Value, item: &Value, trigger: &TriggerRow, now: &str) -> Value {
    let action = then["action"].as_str().unwrap_or("create_todo");
    let template = then
        .get("plan_template")
        .cloned()
        .unwrap_or_else(|| json!({}));
    let render = |key: &str| -> Option<String> {
        template
            .get(key)
            .and_then(Value::as_str)
            .map(|raw| substitute(raw, item, trigger, now))
    };
    match action {
        "dispatch" => {
            let mut dispatch = Map::new();
            for key in ["runner", "repo", "brief"] {
                if let Some(value) = render(key) {
                    dispatch.insert(key.to_owned(), Value::String(value));
                }
            }
            dispatch.insert(
                "auto_complete_task".to_owned(),
                template
                    .get("auto_complete_task")
                    .cloned()
                    .unwrap_or(json!(true)),
            );
            let task = match render("task_id") {
                Some(task_id) => json!({ "id": task_id }),
                None => json!({
                    "title": render("title").unwrap_or_else(|| {
                        item["title"].as_str().unwrap_or("未命名派发").to_owned()
                    }),
                    "priority": template.get("priority").cloned().unwrap_or(Value::Null),
                }),
            };
            json!({ "action": "dispatch", "task": task, "dispatch": dispatch })
        }
        _ => json!({
            "action": "create_todo",
            "task": {
                "title": render("title").unwrap_or_else(|| {
                    item["title"].as_str().unwrap_or("未命名待办").to_owned()
                }),
                "priority": template.get("priority").cloned().unwrap_or(Value::Null),
                "due_at": template.get("due_at").cloned().unwrap_or(Value::Null),
            },
        }),
    }
}

/// 从 `triggers` 表读一条（连接版，供事务内使用）。
pub fn load_trigger_conn(
    conn: &rusqlite::Connection,
    id: &str,
) -> Result<Option<TriggerRow>, QsError> {
    conn.query_row(
        "SELECT id, name, enabled, dry_run, when_json, then_json, cooldown_s, max_per_batch,
                    last_fired_at, fire_count, ok_count
             FROM triggers WHERE id = ?1 AND deleted_at IS NULL",
        params![id],
        |row| {
            let when: String = row.get(4)?;
            let then: String = row.get(5)?;
            Ok(TriggerRow {
                id: row.get(0)?,
                name: row.get(1)?,
                enabled: row.get::<_, i64>(2)? != 0,
                dry_run: row.get::<_, i64>(3)? != 0,
                when: serde_json::from_str(&when).unwrap_or_else(|_| json!({})),
                then: serde_json::from_str(&then).unwrap_or_else(|_| json!({})),
                cooldown_s: row.get(6)?,
                max_per_batch: row.get(7)?,
                last_fired_at: row.get(8)?,
                fire_count: row.get(9)?,
                ok_count: row.get(10)?,
            })
        },
    )
    .optional()
    .map_err(|error| QsError::new(ErrorCode::InternalError, format!("storage error: {error}")))
}

/// 从 `triggers` 表读一条（软删过滤）。
pub fn load_trigger(db: &Db, id: &str) -> Result<Option<TriggerRow>, QsError> {
    load_trigger_conn(db.conn(), id)
}

/// 是否仍在冷却期（`last_fired_at + cooldown_s > now`）。
pub fn in_cooldown(trigger: &TriggerRow, now: &str) -> bool {
    let Some(last) = trigger.last_fired_at.as_deref() else {
        return false;
    };
    let (Ok(last), Ok(now)) = (time::parse_ts(last), time::parse_ts(now)) else {
        return false;
    };
    (now - last).whole_seconds() < trigger.cooldown_s
}

/// 按 id 批量读 items（连接版，软删过滤，保持入参顺序）。
pub fn load_items_conn(conn: &rusqlite::Connection, ids: &[String]) -> Result<Vec<Value>, QsError> {
    let mut out = Vec::with_capacity(ids.len());
    for id in ids {
        let row = conn
            .query_row(
                "SELECT id, source_id, external_id, kind, title, summary, priority, status,
                        unread, received_at
                 FROM items WHERE id = ?1 AND deleted_at IS NULL",
                params![id],
                |row| {
                    Ok(json!({
                        "id": row.get::<_, String>(0)?,
                        "source_id": row.get::<_, String>(1)?,
                        "external_id": row.get::<_, String>(2)?,
                        "kind": row.get::<_, String>(3)?,
                        "title": row.get::<_, String>(4)?,
                        "summary": row.get::<_, Option<String>>(5)?,
                        "priority": row.get::<_, Option<String>>(6)?,
                        "status": row.get::<_, String>(7)?,
                        "unread": row.get::<_, i64>(8)? != 0,
                        "received_at": row.get::<_, String>(9)?,
                    }))
                },
            )
            .optional()
            .map_err(|error| {
                QsError::new(ErrorCode::InternalError, format!("storage error: {error}"))
            })?;
        if let Some(row) = row {
            out.push(row);
        }
    }
    Ok(out)
}

/// 按 id 批量读 items（软删过滤）。
pub fn load_items(db: &Db, ids: &[String]) -> Result<Vec<Value>, QsError> {
    load_items_conn(db.conn(), ids)
}

/// dry-run：只算「将要写的 ops」，不落库（ADR-0015 §3）。
pub fn dry_run(
    db: &Db,
    trigger_id: &str,
    candidates: &[Value],
    now: &str,
) -> Result<Value, QsError> {
    let Some(trigger) = load_trigger(db, trigger_id)? else {
        return Err(QsError::with_details(
            ErrorCode::NotFound,
            "trigger not found",
            json!({ "entity": "trigger", "entity_id": trigger_id }),
        ));
    };
    let hits: Vec<&Value> = candidates
        .iter()
        .filter(|item| matches(&trigger.when, item))
        .take(trigger.max_per_batch.max(0) as usize)
        .collect();
    let mut matched = Vec::with_capacity(hits.len());
    let mut ops: Vec<Value> = Vec::new();
    let mut task_refs = 0usize;
    for item in &hits {
        matched.push(json!({ "item_id": item["id"], "title": item["title"] }));
        let plan = plan_for(&trigger.then, item, &trigger, now);
        if plan["action"] == "dispatch" {
            let mut task_ref = None;
            if plan["task"].get("id").is_none() {
                ops.push(json!({
                    "op": "task.create",
                    "title": plan["task"]["title"],
                    "priority": plan["task"]["priority"],
                }));
                task_ref = Some(task_refs);
                task_refs += 1;
            }
            let mut dispatch = plan["dispatch"].clone();
            if let Some(index) = task_ref {
                dispatch["task_ref"] = json!(index);
            } else if let Some(id) = plan["task"].get("id") {
                dispatch["task_id"] = id.clone();
            }
            dispatch["trigger_id"] = json!(trigger.id);
            ops.push(json!({ "op": "dispatch", "body": dispatch }));
        } else {
            ops.push(json!({
                "op": "task.create",
                "title": plan["task"]["title"],
                "priority": plan["task"]["priority"],
                "due_at": plan["task"]["due_at"],
            }));
        }
    }
    Ok(json!({
        "version": qs_core::version::BATCH,
        "mutation_id": Value::Null,
        "changes": [],
        "undo_hint": Value::Null,
        "dry_run": true,
        "trigger_id": trigger.id,
        "cooldown_active": in_cooldown(&trigger, now),
        "matched": matched,
        "ops": ops,
    }))
}

/// 事务内写一条日志（不产生 change，保持 I3-1：事件数 == changes 数）。
#[allow(clippy::too_many_arguments)]
pub fn write_log(
    tx: &rusqlite::Transaction<'_>,
    id: &str,
    level: &str,
    category: &str,
    trace_id: Option<&str>,
    trigger_id: Option<&str>,
    batch_id: Option<&str>,
    execution_id: Option<&str>,
    hook_event_id: Option<&str>,
    message: &str,
    detail: &Value,
    at: &str,
) -> Result<(), QsError> {
    let db_err = |error: rusqlite::Error| {
        QsError::new(ErrorCode::InternalError, format!("storage error: {error}"))
    };
    tx.execute(
        "INSERT INTO logs
           (id, rev, level, category, trace_id, trigger_id, batch_id, execution_id, hook_event_id,
            message, detail, created_at, updated_at)
         VALUES (?1, 1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?11)",
        params![
            id,
            level,
            category,
            trace_id,
            trigger_id,
            batch_id,
            execution_id,
            hook_event_id,
            message,
            detail.to_string(),
            at
        ],
    )
    .map_err(db_err)?;
    Ok(())
}

//! 触发链 v1（ADR-0015）存储层验收：triage 状态机 / trigger CRUD+fire / dispatch /
//! hook.finish 幂等 / logs 派生 / 新视图 / undo 反写。

use std::collections::HashMap;

use qs_core::ErrorCode;
use qs_store::Db;
use qs_store::migrate::migrate_qs;
use qs_store::mutation::Mutations;
use qs_store::query;
use serde_json::{Value, json};

const DEVICE: &str = "test-device";

fn setup() -> Db {
    let db = Db::open_in_memory().expect("open");
    migrate_qs(&db).expect("migrate");
    db
}

fn apply(db: &Db, id: &str, ops: Vec<Value>) -> Result<Vec<Value>, qs_core::QsError> {
    Mutations::new(db, DEVICE)
        .apply(id, &ops, false)
        .map(|outcome| outcome.changes)
}

fn count(db: &Db, sql: &str) -> i64 {
    db.conn()
        .query_row(sql, [], |row| row.get(0))
        .expect("count")
}

fn seed_item(db: &Db) -> String {
    apply(
        db,
        "mut-item-1",
        vec![json!({
            "op": "item.upsert",
            "id": "item-1",
            "source_id": "zentao",
            "external_id": "zt-1",
            "kind": "bug",
            "title": "禅道 P0 缺陷：登录失败",
            "priority": "P0",
            "received_at": "2026-12-08T00:00:00.000Z"
        })],
    )
    .expect("item");
    "item-1".to_owned()
}

fn create_trigger(db: &Db, id: &str, body: Value) {
    let mut op = json!({ "op": "trigger.create", "id": id });
    for (key, value) in body.as_object().expect("object") {
        op[key] = value.clone();
    }
    apply(db, &format!("mut-{id}"), vec![op]).expect("trigger.create");
}

fn fire(db: &Db, mutation: &str, trigger_id: &str) -> Result<Vec<Value>, qs_core::QsError> {
    apply(
        db,
        mutation,
        vec![
            json!({ "op": "trigger.fire", "trigger_id": trigger_id, "items": [{
            "id": "item-1",
            "source_id": "zentao",
            "title": "禅道 P0 缺陷：登录失败",
            "priority": "P0"
        }] }),
        ],
    )
}

#[test]
fn triage_records_state_and_marks_item() {
    let db = setup();
    seed_item(&db);
    apply(
        &db,
        "mut-task-1",
        vec![json!({ "op": "task.create", "id": "task-1", "title": "处理 P0" })],
    )
    .expect("task");

    let changes = apply(
        &db,
        "mut-triage-1",
        vec![json!({
            "op": "triage",
            "item_id": "item-1",
            "state": "valid",
            "task_id": "task-1",
            "actor": "agent"
        })],
    )
    .expect("triage");
    let ops: Vec<&str> = changes
        .iter()
        .map(|change| change["op"].as_str().unwrap_or_default())
        .collect();
    assert!(ops.contains(&"triage.recorded"), "{ops:?}");
    assert!(ops.contains(&"item.updated"), "{ops:?}");

    let (state, task_id): (String, String) = db
        .conn()
        .query_row(
            "SELECT state, task_id FROM triage WHERE item_id = 'item-1'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("triage row");
    assert_eq!(state, "valid");
    assert_eq!(task_id, "task-1");
    let item_status: String = db
        .conn()
        .query_row("SELECT status FROM items WHERE id = 'item-1'", [], |row| {
            row.get(0)
        })
        .expect("item status");
    assert_eq!(item_status, "triaged");

    // invalid/done/other 允许不带 reason/note（一键分诊；契约已同步）。
    let second = apply(
        &db,
        "mut-triage-invalid",
        vec![json!({ "op": "triage", "item_id": "item-1", "state": "invalid" })],
    )
    .expect("invalid triage without reason");
    assert!(second.iter().any(|c| c["op"] == json!("triage.recorded")));
    let triage_rows: i64 = db
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM triage WHERE item_id = 'item-1'",
            [],
            |row| row.get(0),
        )
        .expect("count triage");
    assert_eq!(triage_rows, 2);

    // 反例：valid 必须引用 task_id 或 dispatch_id。
    let error = apply(
        &db,
        "mut-triage-bad",
        vec![json!({ "op": "triage", "item_id": "item-1", "state": "valid" })],
    )
    .expect_err("valid triage without task/dispatch");
    assert_eq!(error.code, ErrorCode::InvalidArgument);
}

#[test]
fn trigger_fire_creates_task_and_log() {
    let db = setup();
    seed_item(&db);
    create_trigger(
        &db,
        "trigger-1",
        json!({
            "name": "禅道 P0 建待办",
            "when": { "source": "zentao", "conditions": [
                { "field": "priority", "op": "eq", "value": "P0" }
            ]},
            "then": { "action": "create_todo", "plan_template": {
                "title": "处理 {{item.title}}", "priority": "P1"
            }},
            "cooldown_s": 0
        }),
    );
    let changes = fire(&db, "mut-fire-1", "trigger-1").expect("fire");
    let ops: Vec<&str> = changes
        .iter()
        .map(|change| change["op"].as_str().unwrap_or_default())
        .collect();
    assert!(ops.contains(&"task.create"), "{ops:?}");
    assert!(ops.contains(&"trigger.fire"), "{ops:?}");

    assert_eq!(count(&db, "SELECT COUNT(*) FROM tasks"), 1);
    assert_eq!(count(&db, "SELECT COUNT(*) FROM logs"), 1);
    let (fire_count, last_fired): (i64, Option<String>) = db
        .conn()
        .query_row(
            "SELECT fire_count, last_fired_at FROM triggers WHERE id = 'trigger-1'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("trigger row");
    assert_eq!(fire_count, 1);
    assert!(last_fired.is_some());
    let title: String = db
        .conn()
        .query_row("SELECT title FROM tasks", [], |row| row.get(0))
        .expect("task title");
    assert_eq!(title, "处理 禅道 P0 缺陷：登录失败");

    // 冷却内再次触发 → 0 change。
    db.conn()
        .execute(
            "UPDATE triggers SET cooldown_s = 3600 WHERE id = 'trigger-1'",
            [],
        )
        .expect("cooldown");
    let changes = fire(&db, "mut-fire-2", "trigger-1").expect("fire again");
    assert!(changes.is_empty());
    assert_eq!(count(&db, "SELECT COUNT(*) FROM logs"), 2);
}

#[test]
fn trigger_dry_run_only_logs_and_disabled_is_rejected() {
    let db = setup();
    seed_item(&db);
    create_trigger(
        &db,
        "trigger-dry",
        json!({
            "name": "观察期",
            "dry_run": true,
            "when": { "source": "zentao" },
            "then": { "action": "create_todo", "plan_template": { "title": "{{item.title}}" } },
            "cooldown_s": 0
        }),
    );
    let changes = fire(&db, "mut-dry-1", "trigger-dry").expect("dry fire");
    assert!(changes.is_empty(), "{changes:?}");
    assert_eq!(count(&db, "SELECT COUNT(*) FROM tasks"), 0);
    let message: String = db
        .conn()
        .query_row("SELECT message FROM logs", [], |row| row.get(0))
        .expect("log");
    assert!(message.contains("dry-run"), "{message}");

    // 禁用后 fire → 403。
    apply(
        &db,
        "mut-disable",
        vec![json!({ "op": "trigger.update", "id": "trigger-dry", "enabled": false })],
    )
    .expect("disable");
    let error = fire(&db, "mut-dry-2", "trigger-dry").expect_err("disabled");
    assert_eq!(error.code, ErrorCode::Forbidden);
}

#[test]
fn trigger_dispatch_creates_dispatch_and_marks_task() {
    let db = setup();
    seed_item(&db);
    apply(
        &db,
        "mut-task-d",
        vec![json!({ "op": "task.create", "id": "task-9", "title": "已有任务" })],
    )
    .expect("task");
    create_trigger(
        &db,
        "trigger-dispatch",
        json!({
            "name": "禅道派发",
            "when": { "source": "zentao", "conditions": [
                { "field": "title", "op": "contains", "value": "登录" }
            ]},
            "then": { "action": "dispatch", "plan_template": {
                "task_id": "task-9",
                "runner": "dsh",
                "repo": "qs-todo",
                "brief": "修复：{{item.title}}"
            }},
            "cooldown_s": 0
        }),
    );
    fire(&db, "mut-fire-d", "trigger-dispatch").expect("fire");
    let (status, runner, brief, task_id): (String, String, String, String) = db
        .conn()
        .query_row(
            "SELECT status, runner, brief, task_id FROM dispatches",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .expect("dispatch");
    assert_eq!(status, "pending");
    assert_eq!(runner, "dsh");
    assert_eq!(task_id, "task-9");
    assert!(brief.contains("登录"), "{brief}");
    let state: String = db
        .conn()
        .query_row("SELECT state FROM tasks WHERE id = 'task-9'", [], |row| {
            row.get(0)
        })
        .expect("task state");
    assert_eq!(state, "dispatched");
}

#[test]
fn hook_finish_is_idempotent_and_completes_task() {
    let db = setup();
    apply(
        &db,
        "mut-task-h",
        vec![json!({ "op": "task.create", "id": "task-h", "title": "hook 完成" })],
    )
    .expect("task");
    apply(
        &db,
        "mut-attach",
        vec![json!({
            "op": "execution.attach",
            "task_id": "task-h",
            "session_id": "sess-1",
            "runner": "dsh"
        })],
    )
    .expect("attach");
    let execution_id: String = db
        .conn()
        .query_row("SELECT id FROM executions", [], |row| row.get(0))
        .expect("execution");

    let changes = apply(
        &db,
        "mut-hook-1",
        vec![json!({
            "op": "hook.finish",
            "hook_event_id": "evt-1",
            "execution_id": execution_id,
            "status": "done",
            "summary": "已修复"
        })],
    )
    .expect("hook");
    let ops: Vec<&str> = changes
        .iter()
        .map(|change| change["op"].as_str().unwrap_or_default())
        .collect();
    assert!(ops.contains(&"execution.finished"), "{ops:?}");
    assert!(ops.contains(&"task.complete"), "{ops:?}");

    let (status, state, done_source, hook_done): (String, String, String, Option<String>) = db
        .conn()
        .query_row(
            "SELECT status, state, done_source, hook_done_at FROM tasks WHERE id = 'task-h'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .expect("task");
    assert_eq!(status, "done");
    assert_eq!(state, "done");
    assert_eq!(done_source, "hook");
    assert!(hook_done.is_some());
    let exec_status: String = db
        .conn()
        .query_row("SELECT status FROM executions", [], |row| row.get(0))
        .expect("execution status");
    assert_eq!(exec_status, "done");

    // 重复回调：0 change，不重复写日志。
    let replay = apply(
        &db,
        "mut-hook-2",
        vec![json!({
            "op": "hook.finish",
            "hook_event_id": "evt-1",
            "execution_id": execution_id,
            "status": "done"
        })],
    )
    .expect("hook replay");
    assert!(replay.is_empty(), "{replay:?}");
    assert_eq!(count(&db, "SELECT COUNT(*) FROM logs"), 1);
}

#[test]
fn chain_views_and_undo_are_available() {
    let db = setup();
    seed_item(&db);
    apply(
        &db,
        "mut-triage-v",
        vec![json!({
            "op": "triage", "id": "triage-1", "item_id": "item-1",
            "state": "other", "reason": "expired", "actor": "rule"
        })],
    )
    .expect("triage");
    let params: HashMap<String, String> = [("state".to_owned(), "other".to_owned())].into();
    let view = query::run(&db, "triage", &params).expect("triage view");
    assert_eq!(view.items.len(), 1);
    assert_eq!(view.items[0]["actor"], json!("rule"));
    assert!(view.items[0]["at"].is_string());

    // trigger.create 的 undo = 软删触发器。
    create_trigger(
        &db,
        "trigger-u",
        json!({
            "name": "可撤销",
            "when": { "source": "wps" },
            "then": { "action": "create_todo", "plan_template": { "title": "x" } }
        }),
    );
    Mutations::new(&db, DEVICE)
        .undo("mut-trigger-u")
        .expect("undo");
    let deleted: Option<String> = db
        .conn()
        .query_row(
            "SELECT deleted_at FROM triggers WHERE id = 'trigger-u'",
            [],
            |row| row.get(0),
        )
        .expect("trigger");
    assert!(deleted.is_some());
    let view = query::run(&db, "triggers", &HashMap::new()).expect("triggers view");
    assert!(view.items.is_empty());
}

#[test]
fn chain_changes_publish_registered_events() {
    let db = setup();
    let item_id = seed_item(&db);
    create_trigger(
        &db,
        "trigger-ev",
        json!({
            "name": "事件",
            "when": { "source": "zentao" },
            "then": { "action": "create_todo", "plan_template": { "title": "{{item.title}}" } }
        }),
    );
    fire(&db, "mut-ev-fire", "trigger-ev").expect("fire");
    apply(
        &db,
        "mut-ev-triage",
        vec![json!({
            "op": "triage", "id": "triage-ev", "item_id": item_id, "state": "other", "note": "稍后"
        })],
    )
    .expect("triage");

    let events = qs_store::events::after(&db, 0, 200).expect("events");
    let names: Vec<&str> = events.iter().map(|e| e.name).collect();
    for expected in [
        "item.updated",
        "task.created",
        "trigger.created",
        "trigger.fired",
        "triage.recorded",
    ] {
        assert!(names.contains(&expected), "缺少事件 {expected}: {names:?}");
    }
}

//! 触发链自动闭环（ADR-0015 / task-6）：ingest 落库后自动评估 enabled && !dry_run 的触发器。

use qs_store::Db;
use qs_store::ingest::{self, IngestRequest};
use qs_store::migrate::{migrate_local, migrate_qs};
use qs_store::mutation::Mutations;
use serde_json::{Value, json};

const DEVICE: &str = "test-device";
const SOURCE: &str = "script:todoist";

fn setup() -> (Db, Db) {
    let qs = Db::open_in_memory().expect("open qs");
    migrate_qs(&qs).expect("migrate qs");
    let local = Db::open_in_memory().expect("open local");
    migrate_local(&local).expect("migrate local");
    local
        .conn()
        .execute(
            "INSERT INTO sources (id, kind, name, enabled, config, created_at, updated_at)
             VALUES (?1, 'push', 'Todoist 导入', 1, '{}', ?2, ?2)",
            rusqlite::params![SOURCE, qs_core::now_ts()],
        )
        .expect("source");
    (qs, local)
}

fn create_trigger(qs: &Db, id: &str, body: Value) {
    let mut op = json!({ "op": "trigger.create", "id": id });
    for (key, value) in body.as_object().expect("object") {
        op[key] = value.clone();
    }
    Mutations::new(qs, DEVICE)
        .apply(&format!("mut-{id}"), &[op], false)
        .expect("trigger.create");
}

fn ingest_request(mutation_id: &str, items: Vec<Value>) -> IngestRequest {
    IngestRequest {
        mutation_id: mutation_id.to_owned(),
        source: SOURCE.to_owned(),
        cursor: None,
        items,
        client_dropped: Vec::new(),
    }
}

fn item(external_id: &str, title: &str) -> Value {
    json!({
        "external_id": external_id,
        "kind": "bug",
        "title": title,
        "received_at": "2026-12-08T16:00:00Z",
    })
}

fn count(db: &Db, sql: &str) -> i64 {
    db.conn()
        .query_row(sql, [], |row| row.get(0))
        .expect("count")
}

#[test]
fn ingest_auto_fires_enabled_trigger() {
    let (qs, local) = setup();
    create_trigger(
        &qs,
        "trig-bug",
        json!({
            "name": "缺陷转待办",
            "enabled": true,
            "dry_run": false,
            "when": { "source": SOURCE, "conditions": [
                { "field": "title", "op": "contains", "value": "缺陷" }
            ]},
            "then": { "action": "create_todo", "plan_template": {
                "title": "处理 {{item.title}}", "priority": "P1"
            }},
            "cooldown_s": 0,
            "max_per_batch": 5,
        }),
    );
    let outcome = ingest::apply(
        &qs,
        &local,
        &ingest_request("ing-1", vec![item("zt-1", "P0 缺陷：登录失败")]),
    )
    .expect("ingest");
    assert_eq!(outcome.created, 1);
    assert_eq!(outcome.item_ids.len(), 1);
    assert_eq!(
        count(&qs, "SELECT COUNT(*) FROM tasks WHERE deleted_at IS NULL"),
        1
    );
    let title: String = qs
        .conn()
        .query_row(
            "SELECT title FROM tasks WHERE deleted_at IS NULL",
            [],
            |row| row.get(0),
        )
        .expect("task title");
    assert_eq!(title, "处理 P0 缺陷：登录失败");
    let (fire_count, last_fired): (i64, Option<String>) = qs
        .conn()
        .query_row(
            "SELECT fire_count, last_fired_at FROM triggers WHERE id = 'trig-bug'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("trigger counters");
    assert_eq!(fire_count, 1);
    assert!(last_fired.is_some());
    assert_eq!(
        count(
            &qs,
            "SELECT COUNT(*) FROM logs WHERE category = 'trigger' AND batch_id LIKE 'ing-1:%'"
        ),
        1
    );
    // fire 批次 actor = trigger，id 由 ingest mutation_id 派生。
    let actor: String = qs
        .conn()
        .query_row(
            "SELECT actor FROM mutations WHERE id = 'ing-1:trig-bug'",
            [],
            |row| row.get(0),
        )
        .expect("fire batch");
    assert_eq!(actor, "trigger");
}

#[test]
fn replay_same_ingest_mutation_does_not_refire() {
    let (qs, local) = setup();
    create_trigger(
        &qs,
        "trig-bug",
        json!({
            "name": "缺陷转待办",
            "enabled": true,
            "dry_run": false,
            "when": { "source": SOURCE, "conditions": [
                { "field": "title", "op": "contains", "value": "缺陷" }
            ]},
            "then": { "action": "create_todo", "plan_template": { "title": "{{item.title}}" } },
            "cooldown_s": 0,
            "max_per_batch": 5,
        }),
    );
    let request = ingest_request("ing-2", vec![item("zt-2", "P1 缺陷：导出超时")]);
    ingest::apply(&qs, &local, &request).expect("first ingest");
    let replay = ingest::apply(&qs, &local, &request).expect("replay");
    assert_eq!(replay.created, 1, "replay returns first outcome");
    assert_eq!(
        count(&qs, "SELECT COUNT(*) FROM tasks WHERE deleted_at IS NULL"),
        1
    );
    assert_eq!(
        count(&qs, "SELECT COUNT(*) FROM mutations WHERE kind = 'system'"),
        1
    );
}

#[test]
fn dry_run_trigger_does_not_auto_execute() {
    let (qs, local) = setup();
    create_trigger(
        &qs,
        "trig-observe",
        json!({
            "name": "观察期触发器",
            "enabled": true,
            "dry_run": true,
            "when": { "source": SOURCE, "conditions": [
                { "field": "title", "op": "contains", "value": "缺陷" }
            ]},
            "then": { "action": "create_todo", "plan_template": { "title": "{{item.title}}" } },
            "cooldown_s": 0,
            "max_per_batch": 5,
        }),
    );
    ingest::apply(
        &qs,
        &local,
        &ingest_request("ing-3", vec![item("zt-3", "P0 缺陷：观察期")]),
    )
    .expect("ingest");
    assert_eq!(
        count(&qs, "SELECT COUNT(*) FROM tasks WHERE deleted_at IS NULL"),
        0
    );
    assert_eq!(
        count(
            &qs,
            "SELECT fire_count FROM triggers WHERE id = 'trig-observe'"
        ),
        0
    );
    assert_eq!(
        count(&qs, "SELECT COUNT(*) FROM mutations WHERE kind = 'system'"),
        0
    );
}

#[test]
fn non_matching_item_does_not_fire() {
    let (qs, local) = setup();
    create_trigger(
        &qs,
        "trig-bug",
        json!({
            "name": "缺陷转待办",
            "enabled": true,
            "dry_run": false,
            "when": { "source": SOURCE, "conditions": [
                { "field": "title", "op": "contains", "value": "缺陷" }
            ]},
            "then": { "action": "create_todo", "plan_template": { "title": "{{item.title}}" } },
            "cooldown_s": 0,
            "max_per_batch": 5,
        }),
    );
    ingest::apply(
        &qs,
        &local,
        &ingest_request("ing-4", vec![item("zt-4", "普通需求：加个导出")]),
    )
    .expect("ingest");
    assert_eq!(
        count(&qs, "SELECT COUNT(*) FROM tasks WHERE deleted_at IS NULL"),
        0
    );
    assert_eq!(
        count(&qs, "SELECT fire_count FROM triggers WHERE id = 'trig-bug'"),
        0
    );
}

#[test]
fn ingested_item_ext_lands_in_items_table_and_inbox_view() {
    let (qs, local) = setup();
    let mut with_ext = item("zt-ext-1", "带来源创建时间");
    with_ext["ext"] = json!({ "openedDate": "2025-12-31T10:00:00Z" });
    let mut bad_ext = item("zt-ext-2", "ext 非对象");
    bad_ext["ext"] = json!("不是对象");
    let outcome = ingest::apply(
        &qs,
        &local,
        &ingest_request("ing-ext", vec![with_ext, bad_ext]),
    )
    .expect("ingest");
    assert_eq!(outcome.created, 2, "ext 脏数据不能丢 item");

    let stored = |external: &str| -> String {
        qs.conn()
            .query_row(
                "SELECT ext FROM items WHERE external_id = ?1",
                [external],
                |row| row.get(0),
            )
            .expect("items.ext")
    };
    assert_eq!(
        stored("zt-ext-1"),
        r#"{"openedDate":"2025-12-31T10:00:00Z"}"#
    );
    assert_eq!(stored("zt-ext-2"), "{}", "非对象按空对象");

    let params: std::collections::HashMap<String, String> =
        [("fields".to_owned(), "external_id,ext".to_owned())].into();
    let view = qs_store::query::run(&qs, "inbox", &params).expect("inbox view");
    let row = view
        .items
        .iter()
        .find(|row| row["external_id"] == "zt-ext-1")
        .expect("item row");
    assert_eq!(row["ext"], json!({ "openedDate": "2025-12-31T10:00:00Z" }));
}

//! 触发链 v1（ADR-0015）真库接线测试：分诊 → 触发器 fire/dry-run → dispatch → hook 回调 → 日志。
//!
//! 与 `contracts/v1/*.json` 的 stub 契约测试互补：这里让链式接口走 `router_with_db` 的真 qs.db，
//! 断言批次/视图/幂等/错误码在真实存储下的行为。

use axum::body::Body;
use axum::http::{Request, StatusCode};
use serde_json::{Value, json};
use tower::ServiceExt;

use qs_serve::api;
use qs_store::Db;
use qs_store::migrate::{migrate_local, migrate_qs};
use qs_store::mutation::Mutations;

const TOKEN: &str = "test-token";
const ITEM_ID: &str = "01930f00-0000-7000-8000-0000000000c1";

fn seeded_db() -> Db {
    let db = Db::open_in_memory().expect("open");
    migrate_qs(&db).expect("migrate");
    Mutations::new(&db, "dev-a")
        .apply(
            "01930f00-0000-7000-8000-0000000000c0",
            &[json!({
                "op": "item.upsert",
                "id": ITEM_ID,
                "source_id": "zentao",
                "external_id": "zt-1",
                "kind": "bug",
                "title": "禅道 P0 缺陷：登录失败",
                "priority": "P0",
                "received_at": "2026-12-08T07:00:00.000Z",
            })],
            false,
        )
        .expect("seed item");
    db
}

fn router_with(db: Db) -> axum::Router {
    let local = Db::open_in_memory().expect("open local");
    migrate_local(&local).expect("migrate local");
    api::router_with_db(Some(TOKEN.to_owned()), db, local)
}

async fn send(
    app: axum::Router,
    method: &str,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header("authorization", format!("Bearer {TOKEN}"));
    let body = match body {
        Some(body) => {
            builder = builder.header("content-type", "application/json");
            Body::from(serde_json::to_vec(&body).expect("serialize"))
        }
        None => Body::empty(),
    };
    let req = builder.body(body).expect("request");
    let resp = app.oneshot(req).await.expect("oneshot");
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .expect("body");
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

async fn post(app: axum::Router, uri: &str, body: Value) -> (StatusCode, Value) {
    send(app, "POST", uri, Some(body)).await
}

async fn get(app: axum::Router, uri: &str) -> Value {
    let (status, body) = send(app, "GET", uri, None).await;
    assert_eq!(status, StatusCode::OK, "GET {uri}: {body}");
    body
}

fn trigger_body() -> Value {
    json!({
        "name": "禅道 P0 自动派发",
        "when": { "source": "zentao", "conditions": [{ "field": "priority", "op": "eq", "value": "P0" }] },
        "then": {
            "action": "dispatch",
            "plan_template": {
                "title": "处理 {{item.title}}",
                "priority": "P0",
                "runner": "dsh",
                "repo": "qs-todo",
                "brief": "处理 {{item.title}}",
                "auto_complete_task": true
            }
        },
        "cooldown_s": 600,
        "max_per_batch": 5
    })
}

#[test]
fn trigger_fire_dispatch_and_hook_loop_reads_real_db() {
    let runtime = tokio::runtime::Runtime::new().expect("runtime");
    runtime.block_on(async {
        let app = router_with(seeded_db());

        // 新建触发器 → 列表可见、模型字段回读。
        let (status, batch) = post(app.clone(), "/v1/triggers", trigger_body()).await;
        assert_eq!(status, StatusCode::OK, "{batch}");
        let trigger_id = batch["changes"][0]["entity_id"]
            .as_str()
            .expect("trigger id")
            .to_owned();
        assert_eq!(batch["changes"][0]["op"], json!("trigger.create"));
        let list = get(app.clone(), "/v1/triggers?enabled=true").await;
        assert_eq!(list["page"]["total"], json!(1));
        assert_eq!(list["items"][0]["name"], json!("禅道 P0 自动派发"));
        assert_eq!(list["items"][0]["cooldown_s"], json!(600));

        // dry-run：只返回 ops，不落库。
        let (status, dry) = post(
            app.clone(),
            &format!("/v1/triggers/{trigger_id}/dry-run"),
            json!({ "item_ids": [ITEM_ID] }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{dry}");
        assert_eq!(dry["dry_run"], json!(true));
        assert_eq!(dry["changes"], json!([]));
        assert_eq!(dry["matched"].as_array().unwrap().len(), 1);
        // 无 task_id 的 dispatch 模板先建任务再派发：dry-run 列出两条 plan。
        let plan_ops: Vec<&str> = dry["ops"]
            .as_array()
            .unwrap()
            .iter()
            .map(|op| op["op"].as_str().unwrap())
            .collect();
        assert_eq!(plan_ops, vec!["task.create", "dispatch"]);

        // 真 fire 走批次：一条 item → task.create + dispatch + trigger.fire。
        let (status, fired) = post(
            app.clone(),
            "/v1/mutations",
            json!({
                "mutation_id": "01930f00-0000-7000-8000-0000000000c2",
                "ops": [{ "op": "trigger.fire", "trigger_id": trigger_id, "item_ids": [ITEM_ID] }],
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{fired}");
        let ops: Vec<&str> = fired["changes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["op"].as_str().unwrap())
            .collect();
        assert!(ops.contains(&"task.create"), "changes: {ops:?}");
        assert!(ops.contains(&"dispatch"), "changes: {ops:?}");

        // dispatch 视图能按 trigger_id 过滤，任务 state=dispatched。
        let dispatches = get(
            app.clone(),
            &format!("/v1/dispatches?trigger_id={trigger_id}"),
        )
        .await;
        assert_eq!(dispatches["page"]["total"], json!(1));
        let dispatch = &dispatches["items"][0];
        assert_eq!(dispatch["status"], json!("pending"));
        assert_eq!(dispatch["auto_complete_task"], json!(true));
        let task_id = dispatch["task_id"].as_str().unwrap().to_owned();
        let task = get(
            app.clone(),
            &format!("/v1/views/task/{task_id}?fields=id,title,state"),
        )
        .await;
        assert_eq!(task["items"][0]["state"], json!("dispatched"));

        // hook 回调：只置 done（done_source=hook），重复回调幂等返回空 changes。
        let (status, hook) = post(
            app.clone(),
            "/v1/hook/finish",
            json!({
                "hook_event_id": "evt-real-1",
                "task_id": task_id,
                "status": "done",
                "summary": "已修复",
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{hook}");
        assert_eq!(hook["changes"][0]["op"], json!("task.complete"));
        let (status, again) = post(
            app.clone(),
            "/v1/hook/finish",
            json!({
                "hook_event_id": "evt-real-1",
                "task_id": task_id,
                "status": "done",
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(again["changes"], json!([]), "重复回调必须幂等");

        let done = get(
            app.clone(),
            &format!("/v1/views/task/{task_id}?fields=id,title,state,done_source"),
        )
        .await;
        assert_eq!(done["items"][0]["state"], json!("done"));
        assert_eq!(done["items"][0]["done_source"], json!("hook"));
        assert_eq!(
            done["items"][0]["title"],
            json!("处理 禅道 P0 缺陷：登录失败")
        );

        let logs = get(app.clone(), "/v1/logs?category=hook").await;
        assert_eq!(logs["page"]["total"], json!(1));
        assert_eq!(logs["items"][0]["message"], json!("hook finished: done"));
    });
}

#[test]
fn triage_and_trigger_errors_match_contract_on_real_db() {
    let runtime = tokio::runtime::Runtime::new().expect("runtime");
    runtime.block_on(async {
        let app = router_with(seeded_db());

        let (status, batch) = post(
            app.clone(),
            "/v1/triage",
            json!({
                "id": "01930f00-0000-7000-8000-0000000000c3",
                "item_id": ITEM_ID,
                "state": "other",
                "note": "稍后处理",
                "actor": "user",
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{batch}");
        assert_eq!(batch["changes"][0]["op"], json!("triage.recorded"));
        let items = get(app.clone(), "/v1/triage?state=other").await;
        assert_eq!(items["page"]["total"], json!(1));
        assert_eq!(items["items"][0]["item_id"], json!(ITEM_ID));

        // 反例：unknown trigger id、缺 name、非法 triage 组合。
        let (status, err) = send(
            app.clone(),
            "PATCH",
            "/v1/triggers/01930f00-0000-7000-8000-0000000000ff",
            Some(json!({ "name": "x" })),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(err["error"]["code"], json!("not_found"));

        let (status, err) = post(
            app.clone(),
            "/v1/triggers",
            json!({ "when": {}, "then": {} }),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(err["error"]["code"], json!("invalid_argument"));

        let (status, err) = post(
            app.clone(),
            "/v1/triage",
            json!({ "item_id": ITEM_ID, "state": "valid" }),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(err["error"]["code"], json!("invalid_argument"));
        assert_eq!(err["error"]["details"]["field"], json!("task_id"));
    });
}

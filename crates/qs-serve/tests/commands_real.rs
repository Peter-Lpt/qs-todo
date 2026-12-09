//! 真实化测试：`/v1/commands/*`、`/v1/mutations`、`/v1/capabilities`
//! 在真库路由下走注册表 + `Mutations` 引擎。

use axum::body::Body;
use axum::http::{Request, StatusCode};
use serde_json::{Value, json};
use tower::ServiceExt;

use qs_core::error::ErrorCode;
use qs_serve::api;
use qs_store::Db;
use qs_store::migrate::{migrate_local, migrate_qs};

const TOKEN: &str = "test-token";

fn router() -> axum::Router {
    let db = Db::open_in_memory().expect("open");
    migrate_qs(&db).expect("migrate");
    let local = Db::open_in_memory().expect("open local");
    migrate_local(&local).expect("migrate local");
    api::router_with_db(Some(TOKEN.to_owned()), db, local)
}

async fn call_json(
    app: axum::Router,
    method: &str,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header("authorization", format!("Bearer {TOKEN}"))
        .header("content-type", "application/json");
    let req = match body {
        Some(body) => builder
            .body(Body::from(serde_json::to_vec(&body).expect("serialize")))
            .expect("request"),
        None => {
            builder = builder.header("content-length", "0");
            builder.body(Body::empty()).expect("request")
        }
    };
    let resp = app.oneshot(req).await.expect("oneshot");
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .expect("body");
    let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, value)
}

async fn get(app: axum::Router, uri: &str) -> Value {
    let (status, body) = call_json(app, "GET", uri, None).await;
    assert_eq!(status, StatusCode::OK, "GET {uri}: {body}");
    body
}

async fn post(app: axum::Router, uri: &str, body: Value) -> (StatusCode, Value) {
    call_json(app, "POST", uri, Some(body)).await
}

#[test]
fn capabilities_lists_match_registries() {
    let runtime = tokio::runtime::Runtime::new().expect("runtime");
    runtime.block_on(async {
        let body = get(router(), "/v1/capabilities").await;
        assert_eq!(body["version"], json!("qs.capabilities.v1"));
        let commands: Vec<&str> = body["commands"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        assert_eq!(
            commands,
            qs_api::commands::COMMAND_NAMES,
            "commands 与注册表逐项相等"
        );
        let views: Vec<&str> = body["views"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        let expected: Vec<&str> = qs_core::views::VIEWS.iter().map(|v| v.name).collect();
        assert_eq!(views, expected, "views 与注册表逐项相等");
        let error_codes: Vec<&str> = body["error_codes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        assert_eq!(error_codes.len(), ErrorCode::ALL.len());
        assert_eq!(body["ops"], json!(qs_core::ops::OPS));
        assert_eq!(body["events"], json!(qs_core::events::EVENTS));
    });
}

#[test]
fn task_add_list_show_roundtrip_via_commands() {
    let runtime = tokio::runtime::Runtime::new().expect("runtime");
    runtime.block_on(async {
        let app = router();
        let (status, batch) = post(
            app.clone(),
            "/v1/commands/task.add",
            json!({"args": {"title": "命令建的任务", "priority": "P1"}}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{batch}");
        assert_eq!(batch["version"], json!("qs.batch.v1"));
        assert_eq!(batch["changes"][0]["op"], json!("task.create"));
        assert_eq!(batch["changes"][0]["entity"], json!("task"));
        assert!(batch["undo_hint"]["undoable_until"].is_string());

        let (_, list) = post(
            app.clone(),
            "/v1/commands/task.list",
            json!({"args": {"filter.status": "todo", "limit": 10}}),
        )
        .await;
        assert_eq!(list["version"], json!("qs.view.v1"));
        assert_eq!(list["page"]["total"], json!(1));
        let item = &list["items"][0];
        assert_eq!(item["title"], json!("命令建的任务"));
        assert_eq!(item["priority"], json!("P1"));
        let id = item["id"].as_str().unwrap().to_owned();

        let (_, show) = post(
            app.clone(),
            "/v1/commands/task.show",
            json!({"args": {"id": id}}),
        )
        .await;
        assert_eq!(show["items"][0]["id"], json!(id));

        let (status, body) = post(app, "/v1/commands/task.show", json!({"args": {}})).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["error"]["code"], json!("invalid_argument"));
        assert_eq!(body["error"]["message"], json!("missing required arg: id"));
    });
}

#[test]
fn task_done_records_done_source() {
    let runtime = tokio::runtime::Runtime::new().expect("runtime");
    runtime.block_on(async {
        let app = router();
        let (_, batch) = post(
            app.clone(),
            "/v1/commands/task.add",
            json!({"args": {"title": "要完成的"}}),
        )
        .await;
        let id = batch["changes"][0]["entity_id"]
            .as_str()
            .unwrap()
            .to_owned();
        let (status, done) = post(
            app.clone(),
            "/v1/commands/task.done",
            json!({"args": {"id": id, "done_source": "agent"}}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{done}");
        assert_eq!(done["changes"][0]["fields"]["status"]["now"], json!("done"));
        assert_eq!(
            done["changes"][0]["fields"]["done_source"]["now"],
            json!("agent")
        );

        let (_, done_list) = post(
            app.clone(),
            "/v1/commands/task.list",
            json!({"args": {"filter.status": "done"}}),
        )
        .await;
        assert_eq!(done_list["page"]["total"], json!(1));
        assert_eq!(done_list["items"][0]["id"], json!(id));

        let (status, err) = post(
            app.clone(),
            "/v1/commands/task.done",
            json!({"args": {"id": "01930f00-0000-7000-8000-0000000000ff"}}),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(err["error"]["code"], json!("not_found"));
    });
}

#[test]
fn mutations_real_batch_and_undo() {
    let runtime = tokio::runtime::Runtime::new().expect("runtime");
    runtime.block_on(async {
        let app = router();
        let (status, batch) = post(
            app.clone(),
            "/v1/mutations",
            json!({
                "version": "qs.batch.v1",
                "id": "01930f00-0000-7000-8000-00000000c001",
                "dry_run": false,
                "ops": [
                    {"op": "task.create", "title": "批次一"},
                    {"op": "task.create", "title": "批次二"}
                ]
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{batch}");
        assert_eq!(batch["changes"].as_array().unwrap().len(), 2);
        assert_eq!(batch["changes"][0]["seq"], json!(1));
        assert_eq!(batch["version"], json!("qs.batch.v1"));

        let list = get(app.clone(), "/v1/views/tasks").await;
        assert_eq!(list["page"]["total"], json!(2));

        // 幂等重放：同 id 同 body → 返回同一结果，不重复写。
        let (status, replay) = post(
            app.clone(),
            "/v1/mutations",
            json!({
                "version": "qs.batch.v1",
                "id": "01930f00-0000-7000-8000-00000000c001",
                "dry_run": false,
                "ops": [
                    {"op": "task.create", "title": "批次一"},
                    {"op": "task.create", "title": "批次二"}
                ]
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(replay, batch);

        let (status, undo) = post(
            app.clone(),
            "/v1/mutations/01930f00-0000-7000-8000-00000000c001/undo",
            json!({}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{undo}");
        assert_eq!(undo["undoed"].as_array().unwrap().len(), 2);
        assert_eq!(undo["skipped"], json!([]));

        let list = get(app.clone(), "/v1/views/tasks").await;
        assert_eq!(list["page"]["total"], json!(0), "undo 后任务回前态");

        let (status, err) = post(
            app.clone(),
            "/v1/mutations/01930f00-0000-7000-8000-00000000c001/undo",
            json!({}),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(err["error"]["code"], json!("already_undone"));
    });
}

#[test]
fn unknown_commands_are_rejected_before_registry() {
    let runtime = tokio::runtime::Runtime::new().expect("runtime");
    runtime.block_on(async {
        let (status, body) = post(
            router(),
            "/v1/commands/task.rename",
            json!({"args": {"id": "x"}}),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["error"]["code"], json!("command_not_found"));
        assert_eq!(body["error"]["details"]["command"], json!("task.rename"));
    });
}

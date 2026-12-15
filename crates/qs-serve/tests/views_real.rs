//! 真库视图接线测试：`router_with_db` 下 `/v1/views` 走 qs.db，
//! json/md/text 三格式字段集合相等，错误码与契约一致。

use std::collections::HashMap;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use serde_json::{Value, json};
use tower::ServiceExt;

use qs_core::error::ErrorCode;
use qs_serve::api;
use qs_store::Db;
use qs_store::migrate::migrate_qs;
use qs_store::mutation::Mutations;

const TOKEN: &str = "test-token";

/// 消息历史测试固定 id（与 router 内 seed 对齐）。
const INBOX_PENDING_ITEM: &str = "01930f00-0000-7000-8000-0000000000c1";
const INBOX_TRIAGED_ITEM: &str = "01930f00-0000-7000-8000-0000000000c2";
const INBOX_TASK: &str = "01930f00-0000-7000-8000-0000000000c3";

fn seeded_router() -> axum::Router {
    let db = Db::open_in_memory().expect("open");
    migrate_qs(&db).expect("migrate");
    let local = Db::open_in_memory().expect("open local");
    qs_store::migrate::migrate_local(&local).expect("migrate local");
    let now = qs_core::now();
    create(
        &db,
        "01930f00-0000-7000-8000-0000000000a1",
        "写周报",
        &qs_core::format_ts(now - time::Duration::hours(1)),
    );
    create(
        &db,
        "01930f00-0000-7000-8000-0000000000a2",
        "改标题",
        &qs_core::format_ts(now + time::Duration::hours(48)),
    );
    api::router_with_db(Some(TOKEN.to_owned()), db, local)
}

fn seeded_inbox_router() -> axum::Router {
    let db = Db::open_in_memory().expect("open");
    migrate_qs(&db).expect("migrate");
    let local = Db::open_in_memory().expect("open local");
    qs_store::migrate::migrate_local(&local).expect("migrate local");
    let apply = |mutation: &str, op: Value| -> String {
        let outcome = Mutations::new(&db, "dev-a")
            .apply(mutation, &[op], false)
            .expect("apply");
        outcome.changes[0]["entity_id"]
            .as_str()
            .expect("entity id")
            .to_owned()
    };
    apply(
        "inbox-item-pending",
        json!({
            "op": "item.upsert",
            "id": INBOX_PENDING_ITEM,
            "source_id": "zentao_bugs:mine",
            "external_id": "73378",
            "kind": "bug",
            "title": "待分诊 bug",
            "status": "new",
            "received_at": "2026-12-09T08:00:00.000Z",
        }),
    );
    apply(
        "inbox-item-triaged",
        json!({
            "op": "item.upsert",
            "id": INBOX_TRIAGED_ITEM,
            "source_id": "zentao_bugs:mine",
            "external_id": "73379",
            "kind": "bug",
            "title": "已转待办 bug",
            "status": "triaged",
            "received_at": "2026-12-09T08:30:00.000Z",
        }),
    );
    apply(
        "inbox-task",
        json!({ "op": "task.create", "id": INBOX_TASK, "title": "转出的待办" }),
    );
    apply(
        "inbox-triage",
        json!({
            "op": "triage",
            "item_id": INBOX_TRIAGED_ITEM,
            "state": "valid",
            "task_id": INBOX_TASK,
            "note": "已处理",
        }),
    );
    db.conn()
        .execute(
            "UPDATE triage SET created_at = ?1, updated_at = ?1 WHERE item_id = ?2",
            ["2026-12-09T11:00:00.000Z", INBOX_TRIAGED_ITEM],
        )
        .expect("pin triage time");
    api::router_with_db(Some(TOKEN.to_owned()), db, local)
}

fn create(db: &Db, mutation: &str, title: &str, due_at: &str) {
    Mutations::new(db, "dev-a")
        .apply(
            mutation,
            &[json!({
                "op": "task.create",
                "title": title,
                "priority": "P2",
                "group_id": "g_work",
                "due_at": due_at,
            })],
            false,
        )
        .expect("create");
}

async fn call(app: axum::Router, uri: &str, token: Option<&str>) -> (StatusCode, Vec<u8>) {
    let mut builder = Request::builder().method("GET").uri(uri);
    if let Some(token) = token {
        builder = builder.header("authorization", format!("Bearer {token}"));
    }
    let req = builder.body(Body::empty()).expect("request");
    let resp = app.oneshot(req).await.expect("oneshot");
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .expect("body");
    (status, bytes.to_vec())
}

async fn json_call(uri: &str) -> Value {
    json_call_with(seeded_router(), uri).await
}

async fn json_call_with(app: axum::Router, uri: &str) -> Value {
    let (status, body) = call(app, uri, Some(TOKEN)).await;
    assert_eq!(status, StatusCode::OK, "GET {uri}");
    serde_json::from_slice(&body).expect("json body")
}

#[test]
fn views_read_real_db_with_contract_envelope() {
    let runtime = tokio::runtime::Runtime::new().expect("runtime");
    runtime.block_on(async {
        let body = json_call("/v1/views/tasks?filter.status=todo&limit=1").await;
        assert_eq!(body["version"], json!("qs.view.v1"));
        assert_eq!(body["view"], json!("tasks"));
        assert!(body["rev"].as_u64().unwrap() >= 2);
        assert_eq!(body["page"]["next_cursor"], Value::Null);
        assert_eq!(body["page"]["total"], json!(2));
        assert_eq!(body["stats"]["todo"], json!(2));
        assert_eq!(body["stats"]["done"], json!(0));
        assert_eq!(body["items"].as_array().unwrap().len(), 1);

        let today = json_call("/v1/views/today").await;
        assert_eq!(today["view"], json!("today"));
        assert_eq!(today["page"]["total"], json!(1), "只有过期任务在今天作用域");
        assert_eq!(today["stats"]["todo"], json!(1));
        assert_eq!(today["stats"]["overdue"], json!(1));
    });
}

#[test]
fn single_task_view_and_errors_match_contract() {
    let runtime = tokio::runtime::Runtime::new().expect("runtime");
    runtime.block_on(async {
        let app = seeded_router();
        let list = json_call_with(app.clone(), "/v1/views/tasks").await;
        let id = list["items"][0]["id"].as_str().unwrap().to_owned();
        let single = json_call_with(app.clone(), &format!("/v1/views/task/{id}")).await;
        assert_eq!(single["view"], json!(format!("task/{id}")));
        assert_eq!(single["items"][0]["id"], json!(id));
        assert_eq!(single["stats"], json!({}));

        let (status, body) = call(
            seeded_router(),
            "/v1/views/task/01930f00-0000-7000-8000-0000000000ff",
            Some(TOKEN),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let err: Value = serde_json::from_slice(&body).expect("json");
        assert_eq!(err["error"]["code"], json!(ErrorCode::NotFound.as_str()));

        let (status, body) = call(seeded_router(), "/v1/views/nope", Some(TOKEN)).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let err: Value = serde_json::from_slice(&body).expect("json");
        assert_eq!(
            err["error"]["code"],
            json!(ErrorCode::ViewNotFound.as_str())
        );

        let (status, body) = call(
            seeded_router(),
            "/v1/views/tasks?filter.nope=x",
            Some(TOKEN),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let err: Value = serde_json::from_slice(&body).expect("json");
        assert_eq!(
            err["error"]["code"],
            json!(ErrorCode::InvalidFilter.as_str())
        );

        let (status, _) = call(seeded_router(), "/v1/views/tasks", None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    });
}

#[test]
fn md_and_text_carry_the_same_field_set_as_json() {
    let runtime = tokio::runtime::Runtime::new().expect("runtime");
    runtime.block_on(async {
        let body = json_call("/v1/views/tasks?limit=1").await;
        let json_keys: Vec<String> = body["items"][0]
            .as_object()
            .expect("row object")
            .keys()
            .cloned()
            .collect();
        assert_eq!(json_keys.len(), 9, "默认字段集 9 列");

        let (status, md_bytes) = call(
            seeded_router(),
            "/v1/views/tasks?limit=1&format=md",
            Some(TOKEN),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let md = String::from_utf8(md_bytes).expect("utf8");
        let header = md.lines().next().expect("header line");
        let md_fields: Vec<String> = header
            .trim_matches('|')
            .split('|')
            .map(|f| f.trim().to_owned())
            .collect();
        assert_eq!(
            md_fields.len(),
            json_keys.len(),
            "md 表头字段数 == json 字段数"
        );

        let (status, text_bytes) = call(
            seeded_router(),
            "/v1/views/tasks?limit=1&format=text",
            Some(TOKEN),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let text = String::from_utf8(text_bytes).expect("utf8");
        let text_fields: Vec<String> = text
            .lines()
            .next()
            .expect("header line")
            .split('\t')
            .map(str::to_owned)
            .collect();
        assert_eq!(text_fields, md_fields);

        let mut params = HashMap::new();
        params.insert("limit".to_owned(), "1".to_owned());
        let (status, bad) = call(seeded_router(), "/v1/views/tasks?format=yaml", Some(TOKEN)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let err: Value = serde_json::from_slice(&bad).expect("json");
        assert_eq!(
            err["error"]["code"],
            json!(ErrorCode::UnsupportedFormat.as_str())
        );
    });
}

#[test]
fn inbox_history_view_exposes_triage_fields_and_keeps_default_unchanged() {
    let runtime = tokio::runtime::Runtime::new().expect("runtime");
    runtime.block_on(async {
        let app = seeded_inbox_router();

        // 默认 inbox：仅待分诊、默认字段、stats 仍为 {}（行为不变）。
        let default = json_call_with(app.clone(), "/v1/views/inbox").await;
        assert_eq!(default["view"], json!("inbox"));
        assert_eq!(default["page"]["total"], json!(1));
        assert_eq!(default["stats"], json!({}));
        assert_eq!(default["items"][0]["title"], json!("待分诊 bug"));
        assert!(
            default["items"][0].get("triaged").is_none(),
            "默认 inbox 不返回历史字段"
        );

        // history=1：全部（已分诊 + 待分诊），带分诊字段与全局计数，按处理时间倒序。
        let history = json_call_with(app.clone(), "/v1/views/inbox?history=1").await;
        assert_eq!(history["view"], json!("inbox"));
        assert_eq!(history["page"]["total"], json!(2));
        assert_eq!(history["stats"], json!({ "triaged": 1, "untriaged": 1 }));
        let rows = history["items"].as_array().expect("items");
        assert_eq!(rows.len(), 2);
        let triaged_row = rows
            .iter()
            .find(|row| row["triaged"] == json!(true))
            .expect("triaged row");
        assert_eq!(triaged_row["source"], json!("zentao_bugs:mine"));
        assert_eq!(triaged_row["external_id"], json!("73379"));
        assert_eq!(triaged_row["status"], json!("triaged"));
        assert_eq!(triaged_row["triage_state"], json!("valid"));
        assert_eq!(triaged_row["triage_task_id"], json!(INBOX_TASK));
        assert_eq!(triaged_row["triage_note"], json!("已处理"));
        assert_eq!(triaged_row["triage_at"], json!("2026-12-09T11:00:00.000Z"));
        assert!(triaged_row["triage_id"].as_str().is_some());
        assert_eq!(triaged_row["id"], json!(INBOX_TRIAGED_ITEM));
        let pending_row = rows
            .iter()
            .find(|row| row["triaged"] == json!(false))
            .expect("pending row");
        assert_eq!(pending_row["id"], json!(INBOX_PENDING_ITEM));
        assert_eq!(pending_row["triage_id"], Value::Null);
        assert_eq!(pending_row["triage_state"], Value::Null);
        assert_eq!(pending_row["triage_at"], Value::Null);
        assert_eq!(rows[0]["triaged"], json!(true), "处理时间 11:00 最新排第一");

        // json 键集 == 历史默认字段集；md/text 表头 == 同一字段集（顺序按 fields）。
        let mut want_sorted: Vec<String> = qs_core::views::INBOX_HISTORY_DEFAULT_FIELDS
            .iter()
            .map(|f| (*f).to_owned())
            .collect();
        want_sorted.sort();
        let json_keys: Vec<String> = rows[0]
            .as_object()
            .expect("row object")
            .keys()
            .cloned()
            .collect();
        assert_eq!(json_keys, want_sorted);

        let want_ordered: Vec<String> = qs_core::views::INBOX_HISTORY_DEFAULT_FIELDS
            .iter()
            .map(|f| (*f).to_owned())
            .collect();
        let (status, md_bytes) = call(
            app.clone(),
            "/v1/views/inbox?history=1&format=md",
            Some(TOKEN),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let md = String::from_utf8(md_bytes).expect("utf8");
        let md_fields: Vec<String> = md
            .lines()
            .next()
            .expect("header line")
            .trim_matches('|')
            .split('|')
            .map(|f| f.trim().to_owned())
            .collect();
        assert_eq!(md_fields, want_ordered, "md 表头 == 历史默认字段");

        let (status, text_bytes) = call(
            app.clone(),
            "/v1/views/inbox?history=1&format=text",
            Some(TOKEN),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let text = String::from_utf8(text_bytes).expect("utf8");
        let text_fields: Vec<String> = text
            .lines()
            .next()
            .expect("header line")
            .split('\t')
            .map(str::to_owned)
            .collect();
        assert_eq!(text_fields, md_fields);

        // 参数校验：非法 history 或用于非 inbox 视图 → 400 invalid_argument。
        for uri in ["/v1/views/inbox?history=2", "/v1/views/tasks?history=1"] {
            let (status, body) = call(app.clone(), uri, Some(TOKEN)).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "GET {uri}");
            let err: Value = serde_json::from_slice(&body).expect("json");
            assert_eq!(
                err["error"]["code"],
                json!(ErrorCode::InvalidArgument.as_str()),
                "GET {uri}"
            );
        }
    });
}

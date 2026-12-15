//! 集成注册表真库接线测试（ADR-0012）：schema 校验、凭据引用、启停、统一测连。

use axum::body::Body;
use axum::http::{Request, StatusCode};
use serde_json::{Value, json};
use tower::ServiceExt;

use qs_serve::api;
use qs_serve::integrations;
use qs_store::ingest::ensure_source;
use qs_store::sources as store_sources;
use qs_store::{Db, migrate};

const TOKEN: &str = "test-token";

fn router() -> (axum::Router, std::path::PathBuf) {
    let db = Db::open_in_memory().expect("open qs");
    migrate::migrate_qs(&db).expect("migrate qs");
    let local = Db::open_in_memory().expect("open local");
    migrate::migrate_local(&local).expect("migrate local");
    ensure_source(&local, "script:cron", "push", "cron/push adapter").expect("seed source");
    let data_dir = std::env::temp_dir().join(format!(
        "qs-sources-test-{}-{:?}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_nanos()
    ));
    std::fs::create_dir_all(&data_dir).expect("create data dir");
    let app = api::router_with_db_at(Some(TOKEN.to_owned()), db, local, Some(data_dir.clone()));
    (app, data_dir)
}

async fn request(
    app: &axum::Router,
    method: &str,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, String) {
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header("authorization", format!("Bearer {TOKEN}"));
    let payload = match body {
        Some(body) => {
            builder = builder.header("content-type", "application/json");
            Body::from(body.to_string())
        }
        None => Body::empty(),
    };
    let req = builder.body(payload).expect("request");
    let resp = app.clone().oneshot(req).await.expect("oneshot");
    let status = resp.status();
    let text = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .expect("body");
    (status, String::from_utf8_lossy(&text).into_owned())
}

fn integration_body() -> Value {
    json!({
        "id": "script:todoist",
        "kind": "push",
        "name": "Todoist 导入",
        "config_schema": {
            "type": "object",
            "properties": {
                "project": {"type": "string", "enum": ["inbox", "work"]},
                "token": {"type": "string", "x-secret": true}
            },
            "required": ["project", "token"]
        },
        "config": {"project": "inbox"},
        "credentials": {"token": "secret-token-123"},
        "enabled": true
    })
}

#[tokio::test]
async fn registry_crud_credentials_and_test() {
    let (app, data_dir) = router();

    // 建：成功，响应里没有明文凭据。
    let (status, body) = request(&app, "POST", "/v1/sources", Some(integration_body())).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(!body.contains("secret-token-123"), "凭据明文泄漏: {body}");
    let created: Value = serde_json::from_str(&body).expect("json");
    assert_eq!(created["version"], json!("qs.sources.v1"));
    assert_eq!(created["item"]["id"], json!("script:todoist"));
    assert_eq!(created["item"]["has_credential"], json!(true));
    assert_eq!(created["item"]["config"]["project"], json!("inbox"));
    assert_eq!(created["item"]["enabled"], json!(true));

    // 凭据落到 0600 文件，且目录里确实有内容。
    let cred_path = data_dir.join("creds").join("script:todoist.json");
    assert!(cred_path.exists(), "credential file missing");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&cred_path)
            .expect("meta")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "credential file mode {mode:o}");
    }

    // 列：能列出，且带 has_credential。
    let (status, body) = request(&app, "GET", "/v1/sources", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let list: Value = serde_json::from_str(&body).expect("json");
    let items = list["items"].as_array().expect("items");
    assert!(
        items
            .iter()
            .any(|item| item["id"] == json!("script:todoist")
                && item["has_credential"] == json!(true)),
        "listed: {list}"
    );
    assert!(!body.contains("secret-token-123"));

    // 改：只给 config，schema/凭据保持。
    let (status, body) = request(
        &app,
        "PATCH",
        "/v1/sources/script:todoist",
        Some(json!({"config": {"project": "work"}})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let updated: Value = serde_json::from_str(&body).expect("json");
    assert_eq!(updated["item"]["config"]["project"], json!("work"));
    assert_eq!(updated["item"]["has_credential"], json!(true));

    // 启停。
    let (status, body) = request(&app, "POST", "/v1/sources/script:todoist/disable", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        serde_json::from_str::<Value>(&body).expect("json")["item"]["enabled"],
        json!(false)
    );
    let (status, body) = request(&app, "POST", "/v1/sources/script:todoist/enable", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // 统一测连：push 类只校验配置 → ok。
    let (status, body) = request(&app, "POST", "/v1/sources/script:todoist/test", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let test: Value = serde_json::from_str(&body).expect("json");
    assert_eq!(test["version"], json!("qs.source_test.v1"));
    assert_eq!(test["ok"], json!(true));
    assert_eq!(test["error"], Value::Null);

    // 未注册 → 404。
    let (status, body) = request(&app, "POST", "/v1/sources/nope/test", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let err: Value = serde_json::from_str(&body).expect("json");
    assert_eq!(err["error"]["code"], json!("not_found"));
}

#[tokio::test]
async fn schema_mismatch_is_invalid_config() {
    let (app, _data_dir) = router();

    // config 里塞 x-secret 字段 → 400 invalid_config，details 指到字段。
    let mut body = integration_body();
    body["config"] = json!({"project": "inbox", "token": "leak"});
    body["credentials"] = json!({});
    let (status, text) = request(&app, "POST", "/v1/sources", Some(body)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{text}");
    let err: Value = serde_json::from_str(&text).expect("json");
    assert_eq!(err["error"]["code"], json!("invalid_config"));
    assert_eq!(err["error"]["details"]["field"], json!("token"));

    // 缺 required → invalid_config。
    let mut body = integration_body();
    body["config"] = json!({});
    let (status, text) = request(&app, "POST", "/v1/sources", Some(body)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{text}");
    assert_eq!(
        serde_json::from_str::<Value>(&text).expect("json")["error"]["code"],
        json!("invalid_config")
    );

    // 类型不符 → invalid_config。
    let mut body = integration_body();
    body["config"] = json!({"project": "inbox", "count": 1});
    let (status, text) = request(&app, "POST", "/v1/sources", Some(body)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{text}");
    assert_eq!(
        serde_json::from_str::<Value>(&text).expect("json")["error"]["code"],
        json!("invalid_config")
    );

    // required 未在 properties 声明 → schema 本身非法。
    let mut body = integration_body();
    body["config_schema"] = json!({
        "type": "object",
        "properties": {"project": {"type": "string"}},
        "required": ["project", "missing"]
    });
    let (status, text) = request(&app, "POST", "/v1/sources", Some(body)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{text}");
    assert_eq!(
        serde_json::from_str::<Value>(&text).expect("json")["error"]["code"],
        json!("invalid_config")
    );
}

#[tokio::test]
async fn missing_credential_needs_auth_and_duplicate_rejected() {
    let (app, _data_dir) = router();

    let mut body = integration_body();
    body["credentials"] = json!({});
    let (status, text) = request(&app, "POST", "/v1/sources", Some(body)).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let created: Value = serde_json::from_str(&text).expect("json");
    assert_eq!(created["item"]["has_credential"], json!(false));

    let (status, body) = request(&app, "POST", "/v1/sources/script:todoist/test", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let test: Value = serde_json::from_str(&body).expect("json");
    assert_eq!(test["ok"], json!(false));
    assert_eq!(test["error"]["code"], json!("needs_auth"));

    // 重复 id → 400 invalid_argument。
    let (status, text) = request(&app, "POST", "/v1/sources", Some(integration_body())).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{text}");
    assert_eq!(
        serde_json::from_str::<Value>(&text).expect("json")["error"]["code"],
        json!("invalid_argument")
    );

    // 非 push 类在 v1 无 adapter → 结构化 not_implemented，而不是 500。
    let mut body = integration_body();
    body["id"] = json!("script:poll");
    body["kind"] = json!("poll");
    body["config_schema"] = json!({"type": "object", "properties": {}});
    body["config"] = json!({});
    body["credentials"] = json!({});
    let (status, text) = request(&app, "POST", "/v1/sources", Some(body)).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let (status, body) = request(&app, "POST", "/v1/sources/script:poll/test", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let test: Value = serde_json::from_str(&body).expect("json");
    assert_eq!(test["ok"], json!(false));
    assert_eq!(test["error"]["code"], json!("not_implemented"));
}

/// 新建集成页的模板目录必须能直接从真实路由读到（只读、不依赖库状态）。
#[tokio::test]
async fn integration_templates_are_listed_in_real_mode() {
    let (app, _data_dir) = router();
    let (status, text) = request(&app, "GET", "/v1/integrations", None).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    assert_integration_templates(&text);
}

/// 同一响应在契约/stub 模式也必须成立（契约测试只覆盖 fixture，这里钉死双模式一致）。
#[tokio::test]
async fn integration_templates_are_listed_in_stub_mode() {
    let app = api::contract_router(TOKEN);
    let (status, text) = request(&app, "GET", "/v1/integrations", None).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    assert_integration_templates(&text);
}

fn assert_integration_templates(text: &str) {
    let body: Value = serde_json::from_str(text).expect("json");
    assert_eq!(body["version"], json!("qs.integrations.v1"));
    let items = body["items"].as_array().expect("items array");
    let kinds: Vec<&str> = items
        .iter()
        .map(|item| item["kind"].as_str().expect("kind"))
        .collect();
    assert_eq!(
        kinds,
        vec![
            "gitlab.issues",
            "github.issues",
            "zentao.tasks",
            "zentao.mybugs",
            "aws.pif",
            "wps.sheet"
        ],
        "插件 id 顺序（ADR-0021）"
    );
    let push_only: Vec<bool> = items
        .iter()
        .map(|item| item["push_only"].as_bool().expect("push_only"))
        .collect();
    assert_eq!(push_only, vec![false, false, false, false, false, false]);
    for item in items {
        for field in ["name", "description"] {
            let value = item[field].as_str().expect(field);
            assert!(!value.trim().is_empty(), "{} {field} 为空", item["kind"]);
        }
        assert_eq!(
            item["schema"]["type"],
            json!("object"),
            "{} schema 必须来自插件",
            item["kind"]
        );
        assert!(item["defaults"].is_object());
        assert!(item["machine_fields"].is_array());
        assert!(item["builtin"].as_bool().unwrap_or(false));
    }
    let zentao = &items[2];
    assert_eq!(zentao["name"], json!("禅道任务"));
    assert_eq!(
        zentao["schema"]["properties"]["token"]["x-secret"],
        json!(true)
    );
    assert_eq!(
        zentao["schema"]["properties"]["execution_id"]["type"],
        json!("integer")
    );
    let mybugs = &items[3];
    assert_eq!(mybugs["machine_fields"], json!(["account", "password"]));
    // 模板只有 schema 声明，不含任何凭据值。
    assert!(!text.contains("secret-token-123"));
}

/// 旧版/升级源把凭据写在 machine.json：列表仍显示「已有凭据」；编辑页按字段留空不改，
/// 新填的凭据写文件后清掉机器层同名旧值（否则旧密码会覆盖新密码）。
#[tokio::test]
async fn legacy_machine_secrets_count_as_saved_and_partial_edit_keeps_effective_values() {
    let db = Db::open_in_memory().expect("open qs");
    migrate::migrate_qs(&db).expect("migrate qs");
    let local = Db::open_in_memory().expect("open local");
    migrate::migrate_local(&local).expect("migrate local");
    ensure_source(&local, "script:cron", "push", "cron/push adapter").expect("seed source");
    let data_dir = std::env::temp_dir().join(format!(
        "qs-legacy-creds-test-{}-{:?}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_nanos()
    ));
    std::fs::create_dir_all(&data_dir).expect("create data dir");

    // 先按新式建源（写凭据文件），再退化成旧式：删文件、清引用、凭据只留 machine.json。
    let created = store_sources::create(
        &local,
        &json!({
            "id": "zentao_bugs:mine",
            "plugin_id": "zentao.mybugs",
            "kind": "zentao.mybugs",
            "name": "禅道 · 我的 Bug",
            "config_schema": integrations::catalog(&data_dir)
                .get("zentao.mybugs")
                .expect("plugin")
                .schema()
                .clone(),
            "config": {"base_url": "http://zentao.example.com"},
            "credentials": {"account": "legacy", "password": "legacy-pass"},
            "enabled": true
        }),
        &data_dir,
    )
    .expect("seed zentao");
    assert_eq!(created["has_credential"], json!(true));
    std::fs::remove_file(data_dir.join("creds").join("zentao_bugs:mine.json")).expect("rm creds");
    local
        .conn()
        .execute(
            "UPDATE sources SET credential_ref = NULL WHERE id = ?1",
            ["zentao_bugs:mine"],
        )
        .expect("clear ref");
    integrations::update_machine_values(
        &data_dir,
        "zentao_bugs:mine",
        &json!({"account": "legacy", "password": "legacy-pass"}),
    )
    .expect("machine secrets");

    let app = api::router_with_db_at(Some(TOKEN.to_owned()), db, local, Some(data_dir.clone()));

    // 列表：机器层凭据也算已保存（旧源不再显示「未配置」）。
    let (status, body) = request(&app, "GET", "/v1/sources", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let list: Value = serde_json::from_str(&body).expect("json");
    let zentao = list["items"]
        .as_array()
        .expect("items")
        .iter()
        .find(|item| item["id"] == json!("zentao_bugs:mine"))
        .expect("zentao item");
    assert_eq!(zentao["has_credential"], json!(true), "{body}");

    // 只改名称/配置、凭据留空：校验要通过，已有凭据原样保留。
    let (status, body) = request(
        &app,
        "PATCH",
        "/v1/sources/zentao_bugs:mine",
        Some(json!({
            "name": "禅道 · 我的 Bug（改名）",
            "config": {"base_url": "http://zentao.example.com", "type": "assignedTo"}
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let updated: Value = serde_json::from_str(&body).expect("json");
    assert_eq!(updated["item"]["has_credential"], json!(true));
    assert_eq!(updated["item"]["name"], json!("禅道 · 我的 Bug（改名）"));
    let machine =
        integrations::machine_values(&integrations::load_machine(&data_dir), "zentao_bugs:mine");
    assert_eq!(machine["account"], json!("legacy"));
    assert_eq!(machine["password"], json!("legacy-pass"));
    assert!(
        !data_dir
            .join("creds")
            .join("zentao_bugs:mine.json")
            .exists()
    );

    // 只填新密码：旧账号仍生效；新密码写凭据文件，回写后机器层也换成新值。
    let (status, body) = request(
        &app,
        "PATCH",
        "/v1/sources/zentao_bugs:mine",
        Some(json!({
            "name": "禅道 · 我的 Bug（改名）",
            "config": {"base_url": "http://zentao.example.com", "type": "assignedTo"},
            "credentials": {"password": "new-pass"}
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let machine =
        integrations::machine_values(&integrations::load_machine(&data_dir), "zentao_bugs:mine");
    assert_eq!(machine["account"], json!("legacy"), "账号应保留在机器层");
    assert_eq!(
        machine["password"],
        json!("new-pass"),
        "机器层旧密码必须被新值替换，否则运行时旧密码会盖回新密码: {machine}"
    );
    let file: Value = serde_json::from_str(
        &std::fs::read_to_string(data_dir.join("creds").join("zentao_bugs:mine.json"))
            .expect("creds file"),
    )
    .expect("creds json");
    assert_eq!(file, json!({"password": "new-pass"}));
    let updated: Value = serde_json::from_str(&body).expect("json");
    assert_eq!(updated["item"]["has_credential"], json!(true));

    // 只改账号：文件里已有的密码必须保留（按字段留空不改，不整文件覆盖）。
    let (status, body) = request(
        &app,
        "PATCH",
        "/v1/sources/zentao_bugs:mine",
        Some(json!({
            "name": "禅道 · 我的 Bug（改名）",
            "config": {"base_url": "http://zentao.example.com", "type": "assignedTo"},
            "credentials": {"account": "new-acct"}
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let file: Value = serde_json::from_str(
        &std::fs::read_to_string(data_dir.join("creds").join("zentao_bugs:mine.json"))
            .expect("creds file"),
    )
    .expect("creds json");
    assert_eq!(
        file,
        json!({"account": "new-acct", "password": "new-pass"}),
        "只改账号时旧密码不能丢"
    );
    let machine =
        integrations::machine_values(&integrations::load_machine(&data_dir), "zentao_bugs:mine");
    assert_eq!(machine["account"], json!("new-acct"));
    assert_eq!(machine["password"], json!("new-pass"));
    let updated: Value = serde_json::from_str(&body).expect("json");
    assert_eq!(updated["item"]["has_credential"], json!(true));
}

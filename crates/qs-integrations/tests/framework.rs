//! 集成框架层测试：注册表、schema 校验、SourceSession、canonical item 形状。
//!
//! 不联网、不跑真实 CLI：框架层失败（配置错/缺凭据）必须在发出任何请求之前判定。

use serde_json::{Value, json};

use qs_integrations::{
    AdapterError, CanonicalItem, Credentials, FailureKind, PollBatch, SourceSession, TestOutcome,
    adapter_for, builtin_adapters, kinds, schema, validate_source_config,
};

#[test]
fn registry_lists_builtin_kinds() {
    let adapter_kinds = kinds();
    assert_eq!(
        adapter_kinds,
        vec!["gitlab", "zentao", "zentao_bugs", "pif", "wps"]
    );
    assert_eq!(builtin_adapters().len(), 5);
    for kind in &adapter_kinds {
        assert!(adapter_for(kind).is_some(), "missing adapter: {kind}");
    }
    assert!(adapter_for("nope").is_none());
}

#[test]
fn config_schemas_are_valid() {
    for adapter in builtin_adapters() {
        let schema = adapter.config_schema();
        schema::validate_schema(&schema)
            .unwrap_or_else(|error| panic!("{} schema invalid: {error}", adapter.kind()));
        let required = schema["required"].as_array().expect("required array");
        assert!(
            !required.is_empty(),
            "{} 应有必填字段（避免空配置被当成合法）",
            adapter.kind()
        );
    }
}

#[test]
fn gitlab_requires_project_but_not_token_in_config() {
    // token 是 x-secret：不许进 config，required 校验会跳过它。
    validate_source_config(
        "gitlab",
        &json!({ "base_url": "https://gitlab.example.com", "project_id": "1" }),
    )
    .expect("valid config without token");

    let error = validate_source_config(
        "gitlab",
        &json!({ "base_url": "https://gitlab.example.com" }),
    )
    .expect_err("missing project_id");
    assert_eq!(error.kind, FailureKind::Config);

    let error = validate_source_config(
        "gitlab",
        &json!({ "base_url": "https://gitlab.example.com", "project_id": "1", "token": "leak" }),
    )
    .expect_err("token must not be in config");
    assert!(error.message.contains("credentials"), "message: {error}");

    let error = validate_source_config("unknown-kind", &json!({})).expect_err("unknown kind");
    assert_eq!(error.kind, FailureKind::Config);
}

#[test]
fn schema_validation_rejects_malformed_schemas() {
    assert!(schema::validate_schema(&json!({ "type": "array" })).is_err());
    assert!(
        schema::validate_schema(
            &json!({ "type": "object", "properties": { "a": { "type": "array" } } })
        )
        .is_err()
    );
    assert!(schema::validate_schema(&json!({ "type": "object", "properties": { "a": { "type": "string" } }, "required": ["b"] })).is_err());
    assert!(schema::validate_schema(&json!({ "type": "object", "properties": { "a": { "type": "string" }, "token": { "type": "string", "x-secret": true } }, "required": ["a", "token"] })).is_ok());
}

#[test]
fn schema_validation_rejects_bad_config_values() {
    let schema = json!({
        "type": "object",
        "properties": {
            "a": { "type": "string" },
            "mode": { "type": "string", "enum": ["x", "y"] },
            "n": { "type": "integer" },
            "token": { "type": "string", "x-secret": true }
        },
        "required": ["a", "token"]
    });

    assert!(schema::validate_config(&schema, &json!({ "a": "v" })).is_ok());
    assert!(schema::validate_config(&schema, &json!({ "a": 1 })).is_err());
    assert!(schema::validate_config(&schema, &json!({ "a": "v", "mode": "z" })).is_err());
    assert!(schema::validate_config(&schema, &json!({ "a": "v", "n": "1" })).is_err());
    assert!(schema::validate_config(&schema, &json!({ "a": "v", "unknown": 1 })).is_err());
    assert!(schema::validate_config(&schema, &json!({ "a": "v", "token": "t" })).is_err());
    assert_eq!(schema::secret_fields(&schema), vec!["token".to_owned()]);
    assert!(schema::requires_secret(&schema));
}

#[test]
fn source_session_validates_binding() {
    let session = SourceSession::new(
        "gitlab",
        json!({ "base_url": "https://gitlab.example.com", "project_id": "group/project" }),
        Some(json!({ "token": "glpat-x" })),
    )
    .expect("valid session");
    assert_eq!(session.kind(), "gitlab");

    let error = SourceSession::new(
        "gitlab",
        json!({ "base_url": "https://gitlab.example.com", "project_id": "1" }),
        Some(json!({ "token": "glpat-x", "bogus": "y" })),
    )
    .expect_err("unknown credential field");
    assert_eq!(error.kind, FailureKind::Config);

    let error = SourceSession::new("nope", json!({}), None).expect_err("unknown kind");
    assert_eq!(error.kind, FailureKind::Config);
}

#[test]
fn source_session_poll_without_credential_fails_before_network() {
    let session = SourceSession::new(
        "gitlab",
        json!({ "base_url": "http://127.0.0.1:1", "project_id": "1" }),
        None,
    )
    .expect("session");
    let error = session.poll(None).expect_err("missing credential");
    assert_eq!(error.kind, FailureKind::NeedsAuth);
}

#[test]
fn source_session_test_connection_without_credential_is_needs_auth() {
    let session = SourceSession::new(
        "zentao",
        json!({ "base_url": "http://127.0.0.1:1", "execution_id": 7 }),
        None,
    )
    .expect("session");
    let outcome = session.test_connection();
    assert_eq!(outcome.kind, Some(FailureKind::NeedsAuth));
    assert_eq!(outcome.to_json()["error"]["code"], json!("needs_auth"));
}

#[test]
fn pull_adapters_reject_missing_config_before_running_cli() {
    for (kind, config) in [
        ("zentao_bugs", json!({})),
        ("pif", json!({})),
        ("wps", json!({})),
    ] {
        let adapter = adapter_for(kind).expect("adapter");
        let outcome = adapter.test_connection(&config, None);
        assert_eq!(
            outcome.kind,
            Some(FailureKind::Config),
            "{kind} 缺必填字段应在执行命令前返回配置错"
        );
        // schema 必填校验先于任何进程启动；poll 同样不应 panic。
        assert_eq!(
            adapter.poll(&config, None, None).expect_err("config").kind,
            FailureKind::Config
        );
    }
}

#[test]
fn failure_kinds_are_stable_contract() {
    assert_eq!(FailureKind::Retryable.as_str(), "error");
    assert_eq!(FailureKind::Retryable.exit_code(), 1);
    assert_eq!(FailureKind::Config.as_str(), "config_error");
    assert_eq!(FailureKind::Config.exit_code(), 2);
    assert_eq!(FailureKind::NeedsAuth.as_str(), "needs_auth");
    assert_eq!(FailureKind::NeedsAuth.exit_code(), 3);
    assert_eq!(FailureKind::NotImplemented.as_str(), "not_implemented");
    assert_eq!(FailureKind::NotImplemented.exit_code(), 2);
}

#[test]
fn canonical_item_serializes_to_ingest_shape() {
    let mut item = CanonicalItem::new("42", "issue", "标题");
    item.summary = Some("摘要".to_owned());
    item.status = Some("opened".to_owned());
    item.priority = Some("P1".to_owned());
    item.tags = vec!["bug".to_owned()];
    item.ext = json!({ "iid": 42 });

    let value = item.to_json();
    for key in [
        "version",
        "external_id",
        "kind",
        "title",
        "summary",
        "url",
        "status",
        "priority",
        "due_at",
        "actor",
        "tags",
        "received_at",
        "source_updated_at",
        "group_hint",
        "ext",
    ] {
        assert!(value.get(key).is_some(), "missing key: {key}");
    }
    assert_eq!(value["version"], json!("qs.item.v1"));
    assert_eq!(value["external_id"], json!("42"));
    assert_eq!(value["ext"]["iid"], json!(42));
    // source 由 ingest 信封给；item 自带会与注册表比较并可能被整条丢弃。
    assert!(value.get("source").is_none());
}

#[test]
fn poll_batch_serializes_for_ingest() {
    let mut batch = PollBatch::default();
    batch.items.push(CanonicalItem::new("1", "issue", "t"));
    batch
        .dropped
        .push(qs_integrations::DroppedItem::new("2", "schema:title"));
    batch.next_cursor = Some("{\"v\":1,\"page\":2}".to_owned());

    let value = batch.to_json();
    assert_eq!(value["items"].as_array().unwrap().len(), 1);
    assert_eq!(value["dropped"][0]["reason"], json!("schema:title"));
    assert_eq!(value["next_cursor"], json!("{\"v\":1,\"page\":2}"));
    assert_eq!(value["note"], Value::Null);
}

#[test]
fn test_outcome_serializes_success_shape() {
    let outcome = TestOutcome::ok(12, "GitLab 用户 @bob");
    let value = outcome.to_json();
    assert_eq!(value["version"], json!("qs.source_test.v1"));
    assert_eq!(value["ok"], json!(true));
    assert_eq!(value["latency_ms"], json!(12));
    assert_eq!(value["state"], json!("ok"));
    assert_eq!(value["error"], Value::Null);
}

#[test]
fn adapter_error_display_includes_kind_and_message() {
    let error = AdapterError::needs_auth("token 过期");
    assert!(error.to_string().contains("needs_auth"));
    assert!(error.to_string().contains("token 过期"));
}

#[test]
fn credentials_debug_is_redacted() {
    let credentials = Credentials::from_pairs([("token", "glpat-super-secret")]);
    let debug = format!("{credentials:?}");
    assert!(
        !debug.contains("glpat"),
        "debug output leaked token: {debug}"
    );
    assert!(debug.contains("redacted"));
}

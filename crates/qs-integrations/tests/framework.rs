//! 插件框架层测试：注册表、manifest 校验、schema 校验、凭据校验、canonical item 形状、
//! 外部插件目录加载。全部离线，不跑真实 CLI/HTTP。

use std::fs;

use serde_json::{Value, json};

use qs_integrations::{
    AdapterError, BUILTIN_IDS, CanonicalItem, Credentials, FailureKind, PollBatch, adapter_for,
    builtin_adapters, builtin_catalog, kinds, normalize_id, validate_credential_fields,
    validate_source_config,
};

#[test]
fn registry_lists_builtin_plugins() {
    assert_eq!(kinds(), BUILTIN_IDS.to_vec());
    assert_eq!(builtin_adapters().len(), BUILTIN_IDS.len());
    for id in kinds() {
        assert!(adapter_for(id).is_some(), "missing adapter: {id}");
    }
    assert!(adapter_for("nope").is_none());
}

#[test]
fn legacy_kind_inputs_resolve_to_namespaced_ids() {
    assert_eq!(normalize_id("gitlab"), "gitlab.issues");
    assert_eq!(normalize_id("zentao_bugs"), "zentao.mybugs");
    assert_eq!(normalize_id("pif"), "aws.pif");
    assert_eq!(normalize_id("github"), "github.issues");
    assert_eq!(normalize_id("gitlab.issues"), "gitlab.issues");

    let catalog = builtin_catalog();
    for legacy in ["gitlab", "github", "zentao", "zentao_bugs", "pif", "wps"] {
        let plugin = catalog.resolve(legacy).expect("legacy resolves");
        assert_eq!(plugin.id(), normalize_id(legacy));
    }
}

#[test]
fn manifests_are_valid_and_namespaced() {
    let mut seen = Vec::new();
    for adapter in builtin_adapters() {
        let manifest = adapter.manifest();
        manifest
            .validate()
            .unwrap_or_else(|error| panic!("{} manifest invalid: {error}", manifest.id));
        assert!(
            manifest.id.contains('.'),
            "id 必须命名空间化：{}",
            manifest.id
        );
        seen.push(manifest.id);
    }
    seen.sort();
    seen.dedup();
    assert_eq!(seen.len(), BUILTIN_IDS.len());
}

#[test]
fn source_config_validation_layer() {
    // token 是 x-secret：不进 config，required 校验跳过。
    assert!(
        validate_source_config(
            "gitlab",
            &json!({ "base_url": "https://gitlab.example.com", "project_id": "1" })
        )
        .is_ok()
    );
    assert_eq!(
        validate_source_config("gitlab", &json!({ "base_url": "https://x" }))
            .expect_err("missing project_id")
            .kind,
        FailureKind::Config
    );
    assert!(
        validate_source_config(
            "gitlab",
            &json!({ "base_url": "https://x", "project_id": "1", "token": "leak" })
        )
        .is_err(),
        "secret 不能进 config"
    );
    // x-locator 属于机器层，不能写进源配置。
    let error = validate_source_config("aws.pif", &json!({ "aws_pif_script": "/Users/me/pif.py" }))
        .expect_err("locator in source");
    assert_eq!(error.kind, FailureKind::Config);
    assert!(error.message.contains("machine.json"), "{}", error.message);
}

#[test]
fn credential_validation() {
    let catalog = builtin_catalog();
    let gitlab = catalog.get_exact("gitlab.issues").expect("gitlab");
    let error = validate_credential_fields(gitlab, None).expect_err("missing token");
    assert_eq!(error.kind, FailureKind::NeedsAuth);

    let good = Credentials::from_pairs([("token", "t")]);
    validate_credential_fields(gitlab, Some(&good)).expect("valid");

    let unknown = Credentials::from_pairs([("token", "t"), ("extra", "x")]);
    assert_eq!(
        validate_credential_fields(gitlab, Some(&unknown))
            .expect_err("unknown")
            .kind,
        FailureKind::Config
    );
}

#[test]
fn canonical_item_roundtrip_and_validation() {
    let item = json!({
        "version": "qs.item.v1",
        "external_id": "1",
        "kind": "bug",
        "title": "标题",
        "status": "active",
        "state": "open",
        "tags": ["a"],
        "ext": {}
    });
    let parsed = CanonicalItem::from_json(&item).expect("parse");
    assert_eq!(parsed.external_id, "1");
    assert_eq!(parsed.state.as_deref(), Some("open"));
    let roundtrip = parsed.to_json();
    assert_eq!(roundtrip["external_id"], json!("1"));
    assert_eq!(roundtrip["state"], json!("open"));

    let error = CanonicalItem::from_json(&json!({ "external_id": "1" })).expect_err("no title");
    assert_eq!(error, "schema:title");
    let error = CanonicalItem::from_json(&json!({ "title": "t" })).expect_err("no id");
    assert_eq!(error, "schema:external_id");
}

#[test]
fn external_plugin_directory_loads_and_reports_bad_manifests() {
    let base = std::env::temp_dir().join(format!("qs-plugin-catalog-{}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    fs::create_dir_all(base.join("demo.example")).expect("dir");
    let manifest = json!({
        "api_version": 1,
        "id": "demo.example",
        "version": "0.1.0",
        "name": "Demo",
        "capabilities": ["poll", "test"],
        "requires": { "locator": ["python"] },
        "config_schema": {
            "type": "object",
            "properties": {
                "python": { "type": "string", "x-locator": true, "default": "python3" }
            },
            "required": []
        },
        "transport": {
            "kind": "command",
            "program": "python",
            "args": ["{plugin_dir}/run.py"],
            "env_allow": [],
            "timeout_ms": 1000
        },
        "status_map": { "done": "closed" },
        "poll": { "default_limit": 20 }
    });
    fs::write(
        base.join("demo.example/plugin.json"),
        serde_json::to_string_pretty(&manifest).expect("json"),
    )
    .expect("write manifest");

    // 坏插件：id 不合法。
    fs::create_dir_all(base.join("Bad")).expect("dir");
    fs::write(
        base.join("Bad/plugin.json"),
        r#"{"api_version":1,"id":"Bad","name":"x","config_schema":{"type":"object","properties":{"a":{"type":"string"}}},"transport":{"kind":"command","program":"python"}}"#,
    )
    .expect("write bad");

    let mut catalog = builtin_catalog();
    let errors = catalog.load_plugins_dir(&base);
    assert_eq!(errors.len(), 1, "坏插件应报错但不阻断：{errors:?}");
    let plugin = catalog.get_exact("demo.example").expect("loaded plugin");
    assert!(!plugin.is_builtin());
    assert_eq!(plugin.manifest.status_map["done"], "closed");
    assert_eq!(plugin.manifest.poll_limit(), 20);
    // 外部插件的 schema 也能驱动表单：locator 字段被识别。
    assert_eq!(plugin.locator_fields().len(), 1);

    let _ = fs::remove_dir_all(base);
}

#[test]
fn manifest_errors_are_explicit() {
    let mut manifest = builtin_adapters()[0].manifest();
    manifest.api_version = 99;
    assert!(manifest.validate().is_err());

    let mut manifest = builtin_adapters()[0].manifest();
    manifest.id = "builtin.x".to_owned();
    assert!(manifest.validate().is_err());
}

#[test]
fn adapter_error_helpers_keep_shape() {
    let error = AdapterError::needs_auth("token 过期");
    assert_eq!(error.kind, FailureKind::NeedsAuth);
    assert_eq!(error.kind.error_code(), "needs_auth");
    let batch = PollBatch::push_only("push-only");
    assert!(batch.items.is_empty());
    assert!(batch.note.is_some());
    let _ = std::any::type_name::<Value>();
}

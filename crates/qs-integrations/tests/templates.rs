//! 内置集成模板测试（issue 6）：模板与 adapter 注册表、schema 同源，GUI 顺序稳定。

use serde_json::{Value, json};

use qs_integrations::{adapter_for, kinds, templates};

#[test]
fn templates_cover_every_builtin_kind_once() {
    let list = templates();
    let mut template_kinds: Vec<&str> = list.iter().map(|template| template.kind).collect();
    let mut adapter_kinds = kinds();
    template_kinds.sort_unstable();
    adapter_kinds.sort_unstable();
    assert_eq!(
        template_kinds, adapter_kinds,
        "模板必须覆盖且只覆盖内置 adapter"
    );

    // kind 字典序（GUI 直接按返回顺序渲染，顺序必须稳定）。
    let ordered: Vec<&str> = list.iter().map(|template| template.kind).collect();
    assert_eq!(
        ordered,
        vec!["gitlab", "pif", "wps", "zentao", "zentao_bugs"]
    );
}

#[test]
fn template_metadata_is_filled() {
    for template in templates() {
        assert!(
            !template.name.trim().is_empty(),
            "{} name 为空",
            template.kind
        );
        assert!(
            !template.description.trim().is_empty(),
            "{} description 为空",
            template.kind
        );
        // GUI 是无框表单，说明必须是中文，避免「只有 raw JSON」的体验（名称保留品牌原文）。
        assert!(
            !template.description.is_ascii(),
            "{} description 应为中文说明: {}",
            template.kind,
            template.description
        );
    }
}

#[test]
fn bridge_templates_are_pull_adapters() {
    // 三个本机 CLI 桥接渠道都自动拉取，不再是 push-only。
    for template in templates() {
        assert!(
            !template.push_only,
            "{} 应可自动拉取（push_only=false）",
            template.kind
        );
    }
}

#[test]
fn schemas_come_from_adapters() {
    for template in templates() {
        let adapter = adapter_for(template.kind).expect("registered adapter");
        assert_eq!(
            template.schema,
            adapter.config_schema(),
            "{} schema 必须来自 adapter（配置页与校验同源）",
            template.kind
        );
        qs_integrations::schema::validate_schema(&template.schema).expect("valid schema");
    }
}

#[test]
fn defaults_are_collected_from_schema() {
    let defaults = |kind: &str| -> Value {
        templates()
            .into_iter()
            .find(|template| template.kind == kind)
            .expect("template")
            .defaults
    };

    assert_eq!(
        defaults("gitlab"),
        json!({
            "base_url": "https://gitlab.example.com",
            "state": "opened",
            "per_page": 20,
            "timeout_ms": 10000
        })
    );
    assert_eq!(
        defaults("zentao"),
        json!({ "limit": 100, "timeout_ms": 10000 })
    );
    assert_eq!(
        defaults("pif"),
        json!({
            "python": "python3",
            "script": "",
            "state": "all",
            "limit": 50,
            "timeout_ms": 25000
        })
    );
    assert_eq!(
        defaults("zentao_bugs"),
        json!({
            "python": "python3",
            "script": "",
            "type": "assignedTo",
            "limit": 50,
            "timeout_ms": 20000
        })
    );
    assert_eq!(
        defaults("wps"),
        json!({
            "cli": "",
            "python": "python3",
            "resolve_script": "",
            "title_column": "标题",
            "due_column": "截止时间",
            "status_column": "状态",
            "limit": 100,
            "timeout_ms": 25000
        })
    );
}

#[test]
fn zentao_schema_keeps_secret_and_integer_contract() {
    let zentao = templates()
        .into_iter()
        .find(|template| template.kind == "zentao")
        .expect("zentao template");
    assert_eq!(
        zentao.schema["properties"]["token"]["x-secret"],
        json!(true)
    );
    assert_eq!(
        zentao.schema["properties"]["execution_id"]["type"],
        json!("integer")
    );
    assert_eq!(
        zentao.schema["required"],
        json!(["base_url", "execution_id", "token"])
    );
}

//! 派生性测试：子命令集恒等于命令注册表，新增注册项零代码改动即出现。

use serde_json::{Value, json};

use qs_cli::{CommandMeta, help_text, render, render_batch, render_table, resolve};

fn registry_body() -> Value {
    json!({
        "version": "qs.commands.v1",
        "commands": [
            {
                "name": "task.add",
                "scope": "write",
                "args_schema": {
                    "type": "object",
                    "required": ["title"],
                    "properties": {
                        "title": {"type": "string"},
                        "priority": {"type": "string"},
                        "due_at": {"type": "string"}
                    }
                },
                "output_schema": {"$ref": "qs.batch.v1"}
            },
            {
                "name": "task.list",
                "scope": "read",
                "args_schema": {
                    "type": "object",
                    "properties": {
                        "filter.status": {"type": "string"},
                        "limit": {"type": "integer"}
                    }
                },
                "output_schema": {"$ref": "qs.view.v1"}
            },
            {
                "name": "source.test",
                "scope": "read",
                "args_schema": {
                    "type": "object",
                    "required": ["id"],
                    "properties": {"id": {"type": "string"}}
                },
                "output_schema": {"$ref": "qs.source_test.v1"}
            }
        ]
    })
}

fn argv(tokens: &[&str]) -> Vec<String> {
    tokens.iter().map(|t| (*t).to_owned()).collect()
}

#[test]
fn help_subcommands_equal_registry_without_code_changes() {
    let mut registry = CommandMeta::list(&registry_body());
    let help = help_text(&registry);
    assert!(help.contains("qs task add"), "{help}");
    assert!(help.contains("qs task list"), "{help}");
    assert!(help.contains("qs source test"), "{help}");

    // 新增一条注册（模拟服务端加命令）→ help 自动出现，CLI 代码零改动。
    registry.push(CommandMeta {
        name: "group.archive".to_owned(),
        scope: "write".to_owned(),
        args_schema: json!({"type": "object", "required": ["id"], "properties": {"id": {"type": "string"}}}),
        output_schema: json!({"$ref": "qs.batch.v1"}),
    });
    let help = help_text(&registry);
    assert!(help.contains("qs group archive"), "{help}");
    let listed: Vec<&str> = help
        .lines()
        .filter(|line| {
            let trimmed = line.trim_start();
            trimmed.starts_with("qs ") && !trimmed.contains("[--server") && !trimmed.contains("|")
        })
        .collect();
    assert_eq!(listed.len(), registry.len(), "子命令条数与注册表逐项相等");
}

#[test]
fn resolve_group_verb_and_positional_required_arg() {
    let registry = CommandMeta::list(&registry_body());
    let (name, args) = resolve(&registry, &argv(&["task", "add", "写周报"])).expect("resolve");
    assert_eq!(name, "task.add");
    assert_eq!(args, json!({"title": "写周报"}));

    let (name, args) = resolve(
        &registry,
        &argv(&["task", "add", "title=改标题", "priority=P1"]),
    )
    .expect("resolve");
    assert_eq!(name, "task.add");
    assert_eq!(args, json!({"title": "改标题", "priority": "P1"}));

    // 整数参数按 args_schema 类型转换。
    let (name, args) = resolve(
        &registry,
        &argv(&["task", "list", "filter.status=todo", "limit=5"]),
    )
    .expect("resolve");
    assert_eq!(name, "task.list");
    assert_eq!(args, json!({"filter.status": "todo", "limit": 5}));

    // 直接点号命令同样可用。
    let (name, _) = resolve(&registry, &argv(&["source.test", "id=script:cron"])).expect("resolve");
    assert_eq!(name, "source.test");
}

#[test]
fn resolve_rejects_unknown_command_and_argument() {
    let registry = CommandMeta::list(&registry_body());
    let err = resolve(&registry, &argv(&["task", "rename", "id=x"])).expect_err("should fail");
    assert!(err.contains("unknown command"), "{err}");

    let err = resolve(&registry, &argv(&["task", "list", "bogus=1"])).expect_err("should fail");
    assert!(err.contains("unknown argument"), "{err}");

    let err = resolve(&registry, &argv(&["task", "list", "limit=abc"])).expect_err("should fail");
    assert!(err.contains("expect integer"), "{err}");
}

#[test]
fn render_view_as_text_table_and_batch_as_changes() {
    let view = json!({
        "version": "qs.view.v1",
        "view": "tasks",
        "rev": 7,
        "items": [
            {"id": "01930f00-0000-7000-8000-000000000001", "title": "写周报", "status": "todo"},
            {"id": "01930f00-0000-7000-8000-000000000002", "title": "改标题", "status": "done"}
        ],
        "page": {"next_cursor": null, "total": 2},
        "stats": {"todo": 1, "done": 1}
    });
    let table = render_table(&view);
    assert!(table.contains("title"), "{table}");
    assert!(table.contains("写周报"), "{table}");
    assert!(table.contains("total: 2"), "{table}");

    let batch = json!({
        "version": "qs.batch.v1",
        "mutation_id": "01930f00-0000-7000-8000-0000000000aa",
        "changes": [
            {"seq": 1, "entity": "task", "entity_id": "01930f00-0000-7000-8000-000000000001",
             "op": "task.create", "fields": {"title": {"was": null, "now": "写周报"}}}
        ],
        "undo_hint": {"kind": "undo", "mutation_id": "01930f00-0000-7000-8000-0000000000aa", "undoable_until": "2026-12-15T00:00:00.000Z"}
    });
    let text = render(&batch, &json!({"$ref": "qs.batch.v1"}));
    assert!(text.contains("task.create"), "{text}");
    assert!(text.contains("undo: POST /v1/mutations/"), "{text}");

    let rendered = render(&view, &json!({"$ref": "qs.view.v1"}));
    assert!(rendered.contains("写周报"), "{rendered}");

    assert_eq!(render_batch(&json!({"changes": []})), "(no changes)");
}

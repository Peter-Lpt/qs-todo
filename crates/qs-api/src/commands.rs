//! 命令注册表（ADR-0007 / ADR-0014）：CLI、命令面板、MCP 的唯一派生源。
//!
//! 命令 = 名字 + scope + `args_schema` + `output_schema`。`GET /v1/commands` 原样输出；
//! `capabilities.commands` 取本表的名字集（契约测试双向校验）。

use serde_json::{Value, json};

/// v1 命令名全集（顺序即 `capabilities.commands` 输出顺序）。
pub const COMMAND_NAMES: &[&str] = &[
    "task.add",
    "task.update",
    "task.reorder",
    "task.bundle",
    "task.unbundle",
    "task.note",
    "task.done",
    "task.reopen",
    "task.delete",
    "task.restore",
    // 回收站：彻底删除（不可恢复）；30 天后由 serve 自动清（ADR-0018）。
    "task.purge",
    "task.list",
    "task.show",
    "session.attach",
    "session.detach",
    "source.test",
    "events.tail",
    "summary.stats",
    "task.claim",
    "task.beat",
];

/// 命令注册表（`name/scope/args_schema/output_schema`，形状见 `contracts/v1/commands.json`）。
pub fn command_registry() -> Vec<Value> {
    let task_props = json!({
        "id": {"type": "string"},
        "title": {"type": "string"},
        "group_id": {"type": "string"},
        "due_at": {"type": "string"},
        "priority": {"type": "string"},
        // 任务展示字段：tags 为字符串数组，url/description 为可选字符串（source_id/external_id 仅 task.add 接受）。
        "tags": {"type": "array", "items": {"type": "string"}},
        "url": {"type": "string"},
        "description": {"type": "string"}
    });
    let batch = json!({"$ref": "qs.batch.v1"});
    let view = json!({"$ref": "qs.view.v1"});

    vec![
        json!({"name": "task.add", "scope": "write", "args_schema": {
            "type": "object", "required": ["title"], "properties": {
                "title": {"type": "string"}, "group_id": {"type": "string"},
                "due_at": {"type": "string"}, "priority": {"type": "string"},
                "tags": {"type": "array", "items": {"type": "string"}},
                "source_id": {"type": "string"}, "external_id": {"type": "string"},
                "url": {"type": "string"}, "description": {"type": "string"},
                // 扩展位（ADR-0008）：来源元数据，契约里始终是对象。
                "ext": {"type": "object"}
            }}, "output_schema": batch}),
        json!({"name": "task.update", "scope": "write", "args_schema": {
            "type": "object", "required": ["id"], "properties": task_props}, "output_schema": batch}),
        json!({"name": "task.reorder", "scope": "write", "args_schema": {
            "type": "object", "required": ["ids"], "properties": {
                "ids": {"type": "array", "items": {"type": "string"}}
            }}, "output_schema": batch}),
        json!({"name": "task.bundle", "scope": "write", "args_schema": {
            "type": "object", "required": ["ids"], "properties": {
                "ids": {"type": "array", "items": {"type": "string"}},
                "title": {"type": "string"},
                "id": {"type": "string"}
            }}, "output_schema": batch}),
        json!({"name": "task.unbundle", "scope": "write", "args_schema": {
            "type": "object", "required": ["id"], "properties": {
                "id": {"type": "string"}
            }}, "output_schema": batch}),
        json!({"name": "task.note", "scope": "write", "args_schema": {
            "type": "object", "required": ["id", "text"], "properties": {
                "id": {"type": "string"}, "text": {"type": "string"}
            }}, "output_schema": batch}),
        json!({"name": "task.done", "scope": "write", "args_schema": {
            "type": "object", "required": ["id"], "properties": {
                "id": {"type": "string"},
                "done_source": {"type": "string", "enum": ["user", "agent"]},
                "summary": {"type": "string"}
            }}, "output_schema": batch}),
        json!({"name": "task.reopen", "scope": "write", "args_schema": {
            "type": "object", "required": ["id"], "properties": {"id": {"type": "string"}}},
            "output_schema": batch}),
        json!({"name": "task.delete", "scope": "write", "args_schema": {
            "type": "object", "required": ["id"], "properties": {"id": {"type": "string"}}},
            "output_schema": batch}),
        json!({"name": "task.restore", "scope": "write", "args_schema": {
            "type": "object", "required": ["id"], "properties": {"id": {"type": "string"}}},
            "output_schema": batch}),
        json!({"name": "task.purge", "scope": "write", "args_schema": {
            "type": "object", "required": ["id"], "properties": {"id": {"type": "string"}}},
            "output_schema": batch}),
        json!({"name": "task.list", "scope": "read", "args_schema": {
            "type": "object", "properties": {
                "filter.status": {"type": "string"}, "limit": {"type": "integer"}
            }}, "output_schema": view}),
        json!({"name": "task.show", "scope": "read", "args_schema": {
            "type": "object", "required": ["id"], "properties": {"id": {"type": "string"}}},
            "output_schema": view}),
        json!({"name": "session.attach", "scope": "write", "args_schema": {
            "type": "object", "required": ["task_id", "session_id"], "properties": {
                "task_id": {"type": "string"}, "session_id": {"type": "string"},
                "runner": {"type": "string"}
            }}, "output_schema": batch}),
        json!({"name": "session.detach", "scope": "write", "args_schema": {
            "type": "object", "required": ["execution_id"], "properties": {
                "execution_id": {"type": "string"}, "summary": {"type": "string"}
            }}, "output_schema": batch}),
        json!({"name": "source.test", "scope": "admin", "args_schema": {
            "type": "object", "required": ["id"], "properties": {"id": {"type": "string"}}},
            "output_schema": json!({"$ref": "qs.source_test.v1"})}),
        json!({"name": "events.tail", "scope": "read", "args_schema": {
            "type": "object", "properties": {
                "since": {"type": "integer"}, "limit": {"type": "integer"}
            }}, "output_schema": json!({"$ref": "qs.events.v1"})}),
        json!({"name": "summary.stats", "scope": "read", "args_schema": {
            "type": "object", "properties": {"days": {"type": "integer"}}},
            "output_schema": view}),
        json!({"name": "task.claim", "scope": "write", "args_schema": {
            "type": "object", "required": ["id"], "properties": {
                "id": {"type": "string"}, "session_id": {"type": "string"},
                "runner": {"type": "string"}
            }}, "output_schema": batch}),
        json!({"name": "task.beat", "scope": "write", "args_schema": {
            "type": "object", "required": ["id"], "properties": {"id": {"type": "string"}}},
            "output_schema": batch}),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registry_names_match_constant() {
        let registry = command_registry();
        let names: Vec<_> = registry
            .iter()
            .map(|c| c["name"].as_str().expect("name"))
            .collect();
        assert_eq!(names, COMMAND_NAMES);
    }

    #[test]
    fn every_command_has_scope_and_output_schema() {
        for c in command_registry() {
            assert!(c["scope"].is_string(), "{c}");
            assert!(c["output_schema"].is_object(), "{c}");
        }
    }
}

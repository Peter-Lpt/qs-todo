//! 第三方插件扩展验收（ADR-0023）：不改核心代码，目录里放一个 manifest 就能成为新 kind。

use std::path::{Path, PathBuf};

use serde_json::json;

use qs_integrations::{Catalog, PluginTransport, builtin_catalog};

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "qs-plugin-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).expect("dir");
    dir
}

#[cfg(unix)]
fn make_executable(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).expect("chmod");
}

fn write_demo_plugin(root: &Path) -> PathBuf {
    let dir = root.join("demo.todo");
    std::fs::create_dir_all(&dir).expect("plugin dir");
    let manifest = json!({
        "api_version": 1,
        "id": "demo.todo",
        "name": "示例待办",
        "description": "演示插件：任何源都可以用这套契约",
        "capabilities": ["poll", "test"],
        "requires": {"locator": ["poll_program"]},
        "config_schema": {
            "type": "object",
            "properties": {
                "poll_program": {"type": "string", "x-locator": true, "title": "轮询程序"}
            },
            "required": ["poll_program"]
        },
        "transport": {"kind": "command", "program": "poll_program", "args": []},
        "poll": {"default_limit": 10}
    });
    std::fs::write(
        dir.join("plugin.json"),
        serde_json::to_string_pretty(&manifest).expect("json"),
    )
    .expect("manifest");

    let script = r#"#!/bin/sh
payload=$(cat)
case "$payload" in
  *'"capability":"test"'*)
    printf '%s\n' '{"ok":true,"message":"demo 可用"}'
    ;;
  *)
    printf '%s\n' '{"items":[{"external_id":"demo-1","kind":"task","title":"来自第三方插件的待办","url":"https://example.com/demo/1","status":"open","state":"open","source_updated_at":"2026-12-01T00:00:00Z"}],"next_cursor":null}'
    ;;
esac
"#;
    let program = dir.join("poll.sh");
    std::fs::write(&program, script).expect("script");
    #[cfg(unix)]
    make_executable(&program);
    program
}

#[cfg(unix)]
#[test]
fn third_party_plugin_works_without_core_changes() {
    let data_dir = temp_dir("ok");
    let plugin_dir = data_dir.join("plugins");
    let program = write_demo_plugin(&plugin_dir);

    let mut catalog = builtin_catalog();
    let errors = catalog.load_plugins_dir(&plugin_dir);
    assert!(errors.is_empty(), "插件加载错误：{errors:?}");

    let plugin = catalog.get("demo.todo").expect("新 kind 被发现");
    matches!(plugin.manifest.transport, PluginTransport::Command { .. });

    // 源配置里不写路径；机器层 locator 由内核合并后交给插件。
    plugin
        .validate_source_config(&json!({}))
        .expect("源配置校验通过");
    let config = json!({"poll_program": program.to_string_lossy()});

    let batch = plugin.poll(&config, None, None).expect("poll");
    assert_eq!(batch.items.len(), 1);
    assert_eq!(batch.items[0].external_id, "demo-1");
    assert_eq!(batch.items[0].title, "来自第三方插件的待办");
    assert_eq!(batch.items[0].state.as_deref(), Some("open"));

    let outcome = plugin.test_connection(&config, None);
    assert!(outcome.kind.is_none(), "test capability：{outcome:?}");
}

#[test]
fn incompatible_plugin_is_skipped_not_fatal() {
    let data_dir = temp_dir("bad");
    let plugin_dir = data_dir.join("plugins");
    let dir = plugin_dir.join("demo.bad");
    std::fs::create_dir_all(&dir).expect("dir");
    std::fs::write(
        dir.join("plugin.json"),
        json!({
            "api_version": 2,
            "id": "demo.bad",
            "name": "未来版本",
            "config_schema": {"type": "object", "properties": {}},
            "transport": {"kind": "builtin", "adapter": "x"}
        })
        .to_string(),
    )
    .expect("manifest");

    let mut catalog = Catalog::new();
    let errors = catalog.load_plugins_dir(&plugin_dir);
    assert_eq!(errors.len(), 1, "不兼容插件要记录错误");
    assert!(catalog.get("demo.bad").is_none(), "坏插件不进入目录");
}

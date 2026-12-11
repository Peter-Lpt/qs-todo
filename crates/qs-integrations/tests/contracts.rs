//! 契约守卫：`integrations/<plugin-id>/schema.json` 与代码内 manifest 必须同源。
//!
//! 内置 adapter 通过 `include_str!` 读同一个文件，这里再做一次文件系统级断言，
//! 防止有人只改代码或只改文件造成配置页与校验漂移。

use std::collections::BTreeSet;
use std::path::PathBuf;

use qs_integrations::{builtin_adapters, kinds};

fn integrations_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("integrations")
}

#[test]
fn every_builtin_plugin_has_schema_file() {
    let dir = integrations_dir();
    let expected: BTreeSet<&str> = kinds().into_iter().collect();
    let mut actual = BTreeSet::new();
    for entry in std::fs::read_dir(&dir).expect("integrations dir") {
        let entry = entry.expect("entry");
        if entry.path().is_dir()
            && let Some(name) = entry.file_name().to_str()
        {
            actual.insert(name.to_owned());
        }
    }
    let actual: BTreeSet<&str> = actual.iter().map(String::as_str).collect();
    assert_eq!(
        actual, expected,
        "integrations/ 目录必须与内置插件 id 一一对应"
    );
}

#[test]
fn schema_files_match_manifests() {
    for adapter in builtin_adapters() {
        let manifest = adapter.manifest();
        let path = integrations_dir().join(&manifest.id).join("schema.json");
        let from_file: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).expect("schema file"))
                .expect("valid json");
        assert_eq!(
            from_file, manifest.config_schema,
            "{} 的 schema.json 与 manifest.config_schema 不一致",
            manifest.id
        );
    }
}

//! 集成文档契约测试：`integrations/<kind>/schema.json` 必须与 adapter 代码同源。
//!
//! 配置页拿 schema.json 渲染，后端拿 `config_schema()` 校验；两处漂移会出现
//! 「页面能填、保存被拒」或「字段没渲染但 required 卡住」。这里用断言钉死。

use std::fs;
use std::path::{Path, PathBuf};

use serde_json::Value;

use qs_integrations::{adapter_for, kinds, schema};

fn integrations_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../integrations")
}

#[test]
fn every_builtin_kind_has_matching_schema_file() {
    for kind in kinds() {
        let path = integrations_dir().join(kind).join("schema.json");
        let text =
            fs::read_to_string(&path).unwrap_or_else(|error| panic!("{}: {error}", path.display()));
        let from_file: Value = serde_json::from_str(&text)
            .unwrap_or_else(|error| panic!("{} 不是合法 JSON: {error}", path.display()));
        schema::validate_schema(&from_file)
            .unwrap_or_else(|error| panic!("{} schema 不合法: {error}", path.display()));
        let adapter = adapter_for(kind).expect("registered adapter");
        assert_eq!(
            from_file,
            adapter.config_schema(),
            "integrations/{kind}/schema.json 与 adapter::config_schema() 不一致（配置页与校验必须同源）"
        );
    }
}

#[test]
fn integrations_dir_has_no_stray_kinds() {
    let expected = kinds();
    let entries = fs::read_dir(integrations_dir()).expect("read integrations dir");
    for entry in entries {
        let entry = entry.expect("dir entry");
        if !entry.file_type().expect("file type").is_dir() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        assert!(
            expected.contains(&name.as_str()),
            "integrations/{name} 没有对应的内置 adapter（新增集成要同时改 adapter 注册表）"
        );
    }
}

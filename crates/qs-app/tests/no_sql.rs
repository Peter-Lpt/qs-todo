//! 验收断言：GUI 内无 SQL / 不直连数据库（只作为 HTTP 客户端存在）。

use std::fs;
use std::path::PathBuf;

fn app_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

#[test]
fn gui_sources_contain_no_sql() {
    for entry in fs::read_dir(app_dir().join("src")).expect("read src") {
        let path = entry.expect("entry").path();
        if path.extension().and_then(|e| e.to_str()) != Some("rs") {
            continue;
        }
        let source = fs::read_to_string(&path).expect("read source");
        for needle in [
            "rusqlite",
            "INSERT INTO",
            "SELECT ",
            "UPDATE tasks",
            "CREATE TABLE",
        ] {
            assert!(
                !source.contains(needle),
                "{} 内出现 SQL/数据库依赖：{needle}",
                path.display()
            );
        }
    }
}

#[test]
fn gui_manifest_has_no_database_dependency() {
    let manifest = fs::read_to_string(app_dir().join("Cargo.toml")).expect("read Cargo.toml");
    // 只看 [dependencies] 段；dev-dependencies 里的 qs-store 仅用于测试起服务。
    let runtime_deps = manifest
        .split("[dependencies]")
        .nth(1)
        .and_then(|rest| rest.split("[dev-dependencies]").next())
        .unwrap_or_default();
    for needle in ["qs-store", "rusqlite"] {
        assert!(!runtime_deps.contains(needle), "GUI 运行时不依赖 {needle}");
    }
}

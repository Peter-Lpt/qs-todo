//! 升级演练（ADR-0024）：旧 local.db + 旧 `qs.config.v1` 升到插件模型后
//! 源、凭据引用、通用配置都在，个人绝对路径移出项目文件，未知字段不丢。

use std::path::PathBuf;

use serde_json::{Value, json};

use qs_core::config::ProjectConfig;
use qs_serve::{integrations, project_config};
use qs_store::Db;
use qs_store::migrate::migrate_local;
use qs_store::sources as store_sources;

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "qs-upgrade-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).expect("create data dir");
    dir
}

const OLD_SCRIPT: &str = "/Users/macos/.agents/skills/zentao-bug-analyze/my_bugs.py";

#[test]
fn v1_db_and_config_upgrade_keeps_state() {
    let dir = temp_dir("v1");
    let local = Db::open(dir.join("local.db")).expect("open");
    migrate_local(&local).expect("migrate");

    // 旧库里的源：kind 还是 zentao_bugs，config 含个人路径和未知字段。
    store_sources::create(
        &local,
        &json!({
            "id": "zentao_bugs:me",
            "kind": "zentao_bugs",
            "name": "我的 Bug",
            "config_schema": {"type": "object", "properties": {}},
            "config": {
                "type": "assignedTo",
                "limit": 20,
                "module": "支付",
                "base_url": "http://zentao.example.com",
                "python": "/usr/bin/python3",
                "script": OLD_SCRIPT,
                "custom_note": "keep-me"
            },
            "credentials": {"account": "alice", "password": "secret"}
        }),
        &dir,
    )
    .expect("seed legacy source");

    // 旧配置文件（v1）：同样内容 + 通用配置。
    let config_dir = dir.join("config");
    std::fs::create_dir_all(&config_dir).expect("config dir");
    let config_path = config_dir.join("qs.config.json");
    let v1 = json!({
        "version": "qs.config.v1",
        "server": {"addr": "127.0.0.1:0", "data_dir": dir.to_string_lossy()},
        "integrations": {
            "common": {"timeout_ms": 9000},
            "sources": [{
                "id": "zentao_bugs:me",
                "kind": "zentao_bugs",
                "name": "我的 Bug",
                "enabled": false,
                "config": {
                    "type": "assignedTo",
                    "limit": 20,
                    "module": "支付",
                    "base_url": "http://zentao.example.com",
                    "python": "/usr/bin/python3",
                    "script": OLD_SCRIPT,
                    "custom_note": "keep-me"
                }
            }]
        }
    });
    std::fs::write(&config_path, v1.to_string()).expect("write v1 config");

    // 升级：读 v1 配置 → apply 到旧库 → 一次性迁移旧 kind。
    let config = ProjectConfig::read(&config_path)
        .expect("parse")
        .expect("config");
    project_config::apply(&local, &dir, &config).expect("apply");
    let catalog = integrations::catalog(&dir);
    let changed = integrations::upgrade_legacy_sources(&local, &dir, &catalog).expect("upgrade");
    assert!(changed >= 1, "旧 kind 应被迁移");

    let source = store_sources::get(&local, "zentao_bugs:me")
        .expect("get")
        .expect("source");
    assert_eq!(source["plugin_id"], "zentao.mybugs");
    assert_eq!(source["kind"], "zentao.mybugs", "kind 输出兼容旧客户端");
    assert_eq!(source["config"]["type"], "assignedTo", "旧配置字段要保留");
    assert_eq!(source["config"]["module"], "支付");
    assert_eq!(source["config"]["base_url"], "http://zentao.example.com");
    assert_eq!(
        source["config"]["custom_note"], "keep-me",
        "未知字段必须透传"
    );
    assert!(
        source["config"].get("script").is_none() && source["config"].get("python").is_none(),
        "个人路径必须移出项目配置"
    );
    assert_eq!(source["has_credential"], true);

    // 机器层：个人路径 + 凭据都在；凭据文件不再被项目文件引用。
    let machine = integrations::machine_values(&integrations::load_machine(&dir), "zentao_bugs:me");
    assert_eq!(machine["legacy_script"], OLD_SCRIPT);
    assert_eq!(machine["legacy_python"], "/usr/bin/python3");
    assert_eq!(machine["account"], "alice");
    assert_eq!(machine["password"], "secret");
    let machine_file = dir.join("machine.json");
    assert!(machine_file.is_file());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&machine_file)
            .expect("meta")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "machine.json 必须 0600");
    }

    // 再写项目文件：不带个人路径、不带密码，未知字段仍在。
    project_config::persist(
        &local,
        &dir,
        Some(&config_path),
        &qs_core::config::ServerConfig::default(),
    )
    .expect("persist");
    let text = std::fs::read_to_string(&config_path).expect("read config");
    assert!(!text.contains(OLD_SCRIPT), "个人路径不能进仓库配置");
    assert!(!text.contains("secret"), "凭据不能进仓库配置");
    assert!(text.contains("custom_note"), "未知字段要原样写回");
    assert!(text.contains("qs.config.v2"), "新文件用 v2 版本号");

    // 幂等：再跑一遍不报错、不再改。
    let again =
        integrations::upgrade_legacy_sources(&local, &dir, &catalog).expect("upgrade twice");
    assert_eq!(again, 0, "迁移必须幂等");
}

#[test]
fn unknown_top_level_config_keys_survive_roundtrip() {
    let root: Value = json!({
        "version": "qs.config.v2",
        "server": {"addr": "127.0.0.1:17777", "future_server_key": 1},
        "integrations": {
            "common": {"timeout_ms": 5000},
            "future_section": {"a": 1},
            "sources": [{
                "id": "gitlab:team",
                "plugin_id": "gitlab.issues",
                "future_source_key": true,
                "config": {"base_url": "https://gitlab.example.com", "project_id": "3"}
            }]
        },
        "future_top_key": {"nested": true}
    });
    let config = ProjectConfig::parse(&serde_json::to_string(&root).expect("json")).expect("parse");
    let written = config.to_value();
    assert_eq!(written["future_top_key"]["nested"], true);
    assert_eq!(written["server"]["future_server_key"], 1);
    assert_eq!(written["integrations"]["future_section"]["a"], 1);
    assert_eq!(
        written["integrations"]["sources"][0]["future_source_key"],
        true
    );
}

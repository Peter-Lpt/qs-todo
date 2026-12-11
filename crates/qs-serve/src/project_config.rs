//! 项目配置（`config/qs.config.json`）的定位、应用与回写（ADR-0020/0023）。
//!
//! 一句话边界：**配置文件是「可提交的入口」，`local.db` 是运行期真相，`machine.json` 是本机层**。
//! 项目层只放非敏感、跨机器一致的值；凭据与 `x-locator`（解释器/命令路径）写到
//! `<data_dir>/machine.json`（0600，不进仓库）。启动时把项目文件 upsert 进设备库；
//! GUI/API 改动后把设备库现状回写项目文件与机器文件。

use std::path::{Path, PathBuf};

use qs_core::config::{self, IntegrationsConfig, ProjectConfig, ServerConfig, SourceConfig};
use qs_core::{ErrorCode, QsError};
use qs_store::StoreError;
use qs_store::settings as serve_settings;
use qs_store::sources;
use serde_json::{Map, Value, json};

use crate::integrations as ints;

/// 已定位并解析的项目配置。
pub struct Loaded {
    pub path: PathBuf,
    pub config: ProjectConfig,
}

/// 读取项目配置；未启用或文件不存在返回 `None`。
pub fn load() -> Result<Option<Loaded>, QsError> {
    let explicit = std::env::var_os(config::FILE_ENV).map(PathBuf::from);
    let data_dir_overridden = std::env::var_os("QS_DATA_DIR").is_some();
    if explicit.is_none() && data_dir_overridden {
        return Ok(None);
    }
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf));
    let Some(path) = config::locate(explicit.as_deref(), &cwd, exe_dir.as_deref()) else {
        return Ok(None);
    };
    let Some(parsed) = ProjectConfig::read(&path)? else {
        return Err(QsError::new(
            ErrorCode::InvalidConfig,
            format!("project config not found: {}", path.display()),
        ));
    };
    Ok(Some(Loaded {
        path,
        config: parsed,
    }))
}

/// 展开项目配置里的路径：只处理 `~/` 前缀（其余原样）。
pub fn expand_path(raw: &str) -> PathBuf {
    if let Some(rest) = raw.strip_prefix("~/")
        && let Ok(home) = std::env::var("HOME")
    {
        return PathBuf::from(home).join(rest);
    }
    PathBuf::from(raw)
}

/// 把文件内容 upsert 进设备库：轮询间隔、集成通用配置、每个源（项目值/机器值分开）。
pub fn apply(local: &qs_store::Db, data_dir: &Path, config: &ProjectConfig) -> Result<(), QsError> {
    if let Some(seconds) = config.server.poll_interval_seconds {
        let seconds = seconds.clamp(0, serve_settings::MAX_POLL_INTERVAL_SECONDS);
        serve_settings::set_poll_interval(local, seconds).map_err(store)?;
    }
    serve_settings::set_common(local, &config.integrations.common).map_err(store)?;
    let catalog = ints::catalog(data_dir);
    for source in &config.integrations.sources {
        if let Err(error) = upsert_source(local, data_dir, &catalog, source) {
            eprintln!("qs-serve: 项目配置里的集成 {} 未生效：{error}", source.id);
        }
    }
    if let Err(error) = refresh_schemas(local, data_dir) {
        eprintln!("qs-serve: 刷新集成 schema 失败：{error}");
    }
    Ok(())
}

/// 用当前插件 schema 刷新已存源的表单描述（纯声明，不动配置值与凭据）。
pub fn refresh_schemas(local: &qs_store::Db, data_dir: &Path) -> Result<(), QsError> {
    let catalog = ints::catalog(data_dir);
    for row in sources::list(local).map_err(store)? {
        let Some(id) = row["id"].as_str() else {
            continue;
        };
        let Some(plugin) = ints::plugin_for(&catalog, &row) else {
            continue;
        };
        if row["config_schema"] == *plugin.schema() {
            continue;
        }
        let body = json!({ "config_schema": plugin.schema() });
        if let Err(error) = sources::update(local, id, &body, data_dir) {
            eprintln!("qs-serve: 集成 {id} 的 schema 未刷新：{error}");
        }
    }
    Ok(())
}

fn upsert_source(
    local: &qs_store::Db,
    data_dir: &Path,
    catalog: &qs_integrations::Catalog,
    source: &SourceConfig,
) -> Result<(), QsError> {
    let plugin = catalog.get(&source.plugin_id);
    let (schema, project, machine, credential) = match plugin {
        Some(plugin) => {
            let (project, machine, credential) = ints::split_config(
                Some(plugin.schema()),
                &source.config,
                Some(&source.credential),
                &source.plugin_id,
            );
            // 先拆层再校验：项目文件里误写的 locator/secret 迁移到机器层，不算错。
            ints::validate_source(plugin, &project, credential.as_ref())?;
            (plugin.schema().clone(), project, machine, credential)
        }
        None => {
            // push/cron 这类纯接收源没有插件：用空 schema 落库，保证配置可被完整快照。
            (
                json!({"type": "object", "properties": {}}),
                source.config.clone(),
                json!({}),
                (!source.credential.as_object().is_some_and(|o| o.is_empty()))
                    .then(|| source.credential.clone()),
            )
        }
    };
    let machine = ints::prune_empty(&machine);
    if let Some(machine) = machine.as_object().filter(|object| !object.is_empty()) {
        ints::update_machine_values(data_dir, &source.id, &Value::Object(machine.clone()))?;
    }
    let body = json!({
        "id": source.id,
        "plugin_id": source.plugin_id,
        "kind": source.plugin_id,
        "name": source.name,
        "enabled": source.enabled,
        "config_schema": schema,
        "config": project,
        "credentials": credential,
    });
    let existing = sources::get(local, &source.id).map_err(store)?;
    // 插件或 schema 变了，旧 status（上次 poll 的成功/失败）不再可信：清空重测，避免升级后显示假绿。
    let stale = existing.as_ref().is_none_or(|row| {
        row["plugin_id"] != body["plugin_id"] || row["config_schema"] != body["config_schema"]
    });
    if existing.is_some() {
        sources::update(local, &source.id, &body, data_dir).map_err(store)?;
    } else {
        sources::create(local, &body, data_dir).map_err(store)?;
    }
    if stale && existing.is_some() {
        sources::set_status(local, &source.id, &json!({})).map_err(store)?;
    }
    Ok(())
}

/// 从设备库拼出完整配置（`x-common` 字段上提到 `integrations.common`）。
pub fn compose(
    local: &qs_store::Db,
    data_dir: &Path,
    server: &ServerConfig,
) -> Result<ProjectConfig, QsError> {
    let settings = serve_settings::get(local).map_err(store)?;
    let catalog = ints::catalog(data_dir);
    let mut common = settings
        .integration_common
        .as_object()
        .cloned()
        .unwrap_or_default();
    let mut rows = Vec::new();
    for row in sources::list(local).map_err(store)? {
        let Some(id) = row["id"].as_str() else {
            continue;
        };
        let plugin = ints::plugin_for(&catalog, &row);
        let config = row["config"].as_object().cloned().unwrap_or_default();
        let mut project = Map::new();
        for (key, value) in config {
            let shared = plugin
                .map(|plugin| {
                    plugin.schema()["properties"][&key]["x-common"]
                        .as_bool()
                        .unwrap_or(false)
                })
                .unwrap_or(false);
            if shared {
                common.entry(key).or_insert(value);
            } else {
                project.insert(key, value);
            }
        }
        let plugin_id = row["plugin_id"]
            .as_str()
            .filter(|value| !value.is_empty())
            .or_else(|| row["kind"].as_str())
            .unwrap_or("push")
            .to_owned();
        rows.push(SourceConfig {
            id: id.to_owned(),
            plugin_id,
            name: row["name"].as_str().unwrap_or(id).to_owned(),
            enabled: row["enabled"].as_bool().unwrap_or(false),
            config: Value::Object(project),
            // 项目文件不写凭据：凭据在 machine.json / 兼容的 creds 文件里。
            credential: json!({}),
            extra: json!({}),
        });
    }
    let mut server = server.clone();
    server.poll_interval_seconds = Some(settings.poll_interval_seconds);
    Ok(ProjectConfig {
        server,
        integrations: IntegrationsConfig {
            common: Value::Object(common),
            sources: rows,
            extra: json!({}),
        },
        extra: json!({}),
    })
}

/// 把设备库现状回写项目配置与机器配置；没有启用项目配置时只写机器层。
pub fn persist(
    local: &qs_store::Db,
    data_dir: &Path,
    path: Option<&Path>,
    server: &ServerConfig,
) -> Result<(), QsError> {
    // 机器层：已存值 + 各行里仍是 x-locator/x-secret 的键（老库/手改）。
    let mut machine = ints::load_machine(data_dir);
    let catalog = ints::catalog(data_dir);
    for row in sources::list(local).map_err(store)? {
        let Some(id) = row["id"].as_str() else {
            continue;
        };
        let Some(plugin) = ints::plugin_for(&catalog, &row) else {
            continue;
        };
        let (_, values, credential) = ints::split_config(
            Some(plugin.schema()),
            &row["config"],
            sources::read_credential(data_dir, id)
                .map_err(store)?
                .as_ref(),
            id,
        );
        let mut merged = ints::machine_values(&machine, id);
        if let (Some(target), Some(values)) = (merged.as_object_mut(), values.as_object()) {
            target.extend(values.clone());
        }
        if let (Some(target), Some(values)) = (
            merged.as_object_mut(),
            credential.and_then(|c| c.as_object().cloned()),
        ) {
            target.extend(values);
        }
        machine["sources"][id]["values"] = merged;
    }
    ints::save_machine(data_dir, &machine)?;
    let Some(path) = path else {
        return Ok(());
    };
    let config = compose(local, data_dir, server)?;
    config.write(path)
}

fn store(error: StoreError) -> QsError {
    match error {
        StoreError::Core(error) => error,
        other => QsError::new(ErrorCode::InternalError, format!("storage error: {other}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use qs_store::migrate::migrate_local;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "qs-project-config-{tag}-{}-{}",
            std::process::id(),
            qs_core::now_ts()
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    fn db() -> qs_store::Db {
        let db = qs_store::Db::open_in_memory().expect("open");
        migrate_local(&db).expect("migrate");
        db
    }

    #[test]
    fn empty_file_stays_empty_until_saved() {
        let dir = temp_dir("empty");
        let path = dir.join("config/qs.config.json");
        let config = ProjectConfig::parse("{}").expect("parse");
        config.write(&path).expect("write");
        let read = ProjectConfig::read(&path).expect("read").expect("some");
        assert_eq!(read, config);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn apply_seeds_sources_and_machine_values() {
        let dir = temp_dir("apply");
        let local = db();
        let config = ProjectConfig::parse(
            r#"{
                "server": {"poll_interval_seconds": 300},
                "integrations": {
                    "common": {"python": "python3.11"},
                    "sources": [{
                        "id": "aws:pif", "plugin_id": "aws.pif", "name": "PIF",
                        "config": {"state": "all", "limit": 20, "python": "/usr/bin/python3.11"}
                    }]
                }
            }"#,
        )
        .expect("parse");
        apply(&local, &dir, &config).expect("apply");

        let settings = serve_settings::get(&local).expect("settings");
        assert_eq!(settings.poll_interval_seconds, 300);
        assert_eq!(settings.integration_common["python"], json!("python3.11"));

        let source = qs_store::sources::get(&local, "aws:pif")
            .expect("get")
            .expect("exists");
        assert_eq!(source["kind"], json!("aws.pif"));
        assert_eq!(source["config"]["state"], json!("all"));
        assert_eq!(source["config"]["python"], Value::Null);
        let machine = ints::machine_values(&ints::load_machine(&dir), "aws:pif");
        assert_eq!(machine["python"], json!("/usr/bin/python3.11"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn persist_keeps_project_file_free_of_locators() {
        let dir = temp_dir("persist");
        let local = db();
        let config = ProjectConfig::parse(
            r#"{"integrations": {"sources": [{
                "id": "aws:pif", "plugin_id": "aws.pif", "name": "PIF",
                "config": {"state": "all", "aws_pif_script": "/tmp/pif.py"}
            }]}}"#,
        )
        .expect("parse");
        apply(&local, &dir, &config).expect("apply");
        let path = dir.join("config/qs.config.json");
        persist(&local, &dir, Some(&path), &ServerConfig::default()).expect("persist");
        let raw = std::fs::read_to_string(&path).expect("read");
        assert!(
            !raw.contains("/tmp/pif.py"),
            "机器路径不能进项目配置：{raw}"
        );
        let machine = ints::machine_values(&ints::load_machine(&dir), "aws:pif");
        assert_eq!(machine["aws_pif_script"], json!("/tmp/pif.py"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}

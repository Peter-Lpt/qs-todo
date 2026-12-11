//! 项目配置（`config/qs.config.json`）的定位、应用与回写（ADR-0020）。
//!
//! 一句话边界：**配置文件是「可读可改的入口」，`local.db` 是运行期真相**。
//! 启动时把文件 upsert 进设备库；GUI/API 改动后把设备库现状回写文件，
//! 文件因此始终是「当前项目所有用到的配置」的一份完整快照（含凭据，已 gitignore）。
//!
//! 只在两种情况下参与：`QS_CONFIG` 显式指定，或数据目录是默认的 `~/.qs-todo`。
//! 测试/UI 审计用 `QS_DATA_DIR` 指向临时目录——此时不读也不写项目配置，
//! 避免把真实配置灌进临时库或把截图数据写回仓库。

use std::path::{Path, PathBuf};

use qs_core::config::{self, IntegrationsConfig, ProjectConfig, ServerConfig, SourceConfig};
use qs_core::{ErrorCode, QsError};
use qs_integrations::config::hoist_common;
use qs_integrations::templates;
use qs_store::sources;
use serde_json::{Value, json};

use qs_store::StoreError;
use qs_store::settings as serve_settings;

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

/// 把文件内容 upsert 进设备库：轮询间隔、集成通用配置、每个源（含凭据）。
///
/// 只增不删：删源请走 GUI/API（文件里删掉一个源不会连带删库，防止误删）。
pub fn apply(local: &qs_store::Db, data_dir: &Path, config: &ProjectConfig) -> Result<(), QsError> {
    if let Some(seconds) = config.server.poll_interval_seconds {
        let seconds = seconds.clamp(0, serve_settings::MAX_POLL_INTERVAL_SECONDS);
        serve_settings::set_poll_interval(local, seconds).map_err(store)?;
    }
    serve_settings::set_common(local, &config.integrations.common).map_err(store)?;
    for source in &config.integrations.sources {
        // 单个源写失败只警告：配置文件手改容易出错，不能因此让 serve 起不来。
        if let Err(error) = upsert_source(local, data_dir, source) {
            eprintln!("qs-serve: 项目配置里的集成 {} 未生效：{error}", source.id);
        }
    }
    if let Err(error) = refresh_schemas(local, data_dir) {
        eprintln!("qs-serve: 刷新集成 schema 失败：{error}");
    }
    Ok(())
}

/// 用当前内置 schema 刷新已存源的表单描述。
///
/// 目的：老库里的 schema 没有 `x-common` 标记，界面会把「超时/脚本路径」这类
/// 通用字段继续显示在单个源里。刷新是纯声明性的，不动配置值与凭据。
pub fn refresh_schemas(local: &qs_store::Db, data_dir: &Path) -> Result<(), QsError> {
    let templates = templates();
    for row in sources::list(local).map_err(store)? {
        let Some(id) = row["id"].as_str() else {
            continue;
        };
        let Some(kind) = row["kind"].as_str() else {
            continue;
        };
        let Some(template) = templates.iter().find(|template| template.kind == kind) else {
            continue;
        };
        if row["config_schema"] == template.schema {
            continue;
        }
        let body = json!({ "config_schema": template.schema });
        // 老配置里可能有新 schema 已删掉的字段：刷新 schema 失败就跳过，不动源本身。
        if let Err(error) = sources::update(local, id, &body, data_dir) {
            eprintln!("qs-serve: 集成 {id} 的 schema 未刷新：{error}");
        }
    }
    Ok(())
}

fn upsert_source(
    local: &qs_store::Db,
    data_dir: &Path,
    source: &SourceConfig,
) -> Result<(), QsError> {
    // 未知 kind（push/cron 这类纯接收源没有内置模板）：用空 schema 落库，
    // 否则项目配置无法覆盖「所有用到的源」，重启后还得手工补。
    let schema = templates()
        .into_iter()
        .find(|template| template.kind == source.kind)
        .map(|template| template.schema)
        .unwrap_or_else(|| json!({"type": "object", "properties": {}}));
    let body = json!({
        "id": source.id,
        "kind": source.kind,
        "name": source.name,
        "enabled": source.enabled,
        "config_schema": schema,
        "config": source.config,
        "credentials": source.credential,
    });
    if sources::get(local, &source.id).map_err(store)?.is_some() {
        sources::update(local, &source.id, &body, data_dir).map_err(store)?;
    } else {
        sources::create(local, &body, data_dir).map_err(store)?;
    }
    Ok(())
}

/// 从设备库拼出完整配置（源配置里的通用字段会被上提到 `common`）。
///
/// `server` 传启动时解析出的监听/鉴权参数；自动拉取间隔以库里的设置为准。
pub fn compose(
    local: &qs_store::Db,
    data_dir: &Path,
    server: &ServerConfig,
) -> Result<ProjectConfig, QsError> {
    let settings = serve_settings::get(local).map_err(store)?;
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
        let kind = row["kind"].as_str().unwrap_or("push");
        let remaining = hoist_common(kind, &row["config"], &mut common);
        rows.push(SourceConfig {
            id: id.to_owned(),
            kind: kind.to_owned(),
            name: row["name"].as_str().unwrap_or(id).to_owned(),
            enabled: row["enabled"].as_bool().unwrap_or(false),
            config: remaining,
            credential: sources::read_credential(data_dir, id)
                .map_err(store)?
                .unwrap_or_else(|| json!({})),
        });
    }
    let mut server = server.clone();
    server.poll_interval_seconds = Some(settings.poll_interval_seconds);
    Ok(ProjectConfig {
        server,
        integrations: IntegrationsConfig {
            common: Value::Object(common),
            sources: rows,
        },
    })
}

/// 把设备库现状回写项目配置；没有启用项目配置时是 no-op。
pub fn persist(
    local: &qs_store::Db,
    data_dir: &Path,
    path: Option<&Path>,
    server: &ServerConfig,
) -> Result<(), QsError> {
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
    fn apply_seeds_sources_common_and_poll_interval() {
        let dir = temp_dir("apply");
        let local = db();
        let config = ProjectConfig::parse(
            r#"{
                "server": {"poll_interval_seconds": 300},
                "integrations": {
                    "common": {"python": "python3.11", "zentao_bugs_script": "/bugs.py"},
                    "sources": [{
                        "id": "zentao_bugs:me", "kind": "zentao_bugs", "name": "我的 Bug",
                        "config": {"type": "assignedTo", "limit": 20}
                    }]
                }
            }"#,
        )
        .expect("parse");
        apply(&local, &dir, &config).expect("apply");

        let settings = serve_settings::get(&local).expect("settings");
        assert_eq!(settings.poll_interval_seconds, 300);
        assert_eq!(settings.integration_common["python"], json!("python3.11"));

        let source = sources::get(&local, "zentao_bugs:me")
            .expect("get")
            .expect("source");
        assert_eq!(source["name"], json!("我的 Bug"));
        assert_eq!(source["config"]["limit"], json!(20));
        assert!(
            source["config_schema"]["properties"]["python"]["x-common"] == json!(true),
            "apply 后 schema 应带上 x-common"
        );

        // 再跑一次是幂等的（不因已存在而报错）。
        apply(&local, &dir, &config).expect("apply twice");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn compose_hoists_common_fields_and_reads_credentials() {
        let dir = temp_dir("compose");
        let local = db();
        let templates = templates();
        let schema_of = |kind: &str| {
            templates
                .iter()
                .find(|template| template.kind == kind)
                .expect("template")
                .schema
                .clone()
        };
        let pif = json!({
            "id": "pif:me", "kind": "pif", "name": "PIF", "enabled": true,
            "config_schema": schema_of("pif"),
            "config": {"state": "unread", "python": "python3", "script": "/s/pif.py"},
        });
        sources::create(&local, &pif, &dir).expect("create pif");
        let gitlab = json!({
            "id": "gitlab:open-aws", "kind": "gitlab", "name": "GitLab", "enabled": false,
            "config_schema": schema_of("gitlab"),
            "config": {
                "base_url": "https://gitlab.example.com",
                "project_id": "42",
                "timeout_ms": 5000
            },
            "credentials": {"token": "glpat-secret"},
        });
        sources::create(&local, &gitlab, &dir).expect("create gitlab");

        let server = ServerConfig {
            addr: Some("127.0.0.1:8787".to_owned()),
            token: None,
            data_dir: None,
            poll_interval_seconds: None,
        };
        let config = compose(&local, &dir, &server).expect("compose");
        let pif = config
            .integrations
            .sources
            .iter()
            .find(|source| source.id == "pif:me")
            .expect("pif");
        assert_eq!(pif.config, json!({"state": "unread"}));
        assert_eq!(config.integrations.common["python"], json!("python3"));
        assert_eq!(config.integrations.common["pif_script"], json!("/s/pif.py"));
        let gitlab = config
            .integrations
            .sources
            .iter()
            .find(|source| source.id == "gitlab:open-aws")
            .expect("gitlab");
        assert_eq!(gitlab.credential["token"], json!("glpat-secret"));
        // 第一个源的 timeout_ms 被上提，第二个源保留自己的显式值。
        assert_eq!(config.integrations.common["timeout_ms"], json!(5000));
        assert_eq!(config.server.poll_interval_seconds, Some(0));

        // 回写 + 重新解析 + apply 到空库：配置能完整复活。
        let path = dir.join("config/qs.config.json");
        persist(&local, &dir, Some(&path), &server).expect("persist");
        let reloaded = ProjectConfig::read(&path).expect("read").expect("some");
        let fresh = db();
        apply(&fresh, &dir, &reloaded).expect("apply");
        let revived = sources::get(&fresh, "pif:me")
            .expect("get")
            .expect("source");
        assert_eq!(revived["config"], json!({"state": "unread"}));
        let revived_gitlab = sources::get(&fresh, "gitlab:open-aws")
            .expect("get")
            .expect("gitlab");
        assert_eq!(revived_gitlab["has_credential"], json!(true));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn persist_without_path_is_noop() {
        let dir = temp_dir("noop");
        let local = db();
        persist(&local, &dir, None, &ServerConfig::default()).expect("noop");
        assert!(!dir.join("config/qs.config.json").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}

//! qs-serve：唯一持有 SQLite 的常驻进程（ADR-0006 / ADR-0009）。
//!
//! 起动时完成 qs.db/local.db 建库迁移；`/v1/views` 读真库，其余接口按需接真实现。
//!
//! 配置来源（ADR-0020，后者覆盖前者）：默认值 < 项目配置 `config/qs.config.json`
//! < 环境变量（`QS_ADDR`/`QS_TOKEN`/`QS_DATA_DIR`/`QS_POLL_INTERVAL_S`）。
//! 项目配置写在仓库里、已被 gitignore；启动时把文件 upsert 进设备库，
//! 运行中每次改动再回写文件（GUI 改完 = 文件同步，见 `project_config`）。

use std::path::PathBuf;

use anyhow::Context as _;
use qs_core::config::ServerConfig;
use qs_serve::{api, default_data_dir, project_config, scheduler};
use qs_store::ingest::ensure_source;
use qs_store::migrate::{migrate_local, migrate_qs};
use qs_store::settings as serve_settings;

/// 默认监听地址（ADR-0009）；可用 `QS_ADDR` 或项目配置覆盖。
const DEFAULT_ADDR: &str = "127.0.0.1:8787";

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let loaded = project_config::load().context("load project config")?;
    let config = loaded.as_ref().map(|loaded| &loaded.config);

    let dir = match std::env::var("QS_DATA_DIR") {
        Ok(dir) if !dir.is_empty() => PathBuf::from(dir),
        _ => config
            .and_then(|config| config.server.data_dir.as_deref())
            .map(project_config::expand_path)
            .unwrap_or_else(default_data_dir),
    };
    let addr = env_or("QS_ADDR", config.and_then(|c| c.server.addr.clone()))
        .filter(|addr| !addr.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_ADDR.to_owned());
    let token = std::env::var("QS_TOKEN")
        .ok()
        .filter(|token| !token.is_empty())
        .or_else(|| {
            config
                .and_then(|c| c.server.token.clone())
                .filter(|t| !t.is_empty())
        });
    if token.is_none() {
        eprintln!("qs-serve: 警告：QS_TOKEN 未设置，API 不做鉴权（仅限本地开发，ADR-0006）");
    }

    std::fs::create_dir_all(&dir).with_context(|| format!("create data dir {}", dir.display()))?;
    let db = qs_store::Db::open(dir.join("qs.db"))
        .with_context(|| format!("open {}", dir.join("qs.db").display()))?;
    let version = migrate_qs(&db).context("migrate qs.db")?;
    let local = qs_store::Db::open(dir.join("local.db"))
        .with_context(|| format!("open {}", dir.join("local.db").display()))?;
    let local_version = migrate_local(&local).context("migrate local.db")?;

    // ① 项目配置 → 设备库（按 id upsert；只增不删，删源走 GUI/API）。
    if let Some(config) = config {
        project_config::apply(&local, &dir, config).context("apply project config")?;
    }
    ensure_source(&local, "script:cron", "push", "cron/push adapter").context("seed source")?;

    // 旧库升级（ADR-0023）：v1 的 5 个 kind 改写成插件实例，凭据/路径迁到机器层。
    let integration_catalog = qs_serve::integrations::catalog(&dir);
    match qs_serve::integrations::upgrade_legacy_sources(&local, &dir, &integration_catalog) {
        Ok(0) => {}
        Ok(count) => eprintln!("qs-serve: 已升级 {count} 个旧集成到插件模型"),
        Err(error) => eprintln!("qs-serve: 旧集成升级失败（继续启动）：{error}"),
    }
    // 兼容旧用法：环境变量只在「设置还没落库过」时作为初值，之后以 GUI/API 的值为准，
    // 避免重启时把用户在界面里关掉的自动拉取又打开。
    if let Some(seconds) = env_poll_interval()
        && !serve_settings::is_configured(&local).context("read serve settings")?
    {
        serve_settings::set_poll_interval(&local, seconds).context("seed poll interval")?;
    }

    let project_server = ServerConfig {
        addr: Some(addr.clone()),
        token: token.clone(),
        data_dir: Some(dir.display().to_string()),
        poll_interval_seconds: None,
        extra: serde_json::json!({}),
    };
    let config_path = loaded.as_ref().map(|loaded| loaded.path.clone());
    // ② 设备库 → 项目配置：首次启动会补齐成完整快照（含凭据，文件 0600）。
    if let Some(path) = config_path.as_deref() {
        if let Err(error) = project_config::persist(&local, &dir, Some(path), &project_server) {
            eprintln!("qs-serve: 回写项目配置失败：{error}");
        } else {
            eprintln!("qs-serve: 项目配置 {}", path.display());
        }
    }

    let app = api::router_with_db_at_config(
        token,
        db,
        local,
        Some(dir.clone()),
        config_path,
        project_server,
    );
    // 自动拉取常驻线程：关闭时只在后台等设置开启（间隔每次循环从 local.db 重读）。
    scheduler::spawn(dir.clone());
    // 回收站：保留 30 天，启动先清一次，之后每小时一次（ADR-0018）。
    scheduler::spawn_trash_sweeper(dir.clone());
    eprintln!(
        "qs-serve: data dir {} (qs schema v{version}, local schema v{local_version})",
        dir.display()
    );
    let listener = tokio::net::TcpListener::bind(&addr)
        .await
        .with_context(|| format!("bind {addr}"))?;
    eprintln!("qs-serve listening on http://{addr}");
    axum::serve(listener, app).await.context("serve")?;
    Ok(())
}

/// 显式环境变量优先，其次项目配置；空串视同未设置。
fn env_or(key: &str, fallback: Option<String>) -> Option<String> {
    match std::env::var(key) {
        Ok(value) if !value.trim().is_empty() => Some(value),
        _ => fallback,
    }
}

/// `QS_POLL_INTERVAL_S` 仅作启动初值（秒，0 视同未设置）；运行期以设置接口为准。
fn env_poll_interval() -> Option<i64> {
    std::env::var("QS_POLL_INTERVAL_S")
        .ok()?
        .parse::<i64>()
        .ok()
        .filter(|seconds| *seconds > 0)
        .filter(|seconds| *seconds <= serve_settings::MAX_POLL_INTERVAL_SECONDS)
}

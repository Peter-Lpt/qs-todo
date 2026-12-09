//! qs-serve：唯一持有 SQLite 的常驻进程（ADR-0006 / ADR-0009）。
//!
//! 起动时完成 qs.db/local.db 建库迁移；`/v1/views` 读真库，其余接口按需接真实现。

use anyhow::Context as _;
use qs_serve::{api, default_data_dir, scheduler};
use qs_store::ingest::ensure_source;
use qs_store::migrate::{migrate_local, migrate_qs};
use qs_store::settings as serve_settings;

/// 默认监听地址（ADR-0009）；可用 `QS_ADDR` 覆盖。
const DEFAULT_ADDR: &str = "127.0.0.1:8787";

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let addr = std::env::var("QS_ADDR").unwrap_or_else(|_| DEFAULT_ADDR.to_owned());
    let token = std::env::var("QS_TOKEN").ok().filter(|t| !t.is_empty());
    if token.is_none() {
        eprintln!("qs-serve: 警告：QS_TOKEN 未设置，API 不做鉴权（仅限本地开发，ADR-0006）");
    }
    let dir = default_data_dir();
    std::fs::create_dir_all(&dir).with_context(|| format!("create data dir {}", dir.display()))?;
    let db = qs_store::Db::open(dir.join("qs.db"))
        .with_context(|| format!("open {}", dir.join("qs.db").display()))?;
    let version = migrate_qs(&db).context("migrate qs.db")?;
    let local = qs_store::Db::open(dir.join("local.db"))
        .with_context(|| format!("open {}", dir.join("local.db").display()))?;
    let local_version = migrate_local(&local).context("migrate local.db")?;
    ensure_source(&local, "script:cron", "push", "cron/push adapter").context("seed source")?;
    // 兼容旧用法：环境变量只在「设置还没落库过」时作为初值，之后以 GUI/API 的值为准，
    // 避免重启时把用户在界面里关掉的自动拉取又打开。
    if let Some(seconds) = env_poll_interval()
        && !serve_settings::is_configured(&local).context("read serve settings")?
    {
        serve_settings::set_poll_interval(&local, seconds).context("seed poll interval")?;
    }
    let app = api::router_with_db_at(token, db, local, Some(dir.clone()));
    // 自动拉取常驻线程：关闭时只在后台等设置开启（间隔每次循环从 local.db 重读）。
    scheduler::spawn(dir.clone());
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

/// `QS_POLL_INTERVAL_S` 仅作启动初值（秒，0 视同未设置）；运行期以设置接口为准。
fn env_poll_interval() -> Option<i64> {
    std::env::var("QS_POLL_INTERVAL_S")
        .ok()?
        .parse::<i64>()
        .ok()
        .filter(|seconds| *seconds > 0)
        .filter(|seconds| *seconds <= serve_settings::MAX_POLL_INTERVAL_SECONDS)
}

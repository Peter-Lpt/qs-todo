//! qs-app 入口：确保 qs-serve 在线（`cargo run -p qs-app` 时自动拉起同目录的 serve），
//! 再开 CPUI 窗口。

use std::net::TcpStream;
use std::time::Duration;

fn main() -> Result<(), cpui::Error> {
    // 无窗口截图：渲染一帧到 PNG 后退出（不建窗口、不弹前台，供 agent/CI 看图）。
    if let Some(path) = std::env::var("QS_UI_HEADLESS")
        .ok()
        .filter(|value| !value.trim().is_empty())
    {
        use qs_app::app::Page;
        let page = Page::from_env(std::env::var("QS_UI_HEADLESS_PAGE").ok().as_deref());
        let flag = |name: &str| {
            std::env::var(name)
                .map(|value| value.trim() != "0" && !value.trim().is_empty())
                .unwrap_or(false)
        };
        match qs_app::app::GuiApp::render_headless(
            &path,
            page,
            flag("QS_UI_HEADLESS_FLOAT"),
            flag("QS_UI_HEADLESS_DETAIL"),
        ) {
            Ok(()) => return Ok(()),
            Err(error) => {
                eprintln!("qs-app: 无窗口截图失败: {error}");
                std::process::exit(1);
            }
        }
    }
    ensure_serve();
    let mut app = qs_app::GuiApp::new();
    if let Some(audit) = qs_app::app::AuditConfig::from_env() {
        app = app.with_audit(audit);
    }
    // 设计稿 A 主窗：1120×760（最小 880×600，左栏 200 + 内容 + 右栏 300）。
    // 选项统一在 `app::main_options`（整合标题栏、品牌字体、窗口图标），重开主窗同源。
    cpui::run(qs_app::app::main_options(), app)
}

/// 开发态便利：没有 serve 在跑时拉起同目录的 `qs-serve`，省掉"另开终端"这步。
/// 显式 `QS_SERVER`（远端/临时实例）或截图审计模式一律不代管，避免抢端口。
/// 服务地址：项目配置 `server.addr` 优先，否则 127.0.0.1:8787（与 GuiApp 的 URL 同源）。
fn project_addr() -> String {
    let explicit = std::env::var_os(qs_core::config::FILE_ENV).map(std::path::PathBuf::from);
    let cwd = match std::env::current_dir() {
        Ok(cwd) => cwd,
        Err(_) => return qs_core::config::DEFAULT_HTTP_ADDR.to_owned(),
    };
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(std::path::Path::to_path_buf));
    qs_core::config::locate(explicit.as_deref(), &cwd, exe_dir.as_deref())
        .and_then(|path| qs_core::config::ProjectConfig::read(&path).ok().flatten())
        .and_then(|config| config.server.addr)
        .filter(|addr| !addr.trim().is_empty())
        .unwrap_or_else(|| qs_core::config::DEFAULT_HTTP_ADDR.to_owned())
}

fn ensure_serve() {
    if std::env::var("QS_SERVER").is_ok_and(|value| !value.trim().is_empty())
        || std::env::var("QS_UI_AUDIT").is_ok()
    {
        return;
    }
    if reachable() {
        return;
    }
    let sibling = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.join("qs-serve")))
        .filter(|path| path.exists());
    let program = match sibling {
        Some(path) => path.into_os_string(),
        None => "qs-serve".into(),
    };
    // 子进程独立运行：app 关了 serve 还在，下次启动直接复用。
    let _ = std::process::Command::new(program)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
    for _ in 0..30 {
        if reachable() {
            return;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn reachable() -> bool {
    let addr = project_addr();
    let Ok(addr) = addr.parse() else {
        return false;
    };
    TcpStream::connect_timeout(&addr, Duration::from_millis(300)).is_ok()
}

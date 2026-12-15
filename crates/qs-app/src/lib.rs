//! qs-app：CPUI 桌面 GUI：只做 API 客户端，永不持库。
//!
//! - `client`：同步 HTTP 客户端（视图快照 / 事件增量 / 命令）。
//! - `app`：CPUI 窗口 + 后台刷新线程（`Waker` 唤醒重绘）。
//! - `float`：悬浮窗（自由拖拽尺寸、两按钮自适应布局，样式与主窗共用 `theme` / `ui_kit`）。

pub mod app;
pub mod client;
pub mod float;
pub mod macos;
pub mod pages_trigger;
pub mod settings;
mod theme;
mod ui_kit;

pub use app::GuiApp;
pub use client::{ClientError, GuiClient, Snapshot, TaskItem};

/// 桌面身份（Wayland app_id / Windows AppUserModelID / 托盘）：所有窗口与托盘共用。
pub const APP_ID: &str = "com.qstodo.app";

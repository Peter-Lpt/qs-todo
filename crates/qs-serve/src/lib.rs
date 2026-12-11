//! qs-serve 库：HTTP API 装配（`api::router`）+ 常驻进程入口（`main.rs`）。
//!
//! 拆出 lib 是为了让 `tests/contract.rs` 能直接对 Router 发请求（不走网络）。

use std::path::PathBuf;

pub mod api;
pub mod integrations;
pub mod poller;
pub mod project_config;
pub mod scheduler;

/// 默认数据目录：`QS_DATA_DIR` 优先，否则 `$HOME/.qs-todo`。
///
/// 进程入口与 API（未显式注入目录时）共用这一处，避免口径漂移；
/// `qs-app` 有一份 GUI 侧的同名实现（GUI 不依赖 serve，故不跨 crate 合并）。
pub fn default_data_dir() -> PathBuf {
    if let Ok(dir) = std::env::var("QS_DATA_DIR") {
        return PathBuf::from(dir);
    }
    PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| ".".to_owned())).join(".qs-todo")
}

//! qs-todo API 协议层（ADR-0004 / ADR-0007 / ADR-0008）。
//!
//! 只描述协议：响应包形状、错误信封、渲染格式与各注册表（视图/命令/限制）。
//! 不依赖 `axum`/`rusqlite`/`cpui`，服务端装配（路由、SSE、鉴权）在 `qs-serve`。
//! 契约 fixture 在 `contracts/v1/`。

pub mod commands;
pub mod format;
pub mod limits;
pub mod render;
pub mod response;
pub mod views;

pub use commands::{COMMAND_NAMES, command_registry};
pub use format::Format;
pub use response::{BatchResponse, ErrorBody, ErrorResponse, Page, ViewResponse};
pub use views::{VIEWS, ViewSpec};

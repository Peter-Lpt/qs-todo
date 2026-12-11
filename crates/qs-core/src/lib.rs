//! qs-todo 内核 crate。
//!
//! 边界（ADR-0006）：**不依赖** UI、网络、存储实现与其他 qs-* crate。
//! 只放纯逻辑：行契约、批次 `Op`、事件派生、视图投影类型、错误与版本常量。

pub mod config;
pub mod error;
pub mod events;
pub mod hlc;
pub mod id;
pub mod ops;
pub mod status;
pub mod time;
pub mod version;
pub mod views;

pub use error::{ErrorCode, QsError, Result};
pub use hlc::Hlc;
pub use id::new_id;
pub use status::stable_hash;
pub use time::{format_ts, now, now_ts};

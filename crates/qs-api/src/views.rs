//! 视图注册表（实体见 [`qs_core::views`]）。
//!
//! 注册表放在 qs-core：qs-store 的真库查询也要按同一份规格执行，而 qs-store
//! 不允许依赖 qs-api；这里只做转发，保持 `qs_api::views::…` 的引用不变。

pub use qs_core::views::*;

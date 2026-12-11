//! qs-todo 数据源插件层（ADR-0021 / ADR-0023 / ADR-0026）。
//!
//! 分层边界：
//! - 本 crate 只做「manifest + adapter/command 执行 + HTTP」，**不碰数据库**、不依赖 `qs-store`/`cpui`；
//! - 每个源产出 canonical item（ADR-0011），由内核负责去重、状态映射、cursor 落库；
//! - 凭据只在调用时以内存形式注入（ADR-0012 规则 2），不落盘、不进日志；
//! - 内置插件与外部 command 插件共用 [`plugin::Manifest`] 契约：内置 adapter 提供 manifest，
//!   外部插件从 `<data>/plugins/<id>/plugin.json` 加载。
//!
//! 内置渠道：GitLab / GitHub REST；禅道 REST（任务）与禅道网页端（我的 Bug，纯 Rust 内置）；
//! AWS PIF / WPS 智能表格走本机 CLI 桥接，但可执行路径来自机器层 locator（不进项目配置）。

pub mod adapter;
pub mod adapters;
pub mod command_plugin;
pub mod config;
pub mod cursor;
pub mod error;
pub mod http;
pub mod item;
pub(crate) mod md5;
pub mod plugin;
pub mod schema;
mod ts;

pub use adapter::{
    Adapter, BUILTIN_IDS, adapter_for, builtin_adapters, builtin_catalog, kinds,
    require_credential, validate_credential_fields, validate_source_config,
};
pub use adapters::bridge::{CommandOutput, run, run_json};
pub use adapters::github::GitHubAdapter;
pub use adapters::gitlab::GitLabAdapter;
pub use adapters::pif::PifAdapter;
pub use adapters::wps::WpsAdapter;
pub use adapters::zentao::ZentaoAdapter;
pub use adapters::zentao_mybugs::ZentaoMyBugsAdapter;
pub use config::{Config, Credentials};
pub use cursor::PageCursor;
pub use error::{AdapterError, FailureKind, TestOutcome};
pub use http::{
    HttpConfig, HttpRequest, HttpResponse, ReqwestTransport, Transport, TransportError,
    TransportErrorKind,
};
pub use item::{CanonicalItem, DroppedItem, PollBatch};
pub use plugin::{
    API_VERSION, CAPABILITIES, Catalog, EXTERNAL_STATES, Locators, Manifest, Plugin,
    PluginLoadError, Transport as PluginTransport, normalize_id,
};
pub use schema::LocatorField;

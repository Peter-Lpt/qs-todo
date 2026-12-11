//! qs-todo 集成适配层（ADR-0012 / ADR-0016）：schema 驱动的 adapter。
//!
//! 分层边界：
//! - 本 crate 只做「schema + adapter + HTTP」，**不碰数据库**、不依赖 `qs-store`/`cpui`；
//! - 每个 adapter 产出 canonical item（ADR-0011），由内核负责去重、stale 判定、cursor 落库；
//! - 凭据只在调用时以内存形式注入（ADR-0012 规则 2），不落盘、不进日志。
//!
//! 已核实渠道：GitLab REST v4、禅道 REST API v1（公开文档），以及三条**本机 CLI 桥接**
//! 渠道（复用本机登录态、不新增密钥）：禅道「我的 Bug」(`zentao_bugs`)、AWS PIF (`pif`)、
//! WPS 365 多维表格 (`wps`)。push-only 能力保留在 `PollBatch::push_only` 供外部导入使用。

pub mod adapter;
pub mod adapters;
pub mod config;
pub mod cursor;
pub mod error;
pub mod http;
pub mod item;
pub mod schema;
pub mod template;
mod ts;

pub use adapter::{
    Adapter, SourceSession, adapter_for, builtin_adapters, kinds, validate_credential_fields,
    validate_source_config,
};
pub use adapters::bridge::{CommandOutput, run, run_json};
pub use adapters::gitlab::GitLabAdapter;
pub use adapters::pif::PifAdapter;
pub use adapters::wps::WpsAdapter;
pub use adapters::zentao::ZentaoAdapter;
pub use adapters::zentao_bugs::ZentaoBugsAdapter;
pub use config::{
    Config, Credentials, common_defaults, common_merge_keys, common_schema, hoist_common,
    merge_common,
};
pub use cursor::PageCursor;
pub use error::{AdapterError, FailureKind, TestOutcome};
pub use http::{
    HttpConfig, HttpRequest, HttpResponse, ReqwestTransport, Transport, TransportError,
    TransportErrorKind,
};
pub use item::{CanonicalItem, DroppedItem, PollBatch};
pub use template::{Template, templates};

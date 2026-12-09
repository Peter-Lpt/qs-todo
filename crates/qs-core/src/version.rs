//! 响应/事件版本常量（ADR-0008 I8-4）。
//!
//! 版本只随 ADR-0007 的破坏性变更改名；新增常量是加法，不是破坏。

/// 视图响应包（`/v1/views/*`、`task.list` 等读命令）。
pub const VIEW: &str = "qs.view.v1";
/// 单个事件（SSE `data:` / 事件列表元素）。
pub const EVENT: &str = "qs.event.v1";
/// 历史事件列表（`GET /v1/events` 非 SSE）。
pub const EVENTS: &str = "qs.events.v1";
/// 变异批次响应（`/v1/mutations`、`/v1/ingest`、写命令）。
pub const BATCH: &str = "qs.batch.v1";
/// canonical item（`version` 字段在 item 内）。
pub const ITEM: &str = "qs.item.v1";
/// 命令注册表（`GET /v1/commands`）。
pub const COMMANDS: &str = "qs.commands.v1";
/// 能力清单（`GET /v1/capabilities`）。
pub const CAPABILITIES: &str = "qs.capabilities.v1";
/// webhook 订阅对象。
pub const SUBSCRIPTIONS: &str = "qs.subscriptions.v1";
/// 集成测连结果（`POST /v1/sources/{id}/test`）。
pub const SOURCE_TEST: &str = "qs.source_test.v1";
/// 集成注册表（ADR-0012）。
pub const SOURCES: &str = "qs.sources.v1";
/// 错误响应包。
pub const ERROR: &str = "qs.error.v1";
/// 健康检查（`GET /v1/health`）。
pub const HEALTH: &str = "qs.health.v1";

//! v1 限制常量（`capabilities.limits`，ADR-0002 / ADR-0011）。

/// 单批次 Op 上限（超限 → `too_many_ops`）。
pub const MAX_OPS_PER_BATCH: usize = 1000;
/// ingest 单批条目上限（超限 → `batch_too_large`）。
pub const INGEST_MAX_ITEMS: usize = 500;
/// ingest 请求体上限 2 MiB。
pub const INGEST_MAX_BYTES: usize = 2 * 1024 * 1024;
/// 分页默认条数。
pub const DEFAULT_PAGE_LIMIT: u32 = 50;
/// 分页最大条数。
pub const MAX_PAGE_LIMIT: u32 = 500;
/// 执行心跳过期阈值（秒）。
pub const HEARTBEAT_STALE_SECONDS: u64 = 300;
/// create 类批次 undo 窗口（天）。
pub const UNDO_WINDOW_CREATE_DAYS: u64 = 7;
/// 其他批次 undo 窗口（天）。
pub const UNDO_WINDOW_OTHER_DAYS: u64 = 90;

/// `capabilities.limits` 的 JSON 形状。
pub fn limits_json() -> serde_json::Value {
    serde_json::json!({
        "max_ops_per_batch": MAX_OPS_PER_BATCH,
        "ingest_max_items": INGEST_MAX_ITEMS,
        "ingest_max_bytes": INGEST_MAX_BYTES,
        "default_page_limit": DEFAULT_PAGE_LIMIT,
        "max_page_limit": MAX_PAGE_LIMIT,
        "heartbeat_stale_seconds": HEARTBEAT_STALE_SECONDS,
        "undo_window_create_days": UNDO_WINDOW_CREATE_DAYS,
        "undo_window_other_days": UNDO_WINDOW_OTHER_DAYS
    })
}

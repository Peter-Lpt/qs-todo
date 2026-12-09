//! 响应包模型（ADR-0008）：视图、批次、错误信封。
//!
//! 字段名与 `contracts/v1/*.json` 一致；`version` 取 `qs_core::version` 常量。

use qs_core::version;
use qs_core::{ErrorCode, QsError};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// 分页信息。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Page {
    /// 下一页游标；`null` = 已到末页。
    pub next_cursor: Option<String>,
    /// 过滤后的总条数。
    pub total: u64,
}

/// 视图响应包（`GET /v1/views/*`）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ViewResponse {
    /// 恒为 `qs.view.v1`。
    pub version: String,
    /// 视图名（如 `today` / `task/{id}`）。
    pub view: String,
    /// 数据截止时间（RFC3339 UTC 毫秒）。
    pub as_of: String,
    /// 该视图的数据版本号。
    pub rev: u64,
    /// 投影后的条目（字段已按 `fields` 收窄）。
    pub items: Vec<Value>,
    /// 分页。
    pub page: Page,
    /// 视图统计（形状由视图定义，缺省 `{}`）。
    pub stats: Value,
}

impl ViewResponse {
    /// 构造带正确 version 的视图响应。
    pub fn new(
        view: impl Into<String>,
        as_of: impl Into<String>,
        rev: u64,
        items: Vec<Value>,
        page: Page,
        stats: Value,
    ) -> Self {
        Self {
            version: version::VIEW.to_owned(),
            view: view.into(),
            as_of: as_of.into(),
            rev,
            items,
            page,
            stats,
        }
    }
}

/// 变异批次响应包（`/v1/mutations`、`/v1/ingest`、写命令）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BatchResponse {
    /// 恒为 `qs.batch.v1`。
    pub version: String,
    /// 批次 ID（UUIDv7）。
    pub mutation_id: String,
    /// 批次产生的 changes（每项带全局 `seq`）。
    pub changes: Vec<Value>,
    /// undo 提示（`mutation_id` / `kind` / `undoable_until`）。
    pub undo_hint: Value,
}

impl BatchResponse {
    /// 构造带正确 version 的批次响应。
    pub fn new(mutation_id: impl Into<String>, changes: Vec<Value>, undo_hint: Value) -> Self {
        Self {
            version: version::BATCH.to_owned(),
            mutation_id: mutation_id.into(),
            changes,
            undo_hint,
        }
    }
}

/// 错误体。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ErrorBody {
    /// 契约错误码。
    pub code: ErrorCode,
    /// 人读信息。
    pub message: String,
    /// 机器可读细节。
    pub details: Value,
}

/// 错误响应包。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ErrorResponse {
    /// 恒为 `qs.error.v1`。
    pub version: String,
    /// 错误体。
    pub error: ErrorBody,
}

impl From<QsError> for ErrorResponse {
    fn from(err: QsError) -> Self {
        Self {
            version: version::ERROR.to_owned(),
            error: ErrorBody {
                code: err.code,
                message: err.message,
                details: err.details,
            },
        }
    }
}

/// 错误码 → HTTP 状态码（与 fixture 的 `status` 一致；ADR-0007）。
pub fn http_status(code: ErrorCode) -> u16 {
    match code {
        ErrorCode::Unauthorized => 401,
        ErrorCode::Forbidden => 403,
        ErrorCode::NotFound | ErrorCode::ViewNotFound | ErrorCode::CommandNotFound => 404,
        ErrorCode::IdempotencyConflict
        | ErrorCode::AlreadyUndone
        | ErrorCode::UndoExpired
        | ErrorCode::UndoConflict
        | ErrorCode::DuplicateEntityOp => 409,
        ErrorCode::BatchTooLarge => 413,
        ErrorCode::NotImplemented => 501,
        ErrorCode::InternalError => 500,
        _ => 400,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn view_envelope_uses_contract_version() {
        let resp = ViewResponse::new(
            "tasks",
            "2026-12-08T09:00:00.000Z",
            3,
            vec![],
            Page {
                next_cursor: None,
                total: 0,
            },
            Value::Object(Default::default()),
        );
        assert_eq!(resp.version, version::VIEW);
    }

    #[test]
    fn error_response_maps_code_and_status() {
        let err = QsError::with_details(
            ErrorCode::ViewNotFound,
            "unknown view: nope",
            serde_json::json!({ "view": "nope" }),
        );
        let status = http_status(err.code);
        assert_eq!(status, 404);
        let resp = ErrorResponse::from(err);
        assert_eq!(resp.version, version::ERROR);
        assert_eq!(resp.error.code, ErrorCode::ViewNotFound);
    }
}

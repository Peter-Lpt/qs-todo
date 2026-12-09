//! 契约错误码与错误对象（ADR-0007）。
//!
//! 码清单必须与 `contracts/v1/capabilities.json` 的 `error_codes` 逐一对应；
//! 新增码 = 加法（只用于新失败条件），改同义码 = 破坏（升 `/v2`）。

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// 契约错误码。序列化为 `snake_case`（`error.code` 的取值）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    InvalidArgument,
    /// 集成配置与 `config_schema` 不符（ADR-0012 N5）。
    InvalidConfig,
    InvalidFilter,
    InvalidField,
    /// `ext` 非法 JSON / 非 object（ADR-0008 I8-2）。
    InvalidExt,
    UnsupportedFormat,
    NotFound,
    ViewNotFound,
    CommandNotFound,
    InvalidEvent,
    UnknownOp,
    DuplicateEntityOp,
    MissingMutationId,
    IdempotencyConflict,
    AlreadyUndone,
    UndoExpired,
    UndoConflict,
    SourceNotConfigured,
    BatchTooLarge,
    TooManyOps,
    Unauthorized,
    Forbidden,
    NotImplemented,
    InternalError,
}

impl ErrorCode {
    /// 全部错误码（顺序即 `capabilities.error_codes` 输出顺序）。
    pub const ALL: &'static [ErrorCode] = &[
        Self::InvalidArgument,
        Self::InvalidConfig,
        Self::InvalidFilter,
        Self::InvalidField,
        Self::InvalidExt,
        Self::UnsupportedFormat,
        Self::NotFound,
        Self::ViewNotFound,
        Self::CommandNotFound,
        Self::InvalidEvent,
        Self::UnknownOp,
        Self::DuplicateEntityOp,
        Self::MissingMutationId,
        Self::IdempotencyConflict,
        Self::AlreadyUndone,
        Self::UndoExpired,
        Self::UndoConflict,
        Self::SourceNotConfigured,
        Self::BatchTooLarge,
        Self::TooManyOps,
        Self::Unauthorized,
        Self::Forbidden,
        Self::NotImplemented,
        Self::InternalError,
    ];

    /// 稳定字符串（与 serde 输出一致，供 fixture 对拍用）。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::InvalidArgument => "invalid_argument",
            Self::InvalidConfig => "invalid_config",
            Self::InvalidFilter => "invalid_filter",
            Self::InvalidField => "invalid_field",
            Self::InvalidExt => "invalid_ext",
            Self::UnsupportedFormat => "unsupported_format",
            Self::NotFound => "not_found",
            Self::ViewNotFound => "view_not_found",
            Self::CommandNotFound => "command_not_found",
            Self::InvalidEvent => "invalid_event",
            Self::UnknownOp => "unknown_op",
            Self::DuplicateEntityOp => "duplicate_entity_op",
            Self::MissingMutationId => "missing_mutation_id",
            Self::IdempotencyConflict => "idempotency_conflict",
            Self::AlreadyUndone => "already_undone",
            Self::UndoExpired => "undo_expired",
            Self::UndoConflict => "undo_conflict",
            Self::SourceNotConfigured => "source_not_configured",
            Self::BatchTooLarge => "batch_too_large",
            Self::TooManyOps => "too_many_ops",
            Self::Unauthorized => "unauthorized",
            Self::Forbidden => "forbidden",
            Self::NotImplemented => "not_implemented",
            Self::InternalError => "internal_error",
        }
    }
}

/// 契约错误：`code` + 人读 `message` + 机器可读 `details`。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, thiserror::Error)]
#[error("{code:?}: {message}")]
pub struct QsError {
    /// 用户可见错误。
    pub code: ErrorCode,
    /// 人读信息（英文短句，不含内部路径/密钥）。
    pub message: String,
    /// 机器可读细节（字段名、非法值等）。
    pub details: Value,
}

impl QsError {
    /// 构造：`details` 默认 `{}`。
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            details: Value::Object(serde_json::Map::new()),
        }
    }

    /// 带 `details` 构造。
    pub fn with_details(code: ErrorCode, message: impl Into<String>, details: Value) -> Self {
        Self {
            code,
            message: message.into(),
            details,
        }
    }
}

/// 内核统一结果别名。
pub type Result<T> = std::result::Result<T, QsError>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn code_serde_matches_as_str() {
        for code in [
            ErrorCode::InvalidArgument,
            ErrorCode::ViewNotFound,
            ErrorCode::IdempotencyConflict,
            ErrorCode::InvalidExt,
            ErrorCode::BatchTooLarge,
            ErrorCode::InternalError,
        ] {
            let json = serde_json::to_string(&code).expect("serialize");
            assert_eq!(json, format!("\"{}\"", code.as_str()));
        }
    }
}

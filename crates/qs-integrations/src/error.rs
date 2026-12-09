//! 适配器失败态与测连结果（ADR-0012 规则 3：退出码 0/1/2/3 的统一映射）。
//!
//! 失败态只有四类，内核据此决定重试、停轮询还是提示重登；adapter 不抛裸错误。

use std::fmt;

use serde_json::{Value, json};

/// 适配器失败态。与 ADR-0011「适配器协议」退出码一一对应：
/// `0=成功 / 1=可重试 / 2=配置错 / 3=需重新登录`，另加保留的 `not_implemented`
/// （无公开接口的渠道用；内核 poller 仍按该态映射错误码，故保留 variant）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureKind {
    /// 可重试：网络失败、超时、429、5xx。内核按指数退避重试。
    Retryable,
    /// 配置错：base_url 非法、缺必填字段、字段类型不符。源置 `config_error` 并停轮询。
    Config,
    /// 需重新登录/换 token。源置 `needs_auth`，提示用户重新授权。
    NeedsAuth,
    /// 无公开接口（push-only）：不联网、不猜、不假装成功；保留给未来的渠道。
    NotImplemented,
}

impl FailureKind {
    /// 落库/响应里的状态字符串（ADR-0012 `sources.status.state` 口径）。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Retryable => "error",
            Self::Config => "config_error",
            Self::NeedsAuth => "needs_auth",
            Self::NotImplemented => "not_implemented",
        }
    }

    /// 测连响应里的错误码（比状态更细：可重试也归 `retryable`）。
    pub fn error_code(self) -> &'static str {
        match self {
            Self::Retryable => "retryable",
            Self::Config => "config_error",
            Self::NeedsAuth => "needs_auth",
            Self::NotImplemented => "not_implemented",
        }
    }

    /// ADR-0011 适配器退出码（供外部进程包装器对齐）。
    pub fn exit_code(self) -> i32 {
        match self {
            Self::Retryable => 1,
            Self::Config => 2,
            Self::NeedsAuth => 3,
            // 退出码 3 之外没有「未实现」语义：按配置错处理，避免被当成可重试空转。
            Self::NotImplemented => 2,
        }
    }
}

/// 适配器错误：失败态 + 人类可读信息（不得含凭据明文）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdapterError {
    /// 失败态。
    pub kind: FailureKind,
    /// 说明（允许含 URL/状态码，不允许含 token/cookie/sid）。
    pub message: String,
}

impl AdapterError {
    /// 可重试失败。
    pub fn retryable(message: impl Into<String>) -> Self {
        Self {
            kind: FailureKind::Retryable,
            message: message.into(),
        }
    }

    /// 配置错。
    pub fn config(message: impl Into<String>) -> Self {
        Self {
            kind: FailureKind::Config,
            message: message.into(),
        }
    }

    /// 需重新登录。
    pub fn needs_auth(message: impl Into<String>) -> Self {
        Self {
            kind: FailureKind::NeedsAuth,
            message: message.into(),
        }
    }
}

impl fmt::Display for AdapterError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.kind.as_str(), self.message)
    }
}

impl std::error::Error for AdapterError {}

/// 测连结果（ADR-0012 规则 3；形状与 `POST /v1/sources/{id}/test` 对齐）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TestOutcome {
    /// `None` = 成功；`Some(kind)` = 失败态。
    pub kind: Option<FailureKind>,
    /// 端到端耗时（毫秒），已在 adapter 内部测量。
    pub latency_ms: u64,
    /// 成功时的账号/实例信息，或失败说明。
    pub detail: String,
}

impl TestOutcome {
    /// 成功结果。
    pub fn ok(latency_ms: u64, detail: impl Into<String>) -> Self {
        Self {
            kind: None,
            latency_ms,
            detail: detail.into(),
        }
    }

    /// 失败结果。
    pub fn failed(latency_ms: u64, error: AdapterError) -> Self {
        Self {
            kind: Some(error.kind),
            latency_ms,
            detail: error.message,
        }
    }

    /// 是否成功。
    pub fn is_ok(&self) -> bool {
        self.kind.is_none()
    }

    /// 响应体（`qs.source_test.v1`；`error` 为空表示成功）。
    ///
    /// 形状：`{version, ok, latency_ms, state, message, error?}`。
    /// `state` 用 ADR-0012 的状态字符串，`error.code` 用更细的错误码。
    pub fn to_json(&self) -> Value {
        let state = self.kind.map_or("ok", FailureKind::as_str);
        let error = self.kind.map(|kind| {
            json!({
                "code": kind.error_code(),
                "message": self.detail,
            })
        });
        json!({
            "version": "qs.source_test.v1",
            "ok": self.is_ok(),
            "latency_ms": self.latency_ms,
            "state": state,
            "message": self.detail,
            "error": error,
        })
    }
}

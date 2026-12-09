//! 输出格式（ADR-0004）：同一视图投影编码为 json / md / text。
//!
//! 三种格式必须共享同一字段集合（由测试断言）；本层只解析与枚举，渲染在 `qs-api::render`。

use qs_core::{ErrorCode, QsError};

/// 视图/命令输出格式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Format {
    /// JSON（默认）。
    #[default]
    Json,
    /// Markdown 表格。
    Md,
    /// 制表符分隔纯文本。
    Text,
}

impl Format {
    /// 稳定字符串（capabilities 的 `formats`）。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Json => "json",
            Self::Md => "md",
            Self::Text => "text",
        }
    }
}

impl std::str::FromStr for Format {
    type Err = QsError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "json" => Ok(Self::Json),
            "md" => Ok(Self::Md),
            "text" => Ok(Self::Text),
            other => Err(QsError::with_details(
                ErrorCode::UnsupportedFormat,
                "supported formats: json, md, text",
                serde_json::json!({ "format": other }),
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_known_formats() {
        assert_eq!("json".parse::<Format>().expect("json"), Format::Json);
        assert_eq!("md".parse::<Format>().expect("md"), Format::Md);
        assert_eq!("text".parse::<Format>().expect("text"), Format::Text);
    }

    #[test]
    fn rejects_unknown_format_with_contract_code() {
        let err = "yaml".parse::<Format>().expect_err("yaml must fail");
        assert_eq!(err.code, ErrorCode::UnsupportedFormat);
        assert_eq!(err.details["format"], "yaml");
    }
}

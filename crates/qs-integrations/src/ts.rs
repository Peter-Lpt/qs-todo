//! 时间口径（ADR-0001）：对外统一 RFC3339、UTC、3 位毫秒、`Z` 结尾。
//!
//! adapter 只做「解析上游时间 → 规范化 → 比较」，不做时区展示（展示层负责）。

use time::format_description::well_known::Rfc3339;
use time::{OffsetDateTime, UtcOffset};

/// 格式化为契约时间串。
pub fn format_ts(dt: OffsetDateTime) -> String {
    let dt = dt.to_offset(UtcOffset::UTC);
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}Z",
        dt.year(),
        u8::from(dt.month()),
        dt.day(),
        dt.hour(),
        dt.minute(),
        dt.second(),
        dt.millisecond()
    )
}

/// 当前 UTC 时间串（canonical item 的 `received_at`）。
pub fn now_ts() -> String {
    format_ts(OffsetDateTime::now_utc())
}

/// 把上游时间规范化为契约时间串；解析失败返回 `None`（不猜、不补时间）。
///
/// 上游格式差异真实存在：GitLab `2016-01-04T15:31:51.081Z`（毫秒）、
/// 禅道 `2021-11-29T02:33:47Z`（秒）。规范化后才能用字符串比较先后。
pub fn normalize_ts(raw: &str) -> Option<String> {
    let dt = OffsetDateTime::parse(raw, &Rfc3339).ok()?;
    Some(format_ts(dt))
}

/// 取两个时间串的较晚者（先规范化，所以字符串比较安全）；都非法则 `None`。
pub fn max_ts(a: Option<&str>, b: Option<&str>) -> Option<String> {
    let a = a.and_then(normalize_ts);
    let b = b.and_then(normalize_ts);
    match (a, b) {
        (Some(a), Some(b)) => Some(if a >= b { a } else { b }),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_second_and_millisecond_precision() {
        assert_eq!(
            normalize_ts("2021-11-29T02:33:47Z").as_deref(),
            Some("2021-11-29T02:33:47.000Z")
        );
        assert_eq!(
            normalize_ts("2016-01-04T15:31:51.081Z").as_deref(),
            Some("2016-01-04T15:31:51.081Z")
        );
        assert_eq!(
            normalize_ts("2016-01-04T23:31:51+08:00").as_deref(),
            Some("2016-01-04T15:31:51.000Z")
        );
    }

    #[test]
    fn rejects_date_only_and_garbage() {
        assert_eq!(normalize_ts("2016-07-22"), None);
        assert_eq!(normalize_ts(""), None);
        assert_eq!(normalize_ts("0000-00-00"), None);
    }

    #[test]
    fn max_ts_uses_parsed_order_not_lexicographic() {
        // 字典序会错：'Z' > '.'，但 47.500 更晚。
        let max = max_ts(
            Some("2021-11-29T02:33:47Z"),
            Some("2021-11-29T02:33:47.500Z"),
        );
        assert_eq!(max.as_deref(), Some("2021-11-29T02:33:47.500Z"));
    }
}

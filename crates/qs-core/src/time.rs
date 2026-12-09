//! 时间口径（ADR-0001 / ADR-0013）：存 UTC，展示本地（v1：`Asia/Shanghai` 由展示层负责）。
//!
//! 对外时间串统一 RFC3339 固定 3 位毫秒：`2026-12-08T09:00:00.000Z`。

use time::format_description::well_known::Rfc3339;
use time::{OffsetDateTime, UtcOffset};

/// 当前 UTC 时间。
pub fn now() -> OffsetDateTime {
    OffsetDateTime::now_utc()
}

/// 格式化为契约时间串（UTC、毫秒、`Z` 结尾）。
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

/// 当前时间串。
pub fn now_ts() -> String {
    format_ts(now())
}

/// 解析契约时间串（RFC3339；兼容带毫秒/不带毫秒）。
pub fn parse_ts(s: &str) -> Result<OffsetDateTime, time::error::Parse> {
    OffsetDateTime::parse(s, &Rfc3339)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_utc_millis() {
        let ts = parse_ts("2026-12-08T09:00:00.123Z").expect("parse");
        assert_eq!(format_ts(ts), "2026-12-08T09:00:00.123Z");
    }

    #[test]
    fn formats_non_utc_to_utc() {
        let ts = parse_ts("2026-12-08T17:00:00+08:00").expect("parse");
        assert_eq!(format_ts(ts), "2026-12-08T09:00:00.000Z");
    }

    #[test]
    fn now_roundtrips() {
        let s = now_ts();
        parse_ts(&s).expect("now_ts must parse");
    }
}

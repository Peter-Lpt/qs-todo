//! 适配器游标（ADR-0011：cursor 对内核不透明，存 `local.db.cursors`）。
//!
//! 语义：一轮「sweep」按页拉完当前水位之后的数据；逐页时 `page` 前进，
//! **只有整轮结束才把 `watermark` 推到本轮见过的最大源时间**（单调、不回退）。
//! 崩溃窗口由内核按 `(source, external_id)` 去重 + 批次幂等兜底，因此条目不丢。

use serde::{Deserialize, Serialize};

use crate::ts::{max_ts, normalize_ts};

/// cursor 结构版本；不兼容的旧串按「从头一轮」处理（数据不丢，只是多拉一次）。
const CURSOR_VERSION: u32 = 1;

/// 分页 + 时间水位的 cursor。
///
/// `watermark`：已确认完成的源时间下界（下一轮从这之后拉）；
/// `page`：当前 sweep 内页号（1 起）；
/// `sweep_max`：当前 sweep 内见过但尚未确认完成的最大源时间。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PageCursor {
    /// 结构版本。
    #[serde(default = "default_version")]
    pub v: u32,
    /// 已完成 sweep 的时间水位（RFC3339，UTC 毫秒）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub watermark: Option<String>,
    /// 当前页号（1 起）。
    #[serde(default = "default_page")]
    pub page: u32,
    /// 本轮已见但未提交的最大源时间。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sweep_max: Option<String>,
}

fn default_version() -> u32 {
    CURSOR_VERSION
}

fn default_page() -> u32 {
    1
}

impl Default for PageCursor {
    fn default() -> Self {
        Self::start()
    }
}

impl PageCursor {
    /// 首轮：无水位、第 1 页。
    pub fn start() -> Self {
        Self {
            v: CURSOR_VERSION,
            watermark: None,
            page: 1,
            sweep_max: None,
        }
    }

    /// 解析 cursor；`None`/空串/坏 JSON/版本不符一律当作首轮（不报错，不回退数据）。
    pub fn decode(raw: Option<&str>) -> Self {
        let Some(raw) = raw.map(str::trim).filter(|raw| !raw.is_empty()) else {
            return Self::start();
        };
        let Ok(cursor) = serde_json::from_str::<Self>(raw) else {
            return Self::start();
        };
        if cursor.v != CURSOR_VERSION || cursor.page == 0 {
            return Self::start();
        }
        cursor
    }

    /// 编码为 opaque 字符串（存 `local.db.cursors`，内核不解析）。
    pub fn encode(&self) -> String {
        serde_json::to_string(self).unwrap_or_else(|_| r#"{"v":1,"page":1}"#.to_owned())
    }

    /// 推进一页。
    ///
    /// `has_more`：本页之后是否还有下一页；
    /// `seen`：本页见到的源更新时间（原始串即可，内部规范化）。
    pub fn advance(&mut self, has_more: bool, seen: &[String]) {
        let seen_max = seen.iter().filter_map(|raw| normalize_ts(raw)).max();
        self.sweep_max = max_ts(self.sweep_max.as_deref(), seen_max.as_deref());
        if has_more {
            self.page = self.page.saturating_add(1);
        } else {
            // 整轮结束才提交水位：中途崩溃只会重拉，不会漏数据。
            self.watermark = max_ts(self.watermark.as_deref(), self.sweep_max.as_deref());
            self.page = 1;
            self.sweep_max = None;
        }
    }

    /// 当前水位（`None` = 从最早开始）。
    pub fn watermark(&self) -> Option<&str> {
        self.watermark.as_deref()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_missing_or_broken_cursor_as_start() {
        for raw in [
            None,
            Some(""),
            Some("not-json"),
            Some(r#"{"v":9,"page":3}"#),
        ] {
            let cursor = PageCursor::decode(raw);
            assert_eq!(cursor.page, 1);
            assert_eq!(cursor.watermark, None);
        }
    }

    #[test]
    fn roundtrips() {
        let mut cursor = PageCursor::start();
        cursor.advance(false, &["2026-12-08T09:00:00Z".to_owned()]);
        let decoded = PageCursor::decode(Some(&cursor.encode()));
        assert_eq!(decoded, cursor);
    }

    #[test]
    fn watermark_advances_only_when_sweep_finishes() {
        let mut cursor = PageCursor::start();
        cursor.advance(true, &["2026-12-08T09:00:00.000Z".to_owned()]);
        assert_eq!(cursor.page, 2);
        assert_eq!(cursor.watermark, None, "逐页时不提交水位");
        assert_eq!(
            cursor.sweep_max.as_deref(),
            Some("2026-12-08T09:00:00.000Z")
        );

        cursor.advance(false, &["2026-12-08T09:05:00.000Z".to_owned()]);
        assert_eq!(cursor.page, 1);
        assert_eq!(
            cursor.watermark.as_deref(),
            Some("2026-12-08T09:05:00.000Z")
        );
        assert_eq!(cursor.sweep_max, None);
    }

    #[test]
    fn watermark_never_regresses() {
        let mut cursor = PageCursor::start();
        cursor.advance(false, &["2026-12-08T09:10:00.000Z".to_owned()]);
        cursor.advance(false, &["2026-12-08T09:00:00.000Z".to_owned()]);
        assert_eq!(
            cursor.watermark.as_deref(),
            Some("2026-12-08T09:10:00.000Z")
        );
    }

    #[test]
    fn ignores_unparseable_timestamps() {
        let mut cursor = PageCursor::start();
        cursor.advance(false, &["2016-07-22".to_owned(), String::new()]);
        assert_eq!(cursor.watermark, None);
    }
}

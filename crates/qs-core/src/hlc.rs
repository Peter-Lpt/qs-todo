//! 混合逻辑时钟（ADR-0001 / I1）：`<physical_ms>-<logical>-<device_id>`。
//!
//! v1 不同步，但 `changes.hlc` 从第一天写入，避免将来全表迁移。
//! 单机内由 `physical_ms` + `logical` 保证单调；跨设备按本结构字典序全序。

use std::fmt;
use std::str::FromStr;

/// 混合逻辑时钟。字段顺序即比较顺序（physical → logical → device）。
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Hlc {
    /// Unix 毫秒（物理部分）。
    pub physical_ms: i64,
    /// 同一毫秒内的逻辑计数。
    pub logical: u32,
    /// 设备 id（`local.db.meta.device_id`，UUID 字符串）。
    pub device_id: String,
}

impl Hlc {
    /// 直接构造。
    pub fn new(physical_ms: i64, logical: u32, device_id: impl Into<String>) -> Self {
        Self {
            physical_ms,
            logical,
            device_id: device_id.into(),
        }
    }

    /// 当前时刻的新时钟（物理毫秒取自系统时钟）。
    pub fn now(device_id: impl Into<String>) -> Self {
        Self::new(
            time::OffsetDateTime::now_utc().unix_timestamp_nanos() as i64 / 1_000_000,
            0,
            device_id,
        )
    }

    /// 同一物理毫秒内的下一个逻辑值（保证严格递增）。
    pub fn tick(&self) -> Self {
        Self::new(self.physical_ms, self.logical + 1, self.device_id.clone())
    }
}

impl fmt::Display for Hlc {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}-{}-{}",
            self.physical_ms, self.logical, self.device_id
        )
    }
}

impl FromStr for Hlc {
    type Err = ParseHlcError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let mut parts = s.splitn(3, '-');
        let physical_ms = parts
            .next()
            .and_then(|v| v.parse().ok())
            .ok_or(ParseHlcError)?;
        let logical = parts
            .next()
            .and_then(|v| v.parse().ok())
            .ok_or(ParseHlcError)?;
        let device_id = parts.next().ok_or(ParseHlcError)?.to_owned();
        if device_id.is_empty() {
            return Err(ParseHlcError);
        }
        Ok(Self::new(physical_ms, logical, device_id))
    }
}

/// `hlc` 文本格式错误。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParseHlcError;

impl fmt::Display for ParseHlcError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("invalid hlc: expected <physical_ms>-<logical>-<device_id>")
    }
}

impl std::error::Error for ParseHlcError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_and_parses_roundtrip() {
        let hlc = Hlc::new(1_766_000_000_000, 3, "dev-1");
        let text = hlc.to_string();
        assert_eq!(text, "1766000000000-3-dev-1");
        assert_eq!(text.parse::<Hlc>().expect("parse"), hlc);
    }

    #[test]
    fn orders_by_physical_then_logical() {
        let a = Hlc::new(100, 1, "d");
        let b = Hlc::new(100, 2, "d");
        let c = Hlc::new(101, 0, "d");
        assert!(a < b && b < c);
        assert_eq!(b.tick(), Hlc::new(100, 3, "d"));
    }

    #[test]
    fn rejects_garbage() {
        assert!("nope".parse::<Hlc>().is_err());
        assert!("1-2-".parse::<Hlc>().is_err());
    }
}

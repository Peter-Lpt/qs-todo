//! 主键与实体 ID（ADR-0001）：UUIDv7，可排序、无中心分配。

use uuid::Uuid;

/// 新实体 / 批次 / 订阅 ID。UUIDv7（时间有序）。
pub fn new_id() -> Uuid {
    Uuid::now_v7()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_are_v7_and_monotonic() {
        let a = new_id();
        let b = new_id();
        assert_eq!(a.get_version_num(), 7);
        assert!(a < b, "UUIDv7 时间有序：{a} 应小于 {b}");
    }
}

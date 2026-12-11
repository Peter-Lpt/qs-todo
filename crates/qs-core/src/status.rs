//! 状态机与稳定哈希（ADR-0022）。
//!
//! 两条状态轴必须分开，避免「源侧状态」和「本地收件箱状态」互相覆盖：
//! - 本地 `items.status`：`new|read|triaged`（写者只有 triage/标记已读）；
//! - 外部 `items.external_state`：`open|closed|cancelled|other`（写者只有 poll/ingest）。

/// 本地收件箱状态。
pub const LOCAL_STATES: [&str; 3] = ["new", "read", "triaged"];
/// 外部 canonical 状态（封闭枚举，扩枚举要写 ADR）。
pub const EXTERNAL_STATES: [&str; 4] = ["open", "closed", "cancelled", "other"];
/// 对账策略（per source）。
pub const RECONCILE_MODES: [&str; 3] = ["suggest", "complete", "ignore"];
/// 对账守护（per source，v1 只实现 user_modified）。
pub const RECONCILE_GUARDS: [&str; 1] = ["user_modified"];

/// 本地状态是否合法。
pub fn valid_local_state(state: &str) -> bool {
    LOCAL_STATES.contains(&state)
}

/// 外部状态是否合法。
pub fn valid_external_state(state: &str) -> bool {
    EXTERNAL_STATES.contains(&state)
}

/// 外部状态是否视为「已闭环」（可触发对账）。
pub fn is_closed(external_state: &str) -> bool {
    matches!(external_state, "closed" | "cancelled")
}

/// FNV-1a 64 位稳定哈希（hex）：内容指纹/幂等键用，不用于安全场景。
///
/// 自己实现而不用 std `DefaultHasher`：后者跨版本不保证稳定，落库的指纹必须稳定。
pub fn stable_hash(input: &str) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in input.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{hash:016x}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hash_is_stable_and_hex() {
        assert_eq!(stable_hash(""), "cbf29ce484222325");
        assert_eq!(stable_hash("abc"), "e71fa2190541574b");
        assert_eq!(stable_hash("abc"), stable_hash("abc"));
        assert_ne!(stable_hash("abc"), stable_hash("abd"));
    }

    #[test]
    fn state_predicates() {
        assert!(valid_local_state("new"));
        assert!(!valid_local_state("open"));
        assert!(valid_external_state("closed"));
        assert!(is_closed("cancelled"));
        assert!(!is_closed("open"));
        assert!(!is_closed("other"));
    }
}

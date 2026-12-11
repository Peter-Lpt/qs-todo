//! 事件名注册表（ADR-0003）：事件只从 changes 派生，名字与 Op 机械对应。
//!
//! 与 `contracts/v1/capabilities.json` 的 `events` 双向一致（契约测试断言）。
//! `summary.generated` 属 v1.1，不进 v1 注册表。

/// v1 事件名全集（顺序即 capabilities 输出顺序）。
pub const EVENTS: &[&str] = &[
    "task.created",
    "task.updated",
    "task.completed",
    "task.reopened",
    // 任务组（ADR-0019）：合成 / 解散。
    "task.bundled",
    "task.unbundled",
    "task.deleted",
    "task.restored",
    // 回收站彻底删除（ADR-0018）：30 天后自动清，也可手动清。
    "task.purged",
    "task.noted",
    "item.created",
    "item.updated",
    "item.deleted",
    "group.created",
    "group.renamed",
    "group.archived",
    "dimension.set",
    "execution.started",
    "execution.finished",
    "execution.lost",
    // 触发链 v1（ADR-0015）。
    "triage.recorded",
    "dispatch.created",
    "trigger.created",
    "trigger.updated",
    "trigger.deleted",
    "trigger.fired",
    "hook.finished",
];

/// 是否已注册的事件名（订阅校验用）。
pub fn is_known_event(name: &str) -> bool {
    EVENTS.contains(&name)
}

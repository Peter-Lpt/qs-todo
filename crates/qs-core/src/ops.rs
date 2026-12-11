//! 批次 `Op` 注册表（ADR-0002）：v1 只认这些 op 名；未知 op 整批拒绝。
//!
//! 与 `contracts/v1/capabilities.json` 的 `ops` 双向一致（契约测试断言）。

/// v1 Op 名全集（顺序即 capabilities 输出顺序）。
pub const OPS: &[&str] = &[
    "task.create",
    "task.update",
    // task-11：批量手动排序（一个批次一条 mutation，每行一条 change）。
    "task.reorder",
    "task.bundle",
    "task.unbundle",
    "task.complete",
    "task.reopen",
    "task.delete",
    "task.restore",
    // 回收站：彻底删除已软删的任务（ADR-0018）。
    "task.purge",
    "task.note",
    "group.create",
    "group.rename",
    "group.archive",
    "dimension.set",
    "item.upsert",
    "triage",
    "dispatch",
    "execution.attach",
    "execution.heartbeat",
    "execution.finish",
    "execution.lost",
    // 触发链 v1（ADR-0015）：分诊 / dispatch / 触发器 / hook 回调。
    "trigger.create",
    "trigger.update",
    "trigger.delete",
    "trigger.fire",
    "hook.finish",
];

/// 是否已注册的 op 名。
pub fn is_known_op(name: &str) -> bool {
    OPS.contains(&name)
}

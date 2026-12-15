//! 视图注册表（ADR-0004）：视图名、字段白名单、默认字段、过滤字段、统计形状。
//!
//! v1 实现：`today` / `tasks` / `task/{id}` / `inbox` / `executions` / `sources`；
//! 触发链 v1 追加 `triggers` / `logs` / `dispatches` / `triage`（ADR-0015）；
//! v1.1 注册 `summary-stats`（日报 = `summary-stats?format=md`，渲染器不重复算数）。

use serde_json::{Map, Value};

/// 一个视图的契约横切面。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ViewSpec {
    /// 视图名（`task/{id}` 为单实体视图模板）。
    pub name: &'static str,
    /// 默认可返回字段（顺序即 md/text 列顺序）。
    pub default_fields: &'static [&'static str],
    /// 允许被 `fields` 收窄的全部字段。
    pub fields: &'static [&'static str],
    /// 允许出现在 `filter.<field>` 的字段。
    pub filters: &'static [&'static str],
    /// `stats` 允许包含的键（空 = `{}`）。
    pub stats: &'static [&'static str],
}

const TASK_FIELDS: &[&str] = &[
    "id",
    "rev",
    "title",
    "status",
    "priority",
    "due_at",
    "group_id",
    "updated_at",
    "executing",
    "completed_at",
    "done_source",
    // 触发链 v1（ADR-0015）：任务生命周期的权威状态与完成来源时间。
    "state",
    "done_at",
    "hook_done_at",
    // 任务来源与展示字段（GUI 任务行 / 分诊转待办回写）：默认字段集不变，需显式 `fields` 请求。
    "tags",
    "source_id",
    "external_id",
    "url",
    // 详情面板与手动排序（task-11）：描述列 + 手动排序位次；默认字段集仍不变。
    "description",
    "sort",
    // 扩展位（ADR-0008）：来源元数据（如禅道 bug 的 openedDate），需显式 `fields` 请求。
    "ext",
    // 回收站（ADR-0018）：软删时间；只在 trash 视图里有值。
    "deleted_at",
    "bundle_id",
];

const TASK_DEFAULT: &[&str] = &[
    "id",
    "rev",
    "title",
    "status",
    "priority",
    "due_at",
    "group_id",
    "updated_at",
    "executing",
];

/// 日报统计字段（一行 = 一天；窗口默认 7 天）。
const SUMMARY_FIELDS: &[&str] = &["date", "created", "done", "reopened", "deleted"];

/// v1 视图注册表（顺序即 `capabilities.views` 输出顺序）。
pub const VIEWS: &[ViewSpec] = &[
    ViewSpec {
        name: "today",
        default_fields: TASK_DEFAULT,
        fields: TASK_FIELDS,
        filters: &[
            "status",
            "priority",
            "due_at",
            "group_id",
            "done_source",
            "state",
            // tags 过滤为 JSON 数组包含语义（filter.tags=work[,urgent]）。
            "tags",
        ],
        stats: &["todo", "done", "overdue"],
    },
    ViewSpec {
        name: "tasks",
        default_fields: TASK_DEFAULT,
        fields: TASK_FIELDS,
        filters: &[
            "status",
            "priority",
            "due_at",
            "group_id",
            "done_source",
            "state",
            // tags 过滤为 JSON 数组包含语义（filter.tags=work[,urgent]）。
            "tags",
        ],
        stats: &["todo", "done"],
    },
    ViewSpec {
        name: "trash",
        default_fields: &["id", "title", "deleted_at", "status", "tags"],
        fields: TASK_FIELDS,
        filters: &["status", "priority", "group_id", "tags"],
        stats: &[],
    },
    ViewSpec {
        name: "task/{id}",
        default_fields: TASK_DEFAULT,
        fields: TASK_FIELDS,
        filters: &[],
        stats: &[],
    },
    ViewSpec {
        name: "inbox",
        default_fields: &[
            "id",
            "rev",
            "source",
            "external_id",
            "kind",
            "title",
            "summary",
            "url",
            "status",
            "priority",
            "received_at",
            "group_hint",
        ],
        fields: &[
            "id",
            "rev",
            "source",
            "external_id",
            "kind",
            "title",
            "summary",
            "url",
            "status",
            "priority",
            "due_at",
            "actor",
            "tags",
            "received_at",
            "source_updated_at",
            "group_hint",
            // 扩展位（ADR-0008）：来源原始元数据，转待办时原样带到任务行。
            "ext",
            // 历史模式（`history=1`）：最新一条未删除分诊记录的结果/去向/处理时间。
            // 默认 `inbox` 不回这些字段（`triaged` 为 false、`triage_*` 为 null）。
            "triaged",
            "triage_id",
            "triage_state",
            "triage_task_id",
            "triage_dispatch_id",
            "triage_reason",
            "triage_note",
            "triage_actor",
            "triage_at",
        ],
        filters: &["source", "kind", "status", "priority"],
        // 历史模式返回待分诊/已分诊全局计数；默认 inbox 仍返回 `{}`（见 qs-store query）。
        stats: &["triaged", "untriaged"],
    },
    ViewSpec {
        name: "executions",
        default_fields: &[
            "id",
            "task_id",
            "session_id",
            "runner",
            "status",
            "started_at",
            "ended_at",
            "summary",
            "device_id",
        ],
        fields: &[
            "id",
            "task_id",
            "session_id",
            "runner",
            "status",
            "started_at",
            "ended_at",
            "summary",
            "device_id",
        ],
        filters: &["status", "runner", "task_id"],
        stats: &["running", "lost"],
    },
    ViewSpec {
        name: "sources",
        default_fields: &[
            "id",
            "kind",
            "enabled",
            "status",
            "has_credential",
            "updated_at",
        ],
        fields: &[
            "id",
            "kind",
            "enabled",
            "status",
            "has_credential",
            "updated_at",
        ],
        filters: &["kind", "enabled"],
        stats: &[],
    },
    ViewSpec {
        name: "summary-stats",
        default_fields: SUMMARY_FIELDS,
        fields: SUMMARY_FIELDS,
        filters: &["date"],
        stats: &["created", "done", "reopened", "deleted", "todo", "overdue"],
    },
    // ---------- 触发链 v1（ADR-0015） ----------
    ViewSpec {
        name: "triggers",
        default_fields: &[
            "id",
            "name",
            "enabled",
            "dry_run",
            "when",
            "then",
            "cooldown_s",
            "max_per_batch",
            "last_fired_at",
            "fire_count",
            "ok_count",
        ],
        fields: &[
            "id",
            "rev",
            "name",
            "enabled",
            "dry_run",
            "when",
            "then",
            "cooldown_s",
            "max_per_batch",
            "last_fired_at",
            "fire_count",
            "ok_count",
            "created_at",
            "updated_at",
        ],
        filters: &["enabled", "dry_run", "name"],
        stats: &[],
    },
    ViewSpec {
        name: "logs",
        default_fields: &[
            "id",
            "at",
            "level",
            "category",
            "trace_id",
            "trigger_id",
            "batch_id",
            "execution_id",
            "message",
        ],
        fields: &[
            "id",
            "rev",
            "at",
            "level",
            "category",
            "trace_id",
            "trigger_id",
            "batch_id",
            "execution_id",
            "message",
            "detail",
            "updated_at",
        ],
        filters: &[
            "level",
            "category",
            "trace_id",
            "trigger_id",
            "execution_id",
            "at",
            "message",
        ],
        stats: &[],
    },
    ViewSpec {
        name: "dispatches",
        default_fields: &[
            "id",
            "task_id",
            "trigger_id",
            "status",
            "runner",
            "repo",
            "brief",
            "auto_complete_task",
            "created_at",
        ],
        fields: &[
            "id",
            "rev",
            "task_id",
            "group_id",
            "trigger_id",
            "status",
            "runner",
            "repo",
            "brief",
            "auto_complete_task",
            "batch_id",
            "created_at",
            "updated_at",
        ],
        filters: &["task_id", "trigger_id", "status"],
        stats: &[],
    },
    ViewSpec {
        name: "triage",
        default_fields: &[
            "id",
            "item_id",
            "state",
            "reason",
            "note",
            "actor",
            "task_id",
            "dispatch_id",
            "batch_id",
            "at",
        ],
        fields: &[
            "id",
            "rev",
            "item_id",
            "state",
            "reason",
            "note",
            "actor",
            "task_id",
            "dispatch_id",
            "batch_id",
            "at",
            "updated_at",
        ],
        filters: &["state", "item_id", "actor", "reason", "at"],
        stats: &[],
    },
];

/// `inbox` 历史模式（`GET /v1/views/inbox?history=1`）的默认字段：
/// 在默认字段基础上追加分诊结果/去向/处理时间；默认 `inbox` 的字段集不变。
pub const INBOX_HISTORY_DEFAULT_FIELDS: &[&str] = &[
    "id",
    "rev",
    "source",
    "external_id",
    "kind",
    "title",
    "summary",
    "url",
    "status",
    "priority",
    "received_at",
    "group_hint",
    "triaged",
    "triage_id",
    "triage_state",
    "triage_task_id",
    "triage_dispatch_id",
    "triage_reason",
    "triage_note",
    "triage_actor",
    "triage_at",
];

/// 按名字查视图（`task/{id}` 用 `task/{id}` 字面量登记）。
pub fn view(name: &str) -> Option<&'static ViewSpec> {
    VIEWS.iter().find(|v| v.name == name)
}

/// 视图是否是单实体视图（`task/{id}`）。
pub fn is_entity_view(name: &str) -> bool {
    name.starts_with("task/")
}

/// 按 `fields` 投影一行（`None` = 默认字段集）；缺字段不补（契约允许缺省）。
pub fn project(row: &Map<String, Value>, fields: &[&str]) -> Map<String, Value> {
    let mut out = Map::new();
    for f in fields {
        if let Some(v) = row.get(*f) {
            out.insert((*f).to_owned(), v.clone());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registry_matches_v1_views() {
        let names: Vec<_> = VIEWS.iter().map(|v| v.name).collect();
        assert_eq!(
            names,
            vec![
                "today",
                "tasks",
                "trash",
                "task/{id}",
                "inbox",
                "executions",
                "sources",
                "summary-stats",
                "triggers",
                "logs",
                "dispatches",
                "triage"
            ]
        );
    }

    #[test]
    fn default_fields_are_subset_of_allowed_fields() {
        for spec in VIEWS {
            for f in spec.default_fields {
                assert!(
                    spec.fields.contains(f),
                    "{} 的默认字段 {f} 不在白名单",
                    spec.name
                );
            }
        }
    }

    #[test]
    fn inbox_history_default_fields_extend_default_set() {
        let spec = view("inbox").expect("inbox view");
        for f in INBOX_HISTORY_DEFAULT_FIELDS {
            assert!(spec.fields.contains(f), "inbox 历史字段 {f} 不在白名单");
        }
        for f in spec.default_fields {
            assert!(
                INBOX_HISTORY_DEFAULT_FIELDS.contains(f),
                "历史默认字段必须保留默认字段 {f}"
            );
        }
    }
}

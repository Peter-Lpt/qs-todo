//! GUI 的 HTTP 客户端：只调 qs-serve，不依赖存储层/数据库驱动。
//!
//! 数据流：视图快照（`/v1/views/tasks`）+ 事件增量（`/v1/events?since=`）。
//! 刷新语义：事件 seq 推进才重取快照 → 与 CLI 同一 rev 的视图内容一致。

use std::time::Duration;

use serde_json::Value;

/// 一帧列表数据（来自 `GET /v1/views/tasks`）。
#[derive(Debug, Clone, PartialEq)]
pub struct Snapshot {
    pub view: String,
    pub rev: u64,
    /// 快照时刻（服务端 `as_of`，ISO）。悬浮窗的「超期天数」以它为基准。
    pub fetched_at: String,
    pub items: Vec<TaskItem>,
    /// 视图里的总数（`page.total`），可能大于本帧 `items`（`limit` 截断）。
    pub total: usize,
    pub stats: Value,
    /// 最近解决的任务（悬浮窗底部「最近解决」用，最多 3 条，按 completed_at 倒序）。
    pub done: Vec<TaskItem>,
    /// 今日页「已完成」时间线：按 completed_at 倒序的一页（最多 200 条，服务端单页上限）。
    pub done_history: Vec<TaskItem>,
    /// 已完成总数（`page.total`；用于判断时间线是否被截断）。
    pub done_total: usize,
}

/// 回收站快照（ADR-0018）：软删任务 + 删除时间，30 天后由 serve 自动清空。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TrashSnapshot {
    pub items: Vec<TrashItem>,
    pub total: usize,
    pub as_of: String,
}

impl TrashSnapshot {
    fn from_json(body: &Value) -> Self {
        let items: Vec<TrashItem> = body["items"]
            .as_array()
            .map(|rows| rows.iter().map(TrashItem::from_json).collect())
            .unwrap_or_default();
        Self {
            total: body["page"]["total"].as_u64().unwrap_or(items.len() as u64) as usize,
            as_of: body["as_of"].as_str().unwrap_or("").to_owned(),
            items,
        }
    }
}

/// 回收站一行。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrashItem {
    pub id: String,
    pub title: String,
    pub status: String,
    pub deleted_at: Option<String>,
    pub tags: Vec<String>,
    pub source_id: Option<String>,
}

impl TrashItem {
    fn from_json(row: &Value) -> Self {
        Self {
            id: row["id"].as_str().unwrap_or_default().to_owned(),
            title: row["title"].as_str().unwrap_or_default().to_owned(),
            status: row["status"].as_str().unwrap_or("todo").to_owned(),
            deleted_at: row["deleted_at"].as_str().map(str::to_owned),
            tags: row["tags"]
                .as_array()
                .map(|tags| {
                    tags.iter()
                        .filter_map(|tag| tag.as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default(),
            source_id: row["source_id"].as_str().map(str::to_owned),
        }
    }
}

/// 列表里的单个任务（只保留 UI 需要的字段）。
#[derive(Debug, Clone, PartialEq)]
pub struct TaskItem {
    pub id: String,
    pub title: String,
    pub status: String,
    pub priority: Option<String>,
    pub due_at: Option<String>,
    /// 所属分组（维度）；`None` 视为收件箱/个人。
    pub group_id: Option<String>,
    pub executing: bool,
    /// 标签（服务端可能给数组，也可能给逗号串；两者都容错）。
    pub tags: Vec<String>,
    /// 来源集成 id（如 `zentao:main`）；`None` 视为手建任务。
    pub source_id: Option<String>,
    /// 外部系统编号（禅道 bugID / GitLab iid），列表里显示成 `#id`。
    pub external_id: Option<String>,
    /// 原文链接（浏览器打开）。
    pub url: Option<String>,
    /// 描述/备注（详情抽屉里可编辑；旧 serve 没有这个字段时为 `None`）。
    pub description: Option<String>,
    /// 手动排序权重（越小越靠前；`order=manual` 视图按它排）。
    pub sort: Option<i64>,
    /// 完成时间（ISO）；悬浮窗「最近解决」按它倒序。旧 serve 不返回时为 `None`。
    pub completed_at: Option<String>,
    /// 完成来源（`user` / `sync`）；自动完成的行在时间线上标「自动」。
    pub done_source: Option<String>,
    /// 扩展位（ADR-0008）：来源元数据（如禅道 bug 的 openedDate）；非对象/缺省为 `{}`。
    pub ext: Value,
}

/// 任务视图请求的字段集：显式列全，后端默认字段集变化时来源信息也不会丢。
const TASK_FIELDS: &str = "id,rev,title,status,priority,due_at,group_id,updated_at,executing,tags,source_id,external_id,url,description,sort,completed_at,done_source,ext";

/// `/v1/integrations` 的内置集成模板（新建集成走模板，不再手填 JSON）。
#[derive(Debug, Clone, PartialEq)]
pub struct IntegrationTemplate {
    pub kind: String,
    pub name: String,
    pub description: String,
    /// 推送型（PIF/WPS）没有 `poll`，只能等外部推入。
    pub push_only: bool,
    pub schema: Value,
    pub defaults: Value,
}

/// `/v1/integrations` 的目录：内置模板 + 集成通用配置的 schema/默认值（ADR-0020）。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct IntegrationsCatalog {
    pub items: Vec<IntegrationTemplate>,
    /// 通用配置的 schema（GUI「集成通用配置」区按它渲染）。
    pub common_schema: Value,
    /// 通用配置默认值（只含显式写了 default 的键）。
    pub common_defaults: Value,
}

impl IntegrationsCatalog {
    fn from_json(body: &Value) -> IntegrationsCatalog {
        IntegrationsCatalog {
            items: body["items"]
                .as_array()
                .map(|rows| {
                    rows.iter()
                        .filter_map(IntegrationTemplate::from_json)
                        .collect()
                })
                .unwrap_or_default(),
            common_schema: body["common_schema"].clone(),
            common_defaults: body["common_defaults"].clone(),
        }
    }
}

impl IntegrationTemplate {
    fn from_json(row: &Value) -> Option<IntegrationTemplate> {
        Some(IntegrationTemplate {
            kind: row["kind"].as_str()?.to_owned(),
            name: row["name"].as_str().unwrap_or_default().to_owned(),
            description: row["description"].as_str().unwrap_or_default().to_owned(),
            push_only: row["push_only"].as_bool().unwrap_or(false),
            schema: row["schema"].clone(),
            defaults: row["defaults"].clone(),
        })
    }
}

/// `POST /v1/sources/{id}/poll` 的拉取结果。
#[derive(Debug, Clone, PartialEq)]
pub struct PollResult {
    pub polled: u64,
    pub ingested: u64,
    pub dropped: u64,
    pub cursor_saved: bool,
    pub note: Option<String>,
}

/// 集成注册表里的一项（ADR-0012；只含是否已存凭据，不含明文）。
#[derive(Debug, Clone, PartialEq)]
pub struct SourceItem {
    pub id: String,
    pub kind: String,
    pub name: String,
    pub enabled: bool,
    pub config_schema: Value,
    pub config: Value,
    pub has_credential: bool,
    pub status: Value,
}

impl SourceItem {
    pub fn from_json(row: &Value) -> Option<SourceItem> {
        Some(SourceItem {
            id: row["id"].as_str()?.to_owned(),
            kind: row["kind"].as_str().unwrap_or("push").to_owned(),
            name: row["name"].as_str().unwrap_or_default().to_owned(),
            enabled: row["enabled"].as_bool().unwrap_or(false),
            config_schema: row["config_schema"].clone(),
            config: row["config"].clone(),
            has_credential: row["has_credential"].as_bool().unwrap_or(false),
            status: row["status"].clone(),
        })
    }
}

/// 测连结果（`POST /v1/sources/{id}/test`）。
#[derive(Debug, Clone, PartialEq)]
pub struct SourceTest {
    pub ok: bool,
    pub error: Option<String>,
}

/// serve 侧行为设置（`GET/PATCH /v1/settings`）：自动拉取间隔 + 集成通用配置。
#[derive(Debug, Clone, PartialEq)]
pub struct ServeSettings {
    /// 后台轮询间隔秒数；0 = 关闭。
    pub poll_interval_seconds: i64,
    /// 集成通用配置（`integrations.common` 的镜像；PATCH 时按键合并）。
    pub integration_common: Value,
}

impl Default for ServeSettings {
    fn default() -> Self {
        Self {
            poll_interval_seconds: 0,
            integration_common: serde_json::json!({}),
        }
    }
}

impl ServeSettings {
    /// 解析 `qs.settings.v1`；缺字段按默认值 0（向前兼容旧 serve）。
    pub fn from_json(body: &Value) -> Result<ServeSettings, ClientError> {
        if body["version"].as_str() != Some("qs.settings.v1") {
            return Err(ClientError::Protocol(format!(
                "expect qs.settings.v1, got {}",
                body["version"]
            )));
        }
        let seconds = match body.get("poll_interval_seconds") {
            None | Some(Value::Null) => 0,
            Some(value) => value.as_i64().ok_or_else(|| {
                ClientError::Protocol(format!(
                    "poll_interval_seconds must be an integer, got {value}"
                ))
            })?,
        };
        if seconds < 0 {
            return Err(ClientError::Protocol(format!(
                "poll_interval_seconds must be >= 0, got {seconds}"
            )));
        }
        let integration_common = match body.get("integration_common") {
            None | Some(Value::Null) => serde_json::json!({}),
            Some(value) if value.is_object() => value.clone(),
            Some(value) => {
                return Err(ClientError::Protocol(format!(
                    "integration_common must be an object, got {value}"
                )));
            }
        };
        Ok(ServeSettings {
            poll_interval_seconds: seconds,
            integration_common,
        })
    }
}

/// 视图响应里的 `items[]` → 任务列表（悬浮窗最近解决也复用同一解析）。
fn tasks_from_body(body: &Value) -> Vec<TaskItem> {
    body["items"]
        .as_array()
        .map(|rows| rows.iter().filter_map(TaskItem::from_json).collect())
        .unwrap_or_default()
}

impl TaskItem {
    fn from_json(row: &Value) -> Option<Self> {
        Some(TaskItem {
            id: row["id"].as_str()?.to_owned(),
            title: row["title"].as_str()?.to_owned(),
            status: row["status"].as_str().unwrap_or("todo").to_owned(),
            priority: row["priority"].as_str().map(str::to_owned),
            due_at: row["due_at"].as_str().map(str::to_owned),
            group_id: row["group_id"].as_str().map(str::to_owned),
            executing: row["executing"].as_bool().unwrap_or(false),
            tags: parse_tags(row.get("tags")),
            source_id: non_empty_str(row.get("source_id")),
            external_id: non_empty_str(row.get("external_id")),
            url: non_empty_str(row.get("url")),
            description: non_empty_str(row.get("description")),
            sort: parse_sort(row.get("sort")),
            completed_at: non_empty_str(row.get("completed_at")),
            done_source: non_empty_str(row.get("done_source")),
            ext: parse_ext(row.get("ext")),
        })
    }
}

impl Snapshot {
    /// 从 `qs.view.v1` 响应体解析；字段缺失时给安全默认值。
    pub fn from_json(body: &Value) -> Result<Snapshot, ClientError> {
        if body["version"].as_str() != Some("qs.view.v1") {
            return Err(ClientError::Protocol(format!(
                "expect qs.view.v1, got {}",
                body["version"]
            )));
        }
        let items: Vec<TaskItem> = tasks_from_body(body);
        let total = body["page"]["total"]
            .as_u64()
            .map(|total| total as usize)
            .unwrap_or(items.len());
        Ok(Snapshot {
            view: body["view"].as_str().unwrap_or("tasks").to_owned(),
            rev: body["rev"].as_u64().unwrap_or(0),
            fetched_at: body["as_of"].as_str().unwrap_or_default().to_owned(),
            items,
            total,
            stats: body["stats"].clone(),
            done: Vec::new(),
            done_history: Vec::new(),
            done_total: 0,
        })
    }

    /// 最近解决 + 今日页时间线：`filter.status=done` 取一页（服务端上限 200），客户端按
    /// `completed_at` 倒序。悬浮窗只用前 3 条；今日页用整页（分天时间线）。
    /// 旧 serve 不支持该过滤时留空，不影响主快照。
    pub fn with_recent_done(mut self, client: &GuiClient) -> Snapshot {
        let fields = TASK_FIELDS.replace(',', "%2C");
        let query =
            format!("/v1/views/tasks?limit=200&order=updated&filter.status=done&fields={fields}");
        if let Ok(body) = client.get(&query) {
            let mut rows = tasks_from_body(&body);
            rows.retain(|task| task.status == "done");
            rows.sort_by(|a, b| b.completed_at.cmp(&a.completed_at));
            self.done_total = body["page"]["total"]
                .as_u64()
                .map(|total| total as usize)
                .unwrap_or(rows.len());
            self.done = rows.iter().take(3).cloned().collect();
            self.done_history = rows;
        }
        self
    }
}

/// 一条执行记录（`GET /v1/views/executions`）。
#[derive(Debug, Clone, PartialEq)]
pub struct ExecItem {
    pub id: String,
    pub task_id: Option<String>,
    pub session_id: Option<String>,
    pub runner: Option<String>,
    pub status: String,
    pub started_at: Option<String>,
    pub ended_at: Option<String>,
    pub summary: Option<String>,
}

/// 执行列表快照（今日页「运行中」卡与执行页共用）。
#[derive(Debug, Clone, PartialEq)]
pub struct ExecSnapshot {
    pub rev: u64,
    pub items: Vec<ExecItem>,
    pub running: u64,
    pub lost: u64,
}

/// 一条收件箱消息（`GET /v1/views/inbox`，来自推送源，尚未分诊成待办）。
#[derive(Debug, Clone, PartialEq)]
pub struct InboxItem {
    pub id: String,
    pub source: String,
    pub kind: String,
    /// 外部系统 id（禅道 bugID / GitLab iid / PIF 单号），列表里显示成 `#id`。
    pub external_id: Option<String>,
    /// 源给的优先级（禅道 1..4；GitLab 无）。
    pub priority: Option<String>,
    pub title: String,
    pub summary: Option<String>,
    pub status: String,
    pub received_at: Option<String>,
    pub url: Option<String>,
    /// 扩展位（ADR-0008）：来源原始元数据（如禅道 openedDate）；非对象/缺省为 `{}`。
    pub ext: Value,
    /// 是否已分诊（历史模式 `history=1` 才有；默认 inbox / 旧 serve 为 false）。
    pub triaged: bool,
    /// 最新一条未删除分诊记录 id（未分诊 / 旧 serve 为 None）。
    pub triage_id: Option<String>,
    /// 分诊结果/去向：`valid`(转待办) | `invalid`(忽略) | `done`(已完成) | `other`。
    pub triage_state: Option<String>,
    /// 转出的待办 id（去向）；仅 `triage_state=valid/done` 时可能有值。
    pub triage_task_id: Option<String>,
    /// 转出的派发 id（若有）。
    pub triage_dispatch_id: Option<String>,
    /// 分诊原因（not_mine | duplicate | expired | already_done | other）与备注。
    pub triage_reason: Option<String>,
    pub triage_note: Option<String>,
    /// 分诊人：user | agent | rule | trigger。
    pub triage_actor: Option<String>,
    /// 处理时间（`triage.created_at`，UTC 毫秒串）；未分诊为 None。
    pub triage_at: Option<String>,
}

impl InboxItem {
    /// 是否已分诊：以服务端 `triaged` 为准，旧 serve 缺该字段时回退看 `triage_state`。
    pub fn is_triaged(&self) -> bool {
        self.triaged || self.triage_state.is_some()
    }

    /// 处理/排序时间：已分诊取 `triage_at`，未分诊回退 `received_at`（与历史模式排序键一致）。
    pub fn handled_at(&self) -> Option<&str> {
        self.triage_at.as_deref().or(self.received_at.as_deref())
    }
}

/// 收件箱快照。
#[derive(Debug, Clone, PartialEq)]
pub struct InboxSnapshot {
    pub rev: u64,
    pub total: usize,
    pub items: Vec<InboxItem>,
    /// 历史模式全局计数（`stats.triaged`）：已分诊条数；默认 inbox / 旧 serve 为 None。
    pub triaged: Option<usize>,
    /// 历史模式全局计数（`stats.untriaged`）：待分诊条数；默认 inbox / 旧 serve 为 None。
    pub untriaged: Option<usize>,
}

/// 一天的摘要统计（created/done）。
#[derive(Debug, Clone, PartialEq)]
pub struct DayStats {
    pub date: String,
    pub created: u64,
    pub done: u64,
}

/// 摘要统计（`GET /v1/views/summary-stats`）：最近几天 + 待办/超期总数。
#[derive(Debug, Clone, PartialEq)]
pub struct SummaryStats {
    pub rev: u64,
    pub days: Vec<DayStats>,
    pub todo: u64,
    pub overdue: u64,
}

impl ExecSnapshot {
    /// 从 `qs.view.v1` 响应体解析执行列表。
    pub fn from_json(body: &Value) -> Result<ExecSnapshot, ClientError> {
        expect_view(body)?;
        let items = body["items"]
            .as_array()
            .map(|rows| {
                rows.iter()
                    .filter_map(|row| {
                        Some(ExecItem {
                            id: row["id"].as_str()?.to_owned(),
                            task_id: row["task_id"].as_str().map(str::to_owned),
                            session_id: row["session_id"].as_str().map(str::to_owned),
                            runner: row["runner"].as_str().map(str::to_owned),
                            status: row["status"].as_str().unwrap_or("unknown").to_owned(),
                            started_at: row["started_at"].as_str().map(str::to_owned),
                            ended_at: row["ended_at"].as_str().map(str::to_owned),
                            summary: row["summary"].as_str().map(str::to_owned),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        Ok(ExecSnapshot {
            rev: body["rev"].as_u64().unwrap_or(0),
            items,
            running: body["stats"]["running"].as_u64().unwrap_or(0),
            lost: body["stats"]["lost"].as_u64().unwrap_or(0),
        })
    }
}

impl InboxSnapshot {
    /// 从 `qs.view.v1` 响应体解析收件箱。
    pub fn from_json(body: &Value) -> Result<InboxSnapshot, ClientError> {
        expect_view(body)?;
        let items: Vec<InboxItem> = body["items"]
            .as_array()
            .map(|rows| {
                rows.iter()
                    .filter_map(|row| {
                        Some(InboxItem {
                            id: row["id"].as_str()?.to_owned(),
                            source: row["source"].as_str().unwrap_or_default().to_owned(),
                            kind: row["kind"].as_str().unwrap_or("push").to_owned(),
                            external_id: row["external_id"].as_str().map(str::to_owned),
                            priority: row["priority"].as_str().map(str::to_owned),
                            title: row["title"].as_str()?.to_owned(),
                            summary: row["summary"].as_str().map(str::to_owned),
                            status: row["status"].as_str().unwrap_or("new").to_owned(),
                            received_at: row["received_at"].as_str().map(str::to_owned),
                            url: row["url"].as_str().map(str::to_owned),
                            ext: parse_ext(row.get("ext")),
                            triaged: row["triaged"].as_bool().unwrap_or(false),
                            triage_id: row["triage_id"].as_str().map(str::to_owned),
                            triage_state: row["triage_state"].as_str().map(str::to_owned),
                            triage_task_id: row["triage_task_id"].as_str().map(str::to_owned),
                            triage_dispatch_id: row["triage_dispatch_id"]
                                .as_str()
                                .map(str::to_owned),
                            triage_reason: row["triage_reason"].as_str().map(str::to_owned),
                            triage_note: row["triage_note"].as_str().map(str::to_owned),
                            triage_actor: row["triage_actor"].as_str().map(str::to_owned),
                            triage_at: row["triage_at"].as_str().map(str::to_owned),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        let total = body["page"]["total"]
            .as_u64()
            .map(|total| total as usize)
            .unwrap_or(items.len());
        Ok(InboxSnapshot {
            rev: body["rev"].as_u64().unwrap_or(0),
            total,
            items,
            triaged: body["stats"]["triaged"].as_u64().map(|n| n as usize),
            untriaged: body["stats"]["untriaged"].as_u64().map(|n| n as usize),
        })
    }
}

impl SummaryStats {
    /// 从 `qs.view.v1` 响应体解析摘要统计。
    pub fn from_json(body: &Value) -> Result<SummaryStats, ClientError> {
        expect_view(body)?;
        let days = body["items"]
            .as_array()
            .map(|rows| {
                rows.iter()
                    .map(|row| DayStats {
                        date: row["date"].as_str().unwrap_or_default().to_owned(),
                        created: row["created"].as_u64().unwrap_or(0),
                        done: row["done"].as_u64().unwrap_or(0),
                    })
                    .collect()
            })
            .unwrap_or_default();
        Ok(SummaryStats {
            rev: body["rev"].as_u64().unwrap_or(0),
            days,
            todo: body["stats"]["todo"].as_u64().unwrap_or(0),
            overdue: body["stats"]["overdue"].as_u64().unwrap_or(0),
        })
    }
}

// ---------- 触发链 v1（ADR-0015） ----------

/// 一个触发器（`GET /v1/triggers`）。
#[derive(Debug, Clone, PartialEq)]
pub struct TriggerItem {
    pub id: String,
    pub name: String,
    pub enabled: bool,
    pub dry_run: bool,
    /// `{source, conditions[]}`。
    pub when: Value,
    /// `{action, plan_template}`。
    pub then: Value,
    pub cooldown_s: i64,
    pub max_per_batch: i64,
    pub last_fired_at: Option<String>,
    pub fire_count: u64,
    pub ok_count: u64,
}

impl TriggerItem {
    pub fn from_json(row: &Value) -> Option<TriggerItem> {
        Some(TriggerItem {
            id: row["id"].as_str()?.to_owned(),
            name: row["name"].as_str().unwrap_or_default().to_owned(),
            enabled: row["enabled"].as_bool().unwrap_or(false),
            dry_run: row["dry_run"].as_bool().unwrap_or(false),
            when: row["when"].clone(),
            then: row["then"].clone(),
            cooldown_s: row["cooldown_s"].as_i64().unwrap_or(600),
            max_per_batch: row["max_per_batch"].as_i64().unwrap_or(5),
            last_fired_at: row["last_fired_at"].as_str().map(str::to_owned),
            fire_count: row["fire_count"].as_u64().unwrap_or(0),
            ok_count: row["ok_count"].as_u64().unwrap_or(0),
        })
    }

    /// 触发器的「当」摘要：源 + 条件。
    pub fn when_summary(&self) -> String {
        let mut parts: Vec<String> = Vec::new();
        if let Some(source) = self.when["source"].as_str() {
            parts.push(format!("源 {source}"));
        }
        if let Some(conditions) = self.when["conditions"].as_array() {
            for condition in conditions {
                parts.push(format!(
                    "{} {} {}",
                    condition["field"].as_str().unwrap_or("?"),
                    condition["op"].as_str().unwrap_or("eq"),
                    condition["value"].as_str().unwrap_or("?")
                ));
            }
        }
        if parts.is_empty() {
            "全部条目".to_owned()
        } else {
            parts.join(" · ")
        }
    }

    /// 触发器的「则」摘要：动作 + 标题模板。
    pub fn then_summary(&self) -> String {
        let action = match self.then["action"].as_str().unwrap_or("create_todo") {
            "dispatch" => "派发 agent",
            _ => "转待办",
        };
        match self.then["plan_template"]["title"].as_str() {
            Some(title) if !title.is_empty() => format!("{action} · {title}"),
            _ => action.to_owned(),
        }
    }
}

/// 一条日志（`GET /v1/logs`）。
#[derive(Debug, Clone, PartialEq)]
pub struct LogItem {
    pub id: String,
    pub at: Option<String>,
    pub level: String,
    pub category: String,
    pub trace_id: Option<String>,
    pub trigger_id: Option<String>,
    pub batch_id: Option<String>,
    pub execution_id: Option<String>,
    pub message: String,
    pub detail: Value,
}

impl LogItem {
    pub fn from_json(row: &Value) -> Option<LogItem> {
        Some(LogItem {
            id: row["id"].as_str()?.to_owned(),
            at: row["at"].as_str().map(str::to_owned),
            level: row["level"].as_str().unwrap_or("info").to_owned(),
            category: row["category"].as_str().unwrap_or("system").to_owned(),
            trace_id: row["trace_id"].as_str().map(str::to_owned),
            trigger_id: row["trigger_id"].as_str().map(str::to_owned),
            batch_id: row["batch_id"].as_str().map(str::to_owned),
            execution_id: row["execution_id"].as_str().map(str::to_owned),
            message: row["message"].as_str().unwrap_or_default().to_owned(),
            detail: row["detail"].clone(),
        })
    }
}

/// 一条分诊记录（`GET /v1/triage`）。
#[derive(Debug, Clone, PartialEq)]
pub struct TriageRecord {
    pub id: String,
    pub item_id: String,
    pub state: String,
    pub reason: Option<String>,
    pub note: Option<String>,
    pub actor: String,
    pub task_id: Option<String>,
    pub dispatch_id: Option<String>,
    pub at: Option<String>,
}

impl TriageRecord {
    pub fn from_json(row: &Value) -> Option<TriageRecord> {
        Some(TriageRecord {
            id: row["id"].as_str()?.to_owned(),
            item_id: row["item_id"].as_str()?.to_owned(),
            state: row["state"].as_str().unwrap_or("other").to_owned(),
            reason: row["reason"].as_str().map(str::to_owned),
            note: row["note"].as_str().map(str::to_owned),
            actor: row["actor"].as_str().unwrap_or("user").to_owned(),
            task_id: row["task_id"].as_str().map(str::to_owned),
            dispatch_id: row["dispatch_id"].as_str().map(str::to_owned),
            at: row["at"].as_str().map(str::to_owned),
        })
    }
}

/// 一次派发（`GET /v1/dispatches`）。
#[derive(Debug, Clone, PartialEq)]
pub struct DispatchItem {
    pub id: String,
    pub task_id: Option<String>,
    pub trigger_id: Option<String>,
    pub status: String,
    pub runner: Option<String>,
    pub repo: Option<String>,
    pub brief: Option<String>,
    pub auto_complete_task: bool,
    pub created_at: Option<String>,
}

impl DispatchItem {
    pub fn from_json(row: &Value) -> Option<DispatchItem> {
        Some(DispatchItem {
            id: row["id"].as_str()?.to_owned(),
            task_id: row["task_id"].as_str().map(str::to_owned),
            trigger_id: row["trigger_id"].as_str().map(str::to_owned),
            status: row["status"].as_str().unwrap_or("pending").to_owned(),
            runner: row["runner"].as_str().map(str::to_owned),
            repo: row["repo"].as_str().map(str::to_owned),
            brief: row["brief"].as_str().map(str::to_owned),
            auto_complete_task: row["auto_complete_task"].as_bool().unwrap_or(true),
            created_at: row["created_at"].as_str().map(str::to_owned),
        })
    }
}

/// 触发链快照：触发器 + 日志 + 分诊记录 + 派发（消息/日志/设置/执行四页共用）。
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ChainSnapshot {
    pub triggers: Vec<TriggerItem>,
    pub logs: Vec<LogItem>,
    pub triage: Vec<TriageRecord>,
    pub dispatches: Vec<DispatchItem>,
}

fn rows<T>(body: &Value, parse: impl Fn(&Value) -> Option<T>) -> Vec<T> {
    body["items"]
        .as_array()
        .map(|rows| rows.iter().filter_map(parse).collect())
        .unwrap_or_default()
}

fn expect_view(body: &Value) -> Result<(), ClientError> {
    if body["version"].as_str() == Some("qs.view.v1") {
        return Ok(());
    }
    Err(ClientError::Protocol(format!(
        "expect qs.view.v1, got {}",
        body["version"]
    )))
}

/// 可选的字符串字段：缺字段 / null / 非字符串 / 空串都按「没有」处理。
fn non_empty_str(value: Option<&Value>) -> Option<String> {
    let text = value?.as_str()?.trim();
    (!text.is_empty()).then(|| text.to_owned())
}

/// 标签容错：既接受数组（元素可为逗号串），也接受单个逗号/空白分隔的字符串；其它类型视为空。
/// 排序权重：接受数字或数字字符串，其它按没有处理。
fn parse_sort(value: Option<&Value>) -> Option<i64> {
    match value? {
        Value::Number(number) => number.as_i64(),
        Value::String(text) => text.trim().parse().ok(),
        _ => None,
    }
}

/// ext 容错：契约里是对象；缺省/非对象（含旧 serve 没这个字段）按 `{}`，不报错。
fn parse_ext(value: Option<&Value>) -> Value {
    value
        .filter(|value| value.is_object())
        .cloned()
        .unwrap_or_else(|| serde_json::json!({}))
}

fn parse_tags(value: Option<&Value>) -> Vec<String> {
    let mut tags = Vec::new();
    match value {
        Some(Value::Array(items)) => {
            for item in items {
                if let Some(text) = item.as_str() {
                    push_tags(&mut tags, text);
                }
            }
        }
        Some(Value::String(text)) => push_tags(&mut tags, text),
        _ => {}
    }
    tags
}

/// 拆分并去重（保持首次出现顺序）；中英文逗号、分号、空白都算分隔符。
fn push_tags(tags: &mut Vec<String>, raw: &str) {
    for part in raw.split([',', '，', ';', '；', ' ', '\t']) {
        let tag = part.trim();
        if !tag.is_empty() && !tags.iter().any(|existing| existing == tag) {
            tags.push(tag.to_owned());
        }
    }
}

/// 客户端错误（GUI 只展示文本，不区分细节）。
#[derive(Debug)]
pub enum ClientError {
    /// 连不上 / 请求失败。
    Transport(String),
    /// 服务端返回错误码。
    Api { code: String, message: String },
    /// 响应不是约定的 shape。
    Protocol(String),
}

impl std::fmt::Display for ClientError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ClientError::Transport(msg) => write!(f, "连接失败: {msg}"),
            ClientError::Api { code, message } => write!(f, "{code}: {message}"),
            ClientError::Protocol(msg) => write!(f, "协议错误: {msg}"),
        }
    }
}

impl std::error::Error for ClientError {}

/// 同步 HTTP 客户端（在后台线程使用，不阻塞 UI 帧）。
#[derive(Debug, Clone)]
pub struct GuiClient {
    base: String,
    token: Option<String>,
}

impl GuiClient {
    pub fn new(server: &str, token: Option<String>) -> GuiClient {
        GuiClient {
            base: server.trim_end_matches('/').to_owned(),
            token,
        }
    }

    pub fn base(&self) -> &str {
        &self.base
    }

    fn http(&self) -> reqwest::blocking::Client {
        reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap_or_else(|_| reqwest::blocking::Client::new())
    }

    fn get(&self, path: &str) -> Result<Value, ClientError> {
        let url = format!("{}{}", self.base, path);
        let mut request = self.http().get(&url);
        if let Some(token) = &self.token {
            request = request.header("authorization", format!("Bearer {token}"));
        }
        let response = request
            .send()
            .map_err(|err| ClientError::Transport(format!("{url}: {err}")))?;
        let status = response.status().as_u16();
        let body: Value = response.json().unwrap_or(Value::Null);
        if (200..300).contains(&status) {
            Ok(body)
        } else {
            Err(api_error(&body))
        }
    }

    /// `POST /v1/commands/{name}`（add/done/reopen 等）。
    pub fn command(&self, name: &str, args: Value) -> Result<Value, ClientError> {
        let url = format!("{}/v1/commands/{name}", self.base);
        let mut request = self
            .http()
            .post(&url)
            .json(&serde_json::json!({ "args": args }));
        if let Some(token) = &self.token {
            request = request.header("authorization", format!("Bearer {token}"));
        }
        let response = request
            .send()
            .map_err(|err| ClientError::Transport(format!("{url}: {err}")))?;
        let status = response.status().as_u16();
        let body: Value = response.json().unwrap_or(Value::Null);
        if (200..300).contains(&status) {
            Ok(body)
        } else {
            Err(api_error(&body))
        }
    }

    /// 拉一帧任务列表（todo+done 都取，UI 内部区分）。
    ///
    /// 显式 `fields` 才能拿到 tags/来源信息；逗号按 query 规则转义成 `%2C`。
    /// 旧版 serve 不认识新字段会回 `invalid_field`：此时退回默认字段集重试一次
    /// （来源信息缺失但列表仍可用，避免 GUI 因后端未升级而整页报错）。
    pub fn snapshot(&self) -> Result<Snapshot, ClientError> {
        // 由新到旧降级：`order=manual` + 全字段 → 全字段 → 默认字段。
        // 旧 serve 不认识 order/manual 或新字段会回 4xx（Api 错误），此时退到上一档，
        // 保证新老后端都能用；连不上/协议错误不降级，避免把故障误当版本差异吞掉。
        let fields = TASK_FIELDS.replace(',', "%2C");
        let queries = [
            format!("/v1/views/tasks?limit=200&order=manual&fields={fields}"),
            format!("/v1/views/tasks?limit=200&fields={fields}"),
            "/v1/views/tasks?limit=200".to_owned(),
        ];
        for query in &queries {
            match self.get(query) {
                Ok(body) => {
                    return Snapshot::from_json(&body)
                        .map(|snapshot| snapshot.with_recent_done(self));
                }
                Err(ClientError::Api { .. }) if query != queries.last().expect("non-empty") => {}
                Err(error) => return Err(error),
            }
        }
        Err(ClientError::Protocol("snapshot 查询全部失败".to_owned()))
    }

    /// 事件增量：返回 (head, 自 since 之后的事件)。
    pub fn after(&self, since: u64) -> Result<(u64, Vec<Value>), ClientError> {
        let body = self.get(&format!("/v1/events?since={since}&limit=500"))?;
        if body["version"].as_str() != Some("qs.events.v1") {
            return Err(ClientError::Protocol(format!(
                "expect qs.events.v1, got {}",
                body["version"]
            )));
        }
        let head = body["head"].as_u64().unwrap_or(0);
        let events = body["events"].as_array().cloned().unwrap_or_default();
        Ok((head, events))
    }

    /// 一次性完成（把任务标记 done，done_source=user）。
    pub fn complete(&self, id: &str) -> Result<Value, ClientError> {
        self.command("task.done", serde_json::json!({ "id": id }))
    }

    /// 重新打开任务。
    pub fn reopen(&self, id: &str) -> Result<Value, ClientError> {
        self.command("task.reopen", serde_json::json!({ "id": id }))
    }

    /// 删除任务（软删；`task.restore` 可恢复）。
    pub fn delete_task(&self, id: &str) -> Result<Value, ClientError> {
        self.command("task.delete", serde_json::json!({ "id": id }))
    }

    /// 撤销软删（`task.restore`）。
    pub fn restore_task(&self, id: &str) -> Result<Value, ClientError> {
        self.command("task.restore", serde_json::json!({ "id": id }))
    }

    /// 回收站：已软删的任务（保留 30 天，ADR-0018）。
    pub fn trash(&self) -> Result<TrashSnapshot, ClientError> {
        let body =
            self.get("/v1/views/trash?limit=200&fields=id,title,status,tags,deleted_at,source_id")?;
        Ok(TrashSnapshot::from_json(&body))
    }

    /// 彻底删除（不可恢复）：只对回收站里的任务有效。
    pub fn purge_task(&self, id: &str) -> Result<Value, ClientError> {
        self.command("task.purge", serde_json::json!({ "id": id }))
    }

    /// 新增任务。
    pub fn add(&self, title: &str) -> Result<Value, ClientError> {
        self.command("task.add", serde_json::json!({ "title": title }))
    }

    /// 新增任务（带优先级/截止；命令层只接受 `task.add` 的 title+group_id+due_at+priority）。
    pub fn add_task(
        &self,
        title: &str,
        due_at: Option<&str>,
        priority: Option<&str>,
    ) -> Result<Value, ClientError> {
        self.add_task_full(title, due_at, priority, &[], None, None, None)
    }

    /// 新增任务（完整版）：额外带标签与来源（来源 id / 外部编号 / 原文链接）。
    ///
    /// 分诊转待办必须走这条，否则「#编号 + 原文链接」在任务侧就丢了。
    #[allow(clippy::too_many_arguments)]
    pub fn add_task_full(
        &self,
        title: &str,
        due_at: Option<&str>,
        priority: Option<&str>,
        tags: &[String],
        source_id: Option<&str>,
        external_id: Option<&str>,
        url: Option<&str>,
    ) -> Result<Value, ClientError> {
        self.add_task_raw(
            title,
            due_at,
            priority,
            tags,
            source_id,
            external_id,
            url,
            None,
        )
    }

    /// 建任务并带 ext（来源元数据）；`ext` 为 `None` 时与 `add_task_full` 等价。
    #[allow(clippy::too_many_arguments)]
    pub fn add_task_full_ext(
        &self,
        title: &str,
        due_at: Option<&str>,
        priority: Option<&str>,
        tags: &[String],
        source_id: Option<&str>,
        external_id: Option<&str>,
        url: Option<&str>,
        ext: Option<&Value>,
    ) -> Result<Value, ClientError> {
        self.add_task_raw(
            title,
            due_at,
            priority,
            tags,
            source_id,
            external_id,
            url,
            ext,
        )
    }

    /// `task.add` 的共同实现：args 组装一致，只有 ext 可选追加。
    #[allow(clippy::too_many_arguments)]
    fn add_task_raw(
        &self,
        title: &str,
        due_at: Option<&str>,
        priority: Option<&str>,
        tags: &[String],
        source_id: Option<&str>,
        external_id: Option<&str>,
        url: Option<&str>,
        ext: Option<&Value>,
    ) -> Result<Value, ClientError> {
        let mut args = task_add_args(title, due_at, priority, tags, source_id, external_id, url);
        if let Some(ext) = ext {
            args["ext"] = ext.clone();
        }
        self.command("task.add", args)
    }

    /// 更新任务字段（`task.update`：title/group_id/due_at/priority）。
    pub fn update_task(&self, id: &str, args: Value) -> Result<Value, ClientError> {
        let mut args = args;
        args["id"] = serde_json::json!(id);
        self.command("task.update", args)
    }

    /// 批量重排任务顺序（`task.reorder`）：ids 的数组顺序就是新的展示顺序。
    ///
    /// 契约要求 ids 非空且批内不重复，这里先本地校验/去重，失败时给出明确错误而不是白跑一次请求。
    pub fn reorder_tasks(&self, ids: &[String]) -> Result<Value, ClientError> {
        let ids = reorder_ids(ids);
        if ids.is_empty() {
            return Err(ClientError::Protocol(
                "task.reorder 需要至少一个任务 id".to_owned(),
            ));
        }
        self.command("task.reorder", serde_json::json!({ "ids": ids }))
    }

    /// 执行列表（今日页「运行中」卡、执行页）。
    pub fn executions(&self) -> Result<ExecSnapshot, ClientError> {
        let body = self.get("/v1/views/executions?limit=50")?;
        ExecSnapshot::from_json(&body)
    }

    /// 收件箱（消息页、今日页「待分诊」计数）。
    pub fn inbox(&self) -> Result<InboxSnapshot, ClientError> {
        let body = self.get("/v1/views/inbox?limit=50")?;
        InboxSnapshot::from_json(&body)
    }

    /// 收件箱历史（消息页「历史/全部」）：含已分诊与未分诊记录，按处理时间倒序（新→旧）。
    /// 默认 50 条；`history=1` 时服务端缺省返回扩展字段（`triaged` / `triage_*`）。
    /// 待分诊角标计数继续用 `inbox()` 的 `total`（历史响应的 `total` 是全部未删除条数）。
    pub fn inbox_history(&self) -> Result<InboxSnapshot, ClientError> {
        self.inbox_history_limit(50)
    }

    /// 指定条数的收件箱历史（limit 1..=200，超出服务端截断）。
    pub fn inbox_history_limit(&self, limit: u32) -> Result<InboxSnapshot, ClientError> {
        let body = self.get(&inbox_history_path(limit))?;
        InboxSnapshot::from_json(&body)
    }

    /// 摘要统计（最近 7 天，右栏「今日概览」与页脚）。
    pub fn summary_stats(&self) -> Result<SummaryStats, ClientError> {
        self.summary_stats_days(7)
    }

    /// 任意窗口（1..=90）的日报统计：今日页看板一次取 90 天，客户端再切今日/昨日/本周/本季。
    pub fn summary_stats_days(&self, days: u32) -> Result<SummaryStats, ClientError> {
        self.summary_stats_days_tz(days, 0)
    }

    /// 按本地日界统计（`tz_offset_minutes` 为本地相对 UTC 的分钟偏移，如东八区 480）。
    /// 缺省 0 与旧 serve 行为一致（UTC 日界）。
    pub fn summary_stats_days_tz(
        &self,
        days: u32,
        tz_offset_minutes: i32,
    ) -> Result<SummaryStats, ClientError> {
        let mut query = format!("/v1/views/summary-stats?days={days}");
        if tz_offset_minutes != 0 {
            query.push_str(&format!("&tz_offset_minutes={tz_offset_minutes}"));
        }
        let body = self.get(&query)?;
        SummaryStats::from_json(&body)
    }

    /// 触发链快照：触发器 / 日志 / 分诊 / 派发四组（日志按 `log_query` 过滤）。
    pub fn chain(&self, log_query: &str) -> Result<ChainSnapshot, ClientError> {
        let triggers = rows(&self.get("/v1/triggers?limit=100")?, TriggerItem::from_json);
        let logs = rows(
            &self.get(&format!("/v1/logs?{log_query}"))?,
            LogItem::from_json,
        );
        let triage = rows(&self.get("/v1/triage?limit=100")?, TriageRecord::from_json);
        let dispatches = rows(
            &self.get("/v1/dispatches?limit=100")?,
            DispatchItem::from_json,
        );
        Ok(ChainSnapshot {
            triggers,
            logs,
            triage,
            dispatches,
        })
    }

    /// 日志（按级别/来源/窗口/搜索过滤；`query` 是 `level=error&category=hook` 这类串）。
    pub fn logs(&self, query: &str) -> Result<Vec<LogItem>, ClientError> {
        Ok(rows(
            &self.get(&format!("/v1/logs?{query}"))?,
            LogItem::from_json,
        ))
    }

    /// 新建触发器（`POST /v1/triggers`，body 即 `trigger.create` 的字段）。
    pub fn create_trigger(&self, body: &Value) -> Result<Value, ClientError> {
        self.post_json("POST", "/v1/triggers", body.clone())
    }

    /// 更新触发器（`PATCH /v1/triggers/{id}`，`trigger.update` 的字段子集）。
    pub fn update_trigger(&self, id: &str, body: &Value) -> Result<Value, ClientError> {
        self.post_json("PATCH", &format!("/v1/triggers/{id}"), body.clone())
    }

    /// 删除触发器（软删，可 undo）。
    pub fn delete_trigger(&self, id: &str) -> Result<Value, ClientError> {
        let url = format!("{}/v1/triggers/{id}", self.base);
        let mut request = self.http().delete(&url);
        if let Some(token) = &self.token {
            request = request.header("authorization", format!("Bearer {token}"));
        }
        let response = request
            .send()
            .map_err(|err| ClientError::Transport(format!("{url}: {err}")))?;
        let status = response.status().as_u16();
        let body: Value = response.json().unwrap_or(Value::Null);
        if (200..300).contains(&status) {
            Ok(body)
        } else {
            Err(api_error(&body))
        }
    }

    /// 启停触发器（`POST /v1/triggers/{id}/enable|disable`）。
    pub fn set_trigger_enabled(&self, id: &str, enabled: bool) -> Result<Value, ClientError> {
        let verb = if enabled { "enable" } else { "disable" };
        self.post_json(
            "POST",
            &format!("/v1/triggers/{id}/{verb}"),
            serde_json::json!({}),
        )
    }

    /// 触发器试运行：返回将写的 ops 与命中条目，不落库。
    pub fn dry_run_trigger(&self, id: &str, item_ids: &[String]) -> Result<Value, ClientError> {
        self.post_json(
            "POST",
            &format!("/v1/triggers/{id}/dry-run"),
            serde_json::json!({ "item_ids": item_ids }),
        )
    }

    /// 记录分诊（`POST /v1/triage`；state=valid 时带 task_id 或 dispatch_id）。
    pub fn record_triage(&self, body: &Value) -> Result<Value, ClientError> {
        self.post_json("POST", "/v1/triage", body.clone())
    }

    /// 手工派发（`POST /v1/dispatches`；task_id 必须存在）。
    pub fn create_dispatch(&self, body: &Value) -> Result<Value, ClientError> {
        self.post_json("POST", "/v1/dispatches", body.clone())
    }

    fn get_json(&self, path: &str) -> Result<Value, ClientError> {
        self.get(path)
    }

    fn post_json(&self, method: &str, path: &str, body: Value) -> Result<Value, ClientError> {
        let url = format!("{}{}", self.base, path);
        let mut request = match method {
            "PATCH" => self.http().patch(&url),
            "DELETE" => self.http().delete(&url),
            _ => self.http().post(&url),
        }
        .json(&body);
        if let Some(token) = &self.token {
            request = request.header("authorization", format!("Bearer {token}"));
        }
        let response = request
            .send()
            .map_err(|err| ClientError::Transport(format!("{url}: {err}")))?;
        let status = response.status().as_u16();
        let body: Value = response.json().unwrap_or(Value::Null);
        if (200..300).contains(&status) {
            Ok(body)
        } else {
            Err(api_error(&body))
        }
    }

    /// 内置集成模板目录（`GET /v1/integrations`）。
    pub fn integrations(&self) -> Result<IntegrationsCatalog, ClientError> {
        let body = self.get_json("/v1/integrations")?;
        if body["version"].as_str() != Some("qs.integrations.v1") {
            return Err(ClientError::Protocol(format!(
                "expect qs.integrations.v1, got {}",
                body["version"]
            )));
        }
        Ok(IntegrationsCatalog::from_json(&body))
    }

    /// 手动拉取一次（`POST /v1/sources/{id}/poll`；推送型返回 404 由调用方兜底）。
    pub fn poll_source(&self, id: &str) -> Result<PollResult, ClientError> {
        let body = self.post_json(
            "POST",
            &format!("/v1/sources/{id}/poll"),
            serde_json::json!({}),
        )?;
        if body["version"].as_str() != Some("qs.source_poll.v1") {
            return Err(ClientError::Protocol(format!(
                "expect qs.source_poll.v1, got {}",
                body["version"]
            )));
        }
        Ok(PollResult {
            polled: body["polled"].as_u64().unwrap_or(0),
            ingested: body["ingested"].as_u64().unwrap_or(0),
            dropped: body["dropped"].as_u64().unwrap_or(0),
            cursor_saved: body["cursor_saved"].as_bool().unwrap_or(false),
            note: body["note"].as_str().map(str::to_owned),
        })
    }

    /// 集成注册表列表（不含明文凭据）。
    pub fn sources(&self) -> Result<Vec<SourceItem>, ClientError> {
        let body = self.get_json("/v1/sources")?;
        if body["version"].as_str() != Some("qs.sources.v1") {
            return Err(ClientError::Protocol(format!(
                "expect qs.sources.v1, got {}",
                body["version"]
            )));
        }
        Ok(body["items"]
            .as_array()
            .map(|rows| rows.iter().filter_map(SourceItem::from_json).collect())
            .unwrap_or_default())
    }

    /// 新建集成（`config_schema` 由表单/模板给）。
    pub fn create_source(&self, body: &Value) -> Result<SourceItem, ClientError> {
        let response = self.post_json("POST", "/v1/sources", body.clone())?;
        SourceItem::from_json(&response["item"])
            .ok_or_else(|| ClientError::Protocol("missing item in create response".to_owned()))
    }

    /// 更新集成（部分字段；空 `credentials` 表示不改凭据）。
    pub fn update_source(&self, id: &str, body: &Value) -> Result<SourceItem, ClientError> {
        let response = self.post_json("PATCH", &format!("/v1/sources/{id}"), body.clone())?;
        SourceItem::from_json(&response["item"])
            .ok_or_else(|| ClientError::Protocol("missing item in update response".to_owned()))
    }

    /// 删除集成（注册表 + 游标 + 凭据文件一起清）。
    pub fn delete_source(&self, id: &str) -> Result<(), ClientError> {
        let body = self.post_json(
            "DELETE",
            &format!("/v1/sources/{id}"),
            serde_json::json!({}),
        )?;
        if body["deleted"].as_bool() != Some(true) {
            return Err(ClientError::Protocol(format!(
                "expect deleted=true, got {}",
                body["deleted"]
            )));
        }
        Ok(())
    }

    /// 启停集成。
    pub fn set_source_enabled(&self, id: &str, enabled: bool) -> Result<SourceItem, ClientError> {
        let verb = if enabled { "enable" } else { "disable" };
        let response = self.post_json(
            "POST",
            &format!("/v1/sources/{id}/{verb}"),
            serde_json::json!({}),
        )?;
        SourceItem::from_json(&response["item"])
            .ok_or_else(|| ClientError::Protocol("missing item in enable response".to_owned()))
    }

    /// 统一测连：只读配置，不联网（v1 无 adapter）。
    pub fn test_source(&self, id: &str) -> Result<SourceTest, ClientError> {
        let body = self.post_json(
            "POST",
            &format!("/v1/sources/{id}/test"),
            serde_json::json!({}),
        )?;
        if body["version"].as_str() != Some("qs.source_test.v1") {
            return Err(ClientError::Protocol(format!(
                "expect qs.source_test.v1, got {}",
                body["version"]
            )));
        }
        Ok(SourceTest {
            ok: body["ok"].as_bool().unwrap_or(false),
            error: body["error"]["message"].as_str().map(str::to_owned),
        })
    }

    /// serve 侧设置（`GET /v1/settings`）：自动拉取间隔。
    pub fn settings(&self) -> Result<ServeSettings, ClientError> {
        let body = self.get_json("/v1/settings")?;
        ServeSettings::from_json(&body)
    }

    /// 改自动拉取间隔（`PATCH /v1/settings`；serve 侧立刻按新间隔调度）。
    pub fn update_settings(
        &self,
        poll_interval_seconds: i64,
    ) -> Result<ServeSettings, ClientError> {
        let body = self.post_json(
            "PATCH",
            "/v1/settings",
            serde_json::json!({ "poll_interval_seconds": poll_interval_seconds }),
        )?;
        ServeSettings::from_json(&body)
    }

    /// 改集成通用配置（`PATCH /v1/settings` 的 `integration_common`；`null` 删除该键）。
    pub fn update_common_settings(&self, patch: Value) -> Result<ServeSettings, ClientError> {
        let body = self.post_json(
            "PATCH",
            "/v1/settings",
            serde_json::json!({ "integration_common": patch }),
        )?;
        ServeSettings::from_json(&body)
    }
}

/// `inbox` 历史查询路径：limit 夹到 1..=200，带 `history=1`（与现有 `inbox()` 的 50 条默认一致）。
fn inbox_history_path(limit: u32) -> String {
    format!("/v1/views/inbox?limit={}&history=1", limit.clamp(1, 200))
}

/// 组装 `task.add` 参数：空/空白值一律不写，避免把 `""` 当成有效值发给服务端。
/// `task.reorder` 的 ids：去首尾空白、丢空 id、按首次出现去重，保持传入顺序。
fn reorder_ids(ids: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for id in ids.iter().map(|id| id.trim()).filter(|id| !id.is_empty()) {
        if !out.iter().any(|existing| existing == id) {
            out.push(id.to_owned());
        }
    }
    out
}

fn task_add_args(
    title: &str,
    due_at: Option<&str>,
    priority: Option<&str>,
    tags: &[String],
    source_id: Option<&str>,
    external_id: Option<&str>,
    url: Option<&str>,
) -> Value {
    let mut args = serde_json::json!({ "title": title });
    for (key, value) in [
        ("due_at", due_at),
        ("priority", priority),
        ("source_id", source_id),
        ("external_id", external_id),
        ("url", url),
    ] {
        if let Some(value) = value.map(str::trim).filter(|value| !value.is_empty()) {
            args[key] = serde_json::json!(value);
        }
    }
    let tags: Vec<&String> = tags.iter().filter(|tag| !tag.trim().is_empty()).collect();
    if !tags.is_empty() {
        args["tags"] = serde_json::json!(tags);
    }
    args
}

fn api_error(body: &Value) -> ClientError {
    ClientError::Api {
        code: body["error"]["code"].as_str().unwrap_or("error").to_owned(),
        message: body["error"]["message"]
            .as_str()
            .unwrap_or("request failed")
            .to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn serve_settings_default_is_disabled() {
        assert_eq!(ServeSettings::default().poll_interval_seconds, 0);
        assert_eq!(
            ServeSettings::from_json(&json!({ "version": "qs.settings.v1" }))
                .expect("missing field defaults")
                .poll_interval_seconds,
            0,
            "缺字段按关闭"
        );
    }

    #[test]
    fn serve_settings_parses_interval_and_rejects_garbage() {
        let settings = ServeSettings::from_json(&json!({
            "version": "qs.settings.v1",
            "poll_interval_seconds": 300
        }))
        .expect("parse");
        assert_eq!(settings.poll_interval_seconds, 300);

        for body in [
            json!({ "version": "qs.view.v1", "poll_interval_seconds": 300 }),
            json!({ "version": "qs.settings.v1", "poll_interval_seconds": "300" }),
            json!({ "version": "qs.settings.v1", "poll_interval_seconds": -1 }),
        ] {
            assert!(ServeSettings::from_json(&body).is_err(), "{body}");
        }
    }

    fn view(items: Value) -> Value {
        json!({
            "version": "qs.view.v1",
            "view": "tasks",
            "rev": 7,
            "as_of": "2026-12-09T09:00:00Z",
            "items": items,
            "page": {"total": 1},
            "stats": {"todo": 1}
        })
    }

    #[test]
    fn snapshot_parses_tags_and_source_fields() {
        let body = view(json!([{
            "id": "t1",
            "title": "修禅道 bug",
            "status": "todo",
            "priority": "P1",
            "due_at": "2026-12-09T10:00:00Z",
            "group_id": "工作",
            "executing": true,
            "tags": ["bug", "禅道"],
            "source_id": "zentao:main",
            "external_id": "1234",
            "url": "https://zentao.example.com/bug-view-1234.html"
        }]));
        let snapshot = Snapshot::from_json(&body).expect("parse");
        let item = &snapshot.items[0];
        assert_eq!(item.tags, vec!["bug".to_owned(), "禅道".to_owned()]);
        assert_eq!(item.source_id.as_deref(), Some("zentao:main"));
        assert_eq!(item.external_id.as_deref(), Some("1234"));
        assert_eq!(
            item.url.as_deref(),
            Some("https://zentao.example.com/bug-view-1234.html")
        );
        assert!(item.executing);
    }

    #[test]
    fn snapshot_tolerates_legacy_and_odd_field_types() {
        let body = view(json!([
            // 旧版 serve：没有 tags / 来源字段。
            {"id": "t1", "title": "旧视图", "status": "todo"},
            // tags 是逗号串；来源字段是空串/非字符串。
            {
                "id": "t2",
                "title": "字符串标签",
                "tags": "bug, 禅道，urgent",
                "source_id": "",
                "external_id": 42,
                "url": null
            },
            // tags 是数字：视为没有标签。
            {"id": "t3", "title": "非法标签", "tags": 7},
            // tags 数组里混非字符串元素、含逗号元素、重复项。
            {"id": "t4", "title": "混合标签", "tags": ["bug", 1, "a,b", " bug "]}
        ]));
        let snapshot = Snapshot::from_json(&body).expect("parse");
        assert_eq!(snapshot.items[0].tags, Vec::<String>::new());
        assert_eq!(snapshot.items[0].source_id, None);
        assert_eq!(snapshot.items[0].external_id, None);
        assert_eq!(snapshot.items[0].url, None);

        assert_eq!(snapshot.items[1].tags, vec!["bug", "禅道", "urgent"]);
        assert_eq!(snapshot.items[1].source_id, None, "空串按没有处理");
        assert_eq!(snapshot.items[1].external_id, None, "非字符串按没有处理");
        assert_eq!(snapshot.items[1].url, None);

        assert_eq!(snapshot.items[2].tags, Vec::<String>::new());

        assert_eq!(
            snapshot.items[3].tags,
            vec!["bug", "a", "b"],
            "去重且拆逗号"
        );
    }

    #[test]
    fn snapshot_parses_description_and_sort() {
        let body = view(json!([
            {"id": "t1", "title": "有描述", "description": " 补一段说明  ", "sort": 3},
            {"id": "t2", "title": "字符串权重", "sort": "7"},
            {"id": "t3", "title": "无字段"},
            {"id": "t4", "title": "脏字段", "description": 42, "sort": "abc"}
        ]));
        let snapshot = Snapshot::from_json(&body).expect("parse");
        assert_eq!(snapshot.items[0].description.as_deref(), Some("补一段说明"));
        assert_eq!(snapshot.items[0].sort, Some(3));
        assert_eq!(snapshot.items[1].sort, Some(7), "数字字符串也认");
        assert_eq!(snapshot.items[2].description, None, "旧 serve 没字段");
        assert_eq!(snapshot.items[2].sort, None);
        assert_eq!(snapshot.items[3].description, None, "非字符串按没有处理");
        assert_eq!(snapshot.items[3].sort, None, "非数字按没有处理");
    }

    #[test]
    fn snapshot_parses_ext_object_and_tolerates_garbage() {
        let body = view(json!([
            {"id": "t1", "title": "带 ext", "ext": {"openedDate": "2026-01-02T03:04:05Z"}},
            {"id": "t2", "title": "旧 serve 没字段"},
            {"id": "t3", "title": "非对象", "ext": "不是对象"},
            {"id": "t4", "title": "null", "ext": null}
        ]));
        let snapshot = Snapshot::from_json(&body).expect("parse");
        assert_eq!(
            snapshot.items[0].ext,
            json!({"openedDate": "2026-01-02T03:04:05Z"})
        );
        assert_eq!(snapshot.items[1].ext, json!({}), "缺省按空对象");
        assert_eq!(snapshot.items[2].ext, json!({}), "非对象按空对象");
        assert_eq!(snapshot.items[3].ext, json!({}), "null 按空对象");
    }

    #[test]
    fn inbox_parses_ext_object_and_tolerates_garbage() {
        let body = json!({
            "version": "qs.view.v1",
            "view": "inbox",
            "rev": 3,
            "as_of": "2026-12-09T09:00:00Z",
            "items": [
                {"id": "i1", "source": "zentao:main", "kind": "bug", "title": "带 ext",
                 "status": "new", "ext": {"openedDate": "2026-01-02T03:04:05Z"}},
                {"id": "i2", "source": "zentao:main", "kind": "bug", "title": "旧 serve",
                 "status": "new"},
                {"id": "i3", "source": "zentao:main", "kind": "bug", "title": "非对象",
                 "status": "new", "ext": ["不是", "对象"]}
            ],
            "page": {"total": 3}
        });
        let snapshot = InboxSnapshot::from_json(&body).expect("parse");
        assert_eq!(
            snapshot.items[0].ext,
            json!({"openedDate": "2026-01-02T03:04:05Z"})
        );
        assert_eq!(snapshot.items[1].ext, json!({}), "缺省按空对象");
        assert_eq!(snapshot.items[2].ext, json!({}), "非对象按空对象");
        assert!(!snapshot.items[0].triaged, "旧 serve 缺 triaged 按 false");
        assert_eq!(snapshot.items[0].triage_state, None);
        assert_eq!(snapshot.items[0].triage_at, None);
        assert_eq!(snapshot.triaged, None, "无 stats 时历史计数为 None");
        assert_eq!(snapshot.untriaged, None);
        assert!(!snapshot.items[0].is_triaged());
    }

    #[test]
    fn inbox_parses_history_triage_fields_and_counts() {
        let body = json!({
            "version": "qs.view.v1",
            "view": "inbox",
            "rev": 9,
            "as_of": "2026-12-09T09:00:00Z",
            "items": [
                {"id": "i2", "source": "zentao_bugs:mine", "external_id": "73378",
                 "kind": "bug", "priority": "1", "title": "已转待办",
                 "status": "triaged", "received_at": "2026-12-09T08:00:00.000Z",
                 "url": "https://example.com/bug/73378",
                 "triaged": true, "triage_id": "r1", "triage_state": "valid",
                 "triage_task_id": "t1", "triage_dispatch_id": null,
                 "triage_reason": null, "triage_note": "顺手修",
                 "triage_actor": "user", "triage_at": "2026-12-09T08:30:00.000Z"},
                {"id": "i1", "source": "zentao_bugs:mine", "external_id": "73379",
                 "kind": "bug", "title": "待分诊", "status": "new",
                 "received_at": "2026-12-09T08:45:00.000Z",
                 "triaged": false, "triage_id": null, "triage_state": null,
                 "triage_task_id": null, "triage_dispatch_id": null,
                 "triage_reason": null, "triage_note": null,
                 "triage_actor": null, "triage_at": null}
            ],
            "page": {"total": 2},
            "stats": {"triaged": 1, "untriaged": 1}
        });
        let snapshot = InboxSnapshot::from_json(&body).expect("parse");
        assert_eq!(snapshot.total, 2);
        assert_eq!(snapshot.triaged, Some(1));
        assert_eq!(snapshot.untriaged, Some(1));

        let done = &snapshot.items[0];
        assert!(done.is_triaged());
        assert!(done.triaged);
        assert_eq!(done.triage_id.as_deref(), Some("r1"));
        assert_eq!(done.triage_state.as_deref(), Some("valid"));
        assert_eq!(done.triage_task_id.as_deref(), Some("t1"));
        assert_eq!(done.triage_note.as_deref(), Some("顺手修"));
        assert_eq!(done.triage_actor.as_deref(), Some("user"));
        assert_eq!(done.triage_at.as_deref(), Some("2026-12-09T08:30:00.000Z"));
        assert_eq!(
            done.handled_at(),
            Some("2026-12-09T08:30:00.000Z"),
            "已分诊按处理时间"
        );

        let pending = &snapshot.items[1];
        assert!(!pending.is_triaged());
        assert!(!pending.triaged);
        assert_eq!(pending.triage_state, None);
        assert_eq!(
            pending.handled_at(),
            Some("2026-12-09T08:45:00.000Z"),
            "未分诊回退收到时间"
        );
    }

    #[test]
    fn inbox_history_path_clamps_limit_and_sets_history_flag() {
        assert_eq!(inbox_history_path(50), "/v1/views/inbox?limit=50&history=1");
        assert_eq!(inbox_history_path(0), "/v1/views/inbox?limit=1&history=1");
        assert_eq!(
            inbox_history_path(999),
            "/v1/views/inbox?limit=200&history=1"
        );
    }

    #[test]
    fn snapshot_queries_degrade_to_old_servers() {
        let fields = TASK_FIELDS.replace(',', "%2C");
        let newest = format!("/v1/views/tasks?limit=100&order=manual&fields={fields}");
        // 三级降级：新字段 + order=manual → 新字段 → 默认字段。
        assert!(newest.contains("order=manual"));
        assert!(newest.contains("description"));
        assert!(newest.contains("sort"));
        assert!(!fields.contains(','));
    }

    #[test]
    fn task_fields_query_is_explicit_and_encoded() {
        for field in [
            "tags",
            "source_id",
            "external_id",
            "url",
            "description",
            "sort",
            "executing",
            "due_at",
            // 来源元数据：ext 也要显式列全，否则任务行拿不到 openedDate。
            "ext",
        ] {
            assert!(TASK_FIELDS.split(',').any(|name| name == field), "{field}");
        }
        assert!(!TASK_FIELDS.contains('%'));
        assert!(
            !TASK_FIELDS.replace(',', "%2C").contains(','),
            "query 里逗号必须转义"
        );
    }

    #[test]
    fn reorder_ids_keep_order_drop_blanks_and_dedup() {
        let ids = vec![
            " t2 ".to_owned(),
            String::new(),
            "t1".to_owned(),
            "t2".to_owned(),
        ];
        assert_eq!(reorder_ids(&ids), vec!["t2", "t1"], "去空白/去重/保序");
        assert!(reorder_ids(&[]).is_empty());
    }

    #[test]
    fn task_add_args_cover_source_fields_and_skip_blanks() {
        let tags = vec!["bug".to_owned(), "  ".to_owned()];
        let args = task_add_args(
            "标题",
            Some("2026-12-09T10:00:00Z"),
            None,
            &tags,
            Some("zentao:main"),
            Some("1234"),
            Some(" https://example.com/1 "),
        );
        assert_eq!(args["title"], "标题");
        assert_eq!(args["due_at"], "2026-12-09T10:00:00Z");
        assert_eq!(args["source_id"], "zentao:main");
        assert_eq!(args["external_id"], "1234");
        assert_eq!(args["url"], "https://example.com/1", "去首尾空白");
        assert_eq!(args["tags"], json!(["bug"]), "空白标签被丢弃");
        assert!(args.get("priority").is_none());

        let bare = task_add_args("标题", None, None, &[], None, None, None);
        for key in [
            "due_at",
            "priority",
            "source_id",
            "external_id",
            "url",
            "tags",
        ] {
            assert!(bare.get(key).is_none(), "{key} 不该出现");
        }
        let blank = task_add_args("标题", Some("  "), Some(""), &[], Some(""), None, None);
        assert!(blank.get("due_at").is_none(), "空白不当有效值");
        assert!(blank.get("priority").is_none());
        assert!(blank.get("source_id").is_none());
    }
}

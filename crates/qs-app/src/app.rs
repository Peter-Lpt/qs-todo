//! CPUI 主窗：今日 / 执行 / 消息 / 回顾 / 回收站 + 数据源 / 设置，以及悬浮窗分流。
//!
//! 数据流：后台线程每 ~300ms 调 `/v1/events?since=`，seq 前进才重取快照
//! （tasks + executions）；消息（含历史）/摘要统计/集成注册表每 2s 兜底拉取。
//! GUI 只是 API 客户端：不打开数据库、不拼 SQL（ADR-0005 / ADR-0012）。
//!
//! 色板/几何统一在 `crate::theme`，组合件在 `crate::ui_kit`。

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::mpsc::{Receiver, Sender, TryRecvError, channel};
use std::time::{Duration, Instant};

use cpui::{
    Align, App, AppControl, Appearance, Color, Date, FontKind, FontSet, FontSpec, FontStack,
    FontWeight, IconName, Key, KeyCode, Mods, Rect, Shortcut, Sizing, Style, TitleBarInsets, Ui,
    Waker, Window,
};
use serde_json::Value;

use crate::client::{
    ChainSnapshot, ClientError, ExecSnapshot, GuiClient, InboxItem, InboxSnapshot,
    IntegrationTemplate, PollResult, ServeSettings, Snapshot, SourceItem, SourceTest, SummaryStats,
    TaskItem, TrashItem, TrashSnapshot,
};
use crate::pages_trigger::{self, ChainIntent, TriageChoice, TriggerState};
use crate::settings::{DefaultDue, FloatScope, GuiSettings, SortMode, ThemeChoice};
use crate::{float, settings, theme, ui_kit};

/// 后台 → UI 的更新。
enum Update {
    Snapshot(Box<Snapshot>),
    Executions(Box<ExecSnapshot>),
    Inbox(Box<InboxSnapshot>),
    Summary(Box<SummaryStats>),
    /// 看板统计：90 天窗口（今日页 4 格数字用）。
    Board(Box<SummaryStats>),
    Sources(Vec<SourceItem>),
    /// 内置集成模板目录 + 通用配置 schema（新建集成 / 通用配置区用）。
    Integrations(crate::client::IntegrationsCatalog),
    SourceSaved(Box<SourceItem>),
    /// 仅启停切换生效：替换卡片状态，不动正在打开的表单。
    SourceToggled(Box<SourceItem>),
    /// 保存/创建/启停/删除失败：`form` 为真时把原因内联回编辑/新建表单。
    SourceFailed {
        action: &'static str,
        error: String,
        form: bool,
    },
    Polled {
        id: String,
        result: std::result::Result<PollResult, String>,
    },
    /// 集成已删除（id）。
    SourceDeleted(String),
    Tested {
        id: String,
        result: std::result::Result<SourceTest, String>,
    },
    /// serve 侧行为设置（自动拉取间隔）。
    ServeSettings(ServeSettings),
    /// 回收站快照（ADR-0018）。
    Trash(Box<TrashSnapshot>),
    Chain(Box<ChainSnapshot>),
    DryRun(Value),
    ChainMessage(String),
    Error(String),
    /// 任务字段保存失败：把乐观更新回滚成 `previous`，并提示原因。
    TaskFailed {
        id: String,
        previous: Value,
        error: String,
    },
    /// 重排失败：按 `previous` 恢复快照顺序，并提示原因。
    ReorderFailed {
        previous: Vec<String>,
        error: String,
    },
}

/// 最近一次删除，用于列表下方的撤销条。
#[derive(Clone)]
struct UndoDelete {
    id: String,
    title: String,
    /// 撤销条出现时刻：8s 内有效，过时自动消失。
    at: Instant,
}

/// UI → 后台的动作。
enum Action {
    AddTask {
        title: String,
        due_at: Option<String>,
        priority: Option<String>,
        /// 逗号/空格分隔的标签已在 UI 侧拆好（空 = 无标签）。
        tags: Vec<String>,
    },
    Complete(String),
    Reopen(String),
    Postpone(String),
    /// 删除任务（行尾垃圾桶/右键菜单/⌫ 即刻软删，工具栏与 ⌘Z 可撤销）。
    Delete(String),
    /// 撤销删除（`task.restore`）。
    Restore(String),
    /// 回收站里彻底删除（`task.purge`，不可恢复）。
    Purge(String),
    SaveSource {
        id: Option<String>,
        body: Value,
    },
    /// 新建集成（建好后启用；可拉取类型紧接着拉一次）。
    CreateSource {
        body: Value,
        poll: bool,
    },
    /// 删除集成（服务端一并清游标与本机凭据）。
    DeleteSource(String),
    /// 手动拉取一次。
    Poll(String),
    TestSource(String),
    /// 改自动拉取间隔（秒，0=关闭）；serve 侧热生效。
    SaveSettings(i64),
    /// 集成通用配置 PATCH（`null` = 删除键）。
    SaveCommon(Value),
    ToggleSource {
        id: String,
        enabled: bool,
    },
    Chain(ChainIntent),
    LoadChain(String),
    /// 单字段更新任务（详情抽屉/行内标题）：`previous` 是旧值，失败时回滚乐观更新。
    UpdateTask {
        id: String,
        patch: Value,
        previous: Value,
    },
    /// 批量重排（拖拽松手）：`ids` 是目标顺序，`previous` 是重排前的快照顺序（失败回滚）。
    Reorder {
        ids: Vec<String>,
        previous: Vec<String>,
    },
}

/// 页面。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Page {
    #[default]
    Today,
    Executions,
    Inbox,
    /// 回顾：按天/周/月回看完成了什么，支持搜索（替代原「监控」页）。
    Review,
    /// 回收站（ADR-0018）：软删任务保留 30 天。
    Trash,
    /// 数据源：集成源的新建/编辑/凭据/拉取/启停（从设置里独立成页）。
    Sources,
    Settings,
    /// 触发链日志页（仅保留给 `QS_UI_AUDIT_PAGE=logs` 的审计脚本，不再出现在侧栏）。
    Logs,
}

impl Page {
    /// 审计 JSON 里的页面名，同时用于 `QS_UI_AUDIT_PAGE`。
    pub fn label(self) -> &'static str {
        match self {
            Page::Today => "today",
            Page::Executions => "executions",
            Page::Inbox => "inbox",
            Page::Review => "review",
            Page::Trash => "trash",
            Page::Sources => "sources",
            Page::Settings => "settings",
            Page::Logs => "logs",
        }
    }

    /// 环境变量里的页面名（`QS_UI_AUDIT_PAGE` / `QS_UI_HEADLESS_PAGE` 共用同一套取值）。
    pub fn from_env(value: Option<&str>) -> Page {
        match value {
            Some("executions") => Page::Executions,
            Some("inbox") => Page::Inbox,
            Some("review") | Some("monitor") => Page::Review,
            Some("trash") => Page::Trash,
            Some("sources") => Page::Sources,
            Some("settings") => Page::Settings,
            Some("logs") => Page::Logs,
            _ => Page::Today,
        }
    }
}

/// 今日页左栏的维度筛选（设计「全部 / 工作 / 个人」）。
///
/// 任务视图只给 `group_id`：有分组视为「工作」，无分组视为「个人」（收件箱）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum GroupFilter {
    #[default]
    All,
    /// 特殊页签：切到收件箱的待分诊列表（不是任务分组，`accepts` 恒 false）。
    Triage,
    Grouped,
    Ungrouped,
}

/// 消息页左栏筛选（源 / 类型；点一下切换，再点「全部」清空）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
enum InboxFilter {
    #[default]
    All,
    Source(String),
    Kind(String),
}

impl InboxFilter {
    fn is_all(&self) -> bool {
        matches!(self, InboxFilter::All)
    }

    fn is_source(&self, id: &str) -> bool {
        matches!(self, InboxFilter::Source(current) if current == id)
    }

    fn is_kind(&self, kind: &str) -> bool {
        matches!(self, InboxFilter::Kind(current) if current == kind)
    }

    fn accepts(&self, item: &InboxItem) -> bool {
        match self {
            InboxFilter::All => true,
            InboxFilter::Source(id) => &item.source == id,
            InboxFilter::Kind(kind) => &item.kind == kind,
        }
    }
}

/// 消息页顶部视图：全部（待分诊 + 历史）/ 待分诊 / 已处理。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum InboxView {
    #[default]
    All,
    Pending,
    Handled,
}

impl GroupFilter {
    fn accepts(self, item: &TaskItem) -> bool {
        match self {
            GroupFilter::All => true,
            // 待分诊页签看的是收件箱，不是任务列表。
            GroupFilter::Triage => false,
            GroupFilter::Grouped => item.group_id.is_some(),
            GroupFilter::Ungrouped => item.group_id.is_none(),
        }
    }
}

/// 执行页筛选。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum ExecFilter {
    #[default]
    All,
    Running,
    Finished,
}

/// 回顾页的时间范围：按本地日界筛选已完成任务。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum ReviewRange {
    Today,
    Yesterday,
    #[default]
    ThisWeek,
    LastWeek,
    ThisMonth,
    All,
}

impl ReviewRange {
    fn label(self) -> &'static str {
        match self {
            ReviewRange::Today => "今天",
            ReviewRange::Yesterday => "昨天",
            ReviewRange::ThisWeek => "本周",
            ReviewRange::LastWeek => "上周",
            ReviewRange::ThisMonth => "本月",
            ReviewRange::All => "全部",
        }
    }
}

/// 截止日期分组（今日页「超期 / 今日 / 无截止」）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DueBucket {
    Overdue(i64),
    Today,
    Later(i64),
    None,
}

/// UI 审计模式（供 `scripts/ui-audit.sh` 自动开窗、截图、退出并输出 JSON 反馈）。
#[derive(Debug, Clone)]
pub struct AuditConfig {
    /// 最长等待秒数（超时也退出，便于失败时给出反馈）。
    pub seconds: f32,
    /// 打开时所在页面。
    pub page: Page,
    /// 审计时自动打开的集成 id（验证 schema 表单渲染）；`None` 不打开。
    pub edit: Option<String>,
    /// 只展示设置页的某个分区（截图用：`integrations` / `triggers`，避免长页把条目挤出视口）。
    pub section: Option<String>,
    /// 审计截图用：预置一条「刚删除」记录，验证撤销条渲染。
    pub demo_undo: bool,
    /// 审计截图用：打开第一条待办的详情抽屉（验证抽屉渲染）。
    pub demo_detail: bool,
}

impl AuditConfig {
    /// 从 `QS_UI_AUDIT*` 构造；只要 `QS_UI_AUDIT` 非空即进入审计模式。
    pub fn from_env() -> Option<AuditConfig> {
        let flag = std::env::var("QS_UI_AUDIT").ok()?;
        let flag = flag.trim();
        if flag.is_empty() || flag == "0" {
            return None;
        }
        let seconds = std::env::var("QS_UI_AUDIT_SECONDS")
            .ok()
            .and_then(|value| value.trim().parse::<f32>().ok())
            .filter(|seconds| *seconds > 0.0)
            .unwrap_or(4.0);
        Some(AuditConfig {
            seconds,
            page: Self::page_from_env(),
            edit: Self::edit_from_env(),
            section: Self::section_from_env(),
            demo_undo: std::env::var("QS_UI_AUDIT_DEMO_UNDO")
                .map(|value| value.trim() != "0" && !value.trim().is_empty())
                .unwrap_or(false),
            demo_detail: std::env::var("QS_UI_AUDIT_DEMO_DETAIL")
                .map(|value| value.trim() != "0" && !value.trim().is_empty())
                .unwrap_or(false),
        })
    }

    pub fn edit_from_env() -> Option<String> {
        std::env::var("QS_UI_AUDIT_EDIT")
            .ok()
            .filter(|value| !value.trim().is_empty())
    }

    /// 设置页只展示的分区名（截图用）。
    pub fn section_from_env() -> Option<String> {
        std::env::var("QS_UI_AUDIT_SECTION")
            .ok()
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
    }

    pub fn page_from_env() -> Page {
        Page::from_env(std::env::var("QS_UI_AUDIT_PAGE").ok().as_deref())
    }
}

/// 集成 config 字段的中文名（后端 schema 只给英文键 + 中文说明，界面用中文标签 + 原键作提示）。
///
/// 未知键原样返回，避免新加的适配器字段在界面上消隐。
fn field_label(name: &str) -> &str {
    match name {
        "base_url" => "服务地址",
        "token" => "访问令牌",
        "username" => "用户名",
        "password" => "密码",
        "api_key" => "API Key",
        "project" | "project_id" => "项目",
        "execution_id" => "执行 ID",
        "sheet" => "表格链接或 ID",
        "view" => "视图",
        "range" => "数据范围",
        "module" => "模块过滤",
        "type" => "查询口径",
        "state" => "状态过滤",
        "per_page" => "每页条数",
        "limit" => "最多拉取条数",
        "timeout_ms" => "超时（毫秒）",
        "python" => "Python 解释器",
        "script" => "脚本路径",
        "title_column" => "标题列名",
        "due_column" => "截止列名",
        "status_column" => "状态列名",
        "link" => "链接列名",
        "repo" | "repository" => "仓库",
        "url" => "链接",
        "reconcile_guard" => "写回守护",
        "reconcile_mode" => "关闭后处理",
        "labels" => "标签过滤",
        "account" => "登录账号",
        "aws_pif_script" => "PIF 脚本覆盖",
        "wps_cli" => "WPS CLI 路径",
        "wps_resolve_script" => "解析脚本路径",
        other => other,
    }
}

/// 摘要行里的枚举值用短中文（长文案留给表单下拉）。
fn enum_short(value: &str) -> &str {
    match value {
        "assignedTo" => "指派给我",
        "createdBy" => "由我创建",
        "resolvedBy" => "由我解决",
        "closedBy" => "由我关闭",
        "opened" => "仅未关闭",
        "closed" => "仅已关闭",
        "unread" => "仅未读",
        other => other,
    }
}

/// 枚举值的中文显示（存进去的仍是接口取值，这里只换界面文字）。
fn option_label(value: &str) -> String {
    match value {
        "opened" => "仅未关闭（opened）".to_owned(),
        "closed" => "仅已关闭（closed）".to_owned(),
        "all" => "全部（all）".to_owned(),
        "unread" => "仅未读（unread）".to_owned(),
        "assignedTo" => "指派给我（assignedTo）".to_owned(),
        "createdBy" => "由我创建（createdBy）".to_owned(),
        "resolvedBy" => "由我解决（resolvedBy）".to_owned(),
        "closedBy" => "由我关闭（closedBy）".to_owned(),
        "user_modified" => "用户改过就跳过（user_modified）".to_owned(),
        "none" => "不守护（none）".to_owned(),
        "suggest" => "只记录建议（suggest）".to_owned(),
        "complete" => "自动完成（complete）".to_owned(),
        "ignore" => "忽略（ignore）".to_owned(),
        other => other.to_owned(),
    }
}

/// `config_schema` 里的一个字段（v1 只支持 string/integer/number/boolean/enum）。
#[derive(Debug, Clone)]
struct FieldSpec {
    name: String,
    /// schema 里的 `title`（中文名，通用配置区用它当标签；缺省回落 `name`）。
    title: String,
    kind: String,
    enum_options: Vec<String>,
    secret: bool,
    /// schema 里的 `description`（字段说明，显示在输入框下方）。
    description: String,
    /// 是否在 schema `required` 里（表单里显示星号）。
    required: bool,
    /// 通用配置字段（`x-common`）：值在「集成通用配置」里统一设，单个源表单不渲染。
    common: bool,
    /// 本机环境字段（`x-locator`，如解释器/脚本路径）：只存 machine.json，不进项目配置。
    locator: bool,
    /// schema `default`（枚举字段在旧配置缺失时回退显示，避免下拉框空白）。
    default_value: Option<String>,
}

impl FieldSpec {
    fn parse(schema: &Value) -> Vec<FieldSpec> {
        let required: Vec<&str> = schema["required"]
            .as_array()
            .map(|names| names.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        schema["properties"]
            .as_object()
            .map(|properties| {
                properties
                    .iter()
                    .map(|(name, prop)| FieldSpec {
                        name: name.clone(),
                        title: prop["title"]
                            .as_str()
                            .filter(|title| !title.is_empty())
                            .unwrap_or(name)
                            .to_owned(),
                        kind: prop["type"].as_str().unwrap_or("string").to_owned(),
                        enum_options: prop["enum"]
                            .as_array()
                            .map(|options| {
                                options
                                    .iter()
                                    .filter_map(|value| value.as_str().map(str::to_owned))
                                    .collect()
                            })
                            .unwrap_or_default(),
                        secret: prop["x-secret"].as_bool().unwrap_or(false),
                        description: prop["description"].as_str().unwrap_or("").to_owned(),
                        required: required.contains(&name.as_str()),
                        common: prop["x-common"].as_bool().unwrap_or(false),
                        locator: prop["x-locator"].as_bool().unwrap_or(false),
                        default_value: prop["default"].as_str().map(str::to_owned),
                    })
                    .collect()
            })
            .unwrap_or_default()
    }
}

/// 编辑表单（schema 驱动；敏感字段单独进 `secrets`，保存时写凭据）。
#[derive(Debug, Clone)]
struct EditForm {
    id: String,
    kind: String,
    name: String,
    fields: Vec<FieldSpec>,
    values: HashMap<String, String>,
    bools: HashMap<String, bool>,
    secrets: HashMap<String, String>,
    /// 该源是否已有已保存凭据（`has_credential`）：决定输入框显示「已保存」还是「未保存」。
    has_credential: bool,
    error: Option<String>,
}

impl EditForm {
    fn from_item(item: &SourceItem) -> Self {
        let fields = FieldSpec::parse(&item.config_schema);
        let mut values = HashMap::new();
        let mut bools = HashMap::new();
        for field in &fields {
            if field.secret {
                continue;
            }
            match field.kind.as_str() {
                "boolean" => {
                    bools.insert(
                        field.name.clone(),
                        item.config[&field.name].as_bool().unwrap_or(false),
                    );
                }
                _ => {
                    let text = match &item.config[&field.name] {
                        Value::String(text) => text.clone(),
                        Value::Null => String::new(),
                        other => other.to_string(),
                    };
                    // 旧配置里没写枚举字段时，回退到 schema 默认值（再不行取首项），
                    // 避免编辑表单里出现空白下拉框、让人以为没配。
                    let text = if text.is_empty() && !field.enum_options.is_empty() {
                        field
                            .default_value
                            .clone()
                            .filter(|value| field.enum_options.contains(value))
                            .unwrap_or_else(|| field.enum_options[0].clone())
                    } else {
                        text
                    };
                    values.insert(field.name.clone(), text);
                }
            }
        }
        EditForm {
            id: item.id.clone(),
            kind: item.kind.clone(),
            name: item.name.clone(),
            fields,
            values,
            bools,
            secrets: HashMap::new(),
            has_credential: item.has_credential,
            error: None,
        }
    }

    /// 组装 PATCH 体：`config` + 非空 `credentials`（空表示不改凭据）。
    ///
    /// 可选字段（非 required）留空时不下发：旧配置/默认值继续生效，不再被空串卡住。
    fn build(&self) -> std::result::Result<Value, String> {
        let mut config = serde_json::Map::new();
        for field in &self.fields {
            if field.secret {
                continue;
            }
            match field.kind.as_str() {
                "boolean" => {
                    config.insert(
                        field.name.clone(),
                        Value::Bool(self.bools.get(&field.name).copied().unwrap_or(false)),
                    );
                }
                "integer" | "number" => {
                    let text = self
                        .values
                        .get(&field.name)
                        .map(|text| text.trim())
                        .unwrap_or("");
                    if text.is_empty() {
                        if field.required && !field.locator {
                            return Err(format!("{} 不能为空", field_label(&field.name)));
                        }
                        continue;
                    }
                    let number: serde_json::Number = text
                        .parse::<i64>()
                        .map(serde_json::Number::from)
                        .map_err(|_| format!("{} 需要填数字", field_label(&field.name)))?;
                    config.insert(field.name.clone(), Value::Number(number));
                }
                _ => {
                    let text = self
                        .values
                        .get(&field.name)
                        .map(|text| text.trim())
                        .unwrap_or("");
                    if text.is_empty() {
                        if field.required && !field.locator {
                            return Err(format!("{} 不能为空", field_label(&field.name)));
                        }
                        continue;
                    }
                    if !field.enum_options.is_empty()
                        && !field.enum_options.iter().any(|option| option == text)
                    {
                        return Err(format!(
                            "{} 只能取 {}",
                            field_label(&field.name),
                            field.enum_options.join(" / ")
                        ));
                    }
                    config.insert(field.name.clone(), Value::String(text.to_owned()));
                }
            }
        }
        let mut credentials = serde_json::Map::new();
        for (key, value) in &self.secrets {
            if !value.trim().is_empty() {
                credentials.insert(key.clone(), Value::String(value.clone()));
            }
        }
        let mut body = serde_json::json!({
            "name": self.name,
            "config": Value::Object(config),
        });
        if !credentials.is_empty() {
            body["credentials"] = Value::Object(credentials);
        }
        Ok(body)
    }
}

/// 新建集成表单（模板驱动：schema 来自 `/v1/integrations`，不再手填 JSON）。
#[derive(Debug, Clone)]
struct NewForm {
    kind: String,
    push_only: bool,
    schema: Value,
    id: String,
    name: String,
    fields: Vec<FieldSpec>,
    values: HashMap<String, String>,
    bools: HashMap<String, bool>,
    secrets: HashMap<String, String>,
    error: Option<String>,
}

impl NewForm {
    fn from_template(template: &IntegrationTemplate) -> NewForm {
        let fields = FieldSpec::parse(&template.schema);
        let mut values = HashMap::new();
        let mut bools = HashMap::new();
        for field in &fields {
            if field.secret {
                continue;
            }
            let default = &template.defaults[&field.name];
            match field.kind.as_str() {
                "boolean" => {
                    bools.insert(field.name.clone(), default.as_bool().unwrap_or(false));
                }
                _ => {
                    let text = match default {
                        Value::String(text) => text.clone(),
                        Value::Null => String::new(),
                        other => other.to_string(),
                    };
                    values.insert(field.name.clone(), text);
                }
            }
        }
        NewForm {
            kind: template.kind.clone(),
            push_only: template.push_only,
            schema: template.schema.clone(),
            id: format!("{}:", template.kind),
            name: template.name.clone(),
            fields,
            values,
            bools,
            secrets: HashMap::new(),
            error: None,
        }
    }

    /// 组装 `POST /v1/sources` 体；类型校验/凭据拆分复用编辑表单的 `build`。
    fn build(&self) -> std::result::Result<Value, String> {
        let id = self.id.trim();
        if id.is_empty() {
            return Err("id 不能为空".to_owned());
        }
        let edit = EditForm {
            id: id.to_owned(),
            kind: self.kind.clone(),
            name: self.name.clone(),
            fields: self.fields.clone(),
            values: self.values.clone(),
            bools: self.bools.clone(),
            secrets: self.secrets.clone(),
            has_credential: false,
            error: None,
        };
        // 新建时凭据必填字段不能为空（编辑已有源时留空表示沿用已保存值）。
        for field in &self.fields {
            if field.secret
                && field.required
                && self
                    .secrets
                    .get(&field.name)
                    .map(|value| value.trim().is_empty())
                    .unwrap_or(true)
            {
                return Err(format!("{} 不能为空", field_label(&field.name)));
            }
        }
        let mut body = edit.build()?;
        body["id"] = Value::String(id.to_owned());
        body["kind"] = Value::String(self.kind.clone());
        body["config_schema"] = self.schema.clone();
        body["enabled"] = Value::Bool(false);
        if self.name.trim().is_empty() {
            body["name"] = Value::String(id.to_owned());
        }
        Ok(body)
    }
}

/// 数据源页操作反馈的语气：普通进度 / 成功 / 失败。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FlashTone {
    Info,
    Ok,
    Err,
}

/// 设置页一次点击产生的意图（闭包里只收集，闭包外统一执行）。
enum Intent {
    SaveEdit(EditForm),
    CancelEdit,
    Test(String),
    Toggle(String, bool),
    /// 打开模板选择。
    PickStart,
    PickTemplate(IntegrationTemplate),
    Poll(String),
    /// 删除集成（UI 已就地二次确认过）。
    DeleteSource(String),
    /// 自动拉取间隔改成了多少秒（0=关闭）。
    SaveSettings(i64),
    /// 集成通用配置的 PATCH 补丁（`null` = 删除该键，回落默认值）。
    SaveCommon(Value),
    Create(NewForm),
    CancelCreate,
}

/// 详情抽屉里的截止日期快捷选择（保持原日期只在原本有 due_at 时出现）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum DueEdit {
    #[default]
    None,
    Today,
    Tomorrow,
    NextWeek,
    /// 保持原日期，只改时间。
    Keep,
}

impl DueEdit {
    /// 日期选择项的展示文案（`origin` 是原 due_at，Keep 时用它的日期）。
    fn label(self, origin: Option<&str>) -> String {
        match self {
            DueEdit::None => "无截止".to_owned(),
            DueEdit::Today => "今天".to_owned(),
            DueEdit::Tomorrow => "明天".to_owned(),
            DueEdit::NextWeek => "下周".to_owned(),
            DueEdit::Keep => origin
                .and_then(|due| due.get(5..10))
                .map(|day| format!("保持 {day}"))
                .unwrap_or_else(|| "保持".to_owned()),
        }
    }

    /// 选中项对应的本地日期前缀（YYYY-MM-DD）。
    fn date(self, origin: Option<&str>) -> Option<String> {
        let today = Date::today();
        match self {
            DueEdit::None => None,
            DueEdit::Today => Some(iso_date(today)),
            DueEdit::Tomorrow => Some(iso_date(today.add_days(1))),
            DueEdit::NextWeek => Some(iso_date(today.add_days(7))),
            DueEdit::Keep => origin.and_then(|due| due.get(0..10)).map(str::to_owned),
        }
    }
}

/// 详情抽屉的表单：打开时从任务快照拷贝一份，保存成功后由快照刷新。
#[derive(Debug, Clone)]
struct DetailForm {
    /// 打开时的任务快照（算「旧值」用于失败回滚，也用于「保持原日期」）。
    origin: TaskItem,
    title: String,
    description: String,
    /// 空串 = 无优先级；否则 P0/P1/P2/P3。
    priority: String,
    due: DueEdit,
    /// `HH:MM`；保存时归一化，非法值回落 18:00。
    time: String,
    /// 空串 = 无分组。
    group_id: String,
    /// 新标签草稿；已有标签在抽屉里点选。
    new_tag: String,
    /// 描述有改动但还没保存。
    desc_dirty: bool,
    /// 抽屉第一帧把焦点给标题输入框。
    focus_title: bool,
}

impl DetailForm {
    fn from_item(item: &TaskItem) -> DetailForm {
        let prefix = item.due_at.as_deref().and_then(|due| due.get(0..10));
        let today = iso_date(Date::today());
        let tomorrow = iso_date(Date::today().add_days(1));
        let next_week = iso_date(Date::today().add_days(7));
        let due = match prefix {
            None => DueEdit::None,
            Some(day) if day == today => DueEdit::Today,
            Some(day) if day == tomorrow => DueEdit::Tomorrow,
            Some(day) if day == next_week => DueEdit::NextWeek,
            Some(_) => DueEdit::Keep,
        };
        let time = item
            .due_at
            .as_deref()
            .and_then(|due| due.get(11..16))
            .unwrap_or("18:00")
            .to_owned();
        DetailForm {
            origin: item.clone(),
            title: item.title.clone(),
            description: item.description.clone().unwrap_or_default(),
            priority: item.priority.clone().unwrap_or_default(),
            due,
            time,
            group_id: item.group_id.clone().unwrap_or_default(),
            new_tag: String::new(),
            desc_dirty: false,
            focus_title: true,
        }
    }

    /// 表单当前值对应的 `due_at`（None = 清空截止）。
    fn due_at(&self) -> Option<String> {
        let date = self.due.date(self.origin.due_at.as_deref())?;
        let time = parse_hhmm(&self.time).unwrap_or_else(|| "18:00".to_owned());
        Some(format!("{date}T{time}:00.000Z"))
    }
}

/// 拖拽时随指针携带的任务 id 列表（自定义 drag_source 载荷）。
///
/// 单行拖 = 一个 id；多选后拖其中一行 = 整批，落到别的标签组就整批换主标签。
#[derive(Debug, Clone)]
struct DragTasks(Vec<String>);

/// 「这条落到哪个标签组」：组头 = 组尾，行上 = 该行前/后。
#[derive(Debug, Clone)]
struct GroupDrop {
    ids: Vec<String>,
    /// 目标标签（空串 = 未分类）。
    tag: String,
    /// 落在哪一行之前/之后（`None` = 组尾）。
    before_id: Option<String>,
    above: bool,
}

/// 行内标题编辑（双击标题进入，Enter 保存、Esc 取消）。
#[derive(Debug, Clone)]
struct TitleEdit {
    id: String,
    text: String,
}

/// GUI 应用状态。
pub struct GuiApp {
    base_url: String,
    token: Option<String>,
    snapshot: Option<Snapshot>,
    executions: Option<ExecSnapshot>,
    inbox: Option<InboxSnapshot>,
    /// 回收站快照（ADR-0018）。
    trash: TrashSnapshot,
    /// 回收站里点了「彻底删除」待二次确认的任务 id。
    trash_confirm: Option<String>,
    summary: Option<SummaryStats>,
    /// 90 天窗口的日报统计（今日页看板）。
    board: Option<SummaryStats>,
    error: Option<String>,
    search: String,
    draft: String,
    page: Page,
    filter: GroupFilter,
    /// 今日页标签筛选（「工作」视图下的 chips；`None` = 全部标签）。
    tag_filter: Option<String>,
    exec_filter: ExecFilter,
    /// 折叠的今日页标签分组（key = 标签名，空串 = 未分类）。
    collapsed: HashMap<String, bool>,
    /// 下一帧把焦点放进今日页顶部的快速添加输入框（header「+ 新建」）。
    quick_focus: bool,
    /// 键盘选中的任务 id（多选时的锚点）。
    selected: Option<String>,
    /// 多选附加集合（锚点仍是 `selected`）：⌘ 点切换、⇧ 点按扁平顺序连续选。
    multi: BTreeSet<String>,
    /// 本帧列表的扁平顺序（⇧ 连续选与整批拖拽用；每帧渲染时写）。
    flat_order: Vec<String>,
    /// 今日页完成时间线：今天分节是否展开全部（默认只显示前 10 条）。
    done_today_expanded: bool,
    /// 多选批量条：`Some` = 标签挑选面板打开（内容是新建标签的草稿输入）。
    batch_tags: Option<String>,
    /// 行内标签输入框的上帧矩形（和 `tag_edit_strip_rect` 一起判断「点在外面」）。
    tag_edit_rect: Option<Rect>,
    /// 行内标签挑选条的上帧矩形。
    tag_edit_strip_rect: Option<Rect>,
    /// 本帧是否画到了正在编辑标签的那一行：编辑中的任务移进折叠组时据此自动收起。
    tag_edit_seen: bool,
    /// 本会话已见过的收件箱 id：只对「刷出来的新消息」自动建待办，首帧不补历史。
    inbox_seen: Option<BTreeSet<String>>,
    /// 刚从「按时间排序」切回手动：把当前展示顺序整段写回 `task.reorder`，别跳回老顺序。
    adopt_display_order: bool,
    /// 行尾 ↑/↓ 的移动请求（(任务 id, -1 上移 / +1 下移)），渲染完统一落地。
    move_request: Option<(String, i32)>,
    /// 今日页右侧详情抽屉（非模态；`None` = 关闭）。
    detail: Option<DetailForm>,
    /// 正在行内编辑标题的任务（与详情抽屉互斥）。
    title_edit: Option<TitleEdit>,
    /// 正在行内编辑标签的任务（行尾「标签」按钮进入；`text` 是新标签草稿）。
    tag_edit: Option<TitleEdit>,
    /// 待二次确认删除的集成 id（点「删除」先就地变「确认删除」，不弹模态）。
    confirm_delete: Option<String>,
    /// 拖拽排序时指针所在的目标行（上一帧算出的插入位置，用于高亮）。
    drag_hover: Option<String>,
    /// 操作失败等一次性提示（下一帧 toast 后清空）。
    notice: Option<String>,
    /// 下一帧把焦点放进搜索框（⌘K）。
    focus_search: bool,
    /// GUI 本地偏好（主题/默认值/悬浮窗/角标），落 `~/.qs-todo/gui.json`。
    settings: GuiSettings,
    /// serve 侧行为设置（自动拉取间隔，0=关闭）。
    serve_settings: ServeSettings,
    sources: Vec<SourceItem>,
    /// 消息页左栏筛选（源 / 类型）。
    inbox_filter: InboxFilter,
    /// 消息页顶部视图：全部 / 待分诊 / 已处理。
    inbox_view: InboxView,
    /// 用户是否手动切过消息页视图；没切过时按「有待分诊→待分诊，否则全部历史」自动选。
    inbox_view_explicit: bool,
    /// 回顾页：时间范围与搜索词（本地筛选 done_history）。
    review_range: ReviewRange,
    review_query: String,
    /// 刚点了分诊、等 serve 回包的消息 id（乐观隐藏，避免 2s 轮询空窗里重复点击）。
    triage_optimistic: Vec<(String, Instant)>,
    /// 内置集成模板（`/v1/integrations`，新建集成用）。
    integrations: Vec<IntegrationTemplate>,
    /// 集成通用配置的 schema / 默认值（ADR-0020；`/v1/integrations` 顶部字段）。
    common_schema: Value,
    common_defaults: Value,
    /// 通用配置的编辑草稿（键 → 输入框文本）；保存后由服务端回包重填。
    common_draft: HashMap<String, String>,
    /// 通用配置保存失败的一次性提示（数字解析/服务端校验）。
    common_error: Option<String>,
    /// 是否正在选模板。
    picking: bool,
    /// 正在展开图标选择网格的来源 id（CPUI 0.1.4 无浮层，用内嵌网格）。
    icon_picker_for: Option<String>,
    /// 数据源页操作反馈（拉取/保存/启停/删除）。
    source_message: Option<(String, FlashTone)>,
    /// 保存/创建请求在途：按钮显示 loading 并禁用，避免重复提交。
    saving_source: bool,
    editing: Option<EditForm>,
    creating: Option<NewForm>,
    test_message: Option<(String, bool, String)>,
    /// 触发链（触发器/日志/分诊/派发）UI 状态与待提交草稿。
    chain: TriggerState,
    worker: Option<(Sender<Action>, Receiver<Update>)>,
    audit: Option<AuditConfig>,
    started: Instant,
    frames: u64,
    audit_reported: bool,
    /// 悬浮窗状态与可见性（`FloatState` 只有模式/草稿，可见性留在主窗）。
    float: float::FloatState,
    /// 悬浮窗这次运行里是否真的开出来过（用来识别「用户自己关了」，别下次数据变化又冒出来）。
    float_shown: bool,
    /// 最近一次删除的任务（撤销条用；一次只留一条，新删除覆盖）。
    undo_delete: Option<UndoDelete>,
    /// 菜单栏托盘（cpui-desktop 跨平台实现；首次 update 时创建）。
    tray: Option<cpui_desktop::Tray>,
    /// 菜单栏图标 tooltip 已显示的待办数（变化才更新）。
    tray_tooltip: Option<usize>,
    /// 托盘菜单里「悬浮窗」勾选态上次渲染的值（变化才重设菜单）。
    tray_float_checked: Option<bool>,
    /// 主窗最后的位置/尺寸（打开悬浮窗时贴着主窗摆）。
    main_position: Option<(f32, f32)>,
    main_size: (f32, f32),
    booted: bool,
    /// 无窗口截图：`ui()` 直接画悬浮窗（不依赖真实窗口 id）。
    headless_float: bool,
}

impl Default for GuiApp {
    fn default() -> GuiApp {
        GuiApp::new()
    }
}

impl GuiApp {
    /// 从环境变量构造：`QS_SERVER` / `QS_TOKEN` / `QS_UI_AUDIT*`。
    pub fn new() -> GuiApp {
        let server = std::env::var("QS_SERVER")
            .ok()
            .filter(|server| !server.trim().is_empty())
            .unwrap_or_else(project_server_url);
        let token = std::env::var("QS_TOKEN")
            .ok()
            .filter(|token| !token.trim().is_empty());
        let audit = AuditConfig::from_env();
        let mut settings = GuiSettings::load();
        // 开发/截图用：QS_GUI_DARK=1 临时强制暗色（不落盘）。
        if std::env::var("QS_GUI_DARK").is_ok_and(|value| value != "0") {
            settings.theme = ThemeChoice::Dark;
        }
        let page = audit.as_ref().map(|audit| audit.page).unwrap_or_default();
        let mut app = GuiApp {
            base_url: server,
            token,
            snapshot: None,
            executions: None,
            inbox: None,
            trash: TrashSnapshot::default(),
            trash_confirm: None,
            summary: None,
            board: None,
            error: None,
            search: String::new(),
            draft: String::new(),
            page,
            filter: GroupFilter::All,
            tag_filter: None,
            exec_filter: ExecFilter::All,
            collapsed: HashMap::new(),
            quick_focus: false,
            selected: None,
            multi: BTreeSet::new(),
            flat_order: Vec::new(),
            done_today_expanded: false,
            batch_tags: None,
            tag_edit_rect: None,
            tag_edit_strip_rect: None,
            tag_edit_seen: false,
            inbox_seen: None,
            adopt_display_order: false,
            move_request: None,
            detail: None,
            title_edit: None,
            tag_edit: None,
            confirm_delete: None,
            drag_hover: None,
            notice: None,
            focus_search: false,
            settings,
            serve_settings: ServeSettings::default(),
            sources: Vec::new(),
            inbox_filter: InboxFilter::All,
            inbox_view: InboxView::default(),
            inbox_view_explicit: false,
            review_range: ReviewRange::default(),
            review_query: String::new(),
            triage_optimistic: Vec::new(),
            integrations: Vec::new(),
            common_schema: Value::Null,
            common_defaults: Value::Null,
            common_draft: HashMap::new(),
            common_error: None,
            picking: false,
            icon_picker_for: None,
            source_message: None,
            saving_source: false,
            editing: None,
            creating: None,
            test_message: None,
            undo_delete: audit
                .as_ref()
                .filter(|audit| audit.demo_undo)
                .map(|_| UndoDelete {
                    id: "demo".to_owned(),
                    title: "写「用户中心」周报草稿".to_owned(),
                    at: Instant::now(),
                }),
            tray: None,
            tray_tooltip: None,
            tray_float_checked: None,
            main_position: None,
            main_size: (0.0, 0.0),
            chain: TriggerState::default(),
            worker: None,
            audit,
            started: Instant::now(),
            frames: 0,
            audit_reported: false,
            float: float::FloatState::default(),
            float_shown: false,
            booted: false,
            headless_float: false,
        };
        // 首帧前同步拉一次，避免审计截图/冷启动先闪一帧空态。
        app.load_initial();
        app
    }

    /// 无窗口渲染一帧到 PNG：给 agent/CI 看图，不打开窗口、不弹前台。
    ///
    /// 仅用于截图核对：数据由 `load_initial()` 同步拉取；`QS_UI_HEADLESS_DETAIL=1` 打开详情抽屉，
    /// `QS_UI_HEADLESS_FLOAT=1` 画悬浮窗，`QS_UI_HEADLESS_TAG_EDIT=1` 展开行内标签挑选条。
    /// 返回 PNG 路径。
    pub fn render_headless(
        path: &str,
        page: Page,
        float: bool,
        detail: bool,
    ) -> Result<(), String> {
        let mut app = GuiApp::new();
        app.audit = None;
        app.booted = true; // 跳过 macos::install（Dock/菜单栏只该在真窗口启动时装）。
        app.settings.dock_badge = false;
        app.page = page;
        app.headless_float = float;
        // 截图核对用：QS_UI_HEADLESS_CAPTURE=1 把「记一笔」输入展开。
        if float
            && std::env::var("QS_UI_HEADLESS_CAPTURE")
                .map(|value| value.trim() == "1")
                .unwrap_or(false)
        {
            app.float.capture_open = true;
        }
        // 截图核对用：QS_UI_HEADLESS_TRIAGE=1 让悬浮窗直接停在「待分诊」视图。
        if float
            && std::env::var("QS_UI_HEADLESS_TRIAGE")
                .map(|value| value.trim() == "1")
                .unwrap_or(false)
        {
            app.float.triage_only = true;
        }
        // 截图核对用：QS_UI_HEADLESS_FILTER=triage 直接切到「待分诊」页签（其它值 = 全部）。
        if std::env::var("QS_UI_HEADLESS_FILTER")
            .map(|value| value.trim() == "triage")
            .unwrap_or(false)
        {
            app.filter = GroupFilter::Triage;
        }
        // 截图核对用：QS_UI_HEADLESS_EDIT=1 打开第一个源的编辑表单（或直接给源 id）。
        if let Ok(target) = std::env::var("QS_UI_HEADLESS_EDIT") {
            let target = target.trim().to_owned();
            let picked = app.sources.iter().find(|source| {
                (target == "1" && source.id != "script:cron") || source.id == target
            });
            if let Some(source) = picked {
                app.editing = Some(EditForm::from_item(source));
            }
        }
        // 截图核对用：QS_UI_HEADLESS_CREATE=1 看模板选择器，=<kind> 直接打开该模板的新建表单。
        if let Ok(target) = std::env::var("QS_UI_HEADLESS_CREATE") {
            let target = target.trim().to_owned();
            match app
                .integrations
                .iter()
                .find(|template| target == "1" || target == "pick" || template.kind == target)
            {
                Some(template) if target == "1" => {
                    app.creating = Some(NewForm::from_template(template))
                }
                Some(template) => {
                    app.picking = target == "pick";
                    app.creating = Some(NewForm::from_template(template));
                }
                None => {}
            }
        }
        // 截图核对用：QS_UI_HEADLESS_SELECT=N 选中前 N 条未完成并展开批量条。
        if let Ok(value) = std::env::var("QS_UI_HEADLESS_SELECT") {
            let count: usize = value.trim().parse().unwrap_or(0);
            if count > 1
                && let Some(snapshot) = app.snapshot.as_ref()
            {
                let ids: Vec<String> = snapshot
                    .items
                    .iter()
                    .filter(|item| item.status != "done")
                    .take(count)
                    .map(|item| item.id.clone())
                    .collect();
                app.selected = ids.first().cloned();
                app.multi = ids.iter().cloned().collect();
                app.batch_tags = Some(String::new());
            }
        }
        // 截图核对用：QS_UI_HEADLESS_TAG_EDIT=1 打开第一条未完成任务的标签挑选条（或直接给任务 id）。
        if let Ok(target) = std::env::var("QS_UI_HEADLESS_TAG_EDIT") {
            let target = target.trim();
            let first = app.snapshot.as_ref().and_then(|snapshot| {
                snapshot
                    .items
                    .iter()
                    .find(|item| (target == "1" && item.status != "done") || item.id == target)
                    .cloned()
            });
            if let Some(item) = first {
                app.selected = Some(item.id.clone());
                app.begin_tag_edit(&item);
            }
        }
        if detail && let Some(item) = app.snapshot.as_ref().and_then(|s| s.items.first()).cloned() {
            app.selected = Some(item.id.clone());
            app.detail = Some(DetailForm::from_item(&item));
        }
        // 主窗按设计稿 A 1120×760；悬浮窗按其默认 360×420，避免 compact 阈值失真。
        // `QS_UI_HEADLESS_SIZE=1120x1400` 可拉高画布，把长页面（设置页的数据源卡片）整段拍下来。
        let mut size = if float {
            (360.0, 420.0)
        } else {
            (1120.0, 760.0)
        };
        if let Ok(raw) = std::env::var("QS_UI_HEADLESS_SIZE")
            && let Some((w, h)) = raw.split_once('x')
            && let (Ok(w), Ok(h)) = (w.trim().parse::<f32>(), h.trim().parse::<f32>())
        {
            size = (w, h);
        }
        let (width, height) = size;
        let mut target = cpui::Offscreen::new(width, height, 2.0).map_err(|e| e.to_string())?;
        let mut ctx = cpui::Context::new(cpui::Theme::light());
        for _ in 0..3 {
            let _ = ctx.frame(&mut target, &mut app);
        }
        let snapshot = target.snapshot();
        write_png(path, snapshot.width, snapshot.height, &snapshot.pixels)
    }

    /// 冷启动同步拉取首屏数据（失败则留给后台线程重试并显式离线态）。
    fn load_initial(&mut self) {
        let client = GuiClient::new(&self.base_url, self.token.clone());
        match client.snapshot() {
            Ok(snapshot) => self.snapshot = Some(snapshot),
            Err(error) => self.error = Some(error.to_string()),
        }
        self.sources = client.sources().unwrap_or_default();
        if let Ok(catalog) = client.integrations() {
            self.integrations = catalog.items;
            self.common_schema = catalog.common_schema;
            self.common_defaults = catalog.common_defaults;
        }
        if let Ok(settings) = client.settings() {
            self.serve_settings = settings;
        }
        self.reset_common_draft();
        self.executions = client.executions().ok();
        // 消息页需要待分诊 + 已处理历史；旧 serve 不支持 history 时退回仅待分诊。
        self.inbox = client
            .inbox_history_limit(100)
            .ok()
            .or_else(|| client.inbox().ok());
        self.summary = client.summary_stats().ok();
        // 看板按本地日界取，和完成时间线同一口径（ADR-0028）。
        self.board = client
            .summary_stats_days_tz(90, local_offset_minutes())
            .ok();
        self.trash = client.trash().unwrap_or_default();
        if let Ok(chain) = client.chain("limit=200") {
            self.chain.on_chain(chain);
        }
    }

    /// 审计模式：渲染若干帧、拿到快照后打印 JSON 反馈并退出。
    pub fn with_audit(mut self, audit: AuditConfig) -> GuiApp {
        self.page = audit.page;
        self.audit = Some(audit);
        self
    }

    fn send(&self, action: Action) {
        if let Some((tx, _)) = &self.worker {
            let _ = tx.send(action);
        }
    }

    // ---------------------------------------------------------------- 通用

    /// 主窗首帧：按需打开悬浮窗（审计模式不开，保证截图对象稳定）。
    fn boot(&mut self, ui: &mut Ui<'_>) {
        if self.booted {
            return;
        }
        // AppKit 只能在主线程碰：Dock 品牌图标（幂等）；托盘在 update 里由 cpui-desktop 创建。
        crate::macos::install();
        self.booted = true;
        if self.audit.is_none()
            && self.settings.float_enabled
            && !ui.is_window_open(float::window())
        {
            let size = self.settings.float_size().unwrap_or(float::DEFAULT_SIZE);
            ui.open_window(
                float::window(),
                float::options_near(ui.window_position(), ui.window_size(), size),
            );
        }
    }

    /// 审计模式每帧检查：至少 2 帧 + 时长到点后输出反馈并退出。
    /// 审计模式：前几帧自动打开第一条待办的详情抽屉（`QS_UI_AUDIT_DEMO_DETAIL=1`）。
    fn audit_seed(&mut self) {
        let Some(audit) = self.audit.clone() else {
            return;
        };
        if !audit.demo_detail || self.frames > 2 || self.detail.is_some() {
            return;
        }
        if let Some(item) = self.visible_items().first().cloned() {
            self.selected = Some(item.id.clone());
            self.detail = Some(DetailForm::from_item(&item));
        }
    }

    fn audit_tick(&mut self, ui: &mut Ui<'_>) {
        self.frames += 1;
        let Some(audit) = self.audit.clone() else {
            return;
        };
        if self.audit_reported {
            return;
        }
        let snapshot_ready = self.snapshot.is_some();
        // 固定展示满 `seconds` 再退出：给外部截图留时间窗（同时暴露离线态）。
        let finished = self.started.elapsed().as_secs_f32() >= audit.seconds && self.frames >= 2;
        if !finished {
            return;
        }
        self.audit_reported = true;
        let items = self.visible_items().len();
        let report = serde_json::json!({
            "version": "qs.ui_audit.v1",
            "frames": self.frames,
            "online": self.error.is_none() && snapshot_ready,
            "rev": self.snapshot.as_ref().map(|s| s.rev).unwrap_or(0),
            "items": items,
            "searching": !self.search.is_empty(),
            "page": self.page.label(),
            "sources": self.sources.len(),
            "triggers": self.chain.data.triggers.len(),
            "logs": self.chain.data.logs.len(),
            "triage": self.chain.data.triage.len(),
            "dispatches": self.chain.data.dispatches.len(),
            "detail": self.detail.is_some(),
            "error": self.error,
        });
        println!("{report}");
        ui.quit();
    }

    fn visible_items(&self) -> Vec<TaskItem> {
        let needle = self.search.trim().to_lowercase();
        self.snapshot
            .as_ref()
            .map(|snapshot| {
                snapshot
                    .items
                    .iter()
                    .filter(|item| {
                        let tag_matches = self
                            .tag_filter
                            .as_ref()
                            .is_none_or(|tag| item.tags.iter().any(|item_tag| item_tag == tag));
                        self.filter.accepts(item)
                            && tag_matches
                            && (needle.is_empty() || item.title.to_lowercase().contains(&needle))
                    })
                    .cloned()
                    .collect()
            })
            .unwrap_or_default()
    }

    /// 今日页完成时间线用的已完成任务（与主列表同一套搜索/标签/分组筛选）。
    fn visible_done(&self) -> Vec<TaskItem> {
        let needle = self.search.trim().to_lowercase();
        self.snapshot
            .as_ref()
            .map(|snapshot| {
                snapshot
                    .done_history
                    .iter()
                    .filter(|item| {
                        let tag_matches = self
                            .tag_filter
                            .as_ref()
                            .is_none_or(|tag| item.tags.iter().any(|item_tag| item_tag == tag));
                        self.filter.accepts(item)
                            && tag_matches
                            && (needle.is_empty() || item.title.to_lowercase().contains(&needle))
                    })
                    .cloned()
                    .collect()
            })
            .unwrap_or_default()
    }

    fn todo_count(&self) -> usize {
        self.snapshot
            .as_ref()
            .map(|snapshot| {
                snapshot
                    .items
                    .iter()
                    .filter(|item| item.status != "done")
                    .count()
            })
            .unwrap_or(0)
    }

    fn done_count(&self) -> usize {
        self.snapshot
            .as_ref()
            .map(|snapshot| {
                snapshot
                    .items
                    .iter()
                    .filter(|item| item.status == "done")
                    .count()
            })
            .unwrap_or(0)
    }

    /// 当前超期未完成数（本地日界；与今日页右栏「超期」同口径）。
    fn overdue_count(&self) -> usize {
        self.snapshot
            .as_ref()
            .map(|snapshot| {
                snapshot
                    .items
                    .iter()
                    .filter(|item| {
                        item.status != "done"
                            && matches!(
                                due_bucket(item.due_at.as_deref(), Date::today()),
                                DueBucket::Overdue(_)
                            )
                    })
                    .count()
            })
            .unwrap_or(0)
    }

    /// 今天完成的条数（本地日界）：和今日时间线/回顾页同口径，按任务的完成时刻数，
    /// 避免 reopened→done 的多次完成事件把「今日已完成」算得比时间线多。
    /// 完成历史尚未拉到（旧 serve 或首屏）时退回 90 天看板 / 7 天摘要兜底。
    fn done_today_count(&self) -> u64 {
        let today = Date::today();
        if let Some(snapshot) = self.snapshot.as_ref()
            && (snapshot.done_total > 0 || !snapshot.done_history.is_empty())
        {
            return snapshot
                .done_history
                .iter()
                .filter(|item| {
                    done_local_time(item.completed_at.as_deref())
                        .is_some_and(|(date, _)| date == today)
                })
                .count() as u64;
        }
        self.board
            .as_ref()
            .and_then(|board| board.days.first())
            .map(|day| day.done)
            .or_else(|| {
                self.summary
                    .as_ref()
                    .and_then(|summary| summary.days.first())
                    .map(|day| day.done)
            })
            .unwrap_or(0)
    }

    fn running_count(&self) -> usize {
        self.executions
            .as_ref()
            .map(|executions| {
                executions
                    .items
                    .iter()
                    .filter(|e| e.status == "running")
                    .count()
            })
            .unwrap_or(0)
    }

    fn inbox_total(&self) -> usize {
        self.inbox
            .as_ref()
            .map(|inbox| {
                inbox
                    .untriaged
                    .unwrap_or_else(|| inbox.items.iter().filter(|item| !item.is_triaged()).count())
            })
            .unwrap_or(0)
    }

    /// 今日页焦点卡取第一条运行中的执行。
    fn running_execution(&self) -> Option<&crate::client::ExecItem> {
        self.executions
            .as_ref()?
            .items
            .iter()
            .find(|execution| execution.status == "running")
    }

    fn task_title(&self, id: &str) -> Option<&str> {
        self.snapshot
            .as_ref()?
            .items
            .iter()
            .find(|item| item.id == id)
            .map(|item| item.title.as_str())
    }

    /// 页脚（今日/执行页共用）：一行小字 + 右侧提示。
    fn page_foot(ui: &mut Ui<'_>, left: &str, right: &str) {
        ui.row()
            .w_fill()
            .py(14.0)
            .gap(8.0)
            .items_center()
            .justify_between()
            .children(|ui| {
                // 两侧都截断：窗口窄时不许把页脚折成两行。
                ui.text(left)
                    .text_size(12.0)
                    .text_color(theme::text3())
                    .truncate();
                ui.text(right)
                    .text_size(11.5)
                    .text_color(theme::text3())
                    .truncate();
            });
    }

    // ---------------------------------------------------------------- 外框

    fn root(&mut self, ui: &mut Ui<'_>) {
        let insets = ui.title_bar_insets();
        let titlebar_h = insets.height.max(theme::TITLEBAR_MIN_H);
        ui.column()
            .w_fill()
            .h_fill()
            .bg(theme::bg())
            .children(|ui| {
                self.titlebar(ui, insets, titlebar_h);
                ui.separator();
                ui.row().w_fill().h_fill().children(|ui| {
                    self.sidebar(ui);
                    ui.vertical_separator();
                    ui.column()
                        .w_fill()
                        .h_fill()
                        .children(|ui| match self.page {
                            Page::Today => self.today_page(ui),
                            Page::Executions => self.executions_page(ui),
                            Page::Inbox => self.inbox_page(ui),
                            Page::Review => self.review_page(ui),
                            Page::Sources => self.sources_page(ui),
                            Page::Logs => {
                                let intents = pages_trigger::logs_page(ui, &mut self.chain);
                                for intent in intents {
                                    match intent {
                                        ChainIntent::LoadLogs { query } => {
                                            self.send(Action::LoadChain(query))
                                        }
                                        other => self.send(Action::Chain(other)),
                                    }
                                }
                            }
                            Page::Trash => self.trash_page(ui),
                            Page::Settings => self.settings_page(ui),
                        });
                });
            });
    }

    fn sidebar(&mut self, ui: &mut Ui<'_>) {
        let todo = self.todo_count();
        let executing = self.running_count();
        let inbox = self.inbox_total();
        let trash = self.trash.total;
        ui.column()
            .w(theme::SIDEBAR_W)
            .h_fill()
            .bg(theme::side())
            .px(10.0)
            .pt(6.0)
            .pb(12.0)
            .gap(1.0)
            .children(|ui| {
                ui.column()
                    .w_fill()
                    .pt(10.0)
                    .pb(6.0)
                    .px(10.0)
                    .children(|ui| ui_kit::section_label(ui, "工作台"));

                let pages = [
                    (Page::Today, IconName::Calendar, "今日", Some(todo)),
                    (
                        Page::Executions,
                        IconName::Terminal,
                        "执行",
                        Some(executing),
                    ),
                    (Page::Inbox, IconName::Inbox, "消息", Some(inbox)),
                    (Page::Review, IconName::History, "回顾", None),
                    (Page::Trash, IconName::Trash, "回收站", Some(trash)),
                ];
                for (page, icon, label, count) in pages {
                    let selected = self.page == page;
                    let response = ui_kit::nav_row(ui, icon, label, count, selected);
                    if response.clicked() && !selected {
                        self.detail = None;
                        self.page = page;
                    }
                }

                ui.column()
                    .w_fill()
                    .pt(14.0)
                    .pb(6.0)
                    .px(10.0)
                    .children(|ui| ui_kit::section_label(ui, "系统"));
                let selected = self.page == Page::Sources;
                let response = ui_kit::nav_row(ui, IconName::Database, "数据源", None, selected);
                if response.clicked() && !selected {
                    self.detail = None;
                    self.page = Page::Sources;
                }
                let selected = self.page == Page::Settings;
                let response = ui_kit::nav_row(ui, IconName::Gear, "设置", None, selected);
                if response.clicked() && !selected {
                    self.detail = None;
                    self.page = Page::Settings;
                }

                ui.spacer();
                self.sidebar_health(ui);
            });
    }

    /// 左栏底部「源健康」：真实注册表 + 启停状态点。
    fn sidebar_health(&mut self, ui: &mut Ui<'_>) {
        ui.column()
            .w_fill()
            .pt(10.0)
            .px(2.0)
            .gap(2.0)
            .children(|ui| {
                ui.separator();
                let healthy = self.sources.iter().filter(|source| source.enabled).count();
                let total = self.sources.len();
                ui.row()
                    .w_fill()
                    .pt(10.0)
                    .pb(6.0)
                    .px(8.0)
                    .items_center()
                    .children(|ui| {
                        ui_kit::section_label(ui, "源健康");
                        ui.spacer();
                        ui.text(format_args!("{healthy}/{total} 启用"))
                            .text_size(10.5)
                            .text_color(theme::text3());
                    });
                if self.sources.is_empty() {
                    ui.row().w_fill().px(8.0).children(|ui| {
                        ui.text("还没有推送源")
                            .text_size(11.5)
                            .text_color(theme::text3());
                    });
                    return;
                }
                for source in self.sources.iter().take(5) {
                    ui.row()
                        .w_fill()
                        .h(24.0)
                        .px(8.0)
                        .gap(8.0)
                        .items_center()
                        .children(|ui| {
                            let color = if source.enabled {
                                theme::green()
                            } else {
                                theme::orange()
                            };
                            ui_kit::dot(ui, color, 5.0);
                            ui.text(short_name(&source.name))
                                .text_size(11.5)
                                .text_color(theme::text2())
                                .truncate();
                            ui.spacer();
                            ui.text(&source.kind)
                                .text_size(10.5)
                                .text_color(theme::text3());
                        });
                }
            });
    }

    /// 整合标题栏（设计稿 A `.titlebar`）：左品牌 + 右侧搜索/主题/新建；拖动空白移动窗口。
    fn titlebar(&mut self, ui: &mut Ui<'_>, insets: TitleBarInsets, height: f32) {
        if ui.shortcut_pressed(cpui::Shortcut::command('k')) {
            self.focus_search = true;
        }
        let focus_search = std::mem::take(&mut self.focus_search);
        let mut quick_new = false;
        let mut toggle_theme = false;
        let mut toggle_float = false;
        ui.row()
            .w_fill()
            .h(height)
            .bg(theme::chrome())
            .drag_window()
            .children(|ui| {
                // 左：品牌区铺侧栏色，给红绿灯让位（设计里红绿灯浮在侧栏色上）。
                let mut brand = ui
                    .row()
                    .w(theme::SIDEBAR_W)
                    .h_fill()
                    .bg(theme::side())
                    .pl(insets.left + 10.0)
                    .pr(6.0)
                    .gap(7.0)
                    .items_center();
                if insets.height > 0.0 {
                    brand = brand.drag_window();
                }
                brand.children(|ui| {
                    brand_mark(ui);
                    // 品牌字：Futura 几何无衬线 + 大写 QS-TODO（OCR 可读；缺失字体自动回落）。
                    ui.text("QS-TODO")
                        .text_size(14.0)
                        .font(BRAND_FONT)
                        .font_bold()
                        .text_color(theme::text());
                });
                // 右：搜索 + 主题 + 新建（与页面留白对齐）。
                ui.row()
                    .w_fill()
                    .h_fill()
                    .pl(16.0)
                    .pr(16.0)
                    .gap(10.0)
                    .items_center()
                    .drag_window()
                    .children(|ui| {
                        ui.spacer();
                        let mut input = ui
                            .text_input(&mut self.search)
                            .placeholder("搜索待办、消息、执行…")
                            .small()
                            .w(420.0)
                            .icon(IconName::Search);
                        if focus_search {
                            input = input.autofocus();
                        }
                        input.submitted();
                        ui.text("⌘K").text_size(10.0).text_color(theme::text3());
                        if ui_kit::icon_button(
                            ui,
                            if theme::is_dark() {
                                IconName::Sun
                            } else {
                                IconName::Moon
                            },
                            "切换主题",
                        )
                        .clicked()
                        {
                            toggle_theme = true;
                        }
                        // 悬浮窗开关放在主题 icon 旁边：点了立刻开/关（不再只能去设置页找）。
                        let float_hint = if self.settings.float_enabled {
                            "隐藏悬浮窗"
                        } else {
                            "显示悬浮窗"
                        };
                        if ui_kit::icon_button(ui, IconName::FloatingWindow, float_hint).clicked() {
                            toggle_float = true;
                        }
                        if ui.button("+ 新建").primary().small().clicked() {
                            quick_new = true;
                        }
                    });
            });
        if toggle_theme {
            self.settings.theme = if theme::is_dark() {
                ThemeChoice::Light
            } else {
                ThemeChoice::Dark
            };
            self.save_settings();
        }
        if toggle_float {
            self.toggle_float(ui);
        }
        if quick_new {
            // 快速新建：不打弹窗，把焦点交给今日页顶部的输入行（回车即建）。
            self.quick_focus = true;
            self.page = Page::Today;
        }
    }

    // ---------------------------------------------------------------- 今日

    /// 待处理的收件箱条数（正在乐观隐藏的不算，点完立刻减一）。
    fn pending_triage_count(&self) -> usize {
        self.inbox
            .as_ref()
            .map(|inbox| {
                inbox
                    .items
                    .iter()
                    .filter(|item| !item.is_triaged() && !self.triage_hidden(&item.id))
                    .count()
            })
            .unwrap_or(0)
    }

    /// 待分诊页签：收件箱队列就地处理（和悬浮窗同一套动作，转今日/判无效后自动消失）。
    fn today_triage(&mut self, ui: &mut Ui<'_>, actions: &mut Vec<Action>) {
        let items: Vec<InboxItem> = self
            .inbox
            .as_ref()
            .map(|inbox| {
                inbox
                    .items
                    .iter()
                    .filter(|item| !item.is_triaged() && !self.triage_hidden(&item.id))
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        if items.is_empty() {
            ui_kit::empty_state(
                ui,
                IconName::Mail,
                "没有待分诊消息",
                "来源触发后会自动汇总到这里，处理完自动消失",
            );
            return;
        }
        ui_kit::card(ui).children(|ui| {
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    inset_hairline(ui);
                }
                ui.container(
                    Style::row()
                        .w_fill()
                        .px(12.0)
                        .py(9.0)
                        .gap(10.0)
                        .items_center(),
                )
                .hover(|style| style.bg(theme::row_hover()))
                .children(|ui| {
                    let tint = ui_kit::source_tint(&item.source);
                    ui.icon(resolved_source_icon(&self.settings, &item.source))
                        .size(12.0)
                        .text_color(tint);
                    if let Some(badge) = float::external_badge(item.external_id.as_deref()) {
                        ui_kit::chip(ui, &badge, tint, ui_kit::source_tint_bg(&item.source));
                    }
                    ui.text(&item.title).text_size(13.0).w_fill().truncate();
                    if let Some(url) = &item.url
                        && ui_kit::icon_button(ui, IconName::ExternalLink, "打开原文").clicked()
                        && !open_url(url)
                    {
                        ui.toast("打开原文失败（链接无效或浏览器不可用）");
                    }
                    if ui.button("转今日").small().link().clicked() {
                        self.mark_triage_optimistic(&item.id);
                        actions.push(Action::Chain(self.inbox_todo_intent(item)));
                    }
                    if ui_kit::icon_button(ui, IconName::Close, "判为无效").clicked() {
                        self.mark_triage_optimistic(&item.id);
                        actions.push(Action::Chain(pages_trigger::ChainIntent::Triage {
                            item_id: item.id.clone(),
                            choice: pages_trigger::TriageChoice::Invalid {
                                reason: "not_mine".to_owned(),
                                note: String::new(),
                            },
                        }));
                    }
                });
            }
        });
    }

    /// 回收站（ADR-0018）：软删任务保留 30 天，可恢复或彻底删除。
    fn trash_page(&mut self, ui: &mut Ui<'_>) {
        let items = self.trash.items.clone();
        let total = self.trash.total;
        let subtitle = if items.is_empty() {
            "已删除的待办会在这里保留 30 天".to_owned()
        } else {
            format!("{total} 条 · 保留 30 天后自动清空")
        };
        let mut actions: Vec<Action> = Vec::new();
        ui.scroll().w_fill().h_fill().children(|ui| {
            ui.column()
                .w_fill()
                .px(theme::PAD_X)
                .pb(24.0)
                .gap(theme::SECTION_GAP)
                .children(|ui| {
                    page_head(ui, "回收站", &subtitle, |ui| {
                        if !items.is_empty() && ui.button("清空回收站").small().ghost().clicked()
                        {
                            for item in &items {
                                actions.push(Action::Purge(item.id.clone()));
                            }
                        }
                    });
                    if items.is_empty() {
                        ui_kit::empty_state(
                            ui,
                            IconName::Trash,
                            "回收站是空的",
                            "列表里删除的待办会先落到这里，30 天后自动清空",
                        );
                        return;
                    }
                    ui_kit::card(ui).children(|ui| {
                        for (index, item) in items.iter().enumerate() {
                            if index > 0 {
                                inset_hairline(ui);
                            }
                            self.trash_row(ui, item, &mut actions);
                        }
                    });
                    Self::page_foot(
                        ui,
                        &format!("共 {total} 条"),
                        "恢复 = 放回列表 · 彻底删除不可撤销（30 天后自动清空）",
                    );
                });
        });
        for action in actions {
            self.send(action);
        }
    }

    /// 回收站一行：原标题 + 删除时间 + 恢复/彻底删除（删除就地二次确认）。
    fn trash_row(&mut self, ui: &mut Ui<'_>, item: &TrashItem, actions: &mut Vec<Action>) {
        let confirming = self.trash_confirm.as_deref() == Some(item.id.as_str());
        let mut restore = false;
        let mut ask_purge = false;
        let mut purge = false;
        let mut cancel = false;
        ui.container(
            Style::row()
                .w_fill()
                .px(14.0)
                .py(9.0)
                .gap(10.0)
                .items_center(),
        )
        .hover(|style| style.bg(theme::row_hover()))
        .children(|ui| {
            ui.icon(IconName::Trash)
                .size(12.0)
                .text_color(theme::text3());
            ui.text(&item.title)
                .text_size(13.0)
                .text_color(theme::text2())
                .w_fill()
                .truncate();
            for tag in item.tags.iter().take(2) {
                ui_kit::tag_chip(ui, &short_tag(tag));
            }
            ui.text(deleted_label(item.deleted_at.as_deref()))
                .text_size(11.0)
                .text_color(theme::text3())
                .w(72.0)
                .text_align(Align::End);
            if confirming {
                if ui.button("确认彻底删除").small().danger().clicked() {
                    purge = true;
                }
                if ui.button("取消").small().ghost().clicked() {
                    cancel = true;
                }
            } else {
                if ui.button("恢复").small().ghost().clicked() {
                    restore = true;
                }
                if ui_kit::icon_button(ui, IconName::Trash, "彻底删除（不可恢复）").clicked()
                {
                    ask_purge = true;
                }
            }
        });
        if restore {
            actions.push(Action::Restore(item.id.clone()));
            self.trash.items.retain(|row| row.id != item.id);
            self.trash.total = self.trash.total.saturating_sub(1);
        } else if purge {
            actions.push(Action::Purge(item.id.clone()));
            self.trash.items.retain(|row| row.id != item.id);
            self.trash.total = self.trash.total.saturating_sub(1);
            self.trash_confirm = None;
        } else if ask_purge {
            self.trash_confirm = Some(item.id.clone());
        } else if cancel {
            self.trash_confirm = None;
        }
    }

    fn today_page(&mut self, ui: &mut Ui<'_>) {
        self.tag_edit_seen = false;
        // 行内标签编辑：点在输入框/挑选条外面就收起（Esc 之外的显式取消，不再挂着不消失）。
        if self.tag_edit.is_some()
            && ui.input().pressed
            && let Some((x, y)) = ui.input().pointer
            && let Some(input_rect) = self.tag_edit_rect
        {
            let in_strip = self
                .tag_edit_strip_rect
                .is_some_and(|rect| rect.contains(x, y));
            if !input_rect.contains(x, y) && !in_strip {
                self.tag_edit = None;
                self.tag_edit_rect = None;
                self.tag_edit_strip_rect = None;
            }
        }
        let items = self.visible_items();
        // 已完成不再混在列表里：主列表只留未完成，完成项去底部时间线（ADR-0028）。
        let todo_items: Vec<TaskItem> = items
            .iter()
            .filter(|item| item.status != "done")
            .cloned()
            .collect();
        let done_items = self.visible_done();
        let today = Date::today();
        let todo = todo_items.len();
        let executing = self.running_count();
        let done_today = done_items
            .iter()
            .filter(|item| {
                done_local_time(item.completed_at.as_deref()).is_some_and(|(d, _)| d == today)
            })
            .count();
        let subtitle = format!(
            "{} · {} 条待办 · {} 个执行中",
            date_label(today),
            todo,
            executing
        );

        let mut actions: Vec<Action> = Vec::new();
        let wide = ui.window_size().0 >= theme::RAIL_MIN_WIDTH;
        // 「待分诊」是分段控件里的特殊页签：只换列表内容，不参与标签分组/拖拽。
        let triage_tab = self.filter == GroupFilter::Triage;
        // 搜索/标签筛选时列表只是子集，拖拽顺序语义不明确 → 禁用。
        let drag = self.search.trim().is_empty()
            && self.tag_filter.is_none()
            && !self.settings.sort_mode.by_time();
        let mut reordered = false;
        // 列表按「第一个标签」分组（无标签进未分类）。这就是列表内分组：
        // 不再按截止分「超期/今日/无截止」三桶（无截止桶是上一版被点名去掉的）。
        let mut groups = group_by_tag(todo_items.clone());
        // 排序模式只换展示顺序，不动 `tasks.sort`；切回手动时再把当前顺序整段写回（见下）。
        let sort_by_time = self.settings.sort_mode;
        if sort_by_time.by_time() {
            let descending = sort_by_time == SortMode::CreatedDesc;
            for (_, bucket) in groups.iter_mut() {
                bucket.sort_by(|a, b| match (source_created_at(a), source_created_at(b)) {
                    (Some(left), Some(right)) => {
                        if descending {
                            right.cmp(&left)
                        } else {
                            left.cmp(&right)
                        }
                    }
                    // 有来源创建时间的排前面；都没有就保持手动序（sort_by 是稳定排序）。
                    (Some(_), None) => std::cmp::Ordering::Less,
                    (None, Some(_)) => std::cmp::Ordering::Greater,
                    (None, None) => std::cmp::Ordering::Equal,
                });
            }
        }
        // 已完成的自动沉底、待办的自动上浮：两种排序模式都先做这一步（稳定排序）。
        for (_, bucket) in groups.iter_mut() {
            bucket.sort_by_key(|item| item.status == "done");
        }
        // ⇧ 连续选与整批拖拽都按「当前展示顺序」算，渲染前先记一份。
        self.flat_order = groups
            .iter()
            .flat_map(|(_, bucket)| bucket.iter().map(|item| item.id.clone()))
            .collect();

        ui.scroll().w_fill().h_fill().children(|ui| {
            ui.column()
                .w_fill()
                .px(theme::PAD_X)
                .pb(24.0)
                .children(|ui| {
                    let title = if triage_tab { "待分诊" } else { "今日" };
                    let subtitle = if triage_tab {
                        format!("{} · {} 条待处理（来源自动汇总）", date_label(today), self.pending_triage_count())
                    } else {
                        subtitle.clone()
                    };
                    page_head(ui, title, &subtitle, |ui| {
                        ui.column().gap(6.0).items_end().children(|ui| {
                            let triage_count = self.pending_triage_count();
                            let changed =
                                ui.segmented(&mut self.filter).small().children(|group| {
                                    group.item(GroupFilter::All, "全部");
                                    // 待分诊放在「全部」旁边：它是一条特殊队列，不是任务分组。
                                    group.item(GroupFilter::Triage, format!("待分诊 {triage_count}"));
                                    group.item(GroupFilter::Grouped, "工作");
                                    group.item(GroupFilter::Ungrouped, "个人");
                                });
                            if changed {
                                // 切视图时清掉上一个视图的标签筛选，避免筛选条件「隐形生效」。
                                self.tag_filter = None;
                            }
                            if !triage_tab {
                                self.sort_chips(ui);
                            }
                        });
                    });

                    if !triage_tab {
                        // 标签筛选：全部 + 当前任务里出现过的标签（没标签时整行自动隐藏）。
                        self.tag_filter_row(ui);
                    }

                    // 顶对齐：详情抽屉比列表高，避免列表被 row 默认的垂直居中推下去。
                    ui.row().w_fill().gap(theme::RAIL_GAP).items_start().children(|ui| {
                        ui.column().w_fill().gap(theme::SECTION_GAP).children(|ui| {
                            if triage_tab {
                                // 待分诊页签：收件箱队列，就地转待办/判无效（和悬浮窗同一套动作）。
                                self.today_triage(ui, &mut actions);
                                Self::page_foot(
                                    ui,
                                    &format!("待分诊 {} 条", self.pending_triage_count()),
                                    "点「转今日」进列表 · 点 × 判无效 · 处理完自动消失",
                                );
                            } else {
                                // 常驻快速添加：回车即建、不弹窗、不问截止（默认无截止）。
                                self.quick_add_row(ui, &mut actions);
                                self.batch_bar(ui, &mut actions);
                                self.focus_card(ui);
                                if !drag {
                                    ui.text("搜索或标签筛选时暂不支持拖拽排序")
                                        .text_size(10.5)
                                        .text_color(theme::text3());
                                }
                                reordered = self.tag_groups(ui, &mut groups, drag, &mut actions);
                                self.done_timeline(ui, &done_items, &mut actions);
                                self.undo_strip(ui, &mut actions);
                                Self::page_foot(
                                    ui,
                                    &format!("今天已完成 {done_today} · 待办 {}", self.todo_count()),
                                    "⇧连选/⌘点选 · ⌘A 全选 · L 标签 · Space 完成 · ⌫ 删除 · ⌘Z 撤销",
                                );
                            }
                        });
                        if self.detail.is_some() {
                            self.detail_panel(ui, &mut actions);
                        } else if wide {
                            self.today_rail(ui);
                        }
                    });
                });
        });

        // 编辑器所在的行没画出来（比如任务改完标签移进了折叠组）：自动收起，避免悬空状态。
        if self.tag_edit.is_some() && !self.tag_edit_seen {
            self.tag_edit = None;
            self.tag_edit_rect = None;
            self.tag_edit_strip_rect = None;
        }

        // 行尾 ↑/↓：在所属分组里和上/下一行换位（按时间排序时按钮不出现）。
        if let Some((id, delta)) = self.move_request.take() {
            for (_, bucket) in groups.iter_mut() {
                if let Some(from) = bucket.iter().position(|item| item.id == id) {
                    let to = from as i32 + delta;
                    if to >= 0 && (to as usize) < bucket.len() {
                        let task = bucket.remove(from);
                        bucket.insert(to as usize, task);
                        reordered = true;
                    }
                    break;
                }
            }
        }
        // 切回手动排序：把用户此刻看到的顺序整段写回，取消排序不会跳回旧顺序。
        if self.adopt_display_order {
            self.adopt_display_order = false;
            reordered = true;
        }
        if reordered {
            // 展示顺序 = 分组顺序（标签名序，未分类最后）内的行序。
            let mut ids: Vec<String> = groups
                .iter()
                .flat_map(|(_, bucket)| bucket.iter().map(|item| item.id.clone()))
                .collect();
            self.commit_order(&mut ids, &mut actions);
        }

        self.handle_keys(ui, &todo_items, &mut actions);
        for action in actions {
            self.send(action);
        }
    }

    /// 今日页「已完成」只保留今天；昨天及更早交给「回顾」页按天/周查看与搜索。
    fn done_timeline(&mut self, ui: &mut Ui<'_>, done: &[TaskItem], actions: &mut Vec<Action>) {
        let today = Date::today();
        let today_rows: Vec<&TaskItem> = done
            .iter()
            .filter(|item| {
                done_local_time(item.completed_at.as_deref()).is_some_and(|(date, _)| date == today)
            })
            .collect();
        let total = self.done_count();
        if today_rows.is_empty() && total == 0 {
            return;
        }
        let mut toggle_today = false;
        let mut open_review = false;
        ui.container(Style::column().w_fill().pt(16.0).gap(1.0))
            .children(|ui| {
                ui.container(Style::row().w_fill().h(1.0).bg(theme::line()));
                ui.row()
                    .w_fill()
                    .pt(8.0)
                    .pb(2.0)
                    .px(8.0)
                    .items_center()
                    .gap(8.0)
                    .children(|ui| {
                        ui_kit::section_label(ui, "已完成");
                        ui.text(format!("今天 {} 条", today_rows.len()))
                            .text_size(10.5)
                            .text_color(theme::text3());
                        ui.spacer();
                        let (_, link) = ui
                            .container(Style::row().h(22.0).px(6.0).rounded(5.0))
                            .hover(|style| style.bg(theme::hover()))
                            .children_with_response(|ui| {
                                ui.text("查看全部回顾 →")
                                    .text_size(10.5)
                                    .text_color(theme::accent());
                            });
                        if link.hovered() {
                            ui.set_cursor(cpui::CursorIcon::Pointer);
                        }
                        if link.clicked() {
                            open_review = true;
                        }
                    });
                if today_rows.is_empty() {
                    ui.row().w_fill().px(8.0).py(10.0).children(|ui| {
                        ui.text("今天还没有完成的任务；昨天与更早的完成记录在「回顾」里。")
                            .text_size(11.5)
                            .text_color(theme::text3());
                    });
                } else {
                    let head = done_day_head(
                        ui,
                        "今天",
                        &iso_date(today),
                        today_rows.len(),
                        self.done_today_expanded,
                    );
                    if self.done_today_expanded && head.clicked() {
                        toggle_today = true;
                    }
                    let limit = if self.done_today_expanded {
                        today_rows.len()
                    } else {
                        today_rows.len().min(10)
                    };
                    for item in today_rows.iter().take(limit) {
                        done_history_row(ui, item, actions);
                    }
                    if today_rows.len() > limit {
                        let rest = today_rows.len() - limit;
                        let (_, response) = ui
                            .row()
                            .w_fill()
                            .h(26.0)
                            .px(8.0)
                            .gap(6.0)
                            .items_center()
                            .rounded(6.0)
                            .hover(|style| style.bg(theme::hover()))
                            .children_with_response(|ui| {
                                ui.text(format!("今天还有 {rest} 条"))
                                    .text_size(10.5)
                                    .text_color(theme::accent());
                            });
                        if response.hovered() {
                            ui.set_cursor(cpui::CursorIcon::Pointer);
                        }
                        toggle_today = response.clicked();
                    }
                }
            });
        if toggle_today {
            self.done_today_expanded = !self.done_today_expanded;
        }
        if open_review {
            self.page = Page::Review;
            self.detail = None;
        }
    }

    /// 「工作」视图下的标签筛选条：全部 + 当前任务里出现过的标签（最多 8 个）。
    ///
    /// 标签来自任务视图的 `tags`（集成源带入），只做本地筛选，不改服务端数据。
    fn tag_filter_row(&mut self, ui: &mut Ui<'_>) {
        let mut counts: Vec<(String, usize)> = Vec::new();
        if let Some(snapshot) = &self.snapshot {
            for item in snapshot
                .items
                .iter()
                .filter(|item| self.filter.accepts(item))
            {
                for tag in &item.tags {
                    match counts.iter_mut().find(|(name, _)| name == tag) {
                        Some((_, count)) => *count += 1,
                        None => counts.push((tag.clone(), 1)),
                    }
                }
            }
        }
        if counts.is_empty() {
            self.tag_filter = None;
            return;
        }
        // 出现次数多的优先（同数按字母序，保证每帧顺序稳定），最多 8 个。
        counts.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        counts.truncate(8);
        let available: Vec<String> = counts.iter().map(|(tag, _)| tag.clone()).collect();
        if let Some(current) = self.tag_filter.as_ref()
            && !available.contains(current)
        {
            self.tag_filter = None;
        }
        let now = self.tag_filter.clone();
        // flow：标签多或窗口窄时自动换行，避免把筛选条撑出内容区。
        ui.flow()
            .w_fill()
            .gap(6.0)
            .items_center()
            .pb(10.0)
            .children(|ui| {
                ui_kit::section_label(ui, "标签");
                if tag_filter_chip(ui, "全部", now.is_none()) {
                    self.tag_filter = None;
                }
                for (tag, count) in &counts {
                    let active = now.as_deref() == Some(tag.as_str());
                    if tag_filter_chip(ui, &format!("{tag} {count}"), active) {
                        self.tag_filter = Some(tag.clone());
                    }
                }
            });
    }

    /// 排序 chips：手动 / 创建↓ / 创建↑。
    ///
    /// 按时间排序只换展示顺序、不动 `tasks.sort`；切回手动时把「当前看到的顺序」写回去，
    /// 这样取消排序不会突然跳回老的顺序（这就是创建时间排序与手动排序的相处方式）。
    fn sort_chips(&mut self, ui: &mut Ui<'_>) {
        ui.row().gap(4.0).items_center().children(|ui| {
            ui.text("排序").text_size(10.5).text_color(theme::text3());
            for mode in [
                SortMode::Manual,
                SortMode::CreatedDesc,
                SortMode::CreatedAsc,
            ] {
                let active = self.settings.sort_mode == mode;
                if tag_filter_chip(ui, mode.label(), active) && !active {
                    if mode == SortMode::Manual {
                        self.adopt_display_order = true;
                    }
                    self.settings.sort_mode = mode;
                    self.save_settings();
                }
            }
        });
    }

    /// 列表下方的撤销条：删除即刻生效，这里给一次后悔机会（再次删除会替换上一条）。
    fn undo_strip(&mut self, ui: &mut Ui<'_>, actions: &mut Vec<Action>) {
        let Some(undo) = self.undo_delete.clone() else {
            return;
        };
        const UNDO_WINDOW: Duration = Duration::from_secs(8);
        let remaining = UNDO_WINDOW.saturating_sub(undo.at.elapsed());
        if remaining.is_zero() {
            self.undo_delete = None;
            return;
        }
        // 条里没有随时间变化的文案：只在过期那一刻补一帧收起，不做 600ms 续帧。
        ui.request_repaint_after(remaining);
        let mut restore = false;
        ui.container(
            cpui::Style::row()
                .w_fill()
                .items_center()
                .gap(10.0)
                .px(12.0)
                .py(7.0)
                .rounded(8.0)
                .bg(theme::inset()),
        )
        .children(|ui| {
            ui.text("已删除").text_size(12.0).text_color(theme::text2());
            ui.text(format!("「{}」", undo.title))
                .text_size(12.0)
                .text_color(theme::text())
                .truncate();
            ui.spacer();
            ui.text("⌘Z").text_size(11.0).text_color(theme::text3());
            if ui.button("撤销").small().clicked() {
                restore = true;
            }
        });
        if restore {
            self.undo_delete = None;
            actions.push(Action::Restore(undo.id));
        }
    }

    fn focus_card(&mut self, ui: &mut Ui<'_>) {
        let Some(execution) = self.running_execution().cloned() else {
            return;
        };
        let title = execution
            .task_id
            .as_deref()
            .and_then(|id| self.task_title(id))
            .map(str::to_owned)
            .unwrap_or_else(|| "运行中的执行".to_owned());
        let runner = execution
            .runner
            .clone()
            .unwrap_or_else(|| "agent".to_owned());
        let runner_label = format!(
            "{} · {}",
            runner,
            execution
                .started_at
                .as_deref()
                .and_then(minutes_since)
                .map(relative_minutes)
                .unwrap_or_else(|| "刚刚".to_owned())
        );
        let mut open_executions = false;
        ui.row()
            .w_fill()
            .gap(0.0)
            .bg(theme::surface())
            .border(1.0, theme::line())
            .rounded(12.0)
            .overflow_hidden()
            .children(|ui| {
                ui.canvas(3.0, Sizing::FILL).paint(|painter| {
                    let (_, height) = painter.size();
                    painter.rect(Rect::new(0.0, 0.0, 3.0, height), theme::green());
                });
                ui.column()
                    .w_fill()
                    .px(16.0)
                    .py(13.0)
                    .gap(8.0)
                    .children(|ui| {
                        ui.row().w_fill().gap(10.0).items_center().children(|ui| {
                            pulse_dot(ui);
                            ui.text(&title)
                                .text_size(14.0)
                                .font_semibold()
                                .text_color(theme::text())
                                .truncate();
                            ui.spacer();
                            if ui.button("查看执行 →").link().small().clicked() {
                                open_executions = true;
                            }
                        });
                        ui.row().w_fill().gap(9.0).items_center().children(|ui| {
                            ui.text(&runner_label)
                                .text_size(12.0)
                                .text_color(theme::text2());
                            if let Some(session) = &execution.session_id {
                                ui.text("·").text_size(12.0).text_color(theme::text3());
                                ui.text(short_id(session))
                                    .text_size(12.0)
                                    .text_color(theme::text3());
                            }
                        });
                        let phase = ui.elapsed().as_secs_f32();
                        ui_kit::indeterminate(ui, phase, theme::green(), 4.0);
                    });
            });
        if open_executions {
            self.page = Page::Executions;
        }
    }

    /// 按标签分组的列表；返回本帧是否发生了组内拖拽重排。
    fn tag_groups(
        &mut self,
        ui: &mut Ui<'_>,
        groups: &mut [(String, Vec<TaskItem>)],
        drag: bool,
        actions: &mut Vec<Action>,
    ) -> bool {
        // 组间距靠调用方列的 gap：这里再插 canvas 会叠成两倍空白。
        let mut drop: Option<GroupDrop> = None;
        for (key, bucket) in groups.iter_mut() {
            if let Some(hit) = self.tag_block(ui, key, bucket, drag, actions) {
                drop = Some(hit);
            }
        }
        if let Some(drop) = drop {
            return self.apply_group_drop(groups, drop, actions);
        }
        if groups.is_empty() {
            ui_kit::empty_state(
                ui,
                IconName::CalendarCheck,
                "今天没有待办",
                "在上面输入一行回车即建；写 #标签 可直接分类。",
            );
        }
        false
    }

    /// 一个标签分组（key 空 = 未分类）；返回本帧落下的那次拖拽（组内=挪位置，跨组=换主标签）。
    fn tag_block(
        &mut self,
        ui: &mut Ui<'_>,
        key: &str,
        items: &mut [TaskItem],
        drag: bool,
        actions: &mut Vec<Action>,
    ) -> Option<GroupDrop> {
        let collapsed = self.collapsed.get(key).copied().unwrap_or(false);
        let mut toggle = false;
        let mut drop: Option<GroupDrop> = None;
        ui.column().w_fill().gap(0.0).children(|ui| {
            let (_, head) = ui
                .row()
                .w_fill()
                .h(30.0)
                .px(8.0)
                .gap(8.0)
                .items_center()
                .rounded(6.0)
                .hover(|style| style.bg(theme::hover()))
                .children_with_response(|ui| {
                    if key.is_empty() {
                        ui_kit::section_label(ui, "未分类");
                    } else {
                        ui_kit::tag_chip(ui, &short_tag(key));
                    }
                    ui.text(items.len().to_string())
                        .text_size(10.5)
                        .text_color(theme::text3());
                    ui.spacer();
                    // 组头没有图标按钮的 28 宽点击区，靠右内缩让箭头与行尾图标同一竖轴。
                    ui.row().pr(6.0).children(|ui| {
                        ui.icon(if collapsed {
                            IconName::ChevronRight
                        } else {
                            IconName::ChevronDown
                        })
                        .size(13.0)
                        .text_color(theme::text3());
                    });
                });
            if head.clicked() {
                toggle = true;
            }
            // 组头/组尾也是投放目标：拖到组头 = 归到这个组（组里没行、折叠着也能放）。
            let mut head_target = ui.drop_target::<DragTasks>(&head);
            if let Some(payload) = head_target.drop() {
                drop = Some(GroupDrop {
                    ids: payload.0,
                    tag: key.to_owned(),
                    before_id: None,
                    above: false,
                });
            }

            if collapsed {
                return;
            }
            if drag {
                // 行拖拽：单行拖它自己，多选后拖其中一行 = 整批一起走。
                // 不用 ui.reorderable：行本身要响应点击打开详情，会把它的 item 拖拽源吃掉。
                let checked = self.checked_ids();
                let mut hover: Option<String> = None;
                for item in items.iter_mut() {
                    let response = self.task_row(ui, item, actions);
                    let payload_ids =
                        if checked.len() > 1 && checked.iter().any(|id| id == &item.id) {
                            checked.clone()
                        } else {
                            vec![item.id.clone()]
                        };
                    let dragging_self = ui
                        .drag_payload::<DragTasks>()
                        .is_some_and(|payload| payload.0 == payload_ids);
                    if !dragging_self {
                        ui.drag_source(&response, || DragTasks(payload_ids.clone()));
                    }
                    // 拖拽中的行自己不接投放目标：否则松手会把自己挪到组尾。
                    let dragging_me = ui
                        .drag_payload::<DragTasks>()
                        .is_some_and(|payload| payload.0.iter().any(|id| id == &item.id));
                    if dragging_me {
                        continue;
                    }
                    let mut target = ui.drop_target::<DragTasks>(&response);
                    let relative = target.pointer_relative();
                    if relative.is_some() {
                        hover = Some(item.id.clone());
                    }
                    if let Some(payload) = target.drop() {
                        drop = Some(GroupDrop {
                            ids: payload.0,
                            tag: key.to_owned(),
                            before_id: Some(item.id.clone()),
                            above: relative.is_none_or(|(_, ry)| ry < 0.5),
                        });
                    }
                }
                self.drag_hover = if ui.is_dragging() { hover } else { None };
            } else {
                for (index, item) in items.iter().enumerate() {
                    if index > 0 {
                        inset_hairline(ui);
                    }
                    let _ = self.task_row(ui, item, actions);
                }
            }
        });
        if toggle {
            self.collapsed.insert(key.to_owned(), !collapsed);
        }
        drop
    }

    /// 落地一次拖拽：从各组摘出来 → 换主标签（目标组名）→ 插回目标位置。
    ///
    /// 组内落 = 纯挪位置；跨组落 = 顺手把第一个标签改成目标组名（空组 = 去掉第一个标签）。
    /// 返回是否改了展示顺序（调用方据此提交 `task.reorder`）。
    fn apply_group_drop(
        &mut self,
        groups: &mut [(String, Vec<TaskItem>)],
        drop: GroupDrop,
        actions: &mut Vec<Action>,
    ) -> bool {
        let mut moved: Vec<TaskItem> = Vec::new();
        for (_, bucket) in groups.iter_mut() {
            bucket.retain(|item| {
                if drop.ids.iter().any(|id| id == &item.id) {
                    moved.push(item.clone());
                    false
                } else {
                    true
                }
            });
        }
        if moved.is_empty() {
            return false;
        }
        // 主标签 = 所在分组；跨组拖动就是「拖到哪个标签组就归哪个标签」。
        for item in &mut moved {
            let previous = item.tags.clone();
            let tags = retag_for_group(&item.tags, &drop.tag);
            if tags != previous {
                item.tags = tags.clone();
                self.save_field(
                    &item.id,
                    serde_json::json!({ "tags": tags }),
                    serde_json::json!({ "tags": previous }),
                    actions,
                );
            }
        }
        // 目标组本来就在列表里（投放目标只存在于已渲染的组），插到 before_id 前/后。
        let Some((_, bucket)) = groups.iter_mut().find(|(key, _)| *key == drop.tag) else {
            return false;
        };
        let at = match &drop.before_id {
            Some(before) => bucket
                .iter()
                .position(|item| &item.id == before)
                .map(|position| if drop.above { position } else { position + 1 })
                .unwrap_or(bucket.len()),
            None => bucket.len(),
        };
        for (offset, item) in moved.into_iter().enumerate() {
            bucket.insert((at + offset).min(bucket.len()), item);
        }
        true
    }

    /// 当前多选集合（锚点在先，其余按扁平顺序）。
    fn checked_ids(&self) -> Vec<String> {
        if self.multi.is_empty() {
            return self.selected.iter().cloned().collect();
        }
        let mut ids: Vec<String> = self
            .flat_order
            .iter()
            .filter(|id| self.multi.contains(*id))
            .cloned()
            .collect();
        // 扁平顺序里找不到的（刚建/刚筛掉的）兜底补在后面。
        for id in &self.multi {
            if !ids.contains(id) {
                ids.push(id.clone());
            }
        }
        ids
    }

    /// 多选里的任务本体（从当前可见列表取，顺序按扁平顺序）。
    fn batch_items(&self) -> Vec<TaskItem> {
        let ids = self.checked_ids();
        let items = self.visible_items();
        ids.iter()
            .filter_map(|id| items.iter().find(|item| &item.id == id).cloned())
            .collect()
    }

    /// 这一行是否在多选里（含锚点）。
    fn is_checked(&self, id: &str) -> bool {
        self.multi.contains(id) || (self.multi.is_empty() && self.selected.as_deref() == Some(id))
    }

    /// ⇧ 点：把锚点到目标行之间按当前展示顺序整段选上。
    fn select_range(&mut self, target: &str) {
        let Some(anchor) = self.selected.clone() else {
            self.selected = Some(target.to_owned());
            self.multi = BTreeSet::from([target.to_owned()]);
            return;
        };
        let position = |id: &str| self.flat_order.iter().position(|known| known == id);
        let (Some(from), Some(to)) = (position(&anchor), position(target)) else {
            self.selected = Some(target.to_owned());
            self.multi = BTreeSet::from([target.to_owned()]);
            return;
        };
        let (low, high) = if from <= to { (from, to) } else { (to, from) };
        self.multi = self.flat_order[low..=high].iter().cloned().collect();
        self.selected = Some(target.to_owned());
    }

    /// ⌘ 点：切换这一行的多选状态（锚点跟着走，不打开详情）。
    fn toggle_checked(&mut self, id: &str) {
        if self.multi.len() > 1 && self.multi.contains(id) {
            self.multi.remove(id);
        } else {
            self.multi.insert(id.to_owned());
        }
        self.selected = Some(id.to_owned());
        // 选到只剩一条就收起批量标签面板，下次多选重新打开。
        if self.multi.len() <= 1 {
            self.batch_tags = None;
        }
    }

    /// 常驻快速添加：一行输入，回车即建（不弹窗、不问截止；`#标签` 直接打标签）。
    fn quick_add_row(&mut self, ui: &mut Ui<'_>, actions: &mut Vec<Action>) {
        let focus = std::mem::take(&mut self.quick_focus);
        let mut submitted = false;
        ui.row()
            .w_fill()
            .h(38.0)
            .px(10.0)
            .gap(8.0)
            .items_center()
            .rounded(9.0)
            .bg(theme::inset())
            .children(|ui| {
                ui.icon(IconName::Plus)
                    .size(13.0)
                    .text_color(theme::text3());
                let mut input = ui
                    .text_input(&mut self.draft)
                    .placeholder("添加待办，回车新建；写 #标签 顺手分类")
                    .small()
                    .w_fill();
                if focus {
                    input = input.autofocus();
                }
                if input.submitted() {
                    submitted = true;
                }
                if ui.button("添加").small().clicked() {
                    submitted = true;
                }
            });
        if submitted {
            self.submit_draft(actions);
        }
    }

    /// 把草稿行落成待办：`#标签` 拆进 tags，截止跟随「默认截止」（默认不设）。
    fn submit_draft(&mut self, actions: &mut Vec<Action>) {
        let raw = self.draft.trim().to_owned();
        if raw.is_empty() {
            return;
        }
        let tags = parse_inline_tags(&raw);
        // 整行都是标签时 strip_tag_tokens 会退回原文，不会建出空标题。
        let title = strip_tag_tokens(&raw);
        actions.push(Action::AddTask {
            title,
            due_at: default_due_at(self.settings.default_due),
            priority: self.settings.default_priority.clone(),
            tags,
        });
        self.draft.clear();
        // 连续录入：建完把焦点留在输入框（下一帧 autofocus）。
        self.quick_focus = true;
    }

    fn task_row(
        &mut self,
        ui: &mut Ui<'_>,
        item: &TaskItem,
        actions: &mut Vec<Action>,
    ) -> cpui::Response {
        let done = item.status == "done";
        let selected = self.selected.as_deref() == Some(item.id.as_str());
        let multi_checked = self.is_checked(&item.id) && !self.multi.is_empty();
        let dragging_self = ui
            .drag_payload::<DragTasks>()
            .is_some_and(|payload| payload.0.iter().any(|id| id == &item.id));
        let drop_hover = self.drag_hover.as_deref() == Some(item.id.as_str());
        let editing = self
            .title_edit
            .as_ref()
            .is_some_and(|edit| edit.id == item.id);
        let editing_tag = self
            .tag_edit
            .as_ref()
            .is_some_and(|edit| edit.id == item.id);
        let bucket = due_bucket(item.due_at.as_deref(), Date::today());
        let mut checked = done;
        let mut start_edit = false;
        let mut submit_title = false;
        let mut start_tag_edit = false;
        let mut submit_tags = false;
        // 行内标签输入的矩形（下一帧据此判断「点在外面 = 收起」）。
        let mut tag_rect: Option<Rect> = None;
        let (_, response) = ui
            .row()
            .w_fill()
            .h(theme::ROW_H)
            .px(8.0)
            .gap(10.0)
            .items_center()
            .rounded(8.0)
            .when(selected || drop_hover || multi_checked, |style| {
                style.bg(theme::accent_weak())
            })
            .when(dragging_self, |style| style.bg(theme::hover()))
            .hover(|style| style.bg(theme::row_hover()))
            .children_with_response(|ui| {
                // 行首拖拽把手（Element-UI 风格）：手动排序时显示，hover 有底色和抓手光标；
                // 实际拖拽仍由整行 drag_source 负责，图标只是可见提示（不再用 ↑/↓ 按钮）。
                if !self.settings.sort_mode.by_time() {
                    let (_, handle) = ui
                        .container(Style::row().w(14.0).h(20.0).rounded(4.0).center())
                        .hover(|style| style.bg(theme::hover()))
                        .children_with_response(|ui| {
                            ui.icon(IconName::GripVertical)
                                .size(12.0)
                                .text_color(theme::text3());
                        });
                    if handle.hovered() {
                        ui.set_cursor(cpui::CursorIcon::Grab);
                    }
                } else {
                    // 时间排序下行首留同样宽的槽位，切换排序时标题不横跳。
                    ui.container(Style::row().w(14.0).h(20.0));
                }
                if ui.checkbox(&mut checked, "").changed() {
                    actions.push(if checked {
                        Action::Complete(item.id.clone())
                    } else {
                        Action::Reopen(item.id.clone())
                    });
                }
                // 来源标识：配置了的来源图标 + 来源内编号（禅道 bugID / GitLab iid），
                // 与待分诊行同一套 `#编号` chip（去 `#` 重复、超长截断）。
                if let Some(source_id) = &item.source_id {
                    let tint = ui_kit::source_tint(source_id);
                    ui.icon(resolved_source_icon(&self.settings, source_id))
                        .size(12.0)
                        .text_color(tint);
                    if let Some(badge) = float::external_badge(item.external_id.as_deref()) {
                        ui_kit::chip(ui, &badge, tint, ui_kit::source_tint_bg(source_id));
                    }
                }
                ui_kit::dot(ui, priority_color(item.priority.as_deref()), 6.0);
                if editing {
                    // 行内标题编辑：Enter 提交、Esc 取消（由 handle_keys 处理）。
                    if let Some(edit) = self.title_edit.as_mut() {
                        submit_title = ui
                            .text_input(&mut edit.text)
                            .small()
                            .w_fill()
                            .autofocus()
                            .submitted();
                    }
                } else {
                    // 双击标题进入行内编辑；单击整行选中并打开详情抽屉（非模态）。
                    start_edit |= ui
                        .text(&item.title)
                        .text_size(13.0)
                        .text_color(if done { theme::text3() } else { theme::text() })
                        .w_fill()
                        .truncate()
                        .double_clicked();
                }
                // 标签：默认显示除主标签外的前 2 个 chip；点标签图标进入行内编辑。
                if let Some(edit) = self.tag_edit.as_mut()
                    && edit.id == item.id
                {
                    // 这里只收「新建标签」草稿；已有标签在下方挑选条里点选，立即落库。
                    let response = ui
                        .text_input(&mut edit.text)
                        .small()
                        .w(150.0)
                        .placeholder("新建标签，回车添加")
                        .autofocus()
                        .response();
                    submit_tags |= response.submitted();
                    tag_rect = Some(response.rect());
                } else {
                    // 第一个标签就是所在分组名，行里只显示其余标签，避免和组头重复。
                    for tag in item.tags.iter().skip(1).take(2) {
                        ui_kit::tag_chip(ui, &short_tag(tag));
                    }
                    if ui_kit::icon_button(ui, IconName::Tag, "加标签（L）").clicked() {
                        start_tag_edit = true;
                    }
                }
                if item.executing {
                    ui_kit::chip(ui, "运行中", theme::green(), theme::green_bg());
                }
                if item.group_id.is_some() {
                    ui_kit::chip(ui, "分组", theme::purple(), theme::purple_bg());
                }
                // 来源创建时间（禅道 openedDate）：外部任务的「什么时候提的」。
                if let Some(created) = source_created_at(item) {
                    let short = created.get(5..10).unwrap_or_default();
                    ui.text(format!("创建 {short}"))
                        .text_size(10.5)
                        .text_color(theme::text3());
                }
                // 行尾操作区：全部固定宽度、右对齐，缺的项留空槽位 —— 每行的图标列必须对齐。
                // 原文链接：来源消息带入的 url，点一下用系统浏览器打开。
                ui.container(Style::row().w(24.0).h(22.0).center())
                    .children(|ui| {
                        if let Some(url) = &item.url
                            && ui_kit::icon_button(ui, IconName::ExternalLink, "打开原文").clicked()
                            && !open_url(url)
                        {
                            ui.toast("打开原文失败（链接无效或浏览器不可用）");
                        }
                    });
                ui.text(due_text(bucket))
                    .text_size(11.5)
                    .text_color(theme::text2())
                    .w(60.0)
                    .text_align(Align::End);
                // 行尾垃圾桶：一点即软删，下方撤销条 + ⌘Z 兜底（不用再走右键+确认框）。
                if ui_kit::icon_button(ui, IconName::Trash, "删除（⌘Z 可撤销）").clicked()
                {
                    self.undo_delete = Some(UndoDelete {
                        id: item.id.clone(),
                        title: item.title.clone(),
                        at: Instant::now(),
                    });
                    self.selected = None;
                    actions.push(Action::Delete(item.id.clone()));
                }
            });
        // 行内标签挑选条：输入框下方展开已有标签；点 chip 立即落库，编辑器保留可连续点选。
        // 任务改完标签可能换组/移进折叠组，所以每帧重新记矩形、并记「本帧画到过」。
        if editing_tag {
            self.tag_edit_seen = true;
            let strip_rect = self.tag_picker_strip(ui, item, actions);
            if self
                .tag_edit
                .as_ref()
                .is_some_and(|edit| edit.id == item.id)
            {
                self.tag_edit_rect = tag_rect;
                self.tag_edit_strip_rect = strip_rect;
            } else {
                self.tag_edit_rect = None;
                self.tag_edit_strip_rect = None;
            }
        }
        // 行内输入框回车：把新标签追加到当前任务（不覆盖已点的已有标签）。
        let mut added_tags: Vec<String> = Vec::new();
        if submit_tags && let Some(edit) = self.tag_edit.as_mut() {
            added_tags = parse_tags_input(&edit.text);
            edit.text.clear();
        }
        if !added_tags.is_empty() {
            let tags = append_tags(&item.tags, &added_tags);
            if tags != item.tags {
                let patch = serde_json::json!({ "tags": tags });
                let previous = serde_json::json!({ "tags": item.tags });
                self.save_field(&item.id, patch, previous, actions);
            }
        }
        if start_edit {
            self.title_edit = Some(TitleEdit {
                id: item.id.clone(),
                text: item.title.clone(),
            });
            // 双击标题是「就地改名」，不再同时留着抽屉，避免两处输入框抢焦点。
            self.detail = None;
            self.tag_edit = None;
            self.tag_edit_rect = None;
            self.tag_edit_strip_rect = None;
        } else if start_tag_edit {
            if self.checked_ids().len() > 1 && self.is_checked(&item.id) {
                // 多选时点行尾标签图标：打开批量条里的标签挑选面板。
                self.batch_tags = Some(String::new());
                self.tag_edit = None;
                self.tag_edit_rect = None;
                self.tag_edit_strip_rect = None;
            } else {
                self.multi.clear();
                self.selected = Some(item.id.clone());
                self.begin_tag_edit(item);
            }
        } else if response.clicked() {
            // 普通点 = 单选并开详情；⌘ 点 = 切换多选；⇧ 点 = 锚点到这行整段选。
            let command = ui.input().command;
            let shift = ui.input().shift;
            if command {
                self.toggle_checked(&item.id);
            } else if shift {
                self.select_range(&item.id);
            } else {
                self.multi.clear();
                self.selected = Some(item.id.clone());
                self.batch_tags = None;
                self.open_detail(item, actions);
            }
        }
        if submit_title && let Some(edit) = self.title_edit.take() {
            let title = edit.text.trim().to_owned();
            if !title.is_empty() && title != item.title {
                let patch = serde_json::json!({ "title": title });
                let previous = serde_json::json!({ "title": item.title });
                self.save_field(&item.id, patch, previous, actions);
            }
        }
        // 右键菜单：完成/重开、推迟、删除（issue5 之前没有任何删除入口）。
        let menu = ui.context_menu(&response).children(|ui| {
            let mut chosen: Option<Action> = None;
            let toggle = if done { "重新打开" } else { "完成" };
            if ui.menu_item(toggle).clicked() {
                chosen = Some(if done {
                    Action::Reopen(item.id.clone())
                } else {
                    Action::Complete(item.id.clone())
                });
            }
            if ui.menu_item("推迟到明天").clicked() {
                chosen = Some(Action::Postpone(item.id.clone()));
            }
            if ui.menu_item("编辑标题").clicked() {
                self.title_edit = Some(TitleEdit {
                    id: item.id.clone(),
                    text: item.title.clone(),
                });
            }
            if ui.menu_item("查看详情").clicked() {
                self.selected = Some(item.id.clone());
                self.open_detail(item, actions);
            }
            ui.menu_separator();
            if ui.menu_item("删除待办").danger().clicked() {
                self.undo_delete = Some(UndoDelete {
                    id: item.id.clone(),
                    title: item.title.clone(),
                    at: Instant::now(),
                });
                self.selected = None;
                chosen = Some(Action::Delete(item.id.clone()));
            }
            chosen
        });
        if let Some(Some(action)) = menu {
            actions.push(action);
        }
        response
    }

    /// 打开详情抽屉；若抽屉里还有没保存的描述，先落库再切换（失败由全局提示兜底）。
    fn open_detail(&mut self, item: &TaskItem, actions: &mut Vec<Action>) {
        if self
            .detail
            .as_ref()
            .is_some_and(|form| form.origin.id == item.id)
        {
            return;
        }
        self.save_detail_description(actions);
        self.title_edit = None;
        self.detail = Some(DetailForm::from_item(item));
    }

    /// 单字段保存：先乐观合到本地快照，再交给后台；失败由 `Update::TaskFailed` 回滚。
    /// 多选批量条：已选 N 条时出现；标签面板可点选已有标签、输入新标签，另可整批完成/取消。
    fn batch_bar(&mut self, ui: &mut Ui<'_>, actions: &mut Vec<Action>) {
        let ids = self.checked_ids();
        if ids.len() <= 1 {
            self.batch_tags = None;
            return;
        }
        let selected = self.batch_items();
        let candidates = self.tag_candidates(&[]);
        let tags_open = self.batch_tags.is_some();
        let mut toggle_tags = false;
        let mut picked: Option<String> = None;
        let mut add_new = false;
        let mut complete = false;
        let mut cancel = false;
        ui.container(
            Style::column()
                .w_fill()
                .rounded(9.0)
                .bg(theme::accent_weak()),
        )
        .children(|ui| {
            ui.row()
                .w_fill()
                .h(40.0)
                .px(10.0)
                .gap(8.0)
                .items_center()
                .children(|ui| {
                    ui.text(format!("已选 {} 条", ids.len()))
                        .text_size(12.0)
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme::accent());
                    if tags_open {
                        ui.text("点已有标签即加/去掉 · 首个标签决定分组")
                            .text_size(10.0)
                            .text_color(theme::text3())
                            .truncate();
                    }
                    ui.spacer();
                    if ui
                        .button(if tags_open { "收起标签" } else { "标签" })
                        .small()
                        .clicked()
                    {
                        toggle_tags = true;
                    }
                    if ui.button("标记完成").small().ghost().clicked() {
                        complete = true;
                    }
                    if ui.button("取消").small().ghost().clicked() {
                        cancel = true;
                    }
                });
            if let Some(buffer) = self.batch_tags.as_mut() {
                ui.container(Style::column().w_fill().px(10.0).pb(10.0).gap(6.0))
                    .children(|ui| {
                        if candidates.is_empty() {
                            ui.text("还没有已有标签，在下面输入新标签后回车。")
                                .text_size(10.5)
                                .text_color(theme::text3());
                        } else {
                            ui.flow().w_fill().gap(5.0).items_center().children(|ui| {
                                for tag in &candidates {
                                    let hit = selected
                                        .iter()
                                        .filter(|item| {
                                            item.tags.iter().any(|existing| existing == tag)
                                        })
                                        .count();
                                    let state = tag_pick_state(hit, selected.len());
                                    if ui_kit::tag_pick_chip(ui, &short_tag(tag), state).clicked() {
                                        picked = Some(tag.clone());
                                    }
                                }
                            });
                        }
                        let response = ui
                            .text_input(buffer)
                            .small()
                            .w(320.0)
                            .placeholder("新建标签，回车追加到整批（空格/逗号分隔）")
                            .autofocus()
                            .response();
                        add_new = response.submitted();
                    });
            }
        });
        if toggle_tags {
            self.batch_tags = if tags_open { None } else { Some(String::new()) };
        } else if let Some(tag) = picked {
            self.batch_toggle_tag(&selected, &tag, actions);
        } else if add_new {
            let raw = self
                .batch_tags
                .as_mut()
                .map(std::mem::take)
                .unwrap_or_default();
            let added = parse_tags_input(&raw);
            if !added.is_empty() {
                self.batch_add_new_tags(&selected, &added, actions);
            }
        }
        if cancel {
            self.batch_tags = None;
            self.multi.clear();
            self.selected = None;
        }
        if complete {
            for id in ids {
                actions.push(Action::Complete(id));
            }
            self.batch_tags = None;
            self.multi.clear();
            self.selected = None;
        }
    }

    /// 批量点选一个已有标签：整批都有就全部去掉，否则全部补上（保留各自原有顺序）。
    fn batch_toggle_tag(&mut self, selected: &[TaskItem], tag: &str, actions: &mut Vec<Action>) {
        let all = !selected.is_empty()
            && selected
                .iter()
                .all(|item| item.tags.iter().any(|existing| existing == tag));
        for target in selected {
            let tags = if all {
                target
                    .tags
                    .iter()
                    .filter(|existing| existing.as_str() != tag)
                    .cloned()
                    .collect::<Vec<_>>()
            } else {
                append_tags(&target.tags, &[tag.to_owned()])
            };
            if tags != target.tags {
                self.save_field(
                    &target.id,
                    serde_json::json!({ "tags": tags }),
                    serde_json::json!({ "tags": target.tags }),
                    actions,
                );
            }
        }
    }

    /// 批量追加新标签（输入框回车）：保留每条原有标签，只补新标签去重。
    fn batch_add_new_tags(
        &mut self,
        selected: &[TaskItem],
        added: &[String],
        actions: &mut Vec<Action>,
    ) {
        for target in selected {
            let tags = append_tags(&target.tags, added);
            if tags != target.tags {
                self.save_field(
                    &target.id,
                    serde_json::json!({ "tags": tags }),
                    serde_json::json!({ "tags": target.tags }),
                    actions,
                );
            }
        }
    }

    /// 行内标签挑选条：已有标签点选（首个带「主」标记）；返回整条矩形供「点外面收起」判定。
    fn tag_picker_strip(
        &mut self,
        ui: &mut Ui<'_>,
        item: &TaskItem,
        actions: &mut Vec<Action>,
    ) -> Option<Rect> {
        let candidates = self.tag_candidates(&item.tags);
        let mut picked: Option<String> = None;
        let mut done = false;
        let (_, strip) = ui
            .container(Style::column().w_fill().px(8.0).pt(2.0).pb(8.0).gap(6.0))
            .children_with_response(|ui| {
                ui.row().w_fill().items_center().gap(8.0).children(|ui| {
                    ui_kit::section_label(ui, "已有标签");
                    ui.text("点一下加/去掉；首个标签决定分组")
                        .text_size(10.0)
                        .text_color(theme::text3());
                    ui.spacer();
                    if ui.button("完成").small().ghost().clicked() {
                        done = true;
                    }
                });
                if candidates.is_empty() {
                    ui.text("还没有已有标签，在行内输入框键入新标签后回车即可创建。")
                        .text_size(10.5)
                        .text_color(theme::text3());
                } else {
                    ui.flow().w_fill().gap(5.0).items_center().children(|ui| {
                        for tag in &candidates {
                            let selected = item.tags.iter().any(|existing| existing == tag);
                            let primary = item.tags.first().is_some_and(|first| first == tag);
                            let label = if primary {
                                format!("主 · {}", short_tag(tag))
                            } else {
                                short_tag(tag)
                            };
                            let state = if selected {
                                ui_kit::TagPickState::On
                            } else {
                                ui_kit::TagPickState::Off
                            };
                            if ui_kit::tag_pick_chip(ui, &label, state).clicked() {
                                picked = Some(tag.clone());
                            }
                        }
                    });
                }
            });
        if let Some(tag) = picked {
            let previous = item.tags.clone();
            let tags = toggle_tag(&previous, &tag);
            if tags != previous {
                self.save_field(
                    &item.id,
                    serde_json::json!({ "tags": tags }),
                    serde_json::json!({ "tags": previous }),
                    actions,
                );
            }
        }
        if done {
            self.tag_edit = None;
            self.tag_edit_rect = None;
            self.tag_edit_strip_rect = None;
            return None;
        }
        Some(strip.rect())
    }

    /// 标签挑选候选：当前标签按原顺序在前，其余按全库使用次数降序、同频按名字。
    fn tag_candidates(&self, current: &[String]) -> Vec<String> {
        let mut counts: BTreeMap<String, usize> = BTreeMap::new();
        if let Some(snapshot) = &self.snapshot {
            for item in &snapshot.items {
                for tag in &item.tags {
                    *counts.entry(tag.clone()).or_default() += 1;
                }
            }
        }
        let mut rest: Vec<(String, usize)> = counts.into_iter().collect();
        rest.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        let mut candidates: Vec<String> = current.to_vec();
        for (tag, _) in rest {
            if !candidates.contains(&tag) {
                candidates.push(tag);
            }
        }
        candidates
    }

    /// 进入行内标签编辑：输入框只收新标签草稿，已有标签在下方挑选条里点选。
    fn begin_tag_edit(&mut self, item: &TaskItem) {
        self.tag_edit = Some(TitleEdit {
            id: item.id.clone(),
            text: String::new(),
        });
        self.tag_edit_seen = true;
        self.tag_edit_rect = None;
        self.tag_edit_strip_rect = None;
        self.batch_tags = None;
        self.detail = None;
    }

    fn save_field(&mut self, id: &str, patch: Value, previous: Value, actions: &mut Vec<Action>) {
        if let Some(snapshot) = self.snapshot.as_mut()
            && let Some(item) = snapshot.items.iter_mut().find(|item| item.id == id)
        {
            apply_task_patch(item, &patch);
        }
        actions.push(Action::UpdateTask {
            id: id.to_owned(),
            patch,
            previous,
        });
    }

    /// 拼全局顺序并乐观重排快照：展示顺序 + 未显示任务保持原相对顺序（供 task.reorder）。
    fn commit_order(&mut self, ids: &mut Vec<String>, actions: &mut Vec<Action>) {
        let Some(snapshot) = self.snapshot.as_mut() else {
            return;
        };
        let previous: Vec<String> = snapshot.items.iter().map(|item| item.id.clone()).collect();
        for id in &previous {
            if !ids.contains(id) {
                ids.push(id.clone());
            }
        }
        if previous == *ids {
            return;
        }
        let order = ids.clone();
        snapshot.items.sort_by_key(|item| {
            order
                .iter()
                .position(|id| id == &item.id)
                .unwrap_or(usize::MAX)
        });
        actions.push(Action::Reorder {
            ids: order,
            previous,
        });
    }

    /// 重排失败时按旧 id 顺序恢复快照（乐观更新的回滚）。
    fn restore_order(&mut self, previous: &[String]) {
        if let Some(snapshot) = self.snapshot.as_mut() {
            snapshot.items.sort_by_key(|item| {
                previous
                    .iter()
                    .position(|id| id == &item.id)
                    .unwrap_or(usize::MAX)
            });
        }
    }

    /// 关闭详情抽屉：描述有改动时先保存（抽屉立即关，失败只 toast 不阻塞）。
    fn close_detail(&mut self, actions: &mut Vec<Action>) {
        self.save_detail_description(actions);
        self.detail = None;
    }

    /// 抽屉里未保存的描述 → `task.update description`。
    fn save_detail_description(&mut self, actions: &mut Vec<Action>) {
        let Some(form) = self.detail.as_ref() else {
            return;
        };
        if !form.desc_dirty {
            return;
        }
        let text = form.description.trim_end().to_owned();
        let description = (!text.is_empty()).then(|| Value::String(text.clone()));
        let patch = serde_json::json!({ "description": description });
        let previous = previous_patch(&form.origin, &patch);
        let id = form.origin.id.clone();
        if let Some(form) = self.detail.as_mut() {
            form.desc_dirty = false;
        }
        self.save_field(&id, patch, previous, actions);
    }

    /// 键盘导航：↑↓ 选中、Enter 完成/重开、Esc 取消。
    /// 键盘导航：↑↓ 选中、Enter 详情、E 改标题、Space 完成/重开、Esc 关闭/取消。
    ///
    /// 文本框聚焦时 CPUI 会 claim Enter/Space/↑↓，这里读不到，不会误触列表快捷键。
    fn handle_keys(&mut self, ui: &mut Ui<'_>, items: &[TaskItem], actions: &mut Vec<Action>) {
        // Esc 的优先级：行内标签编辑 > 行内标题编辑 > 详情抽屉 > 清空选中。
        if ui.key_pressed(Key::Escape) {
            if self.batch_tags.is_some() {
                self.batch_tags = None;
                return;
            }
            if self.tag_edit.is_some() {
                self.tag_edit = None;
                self.tag_edit_rect = None;
                self.tag_edit_strip_rect = None;
                return;
            }
            if self.title_edit.is_some() {
                self.title_edit = None;
                return;
            }
            if self.detail.is_some() {
                self.close_detail(actions);
                return;
            }
            self.selected = None;
            self.multi.clear();
            return;
        }
        // 抽屉/行内编辑/批量条打开时不抢列表的 ↑↓/Enter/Space（输入框自己处理编辑键）。
        if self.detail.is_some()
            || self.title_edit.is_some()
            || self.tag_edit.is_some()
            || self.batch_tags.is_some()
        {
            return;
        }
        let ids: Vec<String> = items.iter().map(|item| item.id.clone()).collect();
        if ids.is_empty() {
            return;
        }
        let mut index = self
            .selected
            .as_ref()
            .and_then(|selected| ids.iter().position(|id| id == selected));
        if ui.key_pressed(Key::Down) {
            index = Some(match index {
                Some(position) => (position + 1).min(ids.len() - 1),
                None => 0,
            });
        }
        if ui.key_pressed(Key::Up) {
            index = Some(match index {
                Some(0) | None => 0,
                Some(position) => position - 1,
            });
        }
        if let Some(index) = index {
            self.selected = Some(ids[index].clone());
        }
        let selected_item = self
            .selected
            .as_ref()
            .and_then(|selected| items.iter().find(|item| &item.id == selected))
            .cloned();
        // Enter 打开详情（完成/重开改到 Space，避免和「看详情」抢同一个键）。
        if ui.key_pressed(Key::Enter)
            && let Some(item) = &selected_item
        {
            self.open_detail(item, actions);
        }
        // E 行内改标题。
        if ui.shortcut_pressed(Shortcut::new('e'))
            && let Some(item) = &selected_item
        {
            self.title_edit = Some(TitleEdit {
                id: item.id.clone(),
                text: item.title.clone(),
            });
        }
        // ⌥↑/⌥↓：选中行在分组内上移/下移（切到「按创建时间」排序时不做，避免和排序打架）。
        if !self.settings.sort_mode.by_time() {
            let alt_up = ui.shortcut_pressed(Shortcut {
                key: KeyCode::Named(Key::Up),
                mods: Mods {
                    alt: true,
                    ..Mods::default()
                },
            });
            let alt_down = ui.shortcut_pressed(Shortcut {
                key: KeyCode::Named(Key::Down),
                mods: Mods {
                    alt: true,
                    ..Mods::default()
                },
            });
            if (alt_up || alt_down) && self.multi.is_empty() {
                if let Some(id) = self.selected.clone() {
                    self.move_request = Some((id, if alt_up { -1 } else { 1 }));
                }
                return;
            }
        }
        // ⌘A 全选（配合 ⌘ 点/⇧ 点做批量改标签、批量拖拽）。
        if ui.shortcut_pressed(Shortcut::new('a')) {
            self.multi = ids.iter().cloned().collect();
            return;
        }
        // L 行内改标签（空格分隔；留空即清空）；多选时对整批生效。
        if ui.shortcut_pressed(Shortcut::new('l'))
            && let Some(item) = selected_item.clone()
        {
            if self.checked_ids().len() > 1 {
                // 多选直接进批量条，不再只改当前这一行。
                self.batch_tags = Some(String::new());
            } else {
                self.begin_tag_edit(&item);
            }
        }
        // Space 完成/重开。
        if ui.key_pressed(Key::Space)
            && let Some(item) = &selected_item
        {
            actions.push(if item.status == "done" {
                Action::Reopen(item.id.clone())
            } else {
                Action::Complete(item.id.clone())
            });
        }
        // ⌫/⌦ 删除选中项（即刻软删，可撤销）；⌘Z 撤销最近一次删除。
        if (ui.key_pressed(Key::Backspace) || ui.key_pressed(Key::Delete))
            && let Some(item) = &selected_item
        {
            self.undo_delete = Some(UndoDelete {
                id: item.id.clone(),
                title: item.title.clone(),
                at: Instant::now(),
            });
            self.selected = None;
            actions.push(Action::Delete(item.id.clone()));
        }
        if ui.shortcut_pressed(Shortcut::command('z'))
            && let Some(undo) = self.undo_delete.take()
        {
            actions.push(Action::Restore(undo.id));
        }
    }

    /// 今日页右侧详情抽屉（320px 非模态）：字段一改动就单字段 patch，失败 toast 并保留输入。
    ///
    /// CPUI 0.1.4 的小窗浮层会被裁切，所以抽屉是布局里的一列（不压内容、不挡操作）。
    fn detail_panel(&mut self, ui: &mut Ui<'_>, actions: &mut Vec<Action>) {
        let Some(form) = self.detail.as_ref() else {
            return;
        };
        let origin = form.origin.clone();
        // 快照里的最新值优先（轮询可能已刷新），拿不到就用打开时的拷贝。
        let item = self
            .snapshot
            .as_ref()
            .and_then(|snapshot| snapshot.items.iter().find(|item| item.id == origin.id))
            .cloned()
            .unwrap_or_else(|| origin.clone());
        let existing_tags = self.tag_candidates(&item.tags);
        let mut groups: Vec<(Option<String>, String)> = vec![(None, "无分组".to_owned())];
        if let Some(snapshot) = self.snapshot.as_ref() {
            for task in &snapshot.items {
                if let Some(group) = &task.group_id
                    && !groups
                        .iter()
                        .any(|(candidate, _)| candidate.as_deref() == Some(group.as_str()))
                {
                    groups.push((Some(group.clone()), group.clone()));
                }
            }
        }
        let mut due_options: Vec<(DueEdit, String)> = vec![
            (DueEdit::None, DueEdit::None.label(None)),
            (DueEdit::Today, DueEdit::Today.label(None)),
            (DueEdit::Tomorrow, DueEdit::Tomorrow.label(None)),
            (DueEdit::NextWeek, DueEdit::NextWeek.label(None)),
        ];
        if origin.due_at.is_some() {
            due_options.push((DueEdit::Keep, DueEdit::Keep.label(origin.due_at.as_deref())));
        }
        let width = 320.0_f32.min(ui.window_size().0 * 0.42).max(240.0);
        let id = origin.id.clone();
        let mut saves: Vec<(String, Value, Value)> = Vec::new();
        let mut close = false;

        ui.vertical_separator();
        // 抽屉跟随页面滚动（页面本身可滚），不再套内层 scroll：内层 h_fill 会被内容高度挤扁。
        ui.column().w(width).h_fill().children(|ui| {
            ui.column()
                .w_fill()
                .p(14.0)
                .pb(24.0)
                .gap(12.0)
                .children(|ui| {
                    if let Some(form) = self.detail.as_mut() {
                        // 头部：标题 + 关闭。
                        ui.row()
                            .w_fill()
                            .items_center()
                            .gap(8.0)
                            .children(|ui| {
                                ui_kit::section_label(ui, "待办详情");
                                ui.spacer();
                                if ui_kit::icon_button(ui, IconName::Close, "关闭详情").clicked() {
                                    close = true;
                                }
                            });
                        // 状态：完成/重开（与勾选框同一语义）。
                        let done = item.status == "done";
                        if ui
                            .button(if done { "重新打开" } else { "标记完成" })
                            .small()
                            .clicked()
                        {
                            actions.push(if done {
                                Action::Reopen(id.clone())
                            } else {
                                Action::Complete(id.clone())
                            });
                        }
                        // 标题：回车保存（Enter 在输入框里会 claim，不会触发列表快捷键）。
                        ui.text("标题").text_size(10.5).text_color(theme::text3());
                        let autofocus = std::mem::take(&mut form.focus_title);
                        let mut title_input = ui.text_input(&mut form.title).small().w_fill();
                        if autofocus {
                            title_input = title_input.autofocus();
                        }
                        if title_input.submitted() {
                            let title = form.title.trim().to_owned();
                            if !title.is_empty() && title != form.origin.title {
                                let patch = serde_json::json!({ "title": title });
                                let previous = serde_json::json!({ "title": form.origin.title });
                                saves.push((id.clone(), patch, previous));
                            }
                        }
                        // 来源：图标 + #编号 + 原文链接（只读）。
                        if let Some(source_id) = &origin.source_id {
                            ui.row()
                                .w_fill()
                                .items_center()
                                .gap(6.0)
                                .children(|ui| {
                                    ui.icon(resolved_source_icon(&self.settings, source_id))
                                        .size(13.0)
                                        .text_color(ui_kit::source_tint(source_id));
                                    ui.text(source_id)
                                        .text_size(11.0)
                                        .text_color(theme::text2());
                                    if let Some(external) = &origin.external_id {
                                        ui_kit::chip(
                                            ui,
                                            &format!("#{external}"),
                                            theme::accent(),
                                            theme::accent_weak(),
                                        );
                                    }
                                    ui.spacer();
                                    if origin.url.is_some()
                                        && ui
                                            .button("打开原文")
                                            .small()
                                            .ghost()
                                            .clicked()
                                        && let Some(url) = &origin.url
                                        && !open_url(url)
                                    {
                                        ui.toast("打开原文失败（链接无效或浏览器不可用）");
                                    }
                                });
                        }
                        // 优先级。
                        ui.text("优先级").text_size(10.5).text_color(theme::text3());
                        let mut priority = form.priority.clone();
                        let changed = ui.segmented(&mut priority).small().children(|group| {
                            group.item(String::new(), "无");
                            group.item("P0".to_owned(), "P0");
                            group.item("P1".to_owned(), "P1");
                            group.item("P2".to_owned(), "P2");
                            group.item("P3".to_owned(), "P3");
                        });
                        if changed {
                            form.priority = priority.clone();
                            let value = if priority.is_empty() {
                                Value::Null
                            } else {
                                Value::String(priority)
                            };
                            let patch = serde_json::json!({ "priority": value });
                            let previous = previous_patch(&form.origin, &patch);
                            saves.push((id.clone(), patch, previous));
                        }
                        // 截止：常用日期下拉 + HH:MM 文本（无 time picker，避免浮层被裁）。
                        ui.text("截止日期").text_size(10.5).text_color(theme::text3());
                        ui.row()
                            .w_fill()
                            .items_center()
                            .gap(6.0)
                            .children(|ui| {
                                let changed = ui
                                    .select(&mut form.due, &due_options)
                                    .small()
                                    .w_fill()
                                    .changed();
                                let submitted = ui
                                    .text_input(&mut form.time)
                                    .small()
                                    .w(64.0)
                                    .submitted();
                                let applied = ui.button("应用").small().ghost().clicked();
                                if changed || submitted || applied {
                                    let due = form.due_at();
                                    let patch = serde_json::json!({ "due_at": due });
                                    let previous = previous_patch(&form.origin, &patch);
                                    saves.push((id.clone(), patch, previous));
                                }
                            });
                        // 分组。
                        ui.text("分组").text_size(10.5).text_color(theme::text3());
                        let mut group_value = (!form.group_id.is_empty()).then(|| form.group_id.clone());
                        if ui
                            .select(&mut group_value, &groups)
                            .small()
                            .w_fill()
                            .changed()
                        {
                            form.group_id = group_value.clone().unwrap_or_default();
                            let value = group_value
                                .map(Value::String)
                                .unwrap_or(Value::Null);
                            let patch = serde_json::json!({ "group_id": value });
                            let previous = previous_patch(&form.origin, &patch);
                            saves.push((id.clone(), patch, previous));
                        }
                        // 标签：已有标签点选立即落库；新标签输入回车追加（首个标签决定分组）。
                        ui.row()
                            .w_fill()
                            .items_center()
                            .gap(6.0)
                            .children(|ui| {
                                ui.text("标签").text_size(10.5).text_color(theme::text3());
                                ui.text("点选已有；首个决定分组")
                                    .text_size(9.5)
                                    .text_color(theme::text3());
                            });
                        let mut picked_tag: Option<String> = None;
                        if existing_tags.is_empty() {
                            ui.text("还没有标签，在下面输入新标签回车创建。")
                                .text_size(10.5)
                                .text_color(theme::text3());
                        } else {
                            ui.flow().w_fill().gap(5.0).items_center().children(|ui| {
                                for tag in &existing_tags {
                                    let selected =
                                        item.tags.iter().any(|existing| existing == tag);
                                    let primary =
                                        item.tags.first().is_some_and(|first| first == tag);
                                    let label = if primary {
                                        format!("主 · {}", short_tag(tag))
                                    } else {
                                        short_tag(tag)
                                    };
                                    let state = if selected {
                                        ui_kit::TagPickState::On
                                    } else {
                                        ui_kit::TagPickState::Off
                                    };
                                    if ui_kit::tag_pick_chip(ui, &label, state).clicked() {
                                        picked_tag = Some(tag.clone());
                                    }
                                }
                            });
                        }
                        if let Some(tag) = picked_tag {
                            let previous = item.tags.clone();
                            let tags = toggle_tag(&previous, &tag);
                            if tags != previous {
                                form.origin.tags = tags.clone();
                                let patch = serde_json::json!({ "tags": tags });
                                let prev = serde_json::json!({ "tags": previous });
                                saves.push((id.clone(), patch, prev));
                            }
                        }
                        if ui
                            .text_input(&mut form.new_tag)
                            .small()
                            .w_fill()
                            .placeholder("新建标签，回车添加")
                            .submitted()
                        {
                            let added = parse_tags_input(&form.new_tag);
                            form.new_tag.clear();
                            if !added.is_empty() {
                                let previous = item.tags.clone();
                                let tags = append_tags(&previous, &added);
                                if tags != previous {
                                    form.origin.tags = tags.clone();
                                    let patch = serde_json::json!({ "tags": tags });
                                    let prev = serde_json::json!({ "tags": previous });
                                    saves.push((id.clone(), patch, prev));
                                }
                            }
                        }
                        // 描述：多行文本，失焦/保存按钮/⌘Enter 落库（这里用显式保存）。
                        ui.row()
                            .w_fill()
                            .items_center()
                            .gap(8.0)
                            .children(|ui| {
                                ui.text("描述").text_size(10.5).text_color(theme::text3());
                                ui.spacer();
                                if form.desc_dirty
                                    && ui.button("保存描述").small().primary().clicked()
                                {
                                    let patch = serde_json::json!({
                                        "description": (!form.description.trim().is_empty())
                                            .then(|| Value::String(form.description.trim_end().to_owned()))
                                    });
                                    let previous = previous_patch(&form.origin, &patch);
                                    saves.push((id.clone(), patch, previous));
                                    form.desc_dirty = false;
                                }
                            });
                        if ui
                            .textarea(&mut form.description)
                            .w_fill()
                            .placeholder("补充背景、验收标准、链接…")
                            .changed()
                        {
                            form.desc_dirty = true;
                        }
                        if form.desc_dirty {
                            ui.text("未保存 · ⌘Enter 或点「保存描述」")
                                .text_size(10.0)
                                .text_color(theme::orange());
                        }
                        // 元信息（只读）。
                        ui.text(format!("id {id}"))
                            .text_size(10.0)
                            .text_color(theme::text3())
                            .truncate();
                        if let Some(sort) = item.sort {
                            ui.text(format!("排序权重 {sort}"))
                                .text_size(10.0)
                                .text_color(theme::text3());
                        }
                    }
                });
        });
        // ⌘Enter：抽屉打开时随时保存描述。
        if ui.shortcut_pressed(Shortcut::command(Key::Enter)) {
            self.save_detail_description(actions);
        }
        if close {
            self.close_detail(actions);
        }
        for (task_id, patch, previous) in saves {
            self.save_field(&task_id, patch, previous, actions);
        }
    }

    fn today_rail(&mut self, ui: &mut Ui<'_>) {
        let todo = self.todo_count();
        // 「今日完成度」只看今天完成的量，分母是今天完成 + 当前待办；
        // 不能用全量已完成任务（历史累计），否则昨天以前完成的会被算进今天。
        let (done, total) = today_progress(self.done_today_count(), todo);
        let overdue = self.overdue_count();
        let running = self.running_count();
        let inbox = self.inbox_total();
        let mut open_inbox = false;
        ui.column()
            .w(theme::RAIL_W)
            .gap(theme::SECTION_GAP)
            .children(|ui| {
                ui_kit::card(ui).children(|ui| {
                    ui_kit::card_head(ui, "今日概览");
                    ui.row()
                        .w_fill()
                        .px(16.0)
                        .pb(16.0)
                        .gap(16.0)
                        .items_center()
                        .children(|ui| {
                            ui_kit::ring(ui, done, total);
                            ui.column().gap(1.0).children(|ui| {
                                ui.row().items_baseline().gap(3.0).children(|ui| {
                                    ui.text(format_args!("{done}"))
                                        .text_size(24.0)
                                        .font_semibold()
                                        .text_color(theme::text());
                                    ui.text(format_args!("/ {total}"))
                                        .text_size(15.0)
                                        .text_color(theme::text3());
                                });
                                ui.text("今日完成度")
                                    .text_size(11.0)
                                    .text_color(theme::text3());
                            });
                        });
                    ui_kit::stat_row(ui, theme::text3(), "超期", &overdue.to_string());
                    ui_kit::stat_row(ui, theme::green(), "执行中", &running.to_string());
                    let inbox_row = ui_kit::stat_row_clickable(
                        ui,
                        theme::purple(),
                        "待分诊",
                        &inbox.to_string(),
                    );
                    if inbox_row {
                        open_inbox = true;
                    }
                });
                ui.column().w_fill().pt(4.0).gap(0.0).children(|ui| {
                    ui.separator();
                    ui.row()
                        .w_fill()
                        .h(34.0)
                        .px(2.0)
                        .items_center()
                        .children(|ui| ui_kit::section_label(ui, "今日已完成"));
                    ui.row()
                        .w_fill()
                        .px(2.0)
                        .pb(10.0)
                        .gap(14.0)
                        .items_center()
                        .children(|ui| {
                            ui_kit::dot(ui, theme::green(), 6.0);
                            ui.text(format!("{done} 条"))
                                .text_size(12.0)
                                .text_color(theme::text2());
                        });
                });
            });
        if open_inbox {
            self.detail = None;
            self.page = Page::Inbox;
        }
    }

    // ---------------------------------------------------------------- 执行

    fn executions_page(&mut self, ui: &mut Ui<'_>) {
        let executions = self.executions.clone();
        let items = executions
            .as_ref()
            .map(|snapshot| snapshot.items.clone())
            .unwrap_or_default();
        let running = executions
            .as_ref()
            .map(|snapshot| snapshot.running)
            .unwrap_or(0);
        let lost = executions
            .as_ref()
            .map(|snapshot| snapshot.lost)
            .unwrap_or(0);
        let subtitle = format!("{running} 个运行中 · {lost} 个丢失 · 共 {} 次", items.len());
        let filtered: Vec<_> = items
            .iter()
            .filter(|item| match self.exec_filter {
                ExecFilter::All => true,
                ExecFilter::Running => item.status == "running",
                ExecFilter::Finished => item.status != "running",
            })
            .cloned()
            .collect();
        let selected = self
            .selected
            .clone()
            .filter(|id| items.iter().any(|item| &item.id == id));

        ui.scroll().w_fill().h_fill().children(|ui| {
            ui.column()
                .w_fill()
                .px(theme::PAD_X)
                .pb(24.0)
                .gap(theme::SECTION_GAP)
                .children(|ui| {
                    page_head(ui, "执行", &subtitle, |ui| {
                        ui.segmented(&mut self.exec_filter)
                            .small()
                            .children(|group| {
                                group.item(ExecFilter::All, "全部");
                                group.item(ExecFilter::Running, "运行中");
                                group.item(ExecFilter::Finished, "已结束");
                            });
                        if ui_kit::icon_button(ui, IconName::Refresh, "刷新").clicked() {
                            // 后台线程 300ms 周期会自然刷新，这里只作视觉占位。
                        }
                    });
                    ui_kit::card(ui).children(|ui| {
                        // 表头（设计 `.xt .xh`）：状态 / 目标 / Runner / 耗时 / 更新。
                        ui.row()
                            .w_fill()
                            .h(30.0)
                            .px(14.0)
                            .gap(10.0)
                            .items_center()
                            .children(|ui| {
                                ui.column().w(64.0).children(|ui| {
                                    ui_kit::section_label(ui, "状态");
                                });
                                ui.column().w_fill().children(|ui| {
                                    ui_kit::section_label(ui, "目标");
                                });
                                ui.column().w(64.0).children(|ui| {
                                    ui_kit::section_label(ui, "Runner");
                                });
                                ui.column().w(92.0).children(|ui| {
                                    ui_kit::section_label(ui, "hook");
                                });
                                ui.column().w(56.0).children(|ui| {
                                    ui_kit::section_label(ui, "耗时");
                                });
                                ui.column().w(48.0).children(|ui| {
                                    ui_kit::section_label(ui, "更新");
                                });
                            });
                        ui_kit::hairline(ui);
                        if filtered.is_empty() {
                            ui_kit::empty_state(
                                ui,
                                IconName::Terminal,
                                "还没有执行记录",
                                "认领任务（task.claim）或 session.attach 后出现在这里。",
                            );
                            return;
                        }
                        for (index, execution) in filtered.iter().enumerate() {
                            if index > 0 {
                                ui_kit::hairline(ui);
                            }
                            let is_selected = selected.as_deref() == Some(execution.id.as_str());
                            let title = execution
                                .task_id
                                .as_deref()
                                .and_then(|id| self.task_title(id))
                                .map(str::to_owned)
                                .unwrap_or_else(|| "（任务已删除）".to_owned());
                            let task_status = execution
                                .task_id
                                .as_deref()
                                .and_then(|id| {
                                    self.snapshot
                                        .as_ref()?
                                        .items
                                        .iter()
                                        .find(|item| item.id == id)
                                })
                                .map(|item| item.status.clone());
                            let color = match execution.status.as_str() {
                                "running" => theme::green(),
                                "lost" => theme::red(),
                                _ => theme::text3(),
                            };
                            let (_, row) = ui
                                .row()
                                .w_fill()
                                .h(38.0)
                                .px(14.0)
                                .gap(10.0)
                                .items_center()
                                .when(is_selected, |style| style.bg(theme::accent_weak()))
                                .hover(|style| style.bg(theme::row_hover()))
                                .children_with_response(|ui| {
                                    ui.row().w(64.0).gap(6.0).items_center().children(|ui| {
                                        ui_kit::dot(ui, color, 6.0);
                                        ui.text(status_label(&execution.status))
                                            .text_size(11.5)
                                            .text_color(color);
                                    });
                                    ui.column().w_fill().gap(1.0).children(|ui| {
                                        ui.text(&title)
                                            .text_size(12.5)
                                            .text_color(theme::text())
                                            .truncate();
                                        ui.text(short_id(&execution.id))
                                            .text_size(10.5)
                                            .mono()
                                            .text_color(theme::text3());
                                    });
                                    ui.text(execution.runner.clone().unwrap_or_default())
                                        .text_size(11.0)
                                        .text_color(theme::text3())
                                        .w(64.0);
                                    ui.column().w(92.0).children(|ui| {
                                        pages_trigger::execution_hook_chip(
                                            ui,
                                            &self.chain,
                                            execution.task_id.as_deref(),
                                            &execution.status,
                                            task_status.as_deref(),
                                        );
                                    });
                                    ui.text(exec_duration(execution))
                                        .text_size(11.0)
                                        .text_color(theme::text2())
                                        .w(56.0);
                                    ui.text(
                                        execution
                                            .started_at
                                            .as_deref()
                                            .map(clock)
                                            .unwrap_or_default(),
                                    )
                                    .text_size(11.0)
                                    .text_color(theme::text3())
                                    .w(48.0)
                                    .text_align(Align::End);
                                });
                            if row.clicked() {
                                self.selected = Some(execution.id.clone());
                            }
                        }
                    });
                    if let Some(execution) = selected
                        .as_deref()
                        .and_then(|id| items.iter().find(|item| item.id == id))
                    {
                        self.execution_detail(ui, execution);
                    }
                });
        });
    }

    fn execution_detail(&mut self, ui: &mut Ui<'_>, execution: &crate::client::ExecItem) {
        ui_kit::card(ui).children(|ui| {
            ui.row()
                .w_fill()
                .h(40.0)
                .px(16.0)
                .items_center()
                .gap(8.0)
                .children(|ui| {
                    ui_kit::section_label(ui, "执行详情");
                    ui.spacer();
                    ui.text(short_id(&execution.id))
                        .text_size(11.0)
                        .mono()
                        .text_color(theme::text3());
                });
            let values = [
                execution.task_id.clone().unwrap_or_default(),
                execution.runner.clone().unwrap_or_default(),
                execution.session_id.clone().unwrap_or_default(),
                status_label(&execution.status).to_owned(),
                execution.started_at.clone().unwrap_or_default(),
                execution.ended_at.clone().unwrap_or_default(),
                execution.summary.clone().unwrap_or_default(),
            ];
            let keys = ["任务", "Runner", "会话", "状态", "开始", "结束", "摘要"];
            for (index, key) in keys.iter().enumerate() {
                let value = &values[index];
                ui_kit::kv_row(
                    ui,
                    key,
                    if value.is_empty() {
                        "—"
                    } else {
                        value.as_str()
                    },
                    index == 0,
                );
            }
            let task_status = execution
                .task_id
                .as_deref()
                .and_then(|id| {
                    self.snapshot
                        .as_ref()?
                        .items
                        .iter()
                        .find(|item| item.id == id)
                })
                .map(|item| item.status.clone());
            ui_kit::hairline(ui);
            pages_trigger::execution_hook_rows(
                ui,
                &self.chain,
                execution.task_id.as_deref(),
                &execution.id,
                &execution.status,
                task_status.as_deref(),
            );
        });
    }

    // ---------------------------------------------------------------- 消息

    /// 记录「刚分诊」的消息：本地先隐藏，serve 回包后自然消失；失败时 2.5s 后重新露出。
    fn mark_triage_optimistic(&mut self, item_id: &str) {
        self.triage_optimistic
            .retain(|(id, at)| id != item_id && at.elapsed() < Duration::from_secs(5));
        self.triage_optimistic
            .push((item_id.to_owned(), Instant::now()));
    }

    /// 是否在乐观隐藏窗口内（2.5s）。
    fn triage_hidden(&self, item_id: &str) -> bool {
        self.triage_optimistic
            .iter()
            .any(|(id, at)| id == item_id && at.elapsed() < Duration::from_millis(2500))
    }

    fn inbox_page(&mut self, ui: &mut Ui<'_>) {
        let inbox = self.inbox.clone();
        let all_items = inbox
            .as_ref()
            .map(|snapshot| snapshot.items.clone())
            .unwrap_or_default();
        let hidden_pending = all_items
            .iter()
            .filter(|item| !item.is_triaged() && self.triage_hidden(&item.id))
            .count();
        // 计数优先用 serve 的 stats（不受 limit 截断），旧 serve / 默认视图回退本地数。
        let pending_total = inbox
            .as_ref()
            .and_then(|snapshot| snapshot.untriaged)
            .unwrap_or_else(|| all_items.iter().filter(|item| !item.is_triaged()).count())
            .saturating_sub(hidden_pending);
        let handled_total = inbox
            .as_ref()
            .and_then(|snapshot| snapshot.triaged)
            .unwrap_or_else(|| all_items.iter().filter(|item| item.is_triaged()).count());
        let all_total = pending_total + handled_total;
        let source_count = self.sources.len();
        let task_titles: HashMap<String, String> = self
            .snapshot
            .as_ref()
            .map(|snapshot| {
                snapshot
                    .items
                    .iter()
                    .map(|task| (task.id.clone(), task.title.clone()))
                    .collect()
            })
            .unwrap_or_default();
        let source_meta: HashMap<String, (String, IconName)> = self
            .sources
            .iter()
            .map(|source| {
                (
                    source.id.clone(),
                    (
                        source.name.clone(),
                        resolved_source_icon(&self.settings, &source.id),
                    ),
                )
            })
            .collect();
        // 没手动切过时：有待分诊就先进待分诊队列（处理完自动消失），否则直接看历史。
        let mut view = self.inbox_view;
        if !self.inbox_view_explicit {
            view = if pending_total > 0 {
                InboxView::Pending
            } else {
                InboxView::All
            };
        }
        let visible: Vec<InboxItem> = all_items
            .iter()
            .filter(|item| match view {
                InboxView::All => true,
                InboxView::Pending => !item.is_triaged(),
                InboxView::Handled => item.is_triaged(),
            })
            .filter(|item| self.inbox_filter.accepts(item))
            .filter(|item| item.is_triaged() || !self.triage_hidden(&item.id))
            .cloned()
            .collect();
        let subtitle = format!(
            "共 {all_total} 条 · 待分诊 {pending_total} · 已处理 {handled_total} · 来自 {source_count} 个源"
        );
        let mut chain_actions: Vec<ChainIntent> = Vec::new();
        // 分诊台默认选中第一条，详情栏直接可操作；试运行输入取一条未分诊消息。
        if self
            .selected
            .as_deref()
            .is_none_or(|id| !visible.iter().any(|item| item.id == id))
            && let Some(first) = visible.first()
        {
            self.selected = Some(first.id.clone());
        }
        let pending_items: Vec<InboxItem> = all_items
            .iter()
            .filter(|item| !item.is_triaged())
            .cloned()
            .collect();
        self.chain.dry_run_item = pages_trigger::first_untriaged(&pending_items);
        let selected = self
            .selected
            .clone()
            .and_then(|id| visible.iter().find(|item| item.id == id).cloned());
        let view_title = match view {
            InboxView::All => "全部消息",
            InboxView::Pending => "待分诊",
            InboxView::Handled => "已处理",
        };

        ui.column()
            .w_fill()
            .h_fill()
            .px(theme::PAD_X)
            .pb(18.0)
            .children(|ui| {
                page_head(ui, "消息", &subtitle, |ui| {
                    ui.segmented(&mut view).small().children(|group| {
                        group.item(InboxView::All, format!("全部 {all_total}"));
                        group.item(InboxView::Pending, format!("待分诊 {pending_total}"));
                        group.item(InboxView::Handled, format!("已处理 {handled_total}"));
                    });
                    if ui_kit::icon_button(ui, IconName::Refresh, "刷新").clicked() {
                        // 后台线程 2s 兜底刷新。
                    }
                });
                // 三栏：源 / 消息列表 / 详情；卡片撑满剩余高度，各栏内部滚动。
                ui_kit::card(ui).w_fill().h_fill().children(|ui| {
                    ui.row().w_fill().h_fill().items_start().children(|ui| {
                        ui.scroll().w(152.0).h_fill().children(|ui| {
                            ui.column().w_fill().children(|ui| {
                                inbox_colhead(ui, "源");
                                let pick_row =
                                    |ui: &mut Ui<'_>, label: &str, count: u64, active: bool| {
                                        ui.row()
                                            .w_fill()
                                            .h(28.0)
                                            .px(14.0)
                                            .gap(8.0)
                                            .items_center()
                                            .when(active, |style| style.bg(theme::inset()))
                                            .hover(|style| style.bg(theme::row_hover()))
                                            .children_with_response(|ui| {
                                                ui_kit::dot(
                                                    ui,
                                                    if active {
                                                        theme::accent()
                                                    } else {
                                                        theme::purple()
                                                    },
                                                    6.0,
                                                );
                                                ui.text(label)
                                                    .text_size(12.0)
                                                    .text_color(if active {
                                                        theme::text()
                                                    } else {
                                                        theme::text2()
                                                    })
                                                    .truncate();
                                                ui.spacer();
                                                ui.text(count.to_string())
                                                    .text_size(11.0)
                                                    .text_color(theme::text3());
                                            })
                                            .1
                                            .clicked()
                                    };
                                if pick_row(
                                    ui,
                                    "全部",
                                    all_total as u64,
                                    self.inbox_filter.is_all(),
                                ) {
                                    self.inbox_filter = InboxFilter::All;
                                }
                                for source in &self.sources {
                                    // 条目里的 source 是注册表 id（如 script:todoist）；左栏显示来源名称。
                                    let count = all_items
                                        .iter()
                                        .filter(|item| item.source == source.id)
                                        .count()
                                        as u64;
                                    let active = self.inbox_filter.is_source(&source.id);
                                    if pick_row(ui, &source.name, count, active) {
                                        self.inbox_filter = InboxFilter::Source(source.id.clone());
                                    }
                                }
                                ui_kit::hairline(ui);
                                inbox_colhead(ui, "类型");
                                let mut kinds: Vec<(String, u64)> = Vec::new();
                                for item in &all_items {
                                    match kinds.iter_mut().find(|(kind, _)| kind == &item.kind) {
                                        Some((_, count)) => *count += 1,
                                        None => {
                                            kinds.push((item.kind.clone(), 1));
                                        }
                                    }
                                }
                                for (kind, count) in &kinds {
                                    let active = self.inbox_filter.is_kind(kind);
                                    if pick_row(ui, kind, *count, active) {
                                        self.inbox_filter = InboxFilter::Kind(kind.clone());
                                    }
                                }
                            });
                        });
                        vertical_hairline(ui);
                        ui.scroll().w_fill().h_fill().children(|ui| {
                            ui.column().w_fill().children(|ui| {
                                let sort_label = match view {
                                    InboxView::Pending => "按收到时间倒序",
                                    InboxView::All | InboxView::Handled => "按处理时间倒序",
                                };
                                inbox_colhead(ui, &format!("{view_title} · {sort_label}"));
                                if visible.is_empty() {
                                    let (icon, title, hint) = match view {
                                        InboxView::All => (
                                            IconName::Inbox,
                                            "还没有消息",
                                            "推送源的消息会先到这里，再分诊成待办。",
                                        ),
                                        InboxView::Pending => (
                                            IconName::Mail,
                                            "没有待分诊消息",
                                            "新消息会先汇总到这里；处理记录在「已处理」里。",
                                        ),
                                        InboxView::Handled => (
                                            IconName::History,
                                            "还没有处理记录",
                                            "分诊过的消息会保留在这里，可回看来源与处理结果。",
                                        ),
                                    };
                                    ui_kit::empty_state(ui, icon, title, hint);
                                    return;
                                }
                                for (index, item) in visible.iter().enumerate() {
                                    if index > 0 {
                                        ui_kit::hairline(ui);
                                    }
                                    let chosen = selected.as_ref().is_some_and(|s| s.id == item.id);
                                    let (source_name, icon) = source_meta
                                        .get(&item.source)
                                        .cloned()
                                        .unwrap_or_else(|| {
                                            (
                                                item.source.clone(),
                                                ui_kit::source_icon(&item.source, None),
                                            )
                                        });
                                    let (badge, badge_fg, badge_bg) = triage_badge(item);
                                    let (_, row) = ui
                                        .row()
                                        .w_fill()
                                        .h(52.0)
                                        .px(14.0)
                                        .gap(10.0)
                                        .items_center()
                                        .when(chosen, |style| style.bg(theme::accent_weak()))
                                        .hover(|style| style.bg(theme::row_hover()))
                                        .children_with_response(|ui| {
                                            ui.icon(icon)
                                                .size(13.0)
                                                .text_color(ui_kit::source_tint(&item.source));
                                            let summary = item
                                                .summary
                                                .as_deref()
                                                .map(plain_text)
                                                .filter(|text| !text.is_empty())
                                                .unwrap_or_else(|| "—".to_owned());
                                            ui.column().w_fill().gap(2.0).children(|ui| {
                                                ui.row().w_fill().items_center().gap(6.0).children(
                                                    |ui| {
                                                        ui_kit::chip(ui, badge, badge_fg, badge_bg);
                                                        if let Some(external) = &item.external_id {
                                                            ui.text(format!("#{external}"))
                                                                .text_size(11.0)
                                                                .text_color(theme::accent());
                                                        }
                                                        ui.text(plain_text(&item.title))
                                                            .text_size(13.0)
                                                            .text_color(theme::text())
                                                            .truncate()
                                                            .w_fill();
                                                    },
                                                );
                                                ui.text(summary)
                                                    .text_size(11.0)
                                                    .text_color(theme::text3())
                                                    .truncate();
                                            });
                                            ui.text(source_name)
                                                .text_size(11.0)
                                                .text_color(theme::text3())
                                                .w(76.0)
                                                .truncate()
                                                .text_align(Align::End);
                                            ui.text(inbox_time_label(item))
                                                .text_size(10.5)
                                                .text_color(theme::text3())
                                                .w(70.0)
                                                .text_align(Align::End);
                                        });
                                    if row.clicked() {
                                        self.selected = Some(item.id.clone());
                                    }
                                }
                            });
                        });
                        vertical_hairline(ui);
                        ui.scroll().w(300.0).h_fill().children(|ui| {
                            ui.column().w_fill().children(|ui| {
                                inbox_colhead(ui, "详情");
                                ui.column()
                                    .w_fill()
                                    .px(16.0)
                                    .py(12.0)
                                    .gap(10.0)
                                    .children(|ui| {
                                        if let Some(item) = &selected {
                                            let (source_name, icon) = source_meta
                                                .get(&item.source)
                                                .cloned()
                                                .unwrap_or_else(|| {
                                                    (
                                                        item.source.clone(),
                                                        ui_kit::source_icon(&item.source, None),
                                                    )
                                                });
                                            let (badge, badge_fg, badge_bg) = triage_badge(item);
                                            ui.text(plain_text(&item.title))
                                                .text_size(13.0)
                                                .font_semibold()
                                                .text_color(theme::text());
                                            ui.row().w_fill().items_center().gap(8.0).children(
                                                |ui| {
                                                    ui.icon(icon).size(12.0).text_color(
                                                        ui_kit::source_tint(&item.source),
                                                    );
                                                    ui.text(&source_name)
                                                        .text_size(11.0)
                                                        .text_color(theme::text2());
                                                    ui_kit::chip(ui, badge, badge_fg, badge_bg);
                                                    if let Some(external) = &item.external_id {
                                                        ui_kit::chip(
                                                            ui,
                                                            &format!("#{external}"),
                                                            theme::accent(),
                                                            theme::accent_weak(),
                                                        );
                                                    }
                                                    if let Some(priority) = &item.priority {
                                                        ui.text(format!("优先级 {priority}"))
                                                            .text_size(10.5)
                                                            .text_color(theme::text3());
                                                    }
                                                },
                                            );
                                            let time_label = if item.is_triaged() {
                                                format!("处理于 {}", inbox_time_label(item))
                                            } else {
                                                format!("收到于 {}", inbox_time_label(item))
                                            };
                                            ui.text(time_label)
                                                .text_size(10.5)
                                                .text_color(theme::text3());
                                            let detail = item
                                                .summary
                                                .as_deref()
                                                .map(plain_text)
                                                .filter(|text| !text.is_empty())
                                                .unwrap_or_else(|| "（无摘要）".to_owned());
                                            ui.text(detail)
                                                .text_size(12.0)
                                                .text_color(theme::text2());
                                            ui_kit::kv_row_flush(
                                                ui,
                                                "链接",
                                                item.url.as_deref().unwrap_or("—"),
                                                false,
                                            );
                                            if item.is_triaged() {
                                                ui_kit::hairline(ui);
                                                ui_kit::section_label(ui, "处理记录");
                                                ui_kit::kv_row_flush(ui, "结果", badge, true);
                                                if let Some(task_id) =
                                                    item.triage_task_id.as_deref()
                                                {
                                                    let target = task_titles
                                                        .get(task_id)
                                                        .map(String::as_str)
                                                        .unwrap_or(task_id);
                                                    ui_kit::kv_row_flush(
                                                        ui,
                                                        "关联待办",
                                                        target,
                                                        false,
                                                    );
                                                }
                                                if let Some(reason) = item.triage_reason.as_deref()
                                                {
                                                    ui_kit::kv_row_flush(ui, "原因", reason, false);
                                                }
                                                if let Some(note) = item.triage_note.as_deref()
                                                    && !note.trim().is_empty()
                                                {
                                                    ui_kit::kv_row_flush(ui, "备注", note, false);
                                                }
                                                if let Some(actor) = item.triage_actor.as_deref() {
                                                    ui_kit::kv_row_flush(
                                                        ui,
                                                        "处理人",
                                                        actor,
                                                        false,
                                                    );
                                                }
                                                ui.text("已处理的消息保留在历史中，不会再次分诊。")
                                                    .text_size(10.5)
                                                    .text_color(theme::text3());
                                            } else {
                                                ui_kit::hairline(ui);
                                                chain_actions.extend(
                                                    pages_trigger::triage_actions(
                                                        ui,
                                                        &mut self.chain,
                                                        item,
                                                    ),
                                                );
                                            }
                                        } else {
                                            ui.text("选中一条消息查看详情。")
                                                .text_size(12.0)
                                                .text_color(theme::text3());
                                        }
                                    });
                            });
                        });
                    });
                });
            });
        if view != self.inbox_view {
            self.inbox_view = view;
            self.inbox_view_explicit = true;
        }
        for intent in chain_actions {
            if let ChainIntent::Triage { item_id, .. } = &intent {
                self.mark_triage_optimistic(item_id);
            }
            let intent = self.with_triage_due(intent);
            self.send(Action::Chain(intent));
        }
    }

    // ---------------------------------------------------------------- 回顾

    fn review_page(&mut self, ui: &mut Ui<'_>) {
        let today = Date::today();
        let monday = today.add_days(-(today.weekday() as i64));
        let range = self.review_range;
        let query = self.review_query.trim().to_lowercase();
        let source_map: HashMap<String, (String, IconName)> = self
            .sources
            .iter()
            .map(|source| {
                (
                    source.id.clone(),
                    (
                        source.name.clone(),
                        resolved_source_icon(&self.settings, &source.id),
                    ),
                )
            })
            .collect();
        let all_done: Vec<TaskItem> = self
            .snapshot
            .as_ref()
            .map(|snapshot| snapshot.done_history.clone())
            .unwrap_or_default();
        let truncated = self
            .snapshot
            .as_ref()
            .is_some_and(|snapshot| snapshot.done_total > snapshot.done_history.len());
        // 看板统计（不受搜索词影响）：完成按时间线去重计数，新建来自 90 天变更统计。
        let in_range = |item: &TaskItem| {
            done_local_time(item.completed_at.as_deref())
                .map_or(range == ReviewRange::All, |(date, _)| {
                    review_in_range(date, range, today, monday)
                })
        };
        let range_done = all_done.iter().filter(|item| in_range(item)).count();
        let active_days = all_done
            .iter()
            .filter_map(|item| {
                let (date, _) = done_local_time(item.completed_at.as_deref())?;
                review_in_range(date, range, today, monday).then_some(iso_date(date))
            })
            .collect::<BTreeSet<_>>()
            .len();
        let range_days = match range {
            ReviewRange::Today | ReviewRange::Yesterday => 1,
            ReviewRange::ThisWeek => monday.days_until(today) + 1,
            ReviewRange::LastWeek => 7,
            ReviewRange::ThisMonth => i64::from(today.day()),
            ReviewRange::All => 0,
        };
        let avg = if range_days > 0 {
            range_done as f64 / range_days as f64
        } else {
            0.0
        };
        let done_kpi = if range == ReviewRange::All {
            self.snapshot
                .as_ref()
                .map(|snapshot| snapshot.done_total)
                .unwrap_or(range_done)
                .max(range_done)
        } else {
            range_done
        };
        let done_hint = if range == ReviewRange::All {
            format!("全部完成 · 活跃 {active_days} 天")
        } else if range_days <= 1 {
            "本地日界 · 按完成时间".to_owned()
        } else {
            format!("日均 {avg:.1} 条 · 活跃 {active_days} 天")
        };
        let created_window = review_created_window(range, today);
        let (created_kpi, created_hint) = match self.board.as_ref() {
            Some(board) => (
                board_created_between(board, (created_window.0, created_window.1)).to_string(),
                format!("{}新建任务", created_window.2),
            ),
            None => ("—".to_owned(), "统计暂不可用".to_owned()),
        };
        let todo = self
            .board
            .as_ref()
            .map(|board| board.todo)
            .unwrap_or(self.todo_count() as u64);
        let overdue = self
            .board
            .as_ref()
            .map(|board| board.overdue)
            .unwrap_or(self.overdue_count() as u64);
        let (chart_start, chart_end, chart_label) = review_chart_window(range, today);
        let chart_days = review_chart_days(chart_start, chart_end, self.board.as_ref(), &all_done);
        let chart_done = chart_days.iter().map(|day| day.done).sum();
        let chart_created = chart_days.iter().map(|day| day.created).sum();
        let source_stats = review_source_stats(&all_done, range, today, monday, &source_map);
        let dashboard = ReviewDashboard {
            range_label: range.label(),
            done: done_kpi,
            done_hint,
            created: created_kpi,
            created_hint,
            todo,
            overdue,
            chart_title: format!("{chart_label}新增 / 完成"),
            chart_done,
            chart_created,
            chart_days: &chart_days,
            sources: &source_stats,
            source_total: range_done,
        };
        let filtered: Vec<TaskItem> = all_done
            .iter()
            .filter(|item| {
                let Some((date, _)) = done_local_time(item.completed_at.as_deref()) else {
                    return range == ReviewRange::All;
                };
                if !review_in_range(date, range, today, monday) {
                    return false;
                }
                if query.is_empty() {
                    return true;
                }
                let source_name = item
                    .source_id
                    .as_deref()
                    .and_then(|id| source_map.get(id))
                    .map(|(name, _)| name.as_str())
                    .unwrap_or("");
                let mut haystack = vec![
                    item.title.to_lowercase(),
                    item.description.clone().unwrap_or_default().to_lowercase(),
                    item.external_id.clone().unwrap_or_default().to_lowercase(),
                    source_name.to_lowercase(),
                ];
                haystack.extend(item.tags.iter().map(|tag| tag.to_lowercase()));
                haystack.iter().any(|field| field.contains(&query))
            })
            .cloned()
            .collect();
        let mut day_groups: Vec<(Date, Vec<TaskItem>)> = Vec::new();
        for item in filtered {
            if let Some((date, _)) = done_local_time(item.completed_at.as_deref()) {
                if let Some((_, rows)) = day_groups.iter_mut().find(|(day, _)| *day == date) {
                    rows.push(item);
                } else {
                    day_groups.push((date, vec![item]));
                }
            }
        }
        day_groups.sort_by_key(|(day, _)| std::cmp::Reverse(*day));
        let shown: usize = day_groups.iter().map(|(_, rows)| rows.len()).sum();
        let subtitle = format!(
            "{} · 共 {} 条完成记录{}",
            range.label(),
            shown,
            if truncated {
                "（页面只加载最近 200 条完成记录）"
            } else {
                ""
            }
        );
        let mut actions: Vec<Action> = Vec::new();
        ui.scroll().w_fill().h_fill().children(|ui| {
            ui.column()
                .w_fill()
                .px(theme::PAD_X)
                .pb(24.0)
                .gap(theme::SECTION_GAP)
                .children(|ui| {
                    page_head(ui, "回顾", &subtitle, |_ui| {});
                    review_dashboard(ui, &dashboard);
                    ui.row()
                        .w_fill()
                        .items_start()
                        .gap(theme::RAIL_GAP)
                        .children(|ui| {
                            ui.column().w_fill().gap(10.0).children(|ui| {
                                ui_kit::card(ui).children(|ui| {
                                    ui.row()
                                        .w_fill()
                                        .px(14.0)
                                        .py(10.0)
                                        .gap(10.0)
                                        .items_center()
                                        .children(|ui| {
                                            ui.text("时间")
                                                .text_size(11.0)
                                                .text_color(theme::text3());
                                            ui.segmented(&mut self.review_range).small().children(
                                                |group| {
                                                    group.item(ReviewRange::Today, "今天");
                                                    group.item(ReviewRange::Yesterday, "昨天");
                                                    group.item(ReviewRange::ThisWeek, "本周");
                                                    group.item(ReviewRange::LastWeek, "上周");
                                                    group.item(ReviewRange::ThisMonth, "本月");
                                                    group.item(ReviewRange::All, "全部");
                                                },
                                            );
                                            ui.text_input(&mut self.review_query)
                                                .placeholder("搜索标题、标签、备注、单号或来源…")
                                                .w_fill();
                                            if !self.review_query.is_empty()
                                                && ui.button("清空").small().ghost().clicked()
                                            {
                                                self.review_query.clear();
                                            }
                                        });
                                });
                                if day_groups.is_empty() {
                                    ui_kit::card(ui).children(|ui| {
                                        ui_kit::empty_state(
                                            ui,
                                            IconName::History,
                                            "这个范围里还没有完成记录",
                                            "换个时间范围，或清空搜索词试试。",
                                        );
                                    });
                                }
                                for (date, rows) in &day_groups {
                                    let date_text = format!(
                                        "{} 月 {} 日 {}",
                                        date.month(),
                                        date.day(),
                                        weekday_label(*date)
                                    );
                                    ui.row()
                                        .w_fill()
                                        .pt(6.0)
                                        .px(4.0)
                                        .items_center()
                                        .gap(8.0)
                                        .children(|ui| {
                                            ui.text(&date_text)
                                                .text_size(12.5)
                                                .font_semibold()
                                                .text_color(theme::text2());
                                            ui_kit::chip(
                                                ui,
                                                &format!("{} 条", rows.len()),
                                                theme::text2(),
                                                theme::hover(),
                                            );
                                            if *date == today {
                                                ui_kit::chip(
                                                    ui,
                                                    "今天",
                                                    theme::accent(),
                                                    theme::accent_weak(),
                                                );
                                            }
                                        });
                                    ui_kit::card(ui).children(|ui| {
                                        for (index, item) in rows.iter().enumerate() {
                                            if index > 0 {
                                                ui_kit::hairline(ui);
                                            }
                                            let source = item
                                                .source_id
                                                .as_deref()
                                                .and_then(|id| source_map.get(id));
                                            let clicked = review_row(ui, item, source);
                                            if clicked {
                                                self.detail = Some(DetailForm::from_item(item));
                                            }
                                        }
                                    });
                                }
                            });
                            if self.detail.is_some() {
                                self.detail_panel(ui, &mut actions);
                            }
                        });
                });
        });
        for action in actions {
            self.send(action);
        }
    }

    // ---------------------------------------------------------------- 设置

    fn settings_page(&mut self, ui: &mut Ui<'_>) {
        // 兼容旧审计/旧入口：设置页指定集成段（或正在编辑/新建数据源）时渲染数据源内容。
        let section = self.settings_section_filter();
        let focusing = self.picking || self.creating.is_some() || self.editing.is_some();
        if settings_shows_sources(section.as_deref(), focusing) {
            self.sources_page_view(ui, true);
            return;
        }
        let intents: Vec<Intent> = Vec::new();
        let mut chain_intents: Vec<ChainIntent> = Vec::new();
        ui.scroll().w_fill().h_fill().children(|ui| {
            ui.column()
                .w_fill()
                .px(theme::PAD_X)
                .pb(24.0)
                .children(|ui| {
                    page_head(ui, "设置", "通用、通知与悬浮窗、触发器与 API", |_ui| {});
                    // <940 宽：右栏落到左栏下方，避免主内容被挤成一条窄缝。
                    let narrow = ui.window_size().0 < theme::RAIL_MIN_WIDTH;
                    let gap = if narrow { 16.0 } else { theme::RAIL_GAP };
                    ui.row().w_fill().items_start().gap(gap).children(|ui| {
                        ui.column().w_fill().gap(theme::SECTION_GAP).children(|ui| {
                            self.settings_left(ui, &mut chain_intents);
                            if narrow {
                                self.settings_right(ui);
                            }
                        });
                        if !narrow {
                            ui.column()
                                .w(theme::RAIL_W)
                                .gap(theme::SECTION_GAP)
                                .children(|ui| self.settings_right(ui));
                        }
                    });
                });
        });
        self.handle_settings_intents(intents, chain_intents);
    }

    /// 数据源/设置两页共用的意图落地（闭包里只收集，这里统一改状态或发请求）。
    fn handle_settings_intents(&mut self, intents: Vec<Intent>, chain_intents: Vec<ChainIntent>) {
        for intent in intents {
            match intent {
                Intent::SaveEdit(form) => match form.build() {
                    Ok(body) => {
                        let id = form.id.clone();
                        self.saving_source = true;
                        self.source_message = Some((format!("正在保存 {id}…"), FlashTone::Info));
                        self.send(Action::SaveSource { id: Some(id), body });
                    }
                    Err(error) => {
                        if let Some(edit) = self.editing.as_mut() {
                            edit.error = Some(error);
                        }
                    }
                },
                Intent::CancelEdit => {
                    self.editing = None;
                    self.saving_source = false;
                }
                Intent::Test(id) => self.send(Action::TestSource(id)),
                Intent::Toggle(id, enabled) => self.send(Action::ToggleSource { id, enabled }),
                Intent::PickStart => {
                    self.picking = true;
                    self.confirm_delete = None;
                    self.icon_picker_for = None;
                    self.source_message = None;
                }
                Intent::PickTemplate(template) => {
                    self.creating = Some(NewForm::from_template(&template));
                    self.picking = false;
                    self.source_message = None;
                }
                Intent::Poll(id) => {
                    self.source_message = Some((format!("正在拉取 {id}…"), FlashTone::Info));
                    self.send(Action::Poll(id));
                }
                Intent::DeleteSource(id) => {
                    self.confirm_delete = None;
                    self.source_message = Some((format!("正在删除 {id}…"), FlashTone::Info));
                    self.send(Action::DeleteSource(id));
                }
                Intent::SaveSettings(seconds) => self.send(Action::SaveSettings(seconds)),
                Intent::SaveCommon(patch) => self.send(Action::SaveCommon(patch)),
                Intent::Create(form) => match form.build() {
                    Ok(body) => {
                        self.saving_source = true;
                        self.source_message = Some((
                            if form.push_only {
                                "正在创建…".to_owned()
                            } else {
                                "正在创建并拉取…".to_owned()
                            },
                            FlashTone::Info,
                        ));
                        self.send(Action::CreateSource {
                            body,
                            poll: !form.push_only,
                        });
                    }
                    Err(error) => {
                        if let Some(creating) = self.creating.as_mut() {
                            creating.error = Some(error);
                        }
                    }
                },
                Intent::CancelCreate => {
                    self.creating = None;
                    self.picking = false;
                    self.saving_source = false;
                }
            }
        }
        for intent in chain_intents {
            if let ChainIntent::Triage { item_id, .. } = &intent {
                self.mark_triage_optimistic(item_id);
            }
            let intent = self.with_triage_due(intent);
            self.send(Action::Chain(intent));
        }
    }

    /// 用服务端已保存值 + schema 默认值重填「集成通用配置」草稿。
    fn reset_common_draft(&mut self) {
        let saved = self.serve_settings.integration_common.clone();
        let defaults = self.common_defaults.clone();
        let mut draft = HashMap::new();
        for field in FieldSpec::parse(&self.common_schema) {
            let value = saved
                .get(&field.name)
                .filter(|value| !value.is_null())
                .cloned()
                .or_else(|| {
                    defaults
                        .get(&field.name)
                        .filter(|value| !value.is_null())
                        .cloned()
                })
                .unwrap_or(Value::Null);
            let text = match value {
                Value::String(text) => text,
                Value::Null => String::new(),
                other => other.to_string(),
            };
            draft.insert(field.name, text);
        }
        self.common_draft = draft;
    }

    /// 通用配置草稿 → PATCH 补丁：空值发 `null`（删除键，回落 schema 默认值）。
    fn common_patch(&mut self) -> Option<Value> {
        let mut patch = serde_json::Map::new();
        for field in FieldSpec::parse(&self.common_schema) {
            let raw = self
                .common_draft
                .get(&field.name)
                .cloned()
                .unwrap_or_default();
            let raw = raw.trim().to_owned();
            let value = if raw.is_empty() {
                Value::Null
            } else if field.kind == "integer" {
                match raw.parse::<i64>() {
                    Ok(number) => Value::from(number),
                    Err(_) => {
                        self.common_error = Some(format!("{} 需要整数：{raw}", field.title));
                        return None;
                    }
                }
            } else if field.kind == "number" {
                match raw.parse::<f64>() {
                    Ok(number) => Value::from(number),
                    Err(_) => {
                        self.common_error = Some(format!("{} 需要数字：{raw}", field.title));
                        return None;
                    }
                }
            } else {
                Value::String(raw)
            };
            patch.insert(field.name, value);
        }
        Some(Value::Object(patch))
    }

    /// 设置页只画某一段（审计截图用；headless 也能指定，便于单段核对）。
    fn settings_section_filter(&self) -> Option<String> {
        if let Some(section) = self.audit.as_ref().and_then(|audit| audit.section.clone()) {
            return Some(section);
        }
        std::env::var("QS_UI_HEADLESS_SECTION")
            .ok()
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
    }

    /// 数据源顶层页：自动拉取 / 集成源列表与编辑 / 通用配置。
    fn sources_page(&mut self, ui: &mut Ui<'_>) {
        self.sources_page_view(ui, false);
    }

    /// 数据源页主体。`compat` = 从设置页旧入口（审计/旧导航）进来：页头/分段沿用设置页文案。
    fn sources_page_view(&mut self, ui: &mut Ui<'_>, compat: bool) {
        let mut intents: Vec<Intent> = Vec::new();
        let mut chain_intents: Vec<ChainIntent> = Vec::new();
        let focusing = self.picking || self.creating.is_some() || self.editing.is_some();
        let section = self.settings_section_filter();
        if section.as_deref() == Some("triggers") {
            // 兼容 QS_UI_HEADLESS_SECTION=triggers：只画触发器段。
            ui.scroll().w_fill().h_fill().children(|ui| {
                ui.column()
                    .w_fill()
                    .px(theme::PAD_X)
                    .pb(24.0)
                    .children(|ui| {
                        page_head(ui, "设置", "通用、通知与悬浮窗、触发器与 API", |_ui| {});
                        settings_section(ui, "触发器", |ui| {
                            chain_intents
                                .extend(pages_trigger::triggers_section(ui, &mut self.chain));
                        });
                    });
            });
            self.handle_settings_intents(intents, chain_intents);
            return;
        }
        let compat = compat || section.as_deref() == Some("integrations");
        let heading = if self.picking || self.creating.is_some() {
            "新建数据源"
        } else {
            "编辑数据源"
        };
        ui.scroll().w_fill().h_fill().children(|ui| {
            ui.column().w_fill().px(theme::PAD_X).pb(24.0).children(|ui| {
                if compat {
                    page_head(ui, "设置", "通用、通知与悬浮窗、触发器与 API", |ui| {
                        if focusing {
                            Self::back_to_list_button(ui, &mut intents);
                        }
                    });
                } else {
                    page_head(
                        ui,
                        "数据源",
                        "接入禅道 / GitLab / GitHub / AWS PIF / WPS 等来源，管理凭据、自动拉取与去重",
                        |ui| {
                            if focusing {
                                Self::back_to_list_button(ui, &mut intents);
                            } else if ui
                                .button("新建数据源")
                                .icon(IconName::Plus)
                                .small()
                                .primary()
                                .clicked()
                            {
                                intents.push(Intent::PickStart);
                            }
                        },
                    );
                }
                if focusing {
                    settings_section(ui, heading, |ui| {
                        ui.column()
                            .w_fill()
                            .px(16.0)
                            .py(14.0)
                            .gap(12.0)
                            .children(|ui| {
                                if self.picking {
                                    self.template_list(ui, &mut intents);
                                } else if self.creating.is_some() {
                                    self.create_form(ui, &mut intents);
                                } else {
                                    self.edit_form(ui, &mut intents);
                                }
                            });
                    });
                } else {
                    self.sources_overview(ui, &mut intents, compat);
                    self.source_section(ui, &mut intents, compat);
                    self.common_config_section(ui, &mut intents);
                }
            });
        });
        self.handle_settings_intents(intents, chain_intents);
    }

    /// 编辑/新建态的「返回列表」：关掉当前表单（不保存），回到数据源列表。
    fn back_to_list_button(ui: &mut Ui<'_>, intents: &mut Vec<Intent>) {
        if ui
            .button("返回列表")
            .icon(IconName::ArrowLeft)
            .small()
            .ghost()
            .clicked()
        {
            intents.push(Intent::CancelEdit);
            intents.push(Intent::CancelCreate);
        }
    }

    /// 数据源页概览：自动拉取间隔 + 凭据存储位置说明。
    fn sources_overview(&mut self, ui: &mut Ui<'_>, intents: &mut Vec<Intent>, compat: bool) {
        let mut interval = self.serve_settings.poll_interval_seconds;
        let last_poll = self.last_poll_label();
        // 兼容模式沿用旧分段标题，旧审计脚本按「集成设置」识别。
        let title = if compat {
            "集成设置"
        } else {
            "拉取与同步"
        };
        settings_section(ui, title, |ui| {
            // 自动拉取：写 serve 设置（local.db），调度器热读，无需重启。
            settings_row(
                ui,
                "自动拉取",
                "按间隔续拉已启用且已首轮拉取过的源；改完立即生效",
                true,
                |ui| {
                    if interval > 0 && last_poll != "—" {
                        ui.text(format!("上次拉取：{last_poll}"))
                            .text_size(11.0)
                            .text_color(theme::text3());
                    }
                    let options = [
                        (0i64, "关闭"),
                        (60, "1 分钟"),
                        (300, "5 分钟"),
                        (900, "15 分钟"),
                        (1800, "30 分钟"),
                    ];
                    ui.select(&mut interval, &options).small().w(110.0);
                },
            );
            ui_kit::hairline(ui);
            cred_storage_row(ui);
        });
        if interval != self.serve_settings.poll_interval_seconds {
            // 乐观更新：下一帧即显示新选项；PATCH 失败由全局错误条兜底。
            self.serve_settings.poll_interval_seconds = interval;
            intents.push(Intent::SaveSettings(interval));
        }
    }

    /// 数据源卡片区（列表 / 空态 / 操作反馈 / 就地二次确认）。
    ///
    /// `compat`（设置页旧入口/审计）保留旧标题与「新建集成」按钮；数据源页只留页头主按钮。
    fn source_section(&mut self, ui: &mut Ui<'_>, intents: &mut Vec<Intent>, compat: bool) {
        let title = if compat {
            "集成源"
        } else {
            "数据源列表"
        };
        settings_section(ui, title, |ui| {
            // 卡头行保持卡片底色：之前铺页面底色，看起来像卡片断成两截。
            ui.container(
                Style::row()
                    .w_fill()
                    .py(12.0)
                    .px(16.0)
                    .items_center()
                    .gap(8.0),
            )
            .children(|ui| {
                let enabled_count = self.sources.iter().filter(|source| source.enabled).count();
                ui.text(format!(
                    "共 {} 个 · {} 个启用",
                    self.sources.len(),
                    enabled_count
                ))
                .text_size(11.0)
                .text_color(theme::text3());
                ui.spacer();
                if compat
                    && ui
                        .button("新建集成")
                        .icon(IconName::Plus)
                        .small()
                        .primary()
                        .clicked()
                {
                    intents.push(Intent::PickStart);
                }
            });
            ui_kit::hairline(ui);
            ui.column()
                .w_fill()
                .px(16.0)
                .pt(12.0)
                .pb(16.0)
                .gap(8.0)
                .children(|ui| {
                    if let Some((message, tone)) = &self.source_message {
                        let color = match tone {
                            FlashTone::Info => theme::text2(),
                            FlashTone::Ok => theme::green(),
                            FlashTone::Err => theme::red(),
                        };
                        ui.row().w_fill().items_center().gap(6.0).children(|ui| {
                            match tone {
                                FlashTone::Ok => {
                                    ui.icon(IconName::Check).size(12.0).text_color(color);
                                }
                                FlashTone::Err => {
                                    ui.icon(IconName::Warning).size(12.0).text_color(color);
                                }
                                FlashTone::Info => {}
                            }
                            ui.text(message).text_size(11.5).text_color(color);
                        });
                    }
                    self.source_list(ui, intents);
                });
        });
    }

    /// 数据源页「通用配置」：脚本/解释器/超时集中在这里，单个源表单只渲染专有字段（ADR-0020）。
    fn common_config_section(&mut self, ui: &mut Ui<'_>, intents: &mut Vec<Intent>) {
        let common_fields = FieldSpec::parse(&self.common_schema);
        if common_fields.is_empty() {
            return;
        }
        let mut save_common = false;
        settings_section(ui, "通用配置", |ui| {
            ui.column()
                .w_fill()
                .px(16.0)
                .py(12.0)
                .gap(10.0)
                .children(|ui| {
                    ui.row().w_fill().items_center().gap(8.0).children(|ui| {
                        ui.text("所有数据源共享；单个源里显式配了就以源为准")
                            .text_size(11.0)
                            .text_color(theme::text3());
                        ui.spacer();
                        if ui.button("保存通用配置").small().primary().clicked() {
                            save_common = true;
                        }
                    });
                    // 布局：路径 / 脚本 / CLI 这类长值独占一行（否则单行输入框只能看到尾部），
                    // 解释器、超时等短值两列并排。
                    let mut rows: Vec<Vec<&FieldSpec>> = Vec::new();
                    let mut pending: Vec<&FieldSpec> = Vec::new();
                    for field in &common_fields {
                        if is_wide_field(&field.name) {
                            if !pending.is_empty() {
                                rows.push(std::mem::take(&mut pending));
                            }
                            rows.push(vec![field]);
                        } else {
                            pending.push(field);
                            if pending.len() == 2 {
                                rows.push(std::mem::take(&mut pending));
                            }
                        }
                    }
                    if !pending.is_empty() {
                        rows.push(pending);
                    }
                    for row in rows {
                        ui.row().w_fill().gap(14.0).items_start().children(|ui| {
                            for field in row {
                                ui.column().w_fill().gap(3.0).children(|ui| {
                                    ui.text(&field.title)
                                        .text_size(11.5)
                                        .text_color(theme::text2());
                                    let value =
                                        self.common_draft.entry(field.name.clone()).or_default();
                                    ui.text_input(value)
                                        .placeholder("未配置（用默认值）")
                                        .w_fill();
                                    if !field.description.is_empty() {
                                        ui.text(&field.description)
                                            .text_size(10.0)
                                            .text_color(theme::text3())
                                            .truncate();
                                    }
                                });
                            }
                        });
                    }
                    if let Some(error) = &self.common_error {
                        ui.text(format_args!("保存失败：{error}"))
                            .text_size(11.0)
                            .text_color(theme::red());
                    }
                });
        });
        if save_common && let Some(patch) = self.common_patch() {
            self.common_error = None;
            intents.push(Intent::SaveCommon(patch));
        }
    }

    /// 设置左栏：通用三段 + 触发器（数据源在独立「数据源」页）。
    fn settings_left(&mut self, ui: &mut Ui<'_>, chain_intents: &mut Vec<ChainIntent>) {
        let section = self.settings_section_filter();
        if section.as_deref() == Some("triggers") {
            settings_section(ui, "触发器", |ui| {
                chain_intents.extend(pages_trigger::triggers_section(ui, &mut self.chain));
            });
            return;
        }
        self.settings_left_general(ui);
        settings_section(ui, "触发器", |ui| {
            chain_intents.extend(pages_trigger::triggers_section(ui, &mut self.chain));
        });
    }

    /// 模板选择：两列卡片（可拉取/推送型），点「使用」进新建表单。
    fn template_list(&mut self, ui: &mut Ui<'_>, intents: &mut Vec<Intent>) {
        ui.row().w_fill().items_center().gap(8.0).children(|ui| {
            ui.text("选择数据源类型")
                .text_size(13.0)
                .font_semibold()
                .text_color(theme::text());
            ui.text("从模板开始，只填专有字段；建好后可再改")
                .text_size(11.0)
                .text_color(theme::text3());
            ui.spacer();
            if ui.button("取消").small().ghost().clicked() {
                intents.push(Intent::CancelCreate);
            }
        });
        ui.text("禅道 / GitLab / AWS PIF / WPS 建好后可直接拉取；标「推送型」的模板只接收外部系统推送。")
            .text_size(11.0)
            .text_color(theme::text3());
        if self.integrations.is_empty() {
            ui.text("服务端没有返回模板（确认 qs-serve 是新版本）。")
                .text_size(11.5)
                .text_color(theme::orange());
            return;
        }
        let templates = self.integrations.clone();
        for row in templates.chunks(2) {
            ui.row().w_fill().gap(10.0).items_start().children(|ui| {
                for template in row {
                    let tint = ui_kit::source_tint(&template.kind);
                    let tint_bg = ui_kit::source_tint_bg(&template.kind);
                    let icon = ui_kit::source_icon(&template.kind, None);
                    let mut choose = false;
                    ui.container(
                        Style::column()
                            .w_fill()
                            .p(12.0)
                            .gap(8.0)
                            .rounded(10.0)
                            .bg(theme::surface())
                            .border(1.0, theme::line()),
                    )
                    .hover(|style| style.bg(theme::hover()))
                    .children(|ui| {
                        ui.row().w_fill().gap(10.0).items_center().children(|ui| {
                            ui.row()
                                .w(34.0)
                                .h(34.0)
                                .rounded(9.0)
                                .bg(tint_bg)
                                .center()
                                .children(|ui| {
                                    ui.icon(icon).size(17.0).text_color(tint);
                                });
                            ui.column().w_fill().gap(2.0).children(|ui| {
                                ui.row().w_fill().gap(6.0).items_center().children(|ui| {
                                    ui.text(&template.name)
                                        .text_size(12.5)
                                        .font_semibold()
                                        .text_color(theme::text())
                                        .truncate();
                                    if template.push_only {
                                        ui_kit::chip(
                                            ui,
                                            "推送型",
                                            theme::orange(),
                                            theme::orange_bg(),
                                        );
                                    } else {
                                        ui_kit::chip(
                                            ui,
                                            "可拉取",
                                            theme::green(),
                                            theme::green_bg(),
                                        );
                                    }
                                });
                                ui.text(&template.description)
                                    .text_size(11.0)
                                    .text_color(theme::text3())
                                    .truncate();
                            });
                        });
                        ui.row().w_fill().items_center().gap(8.0).children(|ui| {
                            ui.text(&template.kind)
                                .text_size(10.0)
                                .text_color(theme::text3())
                                .truncate();
                            ui.spacer();
                            if ui.button("使用").small().primary().clicked() {
                                choose = true;
                            }
                        });
                    });
                    if choose {
                        intents.push(Intent::PickTemplate(template.clone()));
                    }
                }
                if row.len() == 1 {
                    // 奇数个模板时右侧占位，保证列宽与上一行一致。
                    ui.container(Style::column().w_fill()).children(|_ui| {});
                }
            });
        }
    }

    fn settings_left_general(&mut self, ui: &mut Ui<'_>) {
        let before = self.settings.clone();
        let mut float_toggle = false;
        settings_section(ui, "通用", |ui| {
            settings_row(
                ui,
                "主题",
                "跟随系统，或固定亮色 / 暗色",
                true,
                |ui| {
                    ui.segmented(&mut self.settings.theme)
                        .small()
                        .children(|group| {
                            group.item(ThemeChoice::System, "跟随系统");
                            group.item(ThemeChoice::Light, "亮色");
                            group.item(ThemeChoice::Dark, "暗色");
                        });
                },
            );
            settings_row(
                ui,
                "默认优先级",
                "手记待办时预填（数据源来的不预填）",
                false,
                |ui| {
                    let options: Vec<(String, String)> = ["", "P0", "P1", "P2", "P3"]
                        .iter()
                        .map(|priority| {
                            (
                                (*priority).to_owned(),
                                if priority.is_empty() {
                                    "无"
                                } else {
                                    *priority
                                }
                                .to_owned(),
                            )
                        })
                        .collect();
                    let mut value = self.settings.default_priority.clone().unwrap_or_default();
                    ui.select(&mut value, &options).small().w(90.0);
                    let normalized = (!value.is_empty()).then_some(value);
                    if normalized != self.settings.default_priority {
                        self.settings.default_priority = normalized;
                    }
                },
            );
            // 数据源来的待办默认不带截止，要带就在那个数据源的编辑表单里开。
            settings_row(ui, "默认截止", "只作用于手记待办", false, |ui| {
                ui.segmented(&mut self.settings.default_due)
                    .small()
                    .children(|group| {
                        group.item(DefaultDue::None, "不设");
                        group.item(DefaultDue::Today, "今天");
                        group.item(DefaultDue::Tomorrow, "明天");
                    });
            });
        });

        settings_section(ui, "通知与悬浮窗", |ui| {
            settings_row(
                ui,
                "桌面悬浮窗",
                "与标题栏那个开关同一份状态：开了立刻弹出，关掉只影响悬浮窗",
                true,
                |ui| {
                    // 点一下立刻生效（走 toggle_float，改完偏好还要开/关窗口）。
                    let mut enabled = self.settings.float_enabled;
                    if ui.switch(&mut enabled, "").changed() {
                        float_toggle = true;
                    }
                },
            );
            settings_row(
                ui,
                "悬浮窗数据范围",
                "悬浮窗只显示该范围的任务：全部 / 工作（有分组）/ 个人（无分组），改完即时生效",
                false,
                |ui| {
                    let options = [
                        (FloatScope::All, "全部"),
                        (FloatScope::Work, "工作"),
                        (FloatScope::Personal, "个人"),
                    ];
                    ui.select(&mut self.settings.float_scope, &options)
                        .small()
                        .w(110.0);
                },
            );
            settings_row(
                ui,
                "悬浮窗尺寸",
                "拖拽窗口边缘调整大小；尺寸自动记住",
                false,
                |ui| {
                    if ui
                        .button("重置悬浮窗尺寸")
                        .icon(IconName::Refresh)
                        .small()
                        .ghost()
                        .clicked()
                    {
                        self.settings
                            .set_float_size(float::DEFAULT_SIZE.0, float::DEFAULT_SIZE.1);
                    }
                },
            );
            settings_row(
                ui,
                "Dock 角标",
                "图标上显示未完成待办数",
                false,
                |ui| {
                    ui.switch(&mut self.settings.dock_badge, "");
                },
            );
            settings_row(
                ui,
                "系统通知",
                "cpui-notify · v1 未接入",
                false,
                |ui| {
                    ui.text("未接入").text_size(11.5).text_color(theme::text3());
                },
            );
        });

        // 任一控件改动即落盘（悬浮窗尺寸拖动结束后也会单独写回）。
        if float_toggle {
            self.toggle_float(ui);
        } else if self.settings != before {
            self.save_settings();
        }
    }

    /// 设置右栏：API 与 MCP / 关于。
    fn settings_right(&mut self, ui: &mut Ui<'_>) {
        settings_section(ui, "API 与 MCP", |ui| {
            ui_kit::kv_row(ui, "HTTP 服务", &self.base_url, true);
            ui_kit::kv_row(
                ui,
                "认证",
                if self.token.is_some() {
                    "Bearer token 已配置"
                } else {
                    "无 token（本机开发）"
                },
                false,
            );
            ui_kit::kv_row(ui, "MCP", "v1 未接入", false);
        });
        settings_section(ui, "关于", |ui| {
            ui_kit::kv_row(ui, "qs-todo", env!("CARGO_PKG_VERSION"), true);
            ui_kit::kv_row(ui, "CPUI", "0.3.0", false);
            ui_kit::kv_row(ui, "主题", "浅色 / 深色 / 跟随系统", false);
        });
        // 「数据」是只读信息，放右栏：左栏留给要操作的设置项，也把右栏的空白用起来。
        settings_section(ui, "数据", |ui| {
            ui_kit::kv_row(ui, "数据库", "设备库", true);
            ui_kit::kv_row(ui, "数据口径", "qs.view.v1", false);
        });
    }

    /// 集成源列表：每源一张卡片（状态点 / 名称+类型+凭据 / 摘要+上次拉取 / 主次操作 / 启停）。
    fn source_list(&mut self, ui: &mut Ui<'_>, intents: &mut Vec<Intent>) {
        if self.sources.is_empty() {
            self.source_empty_state(ui, intents);
            return;
        }
        let sources = self.sources.clone();
        for source in sources.iter() {
            let template = self
                .integrations
                .iter()
                .find(|template| template.kind == source.kind);
            let push_only = template
                .map(|template| template.push_only)
                .unwrap_or_else(|| source.kind == "push");
            let has_adapter = template.is_some();
            let last_error = source_last_error(&source.status);
            let last_poll = source_last_poll_label(&source.status);
            let kind_label = template
                .map(|template| template.name.clone())
                .unwrap_or_else(|| source.kind.clone());
            let icon = resolved_source_icon(&self.settings, &source.id);
            let tint = ui_kit::source_tint(&source.id);
            let tint_bg = ui_kit::source_tint_bg(&source.id);
            let summary = config_summary(source);
            let picker_open = self.icon_picker_for.as_deref() == Some(source.id.as_str());
            let confirming_delete = self.confirm_delete.as_deref() == Some(source.id.as_str());
            let mut toggle_picker = false;
            let mut editing = false;
            let mut ask_delete = false;
            let mut delete = false;
            let mut cancel_delete = false;
            let mut enabled = source.enabled;
            let mut toggled = false;

            ui.container(
                Style::column()
                    .w_fill()
                    .rounded(10.0)
                    .bg(theme::surface())
                    .border(1.0, theme::line()),
            )
            .children(|ui| {
                ui.row()
                    .w_fill()
                    .p(12.0)
                    .gap(12.0)
                    .items_center()
                    .children(|ui| {
                        // 图标：点击展开内嵌图标选择网格（CPUI 无弹层，网格展开在卡片下方）。
                        let (_, icon_response) = ui
                            .row()
                            .w(36.0)
                            .h(36.0)
                            .rounded(9.0)
                            .bg(tint_bg)
                            .center()
                            .hover(|style| style.ring(1.0, tint))
                            .children_with_response(|ui| {
                                ui.icon(icon).size(18.0).text_color(tint);
                            });
                        if icon_response.clicked() {
                            toggle_picker = true;
                        }
                        ui.column().w_fill().gap(4.0).children(|ui| {
                            ui.row().w_fill().gap(6.0).items_center().children(|ui| {
                                let dot_color = if !source.enabled {
                                    theme::text3()
                                } else if last_error.is_some() {
                                    theme::red()
                                } else {
                                    theme::green()
                                };
                                ui_kit::dot(ui, dot_color, 7.0);
                                ui.text(&source.name)
                                    .text_size(13.0)
                                    .font_semibold()
                                    .text_color(theme::text())
                                    .truncate();
                                ui_kit::chip(ui, &kind_label, theme::text2(), theme::hover());
                                if needs_credential(source) {
                                    if source.has_credential {
                                        ui_kit::chip(
                                            ui,
                                            "凭据已保存",
                                            theme::green(),
                                            theme::green_bg(),
                                        );
                                    } else {
                                        ui_kit::chip(
                                            ui,
                                            "凭据未配置",
                                            theme::orange(),
                                            theme::orange_bg(),
                                        );
                                    }
                                }
                                if !source.enabled {
                                    ui_kit::chip(ui, "已停用", theme::text3(), theme::hover());
                                }
                            });
                            ui.row().w_fill().gap(6.0).items_center().children(|ui| {
                                ui.text(&summary)
                                    .text_size(11.0)
                                    .text_color(theme::text3())
                                    .truncate();
                                ui.text("·").text_size(11.0).text_color(theme::text3());
                                let poll = if last_poll == "—" {
                                    "尚未拉取".to_owned()
                                } else {
                                    format!("上次拉取 {last_poll}")
                                };
                                ui.text(poll)
                                    .text_size(11.0)
                                    .text_color(theme::text3())
                                    .truncate();
                            });
                            if let Some(error) = last_error {
                                ui.row().w_fill().gap(5.0).items_center().children(|ui| {
                                    ui.icon(IconName::Warning)
                                        .size(11.0)
                                        .text_color(theme::red());
                                    ui.text(format!("上次失败：{error}"))
                                        .text_size(11.0)
                                        .text_color(theme::red())
                                        .truncate();
                                });
                            }
                        });
                        // 操作区：编辑为主按钮，测试/拉取/删除用图标按钮减轻堆叠；删除就地二次确认。
                        if confirming_delete {
                            ui.row().gap(4.0).items_center().children(|ui| {
                                if ui.button("确认删除").small().danger().clicked() {
                                    delete = true;
                                }
                                if ui.button("取消").small().ghost().clicked() {
                                    cancel_delete = true;
                                }
                            });
                        } else {
                            ui.row().gap(4.0).items_center().children(|ui| {
                                // 只有注册了 adapter 的类型才有「测试连接」；纯 push/cron 源没有可测的适配器。
                                if has_adapter
                                    && ui_kit::icon_button(ui, IconName::Zap, "测试连接").clicked()
                                {
                                    intents.push(Intent::Test(source.id.clone()));
                                }
                                if has_adapter
                                    && !push_only
                                    && ui_kit::icon_button(ui, IconName::Refresh, "立即拉取")
                                        .clicked()
                                {
                                    intents.push(Intent::Poll(source.id.clone()));
                                }
                                if ui
                                    .button("编辑")
                                    .icon(IconName::Edit)
                                    .small()
                                    .primary()
                                    .clicked()
                                {
                                    editing = true;
                                }
                                if ui_kit::icon_button(ui, IconName::Trash, "删除这个数据源")
                                    .clicked()
                                {
                                    ask_delete = true;
                                }
                            });
                        }
                        ui.switch(&mut enabled, "").tooltip("启用 / 停用这个数据源");
                        if enabled != source.enabled {
                            toggled = true;
                        }
                    });
                if picker_open {
                    ui.row().w_fill().px(12.0).pb(12.0).children(|ui| {
                        self.icon_picker(ui, &source.id);
                    });
                }
                if let Some((id, ok, message)) = &self.test_message
                    && id == &source.id
                {
                    let color = if *ok { theme::green() } else { theme::red() };
                    ui.row()
                        .w_fill()
                        .px(12.0)
                        .pb(10.0)
                        .pl(60.0)
                        .gap(5.0)
                        .items_center()
                        .children(|ui| {
                            ui.icon(if *ok {
                                IconName::Check
                            } else {
                                IconName::Warning
                            })
                            .size(11.0)
                            .text_color(color);
                            ui.text(format!(
                                "测试{}：{message}",
                                if *ok { "通过" } else { "失败" }
                            ))
                            .text_size(11.0)
                            .text_color(color);
                        });
                }
            });
            if toggled {
                intents.push(Intent::Toggle(source.id.clone(), enabled));
            }
            if delete {
                intents.push(Intent::DeleteSource(source.id.clone()));
            } else if ask_delete {
                self.confirm_delete = Some(source.id.clone());
            } else if cancel_delete {
                self.confirm_delete = None;
            }
            if editing {
                self.editing = Some(EditForm::from_item(source));
                self.icon_picker_for = None;
            } else if toggle_picker {
                self.icon_picker_for = if picker_open {
                    None
                } else {
                    Some(source.id.clone())
                };
            }
        }
    }

    /// 空态：没有数据源时给新建/模板入口与一句话说明。
    fn source_empty_state(&mut self, ui: &mut Ui<'_>, intents: &mut Vec<Intent>) {
        ui.container(
            Style::column()
                .w_fill()
                .py(28.0)
                .gap(8.0)
                .items_center(),
        )
        .children(|ui| {
            ui.row()
                .w(44.0)
                .h(44.0)
                .rounded(12.0)
                .bg(theme::inset())
                .center()
                .children(|ui| {
                    ui.icon(IconName::Database)
                        .size(20.0)
                        .text_color(theme::text3());
                });
            ui.text("还没有数据源")
                .text_size(13.5)
                .font_semibold()
                .text_color(theme::text2());
            ui.text("接入禅道 / GitLab / AWS PIF 等来源后，新条目会先进入消息待分诊，或直接进待办。")
                .text_size(11.5)
                .text_color(theme::text3());
            ui.row().gap(8.0).pt(4.0).children(|ui| {
                if ui
                    .button("新建数据源")
                    .icon(IconName::Plus)
                    .small()
                    .primary()
                    .clicked()
                {
                    intents.push(Intent::PickStart);
                }
                if ui.button("从模板开始").small().ghost().clicked() {
                    intents.push(Intent::PickStart);
                }
            });
        });
    }

    /// 内嵌图标选择网格：CPUI 0.1.4 无弹层/下拉浮层能力，展开在来源卡片下方避免被窗口裁切。
    fn icon_picker(&mut self, ui: &mut Ui<'_>, source_id: &str) {
        let current = self.settings.source_icon_name(source_id).map(str::to_owned);
        let fallback = ui_kit::source_icon(source_id, None);
        let mut picked: Option<IconName> = None;
        let mut reset = false;
        let mut close = false;
        ui.container(
            Style::column()
                .w_fill()
                .p(10.0)
                .gap(8.0)
                .rounded(10.0)
                .bg(theme::inset()),
        )
        .children(|ui| {
            ui.row().w_fill().items_center().gap(8.0).children(|ui| {
                ui_kit::section_label(ui, "来源图标");
                ui.text("点图标立即保存到 gui.json；不选则按来源类型自动映射")
                    .text_size(10.5)
                    .text_color(theme::text3());
                ui.spacer();
                if ui.button("恢复默认").small().ghost().clicked() {
                    reset = true;
                }
                if ui.button("收起").small().ghost().clicked() {
                    close = true;
                }
            });
            ui.container(Style::grid(36.0).gap(6.0)).children(|ui| {
                for icon in ui_kit::icons_for_picker() {
                    let active = current
                        .as_deref()
                        .and_then(ui_kit::icon_by_name)
                        .is_some_and(|selected| selected == icon)
                        || (current.is_none() && icon == fallback);
                    let (_, response) = ui
                        .row()
                        .w_fill()
                        .h(32.0)
                        .rounded(7.0)
                        .center()
                        .bg(if active {
                            theme::accent_weak()
                        } else {
                            theme::surface()
                        })
                        .hover(|style| style.bg(theme::hover()).ring(1.0, theme::line()))
                        .children_with_response(|ui| {
                            ui.icon(icon).size(15.0).text_color(if active {
                                theme::accent()
                            } else {
                                theme::text2()
                            });
                        });
                    if response.clicked() {
                        picked = Some(icon);
                    }
                }
            });
        });
        if let Some(icon) = picked {
            self.settings.set_source_icon(source_id, Some(icon.name()));
            self.save_settings();
            self.icon_picker_for = None;
        } else if reset {
            self.settings.set_source_icon(source_id, None);
            self.save_settings();
        }
        if close {
            self.icon_picker_for = None;
        }
    }

    fn edit_form(&mut self, ui: &mut Ui<'_>, intents: &mut Vec<Intent>) {
        let saving = self.saving_source;
        let Some(edit) = self.editing.as_mut() else {
            return;
        };
        let source_id = edit.id.clone();
        let kind = edit.kind.clone();
        let kind_label = self
            .integrations
            .iter()
            .find(|template| template.kind == edit.kind)
            .map(|template| template.name.clone())
            .unwrap_or_else(|| edit.kind.clone());
        let push_only = self
            .integrations
            .iter()
            .find(|template| template.kind == edit.kind)
            .map(|template| template.push_only)
            .unwrap_or(kind == "push");
        let tint = ui_kit::source_tint(&kind);
        ui.row().w_fill().gap(10.0).items_center().children(|ui| {
            ui.row()
                .w(34.0)
                .h(34.0)
                .rounded(9.0)
                .bg(ui_kit::source_tint_bg(&kind))
                .center()
                .children(|ui| {
                    ui.icon(ui_kit::source_icon(&kind, None))
                        .size(17.0)
                        .text_color(tint);
                });
            ui.column().w_fill().gap(2.0).children(|ui| {
                ui.row().gap(8.0).items_center().children(|ui| {
                    ui.text(format!("编辑：{}", edit.id))
                        .text_size(13.0)
                        .font_semibold()
                        .text_color(theme::text());
                    ui_kit::chip(ui, &kind_label, theme::purple(), theme::purple_bg());
                    if push_only {
                        ui_kit::chip(ui, "推送型", theme::orange(), theme::orange_bg());
                    } else {
                        ui_kit::chip(ui, "可拉取", theme::green(), theme::green_bg());
                    }
                });
                ui.text("带 * 的为必填；凭据已保存的不会回显，留空表示保持不变。")
                    .text_size(10.5)
                    .text_color(theme::text3());
            });
        });
        let has_credential = edit.has_credential;
        let fields = edit.fields.clone();

        Self::form_group_head(ui, "基本信息", "名称可改；标识创建后不可修改");
        Self::form_text_row(ui, "名称", true, |ui| {
            ui.text_input(&mut edit.name)
                .placeholder("显示名称，例如 禅道我的 Bug")
                .w_fill();
        });
        Self::form_text_row(ui, "标识", false, |ui| {
            ui.container(
                Style::row()
                    .w_fill()
                    .h(30.0)
                    .px(10.0)
                    .items_center()
                    .rounded(7.0)
                    .bg(theme::inset()),
            )
            .children(|ui| {
                ui.text(&source_id)
                    .text_size(12.0)
                    .text_color(theme::text2())
                    .truncate();
            });
            ui.text("本机凭据文件按此标识命名；创建后不可修改")
                .text_size(10.5)
                .text_color(theme::text3());
        });

        // 连接配置 / 凭据 / 本机环境：按 schema 分组渲染，x-common 字段不在这里出现。
        Self::schema_field_rows(
            ui,
            &fields,
            &mut edit.values,
            &mut edit.bools,
            &mut edit.secrets,
            has_credential,
            &source_id,
        );

        // 本机偏好：只写 gui.json，不进服务端 config（上面那些字段才是服务端配置）。
        Self::form_group_head(ui, "本机行为", "只存本机 gui.json，不写服务端");
        let mut auto_todo = self.settings.auto_todo_for(Some(&source_id));
        let mut auto_change: Option<bool> = None;
        if Self::form_switch_row(
            ui,
            "新消息直接进待办",
            "开：拉取/推送进来的新条目直接进待办；关：先进待分诊（默认关）",
            &mut auto_todo,
        ) {
            auto_change = Some(auto_todo);
        }
        let mut triage_today = self.settings.triage_today_for(Some(&source_id));
        let mut triage_change: Option<bool> = None;
        if Self::form_switch_row(
            ui,
            "转待办带今日截止",
            "分诊「转今日」时默认给今天 18:00 的截止；关掉就只建任务、不设截止",
            &mut triage_today,
        ) {
            triage_change = Some(triage_today);
        }

        if let Some(error) = &edit.error {
            Self::form_error_banner(ui, "保存失败", error);
        }
        ui.row().w_fill().items_center().gap(8.0).children(|ui| {
            let save = ui.button("保存").primary().small();
            let save = if saving { save.loading(true) } else { save };
            if save.clicked() && !saving {
                intents.push(Intent::SaveEdit(edit.clone()));
            }
            if ui.button("取消").small().ghost().clicked() && !saving {
                intents.push(Intent::CancelEdit);
            }
            if saving {
                ui.text("正在保存…")
                    .text_size(11.0)
                    .text_color(theme::text3());
            }
        });
        if let Some(value) = auto_change {
            self.settings.auto_todo.insert(source_id.clone(), value);
            self.save_settings();
        }
        if let Some(value) = triage_change {
            self.settings.set_triage_today(&source_id, value);
            self.save_settings();
        }
    }

    /// 表单分组标题（左中文组名 + 右灰色说明）。
    fn form_group_head(ui: &mut Ui<'_>, title: &str, note: &str) {
        ui.row().w_fill().items_center().gap(8.0).children(|ui| {
            ui.text(title)
                .text_size(11.5)
                .font_semibold()
                .text_color(theme::text2());
            if !note.is_empty() {
                ui.text(note).text_size(10.5).text_color(theme::text3());
            }
        });
    }

    /// 表单通用行：左标签（固定 150px，可带必填星号），右控件列；<940 宽改为上下堆叠。
    fn form_text_row(
        ui: &mut Ui<'_>,
        label: &str,
        required: bool,
        control: impl FnOnce(&mut Ui<'_>),
    ) {
        let narrow = ui.window_size().0 < 940.0;
        if narrow {
            ui.column().w_fill().gap(4.0).children(|ui| {
                Self::form_label_row(ui, label, required);
                control(ui);
            });
        } else {
            ui.row().w_fill().gap(10.0).items_start().children(|ui| {
                ui.row()
                    .w(150.0)
                    .h(30.0)
                    .gap(4.0)
                    .items_center()
                    .children(|ui| {
                        Self::form_label_row(ui, label, required);
                    });
                ui.column().w_fill().gap(3.0).children(|ui| {
                    control(ui);
                });
            });
        }
    }

    fn form_label_row(ui: &mut Ui<'_>, label: &str, required: bool) {
        ui.text(label).text_size(12.0).text_color(theme::text2());
        if required {
            ui.text("*").text_size(11.0).text_color(theme::red());
        }
    }

    /// 表单开关行：左侧标题、右侧开关 + 说明，和字段行左对齐。
    fn form_switch_row(ui: &mut Ui<'_>, title: &str, hint: &str, value: &mut bool) -> bool {
        let narrow = ui.window_size().0 < 940.0;
        let mut changed = false;
        if narrow {
            ui.column().w_fill().gap(3.0).children(|ui| {
                ui.row().w_fill().gap(8.0).items_center().children(|ui| {
                    ui.text(title).text_size(12.0).text_color(theme::text2());
                    ui.spacer();
                    changed = ui.switch(value, "").changed();
                });
                ui.text(hint).text_size(10.5).text_color(theme::text3());
            });
        } else {
            ui.row().w_fill().gap(10.0).items_start().children(|ui| {
                ui.row().w(150.0).h(30.0).items_center().children(|ui| {
                    ui.text(title).text_size(12.0).text_color(theme::text2());
                });
                ui.row().w_fill().gap(10.0).items_center().children(|ui| {
                    let mut toggle = *value;
                    let response = ui.switch(&mut toggle, "");
                    if response.changed() {
                        *value = toggle;
                        changed = true;
                    }
                    ui.text(hint).text_size(10.5).text_color(theme::text3());
                });
            });
        }
        changed
    }

    /// 表单错误提示条（红底 + 标题 + 具体原因，位置显眼但不弹窗）。
    fn form_error_banner(ui: &mut Ui<'_>, title: &str, error: &str) {
        ui.container(
            Style::row()
                .w_fill()
                .p(10.0)
                .gap(8.0)
                .items_start()
                .rounded(8.0)
                .bg(theme::red_bg())
                .border(1.0, theme::red()),
        )
        .children(|ui| {
            ui.icon(IconName::Warning)
                .size(14.0)
                .text_color(theme::red());
            ui.column().w_fill().gap(2.0).children(|ui| {
                ui.text(title)
                    .text_size(11.5)
                    .font_semibold()
                    .text_color(theme::red());
                ui.text(error).text_size(11.0).text_color(theme::red());
            });
        });
    }

    /// 按 schema 渲染分组字段：连接配置 / 凭据 / 本机环境；`x-common` 不在这里渲染。
    ///
    /// `credential_saved` = 该源已有已保存凭据（`has_credential`）；`source_id` 为空表示新建。
    /// <940 宽时改单栏堆叠，避免 150px 标签 + 输入框把表单挤成一条细缝。
    fn schema_field_rows(
        ui: &mut Ui<'_>,
        fields: &[FieldSpec],
        values: &mut HashMap<String, String>,
        bools: &mut HashMap<String, bool>,
        secrets: &mut HashMap<String, String>,
        credential_saved: bool,
        source_id: &str,
    ) {
        let config: Vec<&FieldSpec> = fields
            .iter()
            .filter(|field| !field.common && !field.secret && !field.locator)
            .collect();
        let credentials: Vec<&FieldSpec> = fields
            .iter()
            .filter(|field| !field.common && field.secret)
            .collect();
        let locators: Vec<&FieldSpec> = fields
            .iter()
            .filter(|field| !field.common && field.locator)
            .collect();
        if !config.is_empty() {
            Self::form_group_head(ui, "连接配置", "连接地址、范围等，写入服务端项目配置");
            for field in config {
                Self::schema_field_row(ui, field, values, bools, secrets, credential_saved);
            }
        }
        if !credentials.is_empty() {
            Self::form_group_head(ui, "凭据", "安全存储在本机，接口不回显原值");
            Self::credential_info_box(ui, credential_saved, source_id);
            for field in credentials {
                Self::schema_field_row(ui, field, values, bools, secrets, credential_saved);
            }
        }
        if !locators.is_empty() {
            Self::form_group_head(
                ui,
                "本机环境",
                "路径/解释器等只存本机 machine.json，不随配置同步；留空沿用当前值或默认值",
            );
            for field in locators {
                Self::schema_field_row(ui, field, values, bools, secrets, credential_saved);
            }
        }
    }

    /// 单行字段：标签 + 控件 + 说明；<940 宽时单栏堆叠。
    fn schema_field_row(
        ui: &mut Ui<'_>,
        field: &FieldSpec,
        values: &mut HashMap<String, String>,
        bools: &mut HashMap<String, bool>,
        secrets: &mut HashMap<String, String>,
        credential_saved: bool,
    ) {
        let narrow = ui.window_size().0 < 940.0;
        if narrow {
            ui.column().w_fill().gap(3.0).children(|ui| {
                Self::field_label_row(ui, field, credential_saved);
                Self::field_control(ui, field, values, bools, secrets, credential_saved);
                Self::field_hint(ui, field, 0.0);
            });
        } else {
            ui.column().w_fill().gap(3.0).children(|ui| {
                ui.row().w_fill().gap(10.0).items_center().children(|ui| {
                    ui.row().w(150.0).gap(4.0).items_center().children(|ui| {
                        Self::field_label_row(ui, field, credential_saved);
                    });
                    Self::field_control(ui, field, values, bools, secrets, credential_saved);
                });
                // 说明缩进到输入框起点，形成「标签—输入—说明」三层；英文键也放这里。
                Self::field_hint(ui, field, 160.0);
            });
        }
    }

    /// 凭据状态与存储位置说明（编辑/新建表单的「凭据」分组；`source_id` 为空表示新建）。
    fn credential_info_box(ui: &mut Ui<'_>, credential_saved: bool, source_id: &str) {
        let edit_mode = !source_id.is_empty();
        ui.container(
            Style::row()
                .w_fill()
                .p(10.0)
                .gap(10.0)
                .items_start()
                .rounded(8.0)
                .bg(theme::inset()),
        )
        .children(|ui| {
            ui.icon(IconName::Lock).size(14.0).text_color(theme::text2());
            ui.column().w_fill().gap(3.0).children(|ui| {
                let title = if edit_mode && credential_saved {
                    "凭据已安全保存，不回显明文"
                } else if edit_mode {
                    "尚未保存凭据"
                } else {
                    "保存后写入本机凭据文件"
                };
                ui.text(title)
                    .text_size(11.5)
                    .font_semibold()
                    .text_color(theme::text2());
                if edit_mode && credential_saved {
                    ui.text("留空保持不变，填写则覆盖已保存值；输入框右侧眼睛可切换显示本次输入。")
                        .text_size(10.5)
                        .text_color(theme::text3());
                    ui.text(format!("存储位置：{}", creds_file_display(source_id)))
                        .text_size(10.5)
                        .text_color(theme::text3());
                    ui.text("本机明文 JSON 文件（权限 0600，仅当前用户可读）；不随配置导出或同步。旧版本/机器层凭据另存于 machine.json；暂不支持单独清除，覆盖填写即可轮换。")
                        .text_size(10.5)
                        .text_color(theme::text3());
                } else if edit_mode {
                    ui.text("填写后保存到本机凭据文件；接口只返回是否已保存，不回显原值。")
                        .text_size(10.5)
                        .text_color(theme::text3());
                    ui.text(format!("存储位置：{}", creds_file_display(source_id)))
                        .text_size(10.5)
                        .text_color(theme::text3());
                    ui.text("本机明文 JSON 文件（权限 0600，仅当前用户可读）；不随配置导出或同步。旧版本/机器层凭据（machine.json）不在本页回显。")
                        .text_size(10.5)
                        .text_color(theme::text3());
                } else {
                    ui.text("填写后保存到本机；保存后显示「已保存」，以后留空即保持不变。")
                        .text_size(10.5)
                        .text_color(theme::text3());
                    ui.text(format!("存储位置：{}<来源ID>.json", creds_dir_display()))
                        .text_size(10.5)
                        .text_color(theme::text3());
                    ui.text("本机明文 JSON 文件（权限 0600，仅当前用户可读）；接口不回显原值、不随配置导出或同步。")
                        .text_size(10.5)
                        .text_color(theme::text3());
                }
            });
        });
    }

    /// 字段标签：中文名 + 必填星号 + 凭据状态 chip（已保存 / 未配置）。
    fn field_label_row(ui: &mut Ui<'_>, field: &FieldSpec, credential_saved: bool) {
        ui.text(field_label(&field.name))
            .text_size(12.0)
            .text_color(theme::text2());
        if field.required {
            ui.text("*").text_size(11.0).text_color(theme::red());
        }
        if field.secret {
            if credential_saved {
                ui_kit::chip(ui, "已保存", theme::green(), theme::green_bg());
            } else {
                // 编辑一个尚未保存凭据的源，或新建源：都提示还没配置。
                ui_kit::chip(ui, "未配置", theme::orange(), theme::orange_bg());
            }
        }
    }

    /// 字段输入控件：凭据走 password + 眼睛切换、boolean 走 checkbox、enum 走 select、其余 text_input。
    fn field_control(
        ui: &mut Ui<'_>,
        field: &FieldSpec,
        values: &mut HashMap<String, String>,
        bools: &mut HashMap<String, bool>,
        secrets: &mut HashMap<String, String>,
        credential_saved: bool,
    ) {
        if field.secret {
            let value = secrets.entry(field.name.clone()).or_default();
            let placeholder = if credential_saved {
                "已保存（留空表示不修改）"
            } else {
                "未保存，请输入凭据"
            };
            ui.text_input(value)
                .placeholder(placeholder)
                .password()
                .revealable()
                .w_fill();
        } else if field.kind == "boolean" {
            let value = bools.entry(field.name.clone()).or_insert(false);
            ui.checkbox(value, "启用");
        } else if !field.enum_options.is_empty() {
            let options: Vec<(String, String)> = field
                .enum_options
                .iter()
                .map(|option| (option.clone(), option_label(option)))
                .collect();
            let value = values.entry(field.name.clone()).or_default();
            ui.select(value, &options).w_fill();
        } else {
            let value = values.entry(field.name.clone()).or_default();
            ui.text_input(value).w_fill();
        }
    }

    /// 字段说明（`indent` = 缩进宽度，单栏时为 0）。
    fn field_hint(ui: &mut Ui<'_>, field: &FieldSpec, indent: f32) {
        let hint = match field_label(&field.name) == field.name {
            true => field.description.clone(),
            false if field.description.is_empty() => field.name.clone(),
            false => format!("{} · {}", field.name, field.description),
        };
        if !hint.is_empty() {
            ui.row().w_fill().pl(indent).children(|ui| {
                ui.text(hint).text_size(10.5).text_color(theme::text3());
            });
        }
    }

    fn create_form(&mut self, ui: &mut Ui<'_>, intents: &mut Vec<Intent>) {
        let saving = self.saving_source;
        let Some(form) = self.creating.as_mut() else {
            return;
        };
        let kind = form.kind.clone();
        let kind_label = self
            .integrations
            .iter()
            .find(|template| template.kind == form.kind)
            .map(|template| template.name.clone())
            .unwrap_or_else(|| form.kind.clone());
        let tint = ui_kit::source_tint(&kind);
        ui.row().w_fill().gap(10.0).items_center().children(|ui| {
            ui.row()
                .w(34.0)
                .h(34.0)
                .rounded(9.0)
                .bg(ui_kit::source_tint_bg(&kind))
                .center()
                .children(|ui| {
                    ui.icon(ui_kit::source_icon(&kind, None))
                        .size(17.0)
                        .text_color(tint);
                });
            ui.column().w_fill().gap(2.0).children(|ui| {
                ui.row().gap(8.0).items_center().children(|ui| {
                    // 上方分段标题已是「新建数据源」，这里说明当前步骤，避免同一标题连出三次。
                    ui.text("填写数据源信息")
                        .text_size(13.0)
                        .font_semibold()
                        .text_color(theme::text());
                    ui_kit::chip(ui, &kind_label, theme::purple(), theme::purple_bg());
                    if form.push_only {
                        ui_kit::chip(ui, "推送型", theme::orange(), theme::orange_bg());
                    } else {
                        ui_kit::chip(ui, "可拉取", theme::green(), theme::green_bg());
                    }
                });
                ui.text("带 * 的为必填；凭据保存后不回显，以后留空即保持不变。")
                    .text_size(10.5)
                    .text_color(theme::text3());
            });
        });
        let fields = form.fields.clone();

        Self::form_group_head(
            ui,
            "基本信息",
            "标识唯一且创建后不可修改；名称可留空（默认用标识）",
        );
        Self::form_text_row(ui, "标识", true, |ui| {
            ui.text_input(&mut form.id)
                .placeholder("唯一标识，如 zentao:main")
                .w_fill();
            ui.text("只允许字母 / 数字 / - _ : .；本机凭据文件按此标识命名")
                .text_size(10.5)
                .text_color(theme::text3());
        });
        Self::form_text_row(ui, "名称", false, |ui| {
            ui.text_input(&mut form.name)
                .placeholder("显示名，留空默认用标识")
                .w_fill();
        });
        if fields.iter().any(|field| field.common) {
            ui.text("脚本 / 解释器 / 超时在「通用配置」里统一设置；这里只填本源专有项。")
                .text_size(10.5)
                .text_color(theme::text3());
        }
        Self::schema_field_rows(
            ui,
            &fields,
            &mut form.values,
            &mut form.bools,
            &mut form.secrets,
            false,
            "",
        );
        if form.push_only {
            ui.text("推送型数据源：外部系统把条目推到本机（回调接入 v1 未实现）。")
                .text_size(11.5)
                .text_color(theme::text3());
        }
        if let Some(error) = &form.error {
            Self::form_error_banner(ui, "创建失败", error);
        }
        ui.row().w_fill().items_center().gap(8.0).children(|ui| {
            let create = ui.button("创建并启用").primary().small();
            let create = if saving { create.loading(true) } else { create };
            if create.clicked() && !saving {
                intents.push(Intent::Create(form.clone()));
            }
            if ui.button("取消").small().ghost().clicked() && !saving {
                intents.push(Intent::CancelCreate);
            }
            if saving {
                ui.text("正在创建…")
                    .text_size(11.0)
                    .text_color(theme::text3());
            }
        });
    }

    // ---------------------------------------------------------------- 悬浮窗

    fn float_window(&mut self, ui: &mut Ui<'_>) {
        let error = self.error.clone();
        let snapshot = self.snapshot.clone();
        // 悬浮窗数据范围：All 全收 / Work 有分组 / Personal 无分组（口径在 settings::FloatScope）。
        let scoped_tasks: Vec<TaskItem> = snapshot
            .as_ref()
            .map(|snapshot| {
                snapshot
                    .items
                    .iter()
                    .filter(|item| self.settings.float_scope.accepts(item))
                    // 悬浮窗只放还没办的事：已办任务留在主窗，不占这一屏。
                    .filter(|item| item.status != "done")
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        // 乐观隐藏刚点过的分诊项：serve 回包前不再出现，避免同一行被连点两次。
        let inbox_items: Vec<InboxItem> = self
            .inbox
            .as_ref()
            .map(|inbox| {
                inbox
                    .items
                    .iter()
                    .filter(|item| !item.is_triaged() && !self.triage_hidden(&item.id))
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        // 最近解决：snapshot 已按 completed_at 取前 3 条，这里再套一次数据范围。
        let done_items: Vec<TaskItem> = snapshot
            .as_ref()
            .map(|snapshot| {
                snapshot
                    .done
                    .iter()
                    .filter(|item| self.settings.float_scope.accepts(item))
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        // 「还有 N 条」只数列表外的；已完成沉到「最近解决」组，不再算进提示。
        // 卡片按「total - tasks 数量」算「还有 N 条」；已完成单独在「最近解决」组，不计入 total。
        let shown = scoped_tasks.len() + done_items.len();
        let hidden = snapshot
            .as_ref()
            .map(|snapshot| snapshot.total.saturating_sub(shown))
            .unwrap_or(0);
        let total = scoped_tasks.len() + hidden;
        let data = float::FloatData {
            inbox: &inbox_items,
            done: &done_items,
            tasks: &scoped_tasks,
            as_of: snapshot
                .as_ref()
                .map(|snapshot| snapshot.fetched_at.as_str())
                .unwrap_or(""),
            total,
            scope: self.settings.float_scope,
            sort: self.settings.sort_mode,
            source_icons: &self.settings.source_icons,
            error: error.as_deref(),
        };
        let action = float::ui(ui, &mut self.float, &data);
        match action {
            Some(float::FloatAction::Complete(id)) => self.send(Action::Complete(id)),
            Some(float::FloatAction::Reopen(id)) => self.send(Action::Reopen(id)),
            Some(float::FloatAction::Capture(title)) => {
                self.send(Action::AddTask {
                    title,
                    due_at: None,
                    priority: None,
                    tags: Vec::new(),
                });
            }
            Some(float::FloatAction::TriageToday { item_id, title }) => {
                self.mark_triage_optimistic(&item_id);
                // 从收件箱快照补齐来源信息（悬浮窗只给 item_id/title）。
                let item = self
                    .inbox
                    .as_ref()
                    .and_then(|inbox| inbox.items.iter().find(|item| item.id == item_id))
                    .cloned();
                let priority = item
                    .as_ref()
                    .and_then(|item| item.priority.clone())
                    .and_then(|raw| match raw.as_str() {
                        "1" => Some("P0".to_owned()),
                        "2" => Some("P1".to_owned()),
                        "3" => Some("P2".to_owned()),
                        "4" => Some("P3".to_owned()),
                        _ => None,
                    });
                let source = item.as_ref().map(|item| item.source.clone());
                let due_at = self.triage_due(source.as_deref());
                self.send(Action::Chain(pages_trigger::ChainIntent::Triage {
                    item_id,
                    choice: pages_trigger::TriageChoice::ValidTodo {
                        title,
                        priority,
                        due_at,
                        source_id: source,
                        external_id: item.as_ref().and_then(|item| item.external_id.clone()),
                        url: item.as_ref().and_then(|item| item.url.clone()),
                        ext: item.as_ref().and_then(task_ext_from_inbox),
                    },
                }));
            }
            Some(float::FloatAction::TriageInvalid(item_id)) => {
                self.mark_triage_optimistic(&item_id);
                self.send(Action::Chain(pages_trigger::ChainIntent::Triage {
                    item_id,
                    choice: pages_trigger::TriageChoice::Invalid {
                        reason: "not_mine".to_owned(),
                        note: String::new(),
                    },
                }));
            }
            // 悬浮窗打开原文：与今日页同一个 `open_url`，失败给 toast 不打断操作。
            Some(float::FloatAction::OpenUrl(url)) if !open_url(&url) => {
                ui.toast("打开原文失败（链接无效或浏览器不可用）");
            }
            Some(float::FloatAction::OpenUrl(_)) => {}
            Some(float::FloatAction::CopyTitle(title)) => {
                ui.copy_text(&title);
                self.float.copied_at = Some(Instant::now());
                // 1.4s 后要重绘一次把脚注提示收回去（否则会停到下一次交互）。
                ui.request_repaint_after(Duration::from_millis(1400));
            }
            Some(float::FloatAction::Rename { id, title }) => {
                let previous = snapshot
                    .as_ref()
                    .and_then(|snapshot| {
                        snapshot
                            .items
                            .iter()
                            .chain(snapshot.done.iter())
                            .find(|item| item.id == id)
                            .map(|item| item.title.clone())
                    })
                    .unwrap_or_default();
                self.send(Action::UpdateTask {
                    id,
                    patch: serde_json::json!({ "title": title }),
                    previous: serde_json::json!({ "title": previous }),
                });
            }
            Some(float::FloatAction::OpenMain) => {
                ui.open_window(Window::MAIN, main_options());
            }
            Some(float::FloatAction::Hide) => {
                // 隐藏 = 关掉悬浮窗并把偏好写回设置（下次启动不再自动弹）。
                self.settings.float_enabled = false;
                self.save_settings();
                ui.close_window();
            }
            None => {}
        }
        // 尺寸持久化：稳定 300ms 才写一次 gui.json，拖动过程不逐帧写盘。
        let (width, height) = ui.window_size();
        if let Some(size) = self
            .float
            .observe_size((width, height), self.settings.float_size())
        {
            self.settings.set_float_size(size.0, size.1);
            self.save_settings();
        } else if self.float.size_settling() {
            // 拖拽停了以后补一帧让尺寸落盘（以前靠 worker 的 300ms 心跳唤醒）。
            ui.request_repaint_after(float::SIZE_SETTLE);
        }
    }
}

/// 品牌字（`main_options` 里注册的第一个自定义字体栈：Futura，缺失时回落系统字体）。
const BRAND_FONT: FontKind = FontKind::Custom(0);

/// 主窗选项（`main.rs` 启动与重开主窗共用）：整合标题栏 + 品牌字体。
pub fn main_options() -> cpui::Options {
    let mut options = cpui::Options::new("QS-TODO")
        .app_id(crate::APP_ID)
        .size(1120, 760)
        .min_size(880, 600)
        .resizable(true)
        .integrated_title_bar(true)
        .fonts(brand_fonts());
    // Windows/Linux 的任务栏图标；macOS 的 Dock 图标由 `macos::install` 设置。
    if let Some(icon) = crate::macos::app_icon() {
        options = options.icon(icon);
    }
    options
}

/// 界面字体（系统默认）+ 品牌字栈（第 0 个 = `BRAND_FONT`）。
///
/// 品牌字优先 macOS 自带 Futura（几何现代，配全大写 QS-TODO）；其后依次回落
/// Avenir Next / Helvetica Neue，全部缺失时 FontStack 继续用界面字体，不 panic。
fn brand_fonts() -> FontSet {
    let mut fonts = FontSet::default();
    fonts.add(
        FontStack::proportional(vec![
            FontSpec::Name("Futura".to_owned()),
            FontSpec::Name("Avenir Next".to_owned()),
            FontSpec::Name("Helvetica Neue".to_owned()),
        ])
        .weight(FontWeight::SEMIBOLD),
    );
    fonts
}

/// 品牌标：20×20 圆角方块 + 白色 `q`（标题栏左侧）。
fn brand_mark(ui: &mut Ui<'_>) {
    ui.row()
        .w(20.0)
        .h(20.0)
        .rounded(6.0)
        .bg(theme::accent())
        .center()
        .children(|ui| {
            ui.text("Q")
                .text_size(12.0)
                .font(BRAND_FONT)
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme::on_accent());
        });
}

impl App for GuiApp {
    fn ui(&mut self, ui: &mut Ui<'_>) {
        // 亮/暗两套主题交给 CPUI 解析（外观跟随用户选择），自绘色再按生效明暗取 palette。
        // 悬浮窗是无边框透明置顶小窗：hover 的缓动会让整窗每帧重绘（看着像在闪），
        // 所以这一路把动效时长归零——鼠标划过只做一次干脆的换色；主窗仍保留 0.12s。
        let float = self.headless_float || ui.window() == float::window();
        let (mut light, mut dark) = (theme::light(), theme::dark());
        if float {
            light.motion = 0.0;
            dark.motion = 0.0;
        }
        ui.set_themes(light, dark);
        ui.set_appearance(match self.settings.theme {
            ThemeChoice::System => Appearance::System,
            ThemeChoice::Light => Appearance::Light,
            ThemeChoice::Dark => Appearance::Dark,
        });
        theme::set_dark(ui.theme().is_dark());
        if float {
            self.float_window(ui);
            return;
        }
        self.main_position = ui.window_position();
        self.main_size = ui.window_size();
        // Dock 角标（macOS 是 Dock tile 数字）：未完成待办数。
        if self.settings.dock_badge {
            let todo = self.todo_count();
            if todo > 0 {
                ui.set_badge(todo);
            } else {
                ui.clear_badge();
            }
        } else {
            ui.clear_badge();
        }
        self.boot(ui);
        self.audit_seed();
        self.root(ui);
        if let Some(message) = self.chain.take_message() {
            ui.toast(message);
        }
        if let Some(message) = self.notice.take() {
            ui.toast(message);
        }
        self.audit_tick(ui);
    }

    fn update(&mut self, app: &mut AppControl<'_>) {
        self.ensure_tray(app);
        if self.worker.is_none() {
            self.worker = Some(spawn_worker(
                self.base_url.clone(),
                self.token.clone(),
                app.waker(),
            ));
        }
        let drain = self
            .worker
            .as_ref()
            .map(|(_, rx)| {
                let mut updates = Vec::new();
                loop {
                    match rx.try_recv() {
                        Ok(update) => updates.push(update),
                        Err(TryRecvError::Empty) => break,
                        Err(TryRecvError::Disconnected) => break,
                    }
                }
                updates
            })
            .unwrap_or_default();
        for update in drain {
            match update {
                Update::Snapshot(snapshot) => {
                    self.snapshot = Some(*snapshot);
                    self.error = None;
                }
                Update::Executions(executions) => self.executions = Some(*executions),
                Update::Trash(trash) => self.trash = *trash,
                Update::Inbox(inbox) => {
                    let inbox = *inbox;
                    self.auto_todo_new(&inbox);
                    self.inbox = Some(inbox);
                    self.triage_optimistic
                        .retain(|(_, at)| at.elapsed() < Duration::from_secs(5));
                }
                Update::Summary(summary) => self.summary = Some(*summary),
                Update::Board(board) => self.board = Some(*board),
                Update::Sources(sources) => {
                    self.sources = sources;
                    if let Some(audit) = self.audit.clone()
                        && let Some(target) = audit.edit
                        && self.editing.is_none()
                        && let Some(item) = self.sources.iter().find(|item| item.id == target)
                    {
                        self.editing = Some(EditForm::from_item(item));
                    }
                }
                Update::SourceDeleted(id) => {
                    self.sources.retain(|source| source.id != id);
                    self.confirm_delete = None;
                    if self.editing.as_ref().is_some_and(|edit| edit.id == id) {
                        self.editing = None;
                    }
                    if self.icon_picker_for.as_deref() == Some(id.as_str()) {
                        self.icon_picker_for = None;
                    }
                    self.source_message = Some((format!("已删除数据源：{id}"), FlashTone::Ok));
                }
                Update::Integrations(catalog) => {
                    self.integrations = catalog.items;
                    self.common_schema = catalog.common_schema;
                    self.common_defaults = catalog.common_defaults;
                    self.reset_common_draft();
                }
                Update::ServeSettings(settings) => {
                    self.serve_settings = settings;
                    self.reset_common_draft();
                }
                Update::Polled { id, result } => {
                    self.source_message = Some(match result {
                        Ok(result) => {
                            let note = result
                                .note
                                .as_deref()
                                .map(|note| format!("（{note}）"))
                                .unwrap_or_default();
                            (
                                format!(
                                    "{id}：拉取 {} 条，新增 {}，丢弃 {}{note}",
                                    result.polled, result.ingested, result.dropped
                                ),
                                FlashTone::Ok,
                            )
                        }
                        Err(error) => (format!("{id}：拉取失败 {error}"), FlashTone::Err),
                    });
                }
                Update::SourceSaved(source) => {
                    let source = *source;
                    if let Some(existing) = self
                        .sources
                        .iter_mut()
                        .find(|existing| existing.id == source.id)
                    {
                        *existing = source.clone();
                    } else {
                        self.sources.push(source.clone());
                    }
                    self.saving_source = false;
                    self.source_message = Some((format!("已保存：{}", source.id), FlashTone::Ok));
                    self.picking = false;
                    self.editing = None;
                    self.creating = None;
                }
                Update::SourceToggled(source) => {
                    let source = *source;
                    if let Some(existing) = self
                        .sources
                        .iter_mut()
                        .find(|existing| existing.id == source.id)
                    {
                        *existing = source.clone();
                    } else {
                        self.sources.push(source.clone());
                    }
                    self.source_message = Some((
                        format!(
                            "已{}：{}",
                            if source.enabled { "启用" } else { "停用" },
                            source.id
                        ),
                        FlashTone::Ok,
                    ));
                }
                Update::SourceFailed {
                    action,
                    error,
                    form,
                } => {
                    if form {
                        if let Some(edit) = self.editing.as_mut() {
                            edit.error = Some(error.clone());
                        }
                        if let Some(creating) = self.creating.as_mut() {
                            creating.error = Some(error.clone());
                        }
                    }
                    self.saving_source = false;
                    self.source_message = Some((format!("{action}失败：{error}"), FlashTone::Err));
                }
                Update::Tested { id, result } => {
                    self.test_message = Some(match result {
                        Ok(test) => (id, test.ok, test.error.unwrap_or_else(|| "ok".to_owned())),
                        Err(error) => (id, false, error),
                    });
                }
                Update::Chain(chain) => self.chain.on_chain(*chain),
                Update::DryRun(value) => self.chain.on_dry_run(&value),
                Update::ChainMessage(message) => self.chain.flash(message),
                Update::Error(err) => self.error = Some(err),
                Update::TaskFailed {
                    id,
                    previous,
                    error,
                } => {
                    if let Some(snapshot) = self.snapshot.as_mut()
                        && let Some(item) = snapshot.items.iter_mut().find(|item| item.id == id)
                    {
                        apply_task_patch(item, &previous);
                    }
                    // 抽屉里的输入保留（用户可修改后重试），只提示失败原因。
                    self.notice = Some(format!("保存失败：{error}"));
                    self.error = Some(error);
                }
                Update::ReorderFailed { previous, error } => {
                    self.restore_order(&previous);
                    self.notice = Some(format!("排序未生效：{error}"));
                    self.error = Some(error);
                }
            }
        }
        // 点 Dock 图标把 app 重新打开（悬浮窗还在、主窗关掉了时最常见）：把主窗叫回来。
        // cpui 已经把 macOS 的 reopen 接到 `reopened()` 上，这里只负责开 / 聚焦主窗。
        if app.reopened() {
            if !app.windows().contains(&Window::MAIN) {
                app.open_window(Window::MAIN, main_options());
            }
            app.focus_window(Window::MAIN);
        }
        // 菜单栏（托盘）动作：cpui-desktop 的 Tray 已通过 Wake 唤醒本帧。
        let events: Vec<_> = self
            .tray
            .as_ref()
            .map(|tray| tray.events().collect())
            .unwrap_or_default();
        for event in events {
            match event {
                cpui_desktop::TrayEvent::Menu(id) if id == "open-main" => {
                    if !app.windows().contains(&Window::MAIN) {
                        app.open_window(Window::MAIN, main_options());
                    }
                    app.focus_window(Window::MAIN);
                }
                cpui_desktop::TrayEvent::Menu(id) if id == "toggle-float" => {
                    self.settings.float_enabled = !self.settings.float_enabled;
                    self.save_settings();
                }
                cpui_desktop::TrayEvent::Menu(id) if id == "quit" => app.quit(),
                // 没有菜单的平台上点图标等同「打开主窗」。
                cpui_desktop::TrayEvent::Clicked => {
                    if !app.windows().contains(&Window::MAIN) {
                        app.open_window(Window::MAIN, main_options());
                    }
                    app.focus_window(Window::MAIN);
                }
                _ => {}
            }
        }
        if app.windows().is_empty() && self.audit.is_none() {
            app.quit();
        }
        // 菜单栏图标 tooltip：待办数变化才更新。
        let todo = self.todo_count();
        if self.tray_tooltip != Some(todo) {
            self.tray_tooltip = Some(todo);
            if let Some(tray) = self.tray.as_ref() {
                tray.set_tooltip(&format!("QS-TODO · {todo} 条待办"));
            }
        }
        self.sync_float(app);
        self.sync_tray_menu();
    }
}

impl GuiApp {
    /// 把偏好写回 `~/.qs-todo/gui.json`（失败不阻塞使用，下次启动回落默认）。
    fn save_settings(&self) {
        if let Err(error) = self.settings.save() {
            eprintln!("qs-app: 保存设置失败：{error}");
        }
    }

    /// 「上次拉取」文案：所有源里最近的一次拉取；一个都取不到显示 —。
    fn last_poll_label(&self) -> String {
        source_last_poll_label(
            &self
                .sources
                .iter()
                .filter_map(|source| {
                    let minutes = source_last_poll_minutes(&source.status)?;
                    Some((minutes, source.status.clone()))
                })
                .min_by_key(|(minutes, _)| *minutes)
                .map(|(_, status)| status)
                .unwrap_or(Value::Null),
        )
    }

    /// 「新消息直接进待办」的来源：本会话刷出来的新条目立刻建成待办（不再进待分诊）。
    ///
    /// 首帧只记基线：否则重启后整箱历史消息会被一次性灌成待办。
    fn auto_todo_new(&mut self, inbox: &InboxSnapshot) {
        if self.inbox_seen.is_none() {
            self.inbox_seen = Some(inbox.items.iter().map(|item| item.id.clone()).collect());
            return;
        }
        let mut intents = Vec::new();
        for item in inbox.items.iter().filter(|item| !item.is_triaged()) {
            let fresh = self
                .inbox_seen
                .as_mut()
                .is_some_and(|seen| seen.insert(item.id.clone()));
            if !fresh || !self.settings.auto_todo_for(Some(item.source.as_str())) {
                continue;
            }
            intents.push((item.id.clone(), self.inbox_todo_intent(item)));
        }
        for (item_id, intent) in intents {
            self.mark_triage_optimistic(&item_id);
            self.send(Action::Chain(intent));
        }
    }

    /// 收件箱条目 → 「转今日待办」意图（悬浮窗分诊与自动进待办共用同一口径）。
    fn inbox_todo_intent(&self, item: &InboxItem) -> ChainIntent {
        ChainIntent::Triage {
            item_id: item.id.clone(),
            choice: TriageChoice::ValidTodo {
                title: item.title.clone(),
                priority: pages_trigger::triage_priority(item.priority.as_deref()),
                due_at: self.triage_due(Some(item.source.as_str())),
                source_id: Some(item.source.clone()),
                external_id: item.external_id.clone(),
                url: item.url.clone(),
                ext: task_ext_from_inbox(item),
            },
        }
    }

    /// 分诊转待办的截止：跟着数据源偏好走，默认不带（设置页可按源打开「转待办带今日截止」）。
    fn triage_due(&self, source: Option<&str>) -> Option<String> {
        self.settings.triage_today_for(source).then(today_due)
    }

    /// 给分诊意图补上截止（`TriageChoice::ValidTodo` 的 due_at 只有 app 层填得出来）。
    fn with_triage_due(&self, intent: ChainIntent) -> ChainIntent {
        match intent {
            ChainIntent::Triage {
                item_id,
                choice:
                    TriageChoice::ValidTodo {
                        title,
                        priority,
                        source_id,
                        external_id,
                        url,
                        ext,
                        due_at: _,
                    },
            } => {
                let due_at = self.triage_due(source_id.as_deref());
                ChainIntent::Triage {
                    item_id,
                    choice: TriageChoice::ValidTodo {
                        title,
                        priority,
                        due_at,
                        source_id,
                        external_id,
                        url,
                        ext,
                    },
                }
            }
            other => other,
        }
    }

    /// 悬浮窗开/关：改偏好并立刻让它生效。
    ///
    /// 打开直接 `ui.open_window`（当帧末生效）；关闭只能靠 `update()` 里的 `sync_float`
    /// （cpui 的 `close_window` 只关当前窗口），所以这里唤醒一次。
    fn toggle_float(&mut self, ui: &mut Ui<'_>) {
        self.settings.float_enabled = !self.settings.float_enabled;
        self.save_settings();
        if self.settings.float_enabled {
            let size = self.settings.float_size().unwrap_or(float::DEFAULT_SIZE);
            ui.open_window(
                float::window(),
                float::options_near(self.main_position, self.main_size, size),
            );
            self.float_shown = true;
        } else {
            ui.waker().wake();
        }
    }

    /// 首次 update 时创建菜单栏托盘（cpui-desktop 要求事件循环已运行、在主线程）。
    fn ensure_tray(&mut self, app: &mut AppControl<'_>) {
        if self.tray.is_some() || self.audit.is_some() {
            return;
        }
        let Some(icon) = crate::macos::tray_icon() else {
            return;
        };
        match cpui_desktop::Tray::new(crate::APP_ID, &icon) {
            Ok(tray) => {
                tray.wake_with(app.waker());
                tray.set_menu(&self.tray_menu());
                let todo = self.todo_count();
                tray.set_tooltip(&format!("QS-TODO · {todo} 条待办"));
                self.tray_tooltip = Some(todo);
                self.tray_float_checked = Some(self.settings.float_enabled);
                self.tray = Some(tray);
            }
            Err(error) => eprintln!("qs-app: 菜单栏图标不可用：{error}"),
        }
    }

    /// 托盘菜单：悬浮窗用勾选项表示状态，标签与主窗品牌一致。
    fn tray_menu(&self) -> cpui_desktop::TrayMenu {
        cpui_desktop::TrayMenu::new()
            .item(cpui_desktop::TrayItem::new("open-main", "打开主窗"))
            .item(
                cpui_desktop::TrayItem::new("toggle-float", "悬浮窗")
                    .checked(self.settings.float_enabled),
            )
            .separator()
            .item(cpui_desktop::TrayItem::new("quit", "退出 QS-TODO"))
    }

    /// 悬浮窗状态变化后同步菜单勾选态（设置页/悬浮窗自己关闭都要跟上）。
    fn sync_tray_menu(&mut self) {
        let checked = self.settings.float_enabled;
        if self.tray_float_checked == Some(checked) {
            return;
        }
        let Some(tray) = self.tray.as_ref() else {
            return;
        };
        tray.set_menu(&self.tray_menu());
        self.tray_float_checked = Some(checked);
    }

    /// 按偏好开/关悬浮窗（cpui 0.1.4 只有 open/close，没有 hide/show）。
    fn sync_float(&mut self, app: &mut AppControl<'_>) {
        if self.audit.is_some() {
            return;
        }
        let open = app.windows().contains(&float::window());
        if open {
            self.float_shown = true;
        }
        // 开过又被关掉 = 用户点了悬浮窗自己的关闭按钮，把开关同步回来，别让下次数据变化又冒出来。
        if self.settings.float_enabled && !open && self.float_shown {
            self.settings.float_enabled = false;
            self.float_shown = false;
            self.save_settings();
            return;
        }
        if self.settings.float_enabled && !open {
            let size = self.settings.float_size().unwrap_or(float::DEFAULT_SIZE);
            app.open_window(
                float::window(),
                float::options_near(self.main_position, self.main_size, size),
            );
        } else if !self.settings.float_enabled && open {
            app.close_window(float::window());
            self.float_shown = false;
        }
    }
}

// ---------------------------------------------------------------- 后台线程

/// 启动后台线程：动作 + 事件轮询；`seq` 前进才重取快照；收件箱/统计/注册表每 2s 兜底。
fn spawn_worker(
    base_url: String,
    token: Option<String>,
    waker: Waker,
) -> (Sender<Action>, Receiver<Update>) {
    let (tx_action, rx_action) = channel::<Action>();
    let (tx_update, rx_update) = channel::<Update>();
    std::thread::spawn(move || {
        let client = GuiClient::new(&base_url, token);
        let mut last_seq = 0u64;
        let mut sent_initial = false;
        let mut last_sources: Vec<SourceItem> = Vec::new();
        let mut log_query = "limit=200".to_owned();
        let mut last_sources_at = Instant::now() - Duration::from_secs(10);
        let mut last_settings_at = Instant::now() - Duration::from_secs(10);
        let mut said_integrations = false;
        let mut last_summary_at = Instant::now() - Duration::from_secs(10);
        let mut last_chain_at = Instant::now() - Duration::from_secs(10);
        // 只有「有东西真的变了」才唤醒 UI：cpui 的 Wake = update + redraw_all，
        // 无条件 wake 会让每个窗口每 300ms 整窗重排重绘一次（透明悬浮窗上就是肉眼闪烁）。
        let mut last_chain: Option<ChainSnapshot> = None;
        let mut last_inbox: Option<InboxSnapshot> = None;
        let mut last_summary: Option<SummaryStats> = None;
        let mut last_board: Option<SummaryStats> = None;
        let mut last_trash: Option<TrashSnapshot> = None;
        let mut last_settings: Option<ServeSettings> = None;
        let mut last_error: Option<String> = None;
        loop {
            let action = rx_action.recv_timeout(Duration::from_millis(300));
            // 收到动作就一定有回包或错误要送达。
            let mut dirty = action.is_ok();
            match action {
                Ok(Action::AddTask {
                    title,
                    due_at,
                    priority,
                    tags,
                }) => {
                    report(
                        &client.add_task_full(
                            &title,
                            due_at.as_deref(),
                            priority.as_deref(),
                            &tags,
                            None,
                            None,
                            None,
                        ),
                        &tx_update,
                    );
                }
                Ok(Action::Complete(id)) => {
                    report(&client.complete(&id), &tx_update);
                }
                Ok(Action::Reopen(id)) => {
                    report(&client.reopen(&id), &tx_update);
                }
                Ok(Action::Postpone(id)) => {
                    report(
                        &client.update_task(&id, serde_json::json!({ "due_at": tomorrow_due() })),
                        &tx_update,
                    );
                }
                Ok(Action::Delete(id)) => {
                    report(&client.delete_task(&id), &tx_update);
                    let _ =
                        tx_update.send(Update::ChainMessage("已删除待办（⌘Z 可撤销）".to_owned()));
                }
                Ok(Action::Restore(id)) => {
                    report(&client.restore_task(&id), &tx_update);
                    let _ = tx_update.send(Update::ChainMessage("已撤销删除".to_owned()));
                }
                Ok(Action::Purge(id)) => {
                    report(&client.purge_task(&id), &tx_update);
                    let _ =
                        tx_update.send(Update::ChainMessage("已彻底删除（不可恢复）".to_owned()));
                }
                Ok(Action::UpdateTask {
                    id,
                    patch,
                    previous,
                }) => {
                    if let Err(err) = client.update_task(&id, patch) {
                        let _ = tx_update.send(Update::TaskFailed {
                            id,
                            previous,
                            error: err.to_string(),
                        });
                    }
                }
                Ok(Action::Reorder { ids, previous }) => {
                    if let Err(err) = client.reorder_tasks(&ids) {
                        let _ = tx_update.send(Update::ReorderFailed {
                            previous,
                            error: err.to_string(),
                        });
                    }
                }
                Ok(Action::SaveSource { id, body }) => {
                    let result = match &id {
                        Some(id) => client.update_source(id, &body),
                        None => client.create_source(&body),
                    };
                    match result {
                        Ok(source) => {
                            let _ = tx_update.send(Update::SourceSaved(Box::new(source)));
                        }
                        Err(err) => {
                            let _ = tx_update.send(Update::SourceFailed {
                                action: if id.is_some() { "保存" } else { "创建" },
                                error: err.to_string(),
                                form: true,
                            });
                        }
                    }
                    last_sources_at = Instant::now() - Duration::from_secs(10);
                }
                Ok(Action::CreateSource { body, poll }) => {
                    match client.create_source(&body) {
                        Ok(source) => {
                            // 建好即启用：用回包里的 enabled=true 状态刷新卡片，别显示成停用。
                            let source = client
                                .set_source_enabled(&source.id, true)
                                .unwrap_or(source);
                            let _ = tx_update.send(Update::SourceSaved(Box::new(source.clone())));
                            if poll {
                                let result = client
                                    .poll_source(&source.id)
                                    .map_err(|err| err.to_string());
                                let _ = tx_update.send(Update::Polled {
                                    id: source.id.clone(),
                                    result,
                                });
                            }
                            if let Ok(items) = client.integrations() {
                                let _ = tx_update.send(Update::Integrations(items));
                            }
                        }
                        Err(err) => {
                            let _ = tx_update.send(Update::SourceFailed {
                                action: "创建",
                                error: err.to_string(),
                                form: true,
                            });
                        }
                    }
                    last_sources_at = Instant::now() - Duration::from_secs(10);
                }
                Ok(Action::DeleteSource(id)) => {
                    match client.delete_source(&id) {
                        Ok(()) => {
                            let _ = tx_update.send(Update::SourceDeleted(id));
                        }
                        Err(err) => {
                            let _ = tx_update.send(Update::SourceFailed {
                                action: "删除",
                                error: err.to_string(),
                                form: false,
                            });
                        }
                    }
                    last_sources_at = Instant::now() - Duration::from_secs(10);
                }
                Ok(Action::Poll(id)) => {
                    let result = client.poll_source(&id).map_err(|err| err.to_string());
                    let _ = tx_update.send(Update::Polled { id, result });
                    last_sources_at = Instant::now() - Duration::from_secs(10);
                }
                Ok(Action::SaveSettings(seconds)) => match client.update_settings(seconds) {
                    Ok(settings) => {
                        let _ = tx_update.send(Update::ServeSettings(settings));
                    }
                    Err(err) => {
                        let _ = tx_update.send(Update::Error(err.to_string()));
                    }
                },
                Ok(Action::SaveCommon(patch)) => match client.update_common_settings(patch) {
                    Ok(settings) => {
                        let _ = tx_update.send(Update::ServeSettings(settings));
                    }
                    Err(err) => {
                        let _ = tx_update.send(Update::Error(err.to_string()));
                    }
                },
                Ok(Action::TestSource(id)) => {
                    let result = client.test_source(&id).map_err(|err| err.to_string());
                    let _ = tx_update.send(Update::Tested { id, result });
                }
                Ok(Action::ToggleSource { id, enabled }) => {
                    match client.set_source_enabled(&id, enabled) {
                        Ok(source) => {
                            let _ = tx_update.send(Update::SourceToggled(Box::new(source)));
                        }
                        Err(err) => {
                            let _ = tx_update.send(Update::SourceFailed {
                                action: "启停",
                                error: err.to_string(),
                                form: false,
                            });
                        }
                    }
                    last_sources_at = Instant::now() - Duration::from_secs(10);
                }
                Ok(Action::Chain(intent)) => {
                    if let ChainIntent::LoadLogs { query } = intent {
                        log_query = query;
                    } else {
                        run_chain(&client, intent, &log_query, &tx_update);
                    }
                    last_chain_at = Instant::now() - Duration::from_secs(10);
                    last_summary_at = Instant::now() - Duration::from_secs(10);
                }
                Ok(Action::LoadChain(query)) => {
                    log_query = query;
                    if let Ok(chain) = client.chain(&log_query) {
                        let _ = tx_update.send(Update::Chain(Box::new(chain)));
                    }
                }
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            }

            // 事件增量：只有 seq 前进（或首帧）才重取快照，等价 SSE 增量刷新。
            let changed = match client.after(last_seq) {
                Ok((head, events)) => {
                    let advanced = head > last_seq && !events.is_empty();
                    if let Some(last) = events.last() {
                        last_seq = last["payload"]["seq"].as_u64().unwrap_or(head);
                    }
                    last_error = None;
                    advanced || !sent_initial
                }
                Err(err) => {
                    // 断线时错误每 300ms 一次：只在文案变化时才送，避免空转重绘。
                    let text = err.to_string();
                    if last_error.as_ref() != Some(&text) {
                        last_error = Some(text.clone());
                        let _ = tx_update.send(Update::Error(text));
                        dirty = true;
                    }
                    false
                }
            };
            if changed {
                if let Ok(snapshot) = client.snapshot() {
                    sent_initial = true;
                    let _ = tx_update.send(Update::Snapshot(Box::new(snapshot)));
                }
                if let Ok(executions) = client.executions() {
                    let _ = tx_update.send(Update::Executions(Box::new(executions)));
                }
                dirty = true;
            }

            if last_sources_at.elapsed() >= Duration::from_secs(2)
                && let Ok(sources) = client.sources()
            {
                last_sources_at = Instant::now();
                if sources != last_sources {
                    last_sources = sources.clone();
                    let _ = tx_update.send(Update::Sources(sources));
                    dirty = true;
                }
                if !said_integrations && let Ok(items) = client.integrations() {
                    said_integrations = true;
                    let _ = tx_update.send(Update::Integrations(items));
                    dirty = true;
                }
            }
            if last_chain_at.elapsed() >= Duration::from_secs(2) {
                last_chain_at = Instant::now();
                if let Ok(chain) = client.chain(&log_query)
                    && last_chain.as_ref() != Some(&chain)
                {
                    last_chain = Some(chain.clone());
                    let _ = tx_update.send(Update::Chain(Box::new(chain)));
                    dirty = true;
                }
            }
            // 设置可能被别的窗口/CLI 改过；10s 兜底同步一次（保存后另有即时回包）。
            if last_settings_at.elapsed() >= Duration::from_secs(10) {
                last_settings_at = Instant::now();
                if let Ok(settings) = client.settings()
                    && last_settings.as_ref() != Some(&settings)
                {
                    last_settings = Some(settings.clone());
                    let _ = tx_update.send(Update::ServeSettings(settings));
                    dirty = true;
                }
            }
            if last_summary_at.elapsed() >= Duration::from_secs(2) {
                last_summary_at = Instant::now();
                if let Some(inbox) = client
                    .inbox_history_limit(100)
                    .ok()
                    .or_else(|| client.inbox().ok())
                    && last_inbox.as_ref() != Some(&inbox)
                {
                    last_inbox = Some(inbox.clone());
                    let _ = tx_update.send(Update::Inbox(Box::new(inbox)));
                    dirty = true;
                }
                if let Ok(summary) = client.summary_stats()
                    && last_summary.as_ref() != Some(&summary)
                {
                    last_summary = Some(summary.clone());
                    let _ = tx_update.send(Update::Summary(Box::new(summary)));
                    dirty = true;
                }
                // 看板窗口 90 天，聚合成 4 个数字只要一次查询；跟日报同频即可。
                if let Ok(board) = client.summary_stats_days_tz(90, local_offset_minutes())
                    && last_board.as_ref() != Some(&board)
                {
                    last_board = Some(board.clone());
                    let _ = tx_update.send(Update::Board(Box::new(board)));
                    dirty = true;
                }
                // 回收站与消息同频兜底（软删/恢复/彻底删除后 2s 内自动对齐）。
                if let Ok(trash) = client.trash()
                    && last_trash.as_ref() != Some(&trash)
                {
                    last_trash = Some(trash.clone());
                    let _ = tx_update.send(Update::Trash(Box::new(trash)));
                    dirty = true;
                }
            }
            if dirty {
                waker.wake();
            }
        }
    });
    (tx_action, rx_update)
}

fn report(
    result: &std::result::Result<serde_json::Value, crate::client::ClientError>,
    updates: &Sender<Update>,
) {
    if let Err(err) = result {
        let _ = updates.send(Update::Error(err.to_string()));
    }
}

/// 执行一个触发链动作（可能组合 2-3 次 API），然后统一刷新链式快照。
fn run_chain(client: &GuiClient, intent: ChainIntent, log_query: &str, updates: &Sender<Update>) {
    match run_chain_ops(client, intent) {
        Ok(ChainOutcome::Message(message)) => {
            let _ = updates.send(Update::ChainMessage(message));
        }
        Ok(ChainOutcome::DryRun(value)) => {
            let _ = updates.send(Update::DryRun(value));
        }
        Err(err) => {
            let _ = updates.send(Update::ChainMessage(format!("操作失败：{err}")));
        }
    }
    if let Ok(chain) = client.chain(log_query) {
        let _ = updates.send(Update::Chain(Box::new(chain)));
    }
}

enum ChainOutcome {
    Message(String),
    DryRun(Value),
}

/// 分诊/触发器动作的实际调用序列；错误原样上抛给 UI 显示。
fn run_chain_ops(client: &GuiClient, intent: ChainIntent) -> Result<ChainOutcome, ClientError> {
    match intent {
        ChainIntent::Triage { item_id, choice } => {
            let body = match choice {
                TriageChoice::Invalid { reason, note } => serde_json::json!({
                    "item_id": item_id,
                    "state": "invalid",
                    "reason": reason,
                    "note": note,
                }),
                TriageChoice::Other { note } => serde_json::json!({
                    "item_id": item_id,
                    "state": "other",
                    "note": note,
                }),
                TriageChoice::DoneOnly => serde_json::json!({
                    "item_id": item_id,
                    "state": "done",
                    "reason": "manual",
                }),
                TriageChoice::DoneTask { task_id } => serde_json::json!({
                    "item_id": item_id,
                    "state": "done",
                    "task_id": task_id,
                }),
                TriageChoice::ValidTodo {
                    title,
                    priority,
                    due_at,
                    source_id,
                    external_id,
                    url,
                    ext,
                } => {
                    // 分诊转待办：来源/编号/原文/来源创建时间一并落库，今日页据此显示与排序。
                    let created = client.add_task_full_ext(
                        &title,
                        due_at.as_deref(),
                        priority.as_deref(),
                        &[],
                        source_id.as_deref(),
                        external_id.as_deref(),
                        url.as_deref(),
                        ext.as_ref(),
                    )?;
                    let task_id = changed_entity(&created, "task").ok_or_else(|| {
                        ClientError::Protocol("task.add 未返回任务 id".to_owned())
                    })?;
                    serde_json::json!({
                        "item_id": item_id,
                        "state": "valid",
                        "task_id": task_id,
                    })
                }
                TriageChoice::ValidDispatch {
                    title,
                    runner,
                    repo,
                    brief,
                } => {
                    let created = client.add_task(&title, None, None)?;
                    let task_id = changed_entity(&created, "task").ok_or_else(|| {
                        ClientError::Protocol("task.create 未返回任务 id".to_owned())
                    })?;
                    let dispatched = client.create_dispatch(&serde_json::json!({
                        "task_id": task_id,
                        "runner": runner,
                        "repo": repo,
                        "brief": brief,
                    }))?;
                    let dispatch_id = changed_entity(&dispatched, "dispatch").ok_or_else(|| {
                        ClientError::Protocol("dispatches 未返回派发 id".to_owned())
                    })?;
                    serde_json::json!({
                        "item_id": item_id,
                        "state": "valid",
                        "dispatch_id": dispatch_id,
                    })
                }
            };
            client.record_triage(&body)?;
            Ok(ChainOutcome::Message("已记录分诊".to_owned()))
        }
        ChainIntent::SaveTrigger { id, body } => {
            match id {
                Some(id) => {
                    client.update_trigger(&id, &body)?;
                }
                None => {
                    client.create_trigger(&body)?;
                }
            }
            Ok(ChainOutcome::Message("触发器已保存".to_owned()))
        }
        ChainIntent::DeleteTrigger(id) => {
            client.delete_trigger(&id)?;
            Ok(ChainOutcome::Message(
                "触发器已删除（写入后可 undo）".to_owned(),
            ))
        }
        ChainIntent::ToggleTrigger { id, enabled } => {
            client.set_trigger_enabled(&id, enabled)?;
            Ok(ChainOutcome::Message(if enabled {
                "触发器已启用".to_owned()
            } else {
                "触发器已暂停".to_owned()
            }))
        }
        ChainIntent::DryRun { id, item_ids } => {
            let value = client.dry_run_trigger(&id, &item_ids)?;
            Ok(ChainOutcome::DryRun(value))
        }
        ChainIntent::LoadLogs { query } => Ok(ChainOutcome::Message(format!("日志查询：{query}"))),
        ChainIntent::Refresh => Ok(ChainOutcome::Message("已刷新".to_owned())),
    }
}

/// 从批次结果里找某实体的 id（`changes[].entity` / `entity_id`）。
fn changed_entity(batch: &Value, entity: &str) -> Option<String> {
    batch["changes"]
        .as_array()?
        .iter()
        .find(|change| {
            change["entity"].as_str() == Some(entity) || change["op"].as_str() == Some(entity)
        })
        .and_then(|change| change["entity_id"].as_str().map(str::to_owned))
}

/// 今天 18:00（UTC）：分诊转待办默认落在今天。
fn today_due() -> String {
    let today = time::OffsetDateTime::now_utc().date();
    format!("{today}T18:00:00.000Z")
}

fn tomorrow_due() -> String {
    let tomorrow = time::OffsetDateTime::now_utc().date() + time::Duration::days(1);
    format!("{tomorrow}T09:00:00.000Z")
}

/// 新建待办默认截止（settings.default_due），None = 不设截止。
fn default_due_at(due: settings::DefaultDue) -> Option<String> {
    match due {
        settings::DefaultDue::None => None,
        settings::DefaultDue::Today => Some(today_due()),
        settings::DefaultDue::Tomorrow => Some(tomorrow_due()),
    }
}

/// 按第一个标签分组；无标签归「未分类」（空 key），分组序 = 标签名序 + 未分类最后。
fn group_by_tag(items: Vec<TaskItem>) -> Vec<(String, Vec<TaskItem>)> {
    let mut groups: Vec<(String, Vec<TaskItem>)> = Vec::new();
    for item in items {
        let key = item
            .tags
            .first()
            .map(|tag| tag.trim().to_owned())
            .unwrap_or_default();
        match groups.iter_mut().find(|(existing, _)| *existing == key) {
            Some((_, bucket)) => bucket.push(item),
            None => groups.push((key, vec![item])),
        }
    }
    groups.sort_by(|a, b| match (a.0.is_empty(), b.0.is_empty()) {
        (true, true) => std::cmp::Ordering::Equal,
        (true, false) => std::cmp::Ordering::Greater,
        (false, true) => std::cmp::Ordering::Less,
        (false, false) => a.0.to_lowercase().cmp(&b.0.to_lowercase()),
    });
    groups
}

/// 快速添加里的标签：只认 `#` 开头的词元，其余都算标题。
///
/// 不能复用 `parse_tags_input`（那个按空白全切，会把 "写周报" 也当标签）。
fn parse_inline_tags(raw: &str) -> Vec<String> {
    let mut tags: Vec<String> = Vec::new();
    for word in raw.split_whitespace() {
        let Some(tag) = word.strip_prefix('#') else {
            continue;
        };
        let tag = tag.trim();
        if !tag.is_empty() && !tags.iter().any(|existing| existing == tag) {
            tags.push(tag.to_owned());
        }
    }
    tags
}

/// 去掉标题里的 `#标签` 词元（只剩标签时保留原文，避免建出空标题）。
fn strip_tag_tokens(raw: &str) -> String {
    let kept: Vec<&str> = raw
        .split_whitespace()
        .filter(|word| !word.starts_with('#'))
        .collect();
    if kept.is_empty() {
        raw.trim().to_owned()
    } else {
        kept.join(" ")
    }
}

// ---------------------------------------------------------------- 完成时间线（ADR-0028）

/// 时间线分节头：`今天 · 12-11 · 2 条`（细线 + 日期 + 条数，不画竖线/圆点）。
/// 展开态右侧给「收起」，点整行收回（否则展开后没有回到折叠态的入口）。
fn done_day_head(
    ui: &mut Ui<'_>,
    label: &str,
    iso: &str,
    count: usize,
    show_collapse: bool,
) -> cpui::Response {
    let (_, response) = ui
        .row()
        .w_fill()
        .pt(8.0)
        .pb(1.0)
        .px(8.0)
        .items_center()
        .gap(6.0)
        .rounded(6.0)
        .hover(|style| style.bg(theme::hover()))
        .children_with_response(|ui| {
            ui.text(format!("{label} · {}", short_iso(iso)))
                .text_size(10.5)
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme::text2());
            ui.text(format!("{count} 条"))
                .text_size(10.5)
                .text_color(theme::text3());
            if show_collapse {
                ui.container(Style::row().w_fill().justify_end())
                    .children(|ui| {
                        ui.text("收起").text_size(10.0).text_color(theme::text3());
                    });
            }
        });
    if response.hovered() {
        ui.set_cursor(cpui::CursorIcon::Pointer);
    }
    response
}

// ---------------------------------------------------------------- 回顾看板

/// 回顾页时间范围判定：按本地日界（周一为一周起点）。
fn review_in_range(date: Date, range: ReviewRange, today: Date, monday: Date) -> bool {
    match range {
        ReviewRange::Today => date == today,
        ReviewRange::Yesterday => date == today.add_days(-1),
        ReviewRange::ThisWeek => date >= monday && date <= today,
        ReviewRange::LastWeek => date >= monday.add_days(-7) && date < monday,
        ReviewRange::ThisMonth => date.year() == today.year() && date.month() == today.month(),
        ReviewRange::All => true,
    }
}

/// 看板「新增」的统计窗口：(起, 止, 文案)；`All` 用 90 天看板全窗口。
fn review_created_window(
    range: ReviewRange,
    today: Date,
) -> (Option<Date>, Option<Date>, &'static str) {
    let monday = today.add_days(-(today.weekday() as i64));
    match range {
        ReviewRange::Today => (Some(today), Some(today), "今天"),
        ReviewRange::Yesterday => {
            let day = today.add_days(-1);
            (Some(day), Some(day), "昨天")
        }
        ReviewRange::ThisWeek => (Some(monday), Some(today), "本周"),
        ReviewRange::LastWeek => (Some(monday.add_days(-7)), Some(monday.add_days(-1)), "上周"),
        ReviewRange::ThisMonth => (
            Date::new(today.year(), today.month(), 1).or(Some(today)),
            Some(today),
            "本月",
        ),
        ReviewRange::All => (None, None, "近 90 天"),
    }
}

/// 趋势图窗口：(起, 止, 标题前缀)。今天/昨天补到近 7 天作对照；全部取 90 天看板。
fn review_chart_window(range: ReviewRange, today: Date) -> (Date, Date, &'static str) {
    let monday = today.add_days(-(today.weekday() as i64));
    match range {
        ReviewRange::Today => (today.add_days(-6), today, "近 7 天"),
        ReviewRange::Yesterday => (today.add_days(-7), today.add_days(-1), "近 7 天"),
        ReviewRange::ThisWeek => (monday, today, "本周"),
        ReviewRange::LastWeek => (monday.add_days(-7), monday.add_days(-1), "上周"),
        ReviewRange::ThisMonth => (
            Date::new(today.year(), today.month(), 1).unwrap_or(today),
            today,
            "本月",
        ),
        ReviewRange::All => (today.add_days(-89), today, "近 90 天"),
    }
}

/// 看板里的「新建」数：来自 `summary-stats`（变更日志按本地日聚合），
/// 窗口两端均为 `None` 时取整段 90 天；日期缺失/非法直接跳过。
fn board_created_between(board: &SummaryStats, window: (Option<Date>, Option<Date>)) -> u64 {
    board
        .days
        .iter()
        .filter(|day| {
            let Some(date) = parse_iso_date(&day.date) else {
                return false;
            };
            window.0.is_none_or(|from| date >= from) && window.1.is_none_or(|to| date <= to)
        })
        .map(|day| day.created)
        .sum()
}

/// 趋势图一天的数据：新建取变更日志，完成取时间线（同一任务只算一次）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ReviewDayStat {
    date: Date,
    created: u64,
    done: u64,
}

/// 生成趋势图窗口内逐日数据（按日期正序，缺口补 0）。
fn review_chart_days(
    start: Date,
    end: Date,
    board: Option<&SummaryStats>,
    done: &[TaskItem],
) -> Vec<ReviewDayStat> {
    let mut done_by_day: HashMap<String, u64> = HashMap::new();
    for item in done {
        if let Some((date, _)) = done_local_time(item.completed_at.as_deref()) {
            *done_by_day.entry(iso_date(date)).or_insert(0) += 1;
        }
    }
    let created_by_day: HashMap<String, u64> = board
        .map(|board| {
            board
                .days
                .iter()
                .filter_map(|day| {
                    parse_iso_date(&day.date).map(|date| (iso_date(date), day.created))
                })
                .collect()
        })
        .unwrap_or_default();
    let span = start.days_until(end);
    (0..=span.max(0))
        .map(|offset| {
            let date = start.add_days(offset);
            let key = iso_date(date);
            ReviewDayStat {
                date,
                created: created_by_day.get(&key).copied().unwrap_or(0),
                done: done_by_day.get(&key).copied().unwrap_or(0),
            }
        })
        .collect()
}

/// 完成来源分布的一行。
#[derive(Debug, Clone, PartialEq)]
struct ReviewSourceStat {
    name: String,
    icon: IconName,
    tint: Color,
    count: usize,
}

/// 按来源汇总所选范围内的完成数；同数按来源名排序，超过 5 种合并为「其他」。
fn review_source_stats(
    done: &[TaskItem],
    range: ReviewRange,
    today: Date,
    monday: Date,
    source_map: &HashMap<String, (String, IconName)>,
) -> Vec<ReviewSourceStat> {
    let mut counts: HashMap<Option<String>, usize> = HashMap::new();
    for item in done {
        let date = done_local_time(item.completed_at.as_deref()).map(|(date, _)| date);
        let matched = match date {
            Some(date) => review_in_range(date, range, today, monday),
            None => range == ReviewRange::All,
        };
        if !matched {
            continue;
        }
        let key = item
            .source_id
            .as_deref()
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map(str::to_owned);
        *counts.entry(key).or_insert(0) += 1;
    }
    let mut rows: Vec<ReviewSourceStat> = counts
        .into_iter()
        .map(|(id, count)| match id.as_deref() {
            Some(id) => {
                let (name, icon) = source_map
                    .get(id)
                    .cloned()
                    .unwrap_or_else(|| (id.to_owned(), ui_kit::source_icon(id, None)));
                ReviewSourceStat {
                    name,
                    icon,
                    tint: ui_kit::source_tint(id),
                    count,
                }
            }
            None => ReviewSourceStat {
                name: "未标记来源".to_owned(),
                icon: IconName::Inbox,
                tint: theme::text3(),
                count,
            },
        })
        .collect();
    rows.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.name.cmp(&b.name)));
    if rows.len() > 5 {
        let rest: usize = rows.drain(5..).map(|row| row.count).sum();
        rows.push(ReviewSourceStat {
            name: "其他".to_owned(),
            icon: IconName::Inbox,
            tint: theme::text3(),
            count: rest,
        });
    }
    rows
}

/// 回顾页看板数据（由 `review_page` 组装，视图只负责画）。
struct ReviewDashboard<'a> {
    range_label: &'static str,
    done: usize,
    done_hint: String,
    created: String,
    created_hint: String,
    todo: u64,
    overdue: u64,
    chart_title: String,
    chart_done: u64,
    chart_created: u64,
    chart_days: &'a [ReviewDayStat],
    sources: &'a [ReviewSourceStat],
    source_total: usize,
}

/// 回顾页看板：4 个 KPI + 趋势图 + 完成来源分布；窄窗时图表与来源落成单列。
fn review_dashboard(ui: &mut Ui<'_>, data: &ReviewDashboard<'_>) {
    let wide = ui.window_size().0 >= theme::RAIL_MIN_WIDTH;
    ui.column().w_fill().gap(10.0).children(|ui| {
        ui.row().w_fill().items_center().gap(8.0).children(|ui| {
            ui_kit::section_label(ui, "统计看板");
            ui.text(format!("{} · 按本地日界", data.range_label))
                .text_size(10.5)
                .text_color(theme::text3());
        });
        if wide {
            ui.row().w_fill().gap(12.0).children(|ui| {
                kpi_card(ui, "已完成", &data.done.to_string(), &data.done_hint);
                kpi_card(ui, "新增", &data.created, &data.created_hint);
                kpi_card(ui, "待办", &data.todo.to_string(), "当前未完成");
                kpi_card(ui, "超期", &data.overdue.to_string(), "当前已超期");
            });
        } else {
            ui.column().w_fill().gap(12.0).children(|ui| {
                ui.row().w_fill().gap(12.0).children(|ui| {
                    kpi_card(ui, "已完成", &data.done.to_string(), &data.done_hint);
                    kpi_card(ui, "新增", &data.created, &data.created_hint);
                });
                ui.row().w_fill().gap(12.0).children(|ui| {
                    kpi_card(ui, "待办", &data.todo.to_string(), "当前未完成");
                    kpi_card(ui, "超期", &data.overdue.to_string(), "当前已超期");
                });
            });
        }
        if wide {
            ui.row()
                .w_fill()
                .items_start()
                .gap(theme::RAIL_GAP)
                .children(|ui| {
                    ui.column()
                        .w_fill()
                        .children(|ui| review_trend_card(ui, data));
                    ui.column()
                        .w(theme::RAIL_W)
                        .children(|ui| review_source_card(ui, data));
                });
        } else {
            ui.column().w_fill().gap(theme::SECTION_GAP).children(|ui| {
                review_trend_card(ui, data);
                review_source_card(ui, data);
            });
        }
    });
}

fn review_trend_card(ui: &mut Ui<'_>, data: &ReviewDashboard<'_>) {
    ui_kit::card(ui).children(|ui| {
        ui.container(Style::row().h(40.0).px(16.0).gap(10.0).items_center())
            .children(|ui| {
                ui_kit::section_label(ui, &data.chart_title);
                ui.spacer();
                ui.text(format!(
                    "完成 {} · 新增 {}",
                    data.chart_done, data.chart_created
                ))
                .text_size(10.5)
                .text_color(theme::text3());
            });
        ui.container(
            Style::row()
                .w_fill()
                .px(16.0)
                .gap(14.0)
                .pb(6.0)
                .items_center(),
        )
        .children(|ui| {
            legend(ui, theme::inset(), "新增");
            legend(ui, theme::accent(), "完成");
        });
        ui.container(Style::row().w_fill().px(16.0).pb(14.0))
            .children(|ui| {
                review_trend_chart(ui, data.chart_days);
            });
    });
}

fn review_source_card(ui: &mut Ui<'_>, data: &ReviewDashboard<'_>) {
    ui_kit::card(ui).children(|ui| {
        ui_kit::card_head(ui, "完成来源");
        if data.sources.is_empty() {
            ui.row().w_fill().px(16.0).pb(16.0).children(|ui| {
                ui.text("所选范围内还没有完成记录")
                    .text_size(11.5)
                    .text_color(theme::text3());
            });
            return;
        }
        for source in data.sources {
            let share = if data.source_total == 0 {
                0.0
            } else {
                source.count as f32 / data.source_total as f32
            };
            let (tint, count) = (source.tint, source.count);
            ui.column()
                .w_fill()
                .px(16.0)
                .pt(6.0)
                .pb(8.0)
                .gap(5.0)
                .children(|ui| {
                    ui.row().w_fill().gap(8.0).items_center().children(|ui| {
                        ui.icon(source.icon).size(13.0).text_color(tint);
                        ui.text(&source.name)
                            .text_size(12.0)
                            .text_color(theme::text())
                            .w_fill()
                            .truncate();
                        ui.text(format!("{count}"))
                            .text_size(12.0)
                            .font_semibold()
                            .text_color(theme::text());
                        ui.text(format!("{:.0}%", share * 100.0))
                            .text_size(10.5)
                            .text_color(theme::text3())
                            .w(34.0)
                            .text_align(Align::End);
                    });
                    ui.canvas(Sizing::FILL, 3.0).paint(move |p| {
                        let (w, h) = p.size();
                        p.rounded(Rect::new(0.0, 0.0, w, h), h / 2.0, p.theme().muted);
                        if count > 0 {
                            let filled = (w * share).max(h);
                            p.rounded(Rect::new(0.0, 0.0, filled, h), h / 2.0, tint);
                        }
                    });
                });
        }
    });
}

fn legend(ui: &mut Ui<'_>, color: Color, label: &str) {
    ui.row().gap(5.0).items_center().children(|ui| {
        ui_kit::dot(ui, color, 5.0);
        ui.text(label).text_size(11.0).text_color(theme::text3());
    });
}

/// 回顾看板趋势柱状图：新增灰、完成蓝；柱宽随天数收窄，标签按步长抽稀避免重叠。
fn review_trend_chart(ui: &mut Ui<'_>, days: &[ReviewDayStat]) {
    if days.is_empty() {
        ui.text("暂无统计")
            .text_size(11.5)
            .text_color(theme::text3());
        return;
    }
    let max = days
        .iter()
        .map(|day| day.created.max(day.done))
        .max()
        .unwrap_or(0)
        .max(1);
    let count = days.len();
    let stride = (count / 6).max(1);
    let data: Vec<(f32, f32, Option<String>)> = days
        .iter()
        .enumerate()
        .map(|(index, day)| {
            let label = (index % stride == 0 || index + 1 == count)
                .then(|| format!("{}/{}", day.date.month(), day.date.day()));
            (
                day.created as f32 / max as f32,
                day.done as f32 / max as f32,
                label,
            )
        })
        .collect();
    ui.canvas(Sizing::FILL, 132.0).paint(move |p| {
        let (width, height) = p.size();
        let baseline = height - 18.0;
        let top = 6.0;
        let slot = width / data.len().max(1) as f32;
        let bar_width = (slot * 0.3).clamp(if data.len() <= 2 { 8.0 } else { 1.0 }, 14.0);
        let pair_gap = (slot * 0.12).clamp(1.0, 3.0);
        let pair_width = bar_width * 2.0 + pair_gap;
        let muted = p.theme().muted;
        let accent = p.theme().accent;
        let grid = p.theme().border;
        let label_color = p.theme().muted_foreground;
        p.rect(Rect::new(0.0, baseline, width, 1.0), grid);
        let font = cpui::Font::ui(10.0);
        for (index, (created, done, label)) in data.iter().enumerate() {
            let center = index as f32 * slot + slot * 0.5;
            let left = center - pair_width * 0.5;
            let available = baseline - top;
            let created_height = created * available;
            let done_height = done * available;
            if created_height < 1.5 {
                p.rect(Rect::new(left, baseline - 2.0, bar_width, 2.0), muted);
            } else {
                p.rounded(
                    Rect::new(left, baseline - created_height, bar_width, created_height),
                    2.0,
                    muted,
                );
            }
            let done_left = left + bar_width + pair_gap;
            if done_height < 1.5 {
                p.rect(Rect::new(done_left, baseline - 2.0, bar_width, 2.0), accent);
            } else {
                p.rounded(
                    Rect::new(done_left, baseline - done_height, bar_width, done_height),
                    2.0,
                    accent,
                );
            }
            if let Some(label) = label {
                let label_width = p.measure(font, label);
                p.text(
                    font,
                    (center - label_width / 2.0, baseline + 6.0),
                    label,
                    label_color,
                );
            }
        }
    });
}

/// 回顾页一行：完成时刻 + 标题与标签 + 来源/单号/描述预览；整行点击打开右侧详情。
fn review_row(ui: &mut Ui<'_>, item: &TaskItem, source: Option<&(String, IconName)>) -> bool {
    let clock = done_local_time(item.completed_at.as_deref())
        .map(|(_, clock)| clock)
        .unwrap_or_else(|| "--:--".to_owned());
    let (_, response) = ui
        .row()
        .w_fill()
        .h(52.0)
        .px(14.0)
        .py(8.0)
        .gap(10.0)
        .items_center()
        .rounded(8.0)
        .hover(|style| style.bg(theme::row_hover()))
        .children_with_response(|ui| {
            ui.text(clock)
                .text_size(11.0)
                .mono()
                .text_color(theme::text3())
                .w(36.0);
            ui_kit::dot(ui, theme::green(), 6.0);
            ui.column().w_fill().gap(3.0).children(|ui| {
                ui.row().w_fill().items_center().gap(6.0).children(|ui| {
                    ui.text(&item.title)
                        .text_size(13.0)
                        .text_color(theme::text())
                        .truncate()
                        .w_fill();
                    if item.done_source.as_deref() == Some("sync") {
                        ui_kit::chip(ui, "自动", theme::text3(), theme::hover());
                    }
                    if let Some(priority) = item.priority.as_deref() {
                        ui_kit::chip(ui, priority, priority_color(Some(priority)), theme::hover());
                    }
                    for tag in item.tags.iter().take(2) {
                        ui_kit::chip(ui, &short_tag(tag), theme::text2(), theme::hover());
                    }
                });
                let has_meta =
                    source.is_some() || item.external_id.is_some() || item.description.is_some();
                if has_meta {
                    ui.row().w_fill().items_center().gap(8.0).children(|ui| {
                        if let Some((name, icon)) = source {
                            ui.icon(*icon).size(11.0).text_color(theme::text3());
                            ui.text(name).text_size(11.0).text_color(theme::text3());
                        } else if let Some(id) = item.source_id.as_deref() {
                            ui.text(id).text_size(11.0).text_color(theme::text3());
                        }
                        if let Some(external) = item.external_id.as_deref() {
                            ui.text(format!("#{external}"))
                                .text_size(11.0)
                                .mono()
                                .text_color(theme::text3());
                        }
                        if let Some(description) = item.description.as_deref() {
                            ui.text(description)
                                .text_size(11.0)
                                .text_color(theme::text3())
                                .truncate()
                                .w_fill();
                        }
                    });
                }
            });
        });
    if response.hovered() {
        ui.set_cursor(cpui::CursorIcon::Pointer);
    }
    response.clicked()
}

/// 时间线的一行：勾选框（唯一完成/撤回入口）+ 删除线标题 + [自动] + 完成时刻 + 撤回。
/// 整行不接点击：避免和标题双击/三击手势打架。
fn done_history_row(ui: &mut Ui<'_>, item: &TaskItem, actions: &mut Vec<Action>) {
    let mut checked = true;
    let mut reopen = false;
    ui.row()
        .w_fill()
        .h(theme::ROW_H)
        .px(8.0)
        .gap(10.0)
        .items_center()
        .rounded(8.0)
        .hover(|style| style.bg(theme::row_hover()))
        .children(|ui| {
            if ui.checkbox(&mut checked, "").changed() && !checked {
                reopen = true;
            }
            ui.rich_text::<()>(|text| {
                text.text(&item.title).line_through().muted();
            })
            .truncate()
            .w_fill();
            if item.done_source.as_deref() == Some("sync") {
                ui_kit::chip(ui, "自动", theme::text3(), theme::hover());
            }
            if let Some((_, clock)) = done_local_time(item.completed_at.as_deref()) {
                ui.text(clock).text_size(10.5).text_color(theme::text3());
            }
            let (_, undo) = ui
                .container(Style::row().h(20.0).px(4.0).rounded(4.0))
                .hover(|style| style.bg(theme::hover()))
                .children_with_response(|ui| {
                    ui.text("撤回").text_size(10.5).text_color(theme::text3());
                });
            if undo.hovered() {
                ui.set_cursor(cpui::CursorIcon::Pointer);
            }
            if undo.clicked() {
                reopen = true;
            }
        });
    if reopen {
        actions.push(Action::Reopen(item.id.clone()));
    }
}

/// `2026-12-11` → `12-11`（时间线分节头用）。
fn short_iso(iso: &str) -> String {
    iso.get(5..10).unwrap_or(iso).to_owned()
}

// ---------------------------------------------------------------- 小工具

fn iso_date(date: Date) -> String {
    format!("{:04}-{:02}-{:02}", date.year(), date.month(), date.day())
}

fn parse_iso_date(iso: &str) -> Option<Date> {
    let prefix = iso.get(0..10)?;
    let mut parts = prefix.split('-');
    let year: i32 = parts.next()?.parse().ok()?;
    let month: u8 = parts.next()?.parse().ok()?;
    let day: u8 = parts.next()?.parse().ok()?;
    Date::new(year, month, day)
}

/// 完成时刻（UTC ISO）→ 本地 (日期, `HH:MM`)。解析/转换失败返回 None，行归「更早」。
fn done_local_time(iso: Option<&str>) -> Option<(Date, String)> {
    let epoch = utc_epoch_secs(iso?)?;
    let (year, month, day, hour, minute) = local_parts(epoch)?;
    Some((
        Date::new(year, month, day)?,
        format!("{hour:02}:{minute:02}"),
    ))
}

/// `YYYY-MM-DDTHH:MM:SS[.sss]Z` → Unix 秒；只接受固定格式（服务端 `now_ts` 的格式）。
fn utc_epoch_secs(iso: &str) -> Option<i64> {
    if iso.len() < 19 {
        return None;
    }
    let number = |range: std::ops::Range<usize>| iso.get(range)?.parse::<i64>().ok();
    let year = number(0..4)?;
    let month = number(5..7)?;
    let day = number(8..10)?;
    let hour = number(11..13)?;
    let minute = number(14..16)?;
    let second = number(17..19)?;
    let days = days_from_civil(year, month as u32, day as u32);
    Some(days * 86_400 + hour * 3_600 + minute * 60 + second)
}

/// Howard Hinnant `days_from_civil`：公历日期 → 1970-01-01 起的天数。
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let year_of_era = year - era * 400;
    let shifted_month = (month as i64 + 9) % 12;
    let day_of_year = (153 * shifted_month + 2) / 5 + day as i64 - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

/// 本地时区相对 UTC 的分钟偏移（东八区 480）；拿不到时 0（退回 UTC 日界）。
#[cfg(unix)]
fn local_offset_minutes() -> i32 {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs() as i64)
        .unwrap_or(0);
    let time = now as libc::time_t;
    let mut local: libc::tm = unsafe { std::mem::zeroed() };
    let mut utc: libc::tm = unsafe { std::mem::zeroed() };
    // SAFETY: localtime_r / gmtime_r 只写各自的 tm，且线程安全。
    let local_ok = !unsafe { libc::localtime_r(&time, &mut local) }.is_null();
    let utc_ok = !unsafe { libc::gmtime_r(&time, &mut utc) }.is_null();
    if !local_ok || !utc_ok {
        return 0;
    }
    let local_secs = tm_epoch(&local);
    let utc_secs = tm_epoch(&utc);
    ((local_secs - utc_secs) / 60) as i32
}

#[cfg(unix)]
fn tm_epoch(tm: &libc::tm) -> i64 {
    let days = days_from_civil(
        (tm.tm_year + 1900) as i64,
        (tm.tm_mon + 1) as u32,
        tm.tm_mday as u32,
    );
    days * 86_400 + (tm.tm_hour as i64) * 3_600 + (tm.tm_min as i64) * 60 + tm.tm_sec as i64
}

#[cfg(not(unix))]
fn local_offset_minutes() -> i32 {
    0
}

#[cfg(unix)]
fn local_parts(epoch: i64) -> Option<(i32, u8, u8, u8, u8)> {
    let time = epoch as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    // SAFETY: localtime_r 只写 tm，且对并发调用是线程安全的（libc 契约）。
    let done = unsafe { libc::localtime_r(&time, &mut tm) };
    if done.is_null() {
        return None;
    }
    Some((
        (tm.tm_year + 1900) as i32,
        (tm.tm_mon + 1) as u8,
        tm.tm_mday as u8,
        tm.tm_hour as u8,
        tm.tm_min as u8,
    ))
}

#[cfg(not(unix))]
fn local_parts(_epoch: i64) -> Option<(i32, u8, u8, u8, u8)> {
    None
}

/// 归一化 `HH:MM`（也接受 `H:MM` / `HHMM`）；非法返回 None。
fn parse_hhmm(text: &str) -> Option<String> {
    let text = text.trim();
    let (hour, minute) = if let Some((hour, minute)) = text.split_once(':') {
        (
            hour.trim().parse::<u8>().ok()?,
            minute.trim().parse::<u8>().ok()?,
        )
    } else if text.len() == 4 && text.chars().all(|ch| ch.is_ascii_digit()) {
        (
            text[0..2].parse::<u8>().ok()?,
            text[2..4].parse::<u8>().ok()?,
        )
    } else if text.len() <= 2 && !text.is_empty() {
        (text.parse::<u8>().ok()?, 0)
    } else {
        return None;
    };
    (hour < 24 && minute < 60).then(|| format!("{hour:02}:{minute:02}"))
}

/// 任务字段旧值（失败回滚用）：只取 patch 里出现过的 key。
fn previous_patch(origin: &TaskItem, patch: &Value) -> Value {
    let mut previous = serde_json::Map::new();
    if let Some(fields) = patch.as_object() {
        for key in fields.keys() {
            let value = match key.as_str() {
                "title" => Value::String(origin.title.clone()),
                "description" => origin
                    .description
                    .clone()
                    .map_or(Value::Null, Value::String),
                "priority" => origin.priority.clone().map_or(Value::Null, Value::String),
                "group_id" => origin.group_id.clone().map_or(Value::Null, Value::String),
                "due_at" => origin.due_at.clone().map_or(Value::Null, Value::String),
                "tags" => serde_json::json!(origin.tags),
                _ => continue,
            };
            previous.insert(key.clone(), value);
        }
    }
    Value::Object(previous)
}

/// 把 `task.update` patch 合到本地任务（乐观更新；`null` = 清空该字段）。
fn apply_task_patch(item: &mut TaskItem, patch: &Value) {
    let Some(fields) = patch.as_object() else {
        return;
    };
    for (key, value) in fields {
        match key.as_str() {
            "title" => {
                if let Some(title) = value.as_str() {
                    item.title = title.to_owned();
                }
            }
            "description" => item.description = value.as_str().map(str::to_owned),
            "priority" => item.priority = value.as_str().map(str::to_owned),
            "group_id" => item.group_id = value.as_str().map(str::to_owned),
            "due_at" => item.due_at = value.as_str().map(str::to_owned),
            "tags" => {
                if let Some(tags) = value.as_array() {
                    item.tags = tags
                        .iter()
                        .filter_map(|tag| tag.as_str())
                        .map(str::to_owned)
                        .collect();
                }
            }
            _ => {}
        }
    }
}

fn weekday_label(date: Date) -> &'static str {
    match date.weekday() {
        0 => "周一",
        1 => "周二",
        2 => "周三",
        3 => "周四",
        4 => "周五",
        5 => "周六",
        _ => "周日",
    }
}

fn date_label(date: Date) -> String {
    format!(
        "{} 月 {} 日 {}",
        date.month(),
        date.day(),
        weekday_label(date)
    )
}

/// 今日完成度 = 今日完成 /（今日完成 + 当前待办）。
/// 今日完成为 0 时也不能拿历史累计的「已完成」来凑数。
fn today_progress(done_today: u64, todo: usize) -> (u32, u32) {
    let done = done_today.min(u64::from(u32::MAX)) as u32;
    let todo = todo.min(u32::MAX as usize) as u32;
    (done, done.saturating_add(todo))
}

fn due_bucket(due_at: Option<&str>, today: Date) -> DueBucket {
    let Some(due_at) = due_at else {
        return DueBucket::None;
    };
    let Some(due) = parse_iso_date(due_at) else {
        return DueBucket::None;
    };
    let days = today.days_until(due);
    if days < 0 {
        DueBucket::Overdue(-days)
    } else if days == 0 {
        DueBucket::Today
    } else {
        DueBucket::Later(days)
    }
}

/// 回收站里的「删除时间」文案：ISO 时间戳 → `12-10 14:24`（按东八区显示）。
fn deleted_label(deleted_at: Option<&str>) -> String {
    let Some(raw) = deleted_at.filter(|value| !value.is_empty()) else {
        return "—".to_owned();
    };
    let date = raw.get(5..10).unwrap_or_default();
    if date.is_empty() {
        return "—".to_owned();
    }
    let hhmm = match (
        raw.get(11..13).and_then(|h| h.parse::<u32>().ok()),
        raw.get(14..16),
    ) {
        (Some(hour), Some(minute)) => format!("{:02}:{minute}", (hour + 8) % 24),
        _ => "--:--".to_owned(),
    };
    format!("{date} {hhmm}")
}

fn due_text(bucket: DueBucket) -> String {
    match bucket {
        DueBucket::Overdue(days) => format!("{days}天前"),
        DueBucket::Today => "今天".to_owned(),
        DueBucket::Later(1) => "明天".to_owned(),
        DueBucket::Later(days) => format!("{days}天后"),
        DueBucket::None => "—".to_owned(),
    }
}

fn priority_color(priority: Option<&str>) -> Color {
    match priority {
        Some("P0") | Some("P1") => theme::red(),
        Some("P2") => theme::orange(),
        Some("P3") => theme::yellow(),
        _ => theme::ctl(),
    }
}

fn status_label(status: &str) -> &str {
    match status {
        "running" => "运行中",
        "lost" => "丢失",
        "finished" | "done" => "已结束",
        "pending" => "等待",
        other => other,
    }
}

fn minutes_since(iso: &str) -> Option<i64> {
    let started =
        time::OffsetDateTime::parse(iso, &time::format_description::well_known::Rfc3339).ok()?;
    let now = time::OffsetDateTime::now_utc();
    Some((now - started).whole_minutes().max(0))
}

/// 源最近一次拉取时间（失败尝试也算；旧数据回退 `last_success_at`）。
fn source_last_poll(status: &Value) -> Option<&str> {
    status["last_polled_at"]
        .as_str()
        .filter(|value| !value.is_empty())
        .or_else(|| {
            status["last_success_at"]
                .as_str()
                .filter(|value| !value.is_empty())
        })
}

fn source_last_poll_minutes(status: &Value) -> Option<i64> {
    source_last_poll(status).and_then(minutes_since)
}

/// 上次拉取文案（设置页「自动拉取」用；无记录回调 `—`，调用方据此决定是否整段不画）。
fn source_last_poll_label(status: &Value) -> String {
    source_last_poll_minutes(status)
        .map(relative_ago)
        .unwrap_or_else(|| "—".to_owned())
}

/// 上次失败的错误消息（`status.last_error.message`）。
fn source_last_error(status: &Value) -> Option<&str> {
    status["last_error"]["message"]
        .as_str()
        .filter(|message| !message.trim().is_empty())
}

/// 相对时间文案：刚刚 / N 分钟前 / N 小时前 / N 天前。
fn relative_ago(minutes: i64) -> String {
    if minutes <= 0 {
        "刚刚".to_owned()
    } else if minutes < 60 {
        format!("{minutes} 分钟前")
    } else if minutes < 60 * 24 {
        format!("{} 小时前", minutes / 60)
    } else {
        format!("{} 天前", minutes / (60 * 24))
    }
}

fn exec_duration(execution: &crate::client::ExecItem) -> String {
    let parse = |value: &str| {
        time::OffsetDateTime::parse(value, &time::format_description::well_known::Rfc3339).ok()
    };
    match (
        execution.started_at.as_deref().and_then(parse),
        execution.ended_at.as_deref().and_then(parse),
    ) {
        (Some(start), Some(end)) => {
            let minutes = (end - start).whole_minutes().max(0);
            relative_minutes(minutes)
        }
        (Some(_), None) => "运行中".to_owned(),
        _ => "—".to_owned(),
    }
}

fn relative_minutes(minutes: i64) -> String {
    if minutes < 60 {
        format!("{minutes}m")
    } else {
        format!("{}h{}m", minutes / 60, minutes % 60)
    }
}

/// 来源图标：设置里的用户覆盖优先，否则按内置映射（映射口径统一在 `ui_kit`）。
fn resolved_source_icon(settings: &GuiSettings, source_id: &str) -> IconName {
    ui_kit::source_icon(source_id, settings.source_icon_name(source_id))
}

/// 拖到某分组后的标签：目标组名替换第一个标签（组名空 = 去掉第一个标签，进「未分类」）。
fn retag_for_group(tags: &[String], group: &str) -> Vec<String> {
    let mut tags = tags.to_vec();
    match (group.is_empty(), tags.is_empty()) {
        (true, _) => {
            if !tags.is_empty() {
                tags.remove(0);
            }
        }
        (false, true) => tags.push(group.to_owned()),
        (false, false) => tags[0] = group.to_owned(),
    }
    tags
}

/// 来源给的创建时间（禅道 `openedDate` 等）：任务行的 `ext.source_created_at`。
pub(crate) fn source_created_at(item: &TaskItem) -> Option<String> {
    source_time(&item.ext)
}

/// ext 里的「来源创建时间」：优先归一后的 `source_created_at`，否则直接用来源原键 `openedDate`。
pub(crate) fn source_time(ext: &Value) -> Option<String> {
    ["source_created_at", "openedDate"]
        .into_iter()
        .filter_map(|key| ext.get(key)?.as_str())
        .find_map(normalize_source_time)
}

/// 收件箱条目的 ext → 任务 ext：把来源原始时间归一成 `source_created_at` 再落库。
pub(crate) fn task_ext_from_inbox(item: &InboxItem) -> Option<Value> {
    let created = source_time(&item.ext)?;
    Some(serde_json::json!({ "source_created_at": created }))
}

/// 时间归一成可比字符串 `YYYY-MM-DDTHH:MM:SS`（来源格式五花八门：带空格/T/时区后缀）。
fn normalize_source_time(raw: &str) -> Option<String> {
    let raw = raw.trim();
    let date = raw.get(..10)?;
    let mut parts = date.split('-');
    let (year, month, day) = (parts.next()?, parts.next()?, parts.next()?);
    let digits = |text: &str, width: usize| {
        text.len() == width && text.bytes().all(|byte| byte.is_ascii_digit())
    };
    if !(digits(year, 4) && digits(month, 2) && digits(day, 2)) || parts.next().is_some() {
        return None;
    }
    // 时分秒缺省按 00:00:00；多余的小数/时区后缀直接丢。
    let clock = raw
        .get(11..19)
        .filter(|clock| {
            let bytes = clock.as_bytes();
            bytes.len() == 8 && bytes[2] == b':' && bytes[5] == b':'
        })
        .unwrap_or("00:00:00");
    Some(format!("{date}T{clock}"))
}

/// 标签输入 → 去重列表：逗号（中英文）、顿号、分号、空白都算分隔符。
fn parse_tags_input(raw: &str) -> Vec<String> {
    let mut tags: Vec<String> = Vec::new();
    for part in
        raw.split(|ch: char| ch.is_whitespace() || matches!(ch, ',' | '，' | '、' | ';' | '；'))
    {
        let tag = part.trim().trim_start_matches('#');
        if !tag.is_empty() && !tags.iter().any(|existing| existing == tag) {
            tags.push(tag.to_owned());
        }
    }
    tags
}

/// 追加标签：保留原有顺序，只补不重复的新标签（批量「加标记」用）。
fn append_tags(existing: &[String], added: &[String]) -> Vec<String> {
    let mut tags = existing.to_vec();
    for tag in added {
        if !tags.contains(tag) {
            tags.push(tag.clone());
        }
    }
    tags
}

/// 点选一个标签：已有就移除，没有就追加（追加不改变已有主标签顺序）。
fn toggle_tag(tags: &[String], tag: &str) -> Vec<String> {
    if tags.iter().any(|existing| existing == tag) {
        tags.iter()
            .filter(|existing| existing.as_str() != tag)
            .cloned()
            .collect()
    } else {
        append_tags(tags, &[tag.to_owned()])
    }
}

/// 批量标签 chip 的三态：都选上 = On、部分 = Mixed、都没选 = Off。
fn tag_pick_state(selected: usize, total: usize) -> ui_kit::TagPickState {
    if selected == 0 || total == 0 {
        ui_kit::TagPickState::Off
    } else if selected >= total {
        ui_kit::TagPickState::On
    } else {
        ui_kit::TagPickState::Mixed
    }
}

/// 行内标签 chip 的文字：超过 8 个字截断，避免长标签把行撑开。
fn short_tag(tag: &str) -> String {
    if tag.chars().count() > 8 {
        format!("{}…", tag.chars().take(8).collect::<String>())
    } else {
        tag.to_owned()
    }
}

/// 打开系统浏览器：macOS `open`、Linux `xdg-open`、Windows `cmd /C start`。
///
/// 失败静默返回 false（调用方决定 toast）；不等待子进程，避免阻塞 UI 线程。
fn open_url(url: &str) -> bool {
    let url = url.trim();
    if url.is_empty() {
        return false;
    }
    let spawned = if cfg!(target_os = "macos") {
        std::process::Command::new("open").arg(url).spawn()
    } else if cfg!(target_os = "windows") {
        std::process::Command::new("cmd")
            .args(["/C", "start", ""])
            .arg(url)
            .spawn()
    } else {
        std::process::Command::new("xdg-open").arg(url).spawn()
    };
    spawned.is_ok()
}

/// 可点击的标签筛选 chip（与 `ui_kit::chip` 同尺寸；选中用 accent 淡底）。
fn tag_filter_chip(ui: &mut Ui<'_>, text: &str, active: bool) -> bool {
    let (_, response) = ui
        .row()
        .h(20.0)
        .px(8.0)
        .rounded(5.0)
        .items_center()
        .bg(if active {
            theme::accent_weak()
        } else {
            theme::inset()
        })
        .hover(|style| style.bg(theme::hover()))
        .children_with_response(|ui| {
            ui.text(text).text_size(11.0).text_color(if active {
                theme::accent()
            } else {
                theme::text2()
            });
        });
    response.clicked()
}

/// 来源配置摘要（非敏感 config 键值，最多 3 项，用于卡片第二行）。
/// 没有 `QS_SERVER` 时的服务地址：项目配置 `server.addr` 优先，否则默认 8787。
fn project_server_url() -> String {
    let addr = project_config()
        .and_then(|config| config.server.addr.filter(|addr| !addr.trim().is_empty()))
        .unwrap_or_else(|| qs_core::config::DEFAULT_HTTP_ADDR.to_owned());
    let addr = if addr.starts_with("http://") || addr.starts_with("https://") {
        addr
    } else {
        format!("http://{addr}")
    };
    addr.trim_end_matches('/').to_owned()
}

/// 读项目配置（`QS_CONFIG` 或仓库根 `config/qs.config.json`）；读不到就是 `None`，GUI 照常工作。
fn project_config() -> Option<qs_core::config::ProjectConfig> {
    let explicit = std::env::var_os(qs_core::config::FILE_ENV).map(std::path::PathBuf::from);
    let cwd = std::env::current_dir().ok()?;
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(std::path::Path::to_path_buf));
    let path = qs_core::config::locate(explicit.as_deref(), &cwd, exe_dir.as_deref())?;
    qs_core::config::ProjectConfig::read(&path).ok().flatten()
}

/// 源是否声明了需要凭据（`x-secret`）：push 源没有凭据概念，不能给它挂「未存凭据」。
fn needs_credential(source: &SourceItem) -> bool {
    source
        .config_schema
        .get("properties")
        .and_then(|properties| properties.as_object())
        .is_some_and(|properties| {
            properties.values().any(|spec| {
                spec.get("x-secret")
                    .and_then(|secret| secret.as_bool())
                    .unwrap_or(false)
            })
        })
}

/// 数据目录展示口径（与 qs-serve / settings 的数据目录一致）：QS_DATA_DIR > ~/.qs-todo > 临时目录。
fn data_dir_display() -> String {
    if let Some(dir) = std::env::var("QS_DATA_DIR")
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
    {
        return dir.trim_end_matches('/').to_owned();
    }
    if std::env::var("HOME")
        .ok()
        .is_some_and(|home| !home.trim().is_empty())
    {
        return "~/.qs-todo".to_owned();
    }
    std::env::temp_dir().display().to_string()
}

/// 凭据目录：`<data_dir>/creds/`（与 `qs_store::sources::creds_dir` 同口径）。
fn creds_dir_for(data_dir: &str) -> String {
    format!("{}/creds/", data_dir.trim_end_matches('/'))
}

/// 单个来源的凭据文件：`<data_dir>/creds/<id>.json`（明文 JSON，权限 0600）。
fn creds_file_for(data_dir: &str, id: &str) -> String {
    format!("{}/creds/{id}.json", data_dir.trim_end_matches('/'))
}

fn creds_dir_display() -> String {
    creds_dir_for(&data_dir_display())
}

fn creds_file_display(id: &str) -> String {
    creds_file_for(&data_dir_display(), id)
}

/// 设置页是否应改渲染数据源内容（兼容旧审计/旧入口）：指定 integrations 段，或正在编辑/新建数据源。
fn settings_shows_sources(section: Option<&str>, focusing: bool) -> bool {
    section == Some("integrations") || (focusing && section != Some("triggers"))
}

/// 概览里的凭据存储位置说明行（锁图标 + 位置 + 安全口径）。
fn cred_storage_row(ui: &mut Ui<'_>) {
    ui.row()
        .w_fill()
        .px(16.0)
        .py(10.0)
        .gap(10.0)
        .items_start()
        .children(|ui| {
            ui.icon(IconName::Lock)
                .size(13.0)
                .text_color(theme::text3());
            ui.column().w_fill().gap(2.0).children(|ui| {
                ui.text(format!("凭据存储位置：{}", creds_dir_display()))
                    .text_size(12.0)
                    .text_color(theme::text());
                ui.text("本机明文 JSON 文件（权限 0600，仅当前用户可读）；接口不回显原值、不随配置导出或同步；旧版本/机器层凭据另存于 machine.json。")
                    .text_size(10.5)
                    .text_color(theme::text3());
            });
        });
}

/// 通用配置里「长值」字段：路径 / 脚本 / CLI 独占一行，读起来不用横向滚动。
fn is_wide_field(name: &str) -> bool {
    name.ends_with("_script") || name.ends_with("_path") || name.ends_with("_cli")
}

fn config_summary(source: &SourceItem) -> String {
    let Some(map) = source.config.as_object() else {
        return "无 config".to_owned();
    };
    let parts: Vec<String> = map
        .iter()
        .filter(|(_, value)| !value.is_null())
        .filter_map(|(key, value)| {
            let text = match value {
                Value::String(text) => text.clone(),
                other => other.to_string(),
            };
            let plain = plain_text(&text);
            let text = enum_short(&plain);
            // 空串/纯空白不占位置：拼出来会是「key= · key2=x」这种悬空分隔点。
            if text.trim().is_empty() {
                None
            } else {
                Some(format!("{}={}", field_label(key), text))
            }
        })
        .take(3)
        .collect();
    if parts.is_empty() {
        "无 config".to_owned()
    } else {
        parts.join(" · ")
    }
}

/// 富文本摘录转纯文本：去掉标签（含 `<img ...>`）、常见实体解码、压缩空白。
///
/// 集成源（禅道/Jira 类）的摘要常带 HTML，GUI 里直接显示会露出 `<p><span>`。
pub(crate) fn plain_text(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut in_tag = false;
    for ch in input.chars() {
        match ch {
            '<' => in_tag = true,
            '>' => {
                in_tag = false;
                out.push(' ');
            }
            _ if !in_tag => out.push(ch),
            _ => {}
        }
    }
    let decoded = out
        .replace("&nbsp;", " ")
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'");
    // 折叠连续空白并去掉纯符号行残留。
    let mut cleaned = String::with_capacity(decoded.len());
    let mut last_space = false;
    for ch in decoded.chars() {
        if ch.is_whitespace() {
            if !last_space {
                cleaned.push(' ');
            }
            last_space = true;
        } else {
            cleaned.push(ch);
            last_space = false;
        }
    }
    cleaned.trim().to_owned()
}

pub(crate) fn clock(iso: &str) -> String {
    time::OffsetDateTime::parse(iso, &time::format_description::well_known::Rfc3339)
        .map(|time| format!("{:02}:{:02}", time.hour(), time.minute()))
        .unwrap_or_default()
}

pub(crate) fn short_id(id: &str) -> String {
    id.chars().take(8).collect()
}

fn short_name(name: &str) -> String {
    let name = name.split('/').next().unwrap_or(name);
    if name.chars().count() > 10 {
        format!("{}…", name.chars().take(10).collect::<String>())
    } else {
        name.to_owned()
    }
}

/// 设计 `.focus::before` 的左侧绿条 + `.pulse`（8px 绿点 + 4px 光环）。
fn pulse_dot(ui: &mut Ui<'_>) {
    ui.canvas(16.0, 16.0).paint(|painter| {
        // painter 的 circle 是描边：半径一半 + 整宽描边拼成实心圆。
        painter.circle((8.0, 8.0), 3.5, 7.0, theme::green_bg());
        painter.circle((8.0, 8.0), 2.0, 4.0, theme::green());
    });
}

/// 竖分隔线（收件箱三栏之间）。
fn vertical_hairline(ui: &mut Ui<'_>) {
    ui.vertical_separator();
}

/// 收件箱栏头（设计 `.colhead`，32px 高小号标签）。
fn inbox_colhead(ui: &mut Ui<'_>, text: &str) {
    ui.row()
        .w_fill()
        .h(32.0)
        .px(14.0)
        .items_center()
        .children(|ui| ui_kit::section_label(ui, text));
}

/// 消息状态徽标：未分诊 / 已转待办 / 已判无效 / 已做 / 其他。
fn triage_badge(item: &InboxItem) -> (&'static str, Color, Color) {
    if !item.is_triaged() {
        return ("待分诊", theme::purple(), theme::purple_bg());
    }
    match item.triage_state.as_deref() {
        Some("valid") => ("已转待办", theme::green(), theme::green_bg()),
        Some("invalid") => ("已判无效", theme::text2(), theme::hover()),
        Some("done") => ("已做", theme::accent(), theme::accent_weak()),
        Some("other") => ("其他", theme::text2(), theme::hover()),
        _ => ("已处理", theme::text2(), theme::hover()),
    }
}

/// 消息时间：今天只显示 HH:MM，更早显示 MM-DD HH:MM；已处理看处理时间。
fn inbox_time_label(item: &InboxItem) -> String {
    let Some(iso) = item.handled_at() else {
        return "—".to_owned();
    };
    match done_local_time(Some(iso)) {
        Some((date, clock)) if date == Date::today() => clock,
        Some((date, clock)) => format!("{:02}-{:02} {clock}", date.month(), date.day()),
        None => clock(iso),
    }
}

/// 行间发丝线（设计：左右各内缩 8px）。
/// 图标开关按钮：开 = 主色实心、关 = 幽灵样式；文字说明只在 tooltip 里。
fn inset_hairline(ui: &mut Ui<'_>) {
    ui.row()
        .w_fill()
        .px(8.0)
        .children(|ui| ui_kit::hairline(ui));
}

/// 设置页的「段标题 + 卡片」组合（设计 `.sect` / `.sl`）。
pub(crate) fn settings_section(ui: &mut Ui<'_>, title: &str, body: impl FnOnce(&mut Ui<'_>)) {
    ui.column().w_fill().gap(7.0).children(|ui| {
        ui.row()
            .w_fill()
            .px(2.0)
            .children(|ui| ui_kit::section_label(ui, title));
        ui_kit::card(ui).children(body);
    });
}

/// 设置页的单行设置项（设计 `.srow`）：左侧标题/说明，右侧控件。
fn settings_row(
    ui: &mut Ui<'_>,
    title: &str,
    hint: &str,
    first: bool,
    right: impl FnOnce(&mut Ui<'_>),
) {
    ui.column().w_fill().children(|ui| {
        if !first {
            ui_kit::hairline(ui);
        }
        ui.row()
            .w_fill()
            .px(16.0)
            .py(10.0)
            .gap(16.0)
            .items_center()
            .children(|ui| {
                ui.column().w_fill().gap(2.0).children(|ui| {
                    ui.text(title).text_size(12.5).text_color(theme::text());
                    ui.text(hint).text_size(11.0).text_color(theme::text3());
                });
                right(ui);
            });
    });
}

pub(crate) fn kpi_card(ui: &mut Ui<'_>, label: &str, value: &str, hint: &str) {
    ui.container(
        cpui::Style::column()
            .w_fill()
            .p(16.0)
            .gap(4.0)
            .bg(theme::surface())
            .border(1.0, theme::line())
            .rounded(12.0),
    )
    .children(|ui| {
        ui_kit::section_label(ui, label);
        ui.text(value)
            .text_size(22.0)
            .font_semibold()
            .text_color(theme::text());
        ui.text(hint).text_size(11.0).text_color(theme::text3());
    });
}

/// 页头：标题 + 副标题 + 右侧操作（自由函数，避免闭包与 `&mut self` 冲突）。
pub(crate) fn page_head(
    ui: &mut Ui<'_>,
    title: &str,
    subtitle: &str,
    right: impl FnOnce(&mut Ui<'_>),
) {
    ui.row()
        .w_fill()
        .pt(18.0)
        .pb(14.0)
        .gap(16.0)
        .items_center()
        .children(|ui| {
            ui.column().gap(3.0).children(|ui| {
                ui.text(title)
                    .text_size(21.0)
                    .font_semibold()
                    .text_color(theme::text());
                ui.text(subtitle).text_size(12.5).text_color(theme::text2());
            });
            ui.spacer();
            right(ui);
        });
}

// ---------------------------------------------------------------- 无窗口截图

/// 最小 PNG 编码：`Offscreen` 的 0xAARRGGBB 像素 → 8-bit RGB PNG。
///
/// 用 zlib stored 块（不压缩）避免新增依赖；截图只给人和 agent 看，体积可接受。
fn write_png(path: &str, width: u32, height: u32, pixels: &[u32]) -> Result<(), String> {
    let width = width as usize;
    let mut raw = Vec::with_capacity(pixels.len() * 3 + height as usize);
    for row in pixels.chunks(width.max(1)) {
        raw.push(0); // filter: none
        for pixel in row {
            raw.push(((pixel >> 16) & 0xff) as u8);
            raw.push(((pixel >> 8) & 0xff) as u8);
            raw.push((pixel & 0xff) as u8);
        }
    }
    let mut zlib = vec![0x78, 0x01];
    let mut chunks = raw.chunks(65_535).peekable();
    while let Some(chunk) = chunks.next() {
        let last = chunks.peek().is_none();
        zlib.push(u8::from(last));
        zlib.extend_from_slice(&(chunk.len() as u16).to_le_bytes());
        zlib.extend_from_slice(&(!(chunk.len() as u16)).to_le_bytes());
        zlib.extend_from_slice(chunk);
    }
    let (mut a, mut b) = (1u32, 0u32);
    for &byte in &raw {
        a = (a + u32::from(byte)) % 65_521;
        b = (b + a) % 65_521;
    }
    zlib.extend_from_slice(&((b << 16) | a).to_be_bytes());

    let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&(width as u32).to_be_bytes());
    ihdr.extend_from_slice(&height.to_be_bytes());
    ihdr.extend_from_slice(&[8, 2, 0, 0, 0]); // 8-bit、RGB、无隔行
    push_png_chunk(&mut png, b"IHDR", &ihdr);
    push_png_chunk(&mut png, b"IDAT", &zlib);
    push_png_chunk(&mut png, b"IEND", &[]);
    std::fs::write(path, png).map_err(|error| format!("写截图失败: {error}"))
}

fn push_png_chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(kind);
    out.extend_from_slice(data);
    let mut crc = 0xffff_ffffu32;
    for &byte in kind.iter().chain(data) {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ 0xedb8_8320
            } else {
                crc >> 1
            };
        }
    }
    out.extend_from_slice(&(crc ^ 0xffff_ffff).to_be_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn source() -> SourceItem {
        SourceItem {
            id: "script:x".to_owned(),
            kind: "push".to_owned(),
            name: "X 导入".to_owned(),
            enabled: true,
            config_schema: json!({
                "type": "object",
                "properties": {
                    "project": {"type": "string", "enum": ["inbox", "work"]},
                    "flag": {"type": "boolean"},
                    "token": {"type": "string", "x-secret": true}
                },
                "required": ["project", "token"]
            }),
            config: json!({"project": "work", "flag": true}),
            has_credential: true,
            status: Value::Null,
        }
    }

    #[test]
    fn edit_form_builds_config_and_credentials() {
        let mut form = EditForm::from_item(&source());
        assert_eq!(form.values["project"], json!("work"));
        assert_eq!(form.bools["flag"], json!(true));
        assert!(form.secrets.is_empty(), "凭据不回显");

        form.secrets.insert("token".to_owned(), "secret".to_owned());
        let body = form.build().expect("build");
        assert_eq!(body["config"]["project"], json!("work"));
        assert_eq!(body["config"]["flag"], json!(true));
        assert_eq!(body["credentials"]["token"], json!("secret"));
        assert!(body["config"].get("token").is_none(), "敏感字段不进 config");

        // 空白凭据不覆盖已存凭据。
        form.secrets.insert("token".to_owned(), "   ".to_owned());
        assert!(form.build().expect("build").get("credentials").is_none());

        // enum 之外的值 / 缺字段都拒绝。
        form.values.insert("project".to_owned(), "bogus".to_owned());
        assert!(form.build().is_err());
        form.values.remove("project");
        assert!(form.build().is_err());
    }

    #[test]
    fn edit_form_skips_empty_optional_and_locator_fields() {
        let item = SourceItem {
            id: "pif:mine".to_owned(),
            kind: "aws.pif".to_owned(),
            name: "PIF".to_owned(),
            enabled: true,
            config_schema: json!({
                "type": "object",
                "properties": {
                    "base_url": {"type": "string", "title": "服务地址"},
                    "module": {"type": "string", "title": "模块过滤"},
                    "limit": {"type": "integer", "title": "最多条数"},
                    "python": {"type": "string", "title": "Python 解释器", "x-locator": true},
                    "aws_pif_script": {"type": "string", "title": "PIF 脚本", "x-locator": true}
                },
                "required": ["base_url"]
            }),
            config: json!({"base_url": "https://zentao.example.com"}),
            has_credential: false,
            status: Value::Null,
        };
        let form = EditForm::from_item(&item);
        assert!(!form.has_credential);
        assert_eq!(form.fields.iter().filter(|field| field.locator).count(), 2);
        let body = form.build().expect("可选字段/x-locator 留空不应报错");
        let config = body["config"].as_object().expect("config");
        assert_eq!(config.len(), 1, "空的可选字段与 x-locator 字段不下发");
        assert_eq!(config["base_url"], json!("https://zentao.example.com"));
        assert!(body.get("credentials").is_none());
    }

    #[test]
    fn edit_form_tracks_saved_credential_for_secret_status() {
        let saved = EditForm::from_item(&source());
        assert!(saved.has_credential, "已有凭据的源编辑时应显示「已保存」");
        let mut item = source();
        item.has_credential = false;
        assert!(!EditForm::from_item(&item).has_credential);
    }

    #[test]
    fn new_form_requires_secret_values() {
        let mut form = NewForm::from_template(&zentao_template());
        form.id = "zentao:main".to_owned();
        form.values.insert(
            "base_url".to_owned(),
            "https://zentao.example.com".to_owned(),
        );
        form.values
            .insert("execution_id".to_owned(), "42".to_owned());
        let error = form.build().expect_err("必填凭据为空应拒绝");
        assert!(
            error.contains("访问令牌"),
            "错误应指出缺的凭据字段：{error}"
        );
        form.secrets.insert("token".to_owned(), "secret".to_owned());
        assert!(form.build().is_ok());
    }

    #[test]
    fn credential_storage_paths_match_creds_dir() {
        assert_eq!(creds_dir_for("/tmp/qs-ui-copy"), "/tmp/qs-ui-copy/creds/");
        assert_eq!(creds_dir_for("/tmp/qs-ui-copy/"), "/tmp/qs-ui-copy/creds/");
        assert_eq!(
            creds_file_for("/tmp/qs-ui-copy", "gitlab:open-aws"),
            "/tmp/qs-ui-copy/creds/gitlab:open-aws.json"
        );
    }

    #[test]
    fn settings_compat_renders_sources_when_integrations_or_focusing() {
        assert!(settings_shows_sources(Some("integrations"), false));
        assert!(settings_shows_sources(None, true));
        assert!(settings_shows_sources(Some("integrations"), true));
        assert!(!settings_shows_sources(None, false));
        assert!(!settings_shows_sources(Some("triggers"), false));
        assert!(
            !settings_shows_sources(Some("triggers"), true),
            "triggers 段优先"
        );
    }

    fn zentao_template() -> IntegrationTemplate {
        IntegrationTemplate {
            kind: "zentao".to_owned(),
            name: "禅道".to_owned(),
            description: "拉取禅道指派给我的缺陷".to_owned(),
            push_only: false,
            schema: json!({
                "type": "object",
                "properties": {
                    "base_url": {"type": "string"},
                    "execution_id": {"type": "integer"},
                    "token": {"type": "string", "x-secret": true}
                },
                "required": ["base_url", "execution_id", "token"]
            }),
            defaults: json!({"execution_id": 12}),
        }
    }

    #[test]
    fn new_form_is_template_driven() {
        let mut form = NewForm::from_template(&zentao_template());
        assert_eq!(form.kind, "zentao");
        assert!(!form.push_only);
        assert!(form.id.starts_with("zentao:"));
        assert_eq!(
            form.values.get("execution_id").map(String::as_str),
            Some("12")
        );
        assert!(form.build().is_err(), "缺必填字段拒绝");
        form.id = "zentao:main".to_owned();
        form.values.insert(
            "base_url".to_owned(),
            "https://zentao.example.com".to_owned(),
        );
        form.values
            .insert("execution_id".to_owned(), "42".to_owned());
        form.secrets.insert("token".to_owned(), "secret".to_owned());
        let body = form.build().expect("build");
        assert_eq!(body["id"], json!("zentao:main"));
        assert_eq!(body["kind"], json!("zentao"));
        assert_eq!(body["config"]["execution_id"], json!(42));
        assert_eq!(body["credentials"]["token"], json!("secret"));
        assert_eq!(body["enabled"], json!(false));
        assert!(body["config"].get("token").is_none(), "敏感字段不进 config");
    }

    #[test]
    fn new_form_rejects_blank_id() {
        let mut form = NewForm::from_template(&zentao_template());
        form.id = "  ".to_owned();
        assert!(form.build().is_err());
    }

    #[test]
    fn utc_epoch_and_local_done_time() {
        // 2026-12-08T09:12:00Z 的 Unix 秒（与 `date -u` 对齐）。
        assert_eq!(
            utc_epoch_secs("2026-12-08T09:12:00.000Z"),
            Some(1_796_721_120)
        );
        assert_eq!(days_from_civil(1970, 1, 1), 0);
        // 本地时区未知，只断言返回了合法日期与 HH:MM；日期应落在 UTC 日 ±1 内。
        let (date, clock) = done_local_time(Some("2026-12-08T09:12:00.000Z")).expect("local time");
        assert_eq!(clock.len(), 5);
        assert_eq!(clock.as_bytes()[2], b':');
        let utc_date = Date::new(2026, 12, 8).expect("date");
        assert!(utc_date.days_until(date).abs() <= 1);
        assert_eq!(done_local_time(None), None);
        assert_eq!(done_local_time(Some("not-a-timestamp")), None);
    }

    #[test]
    fn today_progress_uses_today_done_not_lifetime_done() {
        // 历史累计 26 条已完成、今天 0 条完成、8 条待办：今日完成度必须是 0/8。
        assert_eq!(today_progress(0, 8), (0, 8));
        // 今天完成 5 条后，分母是「今天完成 + 当前待办」，不是全量任务数。
        assert_eq!(today_progress(5, 3), (5, 8));
        assert_eq!(today_progress(0, 0), (0, 0));
    }

    #[test]
    fn due_buckets_follow_local_today() {
        let today = Date::new(2026, 12, 8).expect("date");
        assert_eq!(
            due_bucket(Some("2026-12-06T09:00:00.000Z"), today),
            DueBucket::Overdue(2)
        );
        assert_eq!(
            due_bucket(Some("2026-12-08T23:00:00.000Z"), today),
            DueBucket::Today
        );
        assert_eq!(
            due_bucket(Some("2026-12-10T09:00:00.000Z"), today),
            DueBucket::Later(2)
        );
        assert_eq!(due_bucket(None, today), DueBucket::None);
        assert_eq!(due_bucket(Some("bogus"), today), DueBucket::None);
    }

    #[test]
    fn relative_ago_uses_chinese_units() {
        assert_eq!(relative_ago(0), "刚刚");
        assert_eq!(relative_ago(3), "3 分钟前");
        assert_eq!(relative_ago(90), "1 小时前");
        assert_eq!(relative_ago(60 * 30), "1 天前");
    }

    #[test]
    fn source_status_labels_prefer_last_poll_and_surface_error() {
        let status = json!({
            "last_polled_at": "2020-01-01T00:00:00.000Z",
            "last_success_at": "2020-01-01T00:00:00.000Z",
            "last_error": {"code": "needs_auth", "message": "401 Unauthorized"}
        });
        assert!(source_last_poll_label(&status).ends_with('前'));
        assert_eq!(source_last_error(&status), Some("401 Unauthorized"));

        let legacy = json!({ "last_success_at": "2020-01-01T00:00:00.000Z" });
        assert!(
            source_last_poll(&legacy).is_some(),
            "旧数据回退 last_success_at"
        );
        assert_eq!(source_last_poll_label(&Value::Null), "—");
        assert_eq!(source_last_error(&Value::Null), None);
    }

    #[test]
    fn append_tags_keeps_existing_and_dedups() {
        let existing = vec!["工作".to_owned()];
        let added = vec!["客户A".to_owned(), "工作".to_owned()];
        assert_eq!(
            append_tags(&existing, &added),
            vec!["工作", "客户A"],
            "原有标签保留，新标签追加且去重"
        );
        assert_eq!(append_tags(&[], &added), vec!["客户A", "工作"]);
        assert_eq!(append_tags(&existing, &[]), vec!["工作"]);
    }

    #[test]
    fn toggle_tag_adds_removes_and_keeps_primary() {
        let tags = vec!["工作".to_owned()];
        assert_eq!(toggle_tag(&tags, "客户A"), vec!["工作", "客户A"]);
        assert_eq!(toggle_tag(&tags, "工作"), Vec::<String>::new());
        assert_eq!(toggle_tag(&[], "工作"), vec!["工作"]);
    }

    #[test]
    fn tag_pick_state_covers_none_partial_and_all() {
        use ui_kit::TagPickState::{Mixed, Off, On};
        assert_eq!(tag_pick_state(0, 3), Off);
        assert_eq!(tag_pick_state(0, 0), Off);
        assert_eq!(tag_pick_state(1, 3), Mixed);
        assert_eq!(tag_pick_state(3, 3), On);
    }

    #[test]
    fn parse_tags_input_splits_and_dedups() {
        assert_eq!(
            parse_tags_input("工作, 紧急  工作；下周、#OK #ok"),
            vec!["工作", "紧急", "下周", "OK", "ok"]
        );
        assert!(parse_tags_input("   , ，   ").is_empty());
        assert_eq!(parse_tags_input("#x"), vec!["x"]);
    }

    #[test]
    fn short_tag_truncates_long_labels() {
        assert_eq!(short_tag("短标签"), "短标签");
        assert_eq!(short_tag("一二三四五六七八九"), "一二三四五六七八…");
    }

    #[test]
    fn open_url_ignores_blank_urls() {
        assert!(!open_url(""));
        assert!(!open_url("   "));
    }

    #[test]
    fn config_summary_lists_non_null_pairs() {
        let source = SourceItem {
            id: "zentao:main".to_owned(),
            kind: "zentao".to_owned(),
            name: "禅道".to_owned(),
            enabled: true,
            config_schema: Value::Null,
            config: json!({"base_url": "https://zentao.example", "project": "P1", "unused": null}),
            has_credential: true,
            status: Value::Null,
        };
        assert_eq!(
            config_summary(&source),
            "服务地址=https://zentao.example · 项目=P1"
        );
    }

    #[test]
    fn default_due_follows_settings() {
        assert_eq!(default_due_at(settings::DefaultDue::None), None);
        assert_eq!(
            default_due_at(settings::DefaultDue::Today),
            Some(today_due())
        );
        assert_eq!(
            default_due_at(settings::DefaultDue::Tomorrow),
            Some(tomorrow_due())
        );
    }

    #[test]
    fn quick_add_splits_tags_out_of_title() {
        assert_eq!(
            parse_inline_tags("#工作 写周报 #周报"),
            vec!["工作", "周报"]
        );
        assert_eq!(parse_inline_tags("写周报"), Vec::<String>::new());
        assert_eq!(parse_tags_input("#工作, 紧急"), vec!["工作", "紧急"]);
        assert_eq!(strip_tag_tokens("#工作 写周报 #周报"), "写周报");
        // 只有标签时保留原文，别建出空标题。
        assert_eq!(strip_tag_tokens("#工作"), "#工作");
        assert_eq!(strip_tag_tokens("  写周报  "), "写周报");
    }

    #[test]
    fn tag_groups_put_untagged_last_and_sort_by_name() {
        let mut untagged = task();
        untagged.id = "u".to_owned();
        untagged.title = "无标签".to_owned();
        untagged.tags = Vec::new();
        let mut banana = task();
        banana.id = "b".to_owned();
        banana.tags = vec!["Banana".to_owned()];
        let mut apple = task();
        apple.id = "a".to_owned();
        apple.tags = vec!["apple".to_owned(), "x".to_owned()];
        let groups = group_by_tag(vec![untagged, banana, apple]);
        let keys: Vec<&str> = groups.iter().map(|(key, _)| key.as_str()).collect();
        assert_eq!(keys, vec!["apple", "Banana", ""]);
        // 多个标签只看第一个（列表内分组只按主标签）。
        assert_eq!(groups[0].1[0].id, "a");
    }

    #[test]
    fn normalize_source_time_accepts_common_source_formats() {
        // 禅道 openedDate 是「空格 + 无时区」；GitLab 常见 RFC3339（带 Z / 毫秒）。
        assert_eq!(
            normalize_source_time("2026-12-01 03:04:05"),
            Some("2026-12-01T03:04:05".to_owned())
        );
        assert_eq!(
            normalize_source_time("2026-12-01T03:04:05Z"),
            Some("2026-12-01T03:04:05".to_owned())
        );
        assert_eq!(
            normalize_source_time("2026-12-01T03:04:05.123+08:00"),
            Some("2026-12-01T03:04:05".to_owned())
        );
        // 只有日期：时分秒补 00:00:00，仍可比。
        assert_eq!(
            normalize_source_time("2026-12-01"),
            Some("2026-12-01T00:00:00".to_owned())
        );
        // 垃圾输入不猜：宁可不排序也不排错。
        assert_eq!(normalize_source_time(""), None);
        assert_eq!(normalize_source_time("2026/12/01"), None);
        assert_eq!(normalize_source_time("昨天"), None);
    }

    #[test]
    fn source_time_prefers_normalized_key_then_opened_date() {
        let normalized = serde_json::json!({ "source_created_at": "2026-12-01T03:04:05" });
        let raw_zentao = serde_json::json!({ "openedDate": "2026-12-01 03:04:05" });
        assert_eq!(
            source_time(&normalized).as_deref(),
            Some("2026-12-01T03:04:05")
        );
        // 老数据/纯透传：来源原键也认，等价归一。
        assert_eq!(source_time(&raw_zentao), source_time(&normalized));
        assert_eq!(source_time(&serde_json::json!({})), None);
    }

    #[test]
    fn retag_for_group_replaces_primary_tag() {
        let tags = vec!["bug".to_owned(), "登录".to_owned()];
        // 拖到「禅道」组：主标签换掉，附加标签保留（不丢用户已有的分类）。
        assert_eq!(
            retag_for_group(&tags, "禅道"),
            vec!["禅道".to_owned(), "登录".to_owned()]
        );
        // 拖到「未分类」：只去掉主标签。
        assert_eq!(retag_for_group(&tags, ""), vec!["登录".to_owned()]);
        assert!(retag_for_group(&tags, "x").len() == tags.len());
        // 原本没标签：落到哪组就补哪个主标签。
        assert_eq!(
            retag_for_group(&[], "工作"),
            vec!["工作".to_owned()],
            "空标签任务落到分组后要带上组名"
        );
    }

    fn task() -> TaskItem {
        TaskItem {
            id: "t1".to_owned(),
            title: "写周报".to_owned(),
            status: "todo".to_owned(),
            priority: Some("P1".to_owned()),
            due_at: Some(format!("{}T09:30:00.000Z", iso_date(Date::today()))),
            group_id: Some("work".to_owned()),
            executing: false,
            tags: vec!["周报".to_owned()],
            source_id: None,
            external_id: None,
            url: None,
            description: Some("旧描述".to_owned()),
            sort: Some(3),
            completed_at: None,
            done_source: None,
            ext: serde_json::json!({}),
        }
    }

    #[test]
    fn parse_hhmm_accepts_common_forms() {
        assert_eq!(parse_hhmm("9:5"), Some("09:05".to_owned()));
        assert_eq!(parse_hhmm("18:30"), Some("18:30".to_owned()));
        assert_eq!(parse_hhmm("0730"), Some("07:30".to_owned()));
        assert_eq!(parse_hhmm("7"), Some("07:00".to_owned()));
        assert_eq!(parse_hhmm("24:00"), None);
        assert_eq!(parse_hhmm("12:60"), None);
        assert_eq!(parse_hhmm("中午"), None);
    }

    #[test]
    fn detail_form_follows_due_presets_and_keeps_time() {
        let item = task();
        let mut form = DetailForm::from_item(&item);
        assert_eq!(form.due, DueEdit::Today);
        assert_eq!(form.time, "09:30");
        assert_eq!(form.due_at(), item.due_at);
        form.due = DueEdit::Tomorrow;
        form.time = "20:05".to_owned();
        let tomorrow = iso_date(Date::today().add_days(1));
        assert_eq!(form.due_at(), Some(format!("{tomorrow}T20:05:00.000Z")));
        form.due = DueEdit::None;
        assert_eq!(form.due_at(), None);
        // 非法时间回落 18:00。
        form.due = DueEdit::Keep;
        form.time = "nope".to_owned();
        let kept = item.due_at.clone().unwrap();
        let date = &kept[0..10];
        assert_eq!(form.due_at(), Some(format!("{date}T18:00:00.000Z")));
    }

    #[test]
    fn details_for_task_without_due_default_to_none() {
        let mut item = task();
        item.due_at = None;
        let form = DetailForm::from_item(&item);
        assert_eq!(form.due, DueEdit::None);
        assert_eq!(form.time, "18:00");
        assert_eq!(form.due_at(), None);
        assert!(!form.desc_dirty);
    }

    #[test]
    fn task_patch_applies_and_clears_fields() {
        let mut item = task();
        apply_task_patch(
            &mut item,
            &json!({
                "title": "改名",
                "priority": null,
                "due_at": null,
                "group_id": null,
                "tags": ["a", "b"],
                "description": "新描述"
            }),
        );
        assert_eq!(item.title, "改名");
        assert_eq!(item.priority, None);
        assert_eq!(item.due_at, None);
        assert_eq!(item.group_id, None);
        assert_eq!(item.tags, vec!["a".to_owned(), "b".to_owned()]);
        assert_eq!(item.description.as_deref(), Some("新描述"));
    }

    #[test]
    fn previous_patch_reads_only_touched_fields() {
        let item = task();
        let previous = previous_patch(&item, &json!({ "priority": "P0", "description": null }));
        assert_eq!(
            previous,
            json!({ "priority": "P1", "description": "旧描述" })
        );
    }

    fn done_at(ts: &str, source_id: Option<&str>) -> TaskItem {
        let mut item = task();
        item.status = "done".to_owned();
        item.completed_at = Some(ts.to_owned());
        item.source_id = source_id.map(str::to_owned);
        item
    }

    fn summary_with_days(days: &[(&str, u64, u64)]) -> SummaryStats {
        SummaryStats {
            rev: 1,
            days: days
                .iter()
                .map(|(date, created, done)| crate::client::DayStats {
                    date: (*date).to_owned(),
                    created: *created,
                    done: *done,
                })
                .collect(),
            todo: 2,
            overdue: 1,
        }
    }

    #[test]
    fn review_windows_follow_range_week_and_month() {
        let today = Date::new(2026, 12, 15).expect("date");
        let monday = today.add_days(-(today.weekday() as i64));
        assert_eq!(
            review_chart_window(ReviewRange::Today, today),
            (today.add_days(-6), today, "近 7 天")
        );
        assert_eq!(
            review_chart_window(ReviewRange::Yesterday, today),
            (today.add_days(-7), today.add_days(-1), "近 7 天")
        );
        assert_eq!(
            review_chart_window(ReviewRange::ThisWeek, today),
            (monday, today, "本周")
        );
        assert_eq!(
            review_chart_window(ReviewRange::LastWeek, today),
            (monday.add_days(-7), monday.add_days(-1), "上周")
        );
        assert_eq!(
            review_chart_window(ReviewRange::ThisMonth, today),
            (Date::new(2026, 12, 1).expect("month start"), today, "本月")
        );
        assert_eq!(
            review_chart_window(ReviewRange::All, today),
            (today.add_days(-89), today, "近 90 天")
        );

        assert_eq!(
            review_created_window(ReviewRange::Today, today),
            (Some(today), Some(today), "今天")
        );
        assert_eq!(
            review_created_window(ReviewRange::LastWeek, today),
            (Some(monday.add_days(-7)), Some(monday.add_days(-1)), "上周")
        );
        assert_eq!(
            review_created_window(ReviewRange::All, today),
            (None, None, "近 90 天")
        );

        assert!(review_in_range(today, ReviewRange::Today, today, monday));
        assert!(!review_in_range(
            today.add_days(-1),
            ReviewRange::Today,
            today,
            monday
        ));
        assert!(review_in_range(
            monday,
            ReviewRange::ThisWeek,
            today,
            monday
        ));
        assert!(!review_in_range(
            monday.add_days(-1),
            ReviewRange::ThisWeek,
            today,
            monday
        ));
        assert!(review_in_range(
            monday.add_days(-7),
            ReviewRange::LastWeek,
            today,
            monday
        ));
        assert!(!review_in_range(
            monday,
            ReviewRange::LastWeek,
            today,
            monday
        ));
        assert!(review_in_range(
            Date::new(2026, 12, 1).expect("date"),
            ReviewRange::ThisMonth,
            today,
            monday
        ));
        assert!(!review_in_range(
            Date::new(2026, 11, 30).expect("date"),
            ReviewRange::ThisMonth,
            today,
            monday
        ));
        assert!(review_in_range(
            Date::new(2020, 1, 1).expect("date"),
            ReviewRange::All,
            today,
            monday
        ));
    }

    #[test]
    fn review_chart_merges_board_created_and_timeline_done() {
        let board = summary_with_days(&[
            ("2026-12-11", 2, 9),
            ("2026-12-10", 3, 5),
            ("2026-12-09", 7, 0),
        ]);
        let window =
            review_created_window(ReviewRange::Yesterday, Date::new(2026, 12, 11).unwrap());
        assert_eq!(
            board_created_between(&board, (window.0, window.1)),
            3,
            "昨天只统计 12-10 一天"
        );
        assert_eq!(
            board_created_between(
                &board,
                (
                    Some(Date::new(2026, 12, 10).unwrap()),
                    Some(Date::new(2026, 12, 11).unwrap())
                )
            ),
            5
        );
        assert_eq!(
            board_created_between(&board, (None, None)),
            12,
            "全部范围用整段看板"
        );

        let ts1 = "2026-12-10T09:00:00.000Z";
        let ts2 = "2026-12-11T09:00:00.000Z";
        let d1 = done_local_time(Some(ts1)).expect("local").0;
        let d2 = done_local_time(Some(ts2)).expect("local").0;
        // 用实际本地日期反推窗口，避免测试受时区影响。
        let (start, end) = if d1 <= d2 { (d1, d2) } else { (d2, d1) };
        let rows = review_chart_days(
            start,
            end,
            Some(&board),
            &[done_at(ts1, None), done_at(ts1, None), done_at(ts2, None)],
        );
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].date, start);
        assert_eq!(rows[1].date, end);
        assert_eq!(rows.iter().map(|row| row.done).sum::<u64>(), 3);
        assert_eq!(
            rows.iter().map(|row| row.created).sum::<u64>(),
            board_created_between(&board, (Some(start), Some(end))),
            "逐日新增之和应等于看板窗口汇总"
        );
        assert!(
            review_chart_days(start, end, None, &[])
                .iter()
                .all(|row| row.created == 0 && row.done == 0)
        );
    }

    #[test]
    fn review_source_stats_groups_sorts_and_folds_rest() {
        let ts_today = "2026-12-15T09:00:00.000Z";
        let ts_yesterday = "2026-12-14T09:00:00.000Z";
        let local_today = done_local_time(Some(ts_today)).expect("local").0;
        let local_yesterday = done_local_time(Some(ts_yesterday)).expect("local").0;
        assert!(local_today > local_yesterday, "两个时刻必须落在相邻本地日");
        let monday = local_today.add_days(-(local_today.weekday() as i64));
        let mut map = HashMap::new();
        map.insert("zentao:main".to_owned(), ("禅道".to_owned(), IconName::Bug));
        map.insert(
            "pif:mine".to_owned(),
            ("AWS PIF".to_owned(), IconName::Cloud),
        );
        let items = vec![
            done_at(ts_today, Some("zentao:main")),
            done_at(ts_today, Some("zentao:main")),
            done_at(ts_today, Some("pif:mine")),
            done_at(ts_today, None),
            done_at(ts_yesterday, Some("pif:mine")),
        ];
        let rows = review_source_stats(&items, ReviewRange::Today, local_today, monday, &map);
        assert_eq!(
            rows.iter()
                .map(|row| (row.name.as_str(), row.count))
                .collect::<Vec<_>>(),
            vec![("禅道", 2), ("AWS PIF", 1), ("未标记来源", 1)]
        );
        let rows = review_source_stats(&items, ReviewRange::Yesterday, local_today, monday, &map);
        assert_eq!(
            rows.iter()
                .map(|row| (row.name.as_str(), row.count))
                .collect::<Vec<_>>(),
            vec![("AWS PIF", 1)]
        );

        // 超过 5 种来源时把尾部合并成「其他」，不静默丢数量。
        let ids = ["a:1", "b:2", "c:3", "d:4", "e:5", "f:6"];
        let mut many = HashMap::new();
        let mut many_items = Vec::new();
        for (index, id) in ids.iter().enumerate() {
            many.insert((*id).to_owned(), ((*id).to_owned(), IconName::Inbox));
            for _ in 0..(6 - index) {
                many_items.push(done_at(ts_today, Some(id)));
            }
        }
        let rows = review_source_stats(&many_items, ReviewRange::All, local_today, monday, &many);
        assert_eq!(rows.len(), 6);
        assert_eq!(rows[5].name, "其他");
        assert_eq!(rows[5].count, 1);
    }
}

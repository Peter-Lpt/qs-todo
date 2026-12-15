//! 触发链 v1 UI（ADR-0015）：消息页分诊台 / 日志页 / 设置页触发器分区 / 执行页 hook 状态。
//!
//! 只做「视图 + 意图」：数据来自 `GuiClient`（`app.rs` 的后台线程拉取），
//! 用户动作以 [`ChainIntent`] 返回给 `app.rs`，由后台线程调 qs-serve 并刷新。
//! 契约真源：`contracts/v1/{triggers,logs,triage,dispatches}.json`（task-2 已落地）。

use cpui::{Align, Color, IconName, Rect, Style, Ui};
use serde_json::{Value, json};

use crate::app::{clock, kpi_card, page_head, short_id};
use crate::client::{ChainSnapshot, DispatchItem, InboxItem, LogItem, TriggerItem};
use crate::{theme, ui_kit};

// ---------------------------------------------------------------- 状态

/// 四组链式数据（触发器 / 日志 / 分诊 / 派发）。
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ChainData {
    pub triggers: Vec<TriggerItem>,
    pub logs: Vec<LogItem>,
    pub triage: Vec<crate::client::TriageRecord>,
    pub dispatches: Vec<DispatchItem>,
}

impl ChainData {
    /// 某条消息最近一次分诊记录（同 item 可能被多次分诊，取最新）。
    pub fn triage_of(&self, item_id: &str) -> Option<&crate::client::TriageRecord> {
        self.triage.iter().rev().find(|row| row.item_id == item_id)
    }

    /// 某任务关联的派发（执行页 hook 状态用）。
    pub fn dispatch_of_task(&self, task_id: &str) -> Option<&DispatchItem> {
        self.dispatches
            .iter()
            .find(|dispatch| dispatch.task_id.as_deref() == Some(task_id))
    }

    /// 某执行关联的 hook 日志（回调成功/失败）。
    pub fn hook_log(&self, execution_id: &str) -> Option<&LogItem> {
        self.logs
            .iter()
            .find(|log| log.category == "hook" && log.execution_id.as_deref() == Some(execution_id))
    }
}

/// 日志过滤窗口。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LogWindow {
    #[default]
    All,
    Hour1,
    Day1,
    Week7,
}

impl LogWindow {
    /// `since` 参数（ISO）；`All` 返回空串。
    fn since(self) -> String {
        let now = time::OffsetDateTime::now_utc();
        let offset = match self {
            LogWindow::All => return String::new(),
            LogWindow::Hour1 => time::Duration::hours(1),
            LogWindow::Day1 => time::Duration::hours(24),
            LogWindow::Week7 => time::Duration::days(7),
        };
        (now - offset)
            .format(&time::format_description::well_known::Rfc3339)
            .unwrap_or_default()
    }
}

/// 消息页分诊台的待提交草稿（四选一后二段式表单）。
#[derive(Debug, Clone)]
struct TriageDraft {
    item_id: String,
    kind: DraftKind,
}

#[derive(Debug, Clone)]
enum DraftKind {
    Done { task_id: String },
    Other { note: String },
}

/// 计划预览（`/v1/triggers/{id}/dry-run` 的返回）。
#[derive(Debug, Clone, Default)]
pub struct Preview {
    pub trigger_id: String,
    pub matched: usize,
    pub ops: Vec<Value>,
    pub error: Option<String>,
}

/// 触发器编辑/新建表单（三步：当 / 则 / 安全）。
#[derive(Debug, Clone)]
pub struct TriggerForm {
    pub id: Option<String>,
    pub name: String,
    pub source: String,
    pub keyword: String,
    pub conditions: Vec<Condition>,
    pub action: String,
    pub title: String,
    pub priority: String,
    pub runner: String,
    pub repo: String,
    pub brief: String,
    pub auto_complete: bool,
    pub cooldown_s: String,
    pub max_per_batch: String,
    pub dry_run: bool,
    pub error: Option<String>,
}

/// 「当」的一条条件（字段 / 操作符 / 值，AND 组合）。
#[derive(Debug, Clone)]
pub struct Condition {
    pub field: String,
    pub op: String,
    pub value: String,
}

impl Default for TriggerForm {
    fn default() -> Self {
        TriggerForm {
            id: None,
            name: String::new(),
            source: "all".to_owned(),
            keyword: String::new(),
            conditions: Vec::new(),
            action: "dispatch".to_owned(),
            title: "{{item.title}}".to_owned(),
            priority: String::new(),
            runner: "dsh".to_owned(),
            repo: "qs-todo".to_owned(),
            brief: "处理 {{item.title}}".to_owned(),
            auto_complete: true,
            cooldown_s: "600".to_owned(),
            max_per_batch: "5".to_owned(),
            dry_run: false,
            error: None,
        }
    }
}

impl TriggerForm {
    fn new() -> TriggerForm {
        TriggerForm::default()
    }

    fn from_trigger(trigger: &TriggerItem) -> TriggerForm {
        let mut form = TriggerForm {
            id: Some(trigger.id.clone()),
            name: trigger.name.clone(),
            cooldown_s: trigger.cooldown_s.to_string(),
            max_per_batch: trigger.max_per_batch.to_string(),
            dry_run: trigger.dry_run,
            ..TriggerForm::default()
        };
        if let Some(source) = trigger.when["source"].as_str() {
            form.source = source.to_owned();
        }
        if let Some(conditions) = trigger.when["conditions"].as_array() {
            for condition in conditions {
                let field = condition["field"].as_str().unwrap_or("title");
                let op = condition["op"].as_str().unwrap_or("eq");
                let value = condition["value"].as_str().unwrap_or_default();
                if field == "title" && op == "contains" && form.keyword.is_empty() {
                    form.keyword = value.to_owned();
                } else {
                    form.conditions.push(Condition {
                        field: field.to_owned(),
                        op: op.to_owned(),
                        value: value.to_owned(),
                    });
                }
            }
        }
        if let Some(action) = trigger.then["action"].as_str() {
            form.action = action.to_owned();
        }
        let template = &trigger.then["plan_template"];
        if let Some(title) = template["title"].as_str() {
            form.title = title.to_owned();
        }
        if let Some(priority) = template["priority"].as_str() {
            form.priority = priority.to_owned();
        }
        if let Some(runner) = template["runner"].as_str() {
            form.runner = runner.to_owned();
        }
        if let Some(repo) = template["repo"].as_str() {
            form.repo = repo.to_owned();
        }
        if let Some(brief) = template["brief"].as_str() {
            form.brief = brief.to_owned();
        }
        form.auto_complete = template["auto_complete_task"].as_bool().unwrap_or(true);
        form
    }

    /// 表单 → `trigger.create` / `trigger.update` 的 body（校验失败返回中文错误）。
    pub fn build(&self) -> std::result::Result<Value, String> {
        if self.name.trim().is_empty() {
            return Err("名称不能为空".to_owned());
        }
        let cooldown_s: i64 = self
            .cooldown_s
            .trim()
            .parse()
            .map_err(|_| "冷却时间必须是整数秒".to_owned())?;
        let max_per_batch: i64 = self
            .max_per_batch
            .trim()
            .parse()
            .map_err(|_| "每批上限必须是整数".to_owned())?;
        if cooldown_s < 0 {
            return Err("冷却时间不能为负".to_owned());
        }
        if max_per_batch <= 0 {
            return Err("每批上限必须大于 0".to_owned());
        }
        let mut conditions: Vec<Value> = Vec::new();
        if !self.keyword.trim().is_empty() {
            conditions.push(json!({
                "field": "title",
                "op": "contains",
                "value": self.keyword.trim(),
            }));
        }
        for condition in &self.conditions {
            if condition.field.trim().is_empty() || condition.value.trim().is_empty() {
                continue;
            }
            conditions.push(json!({
                "field": condition.field.trim(),
                "op": condition.op.trim(),
                "value": condition.value.trim(),
            }));
        }
        let mut when = json!({});
        if self.source != "all" {
            when["source"] = json!(self.source);
        }
        if !conditions.is_empty() {
            when["conditions"] = json!(conditions);
        }
        let mut template = json!({ "title": self.title.trim() });
        if !self.priority.is_empty() {
            template["priority"] = json!(self.priority);
        }
        if self.action == "dispatch" {
            template["runner"] = json!(self.runner.trim());
            template["repo"] = json!(self.repo.trim());
            template["brief"] = json!(self.brief.trim());
            template["auto_complete_task"] = json!(self.auto_complete);
        }
        let then = json!({ "action": self.action, "plan_template": template });
        Ok(json!({
            "name": self.name.trim(),
            "when": when,
            "then": then,
            "cooldown_s": cooldown_s,
            "max_per_batch": max_per_batch,
            "dry_run": self.dry_run,
        }))
    }
}

/// UI → 后台的动作（`app.rs` 转成 `Action::Chain`）。
#[derive(Debug, Clone)]
pub enum ChainIntent {
    Triage {
        item_id: String,
        choice: TriageChoice,
    },
    SaveTrigger {
        id: Option<String>,
        body: Value,
    },
    DeleteTrigger(String),
    ToggleTrigger {
        id: String,
        enabled: bool,
    },
    DryRun {
        id: String,
        item_ids: Vec<String>,
    },
    LoadLogs {
        query: String,
    },
    Refresh,
}

/// 分诊四选一的后续（由后台线程组合成多次 API 调用）。
#[derive(Debug, Clone)]
pub enum TriageChoice {
    /// 无效：一键丢弃，reason/note 可空。
    Invalid {
        reason: String,
        note: String,
    },
    ValidTodo {
        title: String,
        priority: Option<String>,
        /// 截止时间由 app 层按「数据源偏好」决定（`None` = 不带截止，只有 app 填得出来）。
        due_at: Option<String>,
        /// 来源（如 `zentao_bugs:mine`）；手动新建时为空。
        source_id: Option<String>,
        /// 来源内的编号（禅道 bugID / GitLab iid），转出的待办显示 `#编号`。
        external_id: Option<String>,
        /// 原文链接，浏览器可直接打开。
        url: Option<String>,
        /// 来源扩展位（如禅道 openedDate）；转出的待办把它落成 `ext`，排序/显示要用。
        ext: Option<serde_json::Value>,
    },
    ValidDispatch {
        title: String,
        runner: String,
        repo: String,
        brief: String,
    },
    DoneTask {
        task_id: String,
    },
    DoneOnly,
    Other {
        note: String,
    },
}

/// 分诊台 + 日志 + 触发器的 UI 状态（挂在 `GuiApp` 上，跨帧保留）。
pub struct TriggerState {
    pub data: ChainData,
    /// 一次性提示（保存成功/失败、分诊结果）。
    pub message: Option<String>,
    pub log_level: String,
    pub log_category: String,
    pub log_window: LogWindow,
    /// 过滤条搜索框里用户输入的关键字（与发请求的 query 串分开）。
    pub search: String,
    log_query: String,
    log_dirty: bool,
    pub selected_log: Option<String>,
    form: Option<TriggerForm>,
    draft: Option<TriageDraft>,
    pub preview: Option<Preview>,
    /// 试运行用的条目（消息页第一条未分诊条目；没有则空）。
    pub dry_run_item: Option<String>,
}

impl Default for TriggerState {
    fn default() -> Self {
        TriggerState {
            data: ChainData::default(),
            message: None,
            log_level: "all".to_owned(),
            log_category: "all".to_owned(),
            log_window: LogWindow::All,
            search: String::new(),
            log_query: String::new(),
            log_dirty: true,
            selected_log: None,
            form: None,
            draft: None,
            preview: None,
            dry_run_item: None,
        }
    }
}

impl TriggerState {
    /// 收到一帧链式快照。
    pub fn on_chain(&mut self, snapshot: ChainSnapshot) {
        self.data = ChainData {
            triggers: snapshot.triggers,
            logs: snapshot.logs,
            triage: snapshot.triage,
            dispatches: snapshot.dispatches,
        };
    }

    /// 收到一次 dry-run 结果。
    pub fn on_dry_run(&mut self, value: &Value) {
        let ops = value["ops"].as_array().cloned().unwrap_or_default();
        let matched = value["matched"].as_array().map(Vec::len).unwrap_or(0);
        self.preview = Some(Preview {
            trigger_id: value["trigger_id"].as_str().unwrap_or_default().to_owned(),
            matched,
            ops,
            error: value["error"]["message"].as_str().map(str::to_owned),
        });
    }

    pub fn flash(&mut self, text: impl Into<String>) {
        self.message = Some(text.into());
    }

    /// 取走一次性提示（toast 用）。
    pub fn take_message(&mut self) -> Option<String> {
        self.message.take()
    }

    /// 日志查询串（`GET /v1/logs` 的参数；`level/category` 为 all 时不带）。
    pub fn build_log_query(&self) -> String {
        let mut parts: Vec<String> = vec!["limit=200".to_owned()];
        if self.log_level != "all" {
            parts.push(format!("level={}", self.log_level));
        }
        if self.log_category != "all" {
            parts.push(format!("category={}", self.log_category));
        }
        let since = self.log_window.since();
        if !since.is_empty() {
            parts.push(format!("since={since}"));
        }
        if !self.search.trim().is_empty() {
            let encoded: String = self
                .search
                .trim()
                .chars()
                .map(|ch| match ch {
                    'a'..='z' | 'A'..='Z' | '0'..='9' | '-' | '_' | '.' | '~' => ch,
                    _ => ' ',
                })
                .collect();
            parts.push(format!("q={}", encoded.trim().replace(' ', "%20")));
        }
        parts.join("&")
    }

    fn logs_filtered(&self) -> Vec<&LogItem> {
        self.data.logs.iter().collect()
    }

    /// 日志按 trace_id 分组（保持服务端的时间倒序）。
    fn logs_grouped(&self) -> Vec<(String, Vec<&LogItem>)> {
        let mut groups: Vec<(String, Vec<&LogItem>)> = Vec::new();
        for log in self.logs_filtered() {
            let trace = log
                .trace_id
                .clone()
                .unwrap_or_else(|| "无 trace".to_owned());
            match groups.iter_mut().find(|(key, _)| key == &trace) {
                Some((_, items)) => items.push(log),
                None => groups.push((trace, vec![log])),
            }
        }
        groups
    }

    /// 24h 错误数 / 触发器命中 / hook 成功数 / hook 失败数（近 200 条日志口径）。
    pub fn log_kpi(&self) -> (usize, u64, usize, usize) {
        let errors = self
            .data
            .logs
            .iter()
            .filter(|log| log.level == "error")
            .count();
        let hits: u64 = self.data.triggers.iter().map(|t| t.fire_count).sum();
        let hook_ok = self
            .data
            .logs
            .iter()
            .filter(|log| log.category == "hook" && log.message.contains("done"))
            .count();
        let hook_failed = self
            .data
            .logs
            .iter()
            .filter(|log| log.category == "hook" && log.level == "error")
            .count();
        (errors, hits, hook_ok, hook_failed)
    }

    /// 某任务关联派发 → 执行页 hook 状态。
    pub fn hook_state(
        &self,
        task_id: Option<&str>,
        execution_status: &str,
        task_status: Option<&str>,
    ) -> HookState {
        let Some(task_id) = task_id else {
            return HookState::None;
        };
        let Some(dispatch) = self.data.dispatch_of_task(task_id) else {
            return HookState::None;
        };
        if execution_status == "lost" || dispatch.status == "failed" {
            return HookState::Lost;
        }
        if task_status == Some("done") || dispatch.status == "done" {
            return HookState::Replied;
        }
        HookState::Waiting
    }
}

/// 执行页的 hook 状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HookState {
    None,
    Waiting,
    Replied,
    Lost,
}

impl HookState {
    fn label(self) -> &'static str {
        match self {
            HookState::None => "—",
            HookState::Waiting => "等待 hook 回调",
            HookState::Replied => "已回调",
            HookState::Lost => "回调超时",
        }
    }

    fn color(self) -> Color {
        match self {
            HookState::None => theme::text3(),
            HookState::Waiting => theme::orange(),
            HookState::Replied => theme::green(),
            HookState::Lost => theme::red(),
        }
    }
}

/// 执行页行内的小徽标（挂在 row 里用）。
pub fn execution_hook_chip(
    ui: &mut Ui<'_>,
    state: &TriggerState,
    task_id: Option<&str>,
    status: &str,
    task_status: Option<&str>,
) {
    let hook = state.hook_state(task_id, status, task_status);
    if hook == HookState::None {
        ui.text("—").text_size(10.5).text_color(theme::text3());
        return;
    }
    ui_kit::chip(
        ui,
        hook.label(),
        hook.color(),
        match hook {
            HookState::Waiting => theme::inset(),
            HookState::Replied => theme::green_bg(),
            _ => theme::red_bg(),
        },
    );
}

/// 执行详情里的 hook / 派发行。
pub fn execution_hook_rows(
    ui: &mut Ui<'_>,
    state: &TriggerState,
    task_id: Option<&str>,
    execution_id: &str,
    status: &str,
    task_status: Option<&str>,
) {
    let hook = state.hook_state(task_id, status, task_status);
    let dispatch = task_id.and_then(|task_id| state.data.dispatch_of_task(task_id));
    ui_kit::kv_row(
        ui,
        "派发",
        &dispatch
            .map(|dispatch| {
                format!(
                    "{} · {} · {}",
                    short_id(&dispatch.id),
                    dispatch.status,
                    dispatch.runner.as_deref().unwrap_or("—")
                )
            })
            .unwrap_or_else(|| "—".to_owned()),
        false,
    );
    ui_kit::kv_row(ui, "hook 状态", hook.label(), false);
    if let Some(log) = state.data.hook_log(execution_id) {
        ui_kit::kv_row(
            ui,
            "hook 回调",
            &format!(
                "{} {}",
                log.at.as_deref().map(clock).unwrap_or_default(),
                log.message
            ),
            false,
        );
    }
}

// ---------------------------------------------------------------- 消息页分诊台

/// 分诊动作条 + 二段式表单 + 计划预览（消息页详情栏内）。
pub fn triage_actions(
    ui: &mut Ui<'_>,
    state: &mut TriggerState,
    item: &InboxItem,
) -> Vec<ChainIntent> {
    let mut intents: Vec<ChainIntent> = Vec::new();
    if let Some(record) = state.data.triage_of(&item.id) {
        ui.row().w_fill().gap(8.0).items_center().children(|ui| {
            ui_kit::chip(
                ui,
                triage_label(&record.state),
                triage_color(&record.state),
                theme::inset(),
            );
            ui.text(format_args!(
                "{} · {}{}",
                record.actor,
                record.at.as_deref().map(clock).unwrap_or_default(),
                record
                    .reason
                    .as_deref()
                    .map(|reason| format!(" · {reason}"))
                    .unwrap_or_default()
            ))
            .text_size(10.5)
            .text_color(theme::text3());
        });
    }

    // 键盘 1/2/3/4 = 无效/转今日待办/已做/其他（草稿打开时忽略，避免误触）。
    if state.draft.is_none() {
        if ui.shortcut_pressed(cpui::Shortcut::new('2')) {
            intents.push(ChainIntent::Triage {
                item_id: item.id.clone(),
                choice: TriageChoice::ValidTodo {
                    title: item.title.clone(),
                    priority: triage_priority(item.priority.as_deref()),
                    due_at: None,
                    source_id: Some(item.source.clone()),
                    external_id: item.external_id.clone(),
                    url: item.url.clone(),
                    // 来源原始时间（禅道 openedDate）随分诊带下去，转出的待办据此显示/排序。
                    ext: crate::app::task_ext_from_inbox(item),
                },
            });
        }
        if ui.shortcut_pressed(cpui::Shortcut::new('1')) {
            intents.push(ChainIntent::Triage {
                item_id: item.id.clone(),
                choice: TriageChoice::Invalid {
                    reason: String::new(),
                    note: String::new(),
                },
            });
        }
        let hotkeys = [
            (
                '3',
                DraftKind::Done {
                    task_id: String::new(),
                },
            ),
            (
                '4',
                DraftKind::Other {
                    note: String::new(),
                },
            ),
        ];
        for (key, kind) in hotkeys {
            if ui.shortcut_pressed(cpui::Shortcut::new(key)) {
                state.draft = Some(TriageDraft {
                    item_id: item.id.clone(),
                    kind,
                });
            }
        }
    }

    ui.row().w_fill().gap(6.0).children(|ui| {
        if ui
            .button("无效")
            .small()
            .ghost()
            .tooltip("快捷键 1")
            .clicked()
        {
            intents.push(ChainIntent::Triage {
                item_id: item.id.clone(),
                choice: TriageChoice::Invalid {
                    reason: String::new(),
                    note: String::new(),
                },
            });
        }
        if ui
            .button("转今日")
            .small()
            .link()
            .tooltip("快捷键 2：直接生成待办（截止按数据源偏好，默认不带）")
            .clicked()
        {
            intents.push(ChainIntent::Triage {
                item_id: item.id.clone(),
                choice: TriageChoice::ValidTodo {
                    title: item.title.clone(),
                    priority: triage_priority(item.priority.as_deref()),
                    due_at: None,
                    source_id: Some(item.source.clone()),
                    external_id: item.external_id.clone(),
                    url: item.url.clone(),
                    // 来源原始时间（禅道 openedDate）随分诊带下去，转出的待办据此显示/排序。
                    ext: crate::app::task_ext_from_inbox(item),
                },
            });
        }
        if ui.button("已做").small().tooltip("快捷键 3").clicked() {
            state.draft = Some(TriageDraft {
                item_id: item.id.clone(),
                kind: DraftKind::Done {
                    task_id: String::new(),
                },
            });
        }
        if ui.button("其他").small().tooltip("快捷键 4").clicked() {
            state.draft = Some(TriageDraft {
                item_id: item.id.clone(),
                kind: DraftKind::Other {
                    note: String::new(),
                },
            });
        }
    });

    if state
        .draft
        .as_ref()
        .is_none_or(|draft| draft.item_id != item.id)
    {
        // 切换到别的消息时，草稿作废。
        state.draft = None;
    }
    let Some(draft) = state.draft.as_mut() else {
        ui.text("快捷键 1/2/3/4。无效 = 一键丢弃；转今日 = 直接落到今日列表（到期今天 18:00，不派 agent）；已做 = 关联或补记完成；其他 = 备注推迟。")
            .text_size(11.0)
            .text_color(theme::text3());
        return intents;
    };
    // 闭包里只收集结果，草稿状态在 match 结束后统一收尾（借用检查）。
    let mut chosen: Option<TriageChoice> = None;
    let mut cancel = false;

    match &mut draft.kind {
        DraftKind::Other { note } => {
            ui.text_input(note).placeholder("备注（推迟原因）").w_fill();
            ui.row().w_fill().gap(8.0).children(|ui| {
                if ui.button("记录").primary().small().clicked() {
                    chosen = Some(TriageChoice::Other { note: note.clone() });
                }
                if ui.button("取消").small().ghost().clicked() {
                    cancel = true;
                }
            });
        }
        DraftKind::Done { task_id } => {
            ui.text_input(task_id)
                .placeholder("关联已有待办 id（留空 = 只记「已做」）")
                .w_fill();
            ui.row().w_fill().gap(8.0).children(|ui| {
                if ui.button("记录").primary().small().clicked() {
                    chosen = Some(if task_id.trim().is_empty() {
                        TriageChoice::DoneOnly
                    } else {
                        TriageChoice::DoneTask {
                            task_id: task_id.trim().to_owned(),
                        }
                    });
                }
                if ui.button("取消").small().ghost().clicked() {
                    cancel = true;
                }
            });
        }
    }
    if cancel {
        state.draft = None;
    }
    if let Some(choice) = chosen {
        intents.push(ChainIntent::Triage {
            item_id: item.id.clone(),
            choice,
        });
        state.draft = None;
    }
    intents
}

/// 源里的优先级（禅道 1..4 / GitLab 无）映射到 P 级；未知返回 `None`。
pub(crate) fn triage_priority(raw: Option<&str>) -> Option<String> {
    match raw? {
        "1" => Some("P0".to_owned()),
        "2" => Some("P1".to_owned()),
        "3" => Some("P2".to_owned()),
        "4" => Some("P3".to_owned()),
        other if other.starts_with('P') => Some(other.to_owned()),
        _ => None,
    }
}

impl DraftKind {}

#[cfg(test)]
fn plan_ops(
    action: &str,
    title: &str,
    priority: &str,
    runner: &str,
    repo: &str,
    brief: &str,
) -> Vec<String> {
    let title = if title.trim().is_empty() {
        "（标题为空）"
    } else {
        title
    };
    if action == "dispatch" {
        vec![
            format!(
                "task.create  标题「{title}」{}",
                if priority.is_empty() {
                    String::new()
                } else {
                    format!("· {priority}")
                }
            ),
            format!("dispatch     runner={runner} repo={repo} brief=「{brief}」"),
        ]
    } else {
        vec![format!(
            "task.create  标题「{title}」{}",
            if priority.is_empty() {
                String::new()
            } else {
                format!("· {priority}")
            }
        )]
    }
}

fn triage_label(state: &str) -> &'static str {
    match state {
        "valid" => "有效·已转待办",
        "invalid" => "无效",
        "done" => "已做",
        _ => "其他",
    }
}

fn triage_color(state: &str) -> Color {
    match state {
        "valid" => theme::green(),
        "invalid" => theme::red(),
        "done" => theme::accent(),
        _ => theme::orange(),
    }
}

// ---------------------------------------------------------------- 日志页

/// 日志页（第 6 页）：KPI + 过滤条 + 按 trace 分组的行 + 右侧详情。
pub fn logs_page(ui: &mut Ui<'_>, state: &mut TriggerState) -> Vec<ChainIntent> {
    let mut intents: Vec<ChainIntent> = Vec::new();
    // 默认选中最新一条，右侧详情直接有内容可看。
    if state.selected_log.is_none()
        && let Some(first) = state.data.logs.first()
    {
        state.selected_log = Some(first.id.clone());
    }
    let (errors, hits, hook_ok, hook_failed) = state.log_kpi();
    let total = state.data.logs.len();
    let subtitle = format!("{total} 条日志 · 按 trace 串起每一跳");
    let mut refresh = false;

    ui.scroll().w_fill().h_fill().children(|ui| {
        ui.column()
            .w_fill()
            .px(theme::PAD_X)
            .pb(24.0)
            .gap(14.0)
            .children(|ui| {
                page_head(ui, "日志", &subtitle, |ui| {
                    if ui_kit::icon_button(ui, IconName::Refresh, "刷新日志").clicked() {
                        refresh = true;
                    }
                });
                ui.row().w_fill().gap(12.0).children(|ui| {
                    kpi_card(ui, "错误（近 200 条）", &errors.to_string(), "level=error");
                    kpi_card(ui, "触发器命中", &hits.to_string(), "累计 fire_count");
                    kpi_card(
                        ui,
                        "hook 成功",
                        &hook_ok.to_string(),
                        &format!("失败 {hook_failed} 次"),
                    );
                    kpi_card(
                        ui,
                        "dead-letter",
                        &hook_failed.to_string(),
                        "hook 失败待重试",
                    );
                });
                // 过滤条
                let mut level = state.log_level.clone();
                let mut category = state.log_category.clone();
                let mut window = state.log_window;
                let mut dirty = false;
                ui_kit::card(ui).children(|ui| {
                    ui.row()
                        .w_fill()
                        .px(14.0)
                        .py(10.0)
                        .gap(10.0)
                        .items_center()
                        .children(|ui| {
                            let levels: Vec<(String, String)> = [
                                ("all", "全部级别"),
                                ("error", "错误"),
                                ("warn", "警告"),
                                ("info", "信息"),
                                ("debug", "调试"),
                            ]
                            .iter()
                            .map(|(value, label)| ((*value).to_owned(), (*label).to_owned()))
                            .collect();
                            if ui.select(&mut level, &levels).w(120.0).changed() {
                                dirty = true;
                            }
                            let categories: Vec<(String, String)> = [
                                ("all", "全部来源"),
                                ("source", "源"),
                                ("triage", "分诊"),
                                ("trigger", "触发器"),
                                ("dispatch", "派发"),
                                ("hook", "Hook"),
                                ("system", "系统"),
                            ]
                            .iter()
                            .map(|(value, label)| ((*value).to_owned(), (*label).to_owned()))
                            .collect();
                            if ui.select(&mut category, &categories).w(120.0).changed() {
                                dirty = true;
                            }
                            let windows = [
                                (LogWindow::All, "全部时间"),
                                (LogWindow::Hour1, "近 1 小时"),
                                (LogWindow::Day1, "近 24 小时"),
                                (LogWindow::Week7, "近 7 天"),
                            ];
                            if ui.select(&mut window, &windows).w(120.0).changed() {
                                dirty = true;
                            }
                            let mut query = state.search.clone();
                            if ui
                                .text_input(&mut query)
                                .placeholder("搜索日志…")
                                .small()
                                .w_fill()
                                .submitted()
                            {
                                dirty = true;
                            }
                            if query != state.search {
                                state.search = query;
                                dirty = true;
                            }
                            if ui.button("刷新").small().clicked() {
                                refresh = true;
                            }
                        });
                });
                state.log_level = level;
                state.log_category = category;
                state.log_window = window;
                if dirty {
                    state.log_dirty = true;
                }

                // 主体：左列表 + 右详情。
                ui_kit::card(ui).children(|ui| {
                    ui.row().w_fill().h(460.0).items_start().children(|ui| {
                        ui.column().w_fill().gap(0.0).children(|ui| {
                            let groups = state.logs_grouped();
                            if groups.is_empty() {
                                ui_kit::empty_state(
                                    ui,
                                    IconName::History,
                                    "还没有日志",
                                    "触发器命中、派发与 hook 回调都会写到这里。",
                                );
                                return;
                            }
                            let mut picked: Option<String> = None;
                            for (trace, logs) in groups {
                                ui.row()
                                    .w_fill()
                                    .h(26.0)
                                    .px(14.0)
                                    .gap(8.0)
                                    .items_center()
                                    .children(|ui| {
                                        ui.icon(IconName::GitBranch)
                                            .size(12.0)
                                            .text_color(theme::text3());
                                        ui.text(short_id(&trace))
                                            .text_size(10.5)
                                            .mono()
                                            .text_color(theme::text3());
                                        ui.spacer();
                                        ui.text(format!("{} 条", logs.len()))
                                            .text_size(10.5)
                                            .text_color(theme::text3());
                                    });
                                for log in logs {
                                    let is_selected = state
                                        .selected_log
                                        .as_deref()
                                        .is_some_and(|id| id == log.id);
                                    if let Some(id) = log_row(ui, log, is_selected) {
                                        picked = Some(id);
                                    }
                                }
                            }
                            if let Some(id) = picked {
                                state.selected_log = Some(id);
                            }
                        });
                        ui.vertical_separator();
                        ui.column().w(300.0).children(|ui| {
                            ui_kit::card_head(ui, "日志详情");
                            if let Some(log) = state
                                .selected_log
                                .as_deref()
                                .and_then(|id| state.data.logs.iter().find(|log| log.id == id))
                                .cloned()
                            {
                                ui.column()
                                    .w_fill()
                                    .px(16.0)
                                    .pb(14.0)
                                    .gap(8.0)
                                    .children(|ui| {
                                        ui.text(&log.message)
                                            .text_size(12.5)
                                            .text_color(theme::text());
                                        ui.row().w_fill().gap(6.0).children(|ui| {
                                            ui_kit::chip(
                                                ui,
                                                log.level.as_str(),
                                                level_color(&log.level),
                                                theme::inset(),
                                            );
                                            ui_kit::chip(
                                                ui,
                                                log.category.as_str(),
                                                theme::purple(),
                                                theme::purple_bg(),
                                            );
                                        });
                                        ui_kit::kv_row_flush(
                                            ui,
                                            "时间",
                                            &log.at.as_deref().map(clock).unwrap_or_default(),
                                            true,
                                        );
                                        ui_kit::kv_row_flush(
                                            ui,
                                            "trace",
                                            log.trace_id.as_deref().unwrap_or("—"),
                                            false,
                                        );
                                        if let Some(trigger_id) = &log.trigger_id {
                                            ui_kit::kv_row_flush(ui, "触发器", trigger_id, false);
                                        }
                                        if let Some(execution_id) = &log.execution_id {
                                            ui_kit::kv_row_flush(ui, "执行", execution_id, false);
                                        }
                                        if let Some(batch_id) = &log.batch_id {
                                            ui_kit::kv_row_flush(ui, "批次", batch_id, false);
                                        }
                                        ui.text("payload")
                                            .text_size(11.0)
                                            .text_color(theme::text3());
                                        let payload = serde_json::to_string_pretty(&log.detail)
                                            .unwrap_or_else(|_| "{}".to_owned());
                                        ui.text(payload)
                                            .text_size(10.5)
                                            .mono()
                                            .text_color(theme::text2());
                                    });
                            } else {
                                ui.container(Style::column().w_fill().p(16.0).gap(6.0))
                                    .children(|ui| {
                                        ui.text("选中一条日志查看 payload 与上下文。")
                                            .text_size(12.0)
                                            .text_color(theme::text3());
                                        ui.text(
                                            "失败行左侧有红色竖条；同 trace 的行按组排在一起。",
                                        )
                                        .text_size(11.0)
                                        .text_color(theme::text3());
                                    });
                            }
                        });
                    });
                });
            });
    });
    if refresh || state.log_dirty {
        state.log_query = state.build_log_query();
        let query = state.log_query.clone();
        state.log_dirty = false;
        intents.push(ChainIntent::LoadLogs { query });
    }
    intents
}

/// 一行日志：错误行左侧 3px 红条；返回被点击的日志 id。
fn log_row(ui: &mut Ui<'_>, log: &LogItem, selected: bool) -> Option<String> {
    let mut picked = None;
    let (_, response) = ui
        .row()
        .w_fill()
        .h(34.0)
        .px(14.0)
        .gap(10.0)
        .items_center()
        .when(selected, |style| style.bg(theme::accent_weak()))
        .hover(|style| style.bg(theme::row_hover()))
        .children_with_response(|ui| {
            if log.level == "error" {
                ui.canvas(3.0, 20.0).paint(move |painter| {
                    painter.rect(Rect::new(0.0, 0.0, 3.0, 20.0), theme::red())
                });
            } else {
                ui.canvas(3.0, 20.0).paint(|_painter| {});
            }
            ui_kit::dot(ui, level_color(&log.level), 6.0);
            ui_kit::chip(
                ui,
                log.category.as_str(),
                theme::purple(),
                theme::purple_bg(),
            );
            ui.text(&log.message)
                .text_size(12.0)
                .text_color(theme::text())
                .truncate()
                .w_fill();
            ui.text(log.at.as_deref().map(clock).unwrap_or_default())
                .text_size(10.5)
                .text_color(theme::text3())
                .w(46.0)
                .text_align(Align::End);
        });
    if response.clicked() {
        picked = Some(log.id.clone());
    }
    picked
}

fn level_color(level: &str) -> Color {
    match level {
        "error" => theme::red(),
        "warn" => theme::orange(),
        "debug" => theme::text3(),
        _ => theme::accent(),
    }
}

// ---------------------------------------------------------------- 设置页触发器

/// 设置页「触发器」分区：列表 + 新建/编辑表单 + dry-run 预览。
pub fn triggers_section(ui: &mut Ui<'_>, state: &mut TriggerState) -> Vec<ChainIntent> {
    let mut intents: Vec<ChainIntent> = Vec::new();
    let triggers = state.data.triggers.clone();
    let dry_run_item = state.dry_run_item.clone();
    let message = state.message.clone();
    let mut create = false;
    let mut edit: Option<TriggerForm> = None;
    let mut toggle: Option<(String, bool)> = None;
    let mut delete: Option<String> = None;
    let mut dry: Option<String> = None;
    let mut save: Option<Value> = None;
    let mut cancel = false;
    let mut build_error: Option<String> = None;

    ui.row()
        .w_fill()
        .h(40.0)
        .px(16.0)
        .items_center()
        .gap(8.0)
        .children(|ui| {
            ui.text("规则命中后写日志；观察期只预览不落库。")
                .text_size(11.5)
                .text_color(theme::text3());
            ui.spacer();
            if state.form.is_none() && ui.button("新建触发器").small().clicked() {
                create = true;
            }
        });
    ui_kit::hairline(ui);
    ui.column()
        .w_fill()
        .px(16.0)
        .pb(16.0)
        .gap(10.0)
        .children(|ui| {
            if let Some(message) = &message {
                ui.text(message).text_size(11.5).text_color(theme::text2());
            }
            if let Some(form) = state.form.as_mut() {
                if trigger_form(ui, form) {
                    match form.build() {
                        Ok(body) => save = Some(body),
                        Err(error) => build_error = Some(error),
                    }
                }
                if ui.button("取消").small().ghost().clicked() {
                    cancel = true;
                }
                if let Some(error) = &build_error {
                    ui.text(format_args!("保存失败：{error}"))
                        .text_size(11.5)
                        .text_color(theme::red());
                    form.error = Some(error.clone());
                }
            } else if triggers.is_empty() {
                ui_kit::empty_state(
                    ui,
                    IconName::Zap,
                    "还没有触发器",
                    "新建「当 source/条件 → 则 转待办/派发」的规则，命中写日志。",
                );
            } else {
                for (index, trigger) in triggers.iter().enumerate() {
                    if index > 0 {
                        ui_kit::hairline(ui);
                    }
                    let mut enabled = trigger.enabled;
                    let selected_id = state.form.as_ref().and_then(|form| form.id.as_deref());
                    let _ = selected_id;
                    ui.row()
                        .w_fill()
                        .py(10.0)
                        .gap(10.0)
                        .items_start()
                        .children(|ui| {
                            ui_kit::dot(
                                ui,
                                if trigger.enabled {
                                    theme::green()
                                } else {
                                    theme::text3()
                                },
                                6.0,
                            );
                            ui.column().w_fill().gap(3.0).children(|ui| {
                                ui.row().gap(8.0).items_center().children(|ui| {
                                    ui.text(&trigger.name)
                                        .text_size(12.5)
                                        .text_color(theme::text());
                                    if trigger.dry_run {
                                        ui_kit::chip(ui, "观察期", theme::orange(), theme::inset());
                                    }
                                });
                                ui.text(format!("当 {}", trigger.when_summary()))
                                    .text_size(11.0)
                                    .text_color(theme::text2());
                                ui.text(format!(
                                    "则 {} · 命中 {} 次 · 最近 {}",
                                    trigger.then_summary(),
                                    trigger.fire_count,
                                    trigger
                                        .last_fired_at
                                        .as_deref()
                                        .map(clock)
                                        .unwrap_or_else(|| "—".to_owned())
                                ))
                                .text_size(11.0)
                                .text_color(theme::text3());
                            });
                            if ui.switch(&mut enabled, "").changed() {
                                toggle = Some((trigger.id.clone(), enabled));
                            }
                            if ui.button("试运行").small().ghost().clicked() {
                                dry = Some(trigger.id.clone());
                            }
                            if ui.button("编辑").small().ghost().clicked() {
                                edit = Some(TriggerForm::from_trigger(trigger));
                            }
                            if ui.button("删除").small().ghost().clicked() {
                                delete = Some(trigger.id.clone());
                            }
                        });
                }
            }
        });

    // dry-run 预览
    let preview = state.preview.clone();
    if let Some(preview) = &preview {
        ui_kit::hairline(ui);
        ui.column()
            .w_fill()
            .px(16.0)
            .pb(14.0)
            .gap(6.0)
            .children(|ui| {
                ui.row().w_fill().items_center().gap(8.0).children(|ui| {
                    ui_kit::section_label(ui, "试运行（不落库）");
                    ui.spacer();
                    if ui.button("关闭").small().ghost().clicked() {
                        state.preview = None;
                    }
                });
                ui.text(format!(
                    "触发器 {} · 命中 {} 条",
                    short_id(&preview.trigger_id),
                    preview.matched
                ))
                .text_size(11.0)
                .text_color(theme::text2());
                if let Some(error) = &preview.error {
                    ui.text(error).text_size(11.5).text_color(theme::red());
                }
                if preview.ops.is_empty() && preview.error.is_none() {
                    ui.text("没有命中条目（可在消息页保留一条未分诊消息作为试运行输入）。")
                        .text_size(11.0)
                        .text_color(theme::text3());
                }
                for op in &preview.ops {
                    ui.text(describe_op(op))
                        .text_size(11.0)
                        .text_color(theme::text2());
                }
            });
    }

    if create {
        state.form = Some(TriggerForm::new());
    }
    if let Some(form) = edit {
        state.form = Some(form);
    }
    if cancel {
        state.form = None;
    }
    if let Some((id, enabled)) = toggle {
        intents.push(ChainIntent::ToggleTrigger { id, enabled });
    }
    if let Some(id) = delete {
        intents.push(ChainIntent::DeleteTrigger(id));
    }
    if let Some(id) = dry {
        let ids: Vec<String> = dry_run_item.into_iter().collect();
        intents.push(ChainIntent::DryRun { id, item_ids: ids });
    }
    if let Some(body) = save {
        let id = state.form.as_ref().and_then(|form| form.id.clone());
        state.form = None;
        intents.push(ChainIntent::SaveTrigger { id, body });
    }
    intents
}

/// 三步表单：当 / 则 / 安全。返回是否点了「保存」。
fn trigger_form(ui: &mut Ui<'_>, form: &mut TriggerForm) -> bool {
    let mut save = false;
    ui.text(if form.id.is_some() {
        "编辑触发器"
    } else {
        "新建触发器"
    })
    .text_size(13.0)
    .font_semibold()
    .text_color(theme::text());
    ui.text_input(&mut form.name)
        .placeholder("名称，如「禅道 P0 自动派发」")
        .w_fill();

    ui_kit::section_label(ui, "① 当");
    let mut sources = form.source.clone();
    let source_options: Vec<(String, String)> = [
        ("all", "全部源"),
        ("zentao", "禅道"),
        ("wps", "WPS"),
        ("pif", "PIF"),
    ]
    .iter()
    .map(|(value, label)| ((*value).to_owned(), (*label).to_owned()))
    .collect();
    ui.select(&mut sources, &source_options).w(160.0);
    form.source = sources;
    ui.text_input(&mut form.keyword)
        .placeholder("标题关键词（可选，contains）")
        .w_fill();
    ui.row().w_fill().gap(6.0).children(|ui| {
        if ui.button("+ 条件").small().ghost().clicked() {
            form.conditions.push(Condition {
                field: "priority".to_owned(),
                op: "eq".to_owned(),
                value: String::new(),
            });
        }
    });
    let mut remove: Option<usize> = None;
    for (index, condition) in form.conditions.iter_mut().enumerate() {
        ui.row().w_fill().gap(6.0).items_center().children(|ui| {
            let fields = ["priority", "status", "kind", "source_id"];
            let field_options: Vec<(String, String)> = fields
                .iter()
                .map(|value| ((*value).to_owned(), (*value).to_owned()))
                .collect();
            ui.select(&mut condition.field, &field_options).w(110.0);
            let ops = ["eq", "contains", "like", "ne"];
            let op_options: Vec<(String, String)> = ops
                .iter()
                .map(|value| ((*value).to_owned(), (*value).to_owned()))
                .collect();
            ui.select(&mut condition.op, &op_options).w(96.0);
            ui.text_input(&mut condition.value)
                .placeholder("值")
                .w_fill();
            if ui.button("移除").small().ghost().clicked() {
                remove = Some(index);
            }
        });
    }
    if let Some(index) = remove {
        form.conditions.remove(index);
    }

    ui_kit::section_label(ui, "② 则");
    let mut action = form.action.clone();
    let action_options: Vec<(String, String)> =
        [("dispatch", "派发 agent"), ("create_todo", "转待办")]
            .iter()
            .map(|(value, label)| ((*value).to_owned(), (*label).to_owned()))
            .collect();
    ui.select(&mut action, &action_options).w(160.0);
    form.action = action;
    ui.text_input(&mut form.title)
        .placeholder("任务标题模板，可用 {{item.title}}")
        .w_fill();
    let mut priority = form.priority.clone();
    let priority_options: Vec<(String, String)> = ["", "P0", "P1", "P2", "P3"]
        .iter()
        .map(|value| {
            (
                (*value).to_owned(),
                if value.is_empty() {
                    "无优先级"
                } else {
                    value
                }
                .to_owned(),
            )
        })
        .collect();
    ui.select(&mut priority, &priority_options).w(140.0);
    form.priority = priority;
    if form.action == "dispatch" {
        ui.row().w_fill().gap(6.0).children(|ui| {
            ui.text_input(&mut form.runner)
                .placeholder("runner")
                .w(100.0);
            ui.text_input(&mut form.repo).placeholder("repo").w(140.0);
        });
        ui.text_input(&mut form.brief)
            .placeholder("brief 模板，可用 {{item.title}}")
            .w_fill();
        ui.checkbox(&mut form.auto_complete, "任务完成时自动置 done");
    }

    ui_kit::section_label(ui, "③ 安全");
    ui.row().w_fill().gap(10.0).items_center().children(|ui| {
        ui.text("冷却（秒）")
            .text_size(11.5)
            .text_color(theme::text2());
        ui.text_input(&mut form.cooldown_s)
            .placeholder("600")
            .w(90.0);
        ui.text("每批上限")
            .text_size(11.5)
            .text_color(theme::text2());
        ui.text_input(&mut form.max_per_batch)
            .placeholder("5")
            .w(70.0);
        ui.checkbox(&mut form.dry_run, "观察期（dry-run，只写日志）");
    });
    if let Some(error) = &form.error {
        ui.text(error).text_size(11.5).text_color(theme::red());
    }
    if ui.button("保存").primary().small().clicked() {
        save = true;
    }
    save
}

fn describe_op(op: &Value) -> String {
    match op["op"].as_str().unwrap_or("?") {
        "task.create" => format!(
            "task.create  标题「{}」{}",
            op["title"].as_str().unwrap_or("—"),
            op["priority"]
                .as_str()
                .map(|priority| format!(" · {priority}"))
                .unwrap_or_default()
        ),
        "dispatch" => format!(
            "dispatch     runner={} repo={} brief={}",
            op["body"]["runner"].as_str().unwrap_or("—"),
            op["body"]["repo"].as_str().unwrap_or("—"),
            op["body"]["brief"].as_str().unwrap_or("—")
        ),
        other => other.to_owned(),
    }
}

// ---------------------------------------------------------------- 辅助

/// 供 `app.rs` 在消息页挑「试运行输入」：第一条未分诊消息。
pub fn first_untriaged(items: &[InboxItem]) -> Option<String> {
    items
        .iter()
        .find(|item| item.status == "new")
        .map(|item| item.id.clone())
}

/// 日志过滤条的可选类别（测试用）。
pub fn log_categories() -> Vec<&'static str> {
    vec!["source", "triage", "trigger", "dispatch", "hook", "system"]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn form() -> TriggerForm {
        TriggerForm::new()
    }

    #[test]
    fn trigger_form_builds_when_and_then() {
        let mut form = form();
        form.name = "禅道 P0".to_owned();
        form.source = "zentao".to_owned();
        form.keyword = "缺陷".to_owned();
        form.conditions.push(Condition {
            field: "priority".to_owned(),
            op: "eq".to_owned(),
            value: "P0".to_owned(),
        });
        let body = form.build().expect("build");
        assert_eq!(body["name"], json!("禅道 P0"));
        assert_eq!(body["when"]["source"], json!("zentao"));
        assert_eq!(body["when"]["conditions"].as_array().unwrap().len(), 2);
        assert_eq!(body["then"]["action"], json!("dispatch"));
        assert_eq!(body["then"]["plan_template"]["runner"], json!("dsh"));
        assert_eq!(body["cooldown_s"], json!(600));
        assert_eq!(body["max_per_batch"], json!(5));
        assert_eq!(body["dry_run"], json!(false));
    }

    #[test]
    fn trigger_form_rejects_bad_input() {
        let mut form = form();
        assert!(form.build().unwrap_err().contains("名称"));
        form.name = "x".to_owned();
        form.cooldown_s = "abc".to_owned();
        assert!(form.build().unwrap_err().contains("冷却"));
        form.cooldown_s = "600".to_owned();
        form.max_per_batch = "0".to_owned();
        assert!(form.build().unwrap_err().contains("每批上限"));
        form.max_per_batch = "5".to_owned();
        form.action = "create_todo".to_owned();
        let body = form.build().expect("build");
        assert!(body["then"]["plan_template"].get("runner").is_none());
    }

    #[test]
    fn trigger_form_round_trips_from_item() {
        let trigger = TriggerItem {
            id: "t1".to_owned(),
            name: "周报".to_owned(),
            enabled: true,
            dry_run: true,
            when: json!({"source": "wps", "conditions": [{"field": "title", "op": "contains", "value": "周报"}]}),
            then: json!({"action": "create_todo", "plan_template": {"title": "{{item.title}}", "priority": "P2"}}),
            cooldown_s: 120,
            max_per_batch: 3,
            last_fired_at: None,
            fire_count: 0,
            ok_count: 0,
        };
        let form = TriggerForm::from_trigger(&trigger);
        assert_eq!(form.id.as_deref(), Some("t1"));
        assert_eq!(form.source, "wps");
        assert_eq!(form.keyword, "周报");
        assert_eq!(form.action, "create_todo");
        assert_eq!(form.priority, "P2");
        assert_eq!(form.cooldown_s, "120");
        assert!(form.dry_run);
        let body = form.build().expect("build");
        assert_eq!(body["when"]["conditions"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn log_query_skips_all_and_encodes_search() {
        let mut state = TriggerState::default();
        assert_eq!(state.build_log_query(), "limit=200");
        state.log_level = "error".to_owned();
        state.log_category = "hook".to_owned();
        state.search = "timeout now".to_owned();
        let query = state.build_log_query();
        assert!(query.contains("level=error"));
        assert!(query.contains("category=hook"));
        assert!(query.contains("q=timeout%20now"));
        state.log_window = LogWindow::Hour1;
        assert!(state.build_log_query().contains("since="));
    }

    #[test]
    fn hook_state_follows_dispatch_and_execution() {
        let mut state = TriggerState::default();
        let dispatch = DispatchItem {
            id: "d1".to_owned(),
            task_id: Some("t1".to_owned()),
            trigger_id: None,
            status: "pending".to_owned(),
            runner: Some("dsh".to_owned()),
            repo: None,
            brief: None,
            auto_complete_task: true,
            created_at: None,
        };
        state.data.dispatches.push(dispatch);
        assert_eq!(
            state.hook_state(Some("t1"), "running", None),
            HookState::Waiting
        );
        assert_eq!(state.hook_state(Some("t1"), "lost", None), HookState::Lost);
        assert_eq!(
            state.hook_state(Some("t9"), "running", None),
            HookState::None
        );
        assert_eq!(
            state.hook_state(Some("t1"), "running", Some("done")),
            HookState::Replied
        );
        state.data.dispatches[0].status = "done".to_owned();
        assert_eq!(
            state.hook_state(Some("t1"), "running", Some("todo")),
            HookState::Replied
        );
    }

    #[test]
    fn triage_lookup_uses_latest_record() {
        let mut state = TriggerState::default();
        let base = crate::client::TriageRecord {
            id: "r1".to_owned(),
            item_id: "i1".to_owned(),
            state: "other".to_owned(),
            reason: None,
            note: None,
            actor: "user".to_owned(),
            task_id: None,
            dispatch_id: None,
            at: None,
        };
        state.data.triage.push(base.clone());
        let mut second = base.clone();
        second.id = "r2".to_owned();
        second.state = "invalid".to_owned();
        state.data.triage.push(second);
        assert_eq!(state.data.triage_of("i1").unwrap().id, "r2");
        assert_eq!(state.data.triage_of("nope"), None);
    }

    #[test]
    fn first_untriaged_picks_new_item() {
        let items = vec![
            InboxItem {
                id: "a".to_owned(),
                source: "zentao".to_owned(),
                kind: "bug".to_owned(),
                external_id: None,
                priority: None,
                title: "a".to_owned(),
                summary: None,
                status: "triaged".to_owned(),
                received_at: None,
                url: None,
                ext: serde_json::json!({}),
                triaged: false,
                triage_id: None,
                triage_state: None,
                triage_task_id: None,
                triage_dispatch_id: None,
                triage_reason: None,
                triage_note: None,
                triage_actor: None,
                triage_at: None,
            },
            InboxItem {
                id: "b".to_owned(),
                source: "zentao".to_owned(),
                kind: "bug".to_owned(),
                external_id: None,
                priority: None,
                title: "b".to_owned(),
                summary: None,
                status: "new".to_owned(),
                received_at: None,
                url: None,
                ext: serde_json::json!({}),
                triaged: false,
                triage_id: None,
                triage_state: None,
                triage_task_id: None,
                triage_dispatch_id: None,
                triage_reason: None,
                triage_note: None,
                triage_actor: None,
                triage_at: None,
            },
        ];
        assert_eq!(first_untriaged(&items).as_deref(), Some("b"));
        assert_eq!(log_categories().len(), 6);
    }

    #[test]
    fn plan_preview_matches_plan_shapes() {
        let todo = plan_ops("create_todo", "写周报", "P2", "dsh", "repo", "brief");
        assert_eq!(todo.len(), 1);
        assert!(todo[0].starts_with("task.create"));
        assert!(todo[0].contains("P2"));
        let dispatch = plan_ops("dispatch", "修 bug", "", "dsh", "qs-todo", "处理");
        assert_eq!(dispatch.len(), 2);
        assert!(dispatch[1].contains("runner=dsh"));
    }
}

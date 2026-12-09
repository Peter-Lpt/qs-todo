//! 悬浮窗：布局随高度自适应（不再有固定三档），可自由拖拽尺寸。
//!
//! 悬浮卡的交互基线：`resizable(true)` + `decorations(false)` + 原生边缘拖拽 + 尺寸记忆。
//! 约束（ADR-0006 / CPUI 0.1.4）：
//! - 无内部导航、无下拉弹层（窗口会裁切）；写操作只有「完成 / 捕获 / 推迟 / 分诊」；
//!   打开主程序、关闭悬浮窗、打开原文都是按钮动作。
//! - CPU 渲染：只做「状态变化才动」的过渡（hover 背景、页签胶囊滑动）；不做时间驱动的
//!   心跳重绘——悬浮窗是透明无边框窗，任何一次心跳都是整窗重排重绘，实测就是周期性闪烁。
//! - macOS 上无边框窗口只要 `Options::resizable(true)` 就能用系统原生边缘拖拽改大小
//!   （CPUI `app/view.rs` 的 `RESIZES_BY_EDGES` 在 macOS 为 false，注释「macOS does it
//!   itself」），所以这里不自己实现拖拽热区，只设 `min_size` / `max_size`。
//! - 布局只按高度分两档：< 84 单行紧凑条；否则卡片（header 拖拽区 + 页签 + 可滚动任务
//!   列表，底部够高时显示捕获输入）。
//! - 数据范围（全部/工作/个人）由设置页决定，`GuiApp` 已按范围过滤 `tasks`；这里只负责
//!   展示范围标签与按 tasks 本地算计数（服务端 stats 是过滤前的，不能直接用）。

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use cpui::{Color, Font, IconName, Motion, Options, Rect, Sizing, Style, Ui, Window};

use crate::client::{InboxItem, TaskItem};
use crate::settings::FloatScope;
use crate::{theme, ui_kit};

/// 悬浮窗句柄（`Window::named` 同一名字恒等）。
pub fn window() -> Window {
    Window::named("qs-float")
}

/// 首次打开 / 未记录尺寸时的默认外尺寸（沿用原「面板」尺寸）。
pub const DEFAULT_SIZE: (f32, f32) = (360.0, 420.0);
/// 最小外尺寸（与 `settings` 的 clamp 一致）。
pub const MIN_SIZE: (f32, f32) = (200.0, 48.0);
/// 最大外尺寸（拖拽上限，与 `settings` 的 clamp 一致）。
pub const MAX_SIZE: (f32, f32) = (900.0, 700.0);
/// 高度低于该值用单行紧凑布局。
pub const COMPACT_HEIGHT: f32 = 84.0;
/// 卡片布局下显示页签的最低高度。
const TABS_MIN_HEIGHT: f32 = 132.0;
/// 卡片布局下显示底部捕获输入的最低高度。
const CAPTURE_MIN_HEIGHT: f32 = 180.0;
/// 尺寸稳定多久后才落盘（拖动结束约 300ms 写一次，不逐帧写盘）。
pub const SIZE_SETTLE: Duration = Duration::from_millis(300);
/// 页签条高度（自绘 canvas）。
const TAB_H: f32 = 26.0;

const GREEN: u32 = 0x1f9d61;
const RED: u32 = 0xe5484d;
/// 紧凑条状态点的「无异常」灰色。
const GRAY: u32 = 0x9ca3af;

/// 布局档位：只由窗口高度决定（宽度靠截断适配，不换档）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Layout {
    /// 单行紧凑条（高度 < 84）。
    Compact,
    /// 卡片：header + 页签 + 可滚动任务列表。
    Card,
}

/// 按当前外尺寸选择布局。
pub fn layout_for(size: (f32, f32)) -> Layout {
    if size.1 < COMPACT_HEIGHT {
        Layout::Compact
    } else {
        Layout::Card
    }
}

/// 卡片里的两个页签：今天待办 / 待分诊消息。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FloatTab {
    #[default]
    Tasks,
    Triage,
}

/// 悬浮窗本地状态（不落盘；尺寸由设置页 `gui.json` 记住）。
#[derive(Default)]
pub struct FloatState {
    pub draft: String,
    /// 当前页签（点击切换，不落盘）。
    pub tab: FloatTab,
    /// 尺寸落盘节流状态（纯内存）。
    sized: SizeSettle,
}

#[derive(Default)]
struct SizeSettle {
    last: Option<(f32, f32)>,
    since: Option<Instant>,
}

impl FloatState {
    /// 记录当前窗口尺寸：稳定 `SIZE_SETTLE` 后、且与已存值差超过 1px 时返回待落盘尺寸。
    ///
    /// 拖动过程中尺寸每帧变化 → `since` 反复重置 → 不写盘；松手静置 300ms 后落盘一次。
    pub fn observe_size(
        &mut self,
        size: (f32, f32),
        saved: Option<(f32, f32)>,
    ) -> Option<(f32, f32)> {
        if self.sized.last != Some(size) {
            self.sized.last = Some(size);
            self.sized.since = Some(Instant::now());
            return None;
        }
        if self.sized.since.get_or_insert_with(Instant::now).elapsed() < SIZE_SETTLE {
            return None;
        }
        if let Some(saved) = saved
            && !size_differs(size, saved)
        {
            return None;
        }
        self.sized.since = Some(Instant::now());
        Some(size)
    }

    /// 尺寸刚变、还在等稳定：调用方据此补一帧（`SIZE_SETTLE` 之后）让落盘有机会发生，
    /// 免得依赖后台线程的心跳唤醒。
    pub fn size_settling(&self) -> bool {
        self.sized
            .since
            .is_some_and(|since| since.elapsed() < SIZE_SETTLE)
    }
}

/// 两个尺寸是否差超过 1px（浮点抖动/缩放取整不算变化）。
pub fn size_differs(a: (f32, f32), b: (f32, f32)) -> bool {
    (a.0 - b.0).abs() > 1.0 || (a.1 - b.1).abs() > 1.0
}

/// 一帧的只读数据（由 `GuiApp` 从快照投影）。
pub struct FloatData<'a> {
    /// 已按 `scope` 过滤过的今日待办。
    pub tasks: &'a [TaskItem],
    /// 快照时间（ISO）；用于超期天数。
    pub as_of: &'a str,
    /// 视图里的总条数（未按 scope 过滤，用于「还有 N 条」）。
    pub total: usize,
    /// 未分诊消息（悬浮窗里可直接「转成今日待办」）。
    pub inbox: &'a [InboxItem],
    /// 数据范围（设置项，决定 header 的范围 chip 与紧凑条标签）。
    pub scope: FloatScope,
    /// 来源 id → 图标名覆盖（`settings.source_icons`，设置页可改）。
    pub source_icons: &'a BTreeMap<String, String>,
    pub error: Option<&'a str>,
}

/// 悬浮窗动作：只描述意图，由 `GuiApp` 映射成命令（不直连 HTTP）。
#[derive(Debug, Clone, PartialEq)]
pub enum FloatAction {
    Complete(String),
    Reopen(String),
    /// 推迟到明天（task.update due_at）。
    Postpone(String),
    /// 快速捕获新任务。
    Capture(String),
    /// 分诊：直接把消息转成今日待办（task.add 到期今天 + triage=valid）。
    TriageToday {
        item_id: String,
        title: String,
    },
    /// 分诊：判无效（reason=not_mine）。
    TriageInvalid(String),
    /// 打开/置顶主窗（只读动作）。
    OpenMain,
    /// 关闭悬浮窗：GUI 层关窗并把 `float_enabled` 写回 false。
    Hide,
    /// 用系统浏览器打开原文链接（`GuiApp` 侧 `open_url`）。
    OpenUrl(String),
}

/// `Options`：无边框 + 透明 + 置顶 + 不抢焦点 + 原生可拖拽改大小。
pub fn options() -> Options {
    Options::new("qs-todo · 今日")
        .size(DEFAULT_SIZE.0, DEFAULT_SIZE.1)
        .min_size(MIN_SIZE.0, MIN_SIZE.1)
        .max_size(MAX_SIZE.0, MAX_SIZE.1)
        .resizable(true)
        .decorations(false)
        .transparent(true)
        .always_on_top(true)
        .focused(false)
        .skip_taskbar(true)
}

/// clamp 到 `MIN_SIZE..=MAX_SIZE`；非有限值回落最小尺寸。
fn clamp_size(size: (f32, f32)) -> (f32, f32) {
    fn dim(value: f32, min: f32, max: f32) -> f32 {
        if value.is_finite() {
            value.clamp(min, max)
        } else {
            min
        }
    }
    (
        dim(size.0, MIN_SIZE.0, MAX_SIZE.0),
        dim(size.1, MIN_SIZE.1, MAX_SIZE.1),
    )
}

/// 按主窗位置把悬浮窗放到右下角（无 monitors/work_area API，按主窗几何估算）。
pub fn options_near(
    main_position: Option<(f32, f32)>,
    main_size: (f32, f32),
    size: (f32, f32),
) -> Options {
    let (w, h) = clamp_size(size);
    let options = options().size(w, h);
    match main_position {
        Some((x, y)) => {
            let fx = (x + main_size.0 - w - 28.0).max(12.0);
            let fy = (y + main_size.1 - h - 40.0).max(12.0);
            options.position(fx, fy)
        }
        None => options,
    }
}

/// 画一帧悬浮窗并返回意图（不直接发网络请求）；尺寸由用户拖拽/系统决定，这里只读。
pub fn ui(ui: &mut Ui<'_>, state: &mut FloatState, data: &FloatData<'_>) -> Option<FloatAction> {
    let layout = layout_for(ui.window_size());
    let mut action: Option<FloatAction> = None;
    ui.column().w_fill().h_fill().p(4).children(|ui| {
        ui.column()
            .w_fill()
            .h_fill()
            .rounded_lg()
            .bg(theme::float_bg())
            .shadow_lg()
            .children(|ui| match layout {
                Layout::Compact => {
                    if let Some(next) = compact(ui, data) {
                        action = Some(next);
                    }
                }
                Layout::Card => {
                    if let Some(next) = card(ui, state, data) {
                        action = Some(next);
                    }
                }
            });
    });
    action
}

// ---------- 颜色 ----------

/// 数据范围的主色：全部=中性、工作=accent、个人=purple。
fn scope_colors(scope: FloatScope) -> (Color, Color) {
    match scope {
        FloatScope::All => (theme::text2(), theme::inset()),
        FloatScope::Work => (theme::accent(), theme::accent_weak()),
        FloatScope::Personal => (theme::purple(), theme::purple_bg()),
    }
}

/// 优先级徽标的颜色（与主窗 `priority_color` 同一口径）。
fn priority_color(level: &str) -> Color {
    match level {
        "P0" | "P1" => theme::red(),
        "P2" => theme::orange(),
        "P3" => theme::yellow(),
        _ => theme::text3(),
    }
}

/// 行内执行中的圆点（绿色）。
///
/// 曾经是随时间起伏的 2fps 呼吸点：透明无边框窗每次心跳都要整窗重排重绘，用户看到的是
/// 周期性闪烁，所以按「状态变化才动」去掉时间项，只留颜色语义。
fn running_dot(ui: &mut Ui<'_>, size: f32) {
    let color = theme::green();
    ui.canvas(size, size).paint(|p| {
        p.rounded(
            Rect::new(1.0, 1.0, size - 2.0, size - 2.0),
            (size - 2.0) * 0.5,
            color,
        );
    });
}

// ---------- 卡片布局 ----------

/// 卡片布局：header（拖拽区 + 右上两个按钮）、页签、可滚动列表、够高时捕获输入。
fn card(ui: &mut Ui<'_>, state: &mut FloatState, data: &FloatData<'_>) -> Option<FloatAction> {
    let mut action = header(ui, data);
    accent_strip(ui, data.scope);
    let (_, height) = ui.window_size();
    if height >= TABS_MIN_HEIGHT {
        tabs(ui, state, data);
    }
    let tab = state.tab;
    ui.scroll()
        .w_fill()
        .h_fill()
        .px(7.0)
        .py(2.0)
        .children(|ui| {
            ui.column().w_fill().gap(6.0).children(|ui| match tab {
                FloatTab::Tasks => task_list(ui, data, &mut action),
                FloatTab::Triage => triage_list(ui, data, &mut action),
            });
        });
    if tab == FloatTab::Tasks
        && height >= CAPTURE_MIN_HEIGHT
        && let Some(next) = capture_bar(ui, state)
    {
        action = Some(next);
    }
    action
}

/// header：拖拽区 + 范围 chip + 超期/运行中提示 + 右上两个按钮。
fn header(ui: &mut Ui<'_>, data: &FloatData<'_>) -> Option<FloatAction> {
    let mut action = None;
    let (tint, tint_bg) = scope_colors(data.scope);
    // 200px 宽也能放下：窄窗只留日期 + 范围 + 两个按钮，标题与计数让位。
    let wide = ui.window_size().0 >= 300.0;
    let counts = header_counts(data);
    ui.row()
        .w_fill()
        .h(34.0)
        .px(10.0)
        .items_center()
        .gap(6.0)
        .drag_window()
        .children(|ui| {
            ui.icon(IconName::FloatingWindow)
                .size(13.0)
                .text_color(tint);
            if wide {
                ui.text("今日").font_semibold().truncate();
            }
            ui.text(short_date(data.as_of))
                .muted()
                .text_sm()
                .truncate()
                .layout_priority(0.0);
            ui_kit::chip(ui, data.scope.label(), tint, tint_bg);
            if wide && let Some((text, color)) = counts {
                ui.text(text)
                    .text_size(10.5)
                    .text_color(color)
                    .truncate()
                    .layout_priority(1.0);
            }
            if data.error.is_some() {
                ui.text("离线")
                    .text_color(theme::red())
                    .text_sm()
                    .truncate();
            }
            ui.spacer();
            if ui_kit::icon_button(ui, IconName::ExternalLink, "打开主窗").clicked() {
                action = Some(FloatAction::OpenMain);
            }
            if ui_kit::icon_button(ui, IconName::Close, "关闭悬浮窗").clicked() {
                action = Some(FloatAction::Hide);
            }
        });
    action
}

/// header 里的一句话状态（`超期 2 · 跑 1`），颜色按最严重项取；两项都 0 返回 None。
///
/// 合并成一段文本而不是两个 chip：窄窗里两个独立 chip 会被压成两行/省略号。
pub fn header_counts(data: &FloatData<'_>) -> Option<(String, Color)> {
    let overdue = overdue_count(data.tasks, data.as_of);
    let running = running_count(data.tasks);
    let mut parts: Vec<String> = Vec::new();
    if overdue > 0 {
        parts.push(format!("超期 {}", capped(overdue)));
    }
    if running > 0 {
        parts.push(format!("跑 {}", capped(running)));
    }
    if parts.is_empty() {
        return None;
    }
    let color = if overdue > 0 {
        theme::red()
    } else {
        theme::green()
    };
    Some((parts.join(" · "), color))
}

/// header 下的 2px 强调细条：左侧一段范围色 + 其余发丝线，给窗口一个颜色锚点。
fn accent_strip(ui: &mut Ui<'_>, scope: FloatScope) {
    let tint = scope_colors(scope).0;
    let line = theme::line();
    ui.canvas(Sizing::FILL, 2.0).paint(|p| {
        let (w, _) = p.size();
        let accent = w.min(34.0);
        p.rounded(Rect::new(0.0, 0.0, accent, 2.0), 1.0, tint);
        p.rect(Rect::new(accent, 0.5, (w - accent).max(0.0), 1.0), line);
    });
}

/// 页签条：`[N 待办] [待分诊 M]`，选中胶囊用 `ui.animate` 从左侧滑到右侧。
///
/// 这里用一块自绘 canvas 而不是 cpui 的 `segmented`：只有自绘才能让选中胶囊的
/// *位置* 插值（segmented 只做透明度渐变，没有「滑过去」的过渡）。命中按鼠标 x
/// 落在左/右半区判断；拿不到指针时（键盘/触摸）退化为切换。
fn tabs(ui: &mut Ui<'_>, state: &mut FloatState, data: &FloatData<'_>) {
    let todo = todo_count(data.tasks);
    let pending = data.inbox.len();
    let target = match state.tab {
        FloatTab::Tasks => 0.0,
        FloatTab::Triage => 1.0,
    };
    let slide = ui.animate_with("float-tab-slide", target, Motion::new(0.18).ease_in_out());
    let left = format!("{} 待办", capped(todo));
    let right = format!("待分诊 {}", capped(pending));
    let response = ui.row().w_fill().px(6.0).pt(2.0).pb(4.0).children(|ui| {
        ui.container(
            Style::row()
                .w_fill()
                .max_w(360.0)
                .px(2.0)
                .py(2.0)
                .rounded(6.0)
                .bg(theme::float_header()),
        )
        .children(|ui| {
            ui.canvas(Sizing::FILL, TAB_H).paint(|p| {
                let (w, h) = p.size();
                let half = (w * 0.5).max(1.0);
                let pad = 3.0;
                let strong = theme::text();
                let idle = if p.response().hovered() {
                    theme::text2()
                } else {
                    theme::text3()
                };
                // 选中胶囊：位置从左侧半区滑到右侧半区。
                let pill_w = (half - pad * 2.0).max(0.0);
                p.rounded(
                    Rect::new(pad + half * slide, pad, pill_w, (h - pad * 2.0).max(0.0)),
                    7.0,
                    theme::accent_weak(),
                );
                let font = Font::ui(11.0);
                let left_w = p.measure(font, &left);
                let right_w = p.measure(font, &right);
                let y = (h - 11.0) * 0.5;
                // 字重/颜色只在滑动结束后切：途中换字重会让文字宽度跳变（抖动）。
                let settled = !(0.001..=0.999).contains(&slide);
                let left_on = settled && slide < 0.5;
                let right_on = settled && slide >= 0.5;
                p.text(
                    if left_on { font.bold() } else { font },
                    ((half - left_w) * 0.5, y),
                    &left,
                    if left_on { strong } else { idle },
                );
                p.text(
                    if right_on { font.bold() } else { font },
                    (half + (half - right_w) * 0.5, y),
                    &right,
                    if right_on { strong } else { idle },
                );
            })
        })
    });
    if response.clicked() {
        let rect = response.rect();
        // 首帧没有上一帧的布局，按左/右各半算会退化，这时直接切到另一个页签。
        let next = match ui.pointer() {
            Some((x, y))
                if rect.w > 1.0
                    && (rect.x..rect.x + rect.w).contains(&x)
                    && (rect.y..rect.y + rect.h).contains(&y) =>
            {
                if x < rect.x + rect.w * 0.5 {
                    FloatTab::Tasks
                } else {
                    FloatTab::Triage
                }
            }
            _ => match state.tab {
                FloatTab::Tasks => FloatTab::Triage,
                FloatTab::Triage => FloatTab::Tasks,
            },
        };
        state.tab = next;
    }
}

/// 待办页签：按到期排序的任务行 + 「还有 N 条」。
fn task_list(ui: &mut Ui<'_>, data: &FloatData<'_>, action: &mut Option<FloatAction>) {
    let ordered = ordered(data.tasks, data.as_of);
    if ordered.is_empty() {
        empty_state(
            ui,
            IconName::SquareCheck,
            "今天没有待办",
            "在底部记一笔，或去主窗安排",
        );
        return;
    }
    let narrow = ui.window_size().0 < 300.0;
    for item in &ordered {
        if let Some(next) = task_row(ui, item, data, narrow) {
            *action = Some(next);
        }
    }
    let remaining = data.total.saturating_sub(ordered.len());
    // total 是过滤前的总数：只有「全部」范围下它才等于本列表的总量。
    if data.scope == FloatScope::All && remaining > 0 {
        ui.row().w_fill().px(2.0).py(4.0).children(|ui| {
            ui.text(format_args!("还有 {remaining} 条"))
                .muted()
                .text_sm()
                .truncate();
        });
    }
}

/// 一行任务：两行结构（标题行 + 来源/标签行），左侧状态条 + hover 背景过渡。
fn task_row(
    ui: &mut Ui<'_>,
    item: &TaskItem,
    data: &FloatData<'_>,
    narrow: bool,
) -> Option<FloatAction> {
    let late = is_late(item, data.as_of);
    let done = item.status == "done";
    let mut action = None;
    // 左侧状态条：逾期红 > 执行中绿 > 已完成淡绿 > 普通发丝线。
    let bar = if late {
        theme::red()
    } else if item.executing {
        theme::green()
    } else if done {
        theme::green().alpha(0.4)
    } else {
        theme::line()
    };
    ui.container(
        Style::row()
            .w_fill()
            .rounded(6.0)
            .bg(theme::float_card())
            .border(1.0, theme::line())
            .py(5.0)
            .pl(1.0),
    )
    // 背景过渡由容器内部的 animate 完成（0.12s 级别，不闪）。
    .hover(|style| style.bg(theme::float_row_hover()))
    .children(|ui| {
        ui.container(Style::row().w(3.0).h_fill().rounded(2.0).bg(bar));
        ui.column()
            .w_fill()
            .pl(6.0)
            .pr(7.0)
            .gap(2.0)
            .children(|ui| {
                ui.row().w_fill().gap(5.0).items_center().children(|ui| {
                    // 勾选用 rich_text 的链接自绘：原生 checkbox 固定用主题 accent，
                    // 染不成「完成绿」。
                    let toggled = ui
                        .rich_text(|t| {
                            if done {
                                t.link("✓", ()).text_color(theme::green());
                            } else {
                                t.link("○", ()).text_color(theme::text3());
                            }
                        })
                        .clicked_key()
                        .is_some();
                    if toggled {
                        action = Some(if done {
                            FloatAction::Reopen(item.id.clone())
                        } else {
                            FloatAction::Complete(item.id.clone())
                        });
                    }
                    if done {
                        ui.rich_text::<()>(|t| {
                            t.text(&item.title).line_through().muted();
                        })
                        .truncate()
                        .w_fill();
                    } else {
                        ui.text(&item.title).w_fill().truncate().text_sm();
                    }
                    if item.executing {
                        running_dot(ui, 8.0);
                        ui.text("运行中").text_size(10.5).text_color(theme::green());
                    } else if late {
                        ui.text(late_text(item, data.as_of))
                            .text_color(theme::red())
                            .text_sm();
                    } else if let Some(due) = due_time(item) {
                        ui.text(due).muted().text_sm();
                    } else if done {
                        ui.text("已完成").muted().text_sm();
                    }
                    if let Some(url) = &item.url
                        && ui_kit::icon_button(ui, IconName::ExternalLink, "打开原文").clicked()
                    {
                        action = Some(FloatAction::OpenUrl(url.clone()));
                    }
                    if !done
                        && !narrow
                        && ui
                            .button("")
                            .icon(IconName::Clock)
                            .icon_only()
                            .small()
                            .ghost()
                            .tooltip("推迟到明天")
                            .clicked()
                    {
                        action = Some(FloatAction::Postpone(item.id.clone()));
                    }
                });
                if has_meta(item) {
                    meta_row(ui, item, data, narrow);
                }
            });
    });
    action
}

/// 任务行第二行：来源图标、`#编号` 徽标、优先级、标签 chips。
fn meta_row(ui: &mut Ui<'_>, item: &TaskItem, data: &FloatData<'_>, narrow: bool) {
    let source = item.source_id.as_deref().unwrap_or_default();
    let (icon, tint) = source_badge(data, source);
    // 窄窗只放 1 个 tag、常规 2 个、宽窗 3 个，避免挤占标题。
    let max_tags = if narrow {
        1
    } else if ui.window_size().0 >= 420.0 {
        3
    } else {
        2
    };
    ui.row().w_fill().gap(4.0).items_center().children(|ui| {
        if !source.trim().is_empty() {
            // 图标 12（与待分诊行同号）、chip 高 18：包一层 18 高的行，让中线与 chip 对齐。
            ui.container(Style::row().h(18.0).items_center())
                .children(|ui| {
                    ui.icon(icon).size(12.0).text_color(tint);
                });
        }
        if let Some(badge) = external_badge(item.external_id.as_deref()) {
            let (fg, bg) = if source.trim().is_empty() {
                (theme::text2(), theme::inset())
            } else {
                (tint, ui_kit::source_tint_bg(source))
            };
            ui_kit::chip(ui, &badge, fg, bg);
        }
        if let Some(level) = priority_label(item.priority.as_deref()) {
            let color = priority_color(level);
            ui_kit::chip(ui, level, color, color.alpha(0.12));
        }
        for tag in row_tags(&item.tags).into_iter().take(max_tags) {
            ui_kit::tag_chip(ui, &tag);
        }
    });
}

/// 待分诊页签：一行「来源图标 #编号 标题 [原文] [转今日] [×]」。
fn triage_list(ui: &mut Ui<'_>, data: &FloatData<'_>, action: &mut Option<FloatAction>) {
    if data.inbox.is_empty() {
        empty_state(
            ui,
            IconName::Inbox,
            "没有待分诊消息",
            "来源触发后会自动汇总到这里",
        );
        return;
    }
    for item in data.inbox {
        let (icon, tint) = source_badge(data, &item.source);
        ui.container(
            Style::row()
                .w_fill()
                .rounded(6.0)
                .bg(theme::float_card())
                .border(1.0, theme::line())
                .px(7.0)
                .py(5.0)
                .gap(6.0)
                .items_center(),
        )
        .hover(|style| style.bg(theme::float_row_hover()))
        .children(|ui| {
            ui.icon(icon).size(12.0).text_color(tint);
            if let Some(badge) = external_badge(item.external_id.as_deref()) {
                ui_kit::chip(ui, &badge, tint, ui_kit::source_tint_bg(&item.source));
            }
            ui.text(&item.title).text_sm().truncate().w_fill();
            if let Some(url) = &item.url
                && ui_kit::icon_button(ui, IconName::ExternalLink, "打开原文").clicked()
            {
                *action = Some(FloatAction::OpenUrl(url.clone()));
            }
            if ui.button("转今日").small().primary().clicked() {
                *action = Some(FloatAction::TriageToday {
                    item_id: item.id.clone(),
                    title: item.title.clone(),
                });
            }
            if ui_kit::icon_button(ui, IconName::Close, "判为无效").clicked() {
                *action = Some(FloatAction::TriageInvalid(item.id.clone()));
            }
        });
    }
}

/// 小号空态（比 `ui_kit::empty_state` 矮，悬浮窗里不把列表顶出可视区）。
fn empty_state(ui: &mut Ui<'_>, icon: IconName, title: &str, hint: &str) {
    ui.container(Style::column().w_fill().py(18.0).gap(5.0).items_center())
        .children(|ui| {
            ui.icon(icon).size(20.0).text_color(theme::text3());
            ui.text(title).text_sm().text_color(theme::text2());
            ui.text(hint)
                .text_size(10.5)
                .text_color(theme::text3())
                .truncate();
        });
}

/// 底部快速捕获（够高才显示）。
fn capture_bar(ui: &mut Ui<'_>, state: &mut FloatState) -> Option<FloatAction> {
    let mut action = None;
    ui.row()
        .w_fill()
        .px(8.0)
        .pt(2.0)
        .pb(7.0)
        .gap(6.0)
        .items_center()
        .children(|ui| {
            let submitted = ui
                .text_input(&mut state.draft)
                .placeholder("记一笔…")
                .w_fill()
                .submitted();
            if submitted && !state.draft.trim().is_empty() {
                action = Some(FloatAction::Capture(state.draft.trim().to_owned()));
                state.draft.clear();
            }
        });
    action
}

/// 紧凑条（高度 < 84）：严格单行，永不换行/顶出窗口。
///
/// 元素顺序：`[状态点][日期][范围][超期 N][M 待办][跑 K][spacer][打开主窗][×]`；
/// 所有文本都是 `.truncate()` 的单行文本，计数段带 `layout_priority` 保护，
/// 真的挤不下时先压日期（缩成省略号）。
fn compact(ui: &mut Ui<'_>, data: &FloatData<'_>) -> Option<FloatAction> {
    let labels = compact_labels(data);
    let (tint, _) = scope_colors(data.scope);
    let dot = Color::hex(compact_dot_color(data));
    let mut action = None;
    // 宽度不够时整段整段地省，而不是让每段都缩成「…」：200px 只留日期 + 一个问题计数。
    let width = ui.window_size().0;
    let mid = width >= 260.0;
    let wide = width >= 320.0;
    ui.row()
        .w_fill()
        .h_fill()
        .px(8.0)
        .items_center()
        .gap(4.0)
        .text_size(11.0)
        .drag_window()
        .children(|ui| {
            ui.canvas(8.0, 8.0).paint(|p| {
                p.rounded(Rect::new(1.0, 1.0, 6.0, 6.0), 3.0, dot);
            });
            ui.text(&labels.date)
                .font_semibold()
                .truncate()
                .layout_priority(0.0);
            if mid && let Some(scope) = labels.scope {
                ui.text(scope)
                    .text_size(10.5)
                    .text_color(tint)
                    .truncate()
                    .layout_priority(1.0);
            }
            if let Some(overdue) = &labels.overdue {
                ui.text(overdue)
                    .text_color(theme::red())
                    .truncate()
                    .layout_priority(1.0);
            }
            if mid && let Some(todo) = &labels.todo {
                ui.text(todo).muted().truncate().layout_priority(1.0);
            }
            if wide && let Some(running) = &labels.running {
                ui.text(running)
                    .text_color(theme::green())
                    .truncate()
                    .layout_priority(1.0);
            }
            if let Some(hint) = labels.hint {
                ui.text(hint).muted().truncate();
            }
            ui.spacer();
            if ui_kit::icon_button(ui, IconName::ExternalLink, "打开主窗").clicked() {
                action = Some(FloatAction::OpenMain);
            }
            if ui_kit::icon_button(ui, IconName::Close, "关闭悬浮窗").clicked() {
                action = Some(FloatAction::Hide);
            }
        });
    action
}

// ---------- 纯函数（可单测） ----------

/// 超期：due_at 早于 as_of 的当天（字符串日期比较，UTC ISO 前缀即可）。
pub fn is_late(item: &TaskItem, as_of: &str) -> bool {
    if item.status == "done" {
        return false;
    }
    let Some(due) = &item.due_at else {
        return false;
    };
    if due.len() < 10 || as_of.len() < 10 {
        return false;
    }
    due[..10] < as_of[..10]
}

/// 「超期 2d」的 d 数（同日为 0 天则显示「超期 今天」）。
pub fn late_text(item: &TaskItem, as_of: &str) -> String {
    let (Some(due), true) = (&item.due_at, as_of.len() >= 10) else {
        return "超期".to_owned();
    };
    let days = days_between(&due[..10], &as_of[..10]);
    if days > 0 {
        format!("超期 {days}d")
    } else {
        "超期".to_owned()
    }
}

fn due_time(item: &TaskItem) -> Option<String> {
    let due = item.due_at.as_ref()?;
    let time = due.get(11..16)?;
    Some(time.to_owned())
}

/// 未完成的待办数（本地算：`tasks` 已按 scope 过滤，服务端 stats 不能直接用）。
pub fn todo_count(tasks: &[TaskItem]) -> usize {
    tasks
        .iter()
        .filter(|item| item.status != "done" && item.status != "cancelled")
        .count()
}

/// 超期数（本地算，口径同 `is_late`）。
pub fn overdue_count(tasks: &[TaskItem], as_of: &str) -> usize {
    tasks.iter().filter(|item| is_late(item, as_of)).count()
}

/// 运行中的任务数（executing 标记）。
pub fn running_count(tasks: &[TaskItem]) -> usize {
    tasks.iter().filter(|item| item.executing).count()
}

/// 卡片列表的展示顺序：超期在前，再按截止升序，无截止垫底（稳定排序）。
fn ordered<'a>(tasks: &'a [TaskItem], as_of: &str) -> Vec<&'a TaskItem> {
    let mut rows: Vec<&TaskItem> = tasks.iter().collect();
    rows.sort_by(|a, b| {
        let late_a = is_late(a, as_of);
        let late_b = is_late(b, as_of);
        late_b
            .cmp(&late_a)
            .then_with(|| match (&a.due_at, &b.due_at) {
                (Some(x), Some(y)) => x.cmp(y),
                (Some(_), None) => std::cmp::Ordering::Less,
                (None, Some(_)) => std::cmp::Ordering::Greater,
                (None, None) => std::cmp::Ordering::Equal,
            })
    });
    rows
}

/// 行内展示的标签：去空白、去重、每个最多 10 字（超长加省略号），最多 3 个。
pub fn row_tags(tags: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for tag in tags {
        let tag = clip(tag.trim(), 10);
        if tag.is_empty() || out.contains(&tag) {
            continue;
        }
        out.push(tag);
        if out.len() == 3 {
            break;
        }
    }
    out
}

/// `#编号` 徽标（禅道 bugID / GitLab iid）：去掉重复的 `#`、超长截断，空编号返回 None。
pub fn external_badge(external_id: Option<&str>) -> Option<String> {
    let raw = external_id?.trim();
    let raw = raw.strip_prefix('#').unwrap_or(raw).trim();
    if raw.is_empty() {
        return None;
    }
    Some(format!("#{}", clip(raw, 14)))
}

/// 优先级徽标文案：任务里存 `P0..P3`，也容忍来源原生的 `1..4`（禅道）。其它值不显示。
pub fn priority_label(priority: Option<&str>) -> Option<&'static str> {
    let raw = priority?.trim();
    match raw.to_ascii_uppercase().as_str() {
        "P0" | "0" | "1" => Some("P0"),
        "P1" | "2" => Some("P1"),
        "P2" | "3" => Some("P2"),
        "P3" | "4" => Some("P3"),
        _ => None,
    }
}

/// 第二行（来源/编号/优先级/标签）是否有内容。
pub fn has_meta(item: &TaskItem) -> bool {
    item.source_id
        .as_deref()
        .is_some_and(|source| !source.trim().is_empty())
        || external_badge(item.external_id.as_deref()).is_some()
        || priority_label(item.priority.as_deref()).is_some()
        || !row_tags(&item.tags).is_empty()
}

/// 来源图标 + 品牌色；设置里可按来源 id（或来源类别）覆盖图标。
fn source_badge(data: &FloatData<'_>, source_id: &str) -> (IconName, Color) {
    let override_name = data
        .source_icons
        .get(source_id)
        .or_else(|| data.source_icons.get(ui_kit::source_kind_of(source_id)))
        .map(String::as_str);
    (
        ui_kit::source_icon(source_id, override_name),
        ui_kit::source_tint(source_id),
    )
}

/// 单行短文案截断：超过 `max` 个字符加省略号（按字符数，不量字体宽度）。
fn clip(text: &str, max: usize) -> String {
    let mut out: String = text.chars().take(max).collect();
    if text.chars().count() > max {
        out.push('…');
    }
    out
}

/// 紧凑条各段文案（纯函数产物；每段保证单行、短标签）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompactLabels {
    /// 日期，如 `12/9`。
    pub date: String,
    /// 数据范围（仅非「全部」时显示，如 `工作`）。
    pub scope: Option<&'static str>,
    /// `超期 2`；0 不显示。
    pub overdue: Option<String>,
    /// `6 待办`；0 不显示。
    pub todo: Option<String>,
    /// `跑 1`；0 不显示。
    pub running: Option<String>,
    /// 三项计数都为 0 时的占位提示。
    pub hint: Option<&'static str>,
}

impl CompactLabels {
    /// 实际会画出的全部文案（顺序同布局），用于断言单行/长度。
    pub fn texts(&self) -> Vec<&str> {
        let mut texts = vec![self.date.as_str()];
        texts.extend(self.scope);
        texts.extend(self.overdue.as_deref());
        texts.extend(self.todo.as_deref());
        texts.extend(self.running.as_deref());
        texts.extend(self.hint);
        texts
    }
}

/// 紧凑条文案：日期 + 范围 + 非零计数（超期/待办/运行中），全部短标签。
pub fn compact_labels(data: &FloatData<'_>) -> CompactLabels {
    let overdue = overdue_count(data.tasks, data.as_of);
    let todo = todo_count(data.tasks);
    let running = running_count(data.tasks);
    let any = overdue > 0 || todo > 0 || running > 0;
    CompactLabels {
        date: short_date(data.as_of),
        scope: (data.scope != FloatScope::All).then(|| data.scope.label()),
        overdue: (overdue > 0).then(|| format!("超期 {}", capped(overdue))),
        todo: (todo > 0).then(|| format!("{} 待办", capped(todo))),
        running: (running > 0).then(|| format!("跑 {}", capped(running))),
        hint: (!any).then_some("今日空"),
    }
}

/// 紧凑条状态点：有超期红 / 有运行中绿 / 否则灰。
pub fn compact_dot_color(data: &FloatData<'_>) -> u32 {
    if overdue_count(data.tasks, data.as_of) > 0 {
        RED
    } else if running_count(data.tasks) > 0 {
        GREEN
    } else {
        GRAY
    }
}

/// 计数显示上限 99：窄条放不下三位数，超出统一显示 99，避免挤掉其他段。
fn capped(count: usize) -> usize {
    count.min(99)
}

/// `2026-12-08T...` → `12/8`。
pub fn short_date(as_of: &str) -> String {
    if as_of.len() >= 10 && &as_of[4..5] == "-" {
        let month = &as_of[5..7];
        let day = as_of[8..10].trim_start_matches('0');
        return format!("{}/{}", month.trim_start_matches('0'), day);
    }
    "今日".to_owned()
}

/// 星期标签（`周一`…`周日`），不可解析时返回空串。
pub fn weekday_label(as_of: &str) -> &'static str {
    const WEEK: [&str; 7] = ["周一", "周二", "周三", "周四", "周五", "周六", "周日"];
    civil_days(as_of)
        .map(|days| WEEK[((days + 3).rem_euclid(7)) as usize])
        .unwrap_or("")
}

/// 两个 `YYYY-MM-DD` 之间的天数（第二个减第一个，按 UTC 日历）。
pub fn days_between(from: &str, to: &str) -> i64 {
    match (civil_days(from), civil_days(to)) {
        (Some(a), Some(b)) => (b - a).max(0),
        _ => 0,
    }
}

/// `YYYY-MM-DD` → 自 1970-01-01 起的天数（Howard Hinnant 的 days_from_civil）。
fn civil_days(date: &str) -> Option<i64> {
    let year: i64 = date.get(0..4)?.parse().ok()?;
    let month: i64 = date.get(5..7)?.parse().ok()?;
    let day: i64 = date.get(8..10)?.parse().ok()?;
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    Some(era * 146_097 + doe - 719_468)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn task(title: &str, status: &str, due: Option<&str>, executing: bool) -> TaskItem {
        TaskItem {
            id: format!("id-{title}"),
            title: title.to_owned(),
            status: status.to_owned(),
            priority: None,
            due_at: due.map(str::to_owned),
            executing,
            group_id: None,
            tags: Vec::new(),
            source_id: None,
            external_id: None,
            url: None,
            description: None,
            sort: None,
        }
    }

    fn icons() -> BTreeMap<String, String> {
        BTreeMap::new()
    }

    #[test]
    fn late_only_for_open_tasks_before_today() {
        let as_of = "2026-12-08T10:00:00.000Z";
        assert!(is_late(
            &task("a", "todo", Some("2026-12-06T09:00:00Z"), false),
            as_of
        ));
        assert!(!is_late(
            &task("b", "todo", Some("2026-12-08T18:00:00Z"), false),
            as_of
        ));
        assert!(!is_late(
            &task("c", "done", Some("2026-12-01T09:00:00Z"), false),
            as_of
        ));
        assert_eq!(
            late_text(
                &task("a", "todo", Some("2026-12-06T09:00:00Z"), false),
                as_of
            ),
            "超期 2d"
        );
    }

    #[test]
    fn days_between_handles_month_and_year() {
        assert_eq!(days_between("2026-12-06", "2026-12-08"), 2);
        assert_eq!(days_between("2026-11-30", "2026-12-02"), 2);
        assert_eq!(days_between("2025-12-31", "2026-01-01"), 1);
        assert_eq!(days_between("2026-12-08", "2026-12-06"), 0);
    }

    #[test]
    fn short_date_and_weekday_labels() {
        assert_eq!(short_date("2026-12-08T10:00:00Z"), "12/8");
        assert_eq!(weekday_label("2026-12-08T10:00:00Z"), "周二");
        assert_eq!(weekday_label("2026-12-07"), "周一");
        assert_eq!(weekday_label("not-a-date"), "");
    }

    fn float_data<'a>(tasks: &'a [TaskItem], as_of: &'a str) -> FloatData<'a> {
        FloatData {
            tasks,
            as_of,
            total: tasks.len(),
            inbox: &[],
            scope: FloatScope::All,
            source_icons: Box::leak(Box::new(icons())),
            error: None,
        }
    }

    #[test]
    fn compact_labels_are_short_and_single_line() {
        let tasks = [
            task("a", "todo", Some("2026-12-06T09:00:00Z"), false),
            task("b", "todo", Some("2026-12-07T09:00:00Z"), false),
            task("c", "todo", None, true),
            task("d", "todo", None, false),
            task("e", "todo", None, false),
        ];
        let data = float_data(&tasks, "2026-12-09T09:00:00Z");
        let labels = compact_labels(&data);

        assert_eq!(labels.date, "12/9");
        assert_eq!(labels.scope, None);
        assert_eq!(labels.overdue.as_deref(), Some("超期 2"));
        assert_eq!(labels.todo.as_deref(), Some("5 待办"));
        assert_eq!(labels.running.as_deref(), Some("跑 1"));
        assert_eq!(labels.hint, None);
        for text in labels.texts() {
            assert!(!text.contains('\n'), "标签含换行: {text}");
            assert!(!text.contains('\r'), "标签含回车: {text}");
            assert!(text.chars().count() <= 8, "标签过长: {text}");
        }
    }

    #[test]
    fn compact_labels_hide_zero_counts_and_show_hint() {
        let tasks = [task("done", "done", None, false)];
        let data = float_data(&tasks, "2026-12-09T09:00:00Z");
        let labels = compact_labels(&data);

        assert_eq!(labels.overdue, None);
        assert_eq!(labels.todo, None);
        assert_eq!(labels.running, None);
        assert_eq!(labels.hint, Some("今日空"));
        assert_eq!(labels.texts(), vec!["12/9", "今日空"]);
    }

    #[test]
    fn compact_labels_show_scope_and_cap_large_counts() {
        let tasks: Vec<TaskItem> = (0..120)
            .map(|i| {
                task(
                    &format!("late{i}"),
                    "todo",
                    Some("2026-12-01T09:00:00Z"),
                    false,
                )
            })
            .chain((0..130).map(|i| task(&format!("open{i}"), "todo", None, true)))
            .collect();
        let mut data = float_data(&tasks, "2026-12-09T09:00:00Z");
        data.scope = FloatScope::Work;
        let labels = compact_labels(&data);

        assert_eq!(labels.scope, Some("工作"));
        assert_eq!(labels.overdue.as_deref(), Some("超期 99"));
        assert_eq!(labels.todo.as_deref(), Some("99 待办"));
        assert_eq!(labels.running.as_deref(), Some("跑 99"));
        assert_eq!(
            labels.texts(),
            vec!["12/9", "工作", "超期 99", "99 待办", "跑 99"]
        );
    }

    #[test]
    fn compact_dot_color_tracks_worst_state() {
        let late = [task("a", "todo", Some("2026-12-01T09:00:00Z"), false)];
        let running = [task("a", "todo", None, true)];
        let idle = [task("b", "todo", None, false)];

        assert_eq!(
            compact_dot_color(&float_data(&idle, "2026-12-09T09:00:00Z")),
            GRAY
        );
        assert_eq!(
            compact_dot_color(&float_data(&late, "2026-12-09T09:00:00Z")),
            RED
        );
        assert_eq!(
            compact_dot_color(&float_data(&running, "2026-12-09T09:00:00Z")),
            GREEN
        );
    }

    #[test]
    fn counts_ignore_done_and_cancelled() {
        let tasks = [
            task("a", "todo", None, false),
            task("b", "done", None, false),
            task("c", "cancelled", None, true),
            task("d", "todo", Some("2026-12-01T09:00:00Z"), false),
        ];
        assert_eq!(todo_count(&tasks), 2);
        assert_eq!(overdue_count(&tasks, "2026-12-09T09:00:00Z"), 1);
        assert_eq!(running_count(&tasks), 1);
    }

    #[test]
    fn row_tags_normalize_and_cap() {
        let tags = vec![
            "  UI  ".to_owned(),
            String::new(),
            "   ".to_owned(),
            "UI".to_owned(),
            "后端".to_owned(),
            "很长的标签名字超过十个字符了".to_owned(),
            "第四个".to_owned(),
        ];
        assert_eq!(
            row_tags(&tags),
            vec![
                "UI".to_owned(),
                "后端".to_owned(),
                "很长的标签名字超过十…".to_owned()
            ]
        );
        assert!(row_tags(&[]).is_empty());
    }

    #[test]
    fn external_badge_clips_and_strips_hash() {
        assert_eq!(external_badge(Some("12345")).as_deref(), Some("#12345"));
        assert_eq!(external_badge(Some(" #12345 ")).as_deref(), Some("#12345"));
        assert_eq!(external_badge(Some("   ")), None);
        assert_eq!(external_badge(None), None);
        let long = "a".repeat(30);
        assert_eq!(
            external_badge(Some(&long)).as_deref(),
            Some(format!("#{}…", "a".repeat(14)).as_str())
        );
    }

    #[test]
    fn priority_label_normalizes_sources() {
        assert_eq!(priority_label(Some("P0")), Some("P0"));
        assert_eq!(priority_label(Some(" p2 ")), Some("P2"));
        assert_eq!(priority_label(Some("1")), Some("P0"));
        assert_eq!(priority_label(Some("4")), Some("P3"));
        assert_eq!(priority_label(Some("P9")), None);
        assert_eq!(priority_label(Some("")), None);
        assert_eq!(priority_label(None), None);
    }

    #[test]
    fn meta_visibility_follows_source_and_tags() {
        let mut item = task("a", "todo", None, false);
        assert!(!has_meta(&item));
        item.source_id = Some("zentao:main".to_owned());
        assert!(has_meta(&item));
        let mut item = task("b", "todo", None, false);
        item.external_id = Some("#42".to_owned());
        assert!(has_meta(&item));
        let mut item = task("c", "todo", None, false);
        item.tags = vec!["ui".to_owned()];
        assert!(has_meta(&item));
        let mut item = task("d", "todo", None, false);
        item.priority = Some("P1".to_owned());
        assert!(has_meta(&item));
        let mut item = task("e", "todo", None, false);
        item.source_id = Some("  ".to_owned());
        item.tags = vec!["   ".to_owned()];
        assert!(!has_meta(&item));
    }

    #[test]
    fn source_badge_uses_settings_override() {
        let item = task("a", "todo", None, false);
        let tasks = [item];
        let mut overrides = BTreeMap::new();
        overrides.insert("zentao:main".to_owned(), "Cloud".to_owned());
        overrides.insert("gitlab".to_owned(), "Table".to_owned());
        let data = FloatData {
            tasks: &tasks,
            as_of: "",
            total: 0,
            inbox: &[],
            scope: FloatScope::All,
            source_icons: &overrides,
            error: None,
        };
        // 精确 id 覆盖优先，其次来源类别覆盖，最后内置映射。
        assert_eq!(source_badge(&data, "zentao:main").0, IconName::Cloud);
        assert_eq!(source_badge(&data, "gitlab:web").0, IconName::Table);
        assert_eq!(source_badge(&data, "zentao:other").0, IconName::Bug);
        assert_eq!(source_badge(&data, "pif:aws").0, IconName::Cloud);
    }

    #[test]
    fn header_counts_combine_overdue_and_running() {
        let late = [task("a", "todo", Some("2026-12-01T09:00:00Z"), false)];
        let both = [
            task("a", "todo", Some("2026-12-01T09:00:00Z"), true),
            task("b", "todo", None, false),
        ];
        let running = [task("a", "todo", None, true)];
        let idle = [task("b", "todo", None, false)];
        let as_of = "2026-12-09T09:00:00Z";

        assert_eq!(
            header_counts(&float_data(&late, as_of)).map(|(text, _)| text),
            Some("超期 1".to_owned())
        );
        assert_eq!(
            header_counts(&float_data(&both, as_of)).map(|(text, _)| text),
            Some("超期 1 · 跑 1".to_owned())
        );
        let (_, color) = header_counts(&float_data(&running, as_of)).expect("跑 1");
        assert_eq!(color, theme::green());
        assert_eq!(header_counts(&float_data(&idle, as_of)), None);
    }

    #[test]
    fn layout_switches_at_compact_height() {
        assert_eq!(layout_for(MIN_SIZE), Layout::Compact);
        assert_eq!(layout_for((360.0, 83.9)), Layout::Compact);
        assert_eq!(layout_for((360.0, COMPACT_HEIGHT)), Layout::Card);
        assert_eq!(layout_for(DEFAULT_SIZE), Layout::Card);
    }

    #[test]
    fn clamp_size_enforces_bounds() {
        assert_eq!(clamp_size((10.0, 10.0)), MIN_SIZE);
        assert_eq!(clamp_size((5000.0, 5000.0)), MAX_SIZE);
        assert_eq!(clamp_size((400.0, 300.0)), (400.0, 300.0));
        assert_eq!(clamp_size((f32::NAN, f32::INFINITY)), MIN_SIZE);
    }

    #[test]
    fn options_are_resizable_and_undecorated() {
        let options = options();
        assert!(options.resizable);
        assert_eq!(options.size, DEFAULT_SIZE);
        assert_eq!(options.min_size, Some(MIN_SIZE));
        assert_eq!(options.max_size, Some(MAX_SIZE));
        assert!(!options.decorations);
        assert!(options.transparent);
        assert!(options.always_on_top);
        assert!(!options.focused);
        assert!(options.skip_taskbar);
    }

    #[test]
    fn options_near_places_at_bottom_right_and_clamps() {
        let options = options_near(Some((100.0, 80.0)), (1120.0, 760.0), DEFAULT_SIZE);
        assert_eq!(options.size, DEFAULT_SIZE);
        assert_eq!(
            options.position,
            Some((
                100.0 + 1120.0 - DEFAULT_SIZE.0 - 28.0,
                80.0 + 760.0 - DEFAULT_SIZE.1 - 40.0
            ))
        );
        // 主窗太小时位置不越出左上角安全边距。
        let clamped = options_near(Some((0.0, 0.0)), (100.0, 100.0), DEFAULT_SIZE);
        assert_eq!(clamped.position, Some((12.0, 12.0)));
        // 记错的尺寸也会 clamp 后再开窗。
        let resized = options_near(None, (0.0, 0.0), (10.0, 5000.0));
        assert_eq!(resized.size, (MIN_SIZE.0, MAX_SIZE.1));
    }

    #[test]
    fn size_differs_uses_one_pixel_tolerance() {
        assert!(!size_differs((360.0, 420.0), (360.5, 419.5)));
        assert!(size_differs((360.0, 420.0), (362.0, 420.0)));
        assert!(size_differs((360.0, 420.0), (360.0, 423.0)));
    }

    #[test]
    fn observe_size_settles_then_persists_once() {
        let mut state = FloatState::default();
        let saved = Some((360.0, 420.0));
        assert_eq!(state.observe_size((400.0, 300.0), saved), None, "刚变化");
        assert_eq!(state.observe_size((400.0, 300.0), saved), None, "未稳定");
        std::thread::sleep(SIZE_SETTLE + Duration::from_millis(40));
        assert_eq!(
            state.observe_size((400.0, 300.0), saved),
            Some((400.0, 300.0)),
            "稳定后落盘一次"
        );
        assert_eq!(
            state.observe_size((400.0, 300.0), Some((400.0, 300.0))),
            None,
            "已存同值不重复写"
        );
    }
}

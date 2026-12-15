//! 悬浮窗：布局随高度自适应（不再有固定三档），可自由拖拽尺寸。
//!
//! 悬浮卡的交互基线：`resizable(true)` + `decorations(false)` + 原生边缘拖拽 + 尺寸记忆。
//! 约束（ADR-0006 / CPUI 0.1.4）：
//! - 无内部导航、无下拉弹层（窗口会裁切）；写操作只有「完成 / 捕获 / 分诊」；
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

use cpui::{
    Color, CursorIcon, Font, IconName, Key, Options, Rect, Response, Sizing, Style, Ui, Window,
};

use crate::app::source_created_at;
use crate::client::{InboxItem, TaskItem};
use crate::settings::{FloatScope, SortMode};
use crate::{theme, ui_kit};

/// 悬浮窗句柄（`Window::named` 同一名字恒等）。
pub fn window() -> Window {
    Window::named("qs-float")
}

/// 首次打开 / 未记录尺寸时的默认外尺寸（高度按内容收紧，避免底部一大片空白）。
pub const DEFAULT_SIZE: (f32, f32) = (360.0, 340.0);
/// 最小外尺寸（与 `settings` 的 clamp 一致）。
pub const MIN_SIZE: (f32, f32) = (200.0, 48.0);
/// 最大外尺寸（拖拽上限，与 `settings` 的 clamp 一致）。
pub const MAX_SIZE: (f32, f32) = (900.0, 700.0);
/// 高度低于该值用单行紧凑布局。
pub const COMPACT_HEIGHT: f32 = 84.0;
/// 尺寸稳定多久后才落盘（拖动结束约 300ms 写一次，不逐帧写盘）。
pub const SIZE_SETTLE: Duration = Duration::from_millis(300);
const GREEN: u32 = 0x1f9d61;
const RED: u32 = 0xe5484d;
/// 紧凑条状态点的「无异常」灰色。
const GRAY: u32 = 0x9ca3af;
/// 列表行高（px）：单行、透明底，只有 hover 时才铺一层圆角浅底。
const ROW_HEIGHT: f32 = 28.0;
/// 行 hover 底 / 行圆角（与 28px 行高配套，不出现卡片式描边或阴影）。
const ROW_RADIUS: f32 = 8.0;
/// 行内左右留白与控件间距：待办 / 最近解决 / 待分诊三处共用，缩进才对得齐。
const ROW_PL: f32 = 6.0;
const ROW_PR: f32 = 4.0;
const ROW_GAP: f32 = 6.0;
/// 左侧状态条与勾选/图标热区的固定宽度（占位也要留，行首才不会左右跳）。
const LEAD_BAR: f32 = 3.5;
const LEAD_ICON: f32 = 18.0;
/// 行尾操作槽里图标按钮的间距（按钮本身是 26×26 的正方形）。
const ACTION_GAP: f32 = 2.0;
/// 行内标题字号；截断判断与绘制共用。
const TITLE_SIZE: f32 = 12.5;
/// 行内元信息字号（来源编号、优先级、行尾说明）。
const META_SIZE: f32 = 10.5;
/// 组间空白：没有整行组头后，靠间距区分分类块。
const GROUP_GAP: f32 = 6.0;
/// 组首标记：9.5px 标签，最多占 64px，长分类名截断。
const GROUP_LABEL_SIZE: f32 = 9.5;
const GROUP_LABEL_MAX_W: f32 = 64.0;
/// 元信息各段之间的间距（来源图标 / 编号 / 优先级）。
const META_GAP: f32 = 4.0;
/// 标题截断判断容差：测宽向上取整与布局取整的误差，超过可用宽度这么多才算截断。
const TRUNCATE_SLACK: f32 = 0.5;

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

/// header 的宽度断点结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HeaderFit {
    /// 显示「今日」标题（以及「离线」提示）。
    pub title: bool,
    /// 显示「待分诊」开关。
    pub triage: bool,
    /// 显示「超期 N · 跑 N」计数。
    pub counts: bool,
}

/// 按窗口宽度算 header 放得下哪些段（纯函数，单测断点用）。
///
/// 日期已从 header 去掉，腾出的宽度给小屏留余量：240 起显示「今日」，280 起加待分诊开关，
/// 350 起加「超期/跑」计数（最宽文案也放得下，默认 360 宽能看到）。
pub fn header_fit(width: f32) -> HeaderFit {
    HeaderFit {
        title: width >= 240.0,
        triage: width >= 280.0,
        counts: width >= 350.0,
    }
}

/// 悬浮窗本地状态（不落盘；尺寸由设置页 `gui.json` 记住）。
#[derive(Default)]
pub struct FloatState {
    pub draft: String,
    /// 「记一笔」输入是否展开：默认收起，header 上只留一个 + 图标（用户要求不占列表空间）。
    pub capture_open: bool,
    /// 行内改标题：`(任务 id, 草稿)`；三击标题进入，Enter 提交、Esc 取消。
    pub editing: Option<(String, String)>,
    /// header 右侧「待分诊」开关：只切换列表内容，不影响数据范围（全部/工作/个人）。
    pub triage_only: bool,
    /// 最近一次「双击复制标题」的时刻：脚注用它显示 1.4s 的小提示，代替整块 toast。
    pub copied_at: Option<Instant>,
    /// 尺寸落盘节流状态（纯内存）。
    sized: SizeSettle,
}

#[derive(Default)]
struct SizeSettle {
    last: Option<(f32, f32)>,
    since: Option<Instant>,
}

impl FloatState {
    /// 刚复制过标题（脚注小提示的显示窗口；比系统 toast 轻，不遮列表）。
    pub fn copied_recent(&self) -> bool {
        self.copied_at
            .is_some_and(|at| at.elapsed() < Duration::from_millis(1400))
    }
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
    /// 最近解决（最多 3 条）：底部一列，点一下撤回。
    pub done: &'a [TaskItem],
    /// 数据范围（设置项，决定 header 的范围 chip 与紧凑条标签）。
    pub scope: FloatScope,
    /// 列表排序（跟今日页同一个设置：手动 / 创建↓ / 创建↑）。
    pub sort: SortMode,
    /// 来源 id → 图标名覆盖（`settings.source_icons`，设置页可改）。
    pub source_icons: &'a BTreeMap<String, String>,
    pub error: Option<&'a str>,
}

/// 悬浮窗动作：只描述意图，由 `GuiApp` 映射成命令（不直连 HTTP）。
#[derive(Debug, Clone, PartialEq)]
pub enum FloatAction {
    Complete(String),
    Reopen(String),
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
    /// 复制标题（双击标题）。
    CopyTitle(String),
    /// 行内改标题（三击标题后回车）。
    Rename {
        id: String,
        title: String,
    },
}

/// `Options`：无边框 + 透明 + 置顶 + 不抢焦点 + 原生可拖拽改大小。
pub fn options() -> Options {
    Options::new("qs-todo · 今日")
        .app_id(crate::APP_ID)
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

/// header 的范围 chip：与 `ui_kit::chip` 同款，但文字单行截断——窄窗里「全部」不能被
/// 挤成两行（chip 高度固定 18，换行会直接把 header 撑变形）。
fn scope_chip(ui: &mut Ui<'_>, label: &str, fg: Color, bg: Color) {
    ui.container(
        Style::row()
            .h(18.0)
            .px(6.0)
            .rounded(4.0)
            .bg(bg)
            .items_center(),
    )
    .children(|ui| {
        ui.text(label).text_size(10.5).text_color(fg).truncate();
    });
}

/// header 的「待分诊」开关：选中态与主窗 segmented 一致（白底 + 细线），不用实心主色，
/// 否则在小窗里像一枚 CTA 按钮，和整体轻量列表冲突。
fn triage_chip(ui: &mut Ui<'_>, label: &str, active: bool) -> bool {
    let (fg, bg) = if active {
        (theme::text(), theme::surface())
    } else {
        (theme::text2(), theme::inset())
    };
    let mut row = ui.row().h(18.0).px(6.0).rounded(4.0).bg(bg).items_center();
    if active {
        row = row.border(1.0, theme::line());
    }
    let (_, response) = row
        .hover(|style| style.bg(theme::hover()))
        .children_with_response(|ui| {
            ui.text(label).text_size(10.5).text_color(fg).truncate();
        });
    if response.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    response.clicked()
}

/// 「待分诊」chip 文案：有待处理时带条数，空着时不带数字。
pub fn triage_label(inbox_len: usize) -> String {
    if inbox_len == 0 {
        "待分诊".to_owned()
    } else {
        format!("待分诊 {inbox_len}")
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

/// 卡片布局：header（拖拽区 + 记一笔/打开主窗/关闭）、按标签分组的单行列表、待分诊组。
///
/// 只有一列：待办按主标签分组排在前面，待分诊作为最后一组接在后面，不再用页签切换。
/// 悬浮窗不做检索（小窗里搜不如直接去主窗）：输入的只有「记一笔」，且默认收成 header 上的 +。
fn card(ui: &mut Ui<'_>, state: &mut FloatState, data: &FloatData<'_>) -> Option<FloatAction> {
    let mut action = header(ui, state, data);
    if state.capture_open {
        hairline(ui, 12.0);
        if let Some(next) = capture_row(ui, state) {
            action = Some(next);
        }
    } else if ui.key_pressed(Key::Escape) {
        // 行内改标题的 Esc 取消：没有输入框展开时也要能退出，避免卡在编辑态。
        state.editing = None;
    }
    hairline(ui, 12.0);
    let narrow = ui.window_size().0 < 300.0;
    let ordered = ordered(data.tasks, data.sort);
    let tasks: Vec<&TaskItem> = ordered;
    let inbox: Vec<&InboxItem> = data.inbox.iter().collect();
    ui.scroll()
        .w_fill()
        .h_fill()
        .px(10.0)
        .pt(4.0)
        .pb(10.0)
        .children(|ui| {
            // 组与组之间 6px、组内行间 0；分类标记贴在每组第一行标题前，不单独占一行。
            ui.column().w_fill().gap(GROUP_GAP).children(|ui| {
                if state.triage_only {
                    // 待分诊视图：只留未分诊消息，处理完即消失；空态提示去主窗消息页。
                    // 整个视图只有这一组，行首不再重复「待分诊」标记。
                    if inbox.is_empty() {
                        empty_state(
                            ui,
                            IconName::Inbox,
                            "没有待分诊",
                            "新来源的消息会先出现在这里",
                        );
                    } else {
                        ui.column().w_fill().children(|ui| {
                            for item in &inbox {
                                triage_row(ui, item, data, &mut action, None);
                            }
                        });
                    }
                    return;
                }
                if tasks.is_empty() {
                    empty_state(
                        ui,
                        IconName::SquareCheck,
                        "今天没有待办",
                        "点上面的 + 记一笔，或去主窗安排",
                    );
                }
                for (tag, items) in tag_groups(&tasks) {
                    ui.column().w_fill().children(|ui| {
                        for (index, item) in items.iter().enumerate() {
                            let label = (index == 0).then_some(tag.as_str());
                            if let Some(next) = task_row(ui, state, item, data, narrow, label) {
                                action = Some(next);
                            }
                        }
                    });
                }
                if !data.done.is_empty() {
                    // 最近解决：只放 3 条，行内点一下就撤回（误点完成的最短路径）。
                    ui.column().w_fill().children(|ui| {
                        for (index, item) in data.done.iter().enumerate() {
                            let label = (index == 0).then_some("最近解决");
                            if let Some(next) = done_row(ui, item, label) {
                                action = Some(next);
                            }
                        }
                    });
                }
                if !inbox.is_empty() {
                    // 待分诊与待办同列：来源还没定归属的消息，处理完就消失在列表里。
                    ui.column().w_fill().children(|ui| {
                        for (index, item) in inbox.iter().enumerate() {
                            let label = (index == 0).then_some("待分诊");
                            triage_row(ui, item, data, &mut action, label);
                        }
                    });
                }
                let remaining = data.total.saturating_sub(data.tasks.len());
                if data.scope == FloatScope::All && remaining > 0 {
                    // 数字收成一个小胶囊，居中悬在列表尾巴上，不像一行「残行」。
                    ui.row().w_fill().py(6.0).children(|ui| {
                        ui.spacer();
                        ui_kit::chip(
                            ui,
                            &format!("还有 {remaining} 条"),
                            theme::text3(),
                            theme::inset(),
                        );
                        ui.spacer();
                    });
                }
            });
        });
    // 脚注：一眼看到总量与刷新时刻，底部也不至于一大片空白。
    hairline(ui, 12.0);
    ui.row()
        .w_fill()
        .px(13.0)
        .pt(5.0)
        .pb(7.0)
        .gap(6.0)
        .items_center()
        .children(|ui| {
            let footer = if state.triage_only {
                format!("共 {} 条待分诊", data.inbox.len())
            } else {
                format!("共 {} 条待办", data.tasks.len())
            };
            ui.text(footer)
                .text_size(10.0)
                .text_color(theme::text3())
                .truncate();
            ui.spacer();
            if state.copied_recent() {
                // 复制反馈收在脚注里：10px 小字，不弹整块 toast。
                ui.text("已复制标题")
                    .text_size(10.0)
                    .text_color(theme::accent())
                    .truncate();
            } else if let Some(time) = short_time(data.as_of) {
                ui.text(format_args!("更新 {time}"))
                    .text_size(10.0)
                    .text_color(theme::text3())
                    .truncate();
            }
        });
    action
}

/// 「记一笔」输入行：只在 header 的 + 被点开时出现，回车即收，Esc/再点 + 收起。
fn capture_row(ui: &mut Ui<'_>, state: &mut FloatState) -> Option<FloatAction> {
    let mut action = None;
    let mut submitted = false;
    let mut close = false;
    ui.row()
        .w_fill()
        .px(12.0)
        .pt(6.0)
        .pb(6.0)
        .gap(6.0)
        .items_center()
        .children(|ui| {
            submitted = ui
                .text_input(&mut state.draft)
                .small()
                .w_fill()
                .placeholder("记一笔，回车即存…")
                .autofocus()
                .submitted();
            // 收起按钮走 24×24 命中盒（ui_kit::icon_button 的 small 控件高度就是 24），
            // 和 small 输入框同高，items_center 保证两者垂直对齐。
            if ui_kit::icon_button(ui, IconName::Close, "收起").clicked() {
                close = true;
            }
        });
    // Esc 收起：CPUI 有按键事件（app.rs 的搜索框同款 `ui.key_pressed`），不自造监听。
    if ui.key_pressed(Key::Escape) {
        state.draft.clear();
        close = true;
    }
    if submitted && !state.draft.trim().is_empty() {
        action = Some(FloatAction::Capture(state.draft.trim().to_owned()));
        state.draft.clear();
        close = true;
    }
    if close {
        state.capture_open = false;
    }
    action
}

/// 横向发丝线：`inset` 是左右留白，和内容对齐。
fn hairline(ui: &mut Ui<'_>, inset: f32) {
    ui.row().w_fill().px(inset).children(|ui| ui.separator());
}

/// 组首标记：分类名用分类色加粗，贴在组第一行的标题前，不再单独占一行、也不加胶囊后缀。
///
/// 分类只在组首出现一次；组与组之间只留 `GROUP_GAP` 的空白。不加圆点/底色，
/// 是为了不和行首的勾选圆圈抢视觉，也尽量少占标题宽度。
fn group_marker(ui: &mut Ui<'_>, tag: &str) {
    let label = if tag.is_empty() { "未分类" } else { tag };
    ui.container(Style::row().w(group_label_width(ui, tag)).items_center())
        .children(|ui| {
            ui.text(label)
                .text_size(GROUP_LABEL_SIZE)
                .font_semibold()
                .text_color(group_color(tag))
                .truncate();
        });
}

/// 组首标记总宽，供行内宽度计算与测试定位。
fn group_marker_width(ui: &Ui<'_>, tag: &str) -> f32 {
    group_label_width(ui, tag)
}

fn group_label_width(ui: &Ui<'_>, tag: &str) -> f32 {
    let label = if tag.is_empty() { "未分类" } else { tag };
    text_width(ui, GROUP_LABEL_SIZE, label).min(GROUP_LABEL_MAX_W)
}

/// 分类文字的颜色：伪分类用语义色，真实标签按名字稳定取一色（同一标签每次渲染同色）。
fn group_color(tag: &str) -> Color {
    match tag {
        "" => theme::text3(),
        "最近解决" => theme::green(),
        "待分诊" => theme::orange(),
        _ => {
            let colors = [
                theme::accent(),
                theme::purple(),
                theme::green(),
                theme::orange(),
            ];
            let hash = tag.bytes().fold(0u32, |acc, byte| {
                acc.wrapping_mul(31).wrapping_add(u32::from(byte))
            });
            colors[(hash % colors.len() as u32) as usize]
        }
    }
}

/// 按「主标签」（第一个标签）分组：组按标签名序，无标签的「未分类」排最后。
pub fn tag_groups<'a>(tasks: &[&'a TaskItem]) -> Vec<(String, Vec<&'a TaskItem>)> {
    let mut groups: Vec<(String, Vec<&'a TaskItem>)> = Vec::new();
    for item in tasks {
        let tag = item.tags.first().cloned().unwrap_or_default();
        match groups.iter_mut().find(|(key, _)| *key == tag) {
            Some((_, bucket)) => bucket.push(*item),
            None => groups.push((tag, vec![*item])),
        }
    }
    groups.sort_by(
        |(left, _), (right, _)| match (left.is_empty(), right.is_empty()) {
            (true, true) => std::cmp::Ordering::Equal,
            (true, false) => std::cmp::Ordering::Greater,
            (false, true) => std::cmp::Ordering::Less,
            (false, false) => left.cmp(right),
        },
    );
    groups
}

/// header：拖拽区 + 范围 chip + 超期/运行中提示 + 右上三个按钮。
///
/// 不再显示日期（「今日」本身就是唯一的时间口径）：240 起显示标题，280 起加待分诊开关，
/// 350 起加计数；更窄时只留品牌片 + 范围 chip + 按钮，不留空白也不溢出。
fn header(ui: &mut Ui<'_>, state: &mut FloatState, data: &FloatData<'_>) -> Option<FloatAction> {
    let mut action = None;
    let (tint, tint_bg) = scope_colors(data.scope);
    let width = ui.window_size().0;
    let fit = header_fit(width);
    let counts = header_counts(data);
    ui.row()
        .w_fill()
        .h(46.0)
        .px(10.0)
        .items_center()
        .gap(5.0)
        .drag_window()
        .children(|ui| {
            // 品牌小方块：范围色打底，比光秃秃一个图标更有「这是个 app」的分量。
            ui.container(
                Style::row()
                    .w(22.0)
                    .h(22.0)
                    .rounded(7.0)
                    .bg(tint_bg)
                    .center(),
            )
            .children(|ui| {
                ui.icon(IconName::FloatingWindow)
                    .size(12.0)
                    .text_color(tint);
            });
            if fit.title {
                ui.text("今日")
                    .text_size(13.5)
                    .font_semibold()
                    .truncate()
                    .layout_priority(1.0);
            }
            scope_chip(ui, data.scope.label(), tint, tint_bg);
            // 待分诊开关放在范围 chip 右边：点一下整窗只看未分诊消息，再点回来。
            if fit.triage {
                let label = triage_label(data.inbox.len());
                if triage_chip(ui, &label, state.triage_only) {
                    state.triage_only = !state.triage_only;
                }
            }
            if fit.counts
                && let Some((text, color)) = counts
            {
                ui.text(text)
                    .text_size(10.0)
                    .text_color(color)
                    .truncate()
                    .layout_priority(0.0);
            }
            if fit.title && data.error.is_some() {
                ui.text("离线")
                    .text_color(theme::red())
                    .text_sm()
                    .truncate();
            }
            ui.spacer();
            // 记一笔：默认只占一个图标位，点开才在 header 下展开输入行。
            let capture_hint = if state.capture_open {
                "收起记一笔"
            } else {
                "记一笔"
            };
            if ui_kit::icon_button(ui, IconName::Plus, capture_hint).clicked() {
                state.capture_open = !state.capture_open;
                if !state.capture_open {
                    state.draft.clear();
                }
            }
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

/// 行内元信息：来源、`#编号`、优先级（分类只在每组首行出现，行内不重复标签后缀）。
struct RowMeta<'a> {
    source: &'a str,
    badge: Option<String>,
    priority: Option<&'static str>,
}

impl RowMeta<'_> {
    fn is_empty(&self) -> bool {
        self.source.is_empty() && self.badge.is_none() && self.priority.is_none()
    }
}

fn row_meta(item: &TaskItem) -> RowMeta<'_> {
    RowMeta {
        source: item.source_id.as_deref().map(str::trim).unwrap_or_default(),
        badge: external_badge(item.external_id.as_deref()),
        priority: priority_label(item.priority.as_deref()),
    }
}

/// hover 时行尾出现的操作按钮组合。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct RowActions {
    url: bool,
    edit: bool,
}

impl RowActions {
    fn for_item(item: &TaskItem, done: bool) -> Self {
        RowActions {
            url: item.url.is_some(),
            edit: !done,
        }
    }

    fn count(self) -> usize {
        usize::from(self.url) + usize::from(self.edit)
    }

    /// 按钮总宽：icon-only 按钮是边长 `control_height_sm` 的正方形，按钮间距 `ACTION_GAP`。
    fn width(self, ui: &Ui<'_>) -> f32 {
        let count = self.count();
        if count == 0 {
            return 0.0;
        }
        count as f32 * ui.theme().control_height_sm + (count - 1) as f32 * ACTION_GAP
    }
}

/// 文本按 UI 字体量宽（向上取整，与 CPUI 文本布局的取整一致）。
fn text_width(ui: &Ui<'_>, size: f32, text: &str) -> f32 {
    ui.font_system().measure(Font::ui(size), text).ceil()
}

/// 元信息总宽：来源图标 11、`#编号` 文本、优先级 chip（左右各 6 内边距），段间 `META_GAP`。
fn meta_width(ui: &Ui<'_>, meta: &RowMeta<'_>) -> f32 {
    let mut parts = 0usize;
    let mut width = 0.0;
    if !meta.source.is_empty() {
        width += 11.0;
        parts += 1;
    }
    if let Some(badge) = &meta.badge {
        width += text_width(ui, META_SIZE, badge);
        parts += 1;
    }
    if let Some(level) = meta.priority {
        width += 12.0 + text_width(ui, META_SIZE, level);
        parts += 1;
    }
    width + META_GAP * parts.saturating_sub(1) as f32
}

/// 行尾槽宽：取元信息与操作按钮的较大者，**不随 hover 变化**，标题宽度因此恒定。
fn action_slot_width(ui: &Ui<'_>, actions: RowActions, meta: f32) -> f32 {
    let width = actions.width(ui).max(meta);
    // 多留 0.5px 吸收测宽/布局取整误差：宁可行尾松一点，也不让 hover 前后标题差一个像素。
    if width > 0.0 { width + 0.5 } else { 0.0 }
}

/// 标题被截断时挂 tooltip 显示全文；放得下时不挂。
///
/// `response` 是挂 tooltip 的命中层，`available` 是标题上一帧实际分到的宽度（首帧为 0，不做
/// 判断）。窄窗里改用自定义内容 + 显式 `max_w`，避免默认 320px 的 tooltip 被窗口裁掉。
fn title_tooltip(
    ui: &mut Ui<'_>,
    response: &Response,
    title: &str,
    size: f32,
    available: f32,
    window_w: f32,
) {
    if available <= 1.0 || text_width(ui, size, title) <= available + TRUNCATE_SLACK {
        return;
    }
    if window_w >= 352.0 {
        ui.tooltip(response, title);
    } else {
        let max_w = (window_w - 32.0).clamp(96.0, 320.0);
        ui.tooltip_with(response, title).children(|ui| {
            ui.text(title).w(max_w);
        });
    }
}

/// 一行任务：28px 单行结构（勾选 + 标题 + 行尾固定槽）。
///
/// 行尾槽平时放来源/编号/优先级，hover 时原地换成操作按钮；两者共用同一宽度（取较大者），
/// 所以 hover 前后标题分到的宽度完全一致，不会再被按钮挤成省略号。
/// 去卡片化：默认透明底、无描边无阴影，只有 hover 才铺一层 8 圆角浅底；左侧 3.5px 状态条
/// 只在逾期（红）/ 执行中（绿）/ 已完成（淡绿）时画，普通待办与待分诊不画。
fn task_row(
    ui: &mut Ui<'_>,
    state: &mut FloatState,
    item: &TaskItem,
    data: &FloatData<'_>,
    narrow: bool,
    group: Option<&str>,
) -> Option<FloatAction> {
    let late = is_late(item, data.as_of);
    let done = item.status == "done";
    let meta = row_meta(item);
    let actions = RowActions::for_item(item, done);
    // 窄窗保持原行为：行内不显示元信息，只留标题和 hover 操作槽。
    let show_meta = !narrow;
    let slot = action_slot_width(
        ui,
        actions,
        if show_meta {
            meta_width(ui, &meta)
        } else {
            0.0
        },
    );
    let window_w = ui.window_size().0;
    let title_size = if done {
        ui.theme().font_size
    } else {
        TITLE_SIZE
    };
    let mut action = None;
    let bar = if late {
        Some(theme::red())
    } else if item.executing {
        Some(theme::green())
    } else if done {
        Some(theme::green().alpha(0.4))
    } else {
        None
    };
    ui.stack()
        .w_fill()
        .h(ROW_HEIGHT)
        .rounded(ROW_RADIUS)
        .hover(|style| style.bg(theme::float_row_hover()))
        .children(|ui| {
            // 铺满一层的透明画布只为拿「上一帧的行矩形」：CPUI 的 container.hover 样式在布局
            // 完成时才生效，拿到矩形就能在同一帧决定行尾槽里画按钮还是元信息——状态驱动，不做
            // 时间心跳。
            let probe = ui.canvas(Sizing::FILL, Sizing::FILL).paint(|_| {});
            let hovered = ui
                .pointer()
                .is_some_and(|(x, y)| probe.rect().contains(x, y));
            ui.row()
                .w_fill()
                .h_fill()
                .pl(ROW_PL)
                .pr(ROW_PR)
                .gap(ROW_GAP)
                .items_center()
                .children(|ui| {
                    // 状态条：没有语义状态时留空占位，勾选框才不会在不同行之间左右跳。
                    ui.container(
                        Style::row()
                            .w(LEAD_BAR)
                            .h(14.0)
                            .rounded(2.0)
                            .when_some(bar, |style, color| style.bg(color)),
                    );
                    // 勾选热区 18×18（字形只有 13.5px，小窗里难点中）。
                    if checkbox(ui, done) {
                        action = Some(if done {
                            FloatAction::Reopen(item.id.clone())
                        } else {
                            FloatAction::Complete(item.id.clone())
                        });
                    }
                    if let Some(tag) = group {
                        group_marker(ui, tag);
                    }
                    let editing = state.editing.as_ref().is_some_and(|(id, _)| id == &item.id);
                    if editing {
                        if let Some((_, text)) = state.editing.as_mut() {
                            let submitted =
                                ui.text_input(text).small().w_fill().autofocus().submitted();
                            if submitted {
                                let title = text.trim().to_owned();
                                if !title.is_empty() && title != item.title {
                                    action = Some(FloatAction::Rename {
                                        id: item.id.clone(),
                                        title,
                                    });
                                }
                                state.editing = None;
                            }
                        }
                    } else {
                        // 纯文本不是命中目标：套一层 respond 容器，双击/三击才收得到。
                        let (_, response) = ui.row().w_fill().children_with_response(|ui| {
                            if done {
                                ui.rich_text::<()>(|t| {
                                    t.text(&item.title).line_through().muted();
                                })
                                .truncate()
                                .w_fill();
                            } else {
                                ui.text(&item.title)
                                    .text_size(TITLE_SIZE)
                                    .w_fill()
                                    .truncate();
                            }
                        });
                        if done {
                            // 已完成行不抢双击：勾选框就是撤回入口；双击复制标题仍保留。
                            if response.double_clicked() {
                                action = Some(FloatAction::CopyTitle(item.title.clone()));
                            }
                        } else if response.clicks() == 3 {
                            // 三击 → 改成行内输入框；双击 → 复制标题（不进编辑，避免误触）。
                            state.editing = Some((item.id.clone(), item.title.clone()));
                        } else if response.double_clicked() {
                            action = Some(FloatAction::CopyTitle(item.title.clone()));
                        }
                        let available = response.rect().w;
                        title_tooltip(ui, &response, &item.title, title_size, available, window_w);
                    }
                    if item.executing {
                        ui.row().items_center().gap(META_GAP).children(|ui| {
                            running_dot(ui, 8.0);
                            ui.text("运行中")
                                .text_size(META_SIZE)
                                .text_color(theme::green());
                        });
                    }
                    if slot > 0.0 {
                        // 行尾固定槽：宽度只由数据决定，hover 只换内容（元信息 ↔ 按钮）。
                        ui.container(
                            Style::row()
                                .w(slot)
                                .h_fill()
                                .items_center()
                                .justify_end()
                                .gap(ACTION_GAP),
                        )
                        .children(|ui| {
                            if hovered {
                                draw_actions(ui, item, state, &actions, &mut action);
                            } else if show_meta {
                                draw_meta(ui, &meta, data);
                            }
                        });
                    }
                });
        });
    action
}

/// 行尾操作：打开原文 / 改标题（显式入口，三击仍保留）。
fn draw_actions(
    ui: &mut Ui<'_>,
    item: &TaskItem,
    state: &mut FloatState,
    actions: &RowActions,
    action: &mut Option<FloatAction>,
) {
    if actions.url
        && let Some(url) = &item.url
        && ui_kit::icon_button(ui, IconName::ExternalLink, "打开原文").clicked()
    {
        *action = Some(FloatAction::OpenUrl(url.clone()));
    }
    if actions.edit && ui_kit::icon_button(ui, IconName::Edit, "改标题").clicked() {
        state.editing = Some((item.id.clone(), item.title.clone()));
    }
}

/// 行尾槽里平时显示的元信息：来源图标、`#编号`、优先级；分类只在每组首行出现。
fn draw_meta(ui: &mut Ui<'_>, meta: &RowMeta<'_>, data: &FloatData<'_>) {
    if meta.is_empty() {
        return;
    }
    ui.row().items_center().gap(META_GAP).children(|ui| {
        if !meta.source.is_empty() {
            let (icon, tint) = source_badge(data, meta.source);
            ui.icon(icon).size(11.0).text_color(tint);
        }
        if let Some(badge) = &meta.badge {
            ui.text(badge)
                .text_size(META_SIZE)
                .text_color(theme::text2())
                .truncate();
        }
        if let Some(level) = meta.priority {
            let color = priority_color(level);
            ui_kit::chip(ui, level, color, color.alpha(0.12));
        }
    });
}

/// 18×18 热区的勾选框：未完成画空心圆，完成画实心绿圆 + 白勾。
fn checkbox(ui: &mut Ui<'_>, done: bool) -> bool {
    ui.canvas(18.0, 18.0)
        .paint(|p| {
            if done {
                p.rounded(Rect::new(0.0, 0.0, 18.0, 18.0), 9.0, theme::green());
                p.icon(
                    IconName::Check,
                    Rect::new(4.0, 4.0, 10.0, 10.0),
                    Color::hex(0xFFFFFF),
                );
            } else {
                p.circle((9.0, 9.0), 6.8, 1.4, theme::text3());
            }
        })
        .clicked()
}

/// 最近解决行：勾选态 + 删除线标题；整行点击即撤回（不额外加按钮）。
///
/// 行首与任务行同宽占位（3.5 状态条 + 18 图标盒），标题起始 x 与待办行对齐；标题被截断时
/// 悬停整行显示全文（整行本身就是点击热区，tooltip 挂在行上，不再套一层会抢点击的容器）。
fn done_row(ui: &mut Ui<'_>, item: &TaskItem, group: Option<&str>) -> Option<FloatAction> {
    let mut action = None;
    let title_size = ui.theme().font_size;
    let window_w = ui.window_size().0;
    let retract_w = text_width(ui, META_SIZE, "撤回");
    let (_, response) = ui
        .row()
        .w_fill()
        .h(ROW_HEIGHT)
        .pl(ROW_PL)
        .pr(ROW_PR)
        .gap(ROW_GAP)
        .items_center()
        .rounded(ROW_RADIUS)
        .hover(|style| style.bg(theme::float_row_hover()))
        .children_with_response(|ui| {
            // 行首占位与任务行一致：状态条 3.5 + 勾选热区 18，标题不会比待办行靠左。
            ui.container(Style::row().w(LEAD_BAR).h(14.0).rounded(2.0));
            ui.container(Style::row().w(LEAD_ICON).h(LEAD_ICON).rounded(6.0).center())
                .children(|ui| {
                    ui.icon(IconName::SquareCheck)
                        .size(13.0)
                        .text_color(theme::green().alpha(0.65));
                });
            if let Some(tag) = group {
                group_marker(ui, tag);
            }
            ui.rich_text::<()>(|t| {
                t.text(&item.title).line_through().muted();
            })
            .truncate()
            .w_fill();
            ui.text("撤回")
                .text_size(META_SIZE)
                .text_color(theme::text3());
        });
    if response.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    if response.clicked() {
        action = Some(FloatAction::Reopen(item.id.clone()));
    }
    // 标题可用宽度 = 行宽 - 左右留白 - 行首占位 - 组首标记（若有）- 间距 - 「撤回」。
    let marker = group
        .map(|tag| group_marker_width(ui, tag) + ROW_GAP)
        .unwrap_or(0.0);
    let available = response.rect().w
        - (ROW_PL + ROW_PR + LEAD_BAR + LEAD_ICON + 3.0 * ROW_GAP + retract_w + marker);
    if response.rect().w > 0.0 {
        title_tooltip(ui, &response, &item.title, title_size, available, window_w);
    }
    action
}

/// 待分诊一行：`[图标] 标题 [#编号] [原文] [转今日] [×]`（与待办同列，处理完即消失）。
///
/// 和任务行同一套「无卡片」语言：透明底 + hover 圆角浅底；行首占位与任务行一致，标题对齐；
/// 转今日 / 判无效是这一行的主操作，常驻显示。
fn triage_row(
    ui: &mut Ui<'_>,
    item: &InboxItem,
    data: &FloatData<'_>,
    action: &mut Option<FloatAction>,
    group: Option<&str>,
) {
    let (icon, tint) = source_badge(data, &item.source);
    let title_size = ui.theme().font_size_sm;
    let window_w = ui.window_size().0;
    ui.stack()
        .w_fill()
        .h(ROW_HEIGHT)
        .rounded(ROW_RADIUS)
        .hover(|style| style.bg(theme::float_row_hover()))
        .children(|ui| {
            ui.row()
                .w_fill()
                .h_fill()
                .pl(ROW_PL)
                .pr(ROW_PR)
                .gap(ROW_GAP)
                .items_center()
                .children(|ui| {
                    // 与任务行同宽的行首占位：状态条 + 18 图标盒，标题起始 x 对齐。
                    ui.container(Style::row().w(LEAD_BAR).h(14.0).rounded(2.0));
                    ui.container(
                        Style::row()
                            .w(LEAD_ICON)
                            .h(LEAD_ICON)
                            .rounded(6.0)
                            .bg(ui_kit::source_tint_bg(&item.source))
                            .center(),
                    )
                    .children(|ui| {
                        ui.icon(icon).size(11.0).text_color(tint);
                    });
                    if let Some(tag) = group {
                        group_marker(ui, tag);
                    }
                    // 标题行单独拿响应，截断时才能只对标题挂 tooltip。
                    let (_, title_response) = ui.row().w_fill().children_with_response(|ui| {
                        ui.text(&item.title).text_sm().truncate().w_fill();
                    });
                    let available = title_response.rect().w;
                    title_tooltip(
                        ui,
                        &title_response,
                        &item.title,
                        title_size,
                        available,
                        window_w,
                    );
                    if let Some(badge) = external_badge(item.external_id.as_deref()) {
                        ui_kit::chip(ui, &badge, tint, ui_kit::source_tint_bg(&item.source));
                    }
                    if let Some(url) = &item.url
                        && ui_kit::icon_button(ui, IconName::ExternalLink, "打开原文").clicked()
                    {
                        *action = Some(FloatAction::OpenUrl(url.clone()));
                    }
                    if ui.button("转今日").small().link().clicked() {
                        *action = Some(FloatAction::TriageToday {
                            item_id: item.id.clone(),
                            title: item.title.clone(),
                        });
                    }
                    if ui_kit::icon_button(ui, IconName::Close, "判为无效").clicked() {
                        *action = Some(FloatAction::TriageInvalid(item.id.clone()));
                    }
                });
        });
}

/// 小号空态（比 `ui_kit::empty_state` 矮，悬浮窗里不把列表顶出可视区）。
fn empty_state(ui: &mut Ui<'_>, icon: IconName, title: &str, hint: &str) {
    ui.container(Style::column().w_fill().py(26.0).gap(6.0).items_center())
        .children(|ui| {
            ui.container(
                Style::row()
                    .w(40.0)
                    .h(40.0)
                    .rounded(12.0)
                    .bg(theme::inset())
                    .center(),
            )
            .children(|ui| {
                ui.icon(icon).size(18.0).text_color(theme::text3());
            });
            ui.text(title).text_size(12.5).text_color(theme::text2());
            ui.text(hint)
                .text_size(10.5)
                .text_color(theme::text3())
                .truncate();
        });
}

/// 紧凑条（高度 < 84）：严格单行，永不换行/顶出窗口。
///
/// 元素顺序：`[状态点][范围][超期 N][M 待办][跑 K][spacer][打开主窗][×]`；所有文本都是
/// `.truncate()` 的单行文本，计数段带 `layout_priority` 保护。日期不再显示（「今日」是唯一
/// 时间口径）：不到 240 时先省范围与运行中，只留超期/待办计数。
fn compact(ui: &mut Ui<'_>, data: &FloatData<'_>) -> Option<FloatAction> {
    let labels = compact_labels(data);
    let (tint, _) = scope_colors(data.scope);
    let dot = Color::hex(compact_dot_color(data));
    let mut action = None;
    // 宽度不够时整段整段地省，而不是让每段都缩成「…」。
    let width = ui.window_size().0;
    let mid = width >= 240.0;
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
            if mid && let Some(scope) = labels.scope {
                ui.text(scope)
                    .text_size(10.5)
                    .text_color(tint)
                    .truncate()
                    .layout_priority(2.0);
            }
            if let Some(overdue) = &labels.overdue {
                ui.text(overdue)
                    .text_color(theme::red())
                    .truncate()
                    .layout_priority(1.0);
            }
            if let Some(todo) = &labels.todo {
                ui.text(todo).muted().truncate().layout_priority(1.0);
            }
            if mid && let Some(running) = &labels.running {
                ui.text(running)
                    .text_color(theme::green())
                    .truncate()
                    .layout_priority(1.0);
            }
            if let Some(hint) = labels.hint {
                ui.text(hint).muted().truncate().layout_priority(1.0);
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
fn ordered(tasks: &[TaskItem], sort: SortMode) -> Vec<&TaskItem> {
    let mut rows: Vec<&TaskItem> = tasks.iter().collect();
    // 跟今日页同一口径：时间排序只换展示顺序，不动任务自身的 `sort`。
    if sort.by_time() {
        let descending = sort == SortMode::CreatedDesc;
        rows.sort_by(|a, b| match (source_created_at(a), source_created_at(b)) {
            (Some(left), Some(right)) => {
                if descending {
                    right.cmp(&left)
                } else {
                    left.cmp(&right)
                }
            }
            // 有来源创建时间的排前面；都没有就保持快照顺序（sort_by 是稳定排序）。
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (None, None) => std::cmp::Ordering::Equal,
        });
    }
    // 已完成的沉底、待办上浮（主窗同款；悬浮窗虽然已过滤已办，留着口径一致）。
    rows.sort_by_key(|item| item.status == "done");
    rows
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
        let mut texts = Vec::new();
        texts.extend(self.scope);
        texts.extend(self.overdue.as_deref());
        texts.extend(self.todo.as_deref());
        texts.extend(self.running.as_deref());
        texts.extend(self.hint);
        texts
    }
}

/// 紧凑条文案：范围 + 非零计数（超期/待办/运行中），全部短标签；日期不在这里出现。
pub fn compact_labels(data: &FloatData<'_>) -> CompactLabels {
    let overdue = overdue_count(data.tasks, data.as_of);
    let todo = todo_count(data.tasks);
    let running = running_count(data.tasks);
    let any = overdue > 0 || todo > 0 || running > 0;
    CompactLabels {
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

/// ISO 时间戳 → 本地 `HH:MM`（脚注「更新 14:52」用）；格式不认识就返回 None。
fn short_time(as_of: &str) -> Option<String> {
    let hour: u32 = as_of.get(11..13)?.parse().ok()?;
    let minute = as_of.get(14..16)?;
    Some(format!("{:02}:{minute}", (hour + 8) % 24))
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
            completed_at: None,
            done_source: None,
            ext: serde_json::json!({}),
        }
    }

    #[test]
    fn ordered_follows_manual_and_created_desc_and_sinks_done() {
        // 列表里能改排序，悬浮窗必须跟着换（用户反馈过「悬浮窗还是旧顺序」）。
        let mut older = task("旧", "todo", None, false);
        older.ext = serde_json::json!({ "source_created_at": "2026-12-01T00:00:00" });
        let mut newer = task("新", "todo", None, false);
        newer.ext = serde_json::json!({ "source_created_at": "2026-12-10T00:00:00" });
        let plain = task("无来源", "todo", None, false);
        let done = task("已完成", "done", None, false);
        let tasks = vec![older.clone(), newer.clone(), plain.clone(), done.clone()];

        let manual: Vec<&str> = ordered(&tasks, SortMode::Manual)
            .iter()
            .map(|item| item.title.as_str())
            .collect();
        assert_eq!(manual, vec!["旧", "新", "无来源", "已完成"]);

        let desc: Vec<&str> = ordered(&tasks, SortMode::CreatedDesc)
            .iter()
            .map(|item| item.title.as_str())
            .collect();
        assert_eq!(desc, vec!["新", "旧", "无来源", "已完成"]);

        let asc: Vec<&str> = ordered(&tasks, SortMode::CreatedAsc)
            .iter()
            .map(|item| item.title.as_str())
            .collect();
        assert_eq!(asc, vec!["旧", "新", "无来源", "已完成"]);

        let waited: Vec<&str> = ordered(&tasks, SortMode::CreatedDesc)
            .iter()
            .filter(|item| item.title == "已完成")
            .map(|item| item.title.as_str())
            .collect();
        assert_eq!(waited, vec!["已完成"], "已完成的照旧沉底");
    }

    fn icons() -> BTreeMap<String, String> {
        BTreeMap::new()
    }

    #[test]
    fn tag_groups_orders_by_primary_tag_and_unclassified_last() {
        let mut apple = task("a", "todo", None, false);
        apple.tags = vec!["apple".to_owned()];
        let mut banana = task("b", "todo", None, false);
        banana.tags = vec!["Banana".to_owned(), "副".to_owned()];
        let plain = task("c", "todo", None, false);
        let mut apple2 = task("d", "todo", None, false);
        apple2.tags = vec!["apple".to_owned()];
        let tasks: Vec<&TaskItem> = vec![&plain, &banana, &apple, &apple2];
        let groups = tag_groups(&tasks);
        let keys: Vec<&str> = groups.iter().map(|(key, _)| key.as_str()).collect();
        // 按标签名 ASCII 序，未分类排最后；只看第一个标签（banana 的「副」不单独成组）。
        assert_eq!(keys, vec!["Banana", "apple", ""]);
        assert_eq!(groups[1].1.len(), 2, "同主标签的归一组且保持入参顺序");
        assert_eq!(groups[1].1[0].id, "id-a");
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

    fn float_data<'a>(tasks: &'a [TaskItem], as_of: &'a str) -> FloatData<'a> {
        FloatData {
            tasks,
            as_of,
            total: tasks.len(),
            inbox: &[],
            done: &[],
            scope: FloatScope::All,
            sort: SortMode::Manual,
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
        assert_eq!(labels.texts(), vec!["今日空"]);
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
        assert_eq!(labels.texts(), vec!["工作", "超期 99", "99 待办", "跑 99"]);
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
            done: &[],
            scope: FloatScope::All,
            sort: SortMode::Manual,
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
    fn triage_label_shows_count_only_when_present() {
        assert_eq!(triage_label(0), "待分诊");
        assert_eq!(triage_label(4), "待分诊 4");
    }

    #[test]
    fn header_fit_breaks_at_240_280_and_350() {
        // 日期已去掉；240 起「今日」、280 起待分诊开关、350 起计数。
        assert_eq!(
            header_fit(360.0),
            HeaderFit {
                title: true,
                triage: true,
                counts: true
            }
        );
        assert_eq!(
            header_fit(350.0),
            HeaderFit {
                title: true,
                triage: true,
                counts: true
            }
        );
        assert_eq!(
            header_fit(349.0),
            HeaderFit {
                title: true,
                triage: true,
                counts: false
            }
        );
        assert_eq!(
            header_fit(280.0),
            HeaderFit {
                title: true,
                triage: true,
                counts: false
            }
        );
        assert_eq!(
            header_fit(279.0),
            HeaderFit {
                title: true,
                triage: false,
                counts: false
            }
        );
        assert_eq!(
            header_fit(240.0),
            HeaderFit {
                title: true,
                triage: false,
                counts: false
            }
        );
        assert_eq!(
            header_fit(239.0),
            HeaderFit {
                title: false,
                triage: false,
                counts: false
            }
        );
        assert_eq!(
            header_fit(MIN_SIZE.0),
            HeaderFit {
                title: false,
                triage: false,
                counts: false
            }
        );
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

    // ---------------------------------------------------------------- 离屏渲染：hover / tooltip

    const HOVER_W: f32 = 422.0;
    const HOVER_H: f32 = 420.0;
    const HOVER_SCALE: f32 = 2.0;
    /// 首个分组的第一行顶（卡外距 4 + header 46 + 发丝线 1 + 滚动区上距 4；组头已并入首行）。
    const ROW_TOP: f32 = 4.0 + 46.0 + 1.0 + 4.0;
    /// 行首图标区起点（卡外距 4 + 滚动区内距 10 + 行左内距 6 + 状态条 3.5 + 两道 6 间距 + 勾选 18）；
    /// 组首行在它后面还多一个分类标记，标题区域从标记右侧开始，这里留到行首即可覆盖标记。
    const TITLE_LEFT: f32 = 4.0 + 10.0 + ROW_PL + LEAD_BAR + ROW_GAP + LEAD_ICON + ROW_GAP;

    struct FloatHarness {
        state: FloatState,
        data: &'static FloatData<'static>,
        action: Option<FloatAction>,
    }

    impl cpui::App for FloatHarness {
        fn ui(&mut self, ui: &mut Ui<'_>) {
            let (mut light, mut dark) = (theme::light(), theme::dark());
            light.motion = 0.0;
            dark.motion = 0.0;
            ui.set_themes(light, dark);
            ui.set_appearance(cpui::Appearance::Light);
            theme::set_dark(ui.theme().is_dark());
            self.action = super::ui(ui, &mut self.state, self.data);
        }
    }

    struct HoverFixture {
        harness: FloatHarness,
        ctx: cpui::Context,
        target: cpui::Offscreen,
        time: Instant,
    }

    impl HoverFixture {
        fn new() -> Self {
            let mut long = task(
                "pal配置了形状数据显示规则不生效，客户现场需要尽快确认影响范围并给出处理方案",
                "todo",
                None,
                false,
            );
            long.priority = Some("P2".to_owned());
            long.source_id = Some("zentao:main".to_owned());
            long.external_id = Some("12345".to_owned());
            long.url = Some("https://example.com/bug/12345".to_owned());
            long.tags = vec!["任务下发".to_owned()];
            let mut short = task("短标题", "todo", None, false);
            short.tags = vec!["任务下发".to_owned()];
            let mut finished = task(
                "pal配置了形状数据显示规则不生效 东方日升新能源股份有限公司",
                "done",
                None,
                false,
            );
            finished.tags = vec!["最近解决".to_owned()];
            let tasks: &'static [TaskItem] = Box::leak(vec![long, short].into_boxed_slice());
            let done: &'static [TaskItem] = Box::leak(vec![finished].into_boxed_slice());
            let data: &'static FloatData<'static> = Box::leak(Box::new(FloatData {
                tasks,
                as_of: "2026-12-15T06:00:00.000Z",
                total: 3,
                inbox: &[],
                done,
                scope: FloatScope::All,
                sort: SortMode::Manual,
                source_icons: Box::leak(Box::new(BTreeMap::new())),
                error: None,
            }));
            Self {
                harness: FloatHarness {
                    state: FloatState::default(),
                    data,
                    action: None,
                },
                ctx: cpui::Context::new(cpui::Theme::light()),
                target: cpui::Offscreen::new(HOVER_W, HOVER_H, HOVER_SCALE).expect("离屏渲染器"),
                time: Instant::now(),
            }
        }

        /// 用固定指针/时间推进若干帧，返回快照像素（物理像素，0xAARRGGBB）。
        fn shot(&mut self, pointer: Option<(f32, f32)>, millis: u64, frames: usize) -> Vec<u32> {
            self.ctx.input.pointer = pointer;
            self.ctx.input.time = Some(self.time + Duration::from_millis(millis));
            for _ in 0..frames {
                let _ = self.ctx.frame(&mut self.target, &mut self.harness);
            }
            self.target.snapshot().pixels.clone()
        }
    }

    fn channels(pixel: u32) -> [i32; 3] {
        [
            ((pixel >> 16) & 0xff) as i32,
            ((pixel >> 8) & 0xff) as i32,
            (pixel & 0xff) as i32,
        ]
    }

    /// 每像素与背景色的最大通道差：即「墨迹浓度」（文字/图标）。
    ///
    /// hover 只改行底色，字形与位置不变时浓度只随底色差整体偏移（≤ 11）；一旦标题被挤窄，
    /// 省略号与字会移位，浓度会成大块变化，所以比较浓度差比比较阈值二值化更抗底色干扰。
    fn ink_amount(
        pixels: &[u32],
        width: usize,
        bg: [i32; 3],
        region: (usize, usize, usize, usize),
    ) -> Vec<i32> {
        let (x0, y0, x1, y1) = region;
        let mut ink = Vec::with_capacity((x1 - x0) * (y1 - y0));
        for y in y0..y1 {
            for x in x0..x1 {
                let [r, g, b] = channels(pixels[y * width + x]);
                ink.push(
                    (r - bg[0])
                        .abs()
                        .max((g - bg[1]).abs())
                        .max((b - bg[2]).abs()),
                );
            }
        }
        ink
    }

    fn changed_pixels(
        a: &[u32],
        b: &[u32],
        width: usize,
        region: (usize, usize, usize, usize),
    ) -> usize {
        let (x0, y0, x1, y1) = region;
        let mut count = 0;
        for y in y0..y1 {
            for x in x0..x1 {
                if a[y * width + x] != b[y * width + x] {
                    count += 1;
                }
            }
        }
        count
    }

    fn dump_ppm(dir: &str, name: &str, pixels: &[u32], width: usize, height: usize) {
        let mut out = format!("P6\n{width} {height}\n255\n").into_bytes();
        for &pixel in pixels {
            out.extend_from_slice(&[
                ((pixel >> 16) & 0xff) as u8,
                ((pixel >> 8) & 0xff) as u8,
                (pixel & 0xff) as u8,
            ]);
        }
        let _ = std::fs::write(format!("{dir}/{name}.ppm"), out);
    }

    #[test]
    fn hover_keeps_title_width_and_tooltip_only_when_truncated() {
        // 回归：行尾操作槽常驻，hover 只换槽内容——标题宽度不能变（否则 "pal配置了…" 会被挤成 "pal…"）；
        // 标题被截断时 hover 停留要能看到全文，没截断时不弹 tooltip。
        let mut fx = HoverFixture::new();
        let width = (HOVER_W * HOVER_SCALE) as usize;
        let height = (HOVER_H * HOVER_SCALE) as usize;
        let row_top = (ROW_TOP * HOVER_SCALE) as usize;
        let row_bottom = ((ROW_TOP + ROW_HEIGHT) * HOVER_SCALE) as usize;
        let button = theme::light().control_height_sm;
        // 长标题行有外链：hover 是「打开原文 / 改标题」两个按钮，槽宽取它与元信息的较大者；
        // 元信息（图标 + #编号 + P2）比两按钮宽，这里按旧三按钮宽取保守上界，只量标题区。
        let slot = 3.0 * button + 2.0 * ACTION_GAP + TRUNCATE_SLACK;
        let row_right = HOVER_W - 4.0 - 10.0;
        let title_x0 = ((TITLE_LEFT + 2.0) * HOVER_SCALE) as usize;
        let title_x1 = ((row_right - ROW_PR - slot - ROW_GAP - 2.0) * HOVER_SCALE) as usize;
        let title_region = (title_x0, row_top + 2, title_x1, row_bottom - 6);

        let base = fx.shot(None, 0, 3);
        // 指针取行内靠下位置：tooltip 在指针下方弹出，不应压到本行标题区。
        let hover_y = ROW_TOP + ROW_HEIGHT - 8.0;
        let hover = fx.shot(Some((160.0, hover_y)), 0, 3);
        let tip = fx.shot(Some((160.0, hover_y)), 400, 3);
        if let Ok(dir) = std::env::var("QS_FLOAT_TEST_DUMP_DIR") {
            for (name, shot) in [("base", &base), ("hover", &hover), ("tip", &tip)] {
                dump_ppm(&dir, name, shot, width, height);
            }
        }

        // hover 确实生效（整行换了底色 + 行尾槽换成按钮），否则后面的比较没有意义。
        assert!(
            changed_pixels(&base, &hover, width, (28, row_top, width - 28, row_bottom)) > 500,
            "hover 行应有可见变化"
        );
        // 行左内边距处取各自背景色。
        let base_bg = channels(base[(row_top + 28) * width + 32]);
        let hover_bg = channels(hover[(row_top + 28) * width + 32]);
        assert_ne!(base_bg, hover_bg, "hover 行背景应与普通行不同");

        // hover 前后标题字形必须原地不动：只允许底色差带来的整体浓度偏移（实测 ≤ 11），
        // 若标题宽度变了，字/省略号移位会让浓度差远超这个量级。
        let base_ink = ink_amount(&base, width, base_bg, title_region);
        let hover_ink = ink_amount(&hover, width, hover_bg, title_region);
        let dark = base_ink.iter().filter(|&&amount| amount > 80).count();
        assert!(dark > 800, "长标题应填满标题区（深色墨迹 {dark} 像素）");
        let worst = base_ink
            .iter()
            .zip(&hover_ink)
            .map(|(a, b)| (a - b).abs())
            .max()
            .unwrap_or(0);
        assert!(
            worst <= 14,
            "hover 改变了标题排版：墨迹浓度最大偏移 {worst}（仅底色变化时 ≤ 11）"
        );

        // 长标题 hover 停留后，行下方出现全文 tooltip（会压住下一行，但不改标题本身）。
        let below = changed_pixels(&hover, &tip, width, (0, row_bottom, width, height));
        assert!(
            below > 200,
            "长标题 hover 后应显示全文 tooltip（行下方 {below} 像素变化）"
        );
        let title_before_tip = changed_pixels(
            &hover,
            &tip,
            width,
            (title_x0, row_top + 2, title_x1, row_bottom - 6),
        );
        assert_eq!(title_before_tip, 0, "tooltip 不应改动标题区域");

        // 短标题没被截断：hover 再久也不弹 tooltip（第二行 y 取行中线）。
        let short_y = ROW_TOP + ROW_HEIGHT * 1.5;
        let short_a = fx.shot(Some((140.0, short_y)), 800, 4);
        let short_b = fx.shot(Some((140.0, short_y)), 1200, 3);
        assert_eq!(short_a, short_b, "标题未截断时不应出现 tooltip");

        // 已完成行：标题同样截断，hover 停留也要显示全文（两行待办 + 组间距后是「最近解决」首行）。
        let done_top = ROW_TOP + 2.0 * ROW_HEIGHT + GROUP_GAP;
        let done_y = done_top + ROW_HEIGHT / 2.0;
        let done_a = fx.shot(Some((140.0, done_y)), 1600, 4);
        let done_b = fx.shot(Some((140.0, done_y)), 2000, 3);
        if let Ok(dir) = std::env::var("QS_FLOAT_TEST_DUMP_DIR") {
            dump_ppm(&dir, "done", &done_b, width, height);
        }
        let done_bottom = ((done_top + ROW_HEIGHT) * HOVER_SCALE) as usize;
        let done_below = changed_pixels(&done_a, &done_b, width, (0, done_bottom, width, height));
        assert!(
            done_below > 100,
            "已完成长标题 hover 后也应显示全文 tooltip（行下方 {done_below} 像素变化）"
        );
    }
}

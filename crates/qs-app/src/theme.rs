//! 设计稿 v3-A 的 token → CPUI 主题与几何常量（唯一取值处，改视觉先改这里）。
//!
//! 真源：本文件即设计 token 的唯一取值处。三层表面：窗口底 < 侧栏 < 卡片。
//! 调色板按当前明暗（`set_dark`）取值，所以自绘色也跟随主题；明暗由 `App::ui` 每帧从
//! `ui.theme().is_dark()` 同步过来（跟随系统时由 CPUI 解析）。

use std::cell::Cell;

use cpui::{BaseColor, Color, Theme};

/// 一套调色板（两套：浅色/暗色）。
struct Palette {
    bg: Color,
    chrome: Color,
    side: Color,
    inset: Color,
    surface: Color,
    hover: Color,
    row_hover: Color,
    text: Color,
    text2: Color,
    text3: Color,
    line: Color,
    line_strong: Color,
    ctl: Color,
    accent: Color,
    accent_weak: Color,
    red: Color,
    red_bg: Color,
    green: Color,
    green_bg: Color,
    orange: Color,
    orange_bg: Color,
    purple: Color,
    purple_bg: Color,
    yellow: Color,
    on_accent: Color,
    toast: Color,
}

/// 浅色 palette（设计 §1 亮色 token）。
const LIGHT: Palette = Palette {
    bg: Color::hex(0xF7F7F5),
    chrome: Color::hex(0xFAFAF8),
    side: Color::hex(0xF0F0ED),
    inset: Color::hex(0xEBEBE7),
    surface: Color::hex(0xFFFFFF),
    hover: Color::hex(0x17171A).alpha(0.045),
    row_hover: Color::hex(0xEDEDEC),
    text: Color::hex(0x17171A),
    text2: Color::hex(0x66666C),
    text3: Color::hex(0x9A9AA1),
    line: Color::hex(0x17171A).alpha(0.07),
    line_strong: Color::hex(0x17171A).alpha(0.13),
    ctl: Color::hex(0xC9C9C6),
    accent: Color::hex(0x0A6CFF),
    accent_weak: Color::hex(0x0A6CFF).alpha(0.10),
    red: Color::hex(0xC0342E),
    red_bg: Color::hex(0xC0342E).alpha(0.075),
    green: Color::hex(0x1C7A4C),
    green_bg: Color::hex(0x1C7A4C).alpha(0.085),
    orange: Color::hex(0x9A5B00),
    orange_bg: Color::hex(0x9A5B00).alpha(0.08),
    purple: Color::hex(0x5B49B8),
    purple_bg: Color::hex(0x5B49B8).alpha(0.085),
    yellow: Color::hex(0x8A6A00),
    on_accent: Color::hex(0xFFFFFF),
    toast: Color::hex(0x232326),
};

/// 暗色 palette（设计 §1 暗色 token）。
const DARK: Palette = Palette {
    bg: Color::hex(0x1C1C1E),
    chrome: Color::hex(0x1E1E20),
    side: Color::hex(0x202022),
    inset: Color::hex(0x2C2C2F),
    surface: Color::hex(0x262628),
    hover: Color::hex(0xFFFFFF).alpha(0.055),
    row_hover: Color::hex(0x232325),
    text: Color::hex(0xF2F2F4),
    text2: Color::hex(0xA2A2A8),
    text3: Color::hex(0x75757C),
    line: Color::hex(0xFFFFFF).alpha(0.10),
    line_strong: Color::hex(0xFFFFFF).alpha(0.18),
    ctl: Color::hex(0x4E4E52),
    accent: Color::hex(0x3D8BFF),
    accent_weak: Color::hex(0x3D8BFF).alpha(0.16),
    red: Color::hex(0xF26D62),
    red_bg: Color::hex(0xF26D62).alpha(0.12),
    green: Color::hex(0x43C98B),
    green_bg: Color::hex(0x43C98B).alpha(0.12),
    orange: Color::hex(0xE5A24B),
    orange_bg: Color::hex(0xE5A24B).alpha(0.12),
    purple: Color::hex(0xA99BF0),
    purple_bg: Color::hex(0xA99BF0).alpha(0.13),
    yellow: Color::hex(0xE8C85A),
    on_accent: Color::hex(0xFFFFFF),
    toast: Color::hex(0x2E2E31),
};

thread_local! {
    static DARK_MODE: Cell<bool> = const { Cell::new(false) };
}

/// 每帧同步当前是否暗色（`ui.theme().is_dark()`）。
pub fn set_dark(dark: bool) {
    DARK_MODE.set(dark);
}

pub fn is_dark() -> bool {
    DARK_MODE.get()
}

fn palette() -> &'static Palette {
    if is_dark() { &DARK } else { &LIGHT }
}

pub fn bg() -> Color {
    palette().bg
}
pub fn chrome() -> Color {
    palette().chrome
}
pub fn side() -> Color {
    palette().side
}
pub fn inset() -> Color {
    palette().inset
}
pub fn surface() -> Color {
    palette().surface
}
pub fn hover() -> Color {
    palette().hover
}
pub fn row_hover() -> Color {
    palette().row_hover
}
pub fn text() -> Color {
    palette().text
}
pub fn text2() -> Color {
    palette().text2
}
pub fn text3() -> Color {
    palette().text3
}
pub fn line() -> Color {
    palette().line
}
pub fn ctl() -> Color {
    palette().ctl
}
pub fn accent() -> Color {
    palette().accent
}
pub fn accent_weak() -> Color {
    palette().accent_weak
}
pub fn red() -> Color {
    palette().red
}
pub fn red_bg() -> Color {
    palette().red_bg
}
pub fn green() -> Color {
    palette().green
}
pub fn green_bg() -> Color {
    palette().green_bg
}
pub fn orange() -> Color {
    palette().orange
}
pub fn orange_bg() -> Color {
    palette().orange_bg
}
pub fn purple() -> Color {
    palette().purple
}
pub fn purple_bg() -> Color {
    palette().purple_bg
}
pub fn yellow() -> Color {
    palette().yellow
}
pub fn on_accent() -> Color {
    palette().on_accent
}

// ---------- 悬浮窗 / 来源语义色（设计稿之外的补层，只做加法） ----------

/// 悬浮窗窗口底：比主窗底再深一档，白卡/任务行才有层次（暗色同理）。
pub fn float_bg() -> Color {
    if is_dark() {
        Color::hex(0x161618)
    } else {
        Color::hex(0xF1F1EE)
    }
}

/// 悬浮窗任务行底（卡片层）。
///
/// 悬浮窗已去卡片化（ADR 后的 UI 迭代），生产代码不再用；留作暗色/亮色托盘与测试的对照色。
#[allow(dead_code)]
pub fn float_card() -> Color {
    palette().surface
}

/// 任务行 hover 底：半透明叠在卡片上，亮暗通用（配合 `ui.animate` 做过渡）。
pub fn float_row_hover() -> Color {
    if is_dark() {
        Color::hex(0xFFFFFF).alpha(0.07)
    } else {
        Color::hex(0x17171A).alpha(0.05)
    }
}

/// 来源品牌色：按 `ui_kit::source_kind_of` 的分组取色（暗色下提亮，保对比度）。
pub fn source_tint(kind: &str) -> Color {
    let (light, dark) = match kind {
        "gitlab" => (0xE24329, 0xF0705C),
        "zentao" => (0x2A6FDB, 0x6AA5FF),
        "pif" => (0x7A5CD8, 0xA99BF0),
        "wps" => (0x1C7A4C, 0x4FD39A),
        "script" => (0x66666C, 0xA2A2A8),
        _ => (0x8A8A92, 0x8A8A92),
    };
    Color::hex(if is_dark() { dark } else { light })
}

/// 来源色的淡底：icon 底片 / 编号徽标底（半透明，叠在卡片上不脏）。
pub fn source_tint_bg(kind: &str) -> Color {
    source_tint(kind).alpha(if is_dark() { 0.20 } else { 0.12 })
}

// ---------- 几何 ----------
/// 左导航宽（主窗 1120 下 200；设计 1040 下 216）。
pub const SIDEBAR_W: f32 = 200.0;
/// 右栏宽（今日/执行等页的 rail）。
pub const RAIL_W: f32 = 296.0;
/// 列表行高（设计 `--row`）。
pub const ROW_H: f32 = 34.0;
/// 自绘标题栏最小高（整合标题栏时实际高度取原生 title bar insets，见 app.rs）。
pub const TITLEBAR_MIN_H: f32 = 40.0;
/// 内容页左右留白（设计 `--sp-5` ≈ 26，1120 主窗取 24）。
pub const PAD_X: f32 = 24.0;
/// 右栏只在内容宽足够时出现（1120-200-48-296-22 ≈ 554 给主列）。
pub const RAIL_MIN_WIDTH: f32 = 940.0;
/// 主列与右栏之间的横向间距。
pub const RAIL_GAP: f32 = 22.0;
/// 同一列里相邻卡片 / 卡段的纵向间距。
pub const SECTION_GAP: f32 = 18.0;

/// 浅色主题：中性底、无阴影、单层卡片。
pub fn light() -> Theme {
    let mut theme = Theme::light().with_base_color(BaseColor::Neutral);
    theme.background = LIGHT.bg;
    theme.foreground = LIGHT.text;
    theme.surface = LIGHT.surface;
    theme.muted = LIGHT.inset;
    theme.muted_foreground = LIGHT.text3;
    theme.border = LIGHT.line;
    theme.border_strong = LIGHT.line_strong;
    theme.accent = LIGHT.accent;
    theme.accent_hover = Color::hex(0x0A5FDD);
    theme.accent_active = Color::hex(0x0A52C0);
    theme.accent_foreground = LIGHT.on_accent;
    theme.secondary = LIGHT.inset;
    theme.secondary_foreground = LIGHT.text;
    theme.danger = LIGHT.red;
    theme.danger_hover = Color::hex(0xA82B26);
    theme.danger_active = Color::hex(0x93231F);
    theme.danger_foreground = LIGHT.on_accent;
    theme.success = LIGHT.green;
    theme.success_foreground = LIGHT.on_accent;
    theme.warning = LIGHT.orange;
    theme.warning_foreground = LIGHT.on_accent;
    theme.ring = LIGHT.accent;
    theme.selection = LIGHT.accent_weak;
    theme.shadow = Color::hex(0x17171A).alpha(0.08);
    theme.scrim = Color::hex(0x17171A).alpha(0.24);
    theme.tooltip = LIGHT.toast;
    theme.tooltip_foreground = Color::hex(0xF5F5F7);
    theme.font_size = 13.0;
    theme.font_size_sm = 11.5;
    theme.font_size_heading = 14.0;
    theme.font_size_title = 21.0;
    theme.text_scale = 1.0;
    theme.radius_sm = 6.0;
    theme.radius = 8.0;
    theme.radius_lg = 12.0;
    theme.control_height_sm = 26.0;
    theme.control_height = 30.0;
    theme.control_height_lg = 36.0;
    theme.row_height = ROW_H;
    theme.spacing = 10.0;
    theme.motion = 0.12;
    theme.disabled_opacity = 0.5;
    theme
}

/// 暗色主题：同一套 token，仅色值换暗色 palette。
pub fn dark() -> Theme {
    let mut theme = Theme::dark().with_base_color(BaseColor::Neutral);
    theme.background = DARK.bg;
    theme.foreground = DARK.text;
    theme.surface = DARK.surface;
    theme.muted = DARK.inset;
    theme.muted_foreground = DARK.text3;
    theme.border = DARK.line;
    theme.border_strong = DARK.line_strong;
    theme.accent = DARK.accent;
    theme.accent_hover = Color::hex(0x5B9DFF);
    theme.accent_active = Color::hex(0x2E7BEE);
    theme.accent_foreground = Color::hex(0x0B1526);
    theme.secondary = DARK.inset;
    theme.secondary_foreground = DARK.text;
    theme.danger = DARK.red;
    theme.danger_foreground = Color::hex(0x1B0B0A);
    theme.success = DARK.green;
    theme.success_foreground = Color::hex(0x07150E);
    theme.warning = DARK.orange;
    theme.warning_foreground = Color::hex(0x1B1204);
    theme.ring = DARK.accent;
    theme.selection = DARK.accent_weak;
    theme.shadow = Color::hex(0x000000).alpha(0.35);
    theme.scrim = Color::hex(0x000000).alpha(0.45);
    theme.tooltip = DARK.toast;
    theme.tooltip_foreground = DARK.text;
    theme.font_size = light().font_size;
    theme.font_size_sm = light().font_size_sm;
    theme.font_size_heading = light().font_size_heading;
    theme.font_size_title = light().font_size_title;
    theme.text_scale = 1.0;
    theme.radius_sm = light().radius_sm;
    theme.radius = light().radius;
    theme.radius_lg = light().radius_lg;
    theme.control_height_sm = light().control_height_sm;
    theme.control_height = light().control_height;
    theme.control_height_lg = light().control_height_lg;
    theme.row_height = ROW_H;
    theme.spacing = 10.0;
    theme.motion = 0.12;
    theme.disabled_opacity = 0.5;
    theme
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn float_and_source_colors_follow_theme() {
        set_dark(false);
        let light_bg = float_bg();
        let light_gitlab = source_tint("gitlab");
        let light_zentao = source_tint("zentao");
        assert_ne!(light_gitlab, light_zentao, "不同来源要能靠颜色区分");
        assert_ne!(light_gitlab, source_tint("other"), "未知来源回落中性灰");
        let badge = source_tint_bg("gitlab");
        assert!(badge.a > 0.0 && badge.a < 1.0, "徽标底色是半透明淡底");

        set_dark(true);
        assert_ne!(float_bg(), light_bg, "暗色窗口底要单独给");
        assert_ne!(source_tint("gitlab"), light_gitlab, "暗色下品牌色提亮");
        assert_eq!(float_card(), palette().surface);

        // 复位：同线程后续用例仍按浅色断言。
        set_dark(false);
    }
}

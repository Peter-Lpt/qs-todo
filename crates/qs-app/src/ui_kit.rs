//! 设计稿 A 的组合件：卡片、发丝线、圆环/进度、导航行、徽标、空态。
//!
//! 这里只做「无状态 + 设计 token」的拼装；数据与命令留在 `app.rs`。

use cpui::{
    Color, Container, FontWeight, IconName, Path, Rect, Response, Sizing, StrokeStyle, Style, Ui,
};

use crate::theme;

/// 发丝线（设计里 `.row+.row::after` 与卡片内分隔）。
pub fn hairline(ui: &mut Ui<'_>) {
    ui.separator();
}

/// 6px 以内的实心圆点（状态点/优先级点）。
pub fn dot(ui: &mut Ui<'_>, color: Color, size: f32) {
    let radius = size / 2.0;
    // painter 的 circle 是描边（width=0 不可见），用半径一半的短描边填成实心圆。
    ui.canvas(size, size)
        .paint(move |p| p.circle((radius, radius), radius / 2.0, radius, color));
}

/// 今日完成度圆环：轨道 + 蓝色弧（设计 `.ring`，40×40，stroke 3）。
pub fn ring(ui: &mut Ui<'_>, done: u32, total: u32) {
    let fraction = if total == 0 {
        0.0
    } else {
        (done as f32 / total as f32).clamp(0.0, 1.0)
    };
    ui.canvas(40.0, 40.0).paint(move |p| {
        let (w, h) = p.size();
        let center = (w / 2.0, h / 2.0);
        let radius = (w.min(h) - 4.0) / 2.0;
        let track = p.theme().muted;
        let accent = p.theme().accent;
        p.circle(center, radius, 3.0, track);
        if fraction <= 0.0 {
            return;
        }
        let mut path = Path::new();
        let start = -std::f32::consts::FRAC_PI_2;
        let sweep = std::f32::consts::TAU * fraction;
        let steps = (48.0 * fraction).max(4.0) as usize;
        for step in 0..=steps {
            let angle = start + sweep * (step as f32 / steps as f32);
            let (x, y) = (
                center.0 + radius * angle.cos(),
                center.1 + radius * angle.sin(),
            );
            if step == 0 {
                path.move_to(x, y);
            } else {
                path.line_to(x, y);
            }
        }
        p.stroke_path(&path, StrokeStyle::new(3.0), accent);
    });
}

/// 不定进度条：一段绿条来回扫（执行中但无进度数据时）。
pub fn indeterminate(ui: &mut Ui<'_>, phase: f32, color: Color, height: f32) {
    ui.canvas(Sizing::FILL, height).paint(move |p| {
        let (w, h) = p.size();
        let track = p.theme().muted;
        p.rounded(Rect::new(0.0, 0.0, w, h), h / 2.0, track);
        let segment = (w * 0.3).max(h * 2.0);
        let cycle = (phase * 0.55).rem_euclid(2.0);
        let ping = if cycle > 1.0 { 2.0 - cycle } else { cycle };
        let x = ping * (w - segment).max(0.0);
        p.rounded(Rect::new(x, 0.0, segment, h), h / 2.0, color);
    });
}

/// 单层卡片：白底 + 1px 发丝边 + 12px 圆角，无阴影（设计 `.card`）。
pub fn card<'u, 'a>(ui: &'u mut Ui<'a>) -> Container<'u, 'a> {
    ui.container(
        Style::column()
            .w_fill()
            .bg(theme::surface())
            .border(1.0, theme::line())
            .rounded(12.0),
    )
}

/// 卡片头（设计 `.ch`，40px 高，小号大写字距标签）。
pub fn card_head(ui: &mut Ui<'_>, title: &str) {
    ui.container(Style::row().h(40.0).px(16.0).gap(8.0).items_center())
        .children(|ui| section_label(ui, title));
}

/// 组头/卡头共用的小号标签文字。
pub fn section_label(ui: &mut Ui<'_>, text: &str) {
    ui.text(text)
        .text_size(10.5)
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(theme::text3());
}

/// 小徽标（设计 `.chip` / `.tag`）：18 高、4 圆角、无边框。
pub fn chip(ui: &mut Ui<'_>, text: &str, fg: Color, bg: Color) {
    ui.container(
        Style::row()
            .h(18.0)
            .px(6.0)
            .rounded(4.0)
            .bg(bg)
            .items_center(),
    )
    .children(|ui| {
        // 窄窗里 chip 可能被挤到很小，单行截断，别让「拉取」竖着排。
        ui.text(text).text_size(10.5).text_color(fg).truncate();
    });
}

/// 图标按钮（28×28，hover 出血底）。
pub fn icon_button(ui: &mut Ui<'_>, icon: IconName, tooltip: &str) -> Response {
    ui.button("")
        .icon(icon)
        .icon_only()
        .small()
        .ghost()
        .tooltip(tooltip)
        .response()
}

/// 左导航一行：图标 + 名称 + 计数；选中白底描边、图标 accent。
pub fn nav_row(
    ui: &mut Ui<'_>,
    icon: IconName,
    label: &str,
    count: Option<usize>,
    selected: bool,
) -> Response {
    ui.row()
        .w_fill()
        .h(32.0)
        .px(10.0)
        .gap(10.0)
        .items_center()
        .rounded(8.0)
        .when(selected, |style| {
            style.bg(theme::surface()).border(1.0, theme::line())
        })
        .hover(|style| style.bg(theme::hover()))
        .children_with_response(|ui| {
            ui.icon(icon).size(16.0).text_color(if selected {
                theme::accent()
            } else {
                theme::text3()
            });
            ui.text(label)
                .text_size(13.0)
                .text_color(if selected {
                    theme::text()
                } else {
                    theme::text2()
                })
                .when(selected, |text| text.font_weight(FontWeight::SEMIBOLD));
            ui.spacer();
            match count {
                Some(count) if count > 0 => {
                    ui.text(count.to_string())
                        .text_size(11.0)
                        .text_color(theme::text3());
                }
                _ => {
                    ui.text("").text_size(11.0);
                }
            }
        })
        .1
}

/// 右栏统计行（设计 `.stat`，26px 高）：色点 + 名称 + 值。
pub fn stat_row(ui: &mut Ui<'_>, color: Color, label: &str, value: &str) {
    ui.container(
        Style::row()
            .w_fill()
            .h(26.0)
            .px(16.0)
            .gap(8.0)
            .items_center(),
    )
    .children(|ui| {
        dot(ui, color, 5.0);
        ui.text(label).text_size(12.0).text_color(theme::text2());
        ui.spacer();
        ui.text(value)
            .text_size(12.5)
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(theme::text());
    });
}

/// 「标签 → 值」行（设计 `.kv`），`first=false` 时画上边发丝线。
pub fn kv_row(ui: &mut Ui<'_>, key: &str, value: &str, first: bool) {
    kv_row_padded(ui, key, value, first, 16.0);
}

/// 已自带左右内边距的容器（详情面板）里用这个版本，避免 16px 双重缩进。
pub fn kv_row_flush(ui: &mut Ui<'_>, key: &str, value: &str, first: bool) {
    kv_row_padded(ui, key, value, first, 0.0);
}

fn kv_row_padded(ui: &mut Ui<'_>, key: &str, value: &str, first: bool, pad: f32) {
    ui.column().w_fill().children(|ui| {
        if !first {
            hairline(ui);
        }
        ui.container(
            Style::row()
                .w_fill()
                .min_h(34.0)
                .px(pad)
                .gap(10.0)
                .items_center(),
        )
        .children(|ui| {
            // 标签列定宽：不定宽时 spacer 会把它压到只剩一个字，长值导致标签竖排换行。
            ui.text(key)
                .text_size(12.0)
                .text_color(theme::text3())
                .w(60.0)
                .truncate();
            ui.spacer();
            ui.text(value)
                .text_size(11.5)
                .text_color(theme::text())
                .truncate();
        });
    });
}

/// 居中空态：图标 + 标题 + 说明。
pub fn empty_state(ui: &mut Ui<'_>, icon: IconName, title: &str, description: &str) {
    ui.container(Style::column().w_fill().py(44.0).gap(8.0).items_center())
        .children(|ui| {
            ui.icon(icon).size(22.0).text_color(theme::text3());
            ui.text(title).text_size(13.0).text_color(theme::text2());
            ui.text(description)
                .text_size(11.5)
                .text_color(theme::text3());
        });
}

/// 可点击的统计行（点「待分诊」跳到消息页）；返回是否被点击。
pub fn stat_row_clickable(ui: &mut Ui<'_>, color: Color, label: &str, value: &str) -> bool {
    let (_, response) = ui
        .row()
        .w_fill()
        .h(26.0)
        .px(16.0)
        .gap(8.0)
        .items_center()
        .rounded(6.0)
        .hover(|style| style.bg(theme::hover()))
        .children_with_response(|ui| {
            dot(ui, color, 5.0);
            ui.text(label).text_size(12.0).text_color(theme::text2());
            ui.spacer();
            ui.text(value)
                .text_size(12.5)
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme::text());
        });
    response.clicked()
}

// ---------- 来源映射（悬浮窗 / 消息页 / 今日页共用一套，避免多处漂移） ----------

/// 来源色/图标分组的粗粒度 kind：`gitlab` / `zentao` / `pif` / `wps` / `script` / `other`。
///
/// 先看 `:` 前缀（集成 id 形如 `zentao:main`），再退回整串 contains（旧数据只有 `source` 名）。
pub fn source_kind_of(source_id: &str) -> &'static str {
    let id = source_id.trim().to_ascii_lowercase();
    if id.is_empty() {
        return "other";
    }
    let head = id.split(':').next().unwrap_or_default();
    let starts = |names: &[&str]| names.iter().any(|name| head.starts_with(name));
    let holds = |names: &[&str]| names.iter().any(|name| id.contains(name));
    if starts(&["zentao"]) || holds(&["zentao"]) {
        "zentao"
    } else if starts(&["gitlab"]) || holds(&["gitlab"]) {
        "gitlab"
    } else if starts(&["pif", "aws"]) || holds(&["pif", "aws"]) {
        "pif"
    } else if starts(&["wps"]) || holds(&["wps"]) {
        "wps"
    } else if starts(&["script", "cron"]) || holds(&["script", "cron"]) {
        "script"
    } else {
        "other"
    }
}

/// 来源图标：`override_name`（来自 `settings.source_icons`）命中就用它，否则按 kind 用内置映射。
pub fn source_icon(source_id: &str, override_name: Option<&str>) -> IconName {
    if let Some(icon) = override_name.and_then(icon_by_name) {
        return icon;
    }
    match source_kind_of(source_id) {
        "gitlab" => IconName::GitBranch,
        "zentao" => IconName::Bug,
        "pif" => IconName::Cloud,
        "wps" => IconName::Table,
        "script" => IconName::Terminal,
        _ => IconName::Inbox,
    }
}

/// 来源品牌色（gitlab 橙 / zentao 蓝 / pif 紫 / wps 绿 / 其它灰）。
pub fn source_tint(source_id: &str) -> Color {
    theme::source_tint(source_kind_of(source_id))
}

/// 来源色的淡底（icon 底片 / `#编号` 徽标底）。
pub fn source_tint_bg(source_id: &str) -> Color {
    theme::source_tint_bg(source_kind_of(source_id))
}

/// 按 `IconName::name()` 反查图标（设置页把用户选的图标名存成字符串，这里还原）。
pub fn icon_by_name(name: &str) -> Option<IconName> {
    let name = name.trim();
    if name.is_empty() {
        return None;
    }
    IconName::ALL
        .iter()
        .copied()
        .find(|icon| icon.name() == name)
}

/// 设置页图标选择网格的精选列表（覆盖来源/文件/开发等常用语义，约 28 个）。
pub fn icons_for_picker() -> Vec<IconName> {
    vec![
        IconName::Bug,
        IconName::Cloud,
        IconName::Table,
        IconName::Terminal,
        IconName::GitBranch,
        IconName::SquareCheck,
        IconName::Tag,
        IconName::Inbox,
        IconName::Alert,
        IconName::Info,
        IconName::Clock,
        IconName::Calendar,
        IconName::Flame,
        IconName::Star,
        IconName::Link,
        IconName::ExternalLink,
        IconName::FileText,
        IconName::Folder,
        IconName::Database,
        IconName::Server,
        IconName::Monitor,
        IconName::Cpu,
        IconName::Wrench,
        IconName::Rocket,
        IconName::Zap,
        IconName::Bell,
        IconName::Mail,
        IconName::MessageSquare,
    ]
}

/// 标签小 chip（比状态 chip 更淡，避免和来源色抢视线）。
pub fn tag_chip(ui: &mut Ui<'_>, text: &str) {
    chip(ui, text, theme::text2(), theme::inset());
}

/// 可选标签 chip 的状态：未选 / 部分选中（批量混合）/ 已选。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TagPickState {
    Off,
    Mixed,
    On,
}

/// 可点的标签挑选 chip：点一下加/去掉；On 带勾、Mixed 带横线，Off 保持淡底。
pub fn tag_pick_chip(ui: &mut Ui<'_>, text: &str, state: TagPickState) -> Response {
    let (fg, bg) = match state {
        TagPickState::Off => (theme::text2(), theme::inset()),
        TagPickState::On | TagPickState::Mixed => (theme::accent(), theme::accent_weak()),
    };
    let (_, response) = ui
        .container(
            Style::row()
                .h(22.0)
                .px(7.0)
                .gap(4.0)
                .rounded(5.0)
                .bg(bg)
                .items_center(),
        )
        .hover(|style| {
            style.bg(if state == TagPickState::Off {
                theme::hover()
            } else {
                theme::accent_weak()
            })
        })
        .children_with_response(|ui| {
            match state {
                TagPickState::On => {
                    ui.icon(IconName::Check).size(10.0).text_color(fg);
                }
                TagPickState::Mixed => {
                    ui.icon(IconName::Minus).size(10.0).text_color(fg);
                }
                TagPickState::Off => {}
            }
            ui.text(text).text_size(10.5).text_color(fg).truncate();
        });
    if response.hovered() {
        ui.set_cursor(cpui::CursorIcon::Pointer);
    }
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn icon_by_name_matches_exact_name_only() {
        assert_eq!(icon_by_name("Bug"), Some(IconName::Bug));
        assert_eq!(icon_by_name(" GitBranch "), Some(IconName::GitBranch));
        assert_eq!(
            icon_by_name("bug"),
            None,
            "大小写不宽容，按 name() 精确匹配"
        );
        assert_eq!(icon_by_name(""), None);
        assert_eq!(icon_by_name("NoSuchIcon"), None);
    }

    #[test]
    fn icons_for_picker_are_valid_unique_and_cover_sources() {
        let icons = icons_for_picker();
        assert!(icons.len() >= 24, "精选列表至少 24 个");
        for (index, icon) in icons.iter().enumerate() {
            assert_eq!(icon_by_name(icon.name()), Some(*icon), "{icon:?}");
            assert!(!icons[..index].contains(icon), "重复图标 {:?}", icon.name());
        }
        for required in [
            IconName::Bug,
            IconName::Cloud,
            IconName::Table,
            IconName::Terminal,
            IconName::GitBranch,
            IconName::SquareCheck,
        ] {
            assert!(icons.contains(&required), "{required:?} 必须在精选列表里");
        }
    }

    #[test]
    fn source_kind_uses_prefix_then_contains() {
        assert_eq!(source_kind_of("gitlab:main"), "gitlab");
        assert_eq!(source_kind_of("zentao:main"), "zentao");
        assert_eq!(source_kind_of("zentao"), "zentao");
        assert_eq!(source_kind_of("pif:main"), "pif");
        assert_eq!(source_kind_of("aws:main"), "pif");
        assert_eq!(source_kind_of("wps:main"), "wps");
        assert_eq!(source_kind_of("script:daily"), "script");
        assert_eq!(source_kind_of("ZENTAO:MAIN"), "zentao", "大小写宽容");
        assert_eq!(source_kind_of(""), "other");
        assert_eq!(source_kind_of("unknown"), "other");
        assert_eq!(source_kind_of("my-gitlab-sync"), "gitlab", "旧数据无冒号");
    }

    #[test]
    fn source_icon_prefers_override_and_falls_back() {
        assert_eq!(source_icon("gitlab:main", None), IconName::GitBranch);
        assert_eq!(source_icon("zentao:main", None), IconName::Bug);
        assert_eq!(source_icon("pif:main", None), IconName::Cloud);
        assert_eq!(source_icon("wps:main", None), IconName::Table);
        assert_eq!(source_icon("script:daily", None), IconName::Terminal);
        assert_eq!(source_icon("", None), IconName::Inbox);
        assert_eq!(
            source_icon("zentao:main", Some("Bug")),
            IconName::Bug,
            "覆盖命中直接用"
        );
        assert_eq!(
            source_icon("zentao:main", Some("Rocket")),
            IconName::Rocket,
            "覆盖可以换成任意已存在图标"
        );
        assert_eq!(
            source_icon("zentao:main", Some("NoSuchIcon")),
            IconName::Bug,
            "非法覆盖回落内置映射"
        );
    }

    #[test]
    fn source_tints_differ_by_source() {
        assert_ne!(source_tint("gitlab:main"), source_tint("zentao:main"));
        assert_eq!(
            source_tint("unknown"),
            source_tint(""),
            "未知来源统一中性色"
        );
        let badge = source_tint_bg("gitlab:main");
        assert!(badge.a > 0.0 && badge.a < 1.0);
    }
}

//! GUI 设置持久化：`gui.json`（不受服务端管辖的本地偏好）。
//!
//! 仓库未引 serde derive，统一手写 `serde_json::Value` 读写；读取逐字段容错：
//! 文件缺失 / JSON 损坏 / 字段类型或取值非法，都只让该字段回落默认值，不 panic。
//!
//! 路径与 qs-serve 同款约定：`QS_DATA_DIR` 优先，否则 `$HOME/.qs-todo`；
//! HOME 也缺失时退回系统临时目录（只保证能写，不保证长期保存）。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};

/// 配置文件版本号，写在 JSON 里便于以后迁移；读取时不校验。
pub const VERSION: &str = "qs.gui_settings.v1";

/// 悬浮窗尺寸上下限：与 `float` 模块的 `min_size` 保持一致（存盘前 clamp）。
pub const FLOAT_MIN_WIDTH: f32 = 200.0;
pub const FLOAT_MIN_HEIGHT: f32 = 48.0;
pub const FLOAT_MAX_WIDTH: f32 = 900.0;
pub const FLOAT_MAX_HEIGHT: f32 = 700.0;

/// 主题偏好。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ThemeChoice {
    #[default]
    System,
    Light,
    Dark,
}

impl ThemeChoice {
    pub fn as_str(self) -> &'static str {
        match self {
            ThemeChoice::System => "system",
            ThemeChoice::Light => "light",
            ThemeChoice::Dark => "dark",
        }
    }

    /// 未知取值回落默认（System）。
    pub fn parse(value: &str) -> Self {
        match value {
            "light" => ThemeChoice::Light,
            "dark" => ThemeChoice::Dark,
            _ => ThemeChoice::System,
        }
    }
}

/// 新任务默认截止。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DefaultDue {
    #[default]
    None,
    Today,
    Tomorrow,
}

impl DefaultDue {
    pub fn as_str(self) -> &'static str {
        match self {
            DefaultDue::None => "none",
            DefaultDue::Today => "today",
            DefaultDue::Tomorrow => "tomorrow",
        }
    }

    /// 未知取值回落默认（None：不设截止）。
    pub fn parse(value: &str) -> Self {
        match value {
            "today" => DefaultDue::Today,
            "tomorrow" => DefaultDue::Tomorrow,
            _ => DefaultDue::None,
        }
    }
}

/// 悬浮窗默认形态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FloatMode {
    Compact,
    #[default]
    Card,
    Panel,
}

impl FloatMode {
    pub fn as_str(self) -> &'static str {
        match self {
            FloatMode::Compact => "compact",
            FloatMode::Card => "card",
            FloatMode::Panel => "panel",
        }
    }

    /// 未知取值回落默认（Card）。
    pub fn parse(value: &str) -> Self {
        match value {
            "compact" => FloatMode::Compact,
            "panel" => FloatMode::Panel,
            _ => FloatMode::Card,
        }
    }
}

/// 悬浮窗数据范围：全部 / 工作（有分组）/ 个人（无分组）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FloatScope {
    #[default]
    All,
    Work,
    Personal,
}

impl FloatScope {
    pub fn as_str(self) -> &'static str {
        match self {
            FloatScope::All => "all",
            FloatScope::Work => "work",
            FloatScope::Personal => "personal",
        }
    }

    /// 未知取值回落默认（All）。
    pub fn parse(value: &str) -> Self {
        match value.trim().to_ascii_lowercase().as_str() {
            "work" => FloatScope::Work,
            "personal" => FloatScope::Personal,
            _ => FloatScope::All,
        }
    }

    /// 中文短标签（悬浮窗范围 chip / 设置页 select 共用）。
    pub fn label(self) -> &'static str {
        match self {
            FloatScope::All => "全部",
            FloatScope::Work => "工作",
            FloatScope::Personal => "个人",
        }
    }

    /// 按范围判断任务归属：`Work` = 有分组，`Personal` = 无分组，`All` 都算。
    pub fn accepts(self, item: &crate::client::TaskItem) -> bool {
        match self {
            FloatScope::All => true,
            FloatScope::Work => item.group_id.is_some(),
            FloatScope::Personal => item.group_id.is_none(),
        }
    }
}

/// 今日列表排序方式：手动（默认）/ 按来源创建时间新→旧 / 旧→新。
///
/// 按时间排序只是「换一种看法的投影」，不动 `tasks.sort`；切回手动时由 GUI 把当前
/// 展示顺序整段写回 `task.reorder`，所以「取消排序」不会跳回老顺序。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SortMode {
    #[default]
    Manual,
    CreatedDesc,
    CreatedAsc,
}

impl SortMode {
    pub fn as_str(self) -> &'static str {
        match self {
            SortMode::Manual => "manual",
            SortMode::CreatedDesc => "created_desc",
            SortMode::CreatedAsc => "created_asc",
        }
    }

    /// 未知取值回落默认（手动）。
    pub fn parse(value: &str) -> Self {
        match value.trim().to_ascii_lowercase().as_str() {
            "created_desc" => SortMode::CreatedDesc,
            "created_asc" => SortMode::CreatedAsc,
            _ => SortMode::Manual,
        }
    }

    /// 中文短标签（排序 chips 共用）。
    pub fn label(self) -> &'static str {
        match self {
            SortMode::Manual => "手动",
            SortMode::CreatedDesc => "创建↓",
            SortMode::CreatedAsc => "创建↑",
        }
    }

    /// 是否按时间排序（此时列表不可拖拽，避免和手动序打架）。
    pub fn by_time(self) -> bool {
        self != SortMode::Manual
    }
}

/// 本地 GUI 偏好。字段语义见各字段注释。
///
/// 只派生 `PartialEq`（不派生 `Eq`）：悬浮窗尺寸是 `f32`，逐帧比较无需全序。
#[derive(Debug, Clone, PartialEq)]
pub struct GuiSettings {
    /// 主题：跟随系统 / 亮 / 暗。
    pub theme: ThemeChoice,
    /// 新任务默认优先级 "P0".."P3"；`None` = 不设。
    pub default_priority: Option<String>,
    /// 新任务默认截止（默认不设：手输回车即建，不逼用户选日期）。
    pub default_due: DefaultDue,
    /// 新任务默认分组（分组名）；`None` = 不设。
    /// 已废弃：新建弹窗移除后没有入口，保留解析只为兼容旧 gui.json（不再写回界面）。
    pub default_group: Option<String>,
    /// 是否显示悬浮窗。
    pub float_enabled: bool,
    /// 悬浮窗形态：仅为兼容旧 `gui.json` 保留解析，GUI 已改为自由尺寸（不再读写语义）。
    pub float_mode: FloatMode,
    /// 悬浮窗上次宽度（逻辑像素）；`None` = 用默认尺寸。与 `float_height` 同时存在才生效。
    pub float_width: Option<f32>,
    /// 悬浮窗上次高度（逻辑像素）；`None` = 用默认尺寸。
    pub float_height: Option<f32>,
    /// 悬浮窗数据范围（全部/工作/个人）；只影响悬浮窗展示，不改服务端数据。
    pub float_scope: FloatScope,
    /// 来源 id → 图标名覆盖（icon 名取自 `cpui::IconName`；空表 = 用内置映射）。
    pub source_icons: BTreeMap<String, String>,
    /// 来源 id → 分诊转待办时是否带「今日」截止（默认不带；只影响 GUI 分诊，不改服务端配置）。
    pub triage_today: BTreeMap<String, bool>,
    /// 来源 id → 新消息是否直接进待办（跳过待分诊；默认禅道系开、其余关）。
    pub auto_todo: BTreeMap<String, bool>,
    /// 今日列表排序方式（手动 / 来源创建时间升降序）。
    pub sort_mode: SortMode,
    /// Dock 角标是否显示未完成数。
    pub dock_badge: bool,
}

impl Default for GuiSettings {
    fn default() -> Self {
        GuiSettings {
            theme: ThemeChoice::System,
            default_priority: None,
            default_due: DefaultDue::None,
            default_group: None,
            float_enabled: true,
            float_mode: FloatMode::Card,
            float_width: None,
            float_height: None,
            float_scope: FloatScope::All,
            source_icons: BTreeMap::new(),
            triage_today: BTreeMap::new(),
            auto_todo: BTreeMap::new(),
            sort_mode: SortMode::Manual,
            dock_badge: true,
        }
    }
}

impl GuiSettings {
    /// 配置文件路径：`<data_dir>/gui.json`。
    pub fn path() -> PathBuf {
        data_dir().join("gui.json")
    }

    /// 读取配置；任何异常都返回默认值。
    pub fn load() -> GuiSettings {
        GuiSettings::load_from(&GuiSettings::path())
    }

    /// 写入配置（自动建父目录）。
    pub fn save(&self) -> std::io::Result<()> {
        self.save_to(&GuiSettings::path())
    }

    /// 从指定路径读取，便于测试。
    pub fn load_from(path: &Path) -> GuiSettings {
        let Ok(text) = std::fs::read_to_string(path) else {
            return GuiSettings::default();
        };
        match serde_json::from_str::<Value>(&text) {
            Ok(value) => GuiSettings::from_json(&value),
            Err(_) => GuiSettings::default(),
        }
    }

    /// 写到指定路径（自动建父目录），便于测试。
    pub fn save_to(&self, path: &Path) -> std::io::Result<()> {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)?;
        }
        let mut text =
            serde_json::to_string_pretty(&self.to_json()).map_err(std::io::Error::other)?;
        text.push('\n');
        std::fs::write(path, text)
    }

    /// 序列化成 `qs.gui_settings.v1` 形态。
    pub fn to_json(&self) -> Value {
        json!({
            "version": VERSION,
            "theme": self.theme.as_str(),
            "default_priority": self.default_priority,
            "default_due": self.default_due.as_str(),
            "default_group": self.default_group,
            "float_enabled": self.float_enabled,
            "float_mode": self.float_mode.as_str(),
            "float_width": self.float_width,
            "float_height": self.float_height,
            "float_scope": self.float_scope.as_str(),
            "sort_mode": self.sort_mode.as_str(),
            "source_icons": self.source_icons,
            "triage_today": self.triage_today,
            "auto_todo": self.auto_todo,
            "dock_badge": self.dock_badge,
        })
    }

    /// 从任意 JSON 反序列化；非对象 / 缺字段 / 非法字段逐项回默认，未知键忽略。
    pub fn from_json(value: &Value) -> GuiSettings {
        let default = GuiSettings::default();
        let Some(map) = value.as_object() else {
            return default;
        };
        GuiSettings {
            theme: parse_enum(map, "theme", ThemeChoice::parse).unwrap_or(default.theme),
            default_priority: map.get("default_priority").and_then(parse_priority),
            default_due: parse_enum(map, "default_due", DefaultDue::parse)
                .unwrap_or(default.default_due),
            default_group: map.get("default_group").and_then(parse_group),
            float_enabled: parse_bool(map, "float_enabled").unwrap_or(default.float_enabled),
            float_mode: parse_enum(map, "float_mode", FloatMode::parse)
                .unwrap_or(default.float_mode),
            float_width: parse_dimension(map.get("float_width"), FLOAT_MIN_WIDTH, FLOAT_MAX_WIDTH),
            float_height: parse_dimension(
                map.get("float_height"),
                FLOAT_MIN_HEIGHT,
                FLOAT_MAX_HEIGHT,
            ),
            float_scope: parse_enum(map, "float_scope", FloatScope::parse)
                .unwrap_or(default.float_scope),
            sort_mode: parse_enum(map, "sort_mode", SortMode::parse).unwrap_or(default.sort_mode),
            source_icons: parse_source_icons(map.get("source_icons")),
            triage_today: parse_triage_today(map.get("triage_today")),
            auto_todo: parse_auto_todo(map.get("auto_todo")),
            dock_badge: parse_bool(map, "dock_badge").unwrap_or(default.dock_badge),
        }
    }

    /// 悬浮窗尺寸：宽高都记录过才返回（只记录一半视为未设置）。
    pub fn float_size(&self) -> Option<(f32, f32)> {
        Some((self.float_width?, self.float_height?))
    }

    /// 记录悬浮窗尺寸；写入前按 bounds clamp，非法值忽略。
    pub fn set_float_size(&mut self, width: f32, height: f32) {
        if let Some(width) = clamp_dimension(width, FLOAT_MIN_WIDTH, FLOAT_MAX_WIDTH) {
            self.float_width = Some(width);
        }
        if let Some(height) = clamp_dimension(height, FLOAT_MIN_HEIGHT, FLOAT_MAX_HEIGHT) {
            self.float_height = Some(height);
        }
    }

    /// 新消息是否直接进待办：显式配置优先；没配过时禅道系（source 含 zentao）默认开。
    pub fn auto_todo_for(&self, source_id: Option<&str>) -> bool {
        let Some(id) = source_id.map(str::trim).filter(|id| !id.is_empty()) else {
            return false;
        };
        self.auto_todo
            .get(id)
            .copied()
            .unwrap_or_else(|| id.to_ascii_lowercase().contains("zentao"))
    }

    /// 分诊转待办时该来源是否带今日截止（未配置 = 不带，符合「来源任务默认不设截止」）。
    pub fn triage_today_for(&self, source_id: Option<&str>) -> bool {
        source_id
            .and_then(|id| self.triage_today.get(id.trim()))
            .copied()
            .unwrap_or(false)
    }

    /// 设置某来源的分诊截止偏好；`false` 时删键（保持 gui.json 干净）。
    pub fn set_triage_today(&mut self, source_id: &str, enabled: bool) {
        let source_id = source_id.trim();
        if source_id.is_empty() {
            return;
        }
        if enabled {
            self.triage_today.insert(source_id.to_owned(), true);
        } else {
            self.triage_today.remove(source_id);
        }
    }

    /// 来源图标的用户覆盖名（`source_icons` 里没有则 `None`，调用方回落内置映射）。
    pub fn source_icon_name(&self, source_id: &str) -> Option<&str> {
        self.source_icons
            .get(source_id.trim())
            .map(String::as_str)
            .filter(|name| !name.is_empty())
    }

    /// 设置/清除某个来源的图标覆盖：`None` 或空白 = 删除（回落内置映射）。
    pub fn set_source_icon(&mut self, source_id: &str, icon_name: Option<&str>) {
        let source_id = source_id.trim();
        if source_id.is_empty() {
            return;
        }
        match icon_name.map(str::trim).filter(|name| !name.is_empty()) {
            Some(name) => {
                self.source_icons
                    .insert(source_id.to_owned(), name.to_owned());
            }
            None => {
                self.source_icons.remove(source_id);
            }
        }
    }
}

/// 数据目录：`QS_DATA_DIR` > `$HOME/.qs-todo` > 系统临时目录。
///
/// `qs-serve` 侧有一份同口径实现（`qs_serve::default_data_dir`）；GUI 不依赖 serve，故各留一份。
fn data_dir() -> PathBuf {
    if let Some(dir) = env_non_empty("QS_DATA_DIR") {
        return PathBuf::from(dir);
    }
    if let Some(home) = env_non_empty("HOME") {
        return PathBuf::from(home).join(".qs-todo");
    }
    std::env::temp_dir()
}

fn env_non_empty(key: &str) -> Option<String> {
    std::env::var(key).ok().filter(|value| !value.is_empty())
}

fn parse_enum<T>(map: &Map<String, Value>, key: &str, parse: fn(&str) -> T) -> Option<T> {
    map.get(key).and_then(Value::as_str).map(parse)
}

fn parse_bool(map: &Map<String, Value>, key: &str) -> Option<bool> {
    map.get(key).and_then(Value::as_bool)
}

/// 读一个尺寸字段：只认有限数，越界按 bounds clamp（不是丢弃，避免旧文件尺寸被忽略）。
fn parse_dimension(value: Option<&Value>, min: f32, max: f32) -> Option<f32> {
    clamp_dimension(value?.as_f64()? as f32, min, max)
}

/// clamp 到 `[min, max]`；非有限值（NaN/∞）返回 `None`。
fn clamp_dimension(value: f32, min: f32, max: f32) -> Option<f32> {
    value.is_finite().then(|| value.clamp(min, max))
}

/// 只认 "P0".."P3"（大小写/首尾空格宽容），其余一律视为未设置。
fn parse_priority(value: &Value) -> Option<String> {
    let text = value.as_str()?.trim().to_ascii_uppercase();
    matches!(text.as_str(), "P0" | "P1" | "P2" | "P3").then_some(text)
}

/// 分组名：非空字符串；空串视为未设置。
fn parse_group(value: &Value) -> Option<String> {
    let text = value.as_str()?.trim();
    (!text.is_empty()).then(|| text.to_owned())
}

/// 分诊截止偏好表：只收「非空来源 id → bool」，其余键值忽略。
fn parse_triage_today(value: Option<&Value>) -> BTreeMap<String, bool> {
    let Some(map) = value.and_then(Value::as_object) else {
        return BTreeMap::new();
    };
    map.iter()
        .filter_map(|(source, enabled)| {
            let source = source.trim();
            let enabled = enabled.as_bool()?;
            (!source.is_empty() && enabled).then(|| (source.to_owned(), true))
        })
        .collect()
}

/// 「新消息直接进待办」：真/假都要留（假是用户对禅道显式关掉，不能被默认值盖回去）。
fn parse_auto_todo(value: Option<&Value>) -> BTreeMap<String, bool> {
    let Some(map) = value.and_then(Value::as_object) else {
        return BTreeMap::new();
    };
    map.iter()
        .filter_map(|(source, enabled)| {
            let source = source.trim();
            (!source.is_empty()).then(|| (source.to_owned(), enabled.as_bool().unwrap_or(false)))
        })
        .collect()
}

/// 来源图标覆盖表：只收「非空字符串 → 非空字符串」，其余键值忽略（损坏文件不整表丢）。
fn parse_source_icons(value: Option<&Value>) -> BTreeMap<String, String> {
    let Some(map) = value.and_then(Value::as_object) else {
        return BTreeMap::new();
    };
    map.iter()
        .filter_map(|(source, icon)| {
            let source = source.trim();
            let icon = icon.as_str()?.trim();
            (!source.is_empty() && !icon.is_empty()).then(|| (source.to_owned(), icon.to_owned()))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn temp_file(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("qs-gui-test-{}-{tag}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir.join("gui.json")
    }

    fn cleanup(path: &Path) {
        if let Some(dir) = path.parent() {
            let _ = fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn defaults_match_spec() {
        let settings = GuiSettings::default();
        assert_eq!(settings.theme, ThemeChoice::System);
        assert_eq!(settings.default_priority, None);
        assert_eq!(settings.default_due, DefaultDue::None);
        assert_eq!(settings.default_group, None);
        assert!(settings.float_enabled);
        assert_eq!(settings.float_mode, FloatMode::Card);
        assert_eq!(settings.float_width, None);
        assert_eq!(settings.float_height, None);
        assert_eq!(settings.float_size(), None);
        assert_eq!(settings.float_scope, FloatScope::All);
        assert!(settings.source_icons.is_empty());
        assert!(settings.dock_badge);
    }

    #[test]
    fn enums_round_trip_and_fall_back() {
        for theme in [ThemeChoice::System, ThemeChoice::Light, ThemeChoice::Dark] {
            assert_eq!(ThemeChoice::parse(theme.as_str()), theme);
        }
        for due in [DefaultDue::None, DefaultDue::Today, DefaultDue::Tomorrow] {
            assert_eq!(DefaultDue::parse(due.as_str()), due);
        }
        for mode in [FloatMode::Compact, FloatMode::Card, FloatMode::Panel] {
            assert_eq!(FloatMode::parse(mode.as_str()), mode);
        }
        for scope in [FloatScope::All, FloatScope::Work, FloatScope::Personal] {
            assert_eq!(FloatScope::parse(scope.as_str()), scope);
        }
        assert_eq!(ThemeChoice::parse("sepia"), ThemeChoice::System);
        assert_eq!(
            FloatScope::parse("  WORK "),
            FloatScope::Work,
            "大小写/空格宽容"
        );
        assert_eq!(
            FloatScope::parse("团队"),
            FloatScope::All,
            "未知取值回落 All"
        );
        assert_eq!(
            DefaultDue::parse("下周"),
            DefaultDue::None,
            "未知取值回落不设截止"
        );
        assert_eq!(FloatMode::parse(""), FloatMode::Card);
    }

    #[test]
    fn to_json_has_spec_shape() {
        let value = GuiSettings::default().to_json();
        assert_eq!(value["version"], VERSION);
        assert_eq!(value["theme"], "system");
        assert_eq!(value["default_priority"], Value::Null);
        assert_eq!(value["default_due"], "none");
        assert_eq!(value["default_group"], Value::Null);
        assert_eq!(value["float_enabled"], true);
        assert_eq!(value["float_mode"], "card");
        assert_eq!(value["float_width"], Value::Null);
        assert_eq!(value["float_height"], Value::Null);
        assert_eq!(value["float_scope"], "all");
        assert_eq!(value["source_icons"], json!({}));
        assert_eq!(value["triage_today"], json!({}));
        assert_eq!(value["dock_badge"], true);
    }

    #[test]
    fn json_round_trip() {
        let settings = GuiSettings {
            theme: ThemeChoice::Dark,
            default_priority: Some("P1".to_owned()),
            default_due: DefaultDue::Tomorrow,
            default_group: Some("工作".to_owned()),
            float_enabled: false,
            float_mode: FloatMode::Panel,
            float_width: Some(371.5),
            float_height: Some(260.0),
            float_scope: FloatScope::Work,
            source_icons: BTreeMap::from([("zentao:main".to_owned(), "Bug".to_owned())]),
            triage_today: BTreeMap::from([("zentao:main".to_owned(), true)]),
            auto_todo: BTreeMap::from([("zentao:main".to_owned(), true)]),
            sort_mode: SortMode::CreatedDesc,
            dock_badge: false,
        };
        assert_eq!(GuiSettings::from_json(&settings.to_json()), settings);
    }

    #[test]
    fn sort_mode_parses_and_round_trips() {
        assert_eq!(SortMode::parse("manual"), SortMode::Manual);
        assert_eq!(SortMode::parse("created_desc"), SortMode::CreatedDesc);
        assert_eq!(SortMode::parse(" Created_Asc "), SortMode::CreatedAsc);
        assert_eq!(SortMode::parse("nope"), SortMode::Manual);
        assert_eq!(SortMode::CreatedDesc.label(), "创建↓");
        assert!(!SortMode::Manual.by_time());
        assert!(SortMode::CreatedAsc.by_time());
        let settings = GuiSettings {
            sort_mode: SortMode::CreatedAsc,
            ..GuiSettings::default()
        };
        assert_eq!(
            GuiSettings::from_json(&settings.to_json()).sort_mode,
            SortMode::CreatedAsc
        );
        // 旧 gui.json 没有 sort_mode：回落手动，不报错。
        assert_eq!(
            GuiSettings::from_json(&serde_json::json!({ "theme": "dark" })).sort_mode,
            SortMode::Manual
        );
    }

    #[test]
    fn auto_todo_defaults_on_for_zentao_and_respects_explicit_off() {
        let mut settings = GuiSettings::default();
        // 用户要求：禅道新消息尽量直接进待办，没配过时默认开。
        assert!(settings.auto_todo_for(Some("zentao:mine")));
        assert!(!settings.auto_todo_for(Some("gitlab:web")));
        assert!(!settings.auto_todo_for(None));
        // 显式关掉禅道：键存在就按用户说的来，不能被默认值盖回去。
        settings.auto_todo.insert("zentao:mine".to_owned(), false);
        assert!(!settings.auto_todo_for(Some("zentao:mine")));
        let parsed = GuiSettings::from_json(&settings.to_json());
        assert!(!parsed.auto_todo_for(Some("zentao:mine")));
        // 非布尔值按「关」处理，不整表丢。
        let parsed = GuiSettings::from_json(
            &serde_json::json!({ "auto_todo": { "zentao:mine": "x", "gitlab": true } }),
        );
        assert!(!parsed.auto_todo_for(Some("zentao:mine")));
        assert!(parsed.auto_todo_for(Some("gitlab")));
    }

    #[test]
    fn triage_today_defaults_to_no_due_and_trims_id() {
        let mut settings = GuiSettings::default();
        assert!(
            !settings.triage_today_for(Some("zentao:main")),
            "数据源来的待办默认不带截止"
        );
        assert!(!settings.triage_today_for(None), "手记/未知来源也不带");

        settings.set_triage_today("  zentao:main  ", true);
        assert!(settings.triage_today_for(Some("zentao:main")));
        assert_eq!(settings.triage_today.len(), 1, "按 trim 后的 id 存一份");

        settings.set_triage_today("zentao:main", false);
        assert!(!settings.triage_today_for(Some("zentao:main")));
        assert!(settings.triage_today.is_empty(), "关掉时删键，不写 false");

        settings.set_triage_today("   ", true);
        assert!(settings.triage_today.is_empty(), "空 id 不落盘");
    }

    #[test]
    fn missing_fields_use_defaults() {
        let parsed = GuiSettings::from_json(&json!({"theme": "light"}));
        assert_eq!(parsed.theme, ThemeChoice::Light);
        assert_eq!(parsed.default_priority, None);
        assert_eq!(parsed.default_due, DefaultDue::None);
        assert!(parsed.float_enabled);
        assert_eq!(parsed.float_mode, FloatMode::Card);
        assert_eq!(parsed.float_size(), None);
        assert_eq!(parsed.float_scope, FloatScope::All);
        assert!(parsed.source_icons.is_empty());
        assert!(parsed.dock_badge);
    }

    #[test]
    fn invalid_fields_fall_back_and_unknown_keys_ignored() {
        let parsed = GuiSettings::from_json(&json!({
            "version": "qs.gui_settings.v99",
            "theme": "sepia",
            "default_priority": "P9",
            "default_due": "下周",
            "default_group": "   ",
            "float_enabled": "yes",
            "float_mode": 7,
            "float_width": "wide",
            "float_height": true,
            "float_scope": 7,
            "source_icons": "Bug",
            "dock_badge": null,
            "future_key": {"nested": true}
        }));
        assert_eq!(parsed, GuiSettings::default());
    }

    #[test]
    fn non_object_json_uses_default() {
        assert_eq!(GuiSettings::from_json(&json!(null)), GuiSettings::default());
        assert_eq!(
            GuiSettings::from_json(&json!([1, 2, 3])),
            GuiSettings::default()
        );
    }

    #[test]
    fn float_size_requires_both_dimensions() {
        let width_only = GuiSettings::from_json(&json!({"float_width": 320}));
        assert_eq!(width_only.float_size(), None);
        let height_only = GuiSettings::from_json(&json!({"float_height": 280}));
        assert_eq!(height_only.float_size(), None);
        let both = GuiSettings::from_json(&json!({"float_width": 320, "float_height": 280}));
        assert_eq!(both.float_size(), Some((320.0, 280.0)));
        let nulls = GuiSettings::from_json(&json!({"float_width": null, "float_height": null}));
        assert_eq!(nulls.float_size(), None);
    }

    #[test]
    fn float_size_parses_and_clamps_out_of_bounds() {
        let too_small = GuiSettings::from_json(&json!({"float_width": 10, "float_height": 5}));
        assert_eq!(
            too_small.float_size(),
            Some((FLOAT_MIN_WIDTH, FLOAT_MIN_HEIGHT))
        );
        let too_large = GuiSettings::from_json(&json!({"float_width": 4000, "float_height": 3000}));
        assert_eq!(
            too_large.float_size(),
            Some((FLOAT_MAX_WIDTH, FLOAT_MAX_HEIGHT))
        );
        let normal = GuiSettings::from_json(&json!({"float_width": 512.5, "float_height": 360}));
        assert_eq!(normal.float_size(), Some((512.5, 360.0)));
    }

    #[test]
    fn set_float_size_clamps_and_ignores_non_finite() {
        let mut settings = GuiSettings::default();
        settings.set_float_size(100.0, 40.0);
        assert_eq!(
            settings.float_size(),
            Some((FLOAT_MIN_WIDTH, FLOAT_MIN_HEIGHT))
        );
        settings.set_float_size(1200.0, 900.0);
        assert_eq!(
            settings.float_size(),
            Some((FLOAT_MAX_WIDTH, FLOAT_MAX_HEIGHT))
        );
        settings.set_float_size(f32::NAN, f32::INFINITY);
        assert_eq!(
            settings.float_size(),
            Some((FLOAT_MAX_WIDTH, FLOAT_MAX_HEIGHT)),
            "非法值不覆盖上次尺寸"
        );
    }

    #[test]
    fn old_file_with_float_mode_still_loads() {
        // 旧版 gui.json 只有 float_mode、没有尺寸：形态兼容解析，尺寸回落 None。
        let parsed = GuiSettings::from_json(&json!({
            "version": "qs.gui_settings.v1",
            "float_enabled": true,
            "float_mode": "panel",
            "dock_badge": true
        }));
        assert_eq!(parsed.float_mode, FloatMode::Panel);
        assert_eq!(parsed.float_size(), None);
        assert_eq!(parsed.to_json()["float_mode"], "panel");
        // 旧文件没有 float_scope / source_icons：回落默认，不影响读取。
        assert_eq!(parsed.float_scope, FloatScope::All);
        assert!(parsed.source_icons.is_empty());
    }

    #[test]
    fn scope_labels_and_task_acceptance() {
        assert_eq!(FloatScope::All.label(), "全部");
        assert_eq!(FloatScope::Work.label(), "工作");
        assert_eq!(FloatScope::Personal.label(), "个人");
        let mut task = crate::client::TaskItem {
            id: "t1".to_owned(),
            title: "任务".to_owned(),
            status: "todo".to_owned(),
            priority: None,
            due_at: None,
            group_id: None,
            executing: false,
            tags: Vec::new(),
            source_id: None,
            external_id: None,
            url: None,
            description: None,
            sort: None,
            completed_at: None,
            done_source: None,
            ext: serde_json::json!({}),
        };
        assert!(FloatScope::All.accepts(&task));
        assert!(FloatScope::Personal.accepts(&task), "无分组 = 个人");
        assert!(!FloatScope::Work.accepts(&task));
        task.group_id = Some("工作".to_owned());
        assert!(FloatScope::Work.accepts(&task));
        assert!(!FloatScope::Personal.accepts(&task));
    }

    #[test]
    fn source_icons_parse_tolerantly_and_round_trip() {
        let parsed = GuiSettings::from_json(&json!({
            "source_icons": {
                "zentao:main": "Bug",
                " gitlab:main ": " GitBranch ",
                "": "Tag",
                "wps:main": 7,
                "pif:main": ""
            }
        }));
        assert_eq!(parsed.source_icon_name("zentao:main"), Some("Bug"));
        assert_eq!(
            parsed.source_icon_name("gitlab:main"),
            Some("GitBranch"),
            "键值都去空白"
        );
        assert_eq!(parsed.source_icon_name("wps:main"), None, "非字符串值忽略");
        assert_eq!(parsed.source_icon_name("pif:main"), None, "空图标名忽略");
        assert_eq!(parsed.source_icon_name("nope"), None);
        assert_eq!(parsed.to_json()["source_icons"]["zentao:main"], "Bug");

        // 非对象（字符串/数组/null）按空表处理，不 panic。
        for raw in [json!("Bug"), json!(["Bug"]), json!(null)] {
            let parsed = GuiSettings::from_json(&json!({ "source_icons": raw }));
            assert!(parsed.source_icons.is_empty(), "{raw}");
        }
    }

    #[test]
    fn set_source_icon_overwrites_and_removes() {
        let mut settings = GuiSettings::default();
        settings.set_source_icon("zentao:main", Some("Bug"));
        assert_eq!(settings.source_icon_name("zentao:main"), Some("Bug"));
        settings.set_source_icon("zentao:main", Some("Tag"));
        assert_eq!(settings.source_icon_name("zentao:main"), Some("Tag"));
        settings.set_source_icon("zentao:main", None);
        assert_eq!(settings.source_icon_name("zentao:main"), None);
        settings.set_source_icon("gitlab:main", Some("GitBranch"));
        settings.set_source_icon("gitlab:main", Some("  "));
        assert_eq!(
            settings.source_icon_name("gitlab:main"),
            None,
            "空白 = 清除"
        );
        settings.set_source_icon("  ", Some("Bug"));
        assert!(settings.source_icons.is_empty(), "空 source id 忽略");
    }

    #[test]
    fn priority_accepts_known_values_only() {
        for priority in ["P0", "P1", "P2", "P3", " p2 "] {
            let parsed = GuiSettings::from_json(&json!({"default_priority": priority}));
            assert!(parsed.default_priority.is_some(), "{priority}");
        }
        for priority in ["P4", "p", "", "high"] {
            let parsed = GuiSettings::from_json(&json!({"default_priority": priority}));
            assert_eq!(parsed.default_priority, None, "{priority}");
        }
    }

    #[test]
    fn save_load_temp_dir_round_trip() {
        let path = temp_file("roundtrip");
        let settings = GuiSettings {
            theme: ThemeChoice::Light,
            default_priority: Some("P0".to_owned()),
            default_due: DefaultDue::None,
            default_group: Some("生活".to_owned()),
            float_enabled: true,
            float_mode: FloatMode::Compact,
            float_width: Some(320.0),
            float_height: Some(248.5),
            float_scope: FloatScope::Personal,
            source_icons: BTreeMap::from([("gitlab:main".to_owned(), "GitBranch".to_owned())]),
            triage_today: BTreeMap::from([("zentao:main".to_owned(), true)]),
            auto_todo: BTreeMap::from([("zentao:main".to_owned(), true)]),
            sort_mode: SortMode::CreatedDesc,
            dock_badge: false,
        };
        settings.save_to(&path).expect("save");
        assert!(path.is_file());
        assert_eq!(GuiSettings::load_from(&path), settings);
        cleanup(&path);
    }

    #[test]
    fn load_from_missing_or_broken_file_uses_default() {
        let path = temp_file("broken");
        assert_eq!(GuiSettings::load_from(&path), GuiSettings::default());

        fs::create_dir_all(path.parent().expect("parent")).expect("parents");
        fs::write(&path, "{not json").expect("write");
        assert_eq!(GuiSettings::load_from(&path), GuiSettings::default());
        cleanup(&path);
    }

    #[test]
    fn path_ends_with_gui_json() {
        let path = GuiSettings::path();
        assert_eq!(
            path.file_name().and_then(|name| name.to_str()),
            Some("gui.json")
        );
    }
}

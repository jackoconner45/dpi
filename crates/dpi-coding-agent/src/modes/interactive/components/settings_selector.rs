// Interactive settings editor panel, ported from
// `modes/interactive/components/settings-selector.ts`.

use std::any::Any;
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;

use dpi_agent::QueueMode;
use dpi_ai::models::supported_thinking_levels;
use dpi_ai_core::{Model, ModelThinkingLevel, Transport};
use dpi_tui::component::{Component, SharedComponent};
use dpi_tui::components::basic::{Container, Spacer, Text};
use dpi_tui::components::scroll_view::ScrollViewScrollbar;
use dpi_tui::components::select_list::{SelectItem, SelectListLayoutOptions};
use dpi_tui::components::settings_list::{
    SettingItem, SettingsList, SettingsListOptions, SubmenuOutcome,
};
use dpi_tui::terminal_image::detect_capabilities_from_process;
use dpi_tui::wheel_scroll::WheelScrollLines;

use crate::core::cache_warmer::{CACHE_WARMING_MODES, CacheWarmingMode};
use crate::core::http_dispatcher::{HTTP_IDLE_TIMEOUT_CHOICES, format_http_idle_timeout_ms};
use crate::core::model_resolver::level_name;
use crate::modes::interactive::components::keybinding_hints::key_display_text;
use crate::modes::interactive::components::leaves::DynamicBorder;
use crate::modes::interactive::components::mermaid::MermaidRenderingMode;
use crate::modes::interactive::components::settings_submenu::{
    SelectSubmenu, SelectSubmenuCallbacks, SelectSubmenuOptions, StepContext, SteppedSubmenu,
    SteppedSubmenuOptions, SteppedSubmenuStep,
};
use crate::modes::interactive::theme::theme::{
    SYSTEM_THEME_NAME, TerminalTheme, current_theme, parse_auto_theme_setting,
    settings_list_theme_arc,
};
use crate::settings_defaults::SETTINGS_DEFAULTS;

const MODEL_PICKER_LAYOUT: SelectListLayoutOptions = SelectListLayoutOptions {
    min_primary_column_width: Some(12),
    max_primary_column_width: Some(46),
    truncate_primary: None,
};
const CLEAR_OVERRIDE_VALUE: &str = "__clear__";
const AUTOMATIC_THEME_VALUE: &str = "/";

/// Default project trust policy shown in settings.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DefaultProjectTrust {
    #[default]
    Ask,
    Always,
    Never,
}

impl DefaultProjectTrust {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Ask => "Ask",
            Self::Always => "Always trust",
            Self::Never => "Never trust",
        }
    }

    pub(crate) fn from_label(label: &str) -> Option<Self> {
        match label {
            "Ask" => Some(Self::Ask),
            "Always trust" => Some(Self::Always),
            "Never trust" => Some(Self::Never),
            _ => None,
        }
    }

    /// The setting spelling, `getDefaultProjectTrust`'s fallback included.
    pub(crate) fn from_setting(value: Option<&str>) -> Self {
        match value {
            Some("always") => Self::Always,
            Some("never") => Self::Never,
            _ => Self::Ask,
        }
    }
}

/// Session share destination setting.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SessionShareDestination {
    #[default]
    Auto,
    Gist,
    Radius,
}

impl SessionShareDestination {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Gist => "gist",
            Self::Radius => "radius",
        }
    }

    pub(crate) fn parse(s: &str) -> Option<Self> {
        match s {
            "auto" => Some(Self::Auto),
            "gist" => Some(Self::Gist),
            "radius" => Some(Self::Radius),
            _ => None,
        }
    }
}

/// Startup output suppression mode.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum QuietStartup {
    #[default]
    False,
    True,
    Header,
}

impl QuietStartup {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::False => "false",
            Self::True => "true",
            Self::Header => "header",
        }
    }
}

/// Double-Escape action setting.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DoubleEscapeAction {
    Fork,
    #[default]
    Tree,
    None,
}

impl DoubleEscapeAction {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Fork => "fork",
            Self::Tree => "tree",
            Self::None => "none",
        }
    }

    pub(crate) fn parse(s: &str) -> Option<Self> {
        match s {
            "fork" => Some(Self::Fork),
            "tree" => Some(Self::Tree),
            "none" => Some(Self::None),
            _ => None,
        }
    }
}

/// TUI surface mode setting.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TuiMode {
    #[default]
    Regular,
    Fullscreen,
}

impl TuiMode {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Regular => "regular",
            Self::Fullscreen => "fullscreen",
        }
    }

    pub(crate) fn parse(s: &str) -> Option<Self> {
        match s {
            "regular" => Some(Self::Regular),
            "fullscreen" => Some(Self::Fullscreen),
            _ => None,
        }
    }
}

/// Transcript behavior on fullscreen exit.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FullscreenExitOutput {
    #[default]
    Transcript,
    ResumeHint,
}

impl FullscreenExitOutput {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Transcript => "transcript",
            Self::ResumeHint => "resume-hint",
        }
    }

    pub(crate) fn parse(s: &str) -> Option<Self> {
        match s {
            "transcript" => Some(Self::Transcript),
            "resume-hint" => Some(Self::ResumeHint),
            _ => None,
        }
    }
}

/// Optional warning toggles persisted in settings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WarningSettings {
    pub anthropic_extra_usage: bool,
}

impl Default for WarningSettings {
    fn default() -> Self {
        Self {
            anthropic_extra_usage: SETTINGS_DEFAULTS.warnings.anthropic_extra_usage,
        }
    }
}

/// Cost/notice banner toggles persisted in settings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NoticeSettings {
    pub cache_misses: bool,
    pub cache_warming: bool,
    pub compaction_costs: bool,
    pub reasoning_drops: bool,
}

impl Default for NoticeSettings {
    fn default() -> Self {
        Self {
            cache_misses: SETTINGS_DEFAULTS.notices.cache_misses,
            cache_warming: SETTINGS_DEFAULTS.notices.cache_warming,
            compaction_costs: SETTINGS_DEFAULTS.notices.compaction_costs,
            reasoning_drops: SETTINGS_DEFAULTS.notices.reasoning_drops,
        }
    }
}

/// Full configuration snapshot rendered by [`SettingsSelectorComponent`].
#[derive(Clone, Debug)]
pub struct SettingsConfig {
    pub auto_compact: bool,
    pub default_model: String,
    pub current_model: Option<Model>,
    pub available_default_models: Vec<Model>,
    pub show_images: bool,
    pub image_width_cells: usize,
    pub auto_resize_images: bool,
    pub block_images: bool,
    pub enable_skill_commands: bool,
    pub steering_mode: QueueMode,
    pub follow_up_mode: QueueMode,
    pub transport: Transport,
    pub session_share_destination: SessionShareDestination,
    pub http_idle_timeout_ms: f64,
    pub cache_warming_mode: CacheWarmingMode,
    pub thinking_level: ModelThinkingLevel,
    pub model_thinking_levels: BTreeMap<String, ModelThinkingLevel>,
    pub current_theme: String,
    pub terminal_theme: TerminalTheme,
    pub available_themes: Vec<String>,
    pub hide_thinking_block: bool,
    pub mermaid_rendering_mode: MermaidRenderingMode,
    pub collapse_changelog: bool,
    pub double_escape_action: DoubleEscapeAction,
    pub tree_filter_mode: String,
    pub show_hardware_cursor: bool,
    pub editor_padding_x: usize,
    pub output_pad: usize,
    pub autocomplete_max_visible: usize,
    pub quiet_startup: QuietStartup,
    pub default_project_trust: DefaultProjectTrust,
    pub clear_on_shrink: bool,
    pub show_terminal_progress: bool,
    pub tui_mode: TuiMode,
    pub fullscreen_exit_output: FullscreenExitOutput,
    pub fullscreen_scrollbar: ScrollViewScrollbar,
    pub fullscreen_copy_on_select: bool,
    pub fullscreen_wheel_scroll_lines: WheelScrollLines,
    pub warnings: WarningSettings,
    pub notices: NoticeSettings,
}

/// Callback updating a per-model thinking level override.
pub type ModelThinkingLevelChangeCallback = Box<dyn FnMut(&str, &str, ModelThinkingLevel)>;
/// Callback removing a per-model thinking level override.
pub type ModelThinkingLevelRemoveCallback = Box<dyn FnMut(&str, &str)>;
/// Callback receiving a string setting value.
pub type StringSettingCallback = Box<dyn FnMut(&str)>;
/// Callback updating a single notice suppression flag.
pub type NoticeChangeCallback = Box<dyn FnMut(&str, bool)>;

/// Change notifications emitted by [`SettingsSelectorComponent`].
pub struct SettingsCallbacks {
    pub on_auto_compact_change: Box<dyn FnMut(bool)>,
    pub on_show_images_change: Box<dyn FnMut(bool)>,
    pub on_image_width_cells_change: Box<dyn FnMut(usize)>,
    pub on_auto_resize_images_change: Box<dyn FnMut(bool)>,
    pub on_block_images_change: Box<dyn FnMut(bool)>,
    pub on_enable_skill_commands_change: Box<dyn FnMut(bool)>,
    pub on_steering_mode_change: Box<dyn FnMut(QueueMode)>,
    pub on_follow_up_mode_change: Box<dyn FnMut(QueueMode)>,
    pub on_transport_change: Box<dyn FnMut(Transport)>,
    pub on_session_share_destination_change: Box<dyn FnMut(SessionShareDestination)>,
    pub on_http_idle_timeout_ms_change: Box<dyn FnMut(f64)>,
    pub on_cache_warming_mode_change: Box<dyn FnMut(CacheWarmingMode)>,
    pub on_model_thinking_level_change: ModelThinkingLevelChangeCallback,
    pub on_model_thinking_level_remove: ModelThinkingLevelRemoveCallback,
    pub on_theme_change: StringSettingCallback,
    pub on_theme_preview: Option<StringSettingCallback>,
    pub on_hide_thinking_block_change: Box<dyn FnMut(bool)>,
    pub on_mermaid_rendering_mode_change: Box<dyn FnMut(MermaidRenderingMode)>,
    pub on_collapse_changelog_change: Box<dyn FnMut(bool)>,
    pub on_double_escape_action_change: Box<dyn FnMut(DoubleEscapeAction)>,
    pub on_tree_filter_mode_change: StringSettingCallback,
    pub on_show_hardware_cursor_change: Box<dyn FnMut(bool)>,
    pub on_editor_padding_x_change: Box<dyn FnMut(usize)>,
    pub on_output_pad_change: Box<dyn FnMut(usize)>,
    pub on_autocomplete_max_visible_change: Box<dyn FnMut(usize)>,
    pub on_quiet_startup_change: Box<dyn FnMut(QuietStartup)>,
    pub on_default_project_trust_change: Box<dyn FnMut(DefaultProjectTrust)>,
    pub on_clear_on_shrink_change: Box<dyn FnMut(bool)>,
    pub on_show_terminal_progress_change: Box<dyn FnMut(bool)>,
    pub on_tui_mode_change: Box<dyn FnMut(TuiMode)>,
    pub on_fullscreen_exit_output_change: Box<dyn FnMut(FullscreenExitOutput)>,
    pub on_fullscreen_scrollbar_change: Box<dyn FnMut(ScrollViewScrollbar)>,
    pub on_fullscreen_copy_on_select_change: Box<dyn FnMut(bool)>,
    pub on_fullscreen_wheel_scroll_lines_change: Box<dyn FnMut(WheelScrollLines)>,
    pub on_warnings_change: Box<dyn FnMut(WarningSettings)>,
    pub on_notice_change: NoticeChangeCallback,
    pub on_cancel: Box<dyn FnMut()>,
}

pub(crate) fn parse_thinking_level(s: &str) -> Option<ModelThinkingLevel> {
    match s {
        "off" => Some(ModelThinkingLevel::Off),
        "minimal" => Some(ModelThinkingLevel::Minimal),
        "low" => Some(ModelThinkingLevel::Low),
        "medium" => Some(ModelThinkingLevel::Medium),
        "high" => Some(ModelThinkingLevel::High),
        "xhigh" => Some(ModelThinkingLevel::Xhigh),
        "max" => Some(ModelThinkingLevel::Max),
        _ => None,
    }
}

fn thinking_description(level: ModelThinkingLevel) -> &'static str {
    match level {
        ModelThinkingLevel::Off => "No reasoning",
        ModelThinkingLevel::Minimal => "Very brief reasoning (~1k tokens)",
        ModelThinkingLevel::Low => "Light reasoning (~2k tokens)",
        ModelThinkingLevel::Medium => "Moderate reasoning (~8k tokens)",
        ModelThinkingLevel::High => "Deep reasoning (~16k tokens)",
        ModelThinkingLevel::Xhigh => "Extra-high reasoning (~32k tokens)",
        ModelThinkingLevel::Max => "Maximum reasoning",
    }
}

fn model_setting_key(model: &Model) -> String {
    format!("{}/{}", model.provider.as_str(), model.id)
}

fn model_display_label(model: &Model) -> String {
    format!("{} [{}]", model.id, model.provider.as_str())
}

fn model_thinking_overrides_summary(overrides: &BTreeMap<String, ModelThinkingLevel>) -> String {
    if overrides.is_empty() {
        "none".to_owned()
    } else {
        format!("{} configured", overrides.len())
    }
}

pub(crate) fn queue_mode_str(mode: QueueMode) -> &'static str {
    match mode {
        QueueMode::OneAtATime => "one-at-a-time",
        QueueMode::All => "all",
    }
}

pub(crate) fn parse_queue_mode(s: &str) -> Option<QueueMode> {
    match s {
        "one-at-a-time" => Some(QueueMode::OneAtATime),
        "all" => Some(QueueMode::All),
        _ => None,
    }
}

pub(crate) fn transport_str(t: Transport) -> &'static str {
    match t {
        Transport::Sse => "sse",
        Transport::Websocket => "websocket",
        Transport::WebsocketCached => "websocket-cached",
        Transport::Auto => "auto",
    }
}

pub(crate) fn parse_transport(s: &str) -> Option<Transport> {
    match s {
        "sse" => Some(Transport::Sse),
        "websocket" => Some(Transport::Websocket),
        "websocket-cached" => Some(Transport::WebsocketCached),
        "auto" => Some(Transport::Auto),
        _ => None,
    }
}

pub(crate) fn scrollbar_str(mode: ScrollViewScrollbar) -> &'static str {
    match mode {
        ScrollViewScrollbar::Auto => "auto",
        ScrollViewScrollbar::Always => "always",
        ScrollViewScrollbar::Hidden => "hidden",
    }
}

pub(crate) fn parse_scrollbar(s: &str) -> Option<ScrollViewScrollbar> {
    match s {
        "auto" => Some(ScrollViewScrollbar::Auto),
        "always" => Some(ScrollViewScrollbar::Always),
        "hidden" => Some(ScrollViewScrollbar::Hidden),
        _ => None,
    }
}

pub(crate) fn wheel_lines_str(w: WheelScrollLines) -> String {
    match w {
        WheelScrollLines::Auto => "auto".to_owned(),
        WheelScrollLines::Fixed(n) => n.to_string(),
    }
}

fn theme_items(available_themes: &[String], current_theme_name: &str) -> Vec<SelectItem> {
    available_themes
        .iter()
        .map(|name| SelectItem {
            value: name.clone(),
            label: format!(
                "{}{name}",
                if name == current_theme_name {
                    "✓ "
                } else {
                    "  "
                }
            ),
            description: (name == SYSTEM_THEME_NAME)
                .then(|| "Theme created from your terminal's colors".to_owned()),
        })
        .collect()
}

fn single_mode_theme_items(
    available_themes: &[String],
    current_theme_name: &str,
) -> Vec<SelectItem> {
    let mut items = theme_items(available_themes, current_theme_name);
    let system_item = items
        .iter()
        .position(|i| i.value == SYSTEM_THEME_NAME)
        .map(|idx| items.remove(idx));
    let mut out = Vec::with_capacity(items.len() + 2);
    if let Some(sys) = system_item {
        out.push(sys);
    }
    out.push(SelectItem {
        value: AUTOMATIC_THEME_VALUE.to_owned(),
        label: "  automatic".to_owned(),
        description: Some("Use separate themes for light and dark terminal appearance".to_owned()),
    });
    out.extend(items);
    out
}

fn preferred_theme(available: &[String], preferred: Option<&str>, fallback: &str) -> String {
    if let Some(pref) = preferred
        && available.iter().any(|t| t == pref)
    {
        return pref.to_owned();
    }
    if available.iter().any(|t| t == fallback) {
        return fallback.to_owned();
    }
    available
        .first()
        .cloned()
        .unwrap_or_else(|| fallback.to_owned())
}

struct ThemeSubmenuInner {
    callbacks: Rc<RefCell<SettingsCallbacks>>,
    available_themes: Vec<String>,
    terminal_theme: TerminalTheme,
    done: Rc<RefCell<Option<SubmenuOutcome>>>,
    original_theme_setting: String,
    mode_single: bool,
    single_theme: String,
    light_theme: String,
    dark_theme: String,
    active_component: Option<SharedComponent>,
}

struct ThemeSubmenu {
    inner: Rc<RefCell<ThemeSubmenuInner>>,
}

impl ThemeSubmenu {
    fn new(
        current_theme_setting: &str,
        terminal_theme: TerminalTheme,
        available_themes: Vec<String>,
        callbacks: Rc<RefCell<SettingsCallbacks>>,
        done: Rc<RefCell<Option<SubmenuOutcome>>>,
    ) -> Self {
        let auto = parse_auto_theme_setting(Some(current_theme_setting));
        let default_fixed = if auto.is_some() || current_theme_setting.contains('/') {
            None
        } else {
            Some(current_theme_setting)
        };
        let (light_theme, dark_theme) = match &auto {
            Some((light, dark)) => (light.clone(), dark.clone()),
            None => {
                let single = preferred_theme(&available_themes, default_fixed, SYSTEM_THEME_NAME);
                (single.clone(), single)
            }
        };
        let active_auto = if terminal_theme == TerminalTheme::Light {
            light_theme.clone()
        } else {
            dark_theme.clone()
        };
        let single_theme = preferred_theme(
            &available_themes,
            default_fixed.or_else(|| auto.as_ref().map(|_| active_auto.as_str())),
            SYSTEM_THEME_NAME,
        );
        let mode_single = auto.is_none();
        let inner = Rc::new(RefCell::new(ThemeSubmenuInner {
            callbacks,
            available_themes,
            terminal_theme,
            done,
            original_theme_setting: current_theme_setting.to_owned(),
            mode_single,
            single_theme,
            light_theme,
            dark_theme,
            active_component: None,
        }));
        if mode_single {
            build_single_theme_menu(&inner);
        } else {
            build_automatic_theme_menu(&inner);
        }
        Self { inner }
    }
}

fn preview_theme_setting(inner: &ThemeSubmenuInner, value: &str) {
    if let Some(cb) = inner.callbacks.borrow_mut().on_theme_preview.as_mut() {
        cb(value);
    }
}

fn build_single_theme_menu(inner_rc: &Rc<RefCell<ThemeSubmenuInner>>) {
    let (items, single_theme) = {
        let guard = inner_rc.borrow();
        (
            single_mode_theme_items(&guard.available_themes, &guard.single_theme),
            guard.single_theme.clone(),
        )
    };
    let on_sel_inner = Rc::clone(inner_rc);
    let on_can_inner = Rc::clone(inner_rc);
    let on_chg_inner = Rc::clone(inner_rc);
    let menu = SelectSubmenu::new(
        "Theme",
        "Select a theme, or choose automatic to follow terminal appearance.",
        items,
        &single_theme,
        SelectSubmenuCallbacks {
            on_select: Box::new(move |val: &str| {
                if val == AUTOMATIC_THEME_VALUE {
                    let setting = {
                        let mut g = on_sel_inner.borrow_mut();
                        g.mode_single = false;
                        format!("{}/{}", g.light_theme, g.dark_theme)
                    };
                    preview_theme_setting(&on_sel_inner.borrow(), &setting);
                    build_automatic_theme_menu(&on_sel_inner);
                    return;
                }
                let mut g = on_sel_inner.borrow_mut();
                g.single_theme = val.to_owned();
                *g.done.borrow_mut() = Some(SubmenuOutcome {
                    selected_value: Some(val.to_owned()),
                    navigate_to: None,
                });
            }),
            on_cancel: Box::new(move || {
                let orig = on_can_inner.borrow().original_theme_setting.clone();
                preview_theme_setting(&on_can_inner.borrow(), &orig);
                *on_can_inner.borrow().done.borrow_mut() = Some(SubmenuOutcome::default());
            }),
            on_selection_change: Some(Box::new(move |val: &str| {
                let guard = on_chg_inner.borrow();
                let preview = if val == AUTOMATIC_THEME_VALUE {
                    format!("{}/{}", guard.light_theme, guard.dark_theme)
                } else {
                    val.to_owned()
                };
                preview_theme_setting(&guard, &preview);
            })),
        },
        SelectSubmenuOptions::default(),
    );
    inner_rc.borrow_mut().active_component = Some(Rc::new(RefCell::new(menu)));
}

fn build_automatic_theme_menu(inner_rc: &Rc<RefCell<ThemeSubmenuInner>>) {
    let theme = current_theme();
    let (light_val, dark_val, available, term_theme, callbacks) = {
        let g = inner_rc.borrow();
        (
            g.light_theme.clone(),
            g.dark_theme.clone(),
            g.available_themes.clone(),
            g.terminal_theme,
            Rc::clone(&g.callbacks),
        )
    };
    let mut content = Container::new();
    content.add_child(Rc::new(RefCell::new(Text::new(
        theme.bold(&theme.fg("accent", "Automatic Theme")),
        0,
        0,
        None,
    ))) as SharedComponent);
    content.add_child(Rc::new(RefCell::new(Spacer::new(1))) as SharedComponent);
    content.add_child(Rc::new(RefCell::new(Text::new(
        theme.fg(
            "muted",
            "Choose themes for terminal light and dark appearance.",
        ),
        0,
        0,
        None,
    ))) as SharedComponent);
    content.add_child(Rc::new(RefCell::new(Text::new(
        theme.fg("muted", "Light/dark detection requires terminal support."),
        0,
        0,
        None,
    ))) as SharedComponent);
    content.add_child(Rc::new(RefCell::new(Spacer::new(1))) as SharedComponent);

    let l_inner = Rc::clone(inner_rc);
    let l_avail = available.clone();
    let d_inner = Rc::clone(inner_rc);
    let d_avail = available;
    let items = vec![
        SettingItem {
            id: "light-theme".to_owned(),
            label: "Light theme".to_owned(),
            description: Some(
                "Theme to use in automatic mode when the terminal is light".to_owned(),
            ),
            current_value: light_val,
            values: None,
            submenu: Some(Box::new(move |curr, sub_done| {
                let s_inner = Rc::clone(&l_inner);
                let c_inner = Rc::clone(&l_inner);
                let p_inner = Rc::clone(&l_inner);
                let sd_s = Rc::clone(&sub_done);
                let sd_c = Rc::clone(&sub_done);
                Rc::new(RefCell::new(SelectSubmenu::new(
                    "Light Theme",
                    "Select the theme to use for light terminal appearance",
                    theme_items(&l_avail, curr),
                    curr,
                    SelectSubmenuCallbacks {
                        on_select: Box::new(move |val: &str| {
                            let setting = {
                                let mut g = s_inner.borrow_mut();
                                g.light_theme = val.to_owned();
                                format!("{}/{}", g.light_theme, g.dark_theme)
                            };
                            preview_theme_setting(&s_inner.borrow(), &setting);
                            *sd_s.borrow_mut() = Some(SubmenuOutcome {
                                selected_value: Some(val.to_owned()),
                                navigate_to: None,
                            });
                        }),
                        on_cancel: Box::new(move || {
                            let setting = {
                                let g = c_inner.borrow();
                                format!("{}/{}", g.light_theme, g.dark_theme)
                            };
                            preview_theme_setting(&c_inner.borrow(), &setting);
                            *sd_c.borrow_mut() = Some(SubmenuOutcome::default());
                        }),
                        on_selection_change: Some(Box::new(move |val: &str| {
                            preview_theme_setting(&p_inner.borrow(), val);
                        })),
                    },
                    SelectSubmenuOptions::default(),
                ))) as SharedComponent
            })),
        },
        SettingItem {
            id: "dark-theme".to_owned(),
            label: "Dark theme".to_owned(),
            description: Some(
                "Theme to use in automatic mode when the terminal is dark".to_owned(),
            ),
            current_value: dark_val,
            values: None,
            submenu: Some(Box::new(move |curr, sub_done| {
                let s_inner = Rc::clone(&d_inner);
                let c_inner = Rc::clone(&d_inner);
                let p_inner = Rc::clone(&d_inner);
                let sd_s = Rc::clone(&sub_done);
                let sd_c = Rc::clone(&sub_done);
                Rc::new(RefCell::new(SelectSubmenu::new(
                    "Dark Theme",
                    "Select the theme to use for dark terminal appearance",
                    theme_items(&d_avail, curr),
                    curr,
                    SelectSubmenuCallbacks {
                        on_select: Box::new(move |val: &str| {
                            let setting = {
                                let mut g = s_inner.borrow_mut();
                                g.dark_theme = val.to_owned();
                                format!("{}/{}", g.light_theme, g.dark_theme)
                            };
                            preview_theme_setting(&s_inner.borrow(), &setting);
                            *sd_s.borrow_mut() = Some(SubmenuOutcome {
                                selected_value: Some(val.to_owned()),
                                navigate_to: None,
                            });
                        }),
                        on_cancel: Box::new(move || {
                            let setting = {
                                let g = c_inner.borrow();
                                format!("{}/{}", g.light_theme, g.dark_theme)
                            };
                            preview_theme_setting(&c_inner.borrow(), &setting);
                            *sd_c.borrow_mut() = Some(SubmenuOutcome::default());
                        }),
                        on_selection_change: Some(Box::new(move |val: &str| {
                            preview_theme_setting(&p_inner.borrow(), val);
                        })),
                    },
                    SelectSubmenuOptions::default(),
                ))) as SharedComponent
            })),
        },
        SettingItem {
            id: "apply".to_owned(),
            label: "Apply".to_owned(),
            description: Some("Save and go back".to_owned()),
            current_value: "save and go back".to_owned(),
            values: Some(vec!["save and go back".to_owned()]),
            submenu: None,
        },
        SettingItem {
            id: "single-mode".to_owned(),
            label: "Change mode".to_owned(),
            description: Some("Switch to one theme for light and dark".to_owned()),
            current_value: "switch to single theme".to_owned(),
            values: Some(vec!["switch to single theme".to_owned()]),
            submenu: None,
        },
    ];

    let _ = callbacks;
    let chg_inner = Rc::clone(inner_rc);
    let esc_inner = Rc::clone(inner_rc);
    let visible_rows = items.len().min(10);
    let settings_list = Rc::new(RefCell::new(SettingsList::new(
        items,
        visible_rows,
        settings_list_theme_arc(theme),
        Box::new(move |id, _| match id {
            "single-mode" => {
                let chosen = {
                    let mut g = chg_inner.borrow_mut();
                    g.mode_single = true;
                    g.single_theme = if term_theme == TerminalTheme::Light {
                        g.light_theme.clone()
                    } else {
                        g.dark_theme.clone()
                    };
                    g.single_theme.clone()
                };
                preview_theme_setting(&chg_inner.borrow(), &chosen);
                build_single_theme_menu(&chg_inner);
            }
            "apply" => {
                let g = chg_inner.borrow();
                let setting = format!("{}/{}", g.light_theme, g.dark_theme);
                *g.done.borrow_mut() = Some(SubmenuOutcome {
                    selected_value: Some(setting),
                    navigate_to: None,
                });
            }
            _ => {}
        }),
        Box::new(move || {
            let g = esc_inner.borrow();
            preview_theme_setting(&g, &g.original_theme_setting);
            *g.done.borrow_mut() = Some(SubmenuOutcome::default());
        }),
        SettingsListOptions::default(),
    )));
    content.add_child(settings_list);
    inner_rc.borrow_mut().active_component = Some(Rc::new(RefCell::new(content)));
}

impl Component for ThemeSubmenu {
    fn render(&self, width: usize) -> Vec<String> {
        self.inner
            .borrow()
            .active_component
            .as_ref()
            .map(|c| c.borrow().render(width))
            .unwrap_or_default()
    }

    fn handle_input(&mut self, data: &str) {
        let comp = self.inner.borrow().active_component.clone();
        if let Some(c) = comp {
            c.borrow_mut().handle_input(data);
        }
    }

    fn invalidate(&mut self) {
        let comp = self.inner.borrow().active_component.clone();
        if let Some(c) = comp {
            c.borrow_mut().invalidate();
        }
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
}

/// Main bordered interactive settings panel (`/settings`).
pub struct SettingsSelectorComponent {
    settings_list: Rc<RefCell<SettingsList>>,
    container: Container,
}

impl SettingsSelectorComponent {
    /// Creates a new settings selector pre-populated from `config`.
    #[must_use]
    pub fn new(config: SettingsConfig, callbacks: SettingsCallbacks) -> Self {
        let theme = current_theme();
        let supports_images = detect_capabilities_from_process().images.is_some();
        let follow_up_key = key_display_text("app.message.followUp");
        let cycle_thinking_key = key_display_text("app.thinking.cycle");

        let shared_callbacks = Rc::new(RefCell::new(callbacks));
        let current_warnings = Rc::new(RefCell::new(config.warnings));
        let current_notices = Rc::new(RefCell::new(config.notices));
        let current_model_thinking = Rc::new(RefCell::new(config.model_thinking_levels.clone()));

        let mut models_by_key: BTreeMap<String, Model> = BTreeMap::new();
        for model in &config.available_default_models {
            models_by_key.insert(model_setting_key(model), model.clone());
        }
        let models_by_key = Rc::new(models_by_key);
        let current_default_key = models_by_key
            .contains_key(&config.default_model)
            .then(|| config.default_model.clone());
        let current_model_key = config.current_model.as_ref().map(model_setting_key);

        let mut items: Vec<SettingItem> = vec![
            SettingItem {
                id: "autocompact".to_owned(),
                label: "Auto-compact".to_owned(),
                description: Some("Automatically compact context when it gets too large".to_owned()),
                current_value: config.auto_compact.to_string(),
                values: Some(vec!["true".to_owned(), "false".to_owned()]),
                submenu: None,
            },
            SettingItem {
                id: "steering-mode".to_owned(),
                label: "Steering mode".to_owned(),
                description: Some(
                    "Enter while streaming queues steering messages. 'one-at-a-time': deliver one, wait for response. 'all': deliver all at once."
                        .to_owned(),
                ),
                current_value: queue_mode_str(config.steering_mode).to_owned(),
                values: Some(vec!["one-at-a-time".to_owned(), "all".to_owned()]),
                submenu: None,
            },
            SettingItem {
                id: "follow-up-mode".to_owned(),
                label: "Follow-up mode".to_owned(),
                description: Some(format!(
                    "{follow_up_key} queues follow-up messages until agent stops. 'one-at-a-time': deliver one, wait for response. 'all': deliver all at once."
                )),
                current_value: queue_mode_str(config.follow_up_mode).to_owned(),
                values: Some(vec!["one-at-a-time".to_owned(), "all".to_owned()]),
                submenu: None,
            },
            SettingItem {
                id: "transport".to_owned(),
                label: "Transport".to_owned(),
                description: Some("Preferred transport for providers that support multiple transports".to_owned()),
                current_value: transport_str(config.transport).to_owned(),
                values: Some(vec![
                    "sse".to_owned(),
                    "websocket".to_owned(),
                    "websocket-cached".to_owned(),
                    "auto".to_owned(),
                ]),
                submenu: None,
            },
            SettingItem {
                id: "share-destination".to_owned(),
                label: "Session share destination".to_owned(),
                description: Some(
                    "Where to upload sessions with /share (auto prefers Radius when authenticated, otherwise GitHub Gist)"
                        .to_owned(),
                ),
                current_value: config.session_share_destination.as_str().to_owned(),
                values: Some(vec!["auto".to_owned(), "gist".to_owned(), "radius".to_owned()]),
                submenu: None,
            },
            SettingItem {
                id: "http-idle-timeout".to_owned(),
                label: "HTTP idle timeout".to_owned(),
                description: Some(
                    "Maximum idle gap while waiting for HTTP headers or body chunks. Disable for local models that pause longer than five minutes."
                        .to_owned(),
                ),
                current_value: format_http_idle_timeout_ms(config.http_idle_timeout_ms),
                values: Some(
                    HTTP_IDLE_TIMEOUT_CHOICES
                        .iter()
                        .map(|(label, _)| (*label).to_owned())
                        .collect(),
                ),
                submenu: None,
            },
            SettingItem {
                id: "cache-warming-mode".to_owned(),
                label: "Cache warming".to_owned(),
                description: Some(
                    "off; streaming while the agent runs; idle also between runs while continuation stays profitable"
                        .to_owned(),
                ),
                current_value: config.cache_warming_mode.as_str().to_owned(),
                values: Some(
                    CACHE_WARMING_MODES
                        .iter()
                        .map(|m| m.as_str().to_owned())
                        .collect(),
                ),
                submenu: None,
            },
            SettingItem {
                id: "hide-thinking".to_owned(),
                label: "Hide thinking".to_owned(),
                description: Some("Hide thinking blocks in assistant responses".to_owned()),
                current_value: config.hide_thinking_block.to_string(),
                values: Some(vec!["true".to_owned(), "false".to_owned()]),
                submenu: None,
            },
            SettingItem {
                id: "mermaid-rendering".to_owned(),
                label: "Mermaid diagrams".to_owned(),
                description: Some("Render Mermaid code blocks as Unicode diagrams".to_owned()),
                current_value: match config.mermaid_rendering_mode {
                    MermaidRenderingMode::Off => "off",
                    MermaidRenderingMode::Final => "final",
                    MermaidRenderingMode::Streaming => "streaming",
                }
                .to_owned(),
                values: Some(vec!["off".to_owned(), "final".to_owned(), "streaming".to_owned()]),
                submenu: None,
            },
            SettingItem {
                id: "collapse-changelog".to_owned(),
                label: "Collapse changelog".to_owned(),
                description: Some("Show condensed changelog after updates".to_owned()),
                current_value: config.collapse_changelog.to_string(),
                values: Some(vec!["true".to_owned(), "false".to_owned()]),
                submenu: None,
            },
            SettingItem {
                id: "quiet-startup".to_owned(),
                label: "Quiet startup".to_owned(),
                description: Some(
                    "Disable verbose printing at startup (header: keep only the startup header)".to_owned(),
                ),
                current_value: config.quiet_startup.as_str().to_owned(),
                values: Some(vec!["true".to_owned(), "header".to_owned(), "false".to_owned()]),
                submenu: None,
            },
            SettingItem {
                id: "default-project-trust".to_owned(),
                label: "Default project trust".to_owned(),
                description: Some(
                    "Fallback behavior when no extension or saved trust decision decides project trust"
                        .to_owned(),
                ),
                current_value: config.default_project_trust.label().to_owned(),
                values: Some(vec![
                    DefaultProjectTrust::Ask.label().to_owned(),
                    DefaultProjectTrust::Always.label().to_owned(),
                    DefaultProjectTrust::Never.label().to_owned(),
                ]),
                submenu: None,
            },
            SettingItem {
                id: "double-escape-action".to_owned(),
                label: "Double-escape action".to_owned(),
                description: Some("Action when pressing Escape twice with empty editor".to_owned()),
                current_value: config.double_escape_action.as_str().to_owned(),
                values: Some(vec!["tree".to_owned(), "fork".to_owned(), "none".to_owned()]),
                submenu: None,
            },
            SettingItem {
                id: "tree-filter-mode".to_owned(),
                label: "Tree filter mode".to_owned(),
                description: Some("Default filter when opening /tree".to_owned()),
                current_value: config.tree_filter_mode.clone(),
                values: Some(vec![
                    "default".to_owned(),
                    "no-tools".to_owned(),
                    "user-only".to_owned(),
                    "labeled-only".to_owned(),
                    "all".to_owned(),
                ]),
                submenu: None,
            },
        ];

        // Optional warnings submenu
        let w_cb = Rc::clone(&shared_callbacks);
        let w_state = Rc::clone(&current_warnings);
        let w_theme = std::sync::Arc::clone(&theme);
        items.push(SettingItem {
            id: "warnings".to_owned(),
            label: "Warnings".to_owned(),
            description: Some("Enable or disable individual warnings".to_owned()),
            current_value: "configure".to_owned(),
            values: None,
            submenu: Some(Box::new(move |_, done| {
                let row = SettingItem {
                    id: "anthropicExtraUsage".to_owned(),
                    label: "Anthropic extra usage".to_owned(),
                    description: Some(
                        "Warn when Anthropic subscription auth may use paid extra usage".to_owned(),
                    ),
                    current_value: w_state.borrow().anthropic_extra_usage.to_string(),
                    values: Some(vec!["true".to_owned(), "false".to_owned()]),
                    submenu: None,
                };
                let w_s = Rc::clone(&w_state);
                let w_c = Rc::clone(&w_cb);
                Rc::new(RefCell::new(SettingsList::new(
                    vec![row],
                    1,
                    settings_list_theme_arc(std::sync::Arc::clone(&w_theme)),
                    Box::new(move |_, val| {
                        let next = WarningSettings {
                            anthropic_extra_usage: val == "true",
                        };
                        *w_s.borrow_mut() = next;
                        (w_c.borrow_mut().on_warnings_change)(next);
                    }),
                    Box::new(move || *done.borrow_mut() = Some(SubmenuOutcome::default())),
                    SettingsListOptions::default(),
                ))) as SharedComponent
            })),
        });

        // Optional notices submenu
        let n_cb = Rc::clone(&shared_callbacks);
        let n_state = Rc::clone(&current_notices);
        let n_theme = std::sync::Arc::clone(&theme);
        items.push(SettingItem {
            id: "notices".to_owned(),
            label: "Notices".to_owned(),
            description: Some(
                "Notices about cache misses, cache warming, compaction costs and dropped reasoning"
                    .to_owned(),
            ),
            current_value: "configure".to_owned(),
            values: None,
            submenu: Some(Box::new(move |_, done| {
                let cur = *n_state.borrow();
                let rows = vec![
                    SettingItem {
                        id: "cacheMisses".to_owned(),
                        label: "Cache misses".to_owned(),
                        description: Some(
                            "Show a notice when a response re-bills a significant part of the prompt cache"
                                .to_owned(),
                        ),
                        current_value: cur.cache_misses.to_string(),
                        values: Some(vec!["true".to_owned(), "false".to_owned()]),
                        submenu: None,
                    },
                    SettingItem {
                        id: "cacheWarming".to_owned(),
                        label: "Cache warming".to_owned(),
                        description: Some("Show the cost of cache warming requests".to_owned()),
                        current_value: cur.cache_warming.to_string(),
                        values: Some(vec!["true".to_owned(), "false".to_owned()]),
                        submenu: None,
                    },
                    SettingItem {
                        id: "compactionCosts".to_owned(),
                        label: "Compaction costs".to_owned(),
                        description: Some(
                            "Show the cost of compactions and branch summaries".to_owned(),
                        ),
                        current_value: cur.compaction_costs.to_string(),
                        values: Some(vec!["true".to_owned(), "false".to_owned()]),
                        submenu: None,
                    },
                    SettingItem {
                        id: "reasoningDrops".to_owned(),
                        label: "Reasoning drops".to_owned(),
                        description: Some(
                            "Show a notice when a provider drops reasoning items from a request"
                                .to_owned(),
                        ),
                        current_value: cur.reasoning_drops.to_string(),
                        values: Some(vec!["true".to_owned(), "false".to_owned()]),
                        submenu: None,
                    },
                ];
                let n_s = Rc::clone(&n_state);
                let n_c = Rc::clone(&n_cb);
                let visible_rows = rows.len().min(10);
                Rc::new(RefCell::new(SettingsList::new(
                    rows,
                    visible_rows,
                    settings_list_theme_arc(std::sync::Arc::clone(&n_theme)),
                    Box::new(move |id, val| {
                        let shown = val == "true";
                        let mut g = n_s.borrow_mut();
                        match id {
                            "cacheMisses" => g.cache_misses = shown,
                            "cacheWarming" => g.cache_warming = shown,
                            "compactionCosts" => g.compaction_costs = shown,
                            "reasoningDrops" => g.reasoning_drops = shown,
                            _ => {}
                        }
                        (n_c.borrow_mut().on_notice_change)(id, shown);
                    }),
                    Box::new(move || *done.borrow_mut() = Some(SubmenuOutcome::default())),
                    SettingsListOptions::default(),
                ))) as SharedComponent
            })),
        });

        // Per-model thinking level overrides
        let mt_cb = Rc::clone(&shared_callbacks);
        let mt_map = Rc::clone(&current_model_thinking);
        let mt_models = Rc::clone(&models_by_key);
        let mt_models_list = config.available_default_models.clone();
        let mt_global_level = config.thinking_level;
        let mt_cur_key = current_model_key;
        let mt_def_key = current_default_key;
        items.push(SettingItem {
            id: "model-thinking".to_owned(),
            label: "Default thinking level per model".to_owned(),
            description: Some(format!(
                "Override the default thinking level for specific models. {cycle_thinking_key} cycles in-session."
            )),
            current_value: model_thinking_overrides_summary(&config.model_thinking_levels),
            values: None,
            submenu: Some(Box::new(move |_, done| {
                let m_list = mt_models_list.clone();
                let m_cur = mt_cur_key.clone();
                let m_def = mt_def_key.clone();
                let ov_step1 = Rc::clone(&mt_map);
                let ov_step2 = Rc::clone(&mt_map);
                let ov_step2_pre = Rc::clone(&mt_map);
                let models_title = Rc::clone(&mt_models);
                let models_opts = Rc::clone(&mt_models);
                let models_done = Rc::clone(&mt_models);
                let cb_done = Rc::clone(&mt_cb);
                let ov_done = Rc::clone(&mt_map);
                let ov_cancel = Rc::clone(&mt_map);
                let t = current_theme();
                let steps = vec![
                    SteppedSubmenuStep {
                        key: "model".to_owned(),
                        title: Rc::new(|_| "Per-Model Thinking Level".to_owned()),
                        description: Rc::new(|_| "Select a model to configure".to_owned()),
                        options: Rc::new(move |_| {
                            let mut sorted = m_list.clone();
                            sorted.sort_by(|a, b| {
                                let ak = model_setting_key(a);
                                let bk = model_setting_key(b);
                                let a_cur = m_cur.as_deref() == Some(ak.as_str());
                                let b_cur = m_cur.as_deref() == Some(bk.as_str());
                                b_cur
                                    .cmp(&a_cur)
                                    .then_with(|| {
                                        let a_def = m_def.as_deref() == Some(ak.as_str());
                                        let b_def = m_def.as_deref() == Some(bk.as_str());
                                        b_def.cmp(&a_def)
                                    })
                                    .then_with(|| a.provider.as_str().cmp(b.provider.as_str()))
                            });
                            let overrides = ov_step1.borrow();
                            let mut out: Vec<SelectItem> = sorted
                                .iter()
                                .map(|m| {
                                    let key = model_setting_key(m);
                                    SelectItem {
                                        value: key.clone(),
                                        label: format!(
                                            "{} {}",
                                            m.id,
                                            t.fg("muted", &format!("[{}]", m.provider.as_str()))
                                        ),
                                        description: overrides
                                            .get(&key)
                                            .map(|l| level_name(*l).to_owned()),
                                    }
                                })
                                .collect();
                            if out.is_empty() {
                                out.push(SelectItem {
                                    value: "__none__".to_owned(),
                                    label: "No models available".to_owned(),
                                    description: Some(
                                        "Log in to a provider or configure an API key first".to_owned(),
                                    ),
                                });
                            }
                            out
                        }),
                        preselect: Some({
                            let pre = mt_cur_key.clone().or_else(|| mt_def_key.clone());
                            Rc::new(move |_| pre.clone())
                        }),
                        searchable: true,
                        layout: Some(MODEL_PICKER_LAYOUT),
                    },
                    SteppedSubmenuStep {
                        key: "level".to_owned(),
                        title: Rc::new(move |ctx: &StepContext| {
                            let key = ctx.get("model").map(String::as_str).unwrap_or("");
                            let label = models_title
                                .get(key)
                                .map(model_display_label)
                                .unwrap_or_else(|| key.to_owned());
                            format!("Thinking Level for {label}")
                        }),
                        description: Rc::new(|_| "Select default thinking level for this model".to_owned()),
                        options: Rc::new(move |ctx: &StepContext| {
                            let key = ctx.get("model").map(String::as_str).unwrap_or("");
                            let Some(model) = models_opts.get(key) else {
                                return Vec::new();
                            };
                            let levels = if model.reasoning {
                                supported_thinking_levels(model)
                            } else {
                                vec![ModelThinkingLevel::Off]
                            };
                            let active = ov_step2.borrow().get(key).copied();
                            let mut out: Vec<SelectItem> = levels
                                .into_iter()
                                .map(|level| SelectItem {
                                    value: level_name(level).to_owned(),
                                    label: format!(
                                        "{}{}",
                                        if active == Some(level) { "✓ " } else { "  " },
                                        level_name(level)
                                    ),
                                    description: Some(thinking_description(level).to_owned()),
                                })
                                .collect();
                            if active.is_some() {
                                out.push(SelectItem {
                                    value: CLEAR_OVERRIDE_VALUE.to_owned(),
                                    label: "  (clear override)".to_owned(),
                                    description: Some(format!(
                                        "Revert to global default ({})",
                                        level_name(mt_global_level)
                                    )),
                                });
                            }
                            out
                        }),
                        preselect: Some(Rc::new(move |ctx: &StepContext| {
                            let key = ctx.get("model").map(String::as_str).unwrap_or("");
                            ov_step2_pre
                                .borrow()
                                .get(key)
                                .map(|l| level_name(*l).to_owned())
                        })),
                        searchable: false,
                        layout: None,
                    },
                ];
                Rc::new(RefCell::new(SteppedSubmenu::new(
                    steps,
                    Box::new(move |selections| {
                        let Some(model_key) = selections.get("model") else {
                            return;
                        };
                        let Some(model) = models_done.get(model_key) else {
                            return;
                        };
                        let level_val = selections.get("level").map(String::as_str).unwrap_or("");
                        if level_val == CLEAR_OVERRIDE_VALUE {
                            (cb_done.borrow_mut().on_model_thinking_level_remove)(
                                model.provider.as_str(),
                                &model.id,
                            );
                            ov_done.borrow_mut().remove(model_key);
                        } else if let Some(level) = parse_thinking_level(level_val) {
                            (cb_done.borrow_mut().on_model_thinking_level_change)(
                                model.provider.as_str(),
                                &model.id,
                                level,
                            );
                            ov_done.borrow_mut().insert(model_key.clone(), level);
                        }
                    }),
                    Box::new(move || {
                        let summary = model_thinking_overrides_summary(&ov_cancel.borrow());
                        *done.borrow_mut() = Some(SubmenuOutcome {
                            selected_value: Some(summary),
                            navigate_to: None,
                        });
                    }),
                    SteppedSubmenuOptions {
                        loop_on_complete: true,
                        ..SteppedSubmenuOptions::default()
                    },
                ))) as SharedComponent
            })),
        });

        items.extend([
            SettingItem {
                id: "tui-mode".to_owned(),
                label: "TUI mode".to_owned(),
                description: Some(
                    "Interface layout; regular mode uses the terminal's normal scrollback"
                        .to_owned(),
                ),
                current_value: config.tui_mode.as_str().to_owned(),
                values: Some(vec!["regular".to_owned(), "fullscreen".to_owned()]),
                submenu: None,
            },
            SettingItem {
                id: "fullscreen-exit-output".to_owned(),
                label: "Fullscreen exit output".to_owned(),
                description: Some(
                    "Print the transcript or only a session resume hint when exiting fullscreen mode"
                        .to_owned(),
                ),
                current_value: config.fullscreen_exit_output.as_str().to_owned(),
                values: Some(vec!["transcript".to_owned(), "resume-hint".to_owned()]),
                submenu: None,
            },
            SettingItem {
                id: "fullscreen-scrollbar".to_owned(),
                label: "Fullscreen scrollbar".to_owned(),
                description: Some(
                    "Scrollbar behavior in fullscreen mode; has no effect in regular mode"
                        .to_owned(),
                ),
                current_value: scrollbar_str(config.fullscreen_scrollbar).to_owned(),
                values: Some(vec![
                    "auto".to_owned(),
                    "always".to_owned(),
                    "hidden".to_owned(),
                ]),
                submenu: None,
            },
            SettingItem {
                id: "fullscreen-copy-on-select".to_owned(),
                label: "Fullscreen copy on select".to_owned(),
                description: Some(format!(
                    "Automatically copy selected text in fullscreen mode; disable to copy selections with {}",
                    key_display_text("app.message.copy")
                )),
                current_value: config.fullscreen_copy_on_select.to_string(),
                values: Some(vec!["true".to_owned(), "false".to_owned()]),
                submenu: None,
            },
            SettingItem {
                id: "fullscreen-wheel-scroll-lines".to_owned(),
                label: "Fullscreen wheel scrolling".to_owned(),
                description: Some(
                    "Lines per mouse-wheel event in fullscreen mode; 'auto' speeds up fast wheel spins where the terminal does not"
                        .to_owned(),
                ),
                current_value: wheel_lines_str(config.fullscreen_wheel_scroll_lines),
                values: Some(build_wheel_choices(config.fullscreen_wheel_scroll_lines)),
                submenu: None,
            },
        ]);

        let t_cb = Rc::clone(&shared_callbacks);
        let t_avail = config.available_themes.clone();
        let t_term = config.terminal_theme;
        items.push(SettingItem {
            id: "theme".to_owned(),
            label: "Theme".to_owned(),
            description: Some("Color theme for the interface".to_owned()),
            current_value: config.current_theme.clone(),
            values: None,
            submenu: Some(Box::new(move |curr, done| {
                Rc::new(RefCell::new(ThemeSubmenu::new(
                    curr,
                    t_term,
                    t_avail.clone(),
                    Rc::clone(&t_cb),
                    done,
                ))) as SharedComponent
            })),
        });

        let mut insert_at = 1usize;
        if supports_images {
            items.insert(
                insert_at,
                SettingItem {
                    id: "show-images".to_owned(),
                    label: "Show images".to_owned(),
                    description: Some("Render images inline in terminal".to_owned()),
                    current_value: config.show_images.to_string(),
                    values: Some(vec!["true".to_owned(), "false".to_owned()]),
                    submenu: None,
                },
            );
            insert_at += 1;
            items.insert(
                insert_at,
                SettingItem {
                    id: "image-width-cells".to_owned(),
                    label: "Image width".to_owned(),
                    description: Some("Preferred inline image width in terminal cells".to_owned()),
                    current_value: config.image_width_cells.to_string(),
                    values: Some(vec!["60".to_owned(), "80".to_owned(), "120".to_owned()]),
                    submenu: None,
                },
            );
            insert_at += 1;
        }

        let extra_toggles = [
            SettingItem {
                id: "auto-resize-images".to_owned(),
                label: "Auto-resize images".to_owned(),
                description: Some(
                    "Resize large images to 2000x2000 max for better model compatibility"
                        .to_owned(),
                ),
                current_value: config.auto_resize_images.to_string(),
                values: Some(vec!["true".to_owned(), "false".to_owned()]),
                submenu: None,
            },
            SettingItem {
                id: "block-images".to_owned(),
                label: "Block images".to_owned(),
                description: Some("Prevent images from being sent to LLM providers".to_owned()),
                current_value: config.block_images.to_string(),
                values: Some(vec!["true".to_owned(), "false".to_owned()]),
                submenu: None,
            },
            SettingItem {
                id: "skill-commands".to_owned(),
                label: "Skill commands".to_owned(),
                description: Some("Register skills as /skill:name commands".to_owned()),
                current_value: config.enable_skill_commands.to_string(),
                values: Some(vec!["true".to_owned(), "false".to_owned()]),
                submenu: None,
            },
            SettingItem {
                id: "show-hardware-cursor".to_owned(),
                label: "Show hardware cursor".to_owned(),
                description: Some(
                    "Use the terminal cursor instead of dpi's drawn cursor".to_owned(),
                ),
                current_value: config.show_hardware_cursor.to_string(),
                values: Some(vec!["true".to_owned(), "false".to_owned()]),
                submenu: None,
            },
            SettingItem {
                id: "editor-padding".to_owned(),
                label: "Editor padding".to_owned(),
                description: Some("Horizontal padding for input editor (0-3)".to_owned()),
                current_value: config.editor_padding_x.to_string(),
                values: Some(vec![
                    "0".to_owned(),
                    "1".to_owned(),
                    "2".to_owned(),
                    "3".to_owned(),
                ]),
                submenu: None,
            },
            SettingItem {
                id: "output-padding".to_owned(),
                label: "Output padding".to_owned(),
                description: Some(
                    "Horizontal padding for messages, tool output, and command output".to_owned(),
                ),
                current_value: config.output_pad.to_string(),
                values: Some(vec!["0".to_owned(), "1".to_owned()]),
                submenu: None,
            },
            SettingItem {
                id: "autocomplete-max-visible".to_owned(),
                label: "Autocomplete max items".to_owned(),
                description: Some("Max visible items in autocomplete dropdown (3-20)".to_owned()),
                current_value: config.autocomplete_max_visible.to_string(),
                values: Some(vec![
                    "3".to_owned(),
                    "5".to_owned(),
                    "7".to_owned(),
                    "10".to_owned(),
                    "15".to_owned(),
                    "20".to_owned(),
                ]),
                submenu: None,
            },
            SettingItem {
                id: "clear-on-shrink".to_owned(),
                label: "Clear on shrink".to_owned(),
                description: Some(
                    "Clear empty rows when content shrinks (may cause flicker)".to_owned(),
                ),
                current_value: config.clear_on_shrink.to_string(),
                values: Some(vec!["true".to_owned(), "false".to_owned()]),
                submenu: None,
            },
            SettingItem {
                id: "terminal-progress".to_owned(),
                label: "Terminal progress".to_owned(),
                description: Some(
                    "Show OSC 9;4 progress indicators in the terminal tab bar".to_owned(),
                ),
                current_value: config.show_terminal_progress.to_string(),
                values: Some(vec!["true".to_owned(), "false".to_owned()]),
                submenu: None,
            },
        ];
        items.splice(insert_at..insert_at, extra_toggles);

        let change_cb = Rc::clone(&shared_callbacks);
        let cancel_cb = Rc::clone(&shared_callbacks);
        let settings_list = Rc::new(RefCell::new(SettingsList::new(
            items,
            10,
            settings_list_theme_arc(theme),
            Box::new(move |id, new_value| {
                let mut cb = change_cb.borrow_mut();
                match id {
                    "autocompact" => (cb.on_auto_compact_change)(new_value == "true"),
                    "show-images" => (cb.on_show_images_change)(new_value == "true"),
                    "image-width-cells" => {
                        if let Ok(n) = new_value.parse::<usize>() {
                            (cb.on_image_width_cells_change)(n);
                        }
                    }
                    "auto-resize-images" => (cb.on_auto_resize_images_change)(new_value == "true"),
                    "block-images" => (cb.on_block_images_change)(new_value == "true"),
                    "skill-commands" => (cb.on_enable_skill_commands_change)(new_value == "true"),
                    "steering-mode" => {
                        if let Some(m) = parse_queue_mode(new_value) {
                            (cb.on_steering_mode_change)(m);
                        }
                    }
                    "follow-up-mode" => {
                        if let Some(m) = parse_queue_mode(new_value) {
                            (cb.on_follow_up_mode_change)(m);
                        }
                    }
                    "transport" => {
                        if let Some(t) = parse_transport(new_value) {
                            (cb.on_transport_change)(t);
                        }
                    }
                    "share-destination" => {
                        if let Some(d) = SessionShareDestination::parse(new_value) {
                            (cb.on_session_share_destination_change)(d);
                        }
                    }
                    "http-idle-timeout" => {
                        if let Some((_, ms)) = HTTP_IDLE_TIMEOUT_CHOICES
                            .iter()
                            .find(|(label, _)| *label == new_value)
                        {
                            (cb.on_http_idle_timeout_ms_change)(*ms);
                        }
                    }
                    "cache-warming-mode" => {
                        if let Some(m) = CacheWarmingMode::parse(new_value) {
                            (cb.on_cache_warming_mode_change)(m);
                        }
                    }
                    "hide-thinking" => (cb.on_hide_thinking_block_change)(new_value == "true"),
                    "mermaid-rendering" => {
                        (cb.on_mermaid_rendering_mode_change)(MermaidRenderingMode::from_setting(
                            new_value,
                        ));
                    }
                    "collapse-changelog" => (cb.on_collapse_changelog_change)(new_value == "true"),
                    "quiet-startup" => {
                        let q = match new_value {
                            "header" => QuietStartup::Header,
                            "true" => QuietStartup::True,
                            _ => QuietStartup::False,
                        };
                        (cb.on_quiet_startup_change)(q);
                    }
                    "default-project-trust" => {
                        if let Some(t) = DefaultProjectTrust::from_label(new_value) {
                            (cb.on_default_project_trust_change)(t);
                        }
                    }
                    "double-escape-action" => {
                        if let Some(a) = DoubleEscapeAction::parse(new_value) {
                            (cb.on_double_escape_action_change)(a);
                        }
                    }
                    "tree-filter-mode" => (cb.on_tree_filter_mode_change)(new_value),
                    "show-hardware-cursor" => {
                        (cb.on_show_hardware_cursor_change)(new_value == "true");
                    }
                    "editor-padding" => {
                        if let Ok(n) = new_value.parse::<usize>() {
                            (cb.on_editor_padding_x_change)(n);
                        }
                    }
                    "output-padding" => {
                        let n = usize::from(new_value != "0");
                        (cb.on_output_pad_change)(n);
                    }
                    "autocomplete-max-visible" => {
                        if let Ok(n) = new_value.parse::<usize>() {
                            (cb.on_autocomplete_max_visible_change)(n);
                        }
                    }
                    "clear-on-shrink" => (cb.on_clear_on_shrink_change)(new_value == "true"),
                    "terminal-progress" => {
                        (cb.on_show_terminal_progress_change)(new_value == "true");
                    }
                    "tui-mode" => {
                        if let Some(m) = TuiMode::parse(new_value) {
                            (cb.on_tui_mode_change)(m);
                        }
                    }
                    "fullscreen-exit-output" => {
                        if let Some(o) = FullscreenExitOutput::parse(new_value) {
                            (cb.on_fullscreen_exit_output_change)(o);
                        }
                    }
                    "fullscreen-scrollbar" => {
                        if let Some(s) = parse_scrollbar(new_value) {
                            (cb.on_fullscreen_scrollbar_change)(s);
                        }
                    }
                    "fullscreen-copy-on-select" => {
                        (cb.on_fullscreen_copy_on_select_change)(new_value == "true");
                    }
                    "fullscreen-wheel-scroll-lines" => {
                        let val = if new_value == "auto" {
                            WheelScrollLines::Auto
                        } else if let Ok(n) = new_value.parse::<u32>() {
                            WheelScrollLines::Fixed(n)
                        } else {
                            return;
                        };
                        (cb.on_fullscreen_wheel_scroll_lines_change)(val);
                    }
                    "theme" => (cb.on_theme_change)(new_value),
                    _ => {}
                }
            }),
            Box::new(move || (cancel_cb.borrow_mut().on_cancel)()),
            SettingsListOptions {
                enable_search: true,
            },
        )));

        let mut container = Container::new();
        container
            .add_child(Rc::new(RefCell::new(DynamicBorder::from_active_theme())) as SharedComponent);
        container.add_child(Rc::clone(&settings_list) as SharedComponent);
        container
            .add_child(Rc::new(RefCell::new(DynamicBorder::from_active_theme())) as SharedComponent);

        Self {
            settings_list,
            container,
        }
    }

    /// Underlying [`SettingsList`] handle.
    #[must_use]
    pub fn settings_list(&self) -> &Rc<RefCell<SettingsList>> {
        &self.settings_list
    }
}

fn build_wheel_choices(current: WheelScrollLines) -> Vec<String> {
    let mut fixed = vec![1u32, 2, 3, 5, 10];
    if let WheelScrollLines::Fixed(n) = current
        && !fixed.contains(&n)
    {
        fixed.push(n);
    }
    fixed.sort_unstable();
    let mut out = vec!["auto".to_owned()];
    out.extend(fixed.into_iter().map(|n| n.to_string()));
    out
}

impl Component for SettingsSelectorComponent {
    fn is_focusable(&self) -> bool {
        true
    }

    fn captures_viewport_input(&self) -> bool {
        true
    }

    fn render(&self, width: usize) -> Vec<String> {
        self.container.render(width)
    }

    fn handle_input(&mut self, data: &str) {
        self.settings_list.borrow_mut().handle_input(data);
    }

    fn invalidate(&mut self) {
        self.container.invalidate();
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    fn sample_config() -> SettingsConfig {
        SettingsConfig {
            auto_compact: true,
            default_model: "anthropic/claude-sonnet-4-5".to_owned(),
            current_model: None,
            available_default_models: Vec::new(),
            show_images: true,
            image_width_cells: 60,
            auto_resize_images: true,
            block_images: false,
            enable_skill_commands: true,
            steering_mode: QueueMode::OneAtATime,
            follow_up_mode: QueueMode::OneAtATime,
            transport: Transport::Auto,
            session_share_destination: SessionShareDestination::Auto,
            http_idle_timeout_ms: 300_000.0,
            cache_warming_mode: CacheWarmingMode::Idle,
            thinking_level: ModelThinkingLevel::Medium,
            model_thinking_levels: BTreeMap::new(),
            current_theme: SYSTEM_THEME_NAME.to_owned(),
            terminal_theme: TerminalTheme::Dark,
            available_themes: vec![SYSTEM_THEME_NAME.to_owned(), "dark".to_owned()],
            hide_thinking_block: false,
            mermaid_rendering_mode: MermaidRenderingMode::Final,
            collapse_changelog: false,
            double_escape_action: DoubleEscapeAction::Tree,
            tree_filter_mode: "default".to_owned(),
            show_hardware_cursor: false,
            editor_padding_x: 1,
            output_pad: 1,
            autocomplete_max_visible: 5,
            quiet_startup: QuietStartup::False,
            default_project_trust: DefaultProjectTrust::Ask,
            clear_on_shrink: false,
            show_terminal_progress: true,
            tui_mode: TuiMode::Regular,
            fullscreen_exit_output: FullscreenExitOutput::Transcript,
            fullscreen_scrollbar: ScrollViewScrollbar::Auto,
            fullscreen_copy_on_select: true,
            fullscreen_wheel_scroll_lines: WheelScrollLines::Auto,
            warnings: WarningSettings::default(),
            notices: NoticeSettings::default(),
        }
    }

    fn noop_callbacks(auto_compact: Rc<Cell<bool>>) -> SettingsCallbacks {
        SettingsCallbacks {
            on_auto_compact_change: Box::new(move |v| auto_compact.set(v)),
            on_show_images_change: Box::new(|_| {}),
            on_image_width_cells_change: Box::new(|_| {}),
            on_auto_resize_images_change: Box::new(|_| {}),
            on_block_images_change: Box::new(|_| {}),
            on_enable_skill_commands_change: Box::new(|_| {}),
            on_steering_mode_change: Box::new(|_| {}),
            on_follow_up_mode_change: Box::new(|_| {}),
            on_transport_change: Box::new(|_| {}),
            on_session_share_destination_change: Box::new(|_| {}),
            on_http_idle_timeout_ms_change: Box::new(|_| {}),
            on_cache_warming_mode_change: Box::new(|_| {}),
            on_model_thinking_level_change: Box::new(|_, _, _| {}),
            on_model_thinking_level_remove: Box::new(|_, _| {}),
            on_theme_change: Box::new(|_| {}),
            on_theme_preview: None,
            on_hide_thinking_block_change: Box::new(|_| {}),
            on_mermaid_rendering_mode_change: Box::new(|_| {}),
            on_collapse_changelog_change: Box::new(|_| {}),
            on_double_escape_action_change: Box::new(|_| {}),
            on_tree_filter_mode_change: Box::new(|_| {}),
            on_show_hardware_cursor_change: Box::new(|_| {}),
            on_editor_padding_x_change: Box::new(|_| {}),
            on_output_pad_change: Box::new(|_| {}),
            on_autocomplete_max_visible_change: Box::new(|_| {}),
            on_quiet_startup_change: Box::new(|_| {}),
            on_default_project_trust_change: Box::new(|_| {}),
            on_clear_on_shrink_change: Box::new(|_| {}),
            on_show_terminal_progress_change: Box::new(|_| {}),
            on_tui_mode_change: Box::new(|_| {}),
            on_fullscreen_exit_output_change: Box::new(|_| {}),
            on_fullscreen_scrollbar_change: Box::new(|_| {}),
            on_fullscreen_copy_on_select_change: Box::new(|_| {}),
            on_fullscreen_wheel_scroll_lines_change: Box::new(|_| {}),
            on_warnings_change: Box::new(|_| {}),
            on_notice_change: Box::new(|_, _| {}),
            on_cancel: Box::new(|| {}),
        }
    }

    #[test]
    fn renders_settings_and_toggles_first_row() {
        let flag = Rc::new(Cell::new(true));
        let mut comp =
            SettingsSelectorComponent::new(sample_config(), noop_callbacks(Rc::clone(&flag)));
        let rendered = comp.render(100).join("\n");
        assert!(rendered.contains("Auto-compact"));

        // The first row is selected, so Enter toggles it. Do this before scrolling: the assertion is
        // about the toggle, not about where the selection is afterwards.
        comp.handle_input("\r");
        assert!(!flag.get());

        // The list shows ten rows at a time, as the original does (`Math.min(items.length, 10)`), so
        // the Theme row is reached by scrolling rather than drawn on the first page.
        let mut reached_theme = false;
        for _ in 0..60 {
            if comp.render(100).join("\n").contains("Theme") {
                reached_theme = true;
                break;
            }
            comp.handle_input("\u{1b}[B");
        }
        assert!(reached_theme, "the Theme row is reachable by scrolling");
    }
}

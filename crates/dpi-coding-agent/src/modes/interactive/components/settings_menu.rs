// The values and callbacks that mount the `/settings` selector over the real settings document.
//
// `showSettingsSelector` in `interactive-mode.ts` is thirty `settingsManager.getX()` reads and
// thirty-four callbacks that write the same settings back. The component
// (`components/settings_selector.rs`) takes both as plain data, so this module is that translation and
// nothing else: every read applies the getter's own rule (fallback, clamping, "only the global
// document") and every callback writes the key the getter reads, and reports the same status line.
//
// The original's accessors live on `SettingsManager`; the port's `SettingsManager` exposes the document
// and `set_global`, not one typed method per key, so the typed rules are here instead. That is the one
// place the port differs in shape: a caller that reads a key gets the same answer, and a caller that
// changes one writes the same path.
//
// Two settings are read from the global document only, because the original does: `cacheWarming` (it
// costs money, so a project file must not enable it) and `defaultProjectTrust`
// (`getDefaultProjectTrust` reads `globalSettings`).

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;

use dpi_agent::QueueMode;
use dpi_ai_core::{ModelThinkingLevel, Transport};
use dpi_tui::components::scroll_view::ScrollViewScrollbar;
use dpi_tui::wheel_scroll::WheelScrollLines;
use serde_json::Value as Json;

use crate::core::agent_session::AgentSession;
use crate::core::agent_session::config::ModelMutationOptions;
use crate::core::cache_warmer::CacheWarmingMode;
use crate::core::http_dispatcher::{
    DEFAULT_HTTP_IDLE_TIMEOUT_MS, format_http_idle_timeout_ms, parse_http_idle_timeout_ms,
};
use crate::core::model_resolver::level_name;
use crate::defaults::DEFAULT_THINKING_LEVEL;
use crate::modes::interactive::components::mermaid::MermaidRenderingMode;
use crate::modes::interactive::components::settings_selector::{
    DefaultProjectTrust, DoubleEscapeAction, FullscreenExitOutput, NoticeSettings, QuietStartup,
    SessionShareDestination, SettingsCallbacks, SettingsConfig, TuiMode, WarningSettings,
    parse_scrollbar, parse_thinking_level, parse_transport, scrollbar_str, transport_str,
};
use crate::modes::interactive::theme::theme::{
    SYSTEM_THEME_NAME, current_theme_name, get_available_themes, get_terminal_theme,
    resolve_theme_setting, set_theme,
};
use crate::settings_defaults::SETTINGS_DEFAULTS;
use crate::settings_manager::{SettingsManager, SettingsScope, SettingsStorage};

/// The two settings documents the menu reads and writes.
///
/// A settings file is the user's, and a value of the wrong type is ignored so the getter falls back,
/// which is why the reads here are typed per key rather than one `get`.
pub trait SettingsMenuSettings {
    /// A value from the merged document.
    fn get(&self, path: &str) -> Option<Json>;
    /// A value from the global document alone, which two getters read.
    fn get_global(&self, path: &str) -> Option<Json> {
        self.get(path)
    }
    /// Writes one global setting and flushes it. The original's `markModified` plus `save`.
    fn set(&self, path: &str, value: Json) -> Result<(), String>;
}

/// A [`SettingsMenuSettings`] over a live [`SettingsManager`], which is what the interactive host mounts.
///
/// A fresh manager is not created per write: the menu's reads and writes have to agree with each other
/// while it is open, and re-reading the files between a write and the next read would let another dpi
/// process's change appear in the middle of a click.
pub struct LiveSettings {
    manager: RefCell<SettingsManager>,
}

impl LiveSettings {
    /// A menu store over `storage`, loading both documents the way startup does.
    #[must_use]
    pub fn new(storage: Box<dyn SettingsStorage>, project_trusted: bool) -> Self {
        Self {
            manager: RefCell::new(SettingsManager::new(storage, project_trusted)),
        }
    }
}

impl SettingsMenuSettings for LiveSettings {
    fn get(&self, path: &str) -> Option<Json> {
        self.manager.borrow().value_at(path).cloned()
    }

    fn get_global(&self, path: &str) -> Option<Json> {
        let manager = self.manager.borrow();
        path.split('.')
            .try_fold(manager.global_settings(), |value, key| value.get(key))
            .cloned()
    }

    fn set(&self, path: &str, value: Json) -> Result<(), String> {
        let mut manager = self.manager.borrow_mut();
        manager.set_global(path, value);
        manager.flush(SettingsScope::Global)
    }
}

fn string(store: &dyn SettingsMenuSettings, path: &str) -> Option<String> {
    store
        .get(path)
        .and_then(|value| value.as_str().map(str::to_owned))
}

fn boolean(store: &dyn SettingsMenuSettings, path: &str, fallback: bool) -> bool {
    store
        .get(path)
        .and_then(|value| value.as_bool())
        .unwrap_or(fallback)
}

fn number(store: &dyn SettingsMenuSettings, path: &str) -> Option<f64> {
    store.get(path).and_then(|value| value.as_f64())
}

fn thinking_levels(store: &dyn SettingsMenuSettings) -> BTreeMap<String, ModelThinkingLevel> {
    let mut out = BTreeMap::new();
    let Some(levels) = store.get("modelThinkingLevels") else {
        return out;
    };
    let Some(object) = levels.as_object() else {
        return out;
    };
    for (key, value) in object.iter() {
        if let Some(level) = value.as_str().and_then(parse_thinking_level) {
            out.insert(key.to_owned(), level);
        }
    }
    out
}

fn levels_json(levels: &BTreeMap<String, ModelThinkingLevel>) -> Json {
    Json::Object(
        levels
            .iter()
            .map(|(key, level)| (key.clone(), Json::String(level_name(*level).to_owned())))
            .collect(),
    )
}

fn warnings(store: &dyn SettingsMenuSettings) -> WarningSettings {
    WarningSettings {
        anthropic_extra_usage: boolean(
            store,
            "warnings.anthropicExtraUsage",
            SETTINGS_DEFAULTS.warnings.anthropic_extra_usage,
        ),
    }
}

fn notices(store: &dyn SettingsMenuSettings) -> NoticeSettings {
    NoticeSettings {
        cache_misses: boolean(
            store,
            "notices.cacheMisses",
            SETTINGS_DEFAULTS.notices.cache_misses,
        ),
        cache_warming: boolean(
            store,
            "notices.cacheWarming",
            SETTINGS_DEFAULTS.notices.cache_warming,
        ),
        compaction_costs: boolean(
            store,
            "notices.compactionCosts",
            SETTINGS_DEFAULTS.notices.compaction_costs,
        ),
        reasoning_drops: boolean(
            store,
            "notices.reasoningDrops",
            SETTINGS_DEFAULTS.notices.reasoning_drops,
        ),
    }
}

fn wheel_scroll_lines(value: Option<&Json>) -> WheelScrollLines {
    match value {
        Some(Json::String(text)) if text == "auto" => WheelScrollLines::Auto,
        Some(value) => value
            .as_f64()
            .filter(|value| value.is_finite())
            .map(|value| WheelScrollLines::Fixed(value.clamp(1.0, 100.0).floor() as u32))
            .unwrap_or(WheelScrollLines::Auto),
        None => WheelScrollLines::Auto,
    }
}

/// `getTuiMode`: the renderer mode, as the setting and the fallback decide it.
///
/// Only `"regular"` changes the answer; every other value, including a mistyped one, is the default,
/// which is `"fullscreen"` (`settings-defaults.ts:66`). The interactive host reads this before it
/// builds a renderer, and `/settings` shows it as the live mode rather than the raw setting.
#[must_use]
pub fn tui_mode(store: &dyn SettingsMenuSettings) -> TuiMode {
    if string(store, "tuiMode").as_deref() == Some("regular") {
        TuiMode::Regular
    } else {
        TuiMode::parse(SETTINGS_DEFAULTS.tui_mode).unwrap_or(TuiMode::Fullscreen)
    }
}

/// `getFullscreenExitOutput`: what leaving fullscreen leaves on the primary screen.
#[must_use]
pub fn fullscreen_exit_output(store: &dyn SettingsMenuSettings) -> FullscreenExitOutput {
    FullscreenExitOutput::parse(
        string(store, "fullscreenExitOutput")
            .as_deref()
            .unwrap_or(SETTINGS_DEFAULTS.fullscreen_exit_output),
    )
    .unwrap_or(FullscreenExitOutput::Transcript)
}

/// `getFullscreenScrollbar`: the transcript scrollbar's visibility policy in fullscreen.
#[must_use]
pub fn fullscreen_scrollbar(store: &dyn SettingsMenuSettings) -> ScrollViewScrollbar {
    parse_scrollbar(
        string(store, "fullscreenScrollbar")
            .as_deref()
            .unwrap_or(SETTINGS_DEFAULTS.fullscreen_scrollbar),
    )
    .unwrap_or(ScrollViewScrollbar::Auto)
}

/// `getFullscreenCopyOnSelect`: whether a finished selection is copied at once.
#[must_use]
pub fn fullscreen_copy_on_select(store: &dyn SettingsMenuSettings) -> bool {
    boolean(
        store,
        "fullscreenCopyOnSelect",
        SETTINGS_DEFAULTS.fullscreen_copy_on_select,
    )
}

/// `getFullscreenWheelScrollLines`: lines per wheel event in fullscreen, `auto` or clamped 1-100.
#[must_use]
pub fn fullscreen_wheel_scroll_lines(store: &dyn SettingsMenuSettings) -> WheelScrollLines {
    wheel_scroll_lines(store.get("fullscreenWheelScrollLines").as_ref())
}

/// `showSettingsSelector`'s configuration object.
#[must_use]
pub fn config(
    store: &dyn SettingsMenuSettings,
    session: &AgentSession,
    tui_mode: TuiMode,
) -> SettingsConfig {
    let default_model = match (
        string(store, "defaultProvider"),
        string(store, "defaultModel"),
    ) {
        (Some(provider), Some(id)) if !provider.is_empty() && !id.is_empty() => {
            format!("{provider}/{id}")
        }
        _ => "not set".to_owned(),
    };
    let tree_filter_mode = match string(store, "treeFilterMode").as_deref() {
        Some(mode @ ("no-tools" | "user-only" | "labeled-only" | "all" | "default")) => {
            mode.to_owned()
        }
        _ => SETTINGS_DEFAULTS.tree_filter_mode.to_owned(),
    };
    let clear_on_shrink = store
        .get("terminal.clearOnShrink")
        .and_then(|value| value.as_bool())
        .or_else(|| (std::env::var("DPI_CLEAR_ON_SHRINK").as_deref() == Ok("1")).then_some(true))
        .unwrap_or(SETTINGS_DEFAULTS.terminal.clear_on_shrink);
    let output_pad = if number(store, "outputPad") == Some(0.0) {
        0
    } else {
        SETTINGS_DEFAULTS.output_pad as usize
    };
    let show_hardware_cursor = store
        .get("showHardwareCursor")
        .and_then(|value| value.as_bool())
        .unwrap_or_else(|| std::env::var("DPI_HARDWARE_CURSOR").as_deref() == Ok("1"));
    SettingsConfig {
        auto_compact: session.auto_compaction_enabled(),
        default_model,
        current_model: session.model(),
        available_default_models: session.dependencies().models.available_models(),
        show_images: boolean(
            store,
            "terminal.showImages",
            SETTINGS_DEFAULTS.terminal.show_images,
        ),
        image_width_cells: number(store, "terminal.imageWidthCells")
            .filter(|value| value.is_finite())
            .map_or(
                SETTINGS_DEFAULTS.terminal.image_width_cells as usize,
                |value| (value.floor() as i64).max(1) as usize,
            ),
        auto_resize_images: boolean(
            store,
            "images.autoResize",
            SETTINGS_DEFAULTS.images.auto_resize,
        ),
        block_images: boolean(
            store,
            "images.blockImages",
            SETTINGS_DEFAULTS.images.block_images,
        ),
        enable_skill_commands: boolean(
            store,
            "enableSkillCommands",
            SETTINGS_DEFAULTS.enable_skill_commands,
        ),
        steering_mode: session.steering_mode(),
        follow_up_mode: session.follow_up_mode(),
        transport: string(store, "transport")
            .as_deref()
            .and_then(parse_transport)
            .or_else(|| parse_transport(SETTINGS_DEFAULTS.transport))
            .unwrap_or(Transport::Auto),
        session_share_destination: SessionShareDestination::parse(
            string(store, "sessionShareDestination")
                .as_deref()
                .unwrap_or(SETTINGS_DEFAULTS.session_share_destination),
        )
        .unwrap_or(SessionShareDestination::Auto),
        http_idle_timeout_ms: store
            .get("httpIdleTimeoutMs")
            .map(dpi_ai_core::JsonValue::from)
            .as_ref()
            .and_then(parse_http_idle_timeout_ms)
            .unwrap_or(DEFAULT_HTTP_IDLE_TIMEOUT_MS),
        cache_warming_mode: CacheWarmingMode::from_setting(
            store
                .get_global("cacheWarming")
                .and_then(|value| value.as_str().map(str::to_owned))
                .as_deref(),
        ),
        thinking_level: session
            .settings()
            .default_thinking_level()
            .unwrap_or(DEFAULT_THINKING_LEVEL),
        model_thinking_levels: thinking_levels(store),
        current_theme: string(store, "theme")
            .or_else(current_theme_name)
            .unwrap_or_else(|| SYSTEM_THEME_NAME.to_owned()),
        terminal_theme: get_terminal_theme(),
        available_themes: get_available_themes(),
        hide_thinking_block: boolean(
            store,
            "hideThinkingBlock",
            SETTINGS_DEFAULTS.hide_thinking_block,
        ),
        mermaid_rendering_mode: MermaidRenderingMode::from_setting(
            string(store, "markdown.mermaid")
                .as_deref()
                .unwrap_or(SETTINGS_DEFAULTS.markdown.mermaid),
        ),
        collapse_changelog: boolean(
            store,
            "collapseChangelog",
            SETTINGS_DEFAULTS.collapse_changelog,
        ),
        double_escape_action: DoubleEscapeAction::parse(
            string(store, "doubleEscapeAction")
                .as_deref()
                .unwrap_or(SETTINGS_DEFAULTS.double_escape_action),
        )
        .unwrap_or(DoubleEscapeAction::Tree),
        tree_filter_mode,
        show_hardware_cursor,
        editor_padding_x: number(store, "editorPaddingX")
            .map_or(SETTINGS_DEFAULTS.editor_padding_x as usize, |value| {
                (value.floor() as i64).clamp(0, 3) as usize
            }),
        output_pad,
        autocomplete_max_visible: number(store, "autocompleteMaxVisible").map_or(
            SETTINGS_DEFAULTS.autocomplete_max_visible as usize,
            |value| (value.floor() as i64).clamp(3, 20) as usize,
        ),
        quiet_startup: match store.get("quietStartup") {
            Some(Json::String(text)) if text == "header" => QuietStartup::Header,
            Some(value) if value.as_bool() == Some(true) => QuietStartup::True,
            _ => QuietStartup::False,
        },
        default_project_trust: DefaultProjectTrust::from_setting(
            store
                .get_global("defaultProjectTrust")
                .and_then(|value| value.as_str().map(str::to_owned))
                .as_deref(),
        ),
        clear_on_shrink,
        show_terminal_progress: boolean(
            store,
            "terminal.showTerminalProgress",
            SETTINGS_DEFAULTS.terminal.show_terminal_progress,
        ),
        tui_mode,
        fullscreen_exit_output: fullscreen_exit_output(store),
        fullscreen_scrollbar: fullscreen_scrollbar(store),
        fullscreen_copy_on_select: fullscreen_copy_on_select(store),
        fullscreen_wheel_scroll_lines: fullscreen_wheel_scroll_lines(store),
        warnings: warnings(store),
        notices: notices(store),
    }
}

/// What the menu's callbacks can reach of the running UI.
///
/// The original's callbacks also repaint the chat container and re-apply editor padding. That is the
/// host's, so it is two closures: `status` for the lines the original shows (`HTTP idle timeout: …`,
/// `Cache warming: …`, `TUI mode: …`) and `changed` for "something a repaint would show has changed".
#[derive(Clone)]
pub struct SettingsMenuHost {
    /// Writes one status line.
    pub status: Rc<dyn Fn(&str)>,
    /// Called after every change, once the write was attempted.
    pub changed: Rc<dyn Fn()>,
    /// Closes the selector, which is what the menu's Escape does.
    pub close: Rc<dyn Fn()>,
}

#[derive(Clone)]
struct Menu {
    store: Rc<dyn SettingsMenuSettings>,
    host: SettingsMenuHost,
}

impl Menu {
    fn write(&self, path: &str, value: Json) {
        if let Err(error) = self.store.set(path, value) {
            (self.host.status)(&format!("Failed to save setting: {error}"));
        }
        (self.host.changed)();
    }
}

fn bool_callback(menu: &Menu, path: &'static str) -> Box<dyn FnMut(bool)> {
    let menu = menu.clone();
    Box::new(move |value| menu.write(path, Json::Bool(value)))
}

fn number_callback(menu: &Menu, path: &'static str) -> Box<dyn FnMut(usize)> {
    let menu = menu.clone();
    Box::new(move |value| menu.write(path, Json::from(value as f64)))
}

fn string_callback(menu: &Menu, path: &'static str) -> Box<dyn FnMut(&str)> {
    let menu = menu.clone();
    Box::new(move |value| menu.write(path, Json::String(value.to_owned())))
}

fn enum_callback<T: 'static>(
    menu: &Menu,
    path: &'static str,
    convert: fn(T) -> Json,
) -> Box<dyn FnMut(T)> {
    let menu = menu.clone();
    Box::new(move |value| menu.write(path, convert(value)))
}

fn quiet_startup_json(value: QuietStartup) -> Json {
    match value {
        QuietStartup::True => Json::Bool(true),
        QuietStartup::Header => Json::String("header".to_owned()),
        QuietStartup::False => Json::Bool(false),
    }
}

fn default_project_trust_json(value: DefaultProjectTrust) -> Json {
    Json::String(
        match value {
            DefaultProjectTrust::Ask => "ask",
            DefaultProjectTrust::Always => "always",
            DefaultProjectTrust::Never => "never",
        }
        .to_owned(),
    )
}

fn mermaid_json(value: MermaidRenderingMode) -> Json {
    Json::String(
        match value {
            MermaidRenderingMode::Off => "off",
            MermaidRenderingMode::Final => "final",
            MermaidRenderingMode::Streaming => "streaming",
        }
        .to_owned(),
    )
}

fn warnings_json(value: WarningSettings) -> Json {
    Json::Object(
        [(
            "anthropicExtraUsage".to_owned(),
            Json::Bool(value.anthropic_extra_usage),
        )]
        .into_iter()
        .collect(),
    )
}

fn wheel_lines_json(value: WheelScrollLines) -> Json {
    match value {
        WheelScrollLines::Auto => Json::String("auto".to_owned()),
        WheelScrollLines::Fixed(lines) => Json::from(f64::from(lines.clamp(1, 100))),
    }
}

/// `showSettingsSelector`'s callbacks, writing the settings the original writes.
#[must_use]
pub fn callbacks(
    store: Rc<dyn SettingsMenuSettings>,
    session: AgentSession,
    host: SettingsMenuHost,
) -> SettingsCallbacks {
    let menu = Menu {
        store: Rc::clone(&store),
        host: host.clone(),
    };

    let compact_session = session.clone();
    let compact_menu = menu.clone();
    let steering_session = session.clone();
    let steering_menu = menu.clone();
    let follow_up_session = session.clone();
    let follow_up_menu = menu.clone();

    let transport_menu = menu.clone();
    let share_menu = menu.clone();
    let idle_menu = menu.clone();
    let warming_menu = menu.clone();
    let theme_menu = menu.clone();
    let thinking_menu = menu.clone();
    let thinking_session = session.clone();
    let notice_menu = menu.clone();
    let cancel_host = host.clone();

    SettingsCallbacks {
        on_auto_compact_change: Box::new(move |enabled| {
            compact_session.set_auto_compaction_enabled(enabled);
            (compact_menu.host.changed)();
        }),
        on_show_images_change: bool_callback(&menu, "terminal.showImages"),
        on_image_width_cells_change: number_callback(&menu, "terminal.imageWidthCells"),
        on_auto_resize_images_change: bool_callback(&menu, "images.autoResize"),
        on_block_images_change: bool_callback(&menu, "images.blockImages"),
        on_enable_skill_commands_change: bool_callback(&menu, "enableSkillCommands"),
        on_steering_mode_change: Box::new(move |mode: QueueMode| {
            steering_session.set_steering_mode(mode);
            (steering_menu.host.changed)();
        }),
        on_follow_up_mode_change: Box::new(move |mode: QueueMode| {
            follow_up_session.set_follow_up_mode(mode);
            (follow_up_menu.host.changed)();
        }),
        on_transport_change: enum_callback(&transport_menu, "transport", |value: Transport| {
            Json::String(transport_str(value).to_owned())
        }),
        on_session_share_destination_change: enum_callback(
            &share_menu,
            "sessionShareDestination",
            |value: SessionShareDestination| Json::String(value.as_str().to_owned()),
        ),
        on_http_idle_timeout_ms_change: {
            let menu = idle_menu;
            Box::new(move |value: f64| {
                menu.write("httpIdleTimeoutMs", Json::from(value));
                (menu.host.status)(&format!(
                    "HTTP idle timeout: {}",
                    format_http_idle_timeout_ms(value)
                ));
            })
        },
        on_cache_warming_mode_change: {
            let menu = warming_menu;
            Box::new(move |value: CacheWarmingMode| {
                menu.write("cacheWarming", Json::String(value.as_str().to_owned()));
                (menu.host.status)(&format!("Cache warming: {}", value.as_str()));
            })
        },
        on_model_thinking_level_change: {
            let menu = thinking_menu.clone();
            let session = thinking_session.clone();
            Box::new(
                move |provider: &str, model_id: &str, level: ModelThinkingLevel| {
                    let mut levels = thinking_levels(menu.store.as_ref());
                    let key = format!("{provider}/{model_id}");
                    levels.insert(key, level);
                    menu.write("modelThinkingLevels", levels_json(&levels));
                    if let Some(current) = session.model()
                        && current.provider.as_str() == provider
                        && current.id == model_id
                    {
                        session.set_thinking_level(level, ModelMutationOptions::default());
                    }
                },
            )
        },
        on_model_thinking_level_remove: {
            let menu = thinking_menu;
            let session = thinking_session;
            Box::new(move |provider: &str, model_id: &str| {
                let mut levels = thinking_levels(menu.store.as_ref());
                levels.remove(&format!("{provider}/{model_id}"));
                // The original deletes the whole `modelThinkingLevels` key once it is empty. The port's
                // `SettingsManager` has no global-path removal (`remove_project` is the only one), so an
                // empty object is written here instead: every reader treats it as "no overrides", which
                // is the behaviour; the file keeps `"modelThinkingLevels": {}` where the original omits
                // it. Stated rather than hidden because it is visible in the file.
                menu.write("modelThinkingLevels", levels_json(&levels));
                if let Some(current) = session.model()
                    && current.provider.as_str() == provider
                    && current.id == model_id
                    && let Some(default) = session.settings().default_thinking_level()
                {
                    session.set_thinking_level(default, ModelMutationOptions::default());
                }
            })
        },
        on_theme_change: {
            let menu = theme_menu;
            Box::new(move |setting: &str| {
                menu.write("theme", Json::String(setting.to_owned()));
                apply_theme_setting(setting);
            })
        },
        on_theme_preview: Some(Box::new(apply_theme_setting)),
        on_hide_thinking_block_change: bool_callback(&menu, "hideThinkingBlock"),
        on_mermaid_rendering_mode_change: enum_callback(&menu, "markdown.mermaid", mermaid_json),
        on_collapse_changelog_change: bool_callback(&menu, "collapseChangelog"),
        on_double_escape_action_change: enum_callback(
            &menu,
            "doubleEscapeAction",
            |value: DoubleEscapeAction| Json::String(value.as_str().to_owned()),
        ),
        on_tree_filter_mode_change: string_callback(&menu, "treeFilterMode"),
        on_show_hardware_cursor_change: bool_callback(&menu, "showHardwareCursor"),
        on_editor_padding_x_change: number_callback(&menu, "editorPaddingX"),
        on_output_pad_change: number_callback(&menu, "outputPad"),
        on_autocomplete_max_visible_change: number_callback(&menu, "autocompleteMaxVisible"),
        on_quiet_startup_change: enum_callback(&menu, "quietStartup", quiet_startup_json),
        on_default_project_trust_change: enum_callback(
            &menu,
            "defaultProjectTrust",
            default_project_trust_json,
        ),
        on_clear_on_shrink_change: bool_callback(&menu, "terminal.clearOnShrink"),
        on_show_terminal_progress_change: bool_callback(&menu, "terminal.showTerminalProgress"),
        on_tui_mode_change: {
            let menu = menu.clone();
            Box::new(move |value: TuiMode| {
                menu.write("tuiMode", Json::String(value.as_str().to_owned()));
                (menu.host.status)(&format!("TUI mode: {}", value.as_str()));
            })
        },
        on_fullscreen_exit_output_change: enum_callback(
            &menu,
            "fullscreenExitOutput",
            |value: FullscreenExitOutput| Json::String(value.as_str().to_owned()),
        ),
        on_fullscreen_scrollbar_change: enum_callback(
            &menu,
            "fullscreenScrollbar",
            |value: ScrollViewScrollbar| Json::String(scrollbar_str(value).to_owned()),
        ),
        on_fullscreen_copy_on_select_change: bool_callback(&menu, "fullscreenCopyOnSelect"),
        on_fullscreen_wheel_scroll_lines_change: {
            let menu = menu.clone();
            Box::new(move |value: WheelScrollLines| {
                menu.write("fullscreenWheelScrollLines", wheel_lines_json(value));
            })
        },
        on_warnings_change: enum_callback(&menu, "warnings", warnings_json),
        on_notice_change: {
            let menu = notice_menu;
            Box::new(move |key: &str, shown: bool| {
                menu.write(&format!("notices.{key}"), Json::Bool(shown));
            })
        },
        on_cancel: Box::new(move || (cancel_host.close)()),
    }
}

/// `getOrCreateDeviceId`: the id a login flow records, created and saved on first use.
///
/// A project document cannot supply it (the original ignores project settings here for the same reason:
/// a committed file must not give every clone one id), so only the global document is read and written.
#[must_use]
pub fn device_id(store: &dyn SettingsMenuSettings) -> String {
    if let Some(id) = store
        .get_global("deviceId")
        .and_then(|value| value.as_str().map(str::to_owned))
        .filter(|id| !id.is_empty())
    {
        return id;
    }
    let id = dpi_ai::uuid::uuidv7().unwrap_or_default();
    if !id.is_empty() {
        let _ = store.set("deviceId", Json::String(id.clone()));
    }
    id
}

/// The status line `/settings` reports for the HTTP idle timeout, which the original echoes back.
#[must_use]
pub fn http_idle_timeout_status(store: &dyn SettingsMenuSettings) -> String {
    let value = store
        .get("httpIdleTimeoutMs")
        .map(dpi_ai_core::JsonValue::from)
        .as_ref()
        .and_then(parse_http_idle_timeout_ms)
        .unwrap_or(DEFAULT_HTTP_IDLE_TIMEOUT_MS);
    format!("HTTP idle timeout: {}", format_http_idle_timeout_ms(value))
}

/// The theme a settings value selects, applied to the active theme controller.
fn apply_theme_setting(setting: &str) {
    let name = resolve_theme_setting(Some(setting), get_terminal_theme())
        .unwrap_or_else(|| SYSTEM_THEME_NAME.to_owned());
    let _ = set_theme(&name, false);
}

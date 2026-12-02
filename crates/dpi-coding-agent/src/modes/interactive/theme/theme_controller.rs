// Interactive theme controller, ported from `modes/interactive/theme/theme-controller.ts`.
//
// Applies the configured theme setting immediately, queries the terminal's own colors so the
// `system` theme and terminal-default tokens can adapt cleanly, and keeps auto light/dark theme
// pairs synchronized when the terminal reports scheme changes.

use std::cell::RefCell;
use std::rc::Rc;
use std::time::Instant;

use dpi_tui::terminal_colors::{RgbColor, TerminalColorScheme, TerminalColors};
use dpi_tui::tui::{ColorSchemeListener, Screen, TuiBase};

use crate::modes::interactive::theme::theme::{
    SYSTEM_THEME_NAME, TerminalTheme, Theme, ThemeResult, get_terminal_theme, init_theme,
    mark_terminal_colors_pending, parse_auto_theme_setting, resolve_theme_setting,
    set_terminal_color_scheme, set_terminal_colors, set_theme, set_theme_instance,
};
use crate::settings_manager::SettingsManager;

/// Timeout before falling back to ANSI palette indices when the terminal does not reply.
const TERMINAL_QUERY_TIMEOUT_MS: u64 = 100;

/// Minimal TUI operations needed by [`InteractiveThemeController`].
///
/// Implemented for every `Rc<RefCell<TuiBase<S>>>` regardless of screen renderer (`MainScreen` or
/// `AltScreen`), letting callers switch screens without changing controller types.
pub trait ThemeTuiHost {
    /// Request redraw invalidation.
    fn invalidate(&self);
    /// Queue a render pass.
    fn request_render(&self, force: bool);
    /// Write raw bytes to the terminal.
    fn write(&self, data: &str);
    /// Enable or disable OSC 2031 color scheme notifications.
    fn set_terminal_color_scheme_notifications(&self, enabled: bool);
    /// Subscribe to OSC 2031 / CSI 997 color scheme notifications and return an unsubscribe handle.
    fn on_terminal_color_scheme_change(&self, listener: ColorSchemeListener) -> Box<dyn Fn()>;
    /// Start a terminal color query and return the escape bytes to send.
    fn query_terminal_colors(
        &self,
        now: Instant,
        timeout_ms: u64,
        on_result: Box<dyn FnOnce(TerminalColors)>,
    ) -> String;
}

/// Wrapper adapting `Rc<RefCell<TuiBase<S>>>` to [`ThemeTuiHost`].
pub struct ScreenThemeHost<S: Screen + 'static>(pub Rc<RefCell<TuiBase<S>>>);

/// Wrap a [`TuiBase`] handle as a [`ThemeTuiHost`].
#[must_use]
pub fn theme_tui_host<S: Screen + 'static>(base: Rc<RefCell<TuiBase<S>>>) -> Rc<dyn ThemeTuiHost> {
    Rc::new(ScreenThemeHost(base))
}

impl<S: Screen + 'static> ThemeTuiHost for ScreenThemeHost<S> {
    fn invalidate(&self) {
        self.0.borrow().invalidate();
    }

    fn request_render(&self, force: bool) {
        self.0.borrow().request_render(force);
    }

    fn write(&self, data: &str) {
        self.0.borrow().write(data);
    }

    fn set_terminal_color_scheme_notifications(&self, enabled: bool) {
        self.0
            .borrow()
            .set_terminal_color_scheme_notifications(enabled);
    }

    fn on_terminal_color_scheme_change(&self, listener: ColorSchemeListener) -> Box<dyn Fn()> {
        Box::new(TuiBase::on_terminal_color_scheme_change(&self.0, listener))
    }

    fn query_terminal_colors(
        &self,
        now: Instant,
        timeout_ms: u64,
        on_result: Box<dyn FnOnce(TerminalColors)>,
    ) -> String {
        self.0
            .borrow()
            .query_terminal_colors(now, timeout_ms, on_result)
    }
}

fn same_rgb(a: Option<RgbColor>, b: Option<RgbColor>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(a), Some(b)) => a.r == b.r && a.g == b.g && a.b == b.b,
        _ => false,
    }
}

fn same_terminal_colors(a: &TerminalColors, b: &TerminalColors) -> bool {
    if !same_rgb(a.foreground, b.foreground) || !same_rgb(a.background, b.background) {
        return false;
    }
    match (&a.palette, &b.palette) {
        (None, None) => true,
        (Some(pa), Some(pb)) if pa.len() == pb.len() => pa
            .iter()
            .zip(pb.iter())
            .all(|(ca, cb)| same_rgb(Some(*ca), Some(*cb))),
        _ => false,
    }
}

/// Applies the theme setting and keeps it synchronized with terminal color and scheme reports.
pub struct InteractiveThemeController {
    ui: Rc<dyn ThemeTuiHost>,
    get_settings: Box<dyn Fn() -> SettingsManager>,
    show_error: Rc<dyn Fn(String)>,
    on_changed: Rc<dyn Fn()>,
    current_theme_setting: Option<String>,
    terminal_colors: Option<TerminalColors>,
    active_theme_name: Option<String>,
    auto_sync_enabled: bool,
    color_scheme_unsubscribe: Option<Box<dyn Fn()>>,
}

impl InteractiveThemeController {
    /// Create a new theme controller and initialize the active theme immediately.
    pub fn new(
        ui: Rc<dyn ThemeTuiHost>,
        get_settings: Box<dyn Fn() -> SettingsManager>,
        show_error: Rc<dyn Fn(String)>,
        on_changed: Rc<dyn Fn()>,
        initial_theme_setting: Option<String>,
    ) -> Rc<RefCell<Self>> {
        let controller = Rc::new(RefCell::new(Self {
            ui,
            get_settings,
            show_error,
            on_changed,
            current_theme_setting: initial_theme_setting,
            terminal_colors: None,
            active_theme_name: None,
            auto_sync_enabled: false,
            color_scheme_unsubscribe: None,
        }));
        let active = {
            let mut guard = controller.borrow_mut();
            let resolved = guard.resolve_theme_name();
            guard.active_theme_name = Some(resolved.clone());
            resolved
        };
        mark_terminal_colors_pending();
        init_theme(Some(&active), true);
        Self::bind_terminal_color_scheme_listener(&controller);
        controller
    }

    /// Rebind listeners after recreating the TUI base.
    pub fn rebind_tui(controller: &Rc<RefCell<Self>>) {
        let (ui, auto_sync) = {
            let mut guard = controller.borrow_mut();
            if let Some(unsub) = guard.color_scheme_unsubscribe.take() {
                unsub();
            }
            (Rc::clone(&guard.ui), guard.auto_sync_enabled)
        };
        Self::bind_terminal_color_scheme_listener(controller);
        ui.set_terminal_color_scheme_notifications(auto_sync);
    }

    /// Update the TUI host reference and rebind listeners.
    pub fn set_ui(controller: &Rc<RefCell<Self>>, ui: Rc<dyn ThemeTuiHost>) {
        {
            let mut guard = controller.borrow_mut();
            if let Some(unsub) = guard.color_scheme_unsubscribe.take() {
                unsub();
            }
            guard.ui = ui;
        }
        Self::rebind_tui(controller);
    }

    /// Apply the theme setting and start a terminal color query. Returns the escape bytes written.
    pub fn apply_from_settings(controller: &Rc<RefCell<Self>>) -> String {
        let (theme_setting, theme_name) = {
            let guard = controller.borrow();
            (guard.theme_setting(), guard.resolve_theme_name())
        };
        let auto_sync = parse_auto_theme_setting(theme_setting.as_deref()).is_some()
            || theme_name == SYSTEM_THEME_NAME;
        {
            let mut guard = controller.borrow_mut();
            guard.set_auto_sync(auto_sync);
            guard.apply_theme_name(&theme_name, theme_setting.is_some());
        }
        Self::query_terminal_colors(controller)
    }

    /// Currently active theme selection string.
    #[must_use]
    pub fn theme_selection(&self) -> Option<String> {
        self.current_theme_setting
            .clone()
            .or_else(|| (self.get_settings)().string_at("theme"))
            .or_else(|| self.active_theme_name.clone())
    }

    /// Switch to an explicit theme name.
    pub fn set_theme_name(&mut self, theme_name: &str, show_error: bool) -> ThemeResult {
        self.set_auto_sync(theme_name == SYSTEM_THEME_NAME);
        let result = self.apply_theme_name(theme_name, show_error);
        if result.success {
            self.current_theme_setting = Some(theme_name.to_owned());
        }
        result
    }

    /// Apply a `theme` setting string (single theme or `light/dark` pair).
    pub fn set_theme_setting(controller: &Rc<RefCell<Self>>, theme_setting: &str) -> String {
        controller.borrow_mut().current_theme_setting = Some(theme_setting.to_owned());
        Self::apply_from_settings(controller)
    }

    /// Install an explicit in-memory theme instance.
    pub fn set_theme_instance(&mut self, theme_instance: Theme) -> ThemeResult {
        self.set_auto_sync(false);
        set_theme_instance(theme_instance);
        self.active_theme_name = Some("<in-memory>".to_owned());
        self.notify_changed();
        ThemeResult::ok()
    }

    /// Live-preview a theme selection without saving it to settings.
    pub fn preview(&self, theme_setting_or_name: &str) {
        let resolved = resolve_theme_setting(Some(theme_setting_or_name), get_terminal_theme())
            .or_else(|| self.active_theme_name.clone());
        let Some(theme_name) = resolved else {
            return;
        };
        if set_theme(&theme_name, true).success {
            self.ui.invalidate();
            self.ui.request_render(false);
        }
    }

    /// Disable automatic terminal light/dark switching.
    pub fn disable_auto_sync(&mut self) {
        self.set_auto_sync(false);
    }

    /// Dispose scheme listeners and disable notifications.
    pub fn dispose(&mut self) {
        self.set_auto_sync(false);
        if let Some(unsub) = self.color_scheme_unsubscribe.take() {
            unsub();
        }
    }

    /// Detected terminal appearance (`Dark` or `Light`).
    #[must_use]
    pub fn terminal_theme(&self) -> TerminalTheme {
        get_terminal_theme()
    }

    /// Query the terminal's colors using `TuiBase::query_terminal_colors`.
    pub fn query_terminal_colors(controller: &Rc<RefCell<Self>>) -> String {
        let ui = Rc::clone(&controller.borrow().ui);
        let weak = Rc::downgrade(controller);
        let bytes = ui.query_terminal_colors(
            Instant::now(),
            TERMINAL_QUERY_TIMEOUT_MS,
            Box::new(move |colors| {
                if let Some(ctrl) = weak.upgrade() {
                    ctrl.borrow_mut().apply_terminal_colors(&colors);
                }
            }),
        );
        if !bytes.is_empty() {
            ui.write(&bytes);
        }
        bytes
    }

    /// Handle a terminal color report directly.
    pub fn apply_terminal_colors(&mut self, reported: &TerminalColors) {
        let previous = self.terminal_colors.as_ref();
        let next = TerminalColors {
            foreground: reported
                .foreground
                .or_else(|| previous.and_then(|p| p.foreground)),
            background: reported
                .background
                .or_else(|| previous.and_then(|p| p.background)),
            palette: reported
                .palette
                .clone()
                .or_else(|| previous.and_then(|p| p.palette.clone())),
        };
        if let Some(prev) = previous
            && same_terminal_colors(prev, &next)
        {
            return;
        }
        self.terminal_colors = Some(next.clone());
        set_terminal_colors(next);
        self.reapply_for_terminal();
        self.ui.invalidate();
        self.ui.request_render(false);
    }

    /// Handle a terminal color scheme notification (`OSC 2031`).
    pub fn apply_terminal_color_scheme_change(
        controller: &Rc<RefCell<Self>>,
        scheme: TerminalColorScheme,
    ) {
        {
            let mut guard = controller.borrow_mut();
            if !guard.auto_sync_enabled {
                return;
            }
            let appearance = match scheme {
                TerminalColorScheme::Dark => TerminalTheme::Dark,
                TerminalColorScheme::Light => TerminalTheme::Light,
            };
            let previous = get_terminal_theme();
            set_terminal_color_scheme(Some(appearance));
            if get_terminal_theme() != previous {
                guard.reapply_for_terminal();
            }
        }
        Self::query_terminal_colors(controller);
    }

    fn bind_terminal_color_scheme_listener(controller: &Rc<RefCell<Self>>) {
        let ui = Rc::clone(&controller.borrow().ui);
        let weak = Rc::downgrade(controller);
        let unsubscribe = ui.on_terminal_color_scheme_change(Box::new(move |scheme| {
            if let Some(ctrl) = weak.upgrade() {
                Self::apply_terminal_color_scheme_change(&ctrl, scheme);
            }
        }));
        controller.borrow_mut().color_scheme_unsubscribe = Some(unsubscribe);
    }

    fn theme_setting(&self) -> Option<String> {
        self.current_theme_setting
            .clone()
            .or_else(|| (self.get_settings)().string_at("theme"))
    }

    fn resolve_theme_name(&self) -> String {
        resolve_theme_setting(self.theme_setting().as_deref(), get_terminal_theme())
            .unwrap_or_else(|| SYSTEM_THEME_NAME.to_owned())
    }

    fn apply_theme_name(&mut self, theme_name: &str, show_error: bool) -> ThemeResult {
        let result = set_theme(theme_name, true);
        self.active_theme_name = Some(if result.success {
            theme_name.to_owned()
        } else {
            SYSTEM_THEME_NAME.to_owned()
        });
        self.notify_changed();
        if !result.success && show_error {
            let err = result.error.as_deref().unwrap_or("unknown error");
            (self.show_error)(format!(
                "Failed to load theme \"{theme_name}\": {err}\nFell back to the system theme."
            ));
        }
        result
    }

    fn reapply_for_terminal(&mut self) {
        if self.active_theme_name.as_deref() == Some("<in-memory>") {
            return;
        }
        let theme_name = self.resolve_theme_name();
        if theme_name == SYSTEM_THEME_NAME
            || Some(theme_name.as_str()) != self.active_theme_name.as_deref()
        {
            self.apply_theme_name(&theme_name, false);
        }
    }

    fn set_auto_sync(&mut self, enabled: bool) {
        if self.auto_sync_enabled == enabled {
            return;
        }
        self.auto_sync_enabled = enabled;
        self.ui.set_terminal_color_scheme_notifications(enabled);
    }

    fn notify_changed(&self) {
        self.ui.invalidate();
        (self.on_changed)();
    }
}

#[cfg(test)]
mod tests {
    use dpi_tui::terminal::VirtualTerminal;
    use dpi_tui::tui::TuiMode;
    use dpi_tui::tui_main_screen::MainScreen;

    use super::*;
    use crate::modes::interactive::theme::theme::current_theme;
    use crate::settings_manager::{InMemorySettingsStorage, SettingsManager};

    #[test]
    fn controller_applies_light_dark_pair_from_terminal_colors() {
        let terminal = Box::new(VirtualTerminal::new(80, 24));
        let base = TuiBase::new(terminal, TuiMode::Regular, MainScreen::default());
        let ui = theme_tui_host(base);
        let controller = InteractiveThemeController::new(
            ui,
            Box::new(|| SettingsManager::new(Box::new(InMemorySettingsStorage::new()), true)),
            Rc::new(|_| {}),
            Rc::new(|| {}),
            Some("light/dark".to_owned()),
        );
        let _ = InteractiveThemeController::apply_from_settings(&controller);
        controller
            .borrow_mut()
            .apply_terminal_colors(&TerminalColors {
                background: Some(RgbColor {
                    r: 250.0,
                    g: 250.0,
                    b: 250.0,
                }),
                foreground: Some(RgbColor {
                    r: 20.0,
                    g: 20.0,
                    b: 20.0,
                }),
                palette: None,
            });
        assert_eq!(current_theme().name(), Some("light"));

        controller
            .borrow_mut()
            .apply_terminal_colors(&TerminalColors {
                background: Some(RgbColor {
                    r: 16.0,
                    g: 16.0,
                    b: 24.0,
                }),
                foreground: Some(RgbColor {
                    r: 230.0,
                    g: 230.0,
                    b: 240.0,
                }),
                palette: None,
            });
        assert_eq!(current_theme().name(), Some("dark"));
    }
}

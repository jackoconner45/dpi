// Pre-session startup TUI setup, theme/color probing, first-time opt-in, and blocking prompts,
// ported from `cli/startup-ui.ts`.

use std::cell::{Cell, RefCell};
use std::path::Path;
use std::rc::Rc;

use pi_tui::component::SharedComponent;
use pi_tui::keybindings::{KeybindingsManager as TuiKeybindingsManager, set_keybindings};
use pi_tui::program_status::BlockedKind;
use pi_tui::terminal::ProcessTerminal;
use pi_tui::tui::StopOptions;
use pi_tui::tui_main_screen::TuiMainScreen;

use crate::config::{
    DEFAULT_APP_NAME, DEFAULT_CONFIG_DIR_NAME, DEFAULT_PACKAGE_NAME, PackageInfo, get_settings_path,
};
use crate::core::keybindings::{KeybindingsManager, NodePlatform, keybindings};
use crate::experimental::are_experimental_features_enabled;
use crate::modes::interactive::components::extension_input::{
    ExtensionInputComponent, ExtensionInputOptions,
};
use crate::modes::interactive::components::extension_selector::{
    ExtensionSelectorComponent, ExtensionSelectorOptions,
};
use crate::modes::interactive::components::first_time_setup::{
    FIRST_TIME_SETUP_QUESTION, FirstTimeSetupComponent, FirstTimeSetupResult,
};
use crate::modes::interactive::program_status_reporter::dialog_blocked_status;
use crate::modes::interactive::theme::system_theme::SYSTEM_THEME_NAME;
use crate::modes::interactive::theme::theme::{
    get_terminal_theme, init_theme, mark_terminal_colors_pending, resolve_theme_setting, set_theme,
};
use crate::modes::interactive::theme::theme_controller::{ScreenThemeHost, theme_tui_host};
use crate::resolve_config_value::EnvValues;
use crate::settings_manager::SettingsManager;
use crate::utils::flush_stdout::flush_stdout;

const OFFICIAL_PACKAGE_NAME: &str = "@earendil-works/pi-coding-agent";
const OFFICIAL_APP_NAME: &str = "pi";
const OFFICIAL_CONFIG_DIR_NAME: &str = ".pi";

fn is_official_distribution(package_name: &str, app_name: &str, config_dir_name: &str) -> bool {
    package_name == OFFICIAL_PACKAGE_NAME
        && app_name == OFFICIAL_APP_NAME
        && config_dir_name == OFFICIAL_CONFIG_DIR_NAME
}

fn current_platform() -> NodePlatform {
    if cfg!(target_os = "macos") {
        NodePlatform::Darwin
    } else if cfg!(windows) {
        NodePlatform::Win32
    } else {
        NodePlatform::Linux
    }
}

/// Initializes a main-screen TUI for pre-session startup prompts (theme, keybindings, cursor).
#[must_use]
pub fn create_startup_tui(
    settings_manager: &SettingsManager,
    _cwd: &str,
    agent_dir: &str,
) -> Rc<RefCell<TuiMainScreen>> {
    mark_terminal_colors_pending();
    let theme_setting = settings_manager
        .settings()
        .get("theme")
        .and_then(|v| v.as_str());
    let resolved = resolve_theme_setting(theme_setting, get_terminal_theme())
        .unwrap_or_else(|| SYSTEM_THEME_NAME.to_owned());
    init_theme(Some(&resolved), false);

    let env: EnvValues = std::env::vars().collect();
    let platform = current_platform();
    let app_kb = KeybindingsManager::create(platform, &env, agent_dir);
    let tui_kb = Rc::new(TuiKeybindingsManager::new(
        keybindings(platform, &env),
        app_kb.get_user_bindings(),
    ));
    set_keybindings(tui_kb);

    let tui = TuiMainScreen::main_screen(Box::new(ProcessTerminal::new()));
    let show_cursor = settings_manager
        .settings()
        .get("showHardwareCursor")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let clear_on_shrink = settings_manager
        .settings()
        .get("clearOnShrink")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    tui.borrow().set_show_hardware_cursor(show_cursor);
    tui.borrow().set_clear_on_shrink(clear_on_shrink);
    tui
}

/// Starts the startup TUI and requests terminal theme colors without blocking.
pub fn start_startup_tui(tui: &Rc<RefCell<TuiMainScreen>>, settings_manager: &SettingsManager) {
    TuiMainScreen::start(tui);
    let theme_setting = settings_manager
        .settings()
        .get("theme")
        .and_then(|v| v.as_str())
        .map(str::to_owned);
    let host = ScreenThemeHost(Rc::clone(tui));
    let tui_weak = Rc::downgrade(tui);
    let bytes =
        crate::modes::interactive::theme::theme_controller::ThemeTuiHost::query_terminal_colors(
            &host,
            std::time::Instant::now(),
            100,
            Box::new(move |colors| {
                crate::modes::interactive::theme::theme::set_terminal_colors(colors);
                let next = resolve_theme_setting(theme_setting.as_deref(), get_terminal_theme())
                    .unwrap_or_else(|| SYSTEM_THEME_NAME.to_owned());
                let _ = set_theme(&next, false);
                if let Some(tui_rc) = tui_weak.upgrade() {
                    tui_rc.borrow().invalidate();
                    tui_rc.borrow().request_render(false);
                }
            }),
        );
    if !bytes.is_empty() {
        tui.borrow().write(&bytes);
    }
}

fn show_startup_dialog(
    tui: &Rc<RefCell<TuiMainScreen>>,
    component: SharedComponent,
    kind: BlockedKind,
    title: &str,
    settings_manager: &SettingsManager,
) {
    let status = dialog_blocked_status(kind, title);
    tui.borrow().add_child(Rc::clone(&component));
    tui.borrow().set_focus(Some(component));
    let osc =
        pi_tui::program_status::format_program_status(&pi_tui::program_status::ProgramStatus {
            state: pi_tui::program_status::ProgramState::Blocked(Some(status.kind)),
            app: Some(DEFAULT_APP_NAME.to_owned()),
            message: Some(status.message),
        });
    tui.borrow().write(&osc);
    start_startup_tui(tui, settings_manager);
}

fn drive_until_done(tui: &Rc<RefCell<TuiMainScreen>>, done: &Rc<Cell<bool>>) {
    let mut now_ms: u64 = 0;
    loop {
        if tui.borrow().poll_terminal_input(now_ms) {
            tui.borrow().request_render(false);
        }
        tui.borrow().run_due_work();
        if done.get() || tui.borrow().is_stopped() {
            break;
        }
        now_ms = now_ms.wrapping_add(4);
        std::thread::sleep(std::time::Duration::from_millis(4));
    }
    tui.borrow().clear();
    tui.borrow().request_render(false);
    tui.borrow().stop(StopOptions::default());
    let _ = flush_stdout();
}

/// Whether first-time onboarding setup should run before starting the session.
#[must_use]
pub fn should_run_first_time_setup(settings_path: Option<&Path>) -> bool {
    if !is_official_distribution(
        DEFAULT_PACKAGE_NAME,
        DEFAULT_APP_NAME,
        DEFAULT_CONFIG_DIR_NAME,
    ) {
        return false;
    }
    if !are_experimental_features_enabled() {
        return false;
    }
    if std::env::var_os(PackageInfo::defaults().env_agent_dir()).is_some_and(|v| !v.is_empty()) {
        return false;
    }
    let default_path = get_settings_path(&PackageInfo::defaults());
    let target = settings_path.unwrap_or_else(|| Path::new(&default_path));
    !target.exists()
}

/// Displays a blocking selector dialog before interactive/session startup and returns the chosen value.
#[must_use]
pub fn show_startup_selector<T: Clone + 'static>(
    settings_manager: &SettingsManager,
    cwd: &str,
    agent_dir: &str,
    title: &str,
    options: &[(String, T)],
    blocked_kind: BlockedKind,
) -> Option<T> {
    let tui = create_startup_tui(settings_manager, cwd, agent_dir);
    let done = Rc::new(Cell::new(false));
    let selected: Rc<RefCell<Option<T>>> = Rc::new(RefCell::new(None));

    let done_select = Rc::clone(&done);
    let done_cancel = Rc::clone(&done);
    let sel_pick = Rc::clone(&selected);
    let pairs: Vec<(String, T)> = options.to_vec();
    let labels: Vec<String> = options.iter().map(|(label, _)| label.clone()).collect();

    let selector = Rc::new(RefCell::new(ExtensionSelectorComponent::new(
        title,
        labels,
        Box::new(move |label| {
            if !done_select.get() {
                done_select.set(true);
                *sel_pick.borrow_mut() = pairs
                    .iter()
                    .find(|(candidate, _)| candidate == label)
                    .map(|(_, v)| v.clone());
            }
        }),
        Box::new(move || done_cancel.set(true)),
        ExtensionSelectorOptions {
            ui: Some(theme_tui_host(Rc::clone(&tui))),
            ..ExtensionSelectorOptions::default()
        },
    ))) as SharedComponent;

    show_startup_dialog(&tui, selector, blocked_kind, title, settings_manager);
    drive_until_done(&tui, &done);
    selected.borrow().clone()
}

/// Shows the first-time analytics opt-in dialog and persists the choice to global settings.
pub fn show_first_time_setup(settings_manager: &mut SettingsManager, cwd: &str, agent_dir: &str) {
    let tui = create_startup_tui(settings_manager, cwd, agent_dir);
    let done = Rc::new(Cell::new(false));
    let submitted: Rc<Cell<Option<FirstTimeSetupResult>>> = Rc::new(Cell::new(None));

    let done_submit = Rc::clone(&done);
    let done_cancel = Rc::clone(&done);
    let res_submit = Rc::clone(&submitted);

    let comp = Rc::new(RefCell::new(FirstTimeSetupComponent::new(
        Box::new(move |result| {
            if !done_submit.get() {
                done_submit.set(true);
                res_submit.set(Some(result));
            }
        }),
        Box::new(move || done_cancel.set(true)),
    ))) as SharedComponent;

    show_startup_dialog(
        &tui,
        comp,
        BlockedKind::Permission,
        FIRST_TIME_SETUP_QUESTION,
        settings_manager,
    );
    drive_until_done(&tui, &done);

    if let Some(result) = submitted.get() {
        settings_manager.set_global(
            "enableAnalytics",
            serde_json::Value::Bool(result.share_analytics),
        );
        let _ = settings_manager.flush(crate::settings_manager::SettingsScope::Global);
    }
}

/// Shows a blocking text input prompt before interactive/session startup.
#[must_use]
pub fn show_startup_input(
    settings_manager: &SettingsManager,
    cwd: &str,
    agent_dir: &str,
    title: &str,
    placeholder: Option<&str>,
    blocked_kind: BlockedKind,
) -> Option<String> {
    let tui = create_startup_tui(settings_manager, cwd, agent_dir);
    let done = Rc::new(Cell::new(false));
    let submitted: Rc<RefCell<Option<String>>> = Rc::new(RefCell::new(None));

    let done_submit = Rc::clone(&done);
    let done_cancel = Rc::clone(&done);
    let val_submit = Rc::clone(&submitted);

    let input = Rc::new(RefCell::new(ExtensionInputComponent::new(
        title,
        placeholder,
        Box::new(move |value| {
            if !done_submit.get() {
                done_submit.set(true);
                *val_submit.borrow_mut() = Some(value);
            }
        }),
        Box::new(move || done_cancel.set(true)),
        ExtensionInputOptions {
            ui: Some(theme_tui_host(Rc::clone(&tui))),
            ..ExtensionInputOptions::default()
        },
    ))) as SharedComponent;

    show_startup_dialog(&tui, input, blocked_kind, title, settings_manager);
    drive_until_done(&tui, &done);
    submitted.borrow().clone()
}

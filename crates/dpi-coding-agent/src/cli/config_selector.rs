// Blocking TUI resource config selector for `pi config`, ported from `cli/config-selector.ts`.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use dpi_tui::component::SharedComponent;
use dpi_tui::keybindings::{KeybindingsManager as TuiKeybindingsManager, set_keybindings};
use dpi_tui::terminal::ProcessTerminal;
use dpi_tui::tui::StopOptions;
use dpi_tui::tui_main_screen::TuiMainScreen;

use crate::core::keybindings::{KeybindingsManager, NodePlatform, keybindings};
use crate::modes::interactive::components::config_selector::{
    ConfigSelectorComponent, ConfigWriteScope, ScopedResolvedPaths,
};
use crate::modes::interactive::theme::theme::init_theme;
use crate::resolve_config_value::EnvValues;
use crate::settings_manager::SettingsManager;
use crate::utils::flush_stdout::flush_stdout;

/// Configuration for the standalone `dpi config` selector screen.
pub struct ConfigSelectorOptions<'a> {
    pub resolved_paths: &'a ScopedResolvedPaths,
    pub settings_manager: SettingsManager,
    pub cwd: &'a str,
    pub agent_dir: &'a str,
    pub write_scope: ConfigWriteScope,
    pub project_mode_available: bool,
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

/// Runs the standalone TUI resource config selector until closed.
pub fn select_config(options: ConfigSelectorOptions<'_>) {
    let theme_name = options
        .settings_manager
        .settings()
        .get("theme")
        .and_then(|v| v.as_str())
        .map(str::to_owned);
    init_theme(theme_name.as_deref(), true);

    let env: EnvValues = std::env::vars().collect();
    let platform = current_platform();
    let app_kb = KeybindingsManager::create(platform, &env, options.agent_dir);
    let tui_kb = Rc::new(TuiKeybindingsManager::new(
        keybindings(platform, &env),
        app_kb.get_user_bindings(),
    ));
    set_keybindings(tui_kb);

    let show_cursor = options
        .settings_manager
        .settings()
        .get("showHardwareCursor")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let clear_on_shrink = options
        .settings_manager
        .settings()
        .get("clearOnShrink")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    let tui = TuiMainScreen::main_screen(Box::new(ProcessTerminal::new()));
    tui.borrow().set_show_hardware_cursor(show_cursor);
    tui.borrow().set_clear_on_shrink(clear_on_shrink);
    let render_handle = Some(TuiMainScreen::render_handle(&tui));

    let done = Rc::new(Cell::new(false));
    let should_exit = Rc::new(Cell::new(false));
    let done_close = Rc::clone(&done);
    let done_exit = Rc::clone(&done);
    let exit_flag = Rc::clone(&should_exit);

    let rows = tui.borrow().rows();
    let settings_rc = Rc::new(RefCell::new(options.settings_manager));
    let selector = Rc::new(RefCell::new(ConfigSelectorComponent::new(
        options.resolved_paths,
        settings_rc,
        options.cwd,
        options.agent_dir,
        Box::new(move || done_close.set(true)),
        Box::new(move || {
            done_exit.set(true);
            exit_flag.set(true);
        }),
        render_handle,
        Some(rows),
        options.write_scope,
        options.project_mode_available,
    )));

    let focus_target = Rc::clone(selector.borrow().resource_list()) as SharedComponent;
    tui.borrow()
        .add_child(Rc::clone(&selector) as SharedComponent);
    tui.borrow().set_focus(Some(focus_target));
    TuiMainScreen::start(&tui);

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

    tui.borrow().stop(StopOptions::default());
    // The theme watcher is not ported (`theme.rs` records why), so there is nothing to stop.
    let _ = flush_stdout();
    if should_exit.get() {
        std::process::exit(0);
    }
}

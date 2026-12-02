// Blocking TUI session selector for `--resume`, ported from `cli/session-picker.ts`.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use dpi_tui::component::SharedComponent;
use dpi_tui::tui::StopOptions;

use crate::cli::startup_ui::{create_startup_tui, start_startup_tui};
use crate::modes::interactive::components::session_selector::{
    SessionSelectorCallbacks, SessionSelectorComponent, SessionSelectorOptions,
};
use crate::modes::interactive::theme::theme_controller::theme_tui_host;
use crate::session_manager::SessionInfo;
use crate::settings_manager::SettingsManager;
use crate::utils::flush_stdout::flush_stdout;

/// Shows the TUI session picker and returns the chosen session file path, or `None` if cancelled.
#[must_use]
pub fn select_session(
    current_sessions: Vec<SessionInfo>,
    all_sessions: Option<Vec<SessionInfo>>,
    settings_manager: &SettingsManager,
    cwd: &str,
    agent_dir: &str,
) -> Option<String> {
    let tui = create_startup_tui(settings_manager, cwd, agent_dir);
    let selected: Rc<RefCell<Option<String>>> = Rc::new(RefCell::new(None));
    let done = Rc::new(Cell::new(false));
    let exit_process = Rc::new(Cell::new(false));

    let sel_pick = Rc::clone(&selected);
    let done_pick = Rc::clone(&done);
    let done_cancel = Rc::clone(&done);
    let done_exit = Rc::clone(&done);
    let exit_flag = Rc::clone(&exit_process);

    let selector = Rc::new(RefCell::new(SessionSelectorComponent::new(
        current_sessions,
        all_sessions,
        SessionSelectorCallbacks {
            on_select: Box::new(move |path| {
                if !done_pick.get() {
                    done_pick.set(true);
                    *sel_pick.borrow_mut() = Some(path.to_owned());
                }
            }),
            on_cancel: Box::new(move || {
                done_cancel.set(true);
            }),
            on_exit: Box::new(move || {
                done_exit.set(true);
                exit_flag.set(true);
            }),
        },
        Some(theme_tui_host(Rc::clone(&tui))),
        SessionSelectorOptions {
            show_rename_hint: Some(false),
            ..SessionSelectorOptions::default()
        },
        None,
    )));

    let selector_comp = Rc::clone(&selector) as SharedComponent;
    tui.borrow().add_child(Rc::clone(&selector_comp));
    tui.borrow().set_focus(Some(selector_comp));
    start_startup_tui(&tui, settings_manager);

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
    let _ = flush_stdout();
    if exit_process.get() {
        std::process::exit(0);
    }
    selected.borrow().clone()
}

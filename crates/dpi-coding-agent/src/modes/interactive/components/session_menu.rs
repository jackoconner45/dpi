// The session picker `/resume` mounts, and the two listings behind it.
//
// `showSessionSelector` in `interactive-mode.ts` gives `SessionSelectorComponent` two producers - this
// project's sessions and every project's - plus select, cancel and exit callbacks and a rename that
// appends a `session_info` entry to the chosen file. The component is already ported
// (`components/session_selector.rs`); this module is the listing and the callback wiring, so the mount
// path holds no rules of its own.

use std::path::Path;
use std::rc::Rc;

use crate::modes::interactive::components::session_selector::{
    SessionSelectorCallbacks, SessionSelectorComponent, SessionSelectorOptions,
};
use crate::session_manager::{SessionInfo, SessionManager, SystemSessionClock};
use crate::utils::paths::{PathPlatform, host_path_platform};

/// The two session lists the picker shows.
#[derive(Clone, Debug, Default)]
pub struct SessionLists {
    /// The sessions of the current project, newest first.
    pub current: Vec<SessionInfo>,
    /// Every project's sessions, newest first.
    pub all: Vec<SessionInfo>,
}

/// `SessionManager.list` and `SessionManager.listAll`, as `showSessionSelector` calls them.
#[must_use]
pub fn lists(cwd: &str, session_dir: Option<&str>, agent_dir: &str) -> SessionLists {
    let platform = host_path_platform();
    let current = SessionManager::list(cwd, session_dir, None, platform, agent_dir);
    let sessions_dir = Path::new(agent_dir)
        .join("sessions")
        .to_string_lossy()
        .into_owned();
    let all = SessionManager::list_all(&sessions_dir, session_dir, None, platform);
    SessionLists { current, all }
}

/// `SessionManager.open(path).appendSessionInfo(name)`, the picker's rename.
///
/// The original returns early for an empty name, so a rename that clears the field does nothing rather
/// than writing an empty title.
pub fn rename_session(
    path: &str,
    name: Option<&str>,
    platform: PathPlatform,
) -> Result<(), String> {
    let Some(name) = name.map(str::trim).filter(|name| !name.is_empty()) else {
        return Ok(());
    };
    let manager = SessionManager::open(
        path,
        None,
        None,
        std::sync::Arc::new(SystemSessionClock),
        platform,
    );
    manager.append_session_info(name);
    Ok(())
}

/// What the mounted picker calls back into.
#[derive(Clone)]
pub struct SessionMenuHost {
    /// A session was chosen: the path the runtime should open.
    pub on_select: Rc<dyn Fn(&str)>,
    /// The picker was dismissed.
    pub on_cancel: Rc<dyn Fn()>,
    /// The user asked to leave dpi from the picker (`app.exit`).
    pub on_exit: Rc<dyn Fn()>,
}

/// The picker `showSessionSelector` builds.
#[must_use]
pub fn selector(
    lists: SessionLists,
    current_file: Option<&str>,
    platform: PathPlatform,
    host: SessionMenuHost,
) -> SessionSelectorComponent {
    let rename =
        Rc::new(move |path: &str, name: Option<&str>| rename_session(path, name, platform));
    SessionSelectorComponent::new(
        lists.current,
        Some(lists.all),
        SessionSelectorCallbacks {
            on_select: Box::new(move |path| (host.on_select)(path)),
            on_cancel: Box::new(move || (host.on_cancel)()),
            on_exit: Box::new(move || (host.on_exit)()),
        },
        None,
        SessionSelectorOptions {
            rename_session: Some(rename),
            show_rename_hint: Some(true),
            keybindings: None,
        },
        current_file,
    )
}

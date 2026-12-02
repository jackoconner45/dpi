// Select the transcript store requested by the interactive CLI.

use std::cell::{Cell, RefCell};
use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;

use dpi_tui::component::SharedComponent;
use dpi_tui::terminal::ProcessTerminal;
use dpi_tui::tui_main_screen::TuiMainScreen;

use crate::cli::args::Args;
use crate::core::keybindings::{KeybindingsManager, NodePlatform, keybindings};
use crate::modes::interactive::components::session_selector::{
    SessionSelectorCallbacks, SessionSelectorComponent, SessionSelectorOptions,
};
use crate::session_manager::{
    FileEntry, NewSessionOptions, SessionManager, SystemSessionClock, assert_valid_session_id,
    load_entries_from_file, read_session_header,
};
use crate::utils::paths::{PathInputOptions, host_path_platform, resolve_path};

enum LocatedSession {
    Local(String),
    Global { path: String, cwd: String },
}

/// Shows the startup session picker and returns the selected file, or none when cancelled.
pub(super) fn pick_session(
    cwd: &str,
    session_dir: Option<&str>,
    agent_dir: &str,
) -> Option<String> {
    let platform = host_path_platform();
    let current = SessionManager::list(cwd, session_dir, None, platform, agent_dir);
    let sessions_dir = Path::new(agent_dir)
        .join("sessions")
        .to_string_lossy()
        .into_owned();
    let all = SessionManager::list_all(&sessions_dir, session_dir, None, platform);
    let os = match std::env::consts::OS {
        "macos" => NodePlatform::Darwin,
        "windows" => NodePlatform::Win32,
        _ => NodePlatform::Linux,
    };
    let env = std::env::vars().collect();
    let bindings = KeybindingsManager::create(os, &env, agent_dir);
    dpi_tui::keybindings::set_keybindings(Rc::new(dpi_tui::keybindings::KeybindingsManager::new(
        keybindings(os, &env),
        bindings.get_user_bindings(),
    )));
    let selected = Rc::new(RefCell::new(None::<String>));
    let done = Rc::new(Cell::new(false));
    let on_select = Rc::clone(&selected);
    let on_select_done = Rc::clone(&done);
    let on_cancel = Rc::clone(&done);
    let on_exit = Rc::clone(&done);
    let selector = Rc::new(RefCell::new(SessionSelectorComponent::new(
        current,
        Some(all),
        SessionSelectorCallbacks {
            on_select: Box::new(move |path| {
                *on_select.borrow_mut() = Some(path.to_owned());
                on_select_done.set(true);
            }),
            on_cancel: Box::new(move || on_cancel.set(true)),
            on_exit: Box::new(move || on_exit.set(true)),
        },
        None,
        SessionSelectorOptions {
            show_rename_hint: Some(false),
            ..Default::default()
        },
        None,
    ))) as SharedComponent;
    let tui = TuiMainScreen::main_screen(Box::new(ProcessTerminal::new()));
    tui.borrow().add_child(Rc::clone(&selector));
    tui.borrow().set_focus(Some(selector));
    TuiMainScreen::start(&tui);
    let mut now_ms = 0_u64;
    while !done.get() && !tui.borrow().is_stopped() {
        if tui.borrow().poll_terminal_input(now_ms) {
            tui.borrow().request_render(false);
        }
        tui.borrow().run_due_work();
        now_ms = now_ms.wrapping_add(4);
        std::thread::sleep(std::time::Duration::from_millis(4));
    }
    tui.borrow().stop(Default::default());
    selected.borrow().clone()
}

pub(super) fn create_session_store(
    args: &Args,
    cwd: &str,
    agent_dir: &str,
) -> Result<SessionManager, String> {
    let clock = Arc::new(SystemSessionClock);
    let platform = host_path_platform();
    let session_dir = args.session_dir.as_deref();
    let options = NewSessionOptions {
        id: args.session_id.clone(),
        ..NewSessionOptions::default()
    };
    if let Some(id) = &options.id {
        assert_valid_session_id(id)?;
    }
    if args.no_session.unwrap_or(false) {
        return Ok(SessionManager::in_memory(
            cwd, options, None, clock, platform,
        ));
    }
    if let Some(reference) = &args.fork {
        if let Some(id) = &options.id
            && SessionManager::find_by_id(cwd, id, session_dir, platform, agent_dir).is_some()
        {
            return Err(format!("Session already exists with id '{id}'"));
        }
        let path = match locate(reference, cwd, session_dir, agent_dir)? {
            LocatedSession::Local(path) | LocatedSession::Global { path, .. } => path,
        };
        return SessionManager::fork_from(
            &path,
            cwd,
            session_dir,
            options,
            clock,
            platform,
            agent_dir,
        );
    }
    if let Some(reference) = &args.session {
        let path = match locate(reference, cwd, session_dir, agent_dir)? {
            LocatedSession::Local(path) => path,
            LocatedSession::Global { cwd, .. } => {
                return Err(format!(
                    "Session belongs to {cwd}; use --fork to copy it into this project"
                ));
            }
        };
        return Ok(SessionManager::open(
            &path,
            session_dir,
            None,
            clock,
            platform,
        ));
    }
    if args.resume.unwrap_or(false) {
        return Err("Select a session before constructing the session store".to_owned());
    }
    if args.continue_session.unwrap_or(false) {
        return Ok(SessionManager::continue_recent(
            cwd,
            session_dir,
            clock,
            platform,
            agent_dir,
        ));
    }
    if let Some(id) = &options.id {
        if let Some(path) = SessionManager::find_by_id(cwd, id, session_dir, platform, agent_dir) {
            return Ok(SessionManager::open(
                &path,
                session_dir,
                None,
                clock,
                platform,
            ));
        }
    }
    Ok(SessionManager::create(
        cwd,
        session_dir,
        options,
        clock,
        platform,
        agent_dir,
    ))
}

fn locate(
    reference: &str,
    cwd: &str,
    session_dir: Option<&str>,
    agent_dir: &str,
) -> Result<LocatedSession, String> {
    let platform = host_path_platform();
    if reference.contains('/') || reference.contains('\\') || reference.ends_with(".jsonl") {
        let path = resolve_path(reference, cwd, &PathInputOptions::default());
        let valid = match read_session_header(&path, platform) {
            Ok(header) => header.is_some(),
            Err(_) => matches!(
                load_entries_from_file(&path, platform).first(),
                Some(FileEntry::Header(_))
            ),
        };
        return if valid {
            Ok(LocatedSession::Local(path))
        } else {
            Err(format!("Cannot open session: {path}"))
        };
    }
    if let Some(path) = SessionManager::find_by_id(cwd, reference, session_dir, platform, agent_dir)
    {
        return Ok(LocatedSession::Local(path));
    }
    if let Some(found) = SessionManager::list(cwd, session_dir, None, platform, agent_dir)
        .into_iter()
        .find(|entry| entry.id.starts_with(reference))
    {
        return Ok(LocatedSession::Local(found.path));
    }
    let sessions_dir = Path::new(agent_dir)
        .join("sessions")
        .to_string_lossy()
        .into_owned();
    let sessions = SessionManager::list_all(&sessions_dir, session_dir, None, platform);
    if let Some(found) = sessions
        .iter()
        .find(|entry| entry.id == reference)
        .or_else(|| {
            sessions
                .iter()
                .find(|entry| entry.id.starts_with(reference))
        })
    {
        return Ok(LocatedSession::Global {
            path: found.path.clone(),
            cwd: found.cwd.clone(),
        });
    }
    Err(format!("No session found matching '{reference}'"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn continues_opens_and_forks_the_selected_session() {
        let root = std::env::temp_dir().join(format!("dpi-session-start-{}", std::process::id()));
        let project = root.join("project");
        let agent = root.join("agent");
        let sessions = root.join("sessions");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir_all(&sessions).unwrap();
        let cwd = project.to_str().unwrap();
        let agent_dir = agent.to_str().unwrap();
        let dir = sessions.to_string_lossy().into_owned();
        let args = Args {
            session_dir: Some(dir.clone()),
            session_id: Some("original-123".into()),
            ..Args::default()
        };
        let original = create_session_store(&args, cwd, agent_dir).unwrap();
        original.append_agent_message(&dpi_agent::AgentMessage::user_text(
            "saved prompt",
            dpi_ai_core::JsNumber::new(1.0),
        ));
        let path = original.session_file().unwrap();
        assert!(Path::new(&path).exists());
        let reopened = create_session_store(&args, cwd, agent_dir).unwrap();
        assert_eq!(reopened.session_file().as_deref(), Some(path.as_str()));

        let continued = create_session_store(
            &Args {
                session_dir: Some(dir.clone()),
                continue_session: Some(true),
                ..Args::default()
            },
            cwd,
            agent_dir,
        )
        .unwrap();
        assert_eq!(continued.session_id(), "original-123");
        let opened = create_session_store(
            &Args {
                session_dir: Some(dir.clone()),
                session: Some("original".into()),
                ..Args::default()
            },
            cwd,
            agent_dir,
        )
        .unwrap();
        assert_eq!(opened.session_file().as_deref(), Some(path.as_str()));
        assert_eq!(opened.build_session_projection().messages.len(), 1);
        let forked = create_session_store(
            &Args {
                session_dir: Some(dir),
                fork: Some("original-123".into()),
                session_id: Some("forked-456".into()),
                ..Args::default()
            },
            cwd,
            agent_dir,
        )
        .unwrap();
        assert_eq!(forked.session_id(), "forked-456");
        assert_eq!(forked.build_session_projection().messages.len(), 1);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn no_session_is_in_memory_and_missing_sessions_fail() {
        let root = std::env::temp_dir().join(format!("dpi-session-memory-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let path = root.to_str().unwrap();
        let session = create_session_store(
            &Args {
                no_session: Some(true),
                ..Args::default()
            },
            path,
            path,
        )
        .unwrap();
        session.append_agent_message(&dpi_agent::AgentMessage::user_text(
            "not saved",
            dpi_ai_core::JsNumber::new(1.0),
        ));
        assert!(session.session_file().is_none());
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 0);
        let error = create_session_store(
            &Args {
                session: Some("missing.jsonl".into()),
                ..Args::default()
            },
            path,
            path,
        );
        assert!(error.is_err());
        std::fs::remove_dir_all(root).unwrap();
    }
}

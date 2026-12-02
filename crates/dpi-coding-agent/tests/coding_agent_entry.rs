// The CLI entry point's test: the decisions `main.ts` makes before a mode runs.
//
// What is compared is what the original decides, not what it prints: which mode a run takes, which
// subcommand a command line names, whether `--fork`/`--session-id` may be combined with something, and
// which store a `--session`/`--fork`/`--continue`/`--session-id` argument resolves to. The stores are
// the real ported `SessionManager` over a temporary tree; the two user questions session resolution
// asks are a scripted [`SessionUi`]; nothing here touches the network, a model or an API key.
//
// Why not the whole `main`: an interactive run needs a terminal and a print run needs a model, and
// neither belongs in a test. The decisions they depend on are pure functions, which is what this file
// exercises, plus one end-to-end call (`--version`) that reaches no session at all.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use dpi_ai::auth::CredentialStore;
use dpi_coding_agent::cli::args::Args;
use dpi_coding_agent::cli::entry::{
    AppMode, Subcommand, is_plain_runtime_metadata_command, is_truthy_env_flag, offline_mode,
    resolve_app_mode, startup_environment, subcommand, to_print_output_mode, validate_fork_flags,
    validate_session_id_flags,
};
use dpi_coding_agent::cli::session_builder::{
    ResolvedSession, SessionLookups, SessionRef, SessionSelection, SessionUi,
    create_session_manager, providers_for_auth, resolve_project_trusted_without_ui,
    resolve_session_arg, resolve_session_dir, startup_settings_manager, trusted_without_ui,
};
use dpi_coding_agent::core::auth_storage::AuthStorage;
use dpi_coding_agent::core::model_runtime::{ModelRuntime, ModelRuntimeOptions};
use dpi_coding_agent::core::runtime_credentials::RuntimeCredentials;
use dpi_coding_agent::modes::print_mode::PrintMode;
use dpi_coding_agent::session_manager::default_session_dir_path;
use dpi_coding_agent::utils::paths::PathPlatform;

fn names(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| (*value).to_owned()).collect()
}

fn parsed(values: &[&str]) -> Args {
    dpi_coding_agent::cli::args::parse_args(&names(values))
}

/// A temporary tree: a project, an agent directory and a sessions directory.
struct Tree {
    root: PathBuf,
    project: PathBuf,
    other_project: PathBuf,
    agent: PathBuf,
    sessions: PathBuf,
}

impl Tree {
    fn new(name: &str) -> Self {
        let root = std::env::temp_dir().join(format!(
            "dpi-entry-{name}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let tree = Self {
            project: root.join("project"),
            other_project: root.join("other"),
            agent: root.join("agent"),
            sessions: root.join("sessions"),
            root,
        };
        for dir in [
            &tree.project,
            &tree.other_project,
            &tree.agent,
            &tree.sessions,
        ] {
            std::fs::create_dir_all(dir).expect("a temporary directory");
        }
        tree
    }

    fn cwd(&self) -> String {
        self.project.to_string_lossy().into_owned()
    }

    fn agent_dir(&self) -> String {
        self.agent.to_string_lossy().into_owned()
    }
}

impl Drop for Tree {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// The two answers session resolution may ask for, scripted.
struct ScriptedUi {
    confirm: bool,
    pick: Option<String>,
}

impl SessionUi for ScriptedUi {
    fn confirm(&self, _message: &str) -> bool {
        self.confirm
    }

    fn pick_session(&self, _cwd: &str, _session_dir: &str, _agent_dir: &str) -> Option<String> {
        self.pick.clone()
    }
}

fn yes() -> ScriptedUi {
    ScriptedUi {
        confirm: true,
        pick: None,
    }
}

fn no() -> ScriptedUi {
    ScriptedUi {
        confirm: false,
        pick: None,
    }
}

/// `createSessionManager` with a directory the test controls.
fn select(args: &[&str], tree: &Tree, ui: &dyn SessionUi) -> Result<SessionSelection, String> {
    let dir = tree.sessions.to_string_lossy().into_owned();
    create_session_manager(&parsed(args), &tree.cwd(), &dir, &tree.agent_dir(), ui)
}

fn manager(selection: SessionSelection) -> dpi_coding_agent::session_manager::SessionManager {
    match selection {
        SessionSelection::Manager(manager) => manager,
        SessionSelection::Exit(code) => panic!("expected a session, got exit code {code}"),
    }
}

/// `--name` labels the resolved session and refuses a value that trims to nothing, the way
/// `main.ts` does before the session is created.
#[test]
fn the_session_name_labels_the_session_or_is_refused() {
    use dpi_coding_agent::cli::session_builder::apply_session_name;
    use dpi_coding_agent::session_manager::{
        NewSessionOptions, SessionManager, SystemSessionClock,
    };
    use dpi_coding_agent::utils::paths::host_path_platform;

    let store = || {
        SessionManager::in_memory(
            "/tmp",
            NewSessionOptions::default(),
            None,
            std::sync::Arc::new(SystemSessionClock),
            host_path_platform(),
        )
    };

    let refused = apply_session_name(&parsed(&["--name", "   "]), &store());
    assert_eq!(
        refused,
        Err("--name requires a non-empty value".to_owned()),
        "a whitespace-only name is a startup error"
    );

    let named = store();
    apply_session_name(&parsed(&["--name", "  Work tree  "]), &named).expect("a non-empty name");
    let entries = named.entries();
    let info = entries
        .iter()
        .find_map(|entry| match entry {
            dpi_coding_agent::session_manager::SessionEntry::SessionInfo { name, .. } => {
                Some(name.clone())
            }
            _ => None,
        })
        .expect("a session info entry");
    assert_eq!(
        info,
        Some("Work tree".to_owned()),
        "the name is trimmed before it is stored"
    );

    let unnamed = store();
    apply_session_name(&parsed(&[]), &unnamed).expect("no flag, nothing to do");
    assert!(
        !unnamed.entries().iter().any(|entry| matches!(
            entry,
            dpi_coding_agent::session_manager::SessionEntry::SessionInfo { .. }
        )),
        "without the flag no info entry is written"
    );
}

#[test]
fn the_mode_is_the_flags_then_the_streams() {
    assert_eq!(
        resolve_app_mode(&parsed(&["--mode", "rpc"]), true, true),
        AppMode::Rpc
    );
    assert_eq!(
        resolve_app_mode(&parsed(&["--mode", "json"]), true, true),
        AppMode::Json
    );
    // `--mode text` is the default output flavour, so on a terminal it stays interactive: only `rpc`
    // and `json` name a mode of their own.
    assert_eq!(
        resolve_app_mode(&parsed(&["--mode", "text"]), true, true),
        AppMode::Interactive
    );
    assert_eq!(
        resolve_app_mode(&parsed(&[]), true, true),
        AppMode::Interactive
    );
    assert_eq!(resolve_app_mode(&parsed(&[]), false, true), AppMode::Print);
    assert_eq!(resolve_app_mode(&parsed(&[]), true, false), AppMode::Print);
    assert_eq!(
        resolve_app_mode(&parsed(&["-p", "hi"]), true, true),
        AppMode::Print
    );
    assert_eq!(to_print_output_mode(AppMode::Json), PrintMode::Json);
    assert_eq!(to_print_output_mode(AppMode::Print), PrintMode::Text);
}

#[test]
fn the_metadata_commands_keep_stdout_and_the_others_take_it_over() {
    assert!(is_plain_runtime_metadata_command(&parsed(&["--help"])));
    assert!(is_plain_runtime_metadata_command(&parsed(&[
        "--list-models",
        "sonnet"
    ])));
    assert!(!is_plain_runtime_metadata_command(&parsed(&["-p", "hi"])));
    assert!(!is_plain_runtime_metadata_command(&parsed(&[
        "--mode", "json", "-p", "hi"
    ])));
}

#[test]
fn the_subcommand_is_the_first_token() {
    assert_eq!(subcommand(&names(&["auth", "check"])), Subcommand::Auth);
    assert_eq!(subcommand(&names(&["config"])), Subcommand::Config);
    assert_eq!(subcommand(&names(&["mcp", "list"])), Subcommand::Mcp);
    assert_eq!(subcommand(&names(&["update"])), Subcommand::Package);
    assert_eq!(subcommand(&names(&["list"])), Subcommand::Package);
    assert_eq!(subcommand(&names(&["--continue"])), Subcommand::Session);
    // A first token that only looks like a subcommand is a prompt.
    assert_eq!(subcommand(&names(&["install me"])), Subcommand::Session);
}

#[test]
fn offline_is_a_flag_or_a_truthy_variable() {
    assert!(offline_mode(&names(&["--offline"]), None));
    assert!(offline_mode(&[], Some("1")));
    assert!(offline_mode(&[], Some("TRUE")));
    assert!(!offline_mode(&[], Some("0")));
    assert!(!is_truthy_env_flag(None));
    assert!(!is_truthy_env_flag(Some("")));
    let environment = startup_environment(&names(&["--offline"]));
    assert!(
        environment
            .iter()
            .any(|(name, value)| *name == "DPI_OFFLINE" && *value == "1")
    );
    assert!(
        environment
            .iter()
            .any(|(name, _)| *name == "DPI_SKIP_VERSION_CHECK")
    );
}

#[test]
fn the_session_flags_that_cannot_be_combined_are_refused() {
    assert_eq!(
        validate_fork_flags(&parsed(&["--fork", "a", "--continue"])),
        vec!["--fork cannot be combined with --continue".to_owned()]
    );
    assert!(validate_fork_flags(&parsed(&["--fork", "a"])).is_empty());
    assert_eq!(
        validate_session_id_flags(&parsed(&["--session-id", "id-1", "--resume"]))
            .expect_err("a conflict"),
        "--session-id cannot be combined with --resume"
    );
    assert!(validate_session_id_flags(&parsed(&["--session-id", "id-1"])).is_ok());
    assert!(
        validate_session_id_flags(&parsed(&["--session-id", "../escape"]))
            .expect_err("an invalid id")
            .starts_with("Session id must be non-empty")
    );
}

#[test]
fn a_session_argument_resolves_the_way_the_original_orders_its_tests() {
    let exact = |id: &str| {
        if id == "exact-1" {
            Some("/sessions/exact-1.jsonl".to_owned())
        } else {
            None
        }
    };
    let local = || {
        vec![SessionRef {
            id: "local-42".to_owned(),
            path: "/sessions/local-42.jsonl".to_owned(),
            cwd: "/project".to_owned(),
        }]
    };
    let all = || {
        vec![
            SessionRef {
                id: "local-42".to_owned(),
                path: "/sessions/local-42.jsonl".to_owned(),
                cwd: "/project".to_owned(),
            },
            SessionRef {
                id: "elsewhere-7".to_owned(),
                path: "/agent/sessions/--x--/elsewhere-7.jsonl".to_owned(),
                cwd: "/elsewhere".to_owned(),
            },
        ]
    };
    let lookups = SessionLookups {
        exact_local: &exact,
        list_local: &local,
        list_all: &all,
    };

    // A path is used as given, before any id lookup.
    assert_eq!(
        resolve_session_arg("notes/session.jsonl", "/project", &lookups),
        ResolvedSession::Path("/project/notes/session.jsonl".to_owned())
    );
    // An exact local id wins, then a local prefix.
    assert_eq!(
        resolve_session_arg("exact-1", "/project", &lookups),
        ResolvedSession::Local("/sessions/exact-1.jsonl".to_owned())
    );
    assert_eq!(
        resolve_session_arg("local", "/project", &lookups),
        ResolvedSession::Local("/sessions/local-42.jsonl".to_owned())
    );
    // A global exact match is found through the full listing.
    assert_eq!(
        resolve_session_arg("elsewhere-7", "/project", &lookups),
        ResolvedSession::Global {
            path: "/agent/sessions/--x--/elsewhere-7.jsonl".to_owned(),
            cwd: "/elsewhere".to_owned(),
        }
    );
    // A local prefix match beats a global exact one: the user is in the project on purpose.
    assert_eq!(
        resolve_session_arg("local-4", "/project", &lookups),
        ResolvedSession::Local("/sessions/local-42.jsonl".to_owned())
    );
    assert_eq!(
        resolve_session_arg("nothing", "/project", &lookups),
        ResolvedSession::NotFound("nothing".to_owned())
    );
}

#[test]
fn the_session_directory_is_the_flag_then_the_variable_then_the_setting() {
    let tree = Tree::new("session-dir");
    let settings = startup_settings_manager(&tree.cwd(), &tree.agent_dir());
    let by_setting = resolve_session_dir(
        &Args::default(),
        None,
        &settings,
        &tree.cwd(),
        &tree.agent_dir(),
    );
    assert_eq!(
        by_setting,
        default_session_dir_path(&tree.cwd(), &tree.agent_dir(), PathPlatform::Posix),
        "the fallback is the encoded project directory under the agent's sessions"
    );
    let by_env = resolve_session_dir(
        &Args::default(),
        Some("/tmp/dpi-env-sessions"),
        &settings,
        &tree.cwd(),
        &tree.agent_dir(),
    );
    assert_eq!(by_env, "/tmp/dpi-env-sessions");
    let by_flag = resolve_session_dir(
        &Args {
            session_dir: Some("/tmp/dpi-flag-sessions".to_owned()),
            ..Args::default()
        },
        Some("/tmp/dpi-env-sessions"),
        &settings,
        &tree.cwd(),
        &tree.agent_dir(),
    );
    assert_eq!(by_flag, "/tmp/dpi-flag-sessions");
}

#[test]
fn a_new_session_is_created_when_nothing_selects_one() {
    let tree = Tree::new("new");
    let session = manager(select(&[], &tree, &no()).expect("a session"));
    assert!(session.is_persisted());
    let file = session
        .session_file()
        .expect("a persisted session has a file");
    // The store writes its header with the first append, as the original's does: a session that never
    // receives a message leaves no file behind.
    session.append_agent_message(&dpi_agent::AgentMessage::user_text(
        "hello",
        dpi_ai_core::JsNumber::new(1.0),
    ));
    assert!(Path::new(&file).exists(), "{file}");
    assert_eq!(session.cwd(), tree.cwd());
}

#[test]
fn no_session_is_in_memory() {
    let tree = Tree::new("memory");
    let session = manager(select(&["--no-session"], &tree, &no()).expect("a session"));
    assert!(!session.is_persisted());
    assert!(session.session_file().is_none());
    // An in-memory store writes nothing, not even a header.
    let created = std::fs::read_dir(&tree.sessions)
        .expect("the directory")
        .count();
    assert_eq!(created, 0);
}

#[test]
fn session_id_creates_then_opens_the_same_session() {
    let tree = Tree::new("session-id");
    let created = manager(select(&["--session-id", "entry-1"], &tree, &no()).expect("a session"));
    assert_eq!(created.session_id(), "entry-1");
    let file = created.session_file().expect("a file");
    created.append_agent_message(&dpi_agent::AgentMessage::user_text(
        "hello",
        dpi_ai_core::JsNumber::new(1.0),
    ));
    assert!(Path::new(&file).exists());

    let reopened = manager(select(&["--session-id", "entry-1"], &tree, &no()).expect("a session"));
    assert_eq!(reopened.session_file().as_deref(), Some(file.as_str()));
    assert_eq!(reopened.build_session_projection().messages.len(), 1);
}

#[test]
fn fork_copies_the_source_and_refuses_an_existing_target_id() {
    let tree = Tree::new("fork");
    let source = manager(select(&["--session-id", "source-1"], &tree, &no()).expect("a session"));
    source.append_agent_message(&dpi_agent::AgentMessage::user_text(
        "kept",
        dpi_ai_core::JsNumber::new(1.0),
    ));
    let error = select(
        &["--fork", "source-1", "--session-id", "source-1"],
        &tree,
        &no(),
    )
    .expect_err("an existing target id is refused");
    assert_eq!(error, "Session already exists with id 'source-1'");

    let forked = manager(
        select(
            &["--fork", "source-1", "--session-id", "forked-1"],
            &tree,
            &no(),
        )
        .expect("a forked session"),
    );
    assert_eq!(forked.session_id(), "forked-1");
    assert_eq!(forked.build_session_projection().messages.len(), 1);
}

#[test]
fn an_unknown_session_argument_is_an_error_naming_it() {
    let tree = Tree::new("not-found");
    let error = select(&["--session", "nope"], &tree, &no()).expect_err("not found");
    assert_eq!(error, "No session found matching 'nope'");
    let error = select(&["--fork", "nope"], &tree, &no()).expect_err("not found");
    assert_eq!(error, "No session found matching 'nope'");
}

#[test]
fn continue_reads_the_most_recent_session() {
    let tree = Tree::new("continue");
    let first = manager(select(&["--session-id", "older"], &tree, &no()).expect("a session"));
    first.append_agent_message(&dpi_agent::AgentMessage::user_text(
        "first",
        dpi_ai_core::JsNumber::new(1.0),
    ));
    let second = manager(select(&["--session-id", "newer"], &tree, &no()).expect("a session"));
    second.append_agent_message(&dpi_agent::AgentMessage::user_text(
        "second",
        dpi_ai_core::JsNumber::new(2.0),
    ));
    let continued = manager(select(&["--continue"], &tree, &no()).expect("a session"));
    assert_eq!(continued.session_id(), "newer");
}

#[test]
fn another_projects_session_asks_before_forking_and_a_decline_exits_zero() {
    let tree = Tree::new("global");
    // No `--session-dir`, so the session lands in the agent's per-project directory and its recorded
    // cwd is this project's.
    let agent = tree.agent_dir();
    let other = manager(
        create_session_manager(
            &parsed(&["--session-id", "foreign-1"]),
            &tree.other_project.to_string_lossy(),
            &format!("{agent}/sessions"),
            &agent,
            &no(),
        )
        .expect("a session"),
    );
    assert_eq!(other.session_id(), "foreign-1");
    let other_file = other.session_file().expect("a file");
    other.append_agent_message(&dpi_agent::AgentMessage::user_text(
        "from elsewhere",
        dpi_ai_core::JsNumber::new(1.0),
    ));

    // From the project with the default directory, the id resolves globally.
    let declined = create_session_manager(
        &parsed(&["--session", "foreign-1"]),
        &tree.cwd(),
        &format!("{agent}/sessions"),
        &agent,
        &no(),
    )
    .expect("a decision");
    match declined {
        SessionSelection::Exit(code) => assert_eq!(code, 0),
        SessionSelection::Manager(_) => panic!("a declined fork must not produce a session"),
    }

    let forked = manager(
        create_session_manager(
            &parsed(&["--session", "foreign-1"]),
            &tree.cwd(),
            &format!("{agent}/sessions"),
            &agent,
            &yes(),
        )
        .expect("a session"),
    );
    assert_ne!(forked.session_file().as_deref(), Some(other_file.as_str()));
    assert_eq!(forked.cwd(), tree.cwd());
}

#[test]
fn a_cancelled_resume_picker_exits_zero() {
    let tree = Tree::new("resume-cancel");
    let declined = select(&["--resume"], &tree, &no()).expect("a decision");
    match declined {
        SessionSelection::Exit(code) => assert_eq!(code, 0),
        SessionSelection::Manager(_) => panic!("a cancelled picker must not produce a session"),
    }
    let picked = ScriptedUi {
        confirm: false,
        pick: Some("/tmp/does-not-need-to-exist.jsonl".to_owned()),
    };
    let selection = select(&["--resume"], &tree, &picked).expect("a session");
    assert!(matches!(selection, SessionSelection::Manager(_)));
}

#[test]
fn help_and_list_models_open_an_in_memory_session() {
    let tree = Tree::new("metadata");
    for args in [["--help"], ["--list-models"]] {
        let session = manager(select(&args, &tree, &no()).expect("a session"));
        assert!(
            !session.is_persisted(),
            "{args:?} must not write a transcript"
        );
    }
}

#[test]
fn trust_without_a_ui_is_the_override_then_the_store_then_the_policy() {
    let tree = Tree::new("trust");
    // An override always wins.
    assert!(
        resolve_project_trusted_without_ui(&tree.cwd(), &tree.agent_dir(), Some(true), "never")
            .expect("a decision")
    );
    assert!(
        !resolve_project_trusted_without_ui(&tree.cwd(), &tree.agent_dir(), Some(false), "always")
            .expect("a decision")
    );
    // A project with no trust-requiring resources is trusted, whatever the policy says.
    assert!(
        resolve_project_trusted_without_ui(&tree.cwd(), &tree.agent_dir(), None, "never")
            .expect("a decision")
    );
    // With project resources present and no stored decision, the policy decides.
    std::fs::create_dir_all(tree.project.join(".dpi/extensions")).expect("a directory");
    std::fs::write(
        tree.project.join(".dpi/extensions/x.js"),
        "module.exports = function() {};\n",
    )
    .expect("a file");
    assert!(
        !resolve_project_trusted_without_ui(&tree.cwd(), &tree.agent_dir(), None, "ask")
            .expect("a decision")
    );
    assert!(
        resolve_project_trusted_without_ui(&tree.cwd(), &tree.agent_dir(), None, "always")
            .expect("a decision")
    );
    // `--approve` on the command line is the same override.
    assert!(trusted_without_ui(
        &names(&["--approve"]),
        &tree.cwd(),
        &tree.agent_dir()
    ));
}

#[test]
fn version_reaches_no_session_and_returns_zero() {
    // `--version` prints the version and exits before any runtime exists: no terminal, no model and
    // no directory access beyond the process cwd.
    assert_eq!(dpi_coding_agent::cli::entry::main(names(&["--version"])), 0);
}

/// A `models.json` provider reaches the runtime with a transport, and its models reach the catalogue.
///
/// Both halves of the recorded failure are asserted here: `--list-models` printed "No models
/// available" because the availability pass was only queued, and a `--print` run ended with "the
/// assistant message stream ended without a done or error event" because a provider composed with no
/// base has no stream implementation at all. The second is why [`providers_for_auth`] supplies a base
/// for every provider the file declares.
#[tokio::test]
async fn a_models_json_provider_gets_a_transport_and_reaches_the_catalogue() {
    let tree = Tree::new("provider");
    std::fs::write(
        tree.agent.join("models.json"),
        r#"{"providers":{"mock":{"api":"openai-completions","baseUrl":"http://127.0.0.1:1/v1",
            "apiKey":"test-key","models":[{"id":"model-1","name":"Mock One",
            "contextWindow":100000,"maxTokens":4096}]}}}"#,
    )
    .expect("a models file");
    let args = parsed(&["--model", "mock/model-1"]);

    // The base provider exists, carries the file's model, and has a stream implementation.
    let providers = providers_for_auth(&args, &tree.agent_dir());
    let mock = providers
        .iter()
        .find(|provider| provider.id == "mock")
        .expect("the declared provider is built");
    assert_eq!(mock.models().len(), 1);
    assert_eq!(mock.models()[0].id(), "model-1");
    assert!(
        matches!(
            mock.api,
            dpi_ai::provider_registry::ApiImplementations::Single(_)
        ),
        "a base provider must carry a stream implementation"
    );

    // And the runtime composes it into a usable catalogue once both halves of the refresh are awaited.
    let credentials = Arc::new(RuntimeCredentials::new(Arc::new(AuthStorage::create(
        Some(&format!("{}/auth.json", tree.agent_dir())),
    ))));
    let runtime = ModelRuntime::build(
        ModelRuntimeOptions {
            credentials: Some(Arc::clone(&credentials) as Arc<dyn CredentialStore>),
            auth_path: Some(format!("{}/auth.json", tree.agent_dir())),
            models_path: Some(Some(format!("{}/models.json", tree.agent_dir()))),
            ..ModelRuntimeOptions::default()
        },
        &tree.agent_dir(),
        providers,
        Arc::new(dpi_coding_agent::core::provider_composer::ConfigComposer::new()),
    );
    let _ = runtime.refresh(None, Some(false)).await;
    // The availability pass is the other half: `refresh` only queues it.
    let available = runtime.get_available(None).await;
    assert_eq!(
        available
            .iter()
            .map(|model| format!("{}/{}", model.provider.as_str(), model.id))
            .collect::<Vec<_>>(),
        vec!["mock/model-1".to_owned()]
    );
    assert!(runtime.get_provider("mock").is_some());
}

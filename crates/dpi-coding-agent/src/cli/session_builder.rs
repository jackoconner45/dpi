// Builds the session runtime every mode drives, from the CLI's parsed arguments.
//
// Ported from `main.ts`'s `createRuntime` factory plus the session resolution that precedes it
// (`createSessionManager`, `resolveSessionPath`) and the bootstrap the interactive host performs in
// `modes/interactive/tui_renderer.rs::build_session`: settings, resources, extension binding, the
// model runtime, the transcript store, the tool set, the system prompt and the transport.
//
// ## Why the startup composition lives here
//
// `main.ts` builds three things in order and they are easy to get wrong: the *startup* settings
// manager (which only decides the session directory), the *session* (which fixes the target cwd), and
// the *runtime* services (which are bound to that cwd). A `--session` from another project changes the
// cwd after the startup manager existed, so services must be created from the session's cwd and never
// from the process's. [`build_runtime`] keeps that order; the factory it installs on the runtime does
// the same for every replacement (`/new`, `/resume`, `/fork`).
//
// ## Seams this file supplies
//
// The session layer takes traits (`SessionStore`, `SettingsStore`, `SessionTargets`,
// `SessionSettings`, `ResourceProvider`), and the ported concrete managers are not `Send`:
// `SettingsManager` owns a `Box<dyn SettingsStorage>` with no `Send` bound, and `DefaultResourceLoader`
// owns one of those. So the adapters here are *snapshots* whose source of truth stays the files,
// re-read on `reload()`. That is the arrangement the interactive host already uses; this file is the
// non-interactive half of it.
//
// ## Known gaps, stated rather than stubbed
//
//   * **Compaction and branch summarization call the model.** `ModelCompactor` (built below over the
//     session transport) makes the summary request, and the interactive host builds its own the same
//     way; the decision still refuses at the summarization step only when no transport is bound.
//   * **A provider's transport comes from two places.** The built-ins are `dpi-ai`'s generated
//     `providers/all` catalog (`providers_all`), all 43 with their own auth and stream
//     implementations; a provider `models.json` declares beyond it gets a stream implementation from
//     the small api table below, because a provider composed with no base has none. A provider that is
//     neither has no models, so it is never registered.
//   * **Extension flag values are parsed but find no registered flag.** `--flag=value` is passed to
//     `apply_extension_flag_values`, but the session's loader view here is the empty adapter below
//     (`ServiceLoader`), so no flag is registered and every name reports `Unknown option`. The flags
//     live in the JavaScript bridge (`ExtensionRuntimeBinding`), which exposes none of them.
//   * **`SessionTeardown` is the host's own veto only.** `session_shutdown` *is* dispatched, by
//     `AgentSessionRuntime::teardown_current` through the session's extension runtime; `CliTeardown`
//     answers only for the parts no extension owns.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use dpi_agent::{AgentInitialState, AgentOptions, HostClock, StreamFn};
use dpi_ai::apply_auth::CallerOptions;
use dpi_ai::auth::{CredentialStore, EnvApiKeyAuth, ProcessAuthContext, ProviderAuth};
use dpi_ai::models_facade::{FacadeDeps, FacadeProvider, stream_simple};
use dpi_ai::provider_registry::{
    ApiImplementations, CreateProviderOptions, Provider, ProviderStreams,
};
use dpi_ai_core::context::Context;
use dpi_ai_core::{AnyModel, JsonValue, Model, ModelThinkingLevel, Usage};

use crate::cli::args::{Args, ExtensionFlag, ExtensionFlagKind};
use crate::cli::session_picker::select_session;
use crate::core::agent_session::AgentSession;
use crate::core::agent_session::config::{
    PromptOptionsState, ResourceSnapshot, SessionDependencies, SystemPromptBuilder,
};
use crate::core::agent_session::seams::{
    BranchSummarizer, CompactionSettings, Compactor, ContextFile, ModelCatalog, PromptTemplate,
    ResourceProvider, SessionEntry, SessionProjection, SessionStore, SettingsStore, Skill,
};
use crate::core::agent_session_runtime::{
    AgentSessionRuntime, CreateAgentSessionRuntimeResult, RuntimeDependencies, RuntimeTarget,
    SessionFactory, SessionTeardown, StartReason,
};
use crate::core::agent_session_services::{
    CreateServicesOptions, ExtensionRuntimeQueues, LoadExtensionsResult, ResourceLoader,
    create_agent_session_services,
};
use crate::core::auth_storage::AuthStorage;
use crate::core::extensions::runtime_binding::ExtensionRuntimeBinding;
use crate::core::model_resolver::{
    ResolveCliModelOptions, resolve_cli_model, resolve_model_scope_from_models,
};
use crate::core::model_runtime::{ModelRuntime, ModelRuntimeOptions};
use crate::core::resource_loader::{
    DefaultResourceLoader, ResourceLoaderOptions, ResourceLoaderReloadOptions,
};
use crate::core::runtime_credentials::RuntimeCredentials;
use crate::core::sdk::{
    CreateAgentSessionOptions, ModelCatalogOf, NoTools, PendingEntry, ScopedModel, SessionSettings,
    SessionTargets, resolve_session_options, thinking_level_of,
};
use crate::core::system_prompt::{
    BuildSystemPromptOptions, build_system_prompt, build_system_prompt_sections,
};
use crate::core::tools::index::{ToolsOptions, create_coding_tool_definitions_with_context};
use crate::session_cwd::SessionCwdSource;
use crate::session_manager::{
    NewSessionOptions, SessionManager, SystemSessionClock, assert_valid_session_id,
};
use crate::settings_manager::{
    DirectorySettingsLock, FileSettingsStorage, SettingsManager, SettingsScope,
};
use crate::utils::paths::{PathInputOptions, host_path_platform, normalize_path, resolve_path};

/// The message [`build_runtime`] returns when the user's answer to a startup prompt means "exit 0".
///
/// `main.ts` exits inside the session resolution in two places (declining the fork of another
/// project's session, cancelling the session picker). The frozen `Result<_, String>` has no second
/// success path, so the abort is a marker the entry point maps to exit code 0 without printing it. A
/// NUL byte cannot occur in a real message.
pub const SESSION_ABORTED: &str = "\0aborted";

/// Builds the startup runtime for `args`.
///
/// Resolves the cwd, the agent directory and the session directory; resolves the session the arguments
/// name; builds the services for *that* session's cwd; and creates the session. Errors are the
/// messages `main.ts` prints before exiting, and [`SESSION_ABORTED`] for a user-cancelled selection.
pub async fn build_runtime(args: &Args) -> Result<Arc<AgentSessionRuntime>, String> {
    let cwd = std::env::current_dir()
        .map_err(|error| format!("cannot read the working directory: {error}"))?
        .to_string_lossy()
        .into_owned();
    let info = crate::config::PackageInfo::defaults();
    let agent_dir = crate::config::get_agent_dir(&info);

    let startup_settings = startup_settings_manager(&cwd, &agent_dir);
    let session_dir = resolve_session_dir(
        args,
        std::env::var(info.env_session_dir()).ok().as_deref(),
        &startup_settings,
        &cwd,
        &agent_dir,
    );

    let session_manager =
        match create_session_manager(args, &cwd, &session_dir, &agent_dir, &ProcessSessionUi)? {
            SessionSelection::Manager(manager) => {
                apply_session_name(args, &manager)?;
                manager
            }
            SessionSelection::Exit(code) => {
                debug_assert_eq!(code, 0, "only a silent exit is reported as an abort");
                return Err(SESSION_ABORTED.to_owned());
            }
        };

    let builder = Arc::new(RuntimeBuilder {
        args: args.clone(),
        agent_dir: agent_dir.clone(),
        default_project_trust: startup_settings
            .string_at("defaultProjectTrust")
            .unwrap_or_else(|| "ask".to_owned()),
    });
    let targets: Arc<dyn SessionTargets> = Arc::new(CliTargets::new(session_manager));
    let target = RuntimeTarget {
        cwd: targets.cwd().to_owned(),
        agent_dir,
        session_manager: Arc::clone(&targets),
        reason: StartReason::New,
        previous_session_file: None,
    };
    let factory = Arc::clone(&builder);
    let dependencies = Arc::new(RuntimeDependencies {
        sessions: Arc::new(CliSessionFactory),
        teardown: Arc::new(CliTeardown),
        create_runtime: Arc::new(move |target| {
            let factory = Arc::clone(&factory);
            Box::pin(async move { factory.create(target).await })
        }),
    });
    let created = builder.create(target).await?;
    Ok(Arc::new(AgentSessionRuntime::new(
        created.result.session,
        targets,
        created.services,
        dependencies,
        created.diagnostics,
        created.result.model_fallback_message,
    )))
}

/// The pieces the metadata commands read: `--help`'s extension flags and `--list-models`'s runtime.
///
/// `main.ts` creates a whole runtime for these two and then exits. Only the services and the extension
/// binding are read, so this builds those and no session: the flags come from the same discovery a
/// session would use, which is what makes them complete.
pub struct MetadataRuntime {
    /// The model runtime, for `--list-models`.
    pub model_runtime: Arc<ModelRuntime>,
    /// Every flag the loaded extensions registered.
    pub extension_flags: Vec<ExtensionFlag>,
    /// What the bootstrap reported.
    pub diagnostics: Vec<crate::core::agent_session_services::AgentSessionRuntimeDiagnostic>,
    /// The extensions whose providers were installed, for as long as the runtime lives.
    ///
    /// A JavaScript provider's `streamSimple` is a handle onto the extension's own thread; dropping
    /// the binding stops that thread and the composed provider would stream "no longer running".
    /// Both metadata commands load one - `--help` for the flags the page lists - so this is always
    /// `Some` here, and `Option` only so a caller can build the struct without extensions.
    pub extensions: Option<Arc<ExtensionRuntimeBinding>>,
}

/// Builds the metadata pieces for `args` without creating a session.
///
/// Async because the runtime has to be refreshed once before its catalogue exists: `ModelRuntime::build`
/// only loads `models.json`, and composing providers (which is what `--list-models` lists) is the
/// refresh's job. The service path gets that refresh from `create_agent_session_services`; this path
/// has no services, so it runs it here.
pub async fn build_metadata_runtime(args: &Args) -> Result<MetadataRuntime, String> {
    let cwd = std::env::current_dir()
        .map_err(|error| format!("cannot read the working directory: {error}"))?
        .to_string_lossy()
        .into_owned();
    let agent_dir = crate::config::get_agent_dir(&crate::config::PackageInfo::defaults());
    let trusted = args.project_trust_override.unwrap_or(true);
    let resources =
        CliResources::load(&cwd, &agent_dir, trusted, args, ExtensionDiscovery::Loaded)?;
    let credentials = Arc::new(RuntimeCredentials::new(Arc::new(AuthStorage::create(
        Some(&format!("{agent_dir}/auth.json")),
    ))));
    let providers = builtin_providers(&agent_dir);
    let model_runtime = Arc::new(ModelRuntime::build(
        ModelRuntimeOptions {
            credentials: Some(Arc::clone(&credentials) as Arc<dyn CredentialStore>),
            auth_path: Some(format!("{agent_dir}/auth.json")),
            models_path: Some(Some(format!("{agent_dir}/models.json"))),
            ..ModelRuntimeOptions::default()
        },
        &agent_dir,
        providers,
        Arc::new(crate::core::provider_composer::ConfigComposer::new()),
    ));
    // No network: `--help` and `--list-models` must work offline, and both halves of this are local.
    let _ = model_runtime.refresh(None, Some(false)).await;
    let mut diagnostics = resources.diagnostics();
    // The binding `bindCore` builds, loaded here for both metadata commands: `--help` reads the
    // flags its extensions registered (which the resource loader does not report for an extension
    // installed from a package), and `--list-models` needs the provider registrations installed
    // while the extension's thread is alive. Loading is what the original's `main.ts` does before
    // it prints help, so one load serves both.
    let mut extension_paths = resources.extension_paths();
    let _ = crate::extensions::builtin::take_builtin_paths(&mut extension_paths);
    let extensions = Arc::new(ExtensionRuntimeBinding::from_paths(
        Path::new(&cwd),
        extension_mode(args),
        &extension_paths,
    ));
    let failures = crate::core::extensions::runtime_binding::install_queued_provider_registrations(
        &extensions,
        &model_runtime,
    );
    for (name, message) in failures {
        diagnostics.push(
            crate::core::agent_session_services::DiagnosticLevel::Warning
                .diagnostic(format!("failed to register provider \"{name}\": {message}")),
        );
    }
    for error in extensions.load_errors() {
        diagnostics.push(
            crate::core::agent_session_services::DiagnosticLevel::Error.diagnostic(format!(
                "Failed to load extension \"{}\": {}",
                error.path, error.error
            )),
        );
    }
    let extension_flags = bridge_flags(&extensions);
    // `refresh` composes the providers but only *queues* their availability pass; the listing reads the
    // snapshot, so the pass has to be awaited or a `models.json` provider appears as no model at all.
    let _ = model_runtime.get_available(None).await;
    Ok(MetadataRuntime {
        model_runtime,
        extension_flags: if extension_flags.is_empty() {
            // A loader that deferred its extensions still has metadata the binding may not have
            // evaluated; the loader's list is the fallback rather than a second opinion.
            resource_flags(&resources)
        } else {
            extension_flags
        },
        diagnostics,
        extensions: Some(extensions),
    })
}

/// The flags the loaded extensions registered, as the help page reads them.
///
/// The bridge's table, not the resource loader's metadata: it is the one `apply_flag_values`
/// consumes, and the only one that knows an extension installed from a package.
fn bridge_flags(binding: &ExtensionRuntimeBinding) -> Vec<ExtensionFlag> {
    use crate::extensions::js::api::FlagKind;
    binding
        .registered_flags()
        .into_iter()
        .map(|flag| {
            let kind = match flag.kind {
                FlagKind::Boolean => ExtensionFlagKind::Boolean,
                FlagKind::String => ExtensionFlagKind::String,
            };
            ExtensionFlag {
                name: flag.name,
                description: flag.description,
                kind,
                extension_path: flag.owner,
            }
        })
        .collect()
}

/// The extension flags a resource snapshot carries, as the help page reads them.
pub fn resource_flags(resources: &CliResources) -> Vec<ExtensionFlag> {
    resources
        .flags()
        .into_iter()
        .map(|flag| {
            let (name, description, extension_path, kind) = match flag {
                crate::core::extensions::types::ExtensionFlag::Boolean {
                    name,
                    description,
                    extension_path,
                    ..
                } => (
                    name,
                    description,
                    extension_path,
                    ExtensionFlagKind::Boolean,
                ),
                crate::core::extensions::types::ExtensionFlag::String {
                    name,
                    description,
                    extension_path,
                    ..
                } => (name, description, extension_path, ExtensionFlagKind::String),
            };
            ExtensionFlag {
                name,
                description,
                kind,
                extension_path,
            }
        })
        .collect()
}

/// Where a session argument resolved to, `ResolvedSession`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ResolvedSession {
    /// A file path, used as given.
    Path(String),
    /// Found in the current project.
    Local(String),
    /// Found in another project, with the cwd it was recorded in.
    Global { path: String, cwd: String },
    /// Nowhere.
    NotFound(String),
}

/// A session the lookup lists can see: what resolution reads from `SessionInfo`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionRef {
    /// The session id.
    pub id: String,
    /// Its file.
    pub path: String,
    /// The cwd it was recorded in.
    pub cwd: String,
}

/// The three lookups [`resolve_session_arg`] makes, as closures so a test can answer them.
pub struct SessionLookups<'a> {
    /// `SessionManager.findById`: an exact id in the current project.
    pub exact_local: &'a dyn Fn(&str) -> Option<String>,
    /// `SessionManager.list`: the current project's sessions.
    pub list_local: &'a dyn Fn() -> Vec<SessionRef>,
    /// `SessionManager.listAll`: every project's sessions.
    pub list_all: &'a dyn Fn() -> Vec<SessionRef>,
}

/// `resolveSessionPath`: a path as given, then an exact or prefix id in the project, then anywhere.
///
/// The three tests are the original's and their order is the behaviour: a `--session` that looks like
/// both a file and an id is the file, and a local prefix match wins over a global exact one because a
/// user in the project means that project.
pub fn resolve_session_arg(arg: &str, cwd: &str, lookups: &SessionLookups<'_>) -> ResolvedSession {
    if arg.contains('/') || arg.contains('\\') || arg.ends_with(".jsonl") {
        return ResolvedSession::Path(resolve_path(arg, cwd, &PathInputOptions::default()));
    }
    if let Some(path) = (lookups.exact_local)(arg) {
        return ResolvedSession::Local(path);
    }
    if let Some(found) = (lookups.list_local)()
        .into_iter()
        .find(|session| session.id.starts_with(arg))
    {
        return ResolvedSession::Local(found.path);
    }
    let all = (lookups.list_all)();
    if let Some(found) = all
        .iter()
        .find(|session| session.id == arg)
        .or_else(|| all.iter().find(|session| session.id.starts_with(arg)))
    {
        return ResolvedSession::Global {
            path: found.path.clone(),
            cwd: found.cwd.clone(),
        };
    }
    ResolvedSession::NotFound(arg.to_owned())
}

/// `--session-dir ?? ENV_SESSION_DIR ?? settings.sessionDir ?? <agent>/sessions`.
///
/// The `??` chain is the original's, and each step's shape differs: `--session-dir` is normalized, the
/// environment variable is tilde-expanded, and the settings value falls back to the sessions
/// directory, which is why this answers a directory rather than an `Option`.
pub fn resolve_session_dir(
    args: &Args,
    env_session_dir: Option<&str>,
    settings: &SettingsManager,
    cwd: &str,
    agent_dir: &str,
) -> String {
    if let Some(dir) = &args.session_dir {
        return normalize_path(dir, &PathInputOptions::default());
    }
    if let Some(dir) = env_session_dir.filter(|dir| !dir.is_empty()) {
        return crate::config::expand_tilde_path(dir);
    }
    if let Some(dir) = settings.string_at("sessionDir") {
        return crate::config::expand_tilde_path(&dir);
    }
    // The original's `SessionManager.create(cwd, undefined)` falls back to `getDefaultSessionDir(cwd)`:
    // the encoded project directory under `sessions/`. A flat `sessions` root would put every project's
    // history in one place, and neither `--continue` nor `/resume` could tell them apart.
    crate::session_manager::default_session_dir_path(cwd, agent_dir, host_path_platform())
}

/// The startup settings manager: both documents, with the project's untrusted until trust is decided.
pub fn startup_settings_manager(cwd: &str, agent_dir: &str) -> SettingsManager {
    settings_manager(cwd, agent_dir, false)
}

fn settings_manager(cwd: &str, agent_dir: &str, trusted: bool) -> SettingsManager {
    SettingsManager::new(
        Box::new(FileSettingsStorage::new(
            Path::new(cwd),
            Path::new(agent_dir),
            crate::config::DEFAULT_CONFIG_DIR_NAME,
            Box::new(DirectorySettingsLock),
        )),
        trusted,
    )
}

/// `resolveProjectTrusted` for a run with no UI and no extension handlers.
///
/// The order is the original's: an override, then "nothing here needs protecting" (trusted unless the
/// store says otherwise), then the store's decision, then `defaultProjectTrust`, then - because
/// `hasUI` is false - untrusted. `core::project_trust::resolve_project_trusted` is that function, but
/// its option struct carries a non-`Send` selector callback even when the callback is `None`, and the
/// runtime's factory future must be `Send`, so the rule is written out here and used by every
/// non-interactive caller.
pub fn resolve_project_trusted_without_ui(
    cwd: &str,
    agent_dir: &str,
    override_value: Option<bool>,
    default_project_trust: &str,
) -> Result<bool, String> {
    if let Some(trusted) = override_value {
        return Ok(trusted);
    }
    let store = crate::trust_manager::ProjectTrustStore::new(Path::new(agent_dir));
    let home = std::env::var("HOME").unwrap_or_default();
    let decision = store
        .get(Path::new(cwd))
        .map_err(|error| error.to_string())?;
    if !crate::trust_manager::has_trust_requiring_project_resources(
        Path::new(cwd),
        Path::new(&home),
    ) {
        return Ok(!matches!(
            decision,
            crate::trust_manager::ProjectTrustDecision::Untrusted
        ));
    }
    match decision {
        crate::trust_manager::ProjectTrustDecision::Trusted => return Ok(true),
        crate::trust_manager::ProjectTrustDecision::Untrusted => return Ok(false),
        crate::trust_manager::ProjectTrustDecision::Unset => {}
    }
    Ok(default_project_trust == "always")
}

/// The trust decision for a command line whose values the caller has already parsed.
pub fn trusted_without_ui(args: &[String], cwd: &str, agent_dir: &str) -> bool {
    let parsed = crate::cli::args::parse_args(args);
    let default_project_trust = startup_settings_manager(cwd, agent_dir)
        .string_at("defaultProjectTrust")
        .unwrap_or_else(|| "ask".to_owned());
    resolve_project_trusted_without_ui(
        cwd,
        agent_dir,
        parsed.project_trust_override,
        &default_project_trust,
    )
    .unwrap_or(false)
}

/// The providers an auth command resolves against, from the same catalog the runtime uses.
///
/// The arguments are no longer a source of providers: the catalog is the same for every run, and a
/// `--model` reference resolves against it rather than being injected as a provider of its own.
pub fn providers_for_auth(_args: &Args, agent_dir: &str) -> Vec<Arc<Provider>> {
    builtin_providers(agent_dir)
}

/// What the session resolution decided: a store, or a silent exit.
// The manager variant is the whole store; the enum is produced once per startup or replacement.
#[allow(clippy::large_enum_variant)]
pub enum SessionSelection {
    /// The store the session runs on.
    Manager(SessionManager),
    /// `process.exit(code)`: the user declined a fork or cancelled the picker.
    Exit(i32),
}

impl std::fmt::Debug for SessionSelection {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SessionSelection::Manager(manager) => formatter
                .debug_struct("SessionSelection::Manager")
                .field("session_id", &manager.session_id())
                .finish(),
            SessionSelection::Exit(code) => formatter
                .debug_tuple("SessionSelection::Exit")
                .field(code)
                .finish(),
        }
    }
}

/// The two questions session resolution may ask a user.
///
/// A trait because the interactive answers are a stdin line and a full-screen picker, and a test has
/// neither: it supplies the answers and asserts the resulting store.
pub trait SessionUi: Send + Sync {
    /// `promptConfirm`: whether the user agreed.
    fn confirm(&self, message: &str) -> bool;
    /// `selectSession`: the chosen session file, or `None` when the picker was cancelled.
    fn pick_session(&self, cwd: &str, session_dir: &str, agent_dir: &str) -> Option<String>;
}

/// The real UI: a stdin line for a confirmation, the TUI picker for a resume.
pub struct ProcessSessionUi;

impl SessionUi for ProcessSessionUi {
    /// `promptConfirm`: one line from stdin, `y` or `yes` to agree.
    ///
    /// `main.ts` builds a readline interface per question; a line read from stdin is the same
    /// behaviour without a terminal layer this crate does not own.
    fn confirm(&self, message: &str) -> bool {
        use std::io::{BufRead, Write};
        let _ = write!(std::io::stdout(), "{message} [y/N] ");
        let _ = std::io::stdout().flush();
        let mut line = String::new();
        if std::io::stdin().lock().read_line(&mut line).is_err() {
            return false;
        }
        let answer = line.trim().to_lowercase();
        answer == "y" || answer == "yes"
    }

    fn pick_session(&self, cwd: &str, session_dir: &str, agent_dir: &str) -> Option<String> {
        use std::io::IsTerminal;
        if !std::io::stdin().is_terminal() {
            return None;
        }
        let platform = host_path_platform();
        let current = SessionManager::list(cwd, Some(session_dir), None, platform, agent_dir);
        let all = SessionManager::list_all(agent_dir, Some(session_dir), None, platform);
        let settings = startup_settings_manager(cwd, agent_dir);
        select_session(current, Some(all), &settings, cwd, agent_dir)
    }
}

/// `createSessionManager`: the store the arguments name, or a silent exit.
///
/// The order is `main.ts`'s: help, `--list-models` and `--no-session` are in memory; `--fork` refuses an
/// existing target id, then forks the resolved source; `--session` opens, prompting to fork when the
/// session belongs to another project; `--resume` picks; `--continue` reads the latest; `--session-id`
/// opens it when it exists and warns when it does not; otherwise a new session.
///
/// # Errors
///
/// The `--flag[=value]` pairs the parser did not recognise, as the extension flag values the services
/// apply.
///
/// A bare `--flag` is `true` and `--flag=value` is the string; a name no extension registered becomes
/// the original's `Unknown option` diagnostic inside the services, which is why nothing is filtered
/// here.
pub fn extension_flag_values(
    args: &Args,
) -> Option<std::collections::BTreeMap<String, dpi_ai_core::JsonValue>> {
    if args.unknown_flags.is_empty() {
        return None;
    }
    let mut values = std::collections::BTreeMap::new();
    for (name, value) in &args.unknown_flags {
        let value = match value {
            crate::cli::args::UnknownFlagValue::Present => dpi_ai_core::JsonValue::Bool(true),
            crate::cli::args::UnknownFlagValue::Value(text) => {
                dpi_ai_core::JsonValue::String(text.clone())
            }
        };
        values.insert(name.clone(), value);
    }
    Some(values)
}

/// `--name`: labels the session just resolved, or refuses a value that trims to nothing.
///
/// The original treats an empty name as a startup error (`Error: --name requires a non-empty value`
/// and exit 1) rather than leaving the session unnamed.
///
/// # Errors
///
/// That message, when the flag's value is empty or whitespace.
pub fn apply_session_name(args: &Args, session_manager: &SessionManager) -> Result<(), String> {
    let Some(raw) = &args.name else {
        return Ok(());
    };
    let Some(name) = crate::cli::args::normalize_session_name(raw) else {
        return Err("--name requires a non-empty value".to_owned());
    };
    session_manager.append_session_info(&name);
    Ok(())
}

/// The messages the original prints before exiting with 1.
pub fn create_session_manager(
    args: &Args,
    cwd: &str,
    session_dir: &str,
    agent_dir: &str,
    ui: &dyn SessionUi,
) -> Result<SessionSelection, String> {
    let clock = Arc::new(SystemSessionClock);
    let platform = host_path_platform();
    let dir = Some(session_dir);
    let new_session = || NewSessionOptions {
        id: args.session_id.clone(),
        ..NewSessionOptions::default()
    };
    let exact_local =
        |id: &str| SessionManager::find_by_id(cwd, id, Some(session_dir), platform, agent_dir);
    let list_local = || {
        SessionManager::list(cwd, Some(session_dir), None, platform, agent_dir)
            .into_iter()
            .map(session_ref)
            .collect()
    };
    let list_all = || {
        SessionManager::list_all(agent_dir, Some(session_dir), None, platform)
            .into_iter()
            .map(session_ref)
            .collect()
    };
    let lookups = SessionLookups {
        exact_local: &exact_local,
        list_local: &list_local,
        list_all: &list_all,
    };

    if args.session_id.is_some() {
        // A `--session-id` is validated before any store is opened, so a malformed id cannot reach
        // the file system.
        if args.session.is_none() && args.fork.is_none() && args.continue_session.is_none() {
            if let Some(id) = &args.session_id {
                assert_valid_session_id(id)?;
            }
        }
    }

    if args.no_session.unwrap_or(false) || args.help.unwrap_or(false) || args.list_models.is_some()
    {
        return Ok(SessionSelection::Manager(SessionManager::in_memory(
            cwd,
            new_session(),
            None,
            clock,
            platform,
        )));
    }

    if let Some(fork) = &args.fork {
        if let Some(id) = &args.session_id
            && (lookups.exact_local)(id).is_some()
        {
            return Err(format!("Session already exists with id '{id}'"));
        }
        let path = match resolve_session_arg(fork, cwd, &lookups) {
            ResolvedSession::Path(path)
            | ResolvedSession::Local(path)
            | ResolvedSession::Global { path, .. } => path,
            ResolvedSession::NotFound(arg) => {
                return Err(format!("No session found matching '{arg}'"));
            }
        };
        return SessionManager::fork_from(
            &path,
            cwd,
            dir,
            new_session(),
            clock,
            platform,
            agent_dir,
        )
        .map(SessionSelection::Manager);
    }

    if let Some(session) = &args.session {
        match resolve_session_arg(session, cwd, &lookups) {
            ResolvedSession::Path(path) | ResolvedSession::Local(path) => {
                return Ok(SessionSelection::Manager(SessionManager::open(
                    &path, dir, None, clock, platform,
                )));
            }
            ResolvedSession::Global { path, cwd: other } => {
                write_line(&format!("Session found in different project: {other}"));
                if !ui.confirm("Fork this session into current directory?") {
                    write_line("Aborted.");
                    return Ok(SessionSelection::Exit(0));
                }
                return SessionManager::fork_from(
                    &path,
                    cwd,
                    dir,
                    new_session(),
                    clock,
                    platform,
                    agent_dir,
                )
                .map(SessionSelection::Manager);
            }
            ResolvedSession::NotFound(arg) => {
                return Err(format!("No session found matching '{arg}'"));
            }
        }
    }

    if args.resume.unwrap_or(false) {
        let Some(path) = ui.pick_session(cwd, session_dir, agent_dir) else {
            write_line("No session selected");
            return Ok(SessionSelection::Exit(0));
        };
        return Ok(SessionSelection::Manager(SessionManager::open(
            &path, dir, None, clock, platform,
        )));
    }

    if args.continue_session.unwrap_or(false) {
        return Ok(SessionSelection::Manager(SessionManager::continue_recent(
            cwd, dir, clock, platform, agent_dir,
        )));
    }

    if let Some(id) = &args.session_id
        && let Some(path) = (lookups.exact_local)(id)
    {
        return Ok(SessionSelection::Manager(SessionManager::open(
            &path, dir, None, clock, platform,
        )));
    }
    if let Some(id) = &args.session_id {
        write_line(&format!(
            "Warning: No project session found with id '{id}'; creating a new session with that id."
        ));
    }

    Ok(SessionSelection::Manager(SessionManager::create(
        cwd,
        dir,
        new_session(),
        clock,
        platform,
        agent_dir,
    )))
}

fn session_ref(info: crate::session_manager::SessionInfo) -> SessionRef {
    SessionRef {
        id: info.id,
        path: info.path,
        cwd: info.cwd,
    }
}

/// `console.log`: one line on stdout, through the output guard so a taken-over stdout diverts it.
pub(crate) fn write_line(text: &str) {
    let _ = crate::output_guard::write_stdout(&format!("{text}\n"));
}
/// The cwd-bound half of `main.ts`'s `createRuntime` factory.
///
/// Holds only the CLI arguments and two strings, so it is `Send + Sync` and the factory future it
/// produces is `Send` - which the runtime's `create_runtime` requires.
struct RuntimeBuilder {
    args: Args,
    agent_dir: String,
    default_project_trust: String,
}

impl RuntimeBuilder {
    /// Services and a session for `target`, plus everything either reported.
    ///
    /// The order is `createRuntime`'s: trust, settings, resources, extension binding, credentials,
    /// model runtime, services, model and tool options, session.
    async fn create(
        &self,
        target: RuntimeTarget,
    ) -> Result<CreateAgentSessionRuntimeResult, String> {
        let cwd = target.cwd.clone();
        let agent_dir = self.agent_dir.clone();
        let trusted = self.project_trusted(&cwd)?;

        let settings = CliSettings::shared(Path::new(&cwd), Path::new(&agent_dir), trusted);
        let resources = CliResources::load(
            &cwd,
            &agent_dir,
            trusted,
            &self.args,
            ExtensionDiscovery::Deferred,
        )?;
        let mode = extension_mode(&self.args);
        // `builtin:` paths name a built-in the host loads itself: an implemented one is appended to the
        // tool set below, and one this build does not implement is reported here. Removing them keeps
        // the binding from refusing a name it does not know, and leaves any unknown `builtin:` name to
        // its own `Unknown built-in extension` text.
        let mut extension_paths = resources.extension_paths();
        let builtin_gaps = crate::extensions::builtin::take_builtin_paths(&mut extension_paths);
        let extensions = Arc::new(ExtensionRuntimeBinding::from_paths(
            Path::new(&cwd),
            mode,
            &extension_paths,
        ));
        // The transcript an extension reads and writes: bound before the session exists, because
        // `session_start` runs at construction and that is when an extension restores the state it
        // appended on the previous run. The session itself is attached below, which is what lets an
        // append be reported to the renderer.
        let session_handle = crate::core::extensions::session_access::SessionHandle::new(
            Arc::clone(target.session_manager.store()),
        );
        extensions.bind_session(Arc::clone(&session_handle)
            as Arc<dyn crate::core::extensions::session_access::SessionAccess>);

        // One credential overlay serves both the runtime's model selection and the facade's requests:
        // `auth.json` and env vars read through, and `--api-key` stays process-local.
        let credentials = Arc::new(RuntimeCredentials::new(Arc::new(AuthStorage::create(
            Some(&format!("{agent_dir}/auth.json")),
        ))));
        let providers = builtin_providers(&agent_dir);
        let runtime = Arc::new(ModelRuntime::build(
            ModelRuntimeOptions {
                credentials: Some(Arc::clone(&credentials) as Arc<dyn CredentialStore>),
                auth_path: Some(format!("{agent_dir}/auth.json")),
                models_path: Some(Some(format!("{agent_dir}/models.json"))),
                ..ModelRuntimeOptions::default()
            },
            &agent_dir,
            providers.clone(),
            Arc::new(crate::core::provider_composer::ConfigComposer::new()),
        ));

        let services = create_agent_session_services(CreateServicesOptions {
            cwd: cwd.clone(),
            agent_dir: Some(agent_dir.clone()),
            settings_manager: Arc::clone(&settings) as Arc<dyn SettingsStore>,
            model_runtime: Some(Arc::clone(&runtime)),
            builtin_providers: providers,
            composer: Arc::new(crate::core::provider_composer::ConfigComposer::new()),
            model_runtime_signal: None,
            // The flag values are applied against the extension binding below, which is the only
            // holder of the registered flags: this host's loader adapter answers `getExtensions()`
            // empty, so validating here would report every registered flag as an unknown option.
            extension_flag_values: None,
            // The session binds the extension runtime separately, exactly as the interactive host does.
            resource_loader: Some(Arc::new(ServiceLoader)),
        })
        .await?;

        let mut diagnostics = services.diagnostics.clone();
        // `bindCore`: the providers an extension registered while loading are installed now that the
        // runtime exists. A virtual model cannot be: its router is a function, and the queue carries
        // JSON, so it is named rather than installed with no route.
        let provider_failures =
            crate::core::extensions::runtime_binding::install_queued_provider_registrations(
                &extensions,
                &runtime,
            );
        for (name, message) in provider_failures {
            diagnostics.push(
                crate::core::agent_session_services::DiagnosticLevel::Warning
                    .diagnostic(format!("failed to register provider \"{name}\": {message}")),
            );
        }
        // `applyExtensionFlagValues`, against the flags the extensions actually registered: a
        // `boolean` flag stores `true`, a `string` flag stores its value, and an unknown name or a
        // string flag without a value is a diagnostic.
        diagnostics
            .extend(extensions.apply_flag_values(extension_flag_values(&self.args).as_ref()));
        // `create_agent_session_services` refreshes the runtime, which composes providers and queues the
        // availability pass. Reading the catalogue before that pass finishes is the race that leaves a
        // `models.json` provider's models out of the listing and makes `--model` fail to resolve.
        let _ = runtime.get_available(None).await;
        for error in extensions.load_errors() {
            diagnostics.push(
                crate::core::agent_session_services::DiagnosticLevel::Error.diagnostic(format!(
                    "Failed to load extension \"{}\": {}",
                    error.path, error.error
                )),
            );
        }
        // A built-in this build does not implement is a warning, not a failed load: the session starts
        // without it, which is what the original's four-name list would have supplied.
        for gap in &builtin_gaps {
            diagnostics.push(
                crate::core::agent_session_services::DiagnosticLevel::Warning
                    .diagnostic(gap.error.clone()),
            );
        }
        {
            // Scoped so the settings manager - which is not `Send` - is dropped before any await.
            let mut settings_for_errors = settings_manager(&cwd, &agent_dir, trusted);
            diagnostics.extend(
                crate::core::settings_diagnostics::collect_settings_diagnostics(
                    &mut settings_for_errors,
                ),
            );
        }
        diagnostics.extend(resources.diagnostics());

        let scoped_models = self.scoped_models(&self.args, settings.as_ref(), &runtime);
        for diagnostic in &scoped_models.diagnostics {
            diagnostics.push(
                crate::core::agent_session_services::DiagnosticLevel::Warning
                    .diagnostic(diagnostic.message.clone()),
            );
        }
        // The resolver and the SDK each name a `ScopedModel`; they are the same two fields, and the
        // conversion is here because only the resolver reads cycle patterns.
        let scoped: Vec<ScopedModel> = scoped_models
            .scoped_models
            .into_iter()
            .map(|scoped| ScopedModel {
                model: scoped.model,
                thinking_level: scoped.thinking_level,
            })
            .collect();
        let options = self.session_options(
            settings.as_ref(),
            &runtime,
            scoped,
            !target.session_manager.store().branch().is_empty(),
            &mut diagnostics,
        );
        if let Some(key) = &self.args.api_key {
            match &options.model {
                // A refused runtime key surfaces on the first request, which reports it with the
                // provider's own message; the original also only awaits the setter.
                Some(model) => {
                    let _ = runtime
                        .set_runtime_api_key(model.provider.as_str(), key)
                        .await;
                }
                // `--api-key` without a model it could belong to is a startup error the original
                // reports as a diagnostic rather than silently dropping the key.
                None => diagnostics.push(
                    crate::core::agent_session_services::AgentSessionRuntimeDiagnostic {
                        level: crate::core::agent_session_services::DiagnosticLevel::Error,
                        message: "--api-key requires a model to be specified via --model, --provider/--model, or --models".to_owned(),
                    },
                ),
            }
        }

        let store = Arc::clone(target.session_manager.store());
        let models = Arc::new(ModelCatalogOf(Arc::clone(&runtime)));
        // The session's transport, built once: the agent and the compactor share it, so a summary goes
        // out through the same provider auth, proxy and attribution headers a turn does. `provider_stream`
        // is stateless, and handing both one instance is what makes that a fact rather than a convention.
        let stream = provider_stream(
            Arc::clone(&runtime),
            Arc::clone(&credentials) as Arc<dyn CredentialStore>,
        );
        let clock: Arc<dyn crate::core::agent_session::seams::Clock> = Arc::new(HostClock);
        // `ctx.modelRegistry`: the same runtime and transport a turn uses, so an extension's own
        // model call takes the session's credential and proxy rather than a second configuration.
        let model_registry = Arc::new(
            crate::core::model_registry::ModelRegistry::new(Arc::clone(&runtime))
                .with_transport(Arc::clone(&stream), tokio::runtime::Handle::current()),
        );
        extensions.bind_models(crate::core::extensions::model_access::model_access(
            Arc::clone(&model_registry),
            Arc::clone(&stream),
            tokio::runtime::Handle::current(),
        ));
        // The compiled `llama.cpp` built-in: provider registration plus `/llama`, over the same
        // registry a turn uses, so its catalog sync and auth resolve the session's configuration.
        {
            let registry = Arc::new(crate::core::model_registry::ModelRegistry::new(Arc::clone(
                &runtime,
            )));
            let builtin = crate::extensions::llama::index::LlamaBuiltin::new(Arc::clone(&registry));
            if let Err(message) = builtin.register() {
                diagnostics.push(
                    crate::core::agent_session_services::DiagnosticLevel::Warning.diagnostic(
                        format!("failed to register provider \"llama.cpp\": {message}"),
                    ),
                );
            }
            extensions
                .with_runner_locked_async(|runner| {
                    runner.bridge().register_command(
                        "builtin:llama.cpp".to_owned(),
                        "llama".to_owned(),
                        "Manage llama.cpp router models".to_owned(),
                    );
                    runner.add(Box::new(builtin));
                })
                .await;
        }
        // The built-in extensions register their tools the way a user extension does: `codemode` and
        // `tool_search`, both `defaultActive: false`, so they exist for `--tools` and `defaultTools`
        // but are not declared until one of them activates them. The handle the two tools read the
        // session through is bound below, once the session exists.
        let builtin_actions = Arc::new(crate::extensions::builtin::BuiltinActions::new(
            settings.document(),
        ));
        // The context every built-in tool's `execute` reads: `read` takes the selected model's image
        // profile from it and marks `imageUnsupportedByModel` for a model with no image input. The
        // slot exists before the session does, because the definitions carry its factory, and is
        // bound to the session right after `AgentSession::create` below.
        let tool_context =
            crate::core::tools::session_tool_context::SessionToolContextSlot::new(cwd.clone());
        let tool_context_factory = tool_context.context_factory();
        // `-ne` disables built-in extensions as well as discovery ("Disable extension discovery and
        // built-in extensions"), so their tools are not defined at all: the original's prompt has no
        // `codemode` line and no codemode rule under it, and a declared-but-inactive definition here
        // was enough to leak both into `selected_tools`.
        let no_builtin_extensions = self.args.no_extensions.unwrap_or(false);
        let (builtin_tools, builtin_warnings) = if no_builtin_extensions {
            (Vec::new(), Vec::new())
        } else {
            crate::extensions::builtin::builtin_tool_definitions(
                Arc::clone(&builtin_actions)
                    as Arc<dyn crate::core::extensions::types::ExtensionActions>,
                &crate::core::agent_session::extensions::ExtensionRuntime::registered_tools(
                    &*extensions,
                ),
                Some(&tool_context_factory),
                // `codemode`'s `models.*` namespace answers from the same registry `ctx.modelRegistry`
                // carries, so a script's classifier or image call takes the session's credentials.
                Some(&model_registry),
            )
        };
        for warning in builtin_warnings {
            diagnostics.push(
                crate::core::agent_session_services::DiagnosticLevel::Warning
                    .diagnostic(warning.warning),
            );
        }
        let mut tools: Vec<crate::core::agent_session::tools::ToolDefinition> =
            create_coding_tool_definitions_with_context(
                &cwd,
                ToolsOptions::new(),
                Some(&tool_context_factory),
            )
            .into_iter()
            .map(crate::core::tools::tool_definition_wrapper::into_session_definition)
            .collect();
        tools.extend(builtin_tools);
        let tools: Arc<Vec<crate::core::agent_session::tools::ToolDefinition>> = Arc::new(tools);
        // The prompt's tool list shows each tool's `promptSnippet` ("Read file contents"), not its
        // model-facing description; using the description here is what made the `<tools>` block list
        // paragraphs where the original lists one line per tool.
        let snippets: Vec<(String, String)> = tools
            .iter()
            .filter_map(|tool| {
                let name = tool.tool.declaration().name;
                tool.prompt_snippet.clone().map(|snippet| (name, snippet))
            })
            .collect();
        let compactor = Arc::new(crate::core::agent_session::ModelCompactor::new(
            Arc::clone(&store),
            Arc::clone(&settings) as Arc<dyn SettingsStore>,
            Arc::clone(&stream),
            Arc::clone(&clock),
            Arc::new(dpi_ai::retry::TokioSleeper),
        ));
        let compactor_dep: Arc<dyn Compactor> = compactor.clone();
        let summarizer_dep: Arc<dyn BranchSummarizer> = compactor;
        let mut host = SessionDependencies::new(
            Arc::clone(&store),
            Arc::clone(&settings) as Arc<dyn SettingsStore>,
            Arc::clone(&models) as Arc<dyn ModelCatalog>,
            Arc::clone(&resources) as Arc<dyn ResourceProvider>,
            compactor_dep,
            summarizer_dep,
            Arc::clone(&extensions)
                as Arc<dyn crate::core::agent_session::extensions::ExtensionRuntime>,
            Arc::clone(&clock),
        );
        host.builtin_tools = tools;
        host.prompt_builder = Arc::new(CliPrompt::new(cwd.clone(), snippets));
        host.cwd = cwd.clone();
        // `/export` and RPC `export_html` write the same document `--export` does (`session_exporter`).
        host.exporter = crate::core::session_exporter::FileSessionExporter::load()
            .ok()
            .map(|exporter| {
                Arc::new(exporter) as Arc<dyn crate::core::agent_session::seams::SessionExporter>
            });
        host.extension_mode = mode;
        host.session_start_reason = start_reason(&target);
        host.previous_session_file = target.previous_session_file.clone();
        // Cache warming, as `core/sdk.ts` builds it: the transport, the store the refresh's `usage`
        // entry lands in, the setting, and the extension seam that may veto or force a refresh.
        host.cache_warmer = Some(Arc::new(crate::core::cache_warmer::CacheWarmer::new(
            Arc::new(crate::core::cache_warmer::StreamWarmStreamer::new(
                Arc::clone(&stream),
            )),
            Arc::new(crate::core::cache_warmer::StoreWarmSession::new(
                Arc::clone(&store),
            )),
            {
                let settings = Arc::clone(&settings);
                Arc::new(move || settings.cache_warming_mode())
            },
            {
                let extensions = Arc::clone(&extensions);
                Arc::new(move |event| {
                    let extensions = Arc::clone(&extensions);
                    Box::pin(async move {
                        Ok(crate::core::agent_session::extensions::ExtensionRuntime::cache_warming_decision(
                            extensions.as_ref(),
                            &event,
                        )
                        .await)
                    }) as crate::core::cache_warmer::CacheWarmingDecisionFuture
                })
            },
            Arc::clone(&clock),
            Arc::new(crate::core::cache_warmer::TokioCacheWarmerScheduler),
        )));

        let create_options = CreateAgentSessionOptions {
            cwd: Some(cwd.clone()),
            agent_dir: Some(agent_dir),
            model_runtime: Some(Arc::clone(&runtime)),
            model: options.model.clone(),
            thinking_level: options.thinking_level,
            scoped_models: options.scoped_models.clone(),
            no_tools: options.no_tools,
            tools: options.tools.clone(),
            exclude_tools: options.exclude_tools.clone(),
            ..CreateAgentSessionOptions::default()
        };
        let resolved = resolve_session_options(
            &create_options,
            target.session_manager.as_ref(),
            settings.as_ref(),
            models.as_ref(),
        )
        .await?;
        // The metadata a resume reads, written before the session exists, which is the order the SDK
        // uses: the entries are what the session's own branch walk will see.
        for entry in &resolved.transcript_entries {
            match entry {
                PendingEntry::ModelChange { provider, model_id } => {
                    store.append_model_change(provider, model_id);
                }
                PendingEntry::ThinkingLevelChange { level } => {
                    store.append_thinking_level_change(*level);
                }
            }
        }
        host.cwd = resolved.cwd.clone();
        host.scoped_models = create_options
            .scoped_models
            .clone()
            .unwrap_or_default()
            .into_iter()
            .map(|scoped| crate::core::agent_session::seams::ScopedModel {
                model: scoped.model,
                thinking_level: scoped.thinking_level,
            })
            .collect();
        host.initial_active_tool_names = Some(resolved.initial_active_tool_names.clone());
        host.uses_default_tools = resolved.uses_default_tools;
        host.default_tool_modifiers = resolved.default_tool_modifiers.clone();
        host.allowed_tool_names = resolved.allowed_tool_names.clone();
        host.excluded_tool_names = resolved.excluded_tool_names.clone();

        // The session is built here rather than through `core::sdk::create_agent_session` for one
        // reason: that function's `AgentOptions` keeps the default transport, and a print or RPC run
        // must send through the facade. Everything else - the resolution above, the metadata, the
        // host fields - is the SDK's own sequence, and the interactive host composes its session the
        // same way.
        let session = AgentSession::create(
            host,
            AgentOptions {
                stream_fn: Arc::clone(&stream),
                initial_state: AgentInitialState {
                    system_prompt: Some(String::new()),
                    model: resolved.model.clone(),
                    thinking_level: thinking_level_of(resolved.thinking_level),
                    tools: Vec::new(),
                    messages: store.projection().messages,
                },
                session_id: Some(store.session_id()),
                ..AgentOptions::default()
            },
        );
        // `dpi` for the built-in tools: from here on a `tool_search` call reads the live tool registry
        // and a `codemode` script reads the settings the session started with.
        builtin_actions.bind(&session.core());
        // The session, attached to the extension handle the transcript was already bound to: an
        // entry an extension appends from here on is reported to the renderer as it is written.
        session_handle.attach(session.core());
        // And the context the built-in tools execute with: from here on `read` resizes an image with
        // the selected model's profile instead of its own fallback.
        tool_context.bind(&session.core());
        let created = crate::core::sdk::CreateAgentSessionResult {
            session,
            extensions: LoadExtensionsResult::default(),
            model_fallback_message: resolved.model_fallback_message.clone(),
        };
        // `--model sonnet:high` and `--thinking` are CLI overrides a restored session must not win
        // against: the level is re-applied after the session exists, which is the original's order.
        if options.thinking_is_override && created.session.model().is_some() {
            created.session.set_thinking_level(
                created.session.thinking_level(),
                crate::core::agent_session::config::ModelMutationOptions::default(),
            );
        }
        if let Some(message) = &created.model_fallback_message
            && created.session.model().is_some()
        {
            diagnostics.push(
                crate::core::agent_session_services::DiagnosticLevel::Warning
                    .diagnostic(message.clone()),
            );
        }

        // The MCP extension: `session_start` connects every configured server and registers its tools
        // on the session. It runs last, after the session has finished applying its own loadout, so a
        // server's tools are not cleared by that loadout. `--no-mcp` skips it, and `--no-extensions`
        // skips every built-in, which is the original's `noExtensions` filter over `builtInExtensions`.
        if !self.args.no_mcp.unwrap_or(false) && !self.args.no_extensions.unwrap_or(false) {
            let mcp = crate::extensions::mcp::binding::start_mcp(
                created.session.core(),
                &cwd,
                &self.agent_dir,
                trusted,
            )
            .await;
            // The runner dispatches `session_shutdown`, `turn_start` and `tool_call` to it from here,
            // and `/mcp` resolves to its command handler.
            crate::extensions::mcp::binding::attach_mcp_extension(&extensions, mcp).await;
        }

        Ok(CreateAgentSessionRuntimeResult {
            result: created,
            services,
            diagnostics,
        })
    }

    /// The project-trust decision for a non-interactive run.
    fn project_trusted(&self, cwd: &str) -> Result<bool, String> {
        resolve_project_trusted_without_ui(
            cwd,
            &self.agent_dir,
            self.args.project_trust_override,
            &self.default_project_trust,
        )
    }

    /// `--models`, or the settings' `enabledModels`, resolved against the runtime.
    fn scoped_models(
        &self,
        args: &Args,
        settings: &CliSettings,
        runtime: &ModelRuntime,
    ) -> crate::core::model_resolver::ResolveModelScopeResult {
        let patterns = args
            .models
            .clone()
            .or_else(|| settings.enabled_models())
            .unwrap_or_default();
        if patterns.is_empty() {
            return crate::core::model_resolver::ResolveModelScopeResult::default();
        }
        let models = runtime.get_available_snapshot();
        resolve_model_scope_from_models(&patterns, &models)
    }

    /// `buildSessionOptions`: the model, the level and the tool selection the session starts with.
    fn session_options(
        &self,
        settings: &CliSettings,
        runtime: &ModelRuntime,
        scoped_models: Vec<ScopedModel>,
        has_existing_session: bool,
        diagnostics: &mut Vec<crate::core::agent_session_services::AgentSessionRuntimeDiagnostic>,
    ) -> SessionOptionSet {
        use crate::core::agent_session_services::DiagnosticLevel;
        let args = &self.args;
        let mut options = SessionOptionSet::default();
        if args.provider.is_some() && args.model.is_none() {
            diagnostics.push(DiagnosticLevel::Error.diagnostic(format!(
                "--provider requires --model (for example: --provider {} --model <pattern>)",
                args.provider.clone().unwrap_or_default()
            )));
        }
        if let Some(pattern) = &args.model {
            // The whole catalogue, not just the available half: `resolveCliModel` itself decides what a
            // reference may use, through the auth predicate below, and an inline `--api-key` is not a
            // stored credential the availability pass could see.
            let models = runtime.get_models(None);
            let resolved = resolve_cli_model(&ResolveCliModelOptions {
                cli_provider: args.provider.as_deref(),
                cli_model: Some(pattern),
                cli_thinking: args.thinking,
                inline_api_key: args.api_key.is_some(),
                models: &models,
                has_configured_auth: &|provider: &str| runtime.has_configured_auth(provider),
            });
            if let Some(warning) = &resolved.warning {
                diagnostics.push(DiagnosticLevel::Warning.diagnostic(warning.clone()));
            }
            if let Some(error) = &resolved.error {
                diagnostics.push(DiagnosticLevel::Error.diagnostic(error.clone()));
            }
            if let Some(model) = resolved.model {
                options.model = Some(model);
                if args.thinking.is_none() && resolved.thinking_level.is_some() {
                    options.thinking_level = resolved.thinking_level;
                    options.thinking_is_override = true;
                }
            }
        }
        if options.model.is_none() && !scoped_models.is_empty() && !has_existing_session {
            // A saved default inside the scope wins over the first entry, which is what makes
            // `--models a,b` keep honouring the user's chosen default.
            let saved = settings
                .default_provider()
                .zip(settings.default_model())
                .and_then(|(provider, id)| runtime.get_model(&provider, &id));
            let in_scope = saved.and_then(|saved| {
                scoped_models.iter().find(|scoped| {
                    scoped.model.id == saved.id && scoped.model.provider == saved.provider
                })
            });
            let chosen = in_scope.unwrap_or(&scoped_models[0]);
            options.model = Some(chosen.model.clone());
            if args.thinking.is_none() {
                options.thinking_level = chosen.thinking_level;
            }
        }
        if let Some(level) = args.thinking {
            options.thinking_level = Some(level);
            options.thinking_is_override = true;
        }
        options.scoped_models = if scoped_models.is_empty() {
            None
        } else {
            Some(scoped_models)
        };
        if args.no_tools.unwrap_or(false) {
            options.no_tools = Some(NoTools::All);
        } else if args.no_builtin_tools.unwrap_or(false) {
            options.no_tools = Some(NoTools::Builtin);
        }
        options.tools = args.tools.clone();
        options.exclude_tools = args.exclude_tools.clone();
        options
    }
}

/// The session options `buildSessionOptions` decides, plus whether the level came from the CLI.
#[derive(Default)]
struct SessionOptionSet {
    model: Option<Model>,
    thinking_level: Option<ModelThinkingLevel>,
    scoped_models: Option<Vec<ScopedModel>>,
    no_tools: Option<NoTools>,
    tools: Option<Vec<String>>,
    exclude_tools: Option<Vec<String>>,
    /// `parsed.thinking !== undefined || cliThinkingFromModel`.
    thinking_is_override: bool,
}

/// The extension mode a run reports, from the CLI's output mode.
fn extension_mode(args: &Args) -> crate::extensions::ExtensionMode {
    match args.mode {
        Some(crate::cli::args::Mode::Rpc) => crate::extensions::ExtensionMode::Rpc,
        Some(crate::cli::args::Mode::Json) => crate::extensions::ExtensionMode::Json,
        _ => crate::extensions::ExtensionMode::Print,
    }
}

/// `session_start`'s reason: the first runtime reports `startup`, replacements their own reason.
fn start_reason(target: &RuntimeTarget) -> crate::extensions::SessionStartReason {
    match (target.reason, &target.previous_session_file) {
        (StartReason::New, None) => crate::extensions::SessionStartReason::Startup,
        (StartReason::New, Some(_)) => crate::extensions::SessionStartReason::New,
        (StartReason::Resume, _) => crate::extensions::SessionStartReason::Resume,
        (StartReason::Fork, _) => crate::extensions::SessionStartReason::Fork,
    }
}
/// Every provider this build can serve, with a transport attached.
///
/// Two sources. The built-ins are `dpi-ai`'s generated catalog (`providers_all`): all 43, each with the
/// auth the original gives it, its real base URL and its whole model list, which is what makes
/// `--list-models` and `--model provider/id` read the catalog the original ships instead of a
/// per-reference invention. The rest are the providers a `models.json` declares beyond the catalog,
/// composed from the file with a stream implementation chosen by their models' api - a provider
/// composed with no base has no stream implementation (`provider_composer::composed_api`), so every
/// request would be refused.
///
/// A `models.json` entry for a built-in id is deliberately not constructed here: the runtime's
/// composer wraps the built-in provider, which is what keeps its auth and OAuth flows while taking
/// the file's endpoint, key and model overrides.
fn builtin_providers(agent_dir: &str) -> Vec<Arc<Provider>> {
    let config = std::fs::read_to_string(format!("{agent_dir}/models.json"))
        .ok()
        .and_then(|text| JsonValue::parse(&text).ok());
    let declared = config
        .as_ref()
        .and_then(|value| value.get("providers").or(Some(value)))
        .and_then(|providers| providers.as_object().cloned())
        .unwrap_or_default();

    let http: Arc<dyn dpi_ai::http::HttpClient> = Arc::new(dpi_ai::http::ReqwestClient::new());
    let transport = dpi_ai::providers_all::BuiltinTransport::new(Arc::clone(&http));
    let mut providers = dpi_ai::providers_all::builtin_providers(&transport);

    let parts = Arc::new(dpi_ai::provider_bridges::RequestParts {
        http: Arc::clone(&http),
        clock: dpi_ai::clock::Clock::host(),
        hooks: dpi_ai_core::RequestHooks::default(),
        runtime: None,
    });
    let adapter = Arc::new(dpi_ai::openai_completions_provider::AdapterContext {
        http,
        clock: dpi_ai::clock::Clock::host(),
        hooks: dpi_ai_core::RequestHooks::default(),
        runtime: None,
    });

    for (id, entry) in declared.iter() {
        if dpi_ai::providers_all::provider_spec(id).is_some() {
            continue;
        }
        let models = provider_models(id, Some(entry));
        let Some(api) = models.first().map(|model| model.api.as_str().to_owned()) else {
            continue;
        };
        let Some(streams) = streams_for_api(&api, &parts, &adapter) else {
            continue;
        };
        let auth = ProviderAuth {
            api_key: Some(Arc::new(EnvApiKeyAuth::new(
                id.to_string(),
                provider_env_vars(id),
            ))),
            oauth: None,
        };
        if let Ok(provider) = Provider::create(CreateProviderOptions {
            id: id.to_string(),
            name: None,
            models: models.into_iter().map(AnyModel::Chat).collect(),
            auth,
            api: ApiImplementations::Single(streams),
            classifiers: dpi_ai::provider_registry::ClassifierImplementations::empty(),
        }) {
            providers.push(Arc::new(provider));
        }
    }
    providers
}

/// One provider's models: `models.json` when it declares them, else the built-in catalog.
///
/// The catalog half is the whole chat list, not the model `--model` names: a provider registered with
/// one model would list one model, and the reference resolves against the list like every other.
fn provider_models(id: &str, entry: Option<&JsonValue>) -> Vec<Model> {
    if let Some(entry) = entry
        && entry
            .get("models")
            .and_then(|models| models.as_array())
            .is_some_and(|models| !models.is_empty())
    {
        return match crate::core::provider_composer::apply_models_json(id, &[], Some(entry)) {
            Ok(models) => models
                .into_iter()
                .filter_map(|model| match model {
                    AnyModel::Chat(model) => Some(model),
                    _ => None,
                })
                .collect(),
            Err(_) => Vec::new(),
        };
    }
    dpi_ai::providers_all::get_builtin_models(id)
}

/// The environment variables a provider's credential can come from.
///
/// The built-in providers carry their own lists (`providers_all`); this answers for a `models.json`
/// provider, which the original configures with an explicit key rather than an environment variable.
fn provider_env_vars(id: &str) -> Vec<String> {
    dpi_ai::providers_all::provider_spec(id)
        .map(|spec| {
            spec.env_vars
                .iter()
                .map(|name| (*name).to_owned())
                .collect()
        })
        .unwrap_or_default()
}

/// The stream functions of one api. An unknown api is skipped rather than sent to the wrong wire.
fn streams_for_api(
    api: &str,
    parts: &Arc<dpi_ai::provider_bridges::RequestParts>,
    adapter: &Arc<dpi_ai::openai_completions_provider::AdapterContext>,
) -> Option<Arc<ProviderStreams>> {
    Some(match api {
        "openai-completions" => {
            dpi_ai::openai_completions_provider::openai_completions_streams(Arc::clone(adapter))
        }
        "anthropic" => dpi_ai::provider_bridges::anthropic_streams(Arc::clone(parts)),
        "openai-responses" => dpi_ai::provider_bridges::openai_responses_streams(Arc::clone(parts)),
        "mistral" => dpi_ai::provider_bridges::mistral_streams(Arc::clone(parts)),
        "google-generative-ai" => {
            dpi_ai::provider_bridges::google_generative_ai_streams(Arc::clone(parts))
        }
        "google-vertex" => dpi_ai::provider_bridges::google_vertex_streams(Arc::clone(parts)),
        _ => return None,
    })
}

/// A `dpi-agent` transport over the ported facade: transcript in, provider stream out.
fn provider_stream(
    runtime: Arc<ModelRuntime>,
    credentials: Arc<dyn CredentialStore>,
) -> Arc<dyn StreamFn> {
    let deps = FacadeDeps {
        provider: Arc::new(move |id: &str| {
            runtime.get_provider(id).map(|provider| {
                Arc::new(FacadeProvider {
                    id: provider.id.clone(),
                    auth: provider.auth.clone(),
                    dispatch: Arc::clone(&provider)
                        as Arc<dyn dpi_ai::models_facade::ProviderDispatch>,
                })
            })
        }),
        credentials,
        auth_context: Arc::new(ProcessAuthContext),
        identity: None,
    };
    dpi_agent::stream_fn(move |model, transcript, options| {
        // `stream_fn` takes an `Fn`, so every captured value is cloned into the returned future;
        // nothing borrows the caller's model past this call.
        let deps = deps.clone();
        let model = model.clone();
        let context = Context {
            messages: transcript.messages.clone(),
            ..Context::default()
        };
        let provider_options =
            serde_json::to_string(&options)
                .ok()
                .and_then(|text| match JsonValue::parse(&text) {
                    Ok(JsonValue::Object(object)) => Some(object),
                    _ => None,
                });
        let caller = CallerOptions {
            api_key: options.api_key.clone(),
            env: options.env.clone(),
            headers: options.headers.clone(),
            identity: options.identity.clone(),
            session_id: options.session_id.clone(),
            provider_options,
            ..CallerOptions::default()
        };
        async move {
            // The agent loop streams through the provider's *simple* member, which is what the original's
            // `streamSimple` does: it computes the output ceiling and the sampling defaults from the
            // model. Dispatching the full member here would drop `max_completion_tokens`, which a turn
            // carries.
            stream_simple(&model, &context, caller, &deps)
        }
    })
}

/// Service adapter: the session's resources and its extension runtime are bound separately.
///
/// `create_agent_session_services` reads a loader for two things this host already did - the loaded
/// extensions (which the [`ExtensionRuntimeBinding`] owns) and the queues it shares with the runner
/// (which an empty binding produces none of). An adapter that answered with the real loader would have
/// to be `Send`, and `DefaultResourceLoader` is not.
struct ServiceLoader;

impl ResourceLoader for ServiceLoader {
    fn extensions(&self) -> LoadExtensionsResult {
        LoadExtensionsResult::default()
    }

    fn runtime_queues(&self) -> &Arc<ExtensionRuntimeQueues> {
        static QUEUES: OnceLock<Arc<ExtensionRuntimeQueues>> = OnceLock::new();
        QUEUES.get_or_init(|| Arc::new(ExtensionRuntimeQueues::default()))
    }

    fn reload(&self) -> Result<(), String> {
        Ok(())
    }
}

/// `SessionManager`'s constructors, as the runtime's replacement path takes them.
struct CliSessionFactory;

impl SessionFactory for CliSessionFactory {
    fn open(
        &self,
        path: &str,
        session_dir: Option<&str>,
        cwd_override: Option<&str>,
    ) -> Result<Arc<dyn SessionTargets>, String> {
        Ok(Arc::new(CliTargets::new(SessionManager::open(
            path,
            session_dir,
            cwd_override,
            Arc::new(SystemSessionClock),
            host_path_platform(),
        ))))
    }

    fn create(
        &self,
        cwd: &str,
        session_dir: &str,
        parent_session: Option<&str>,
    ) -> Result<Arc<dyn SessionTargets>, String> {
        Ok(Arc::new(CliTargets::new(SessionManager::create(
            cwd,
            Some(session_dir),
            NewSessionOptions {
                parent_session: parent_session.map(str::to_owned),
                ..NewSessionOptions::default()
            },
            Arc::new(SystemSessionClock),
            host_path_platform(),
            &crate::config::get_agent_dir(&crate::config::PackageInfo::defaults()),
        ))))
    }

    fn in_memory(&self, cwd: &str, parent_session: Option<&str>) -> Arc<dyn SessionTargets> {
        Arc::new(CliTargets::new(SessionManager::in_memory(
            cwd,
            NewSessionOptions {
                parent_session: parent_session.map(str::to_owned),
                ..NewSessionOptions::default()
            },
            None,
            Arc::new(SystemSessionClock),
            host_path_platform(),
        )))
    }
}

/// The extension runner's two questions, answered without a UI.
///
/// `session_shutdown` is dispatched by `AgentSessionRuntime::teardown_current`, and the two
/// cancellable events are asked of the session's extension runtime; this seam carries only what no
/// extension owns, so every answer here is the permissive one.
struct CliTeardown;

impl SessionTeardown for CliTeardown {
    fn before_switch(&self, _reason: StartReason, _target_session_file: Option<&str>) -> bool {
        false
    }

    fn before_fork(
        &self,
        _entry_id: &str,
        _position: crate::core::agent_session_runtime::ForkPosition,
    ) -> bool {
        false
    }

    fn shutdown(&self, _reason: StartReason, _target_session_file: Option<&str>) {}
}

/// The ported system-prompt builder, bound to this host's cwd and tools.
///
/// The resources come from the session's `ResourceSnapshot`, which already carries the discovered
/// prompt, skills and context files; holding `CliResources` here as well would be a second copy of
/// the same state with no reader.
struct CliPrompt {
    cwd: String,
    snippets: Vec<(String, String)>,
}

impl CliPrompt {
    fn new(cwd: String, snippets: Vec<(String, String)>) -> Self {
        Self { cwd, snippets }
    }

    fn options(
        &self,
        state: &PromptOptionsState,
        resources: &ResourceSnapshot,
    ) -> BuildSystemPromptOptions {
        // The live registry's snippets first, then the set this builder was created with: a tool an
        // extension registers while the session runs (`wait` in an installed extension) is not in the
        // startup list, and its `promptSnippet` is what the `<tools>` block prints. Reading only the
        // startup list listed `read`/`bash`/`edit`/`write` and dropped every later tool.
        let mut snippets = dpi_ai_core::json::OrderedMap::new();
        for (name, snippet) in &self.snippets {
            snippets.insert(name.clone(), snippet.clone());
        }
        for (name, snippet) in &state.tool_snippets {
            snippets.insert(name.clone(), snippet.clone());
        }
        // The Guidelines block is the active tools' own bullets, in declaration order; dropping them
        // here is what left the stored prompt with only the two closing rules.
        let mut guidelines = dpi_ai_core::json::OrderedMap::new();
        for (name, rules) in &state.tool_guidelines {
            guidelines.insert(name.clone(), rules.clone());
        }
        // Session state holds rendered sections; the builder expects their inner text. The MCP
        // section is rendered from the live host below instead of the stored copy, because a server
        // connects after the first prompt is built and its tools must be named once it does.
        let mut sections = dpi_ai_core::json::OrderedMap::new();
        for (name, text) in &state.sections {
            if name == "preamble" || name == crate::extensions::mcp::index::MCP_SERVERS_SECTION {
                continue;
            }
            let opening = format!("<{name}>\n");
            let closing = format!("\n</{name}>");
            let content = text
                .strip_prefix(&opening)
                .and_then(|text| text.strip_suffix(&closing))
                .unwrap_or(text);
            sections.insert(name.clone(), content.to_owned());
        }
        if let Some(section) = crate::extensions::mcp::index::prompt_servers_section() {
            sections.insert(
                crate::extensions::mcp::index::MCP_SERVERS_SECTION.to_owned(),
                section,
            );
        }
        BuildSystemPromptOptions {
            custom_prompt: state.custom_prompt.clone(),
            force_system_prompt: state.force_system_prompt.clone(),
            selected_tools: Some(state.selected_tools.clone()),
            hidden_tools: state.hidden_tools.clone(),
            tool_snippets: snippets,
            tool_guidelines: guidelines,
            append_system_prompt: if resources.append_system_prompt.is_empty() {
                state.append_system_prompt.clone()
            } else {
                resources.append_system_prompt.clone()
            },
            prompt_guidelines: Vec::new(),
            sections,
            cwd: self.cwd.clone(),
            context_files: resources.context_files.clone(),
            skills: resources
                .skills
                .iter()
                .map(|skill| crate::core::system_prompt::PromptSkill {
                    name: skill.name.clone(),
                    description: skill.description.clone(),
                    file_path: skill.file_path.clone(),
                    disable_model_invocation: false,
                })
                .collect(),
        }
    }
}

impl SystemPromptBuilder for CliPrompt {
    fn sections(
        &self,
        options: &PromptOptionsState,
        resources: &ResourceSnapshot,
    ) -> Vec<(String, String)> {
        let input = self.options(options, resources);
        build_system_prompt_sections(&input, &crate::config::get_package_dir(""))
            .map(|sections| {
                sections
                    .iter_in_property_order()
                    .map(|(name, text)| (name.to_owned(), text.clone()))
                    .collect()
            })
            .unwrap_or_default()
    }

    fn render(&self, options: &PromptOptionsState, resources: &ResourceSnapshot) -> String {
        let input = self.options(options, resources);
        build_system_prompt(&input, &crate::config::get_package_dir(""))
            .unwrap_or_else(|_| "You are a coding assistant.".to_owned())
    }
}
/// Whether a resource load executes the extensions or only discovers their paths.
///
/// The runtime binds its own `ExtensionRuntimeBinding` over the discovered paths and evaluates them
/// there; a second evaluation here would run every extension twice. The metadata path has no binding,
/// so it loads them - which is also how the help page gets the flags they registered.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ExtensionDiscovery {
    /// Only the paths.
    Deferred,
    /// Paths and the loaded extensions, which carries their flags.
    Loaded,
}

/// The resources one cwd's session runs with, as plain data.
///
/// `DefaultResourceLoader` owns a `SettingsManager` and is therefore not `Send`, so this keeps what the
/// session reads and re-discovers through a fresh loader on `reload()` - the same arrangement as the
/// interactive host's `AppResources`.
pub struct CliResources {
    config: ResourceConfig,
    data: std::sync::RwLock<ResourceData>,
    reload_error: Mutex<Option<String>>,
}

/// What a re-discovery is configured with: the cwd, the trust decision and the CLI's flags.
#[derive(Clone)]
struct ResourceConfig {
    cwd: String,
    agent_dir: String,
    trusted: bool,
    args: Args,
    discovery: ExtensionDiscovery,
}

/// Everything one discovery produced.
#[derive(Default)]
struct ResourceData {
    system_prompt: Option<String>,
    append_system_prompt: Vec<String>,
    skills: Vec<Skill>,
    context_files: Vec<ContextFile>,
    prompt_templates: Vec<PromptTemplate>,
    extension_paths: Vec<String>,
    flags: Vec<crate::core::extensions::types::ExtensionFlag>,
    diagnostics: Vec<crate::core::agent_session_services::AgentSessionRuntimeDiagnostic>,
}

impl CliResources {
    /// Discovers the resources for `cwd`.
    ///
    /// # Errors
    ///
    /// The loader's message when discovery fails outright; a skill, prompt or theme that cannot be
    /// parsed is a diagnostic instead, because one broken file must not stop startup.
    pub fn load(
        cwd: &str,
        agent_dir: &str,
        trusted: bool,
        args: &Args,
        discovery: ExtensionDiscovery,
    ) -> Result<Arc<Self>, String> {
        let config = ResourceConfig {
            cwd: cwd.to_owned(),
            agent_dir: agent_dir.to_owned(),
            trusted,
            args: args.clone(),
            discovery,
        };
        let data = discover(&config)?;
        Ok(Arc::new(Self {
            config,
            data: std::sync::RwLock::new(data),
            reload_error: Mutex::new(None),
        }))
    }

    /// The extension paths the loader discovered, in load order.
    pub fn extension_paths(&self) -> Vec<String> {
        self.data
            .read()
            .expect("resource lock")
            .extension_paths
            .clone()
    }

    /// The flags the loaded extensions registered; empty when discovery was deferred.
    pub fn flags(&self) -> Vec<crate::core::extensions::types::ExtensionFlag> {
        self.data.read().expect("resource lock").flags.clone()
    }

    /// What discovery reported, ready for the startup diagnostics.
    pub fn diagnostics(
        &self,
    ) -> Vec<crate::core::agent_session_services::AgentSessionRuntimeDiagnostic> {
        self.data.read().expect("resource lock").diagnostics.clone()
    }

    /// Takes the error a `reload()` reported, if one did.
    pub fn take_reload_error(&self) -> Option<String> {
        self.reload_error
            .lock()
            .expect("resource error lock")
            .take()
    }
}

impl ResourceProvider for CliResources {
    fn system_prompt(&self) -> Option<String> {
        self.data
            .read()
            .expect("resource lock")
            .system_prompt
            .clone()
    }

    fn append_system_prompt(&self) -> Vec<String> {
        self.data
            .read()
            .expect("resource lock")
            .append_system_prompt
            .clone()
    }

    fn skills(&self) -> Vec<Skill> {
        self.data.read().expect("resource lock").skills.clone()
    }

    fn context_files(&self) -> Vec<ContextFile> {
        self.data
            .read()
            .expect("resource lock")
            .context_files
            .clone()
    }

    fn prompt_templates(&self) -> Vec<PromptTemplate> {
        self.data
            .read()
            .expect("resource lock")
            .prompt_templates
            .clone()
    }

    fn reload(&self) {
        let _ = self.take_reload_error();
        match discover(&self.config) {
            Ok(data) => *self.data.write().expect("resource lock") = data,
            Err(error) => *self.reload_error.lock().expect("resource error lock") = Some(error),
        }
    }
}

/// One discovery pass, run on its own thread.
///
/// `DefaultResourceLoader::reload` is async and the loader is not `Send`, and the session's
/// `ResourceProvider::reload` is synchronous. Running the pass on a fresh thread with its own runtime
/// gives both: the loader never crosses a thread boundary, and a caller inside a Tokio runtime does not
/// nest one.
fn discover(config: &ResourceConfig) -> Result<ResourceData, String> {
    std::thread::scope(|scope| {
        scope
            .spawn(|| {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|error| error.to_string())?;
                runtime.block_on(discover_async(config))
            })
            .join()
            .map_err(|_| "the resource loader panicked".to_owned())?
    })
}

/// The async half of [`discover`]: build the ported loader and copy out what the session reads.
async fn discover_async(config: &ResourceConfig) -> Result<ResourceData, String> {
    let args = &config.args;
    let mut options = ResourceLoaderOptions::new(&config.cwd, &config.agent_dir);
    options.settings_manager = Some(settings_manager(
        &config.cwd,
        &config.agent_dir,
        config.trusted,
    ));
    options.additional_extension_paths = args.extensions.clone().unwrap_or_default();
    options.additional_skill_paths = args.skills.clone().unwrap_or_default();
    options.additional_prompt_template_paths = args.prompt_templates.clone().unwrap_or_default();
    options.additional_theme_paths = args.themes.clone().unwrap_or_default();
    options.no_skills = args.no_skills.unwrap_or(false);
    options.no_prompt_templates = args.no_prompt_templates.unwrap_or(false);
    options.no_themes = args.no_themes.unwrap_or(false);
    options.no_context_files = args.no_context_files.unwrap_or(false);
    options.system_prompt = args.system_prompt.clone();
    options.append_system_prompt = args.append_system_prompt.clone();
    options.extension_mode = extension_mode(args);
    options.no_extensions = args.no_extensions.unwrap_or(false);
    let mut loader = DefaultResourceLoader::new(options);
    if config.discovery == ExtensionDiscovery::Deferred {
        loader.defer_extension_loading();
    }
    if args.offline.unwrap_or(false) {
        loader.set_offline();
    }
    loader
        .reload(&ResourceLoaderReloadOptions::default())
        .await?;

    // Skill, prompt and theme diagnostics are not startup diagnostics. The original keeps them on the
    // resource's own listing (`getSkills().diagnostics`, `getThemes().diagnostics`) and shows them in
    // the `/skills` and `/theme` views; its loader's `diagnostics` list, which is what main.ts writes to
    // stderr at startup, never sees them. Merging them here made `dpi --help` warn about four skills whose
    // frontmatter the same YAML parser rejects upstream and about a package theme the original does not
    // validate at startup - text the original does not print.
    let mut diagnostics = Vec::new();
    let extensions = loader.extensions();
    for warning in &extensions.warnings {
        diagnostics.push(
            crate::core::agent_session_services::DiagnosticLevel::Warning.diagnostic(format!(
                "Extension package \"{}\": {}",
                warning.path, warning.warning
            )),
        );
    }
    let flags = extensions
        .extensions
        .iter()
        .flat_map(|extension| extension.flags.iter().cloned())
        .collect();
    Ok(ResourceData {
        system_prompt: loader.system_prompt().map(str::to_owned),
        append_system_prompt: loader.append_system_prompt().to_vec(),
        skills: loader
            .skills()
            .iter()
            .map(|skill| Skill {
                name: skill.name.clone(),
                description: skill.description.clone(),
                file_path: skill.file_path.clone(),
                base_dir: skill.base_dir.clone(),
                source_info: Some(skill.source_info.clone()),
            })
            .collect(),
        context_files: loader
            .agents_files()
            .iter()
            .map(|file| ContextFile {
                path: file.path.clone(),
                content: file.content.clone(),
            })
            .collect(),
        prompt_templates: loader
            .prompts()
            .iter()
            .map(|prompt| PromptTemplate {
                name: prompt.name.clone(),
                description: prompt.description.clone(),
                content: prompt.content.clone(),
                source_info: Some(prompt.source_info.clone()),
            })
            .collect(),
        extension_paths: loader.extension_paths().to_vec(),
        flags,
        diagnostics,
    })
}

/// The settings a session reads, as plain data with the files as the source of truth.
///
/// `SettingsManager` is not `Send` (its storage is a `Box<dyn SettingsStorage>` with no bound), and the
/// session's `SettingsStore` is. The snapshot holds the three documents; every read is a lookup in the
/// merged one, and every write re-reads the file it changed so two views cannot drift.
struct CliSettings {
    cwd: PathBuf,
    agent_dir: PathBuf,
    trusted: bool,
    docs: Mutex<SettingsDocs>,
    /// The same object as the `SettingsStore` view; set once after the `Arc` exists.
    view: OnceLock<Arc<dyn SettingsStore>>,
}

#[derive(Clone)]
struct SettingsDocs {
    merged: serde_json::Value,
}

impl CliSettings {
    fn shared(cwd: &Path, agent_dir: &Path, trusted: bool) -> Arc<Self> {
        let settings = Arc::new(Self {
            cwd: cwd.to_owned(),
            agent_dir: agent_dir.to_owned(),
            trusted,
            docs: Mutex::new(Self::load_docs(cwd, agent_dir, trusted)),
            view: OnceLock::new(),
        });
        let _ = settings
            .view
            .set(Arc::clone(&settings) as Arc<dyn SettingsStore>);
        settings
    }

    fn load_docs(cwd: &Path, agent_dir: &Path, trusted: bool) -> SettingsDocs {
        let manager = settings_manager(
            cwd.to_string_lossy().as_ref(),
            agent_dir.to_string_lossy().as_ref(),
            trusted,
        );
        SettingsDocs {
            merged: manager.settings().clone(),
        }
    }

    fn value_at(&self, path: &str) -> Option<serde_json::Value> {
        let docs = self.docs.lock().expect("settings lock");
        lookup(&docs.merged, path).cloned()
    }

    /// The merged settings document, as `SettingsManager::settings` returns it.
    ///
    /// The extension API's `dpi.getSettings()` hands a tool the whole document, which `SettingsStore`'s
    /// typed getters cannot answer.
    fn document(&self) -> crate::settings_manager::Settings {
        self.docs.lock().expect("settings lock").merged.clone()
    }

    fn string_at(&self, path: &str) -> Option<String> {
        self.value_at(path)
            .and_then(|value| value.as_str().map(str::to_owned))
    }

    fn bool_at(&self, path: &str, fallback: bool) -> bool {
        self.value_at(path)
            .and_then(|value| value.as_bool())
            .unwrap_or(fallback)
    }

    fn number_at(&self, path: &str, fallback: f64) -> f64 {
        self.value_at(path)
            .and_then(|value| value.as_f64())
            .unwrap_or(fallback)
    }

    /// Writes global fields and re-reads the documents, exactly as `SettingsManager.flush` does to a
    /// file the next process would see.
    fn save_global(&self, values: &[(&str, serde_json::Value)]) -> bool {
        let mut manager = settings_manager(
            self.cwd.to_string_lossy().as_ref(),
            self.agent_dir.to_string_lossy().as_ref(),
            self.trusted,
        );
        for (key, value) in values {
            manager.set_global(key, value.clone());
        }
        match manager.flush(SettingsScope::Global) {
            Ok(()) => {
                *self.docs.lock().expect("settings lock") =
                    Self::load_docs(&self.cwd, &self.agent_dir, self.trusted);
                true
            }
            Err(_) => false,
        }
    }
}

/// One dotted path in a settings document, as `SettingsManager::value_at` reads it.
fn lookup<'a>(document: &'a serde_json::Value, path: &str) -> Option<&'a serde_json::Value> {
    let mut current = document;
    for segment in path.split('.') {
        current = current.get(segment)?;
    }
    Some(current)
}

fn model_level(name: &str) -> Option<ModelThinkingLevel> {
    crate::cli::args::parse_thinking_level(name)
}

fn queue_mode(name: Option<&str>) -> dpi_agent::QueueMode {
    match name {
        Some("all") | Some("allAtOnce") => dpi_agent::QueueMode::All,
        _ => dpi_agent::QueueMode::OneAtATime,
    }
}

fn queue_mode_name(mode: dpi_agent::QueueMode) -> &'static str {
    match mode {
        dpi_agent::QueueMode::All => "all",
        dpi_agent::QueueMode::OneAtATime => "one-at-a-time",
    }
}

impl SettingsStore for CliSettings {
    fn cache_warming_mode(&self) -> crate::core::cache_warmer::CacheWarmingMode {
        crate::core::cache_warmer::CacheWarmingMode::from_setting(
            self.string_at("cacheWarming").as_deref(),
        )
    }

    fn is_project_trusted(&self) -> bool {
        self.trusted
    }

    fn image_auto_resize(&self) -> bool {
        self.bool_at("images.autoResize", false)
    }

    fn shell_command_prefix(&self) -> String {
        self.string_at("shellCommandPrefix").unwrap_or_default()
    }

    fn shell_path(&self) -> Option<String> {
        self.string_at("shellPath")
    }

    fn compaction_settings(&self, _model: Option<&Model>) -> CompactionSettings {
        CompactionSettings {
            enabled: self.bool_at("compaction.enabled", true),
            reserve_tokens: self.number_at("compaction.reserveTokens", 16_384.0),
            keep_recent_tokens: self.number_at("compaction.keepRecentTokens", 20_000.0),
        }
    }

    fn branch_summary_settings(&self) -> crate::core::agent_session::seams::BranchSummarySettings {
        crate::core::agent_session::seams::BranchSummarySettings {
            reserve_tokens: self.number_at("branchSummary.reserveTokens", 16_384.0),
            skip_prompt: self.bool_at("branchSummary.skipPrompt", false),
        }
    }

    fn retry_settings(&self) -> crate::core::agent_session::seams::RetrySettings {
        crate::core::agent_session::seams::RetrySettings {
            enabled: self.bool_at("retry.enabled", false),
            max_retries: self.number_at("retry.maxRetries", 0.0) as u32,
            base_delay_ms: self.number_at("retry.baseDelayMs", 1000.0),
            max_agent_delay_ms: self.number_at(
                "retry.maxAgentDelayMs",
                crate::settings_defaults::DEFAULT_MAX_AGENT_RETRY_DELAY_MS as f64,
            ),
        }
    }

    fn compaction_enabled(&self) -> bool {
        self.bool_at("compaction.enabled", true)
    }

    fn set_compaction_enabled(&self, enabled: bool) -> bool {
        self.save_global(&[("compaction.enabled", serde_json::json!(enabled))])
    }

    fn retry_enabled(&self) -> bool {
        self.bool_at("retry.enabled", false)
    }

    fn set_retry_enabled(&self, enabled: bool) -> bool {
        self.save_global(&[("retry.enabled", serde_json::json!(enabled))])
    }

    fn steering_mode(&self) -> dpi_agent::QueueMode {
        queue_mode(self.string_at("steeringMode").as_deref())
    }

    fn set_steering_mode(&self, mode: dpi_agent::QueueMode) -> bool {
        self.save_global(&[("steeringMode", serde_json::json!(queue_mode_name(mode)))])
    }

    fn follow_up_mode(&self) -> dpi_agent::QueueMode {
        queue_mode(self.string_at("followUpMode").as_deref())
    }

    fn set_follow_up_mode(&self, mode: dpi_agent::QueueMode) -> bool {
        self.save_global(&[("followUpMode", serde_json::json!(queue_mode_name(mode)))])
    }

    fn model_thinking_level(&self, provider: &str, model_id: &str) -> Option<ModelThinkingLevel> {
        let levels = self.value_at("modelThinkingLevels")?;
        let level = levels.get(format!("{provider}/{model_id}"))?.as_str()?;
        model_level(level)
    }

    fn default_thinking_level(&self) -> Option<ModelThinkingLevel> {
        self.string_at("defaultThinkingLevel")
            .and_then(|level| model_level(&level))
    }

    fn set_default_thinking_level(&self, level: ModelThinkingLevel) -> bool {
        self.save_global(&[(
            "defaultThinkingLevel",
            serde_json::json!(crate::cli::args::thinking_level_name(level)),
        )])
    }

    fn set_default_model_and_provider(&self, provider: &str, model_id: &str) -> bool {
        self.save_global(&[
            ("defaultProvider", serde_json::json!(provider)),
            ("defaultModel", serde_json::json!(model_id)),
        ])
    }

    fn enabled_models(&self) -> Option<Vec<String>> {
        self.value_at("enabledModels")
            .and_then(|value| serde_json::from_value(value).ok())
    }

    fn set_enabled_models(&self, patterns: Vec<String>) -> bool {
        self.save_global(&[("enabledModels", serde_json::json!(patterns))])
    }

    fn default_tools(&self) -> Option<Vec<String>> {
        self.value_at("defaultTools")
            .and_then(|value| serde_json::from_value(value).ok())
    }

    fn theme(&self) -> Option<String> {
        self.string_at("theme")
    }

    fn set_theme(&self, theme_name: &str) -> bool {
        self.save_global(&[("theme", serde_json::json!(theme_name))])
    }

    fn reload(&self) -> Result<(), String> {
        *self.docs.lock().expect("settings lock") =
            Self::load_docs(&self.cwd, &self.agent_dir, self.trusted);
        Ok(())
    }
}

impl SessionSettings for CliSettings {
    fn settings(&self) -> &Arc<dyn SettingsStore> {
        self.view
            .get()
            .expect("the settings view is set by `CliSettings::shared`")
    }

    fn default_provider(&self) -> Option<String> {
        self.string_at("defaultProvider")
    }

    fn default_model(&self) -> Option<String> {
        self.string_at("defaultModel")
    }

    fn default_thinking_level(&self) -> Option<ModelThinkingLevel> {
        SettingsStore::default_thinking_level(self)
    }

    fn model_thinking_level(&self, provider: &str, model_id: &str) -> Option<ModelThinkingLevel> {
        SettingsStore::model_thinking_level(self, provider, model_id)
    }

    fn all_model_thinking_levels(&self) -> Vec<(String, ModelThinkingLevel)> {
        self.value_at("modelThinkingLevels")
            .and_then(|value| value.as_object().cloned())
            .map(|levels| {
                levels
                    .iter()
                    .filter_map(|(key, value)| {
                        let level = model_level(value.as_str()?)?;
                        Some((key.clone(), level))
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    fn default_tools(&self) -> Option<Vec<String>> {
        SettingsStore::default_tools(self)
    }

    fn block_images(&self) -> bool {
        self.bool_at("blockImages", false)
    }
}
/// The file-backed transcript store as the session's seam.
struct CliSessionStore(SessionManager);

impl SessionStore for CliSessionStore {
    fn session_id(&self) -> String {
        self.0.session_id()
    }

    fn session_file(&self) -> Option<String> {
        self.0.session_file()
    }

    fn session_name(&self) -> Option<String> {
        self.0.get_session_name()
    }

    fn cwd(&self) -> String {
        self.0.cwd()
    }

    fn branch(&self) -> Vec<SessionEntry> {
        seam_entries(self.0.branch(None))
    }

    fn branch_entries(&self) -> Vec<crate::session_manager::SessionEntry> {
        self.0.branch(None)
    }

    fn entries(&self) -> Vec<SessionEntry> {
        seam_entries(self.0.entries())
    }

    fn entry(&self, id: &str) -> Option<SessionEntry> {
        self.0.entry(id).and_then(seam_entry)
    }

    fn parent_of(&self, id: &str) -> Option<String> {
        self.0
            .entry(id)
            .and_then(|entry| entry.parent_id().map(str::to_owned))
    }

    fn leaf_id(&self) -> Option<String> {
        self.0.leaf_id()
    }

    fn projection(&self) -> SessionProjection {
        let projection = self.0.build_session_projection();
        SessionProjection {
            messages: projection.messages,
            entries: projection
                .entries
                .into_iter()
                .map(|entry| crate::core::agent_session::seams::ProjectedEntry {
                    source_entry_id: entry.source_entry.id().to_owned(),
                    messages: entry.messages,
                })
                .collect(),
        }
    }

    fn append_message(&self, message: dpi_agent::AgentMessage) -> String {
        self.0.append_agent_message(&message)
    }
    fn append_usage(
        &self,
        kind: &str,
        provider: &str,
        model: &str,
        usage: &dpi_ai_core::Usage,
        note: Option<&str>,
    ) -> crate::core::cache_warmer::WarmUsageEntry {
        crate::core::cache_warmer::WarmUsageEntry::from_entry(
            &self.0.append_usage(kind, provider, model, usage, note),
        )
    }

    fn append_custom_message(
        &self,
        custom_type: &str,
        content: crate::messages::MessageContent,
        display: bool,
        details: Option<JsonValue>,
    ) -> String {
        self.0
            .append_custom_message_entry(custom_type, content, display, details)
    }

    fn append_custom_entry(&self, custom_type: &str, data: Option<JsonValue>) -> String {
        self.0.append_custom_entry(custom_type, data)
    }

    fn append_context_edit(&self, target_id: &str, replacement: Option<JsonValue>) -> String {
        self.0
            .append_context_edit(target_id, replacement)
            .unwrap_or_default()
    }

    fn append_compaction(
        &self,
        summary: &str,
        first_kept_entry_id: &str,
        tokens_before: f64,
        details: Option<JsonValue>,
        from_extension: bool,
        usage: Option<Usage>,
    ) -> String {
        self.0.append_compaction(
            summary,
            Some(first_kept_entry_id),
            tokens_before,
            details,
            Some(from_extension),
            usage.as_ref(),
        )
    }

    fn append_model_change(&self, provider: &str, model_id: &str) -> String {
        self.0.append_model_change(provider, model_id)
    }

    fn append_thinking_level_change(&self, level: ModelThinkingLevel) -> String {
        self.0
            .append_thinking_level_change(dpi_ai::models::thinking_level_name(level))
    }

    fn append_session_info(&self, name: &str) -> String {
        self.0.append_session_info(name)
    }

    fn append_label_change(&self, entry_id: &str, label: &str) -> String {
        self.0
            .append_label_change(entry_id, Some(label))
            .unwrap_or_default()
    }

    fn branch_with_summary(
        &self,
        new_leaf: Option<&str>,
        summary: &str,
        details: Option<JsonValue>,
        from_extension: bool,
        usage: Option<Usage>,
    ) -> String {
        self.0
            .branch_with_summary(
                new_leaf,
                summary,
                details,
                Some(from_extension),
                usage.as_ref(),
            )
            .unwrap_or_default()
    }

    fn branch_to(&self, entry_id: &str) {
        let _ = self.0.branch_to(entry_id);
    }

    fn reset_leaf(&self) {
        self.0.reset_leaf();
    }

    fn fork_for_preview(&self) -> Option<Box<dyn SessionStore>> {
        // Boundary previews need an in-memory copy of the branch; the interactive host answers the
        // same way, and the session treats an unavailable preview as "cannot continue".
        None
    }
}

/// The file entry's view for the session, keeping the id and the payloads it reads.
fn seam_entries(entries: Vec<crate::session_manager::SessionEntry>) -> Vec<SessionEntry> {
    entries.into_iter().filter_map(seam_entry).collect()
}

fn seam_entry(entry: crate::session_manager::SessionEntry) -> Option<SessionEntry> {
    use crate::session_manager::SessionEntry as File;
    match entry {
        File::Message { id, message, .. } => serde_json::from_str(&message.to_json_text())
            .ok()
            .map(|message| SessionEntry::Message { id, message }),
        File::ThinkingLevelChange {
            id, thinking_level, ..
        } => session_level(&thinking_level)
            .map(|level| SessionEntry::ThinkingLevelChange { id, level }),
        File::ModelChange {
            id,
            provider,
            model_id,
            ..
        } => Some(SessionEntry::ModelChange {
            id,
            provider,
            model_id,
        }),
        File::Compaction {
            id,
            summary,
            tokens_before,
            timestamp,
            usage,
            ..
        } => Some(SessionEntry::Compaction {
            id,
            timestamp_ms: crate::session_manager::store::timestamp_ms_from_iso(&timestamp)
                .unwrap_or(0.0),
            summary,
            tokens_before: tokens_before as i64,
            usage: usage.and_then(|value| serde_json::from_str(&value.to_json_text()).ok()),
        }),
        File::BranchSummary {
            id,
            summary,
            usage,
            timestamp,
            ..
        } => Some(SessionEntry::BranchSummary {
            id,
            summary,
            timestamp_ms: crate::session_manager::store::timestamp_ms_from_iso(&timestamp)
                .unwrap_or(0.0),
            usage: usage.and_then(|value| serde_json::from_str(&value.to_json_text()).ok()),
        }),
        File::Usage {
            id,
            provider,
            model,
            usage,
            ..
        } => serde_json::from_str(&usage.to_json_text())
            .ok()
            .map(|usage| SessionEntry::Usage {
                id,
                provider,
                model,
                usage,
            }),
        File::ContextEdit {
            id,
            target_id,
            replacement,
            ..
        } => Some(SessionEntry::ContextEdit {
            id,
            target_id,
            replacement,
        }),
        other => Some(SessionEntry::Other {
            id: other.id().to_owned(),
            kind: other.kind().to_owned(),
        }),
    }
}

/// A recorded level's spelling, as the seam's enum.
fn session_level(name: &str) -> Option<ModelThinkingLevel> {
    crate::cli::args::parse_thinking_level(name)
}

/// The session manager as the SDK's target and cwd view.
///
/// The manager itself moves into the store; the four answers this view needs are read once, which is
/// what the interactive host's equivalent does too (a session's directory and id never change after
/// construction).
struct CliTargets {
    store: Arc<dyn SessionStore>,
    cwd: String,
    session_dir: String,
    persisted: bool,
    session_file: Option<String>,
}

impl CliTargets {
    fn new(manager: SessionManager) -> Self {
        let cwd = manager.cwd();
        let session_dir = manager.session_dir();
        let persisted = manager.is_persisted();
        let session_file = manager.session_file();
        let store: Arc<dyn SessionStore> = Arc::new(CliSessionStore(manager));
        Self {
            store,
            cwd,
            session_dir,
            persisted,
            session_file,
        }
    }
}

impl SessionCwdSource for CliTargets {
    fn cwd(&self) -> &str {
        &self.cwd
    }

    fn session_file(&self) -> Option<&str> {
        self.session_file.as_deref()
    }
}

impl SessionTargets for CliTargets {
    fn store(&self) -> &Arc<dyn SessionStore> {
        &self.store
    }

    fn session_dir(&self) -> String {
        self.session_dir.clone()
    }

    fn is_persisted(&self) -> bool {
        self.persisted
    }
}

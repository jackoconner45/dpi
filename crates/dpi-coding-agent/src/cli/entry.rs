// The process entry point: argument handling, the subcommands, and the mode dispatch.
//
// Ported from `main.ts`. The shape is its shape: subcommands first (because `pi auth` and `pi install`
// are not sessions), then the parse, then the mode decision, then the runtime, then the mode. Two
// rules are why the order cannot be rearranged:
//
//   * **A subcommand never needs a session.** `dpi config` opens a selector, `dpi list` prints settings;
//     building a runtime first would create a transcript file for a command that does not talk to a
//     model.
//   * **The mode is decided before the runtime.** An interactive run delegates to the interactive
//     host (`modes/interactive/tui_renderer.rs`), which builds its own session; print, JSON and RPC
//     runs go through [`crate::cli::session_builder::build_runtime`]. Deciding late would mean building
//     a runtime the chosen mode then discards.
//
// ## Deviations from `main.ts`, each stated where it occurs
//
//   * **`process.exit` is a returned exit code**, `process.env` writes are [`startup_environment`]
//     (the binary applies them), and `process.env` reads go through `std::env`.
//   * **Interactive mode is delegated as a whole** to the ported interactive host, so its own startup
//     steps (first-time setup, theme choice, the session picker, the trust prompt) run there. Anything
//     this file does before that delegation is therefore shared by every mode.
//   * **`dpi auth login` runs through the line terminal** (`cli/auth_login.rs::run_auth_login`,
//     driven by `cli/auth_terminal.rs`); the other three auth commands are wired the same way.
//   * **`dpi mcp` runs before the parse**, like the other subcommands: `cli/mcp_command.rs` owns the
//     terminal and exits, so the settings and session steps below never run for it.

use std::io::IsTerminal;

use dpi_ai::auth::CredentialStore;

use crate::cli::args::{
    Args, ArgsConfig, ArgsDiagnosticKind, ListModels, Mode, parse_args, print_help,
};
pub use crate::cli::auth_check::AuthCheckStatus;
use crate::cli::auth_check::{
    check_provider_auth, create_auth_check_model_runtime, get_provider_credential,
};
use crate::cli::auth_command::{
    AuthCommandError, AuthCommandKind, get_auth_command_name, get_auth_command_usage,
    is_auth_command_help, parse_auth_command, print_auth_command_help, validate_auth_command_args,
};
use crate::cli::file_processor::{ProcessFileOptions, process_file_arguments};
use crate::cli::initial_message::build_initial_message;
use crate::cli::list_models::list_models;
use crate::core::agent_session_services::{AgentSessionRuntimeDiagnostic, DiagnosticLevel};
use crate::core::auth_storage::{AuthStorage, ReadOnlyAuthStorage};
use crate::core::model_runtime::{ModelRuntime, ModelRuntimeOptions};
// The mode a run takes. Re-exported because it is this module's answer to "which mode", and a caller
// comparing the result should not have to know which module declares the type.
pub use crate::core::project_trust::AppMode;
use crate::core::settings_diagnostics::deduplicate_diagnostics;
use crate::modes::diagnostics_stderr::{
    ColorSupport, RuntimeDiagnostic, RuntimeDiagnosticKind, format_diagnostic,
    write_diagnostics_to_stderr,
};
use crate::modes::print_mode::{PrintMode, PrintModeOptions};
use crate::package_manager_cli::{
    ModelCatalogRefresh, PackageCommandContext, ProviderRefreshFailure, handle_package_command,
};
use crate::timings::{TimingLabel, Timings};
use crate::utils::paths::PathPlatform;

/// The hint printed when an extension fails to load.
const EXTENSION_LOAD_FAILURE_HINT: &str = "Hint: Start without extensions using \"dpi -ne\".";

/// Runs the CLI and returns the process exit code.
///
/// A current-thread Tokio runtime is enough: the entry point awaits sequentially (a subcommand, then a
/// runtime, then one mode), and every long-lived loop inside a mode owns its own threads.
pub fn main(args: Vec<String>) -> i32 {
    // Before anything reads the agent directory: a first start copies the Pi profile, and the notice
    // goes out before the interface takes the screen.
    let migrated = crate::migration::migrate_from_pi();
    if let Some(report) = &migrated {
        use std::io::IsTerminal;
        if crate::migration::notice_applies(
            &args,
            std::io::stdin().is_terminal(),
            std::io::stdout().is_terminal(),
        ) {
            eprint!("{}", crate::migration::notice(report));
        }
    }
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("cannot start the agent runtime: {error}");
            return 1;
        }
    };
    runtime.block_on(run(args))
}

/// The environment a process needs before [`main`] runs: the offline flags and the agent markers.
///
/// Returned rather than written because `std::env::set_var` is unsafe from edition 2024, and the
/// binary is the one place that can say no other thread exists yet. `DPI_STARTUP_BENCHMARK` is read,
/// not written; it is documented in `main.ts` as an environment-only switch.
pub fn startup_environment(args: &[String]) -> Vec<(&'static str, &'static str)> {
    startup_environment_for(args, std::env::var("DPI_OFFLINE").ok().as_deref())
}

/// [`startup_environment`] with the offline variable passed in, so a test does not depend on the
/// environment it happens to run in.
fn startup_environment_for(
    args: &[String],
    offline_env: Option<&str>,
) -> Vec<(&'static str, &'static str)> {
    let mut environment: Vec<(&'static str, &'static str)> =
        crate::cli::setup::cli_environment().into_iter().collect();
    if offline_mode(args, offline_env) {
        environment.push(("DPI_OFFLINE", "1"));
        environment.push(("DPI_SKIP_VERSION_CHECK", "1"));
    }
    environment
}

/// `isTruthyEnvFlag`: `1`, `true` or `yes`, in any case.
#[must_use]
pub fn is_truthy_env_flag(value: Option<&str>) -> bool {
    match value {
        Some(value) => {
            value == "1" || value.eq_ignore_ascii_case("true") || value.eq_ignore_ascii_case("yes")
        }
        None => false,
    }
}

/// `--offline` on the command line, or `DPI_OFFLINE` already set.
#[must_use]
pub fn offline_mode(args: &[String], dpi_offline: Option<&str>) -> bool {
    args.iter().any(|arg| arg == "--offline") || is_truthy_env_flag(dpi_offline)
}

/// `resolveAppMode`: the mode the flags and the two streams decide.
///
/// The two booleans are parameters rather than `isatty` calls so this decision is testable; the caller
/// passes the real ones. A run whose stdin *or* stdout is not a terminal is a print run, because an
/// interactive renderer needs both.
#[must_use]
pub fn resolve_app_mode(parsed: &Args, stdin_is_tty: bool, stdout_is_tty: bool) -> AppMode {
    match parsed.mode {
        Some(Mode::Rpc) => AppMode::Rpc,
        Some(Mode::Json) => AppMode::Json,
        _ if parsed.print.unwrap_or(false) || !stdin_is_tty || !stdout_is_tty => AppMode::Print,
        _ => AppMode::Interactive,
    }
}

/// `toPrintOutputMode`: print mode's output flavour.
#[must_use]
pub fn to_print_output_mode(app_mode: AppMode) -> PrintMode {
    match app_mode {
        AppMode::Json => PrintMode::Json,
        _ => PrintMode::Text,
    }
}

/// `isPlainRuntimeMetadataCommand`: `--help` and `--list-models` print plain text on stdout.
///
/// They are the two commands that still create a runtime but are not machine-readable output, so
/// stdout must not be taken over for them.
#[must_use]
pub fn is_plain_runtime_metadata_command(parsed: &Args) -> bool {
    !parsed.print.unwrap_or(false)
        && parsed.mode.is_none()
        && (parsed.help == Some(true) || parsed.list_models.is_some())
}

/// Which subcommand a command line names, before any parsing that could fail.
///
/// `main.ts` decides this by trying each handler in turn; a tagged value makes the order explicit and
/// lets a test assert the routing without a filesystem.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Subcommand {
    /// `auth …`.
    Auth,
    /// `install`/`remove`/`uninstall`/`update`/`list`.
    Package,
    /// `config …`.
    Config,
    /// `mcp …`.
    Mcp,
    /// A session run.
    Session,
}

/// The subcommand `args` names.
#[must_use]
pub fn subcommand(args: &[String]) -> Subcommand {
    match args.first().map(String::as_str) {
        Some("auth") => Subcommand::Auth,
        Some("config") => Subcommand::Config,
        Some("mcp") => Subcommand::Mcp,
        Some("install" | "remove" | "uninstall" | "update" | "list") => Subcommand::Package,
        _ => Subcommand::Session,
    }
}

/// `validateForkFlags`: `--fork` cannot be combined with a session-selection flag.
///
/// `main.ts` exits 1 from here; the caller prints each message and does the same.
#[must_use]
pub fn validate_fork_flags(parsed: &Args) -> Vec<String> {
    if !parsed.fork.is_some() {
        return Vec::new();
    }
    let mut errors = Vec::new();
    if parsed.session.is_some() {
        errors.push("--session".to_owned());
    }
    if parsed.continue_session.unwrap_or(false) {
        errors.push("--continue".to_owned());
    }
    if parsed.resume.unwrap_or(false) {
        errors.push("--resume".to_owned());
    }
    if parsed.no_session.unwrap_or(false) {
        errors.push("--no-session".to_owned());
    }
    if errors.is_empty() {
        Vec::new()
    } else {
        vec![format!(
            "--fork cannot be combined with {}",
            errors.join(", ")
        )]
    }
}

/// `validateSessionIdFlags`: `--session-id` excludes the three selection flags and must be a valid id.
pub fn validate_session_id_flags(parsed: &Args) -> Result<(), String> {
    let Some(id) = &parsed.session_id else {
        return Ok(());
    };
    let mut conflicts = Vec::new();
    if parsed.session.is_some() {
        conflicts.push("--session");
    }
    if parsed.continue_session.unwrap_or(false) {
        conflicts.push("--continue");
    }
    if parsed.resume.unwrap_or(false) {
        conflicts.push("--resume");
    }
    if !conflicts.is_empty() {
        return Err(format!(
            "--session-id cannot be combined with {}",
            conflicts.join(", ")
        ));
    }
    crate::session_manager::assert_valid_session_id(id)
}

/// The whole run, as one future so the runtime can be current-thread.
async fn run(args: Vec<String>) -> i32 {
    let timings = Timings::from_environment();

    // 1. Auth is the one subcommand that runs before anything reads the working directory, because a
    //    login or a credential print works from any directory.
    if let Some(code) = run_auth_command(&args).await {
        return code;
    }

    let Ok(cwd) = std::env::current_dir() else {
        eprintln!(
            "Error: The current working directory no longer exists. Change to an existing directory and try again."
        );
        return 1;
    };
    let cwd = cwd.to_string_lossy().into_owned();
    let info = crate::config::PackageInfo::defaults();
    let agent_dir = crate::config::get_agent_dir(&info);

    // 2. Package commands: they own the settings files and exit, so nothing below applies.
    if subcommand(&args) == Subcommand::Package
        && let Some(code) = run_package_command(&args, &cwd, &agent_dir).await
    {
        return code;
    }

    // 3. `dpi config`: the selector owns the terminal until the user closes it.
    if let Some(code) = crate::cli::config_command::run(&args).await {
        return code;
    }

    // 4. `dpi mcp` manages the configured servers and exits.
    if args.first().map(String::as_str) == Some("mcp") {
        return crate::cli::mcp_command::run(&args[1..], &cwd, &agent_dir).await;
    }

    // 5. The parse.
    let mut parsed = parse_args(&args);
    if !parsed.diagnostics.is_empty() {
        let color = stderr_color();
        let mut failed = false;
        for diagnostic in &parsed.diagnostics {
            let kind = match diagnostic.kind {
                ArgsDiagnosticKind::Error => {
                    failed = true;
                    RuntimeDiagnosticKind::Error
                }
                ArgsDiagnosticKind::Warning => RuntimeDiagnosticKind::Warning,
            };
            eprintln!(
                "{}",
                format_diagnostic(
                    &RuntimeDiagnostic {
                        kind,
                        message: diagnostic.message.clone(),
                    },
                    color
                )
            );
        }
        if failed {
            return 1;
        }
    }
    timings.time("parseArgs", TimingLabel::Main, now_ms());

    if parsed.version == Some(true) {
        println!("{}", crate::config::MIRRORED_VERSION);
        return 0;
    }

    if let Some(input) = &parsed.export {
        let output = parsed.messages.first().cloned();
        let templates = crate::config::get_export_template_dir(&crate::config::get_crate_dir());
        let result = crate::core::export_html::index::ExportTemplates::from_dir(&templates)
            .map_err(|error| error.to_string())
            .and_then(|templates| {
                crate::core::export_html::index::export_from_file(
                    input,
                    &crate::core::export_html::index::ExportOptions {
                        output_path: output,
                        ..crate::core::export_html::index::ExportOptions::default()
                    },
                    &templates,
                    &info,
                )
                .map_err(|error| error.to_string())
            });
        return match result {
            Ok(path) => {
                println!("Exported to: {path}");
                0
            }
            Err(message) => {
                eprintln!("Error: {message}");
                1
            }
        };
    }

    // 6. The mode, then stdout: a non-interactive run diverts ordinary stdout writes so the
    //    machine-readable stream stays clean.
    let app_mode = resolve_app_mode(
        &parsed,
        std::io::stdin().is_terminal(),
        std::io::stdout().is_terminal(),
    );
    let takeover = if app_mode == AppMode::Interactive || is_plain_runtime_metadata_command(&parsed)
    {
        None
    } else {
        Some(crate::output_guard::take_over_stdout())
    };

    if parsed.mode == Some(Mode::Rpc) && !parsed.file_args.is_empty() {
        eprintln!("Error: @file arguments are not supported in RPC mode");
        return 1;
    }
    if let Some(message) = validate_fork_flags(&parsed).first() {
        eprintln!("Error: {message}");
        return 1;
    }
    if let Err(message) = validate_session_id_flags(&parsed) {
        eprintln!("Error: {message}");
        return 1;
    }

    // 7. Migrations and the startup settings diagnostics, before any session-bound settings exist.
    //    The report's other two members - the providers it migrated and the deprecation warnings - are
    //    interactive mode's, and the delegated interactive host gets no channel from here; the side
    //    effects (files moved) are the part every mode needs.
    let migration = crate::migrations::run_migrations(&info, &cwd);
    let _ = migration;
    timings.time("runMigrations", TimingLabel::Main, now_ms());
    let mut startup_settings =
        crate::cli::session_builder::startup_settings_manager(&cwd, &agent_dir);
    let startup_settings_diagnostics =
        crate::core::settings_diagnostics::collect_settings_diagnostics(&mut startup_settings);

    // 8. Interactive mode owns its own session builder.
    if app_mode == AppMode::Interactive {
        drop(takeover);
        // The interactive host applies `--use-theme` through its own settings manager and runs its own
        // startup selectors; handing it the arguments unchanged is what `main.ts`'s interactive branch
        // amounts to here.
        return crate::modes::interactive::tui_renderer::run_cli(args).await;
    }

    // 9. `--help` and `--list-models` read the metadata runtime and exit.
    if parsed.help == Some(true) || parsed.list_models.is_some() {
        let metadata = match crate::cli::session_builder::build_metadata_runtime(&parsed).await {
            Ok(metadata) => metadata,
            Err(message) => {
                eprintln!("{message}");
                return 1;
            }
        };
        write_diagnostics_to_stderr(
            &runtime_diagnostics(&dedupe(
                startup_settings_diagnostics
                    .iter()
                    .chain(metadata.diagnostics.iter())
                    .cloned()
                    .collect::<Vec<_>>(),
            )),
            stderr_color(),
            std::io::stderr(),
        )
        .ok();
        if parsed.help == Some(true) {
            if print_help(
                Some(&metadata.extension_flags),
                &ArgsConfig::for_package(&info),
                stdout_color(),
            )
            .is_err()
            {
                return 1;
            }
            return 0;
        }
        let pattern = match &parsed.list_models {
            Some(ListModels::Search(pattern)) => Some(pattern.as_str()),
            _ => None,
        };
        let docs = crate::config::get_docs_path(&crate::config::get_package_dir(""));
        list_models(metadata.model_runtime.as_ref(), pattern, &docs).await;
        return 0;
    }

    // 10. The runtime.
    let runtime = match crate::cli::session_builder::build_runtime(&parsed).await {
        Ok(runtime) => runtime,
        Err(message) if message == crate::cli::session_builder::SESSION_ABORTED => {
            // The user declined a fork or cancelled the picker: `main.ts` exits 0 silently.
            return 0;
        }
        Err(message) => {
            eprintln!("Error: {message}");
            return 1;
        }
    };
    timings.time("createAgentSessionRuntime", TimingLabel::Main, now_ms());

    let startup_diagnostics = dedupe(
        startup_settings_diagnostics
            .into_iter()
            .chain(runtime.take_unreported_diagnostics())
            .collect::<Vec<_>>(),
    );
    let has_runtime_errors = runtime
        .diagnostics()
        .iter()
        .any(|diagnostic| diagnostic.level == DiagnosticLevel::Error);
    let model = runtime.session().model();

    // 11. Stdin: a piped prompt is the first message. Interactive runs have already returned - a piped
    //     stdin makes the mode a print run in `resolve_app_mode` - and RPC keeps stdin for its protocol.
    let stdin_content = if app_mode == AppMode::Rpc {
        None
    } else {
        read_piped_stdin().await
    };
    timings.time("readPipedStdin", TimingLabel::Main, now_ms());

    let initial = prepare_initial_message(&mut parsed, stdin_content.as_deref());
    timings.time("prepareInitialMessage", TimingLabel::Main, now_ms());

    if has_runtime_errors {
        write_diagnostics_to_stderr(
            &runtime_diagnostics(&startup_diagnostics),
            stderr_color(),
            std::io::stderr(),
        )
        .ok();
    }
    if has_runtime_errors {
        if runtime
            .diagnostics()
            .iter()
            .any(|diagnostic| diagnostic.message.contains("Failed to load extension"))
        {
            eprintln!("{EXTENSION_LOAD_FAILURE_HINT}");
        }
        return 1;
    }

    if model.is_none() {
        eprintln!(
            "{}",
            crate::core::auth_guidance::format_no_models_available_message(
                &crate::config::get_docs_path(&crate::config::get_package_dir(""))
            )
        );
        return 1;
    }

    let startup_benchmark =
        is_truthy_env_flag(std::env::var("DPI_STARTUP_BENCHMARK").ok().as_deref());
    if startup_benchmark {
        eprintln!("Error: DPI_STARTUP_BENCHMARK only supports interactive mode");
        return 1;
    }

    // RPC refreshes its catalogs in the background after the handshake; print mode does not need it.
    if app_mode == AppMode::Rpc {
        let runtime_clone = std::sync::Arc::clone(&runtime);
        let model_runtime =
            runtime_clone.with_services(|services| std::sync::Arc::clone(&services.model_runtime));
        if model_runtime.model_network_enabled() {
            tokio::spawn(async move {
                let _ = model_runtime.refresh(None, Some(true)).await;
            });
        }
    }

    print_timings(&timings);
    let code = match app_mode {
        AppMode::Rpc => crate::modes::rpc::host::run(runtime).await,
        _ => {
            let options = PrintModeOptions {
                mode: to_print_output_mode(app_mode),
                messages: parsed.messages.clone(),
                initial_message: initial.initial_message,
                initial_images: initial.initial_images.unwrap_or_default(),
            };
            i32::from(crate::modes::print_host::run(runtime, options).await)
        }
    };
    // Print mode restores stdout itself on its own path; an RPC exit does not, so the route is put
    // back here too.
    crate::output_guard::restore_stdout();
    code
}
/// Milliseconds on a monotonic clock, for the timing spans.
fn now_ms() -> i64 {
    use std::sync::OnceLock;
    static EPOCH: OnceLock<std::time::Instant> = OnceLock::new();
    let epoch = EPOCH.get_or_init(std::time::Instant::now);
    i64::try_from(epoch.elapsed().as_millis()).unwrap_or(i64::MAX)
}

/// Whether stderr can carry colour, as `chalk` decides it.
fn stderr_color() -> ColorSupport {
    color_for(std::io::stderr().is_terminal())
}

/// Whether stdout can carry colour.
fn stdout_color() -> ColorSupport {
    color_for(std::io::stdout().is_terminal())
}

/// `chalk`'s rule, reduced to the two levels this crate renders.
fn color_for(is_terminal: bool) -> ColorSupport {
    if is_terminal && std::env::var_os("NO_COLOR").is_none() {
        ColorSupport::Ansi
    } else {
        ColorSupport::None
    }
}

/// The startup diagnostics as the stderr writer takes them.
fn runtime_diagnostics(diagnostics: &[AgentSessionRuntimeDiagnostic]) -> Vec<RuntimeDiagnostic> {
    diagnostics
        .iter()
        .map(|diagnostic| RuntimeDiagnostic {
            kind: match diagnostic.level {
                DiagnosticLevel::Info => RuntimeDiagnosticKind::Info,
                DiagnosticLevel::Warning => RuntimeDiagnosticKind::Warning,
                DiagnosticLevel::Error => RuntimeDiagnosticKind::Error,
            },
            message: diagnostic.message.clone(),
        })
        .collect()
}

/// `deduplicateDiagnostics`, borrowed from the settings module's rule and reused here.
fn dedupe(diagnostics: Vec<AgentSessionRuntimeDiagnostic>) -> Vec<AgentSessionRuntimeDiagnostic> {
    deduplicate_diagnostics(&diagnostics)
}

/// `printTimings`: the startup table, to stderr, when the environment asked for it.
fn print_timings(timings: &Timings) {
    if let Some(text) = timings.render() {
        eprintln!("{text}");
    }
}

/// `readPipedStdin`: everything piped in, when stdin is not a terminal.
///
/// A trailing newline is trimmed, as the original's `data.trim() || undefined` does, and an empty pipe
/// is `None` rather than an empty prompt.
async fn read_piped_stdin() -> Option<String> {
    use std::io::Read;
    if std::io::stdin().is_terminal() {
        return None;
    }
    let mut data = String::new();
    std::io::stdin().read_to_string(&mut data).ok()?;
    let trimmed = data.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

/// The first prompt and the images attached to it.
#[derive(Default)]
struct PreparedPrompt {
    initial_message: Option<String>,
    initial_images: Option<Vec<dpi_ai_core::ImageContent>>,
}

/// `prepareInitialMessage`: `@file` contents, then stdin, then the first positional message.
///
/// The images are left un-resized on purpose: the session resizes them once an extension hook has
/// chosen the request's model, which is why the file processor is told not to.
fn prepare_initial_message(parsed: &mut Args, stdin_content: Option<&str>) -> PreparedPrompt {
    if parsed.file_args.is_empty() {
        let built = build_initial_message(parsed, None, None, stdin_content);
        return PreparedPrompt {
            initial_message: built.initial_message,
            initial_images: built.initial_images,
        };
    }
    match process_file_arguments(
        &parsed.file_args,
        &std::env::current_dir()
            .map(|cwd| cwd.to_string_lossy().into_owned())
            .unwrap_or_default(),
        ProcessFileOptions {
            auto_resize_images: false,
            process_image: None,
        },
    ) {
        Ok(files) => {
            let built =
                build_initial_message(parsed, Some(&files.text), Some(files.images), stdin_content);
            PreparedPrompt {
                initial_message: built.initial_message,
                initial_images: built.initial_images,
            }
        }
        Err(message) => {
            eprintln!("{message}");
            PreparedPrompt::default()
        }
    }
}

/// `runAuthCommand`: `None` when `args` names no auth command, else the exit code.
///
/// The four shapes are the original's: help, `login`, `logout`, and the parsed commands (check and the
/// two credential prints). `login` is the one that is not wired; it needs a terminal that hides what a
/// user types.
async fn run_auth_command(args: &[String]) -> Option<i32> {
    if is_auth_command_help(args) {
        print_auth_command_help();
        return Some(0);
    }
    let agent_dir = crate::config::get_agent_dir(&crate::config::PackageInfo::defaults());
    let command_line: Vec<String> = args
        .iter()
        .filter(|arg| *arg != "--offline")
        .cloned()
        .collect();

    if args.first().map(String::as_str) == Some("auth")
        && args.get(1).map(String::as_str) == Some("login")
    {
        let terminal =
            crate::cli::stdin_login_terminal::process_login_terminal(std::sync::Arc::new(|| {}));
        let cwd = std::env::current_dir()
            .map(|path| path.to_string_lossy().into_owned())
            .unwrap_or_default();
        // Created up front rather than on first use: the value is the same one the original writes,
        // and the manager is not shareable across the login's threads.
        let mut device_settings =
            crate::cli::session_builder::startup_settings_manager(&cwd, &agent_dir);
        let device_id = device_settings.get_or_create_device_id();
        let get_device_id = std::sync::Arc::new(move || device_id.clone());
        let runtime = auth_model_runtime(&agent_dir);
        return Some(
            crate::cli::auth_login::run_auth_login(
                &command_line[2..],
                &crate::cli::auth_login::AuthLoginOptions {
                    model_runtime: &runtime,
                    terminal: std::sync::Arc::new(terminal),
                    agent_dir: &agent_dir,
                    cwd: &cwd,
                    get_device_id,
                },
            )
            .await,
        );
    }
    if args.first().map(String::as_str) == Some("auth")
        && args.get(1).map(String::as_str) == Some("logout")
    {
        let runtime = auth_model_runtime(&agent_dir);
        let terminal = StdioAuthOutput;
        return Some(
            crate::cli::auth_logout::run_auth_logout(&command_line[2..], &runtime, &terminal).await,
        );
    }

    let command = match parse_auth_command(args) {
        Ok(Some(command)) => command,
        Ok(None) => return None,
        Err(error) => {
            eprintln!("Error: {}", error.message);
            return Some(1);
        }
    };
    let parsed = parse_args(&command.args);
    if let Some((option, _)) = parsed.unknown_flags.first() {
        eprintln!(
            "Error: Unknown option --{option} for \"{}\".",
            get_auth_command_name(command.kind)
        );
        eprintln!(
            "Use \"{} --help\" or \"{}\".",
            crate::config::DEFAULT_APP_NAME,
            get_auth_command_usage(command.kind)
        );
        return Some(1);
    }
    if !parsed.diagnostics.is_empty() {
        for diagnostic in &parsed.diagnostics {
            eprintln!("Error: {}", diagnostic.message);
        }
        return Some(if command.kind == AuthCommandKind::Check {
            2
        } else {
            1
        });
    }

    let runtime = auth_model_runtime(&agent_dir);
    if command.kind != AuthCommandKind::Check {
        return Some(
            match resolve_credential(&parsed, &runtime, &command).await {
                Ok(credential) => {
                    println!("{credential}");
                    0
                }
                Err(message) => {
                    eprintln!("Error: {message}");
                    1
                }
            },
        );
    }
    Some(run_auth_check(&parsed, &command, &agent_dir).await)
}

/// The `auth check` half, which reports status and optionally the credential behind it.
async fn run_auth_check(
    parsed: &Args,
    command: &crate::cli::auth_command::AuthCommand,
    agent_dir: &str,
) -> i32 {
    if let Err(error) = validate_auth_command_args(parsed, command.kind) {
        eprintln!("Error: {}", error.message);
        return 2;
    }
    let auth_path = format!("{agent_dir}/auth.json");
    let credentials: std::sync::Arc<dyn CredentialStore> = if command.no_refresh {
        std::sync::Arc::new(ReadOnlyAuthStorage::new(&auth_path))
    } else {
        std::sync::Arc::new(AuthStorage::create(Some(&auth_path)))
    };
    let runtime = create_auth_check_model_runtime(
        std::sync::Arc::clone(&credentials),
        agent_dir,
        crate::cli::session_builder::providers_for_auth(parsed, agent_dir),
    );
    let result = match check_provider_auth(parsed, &runtime, !command.no_refresh).await {
        Ok(result) => result,
        Err(error) => {
            eprintln!("Error: {}", error.message);
            return 2;
        }
    };
    let mut credential = None;
    if command.credentials && result.status == AuthCheckStatus::Ready {
        credential = get_provider_credential(
            &result.provider,
            &runtime,
            credentials.as_ref(),
            !command.no_refresh,
        )
        .await;
    }
    if command.json {
        let mut value = serde_json::to_value(&result).unwrap_or(serde_json::Value::Null);
        if let (Some(credential), serde_json::Value::Object(object)) = (credential, &mut value) {
            object.insert(
                "credentials".to_owned(),
                serde_json::Value::String(credential),
            );
        }
        println!("{value}");
    } else if let Some(credential) = credential {
        println!("{credential}");
    } else {
        println!("{}", result.status.as_str());
    }
    match result.status {
        AuthCheckStatus::Ready => 0,
        AuthCheckStatus::NotReady => 1,
        AuthCheckStatus::Invalid => 2,
    }
}

/// `resolveCredentialForPrint`: the credential a `print-*` command prints.
async fn resolve_credential(
    parsed: &Args,
    runtime: &ModelRuntime,
    command: &crate::cli::auth_command::AuthCommand,
) -> Result<String, String> {
    crate::cli::credential_print::resolve_credential_for_print(
        parsed,
        runtime,
        command.kind,
        command.min_expiry_ms,
    )
    .await
    .map_err(|error: AuthCommandError| error.message)
}

/// The offline model runtime the auth commands use: no catalog network on creation.
fn auth_model_runtime(agent_dir: &str) -> ModelRuntime {
    // Every built-in provider, because `auth login` resolves the provider it was asked for and reads
    // its auth plan from that entry: an empty list makes every provider "unknown".
    let http: std::sync::Arc<dyn dpi_ai::http::HttpClient> =
        std::sync::Arc::new(dpi_ai::http::ReqwestClient::new());
    let transport = dpi_ai::providers_all::BuiltinTransport::new(http);
    let runtime = ModelRuntime::build(
        ModelRuntimeOptions {
            auth_path: Some(format!("{agent_dir}/auth.json")),
            models_path: Some(Some(format!("{agent_dir}/models.json"))),
            allow_model_network: false,
            refresh_on_create: false,
            ..ModelRuntimeOptions::default()
        },
        agent_dir,
        dpi_ai::providers_all::builtin_providers(&transport),
        std::sync::Arc::new(crate::core::provider_composer::ConfigComposer::new()),
    );
    // The port's `build` only loads the config; the original's constructor composes the table.
    runtime.rebuild_providers();
    runtime
}

/// The `AuthOutput` an auth command writes through: stdout and stderr, one line each.
struct StdioAuthOutput;

impl crate::cli::auth_terminal::AuthOutput for StdioAuthOutput {
    fn write(&self, line: &str) {
        println!("{line}");
    }

    fn error(&self, line: &str) {
        eprintln!("{line}");
    }
}

/// `--models` refreshes the catalogs that `dpi update --models` installs.
struct CatalogRefresh;

#[async_trait::async_trait]
impl ModelCatalogRefresh for CatalogRefresh {
    async fn refresh(&self, agent_dir: &str) -> Result<Vec<ProviderRefreshFailure>, String> {
        let runtime = ModelRuntime::build(
            ModelRuntimeOptions {
                auth_path: Some(format!("{agent_dir}/auth.json")),
                models_path: Some(Some(format!("{agent_dir}/models.json"))),
                allow_model_network: true,
                refresh_on_create: true,
                ..ModelRuntimeOptions::default()
            },
            agent_dir,
            Vec::new(),
            std::sync::Arc::new(crate::core::provider_composer::ConfigComposer::new()),
        );
        let result = runtime.refresh(None, Some(true)).await;
        Ok(result
            .errors
            .into_iter()
            .map(|(provider, message)| ProviderRefreshFailure { provider, message })
            .collect())
    }
}

/// `handlePackageCommand`: `None` when `args` names no package command, else the exit code.
///
/// The command's own lines go to the streams it wrote to, in order, and its exit code is returned
/// rather than set: `main.ts` calls `process.exit` for package commands so a bad extension cannot keep
/// a one-shot command alive, which a returned code gives the same way.
async fn run_package_command(args: &[String], cwd: &str, agent_dir: &str) -> Option<i32> {
    let info = crate::config::PackageInfo::defaults();
    let package_dir = crate::config::get_crate_dir();
    let trusted = crate::cli::session_builder::trusted_without_ui(args, cwd, agent_dir);
    // `getSelfUpdatePlan` is the only caller, so the request is made only for `dpi update`.
    let latest_release = if args.iter().any(|arg| arg == "update") {
        let client = dpi_ai::http::ReqwestClient::new();
        crate::utils::version_check::get_latest_dpi_release(
            &client,
            crate::config::MIRRORED_VERSION,
            crate::utils::version_check::LatestReleaseOptions {
                timeout_ms: None,
                retry: true,
            },
        )
        .await
    } else {
        None
    };
    let context = PackageCommandContext {
        cwd: cwd.to_owned(),
        agent_dir: agent_dir.to_owned(),
        home_dir: std::env::var("HOME").ok(),
        platform: PathPlatform::Posix,
        version: crate::config::MIRRORED_VERSION.to_owned(),
        install_runtime: crate::config::InstallRuntime::native(package_dir.clone(), "dpi"),
        project_trusted: trusted,
        latest_release,
        refresh_model_catalogs: &CatalogRefresh,
        columns: terminal_columns(),
        entrypoint: std::env::args().next(),
        entry_package_dir: Some(package_dir),
    };
    let outcome = handle_package_command(args, &context).await;
    if !outcome.handled {
        return None;
    }
    for line in &outcome.stdout {
        println!("{line}");
    }
    for line in &outcome.stderr {
        eprintln!("{line}");
    }
    let _ = info;
    Some(outcome.exit_code.unwrap_or(0))
}

/// `process.stdout.columns ?? 80`, which a non-terminal reports as `None`.
fn terminal_columns() -> Option<usize> {
    std::env::var("COLUMNS")
        .ok()
        .and_then(|columns| columns.parse().ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_owned()).collect()
    }

    fn parsed(values: &[&str]) -> Args {
        parse_args(&names(values))
    }

    #[test]
    fn a_flag_decides_the_mode_before_the_streams_do() {
        // `--mode rpc` wins even on a terminal, and `--mode json` is a print run that emits JSON.
        assert_eq!(
            resolve_app_mode(&parsed(&["--mode", "rpc"]), true, true),
            AppMode::Rpc
        );
        assert_eq!(
            resolve_app_mode(&parsed(&["--mode", "json"]), true, true),
            AppMode::Json
        );
        assert_eq!(
            resolve_app_mode(&parsed(&[]), true, true),
            AppMode::Interactive
        );
        // Either stream being a pipe is enough: an interactive renderer needs both.
        assert_eq!(resolve_app_mode(&parsed(&[]), false, true), AppMode::Print);
        assert_eq!(resolve_app_mode(&parsed(&[]), true, false), AppMode::Print);
        assert_eq!(
            resolve_app_mode(&parsed(&["-p"]), true, true),
            AppMode::Print
        );
    }

    #[test]
    fn print_output_is_json_only_in_json_mode() {
        assert_eq!(to_print_output_mode(AppMode::Json), PrintMode::Json);
        assert_eq!(to_print_output_mode(AppMode::Print), PrintMode::Text);
        assert_eq!(to_print_output_mode(AppMode::Rpc), PrintMode::Text);
    }

    #[test]
    fn the_metadata_commands_are_the_two_that_keep_stdout() {
        assert!(is_plain_runtime_metadata_command(&parsed(&["--help"])));
        assert!(is_plain_runtime_metadata_command(&parsed(&[
            "--list-models"
        ])));
        assert!(!is_plain_runtime_metadata_command(&parsed(&[
            "-p", "--help"
        ])));
        assert!(!is_plain_runtime_metadata_command(&parsed(&[
            "--mode", "json", "--help"
        ])));
    }

    #[test]
    fn subcommands_route_by_their_first_token() {
        assert_eq!(subcommand(&names(&["auth", "check"])), Subcommand::Auth);
        assert_eq!(subcommand(&names(&["config", "-l"])), Subcommand::Config);
        assert_eq!(subcommand(&names(&["mcp", "list"])), Subcommand::Mcp);
        for command in ["install", "remove", "uninstall", "update", "list"] {
            assert_eq!(subcommand(&names(&[command])), Subcommand::Package);
        }
        assert_eq!(subcommand(&names(&["-p", "hello"])), Subcommand::Session);
        assert_eq!(subcommand(&[]), Subcommand::Session);
    }

    #[test]
    fn the_offline_flags_are_the_truthy_spellings() {
        for value in ["1", "true", "TRUE", "yes", "Yes"] {
            assert!(is_truthy_env_flag(Some(value)), "{value}");
        }
        for value in ["0", "false", "no", "", "on"] {
            assert!(!is_truthy_env_flag(Some(value)), "{value}");
        }
        assert!(!is_truthy_env_flag(None));
        assert!(offline_mode(&names(&["--offline"]), None));
        assert!(offline_mode(&[], Some("1")));
        assert!(!offline_mode(&[], Some("0")));
    }

    #[test]
    fn the_startup_environment_carries_the_offline_flags_only_when_offline() {
        let online = startup_environment_for(&names(&["-p", "hi"]), None);
        assert!(!online.iter().any(|(name, _)| *name == "DPI_OFFLINE"));
        // The variable is what makes it offline, so an ambient `DPI_OFFLINE=1` is the next test's input,
        // not this one's.
        let offline = startup_environment_for(&names(&["-p", "hi"]), Some("1"));
        assert!(
            offline
                .iter()
                .any(|(name, value)| *name == "DPI_OFFLINE" && *value == "1")
        );
        assert!(
            offline
                .iter()
                .any(|(name, _)| *name == "DPI_SKIP_VERSION_CHECK")
        );
        // Both markers `setupCli` sets are always present.
        assert!(online.iter().any(|(name, _)| *name == "DPI_CODING_AGENT"));
        assert!(online.iter().any(|(name, _)| *name == "AI_AGENT"));
    }

    #[test]
    fn fork_and_session_id_conflicts_are_reported_with_the_flags_named() {
        let errors = validate_fork_flags(&parsed(&["--fork", "abc", "--session", "x", "--resume"]));
        assert_eq!(
            errors,
            vec!["--fork cannot be combined with --session, --resume".to_owned()]
        );
        assert!(validate_fork_flags(&parsed(&["--fork", "abc"])).is_empty());

        let error = validate_session_id_flags(&parsed(&["--session-id", "abc", "--continue"]))
            .expect_err("a conflict is an error");
        assert_eq!(error, "--session-id cannot be combined with --continue");
        assert!(validate_session_id_flags(&parsed(&["--session-id", "abc"])).is_ok());
        assert!(
            validate_session_id_flags(&parsed(&["--session-id", "not a valid id"]))
                .expect_err("an invalid id is an error")
                .contains("Session id must be non-empty")
        );
    }
}

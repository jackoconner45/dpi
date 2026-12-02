// `package-manager-cli.ts`: `pi install`, `pi remove` (and `uninstall`), `pi update` and `pi list`.
//
// The module is the decision layer over `core/package-manager.ts`: it parses the command line, decides
// what `dpi update` targets, renders what happened, and sets an exit code a shell can read. Almost all
// of it is pure - the option parser, the usage strings, the `list` table, the summary lines - which is
// why `tools/suites/coding_agent_package_manager.mjs` records it whole and the Rust test compares it
// line for line.
//
// ## Output is returned, not printed
//
// The original writes through `console.log`, `console.error`, `process.stdout.write` and
// `process.exitCode`. A library that owns no terminal returns the lines instead:
// [`PackageCommandOutcome`] carries the stdout lines, the stderr lines, and the exit code the original
// set, in the order it wrote them; the host prints them.
//
// ## Colour is dropped
//
// Every line goes through `chalk`, which disables itself when stdout is not a terminal. The recorded
// oracle runs with no terminal, so its lines are plain text and this port produces exactly those
// bytes. A host that wants colour applies its own, as the rest of the crate does
// (`modes/diagnostics_stderr.rs`).
//
// ## What is not ported, and why
//
//   * **The managed-install self-update.** `getActiveManagedInstallRoot` and `runManagedSelfUpdate`
//     verify a release by downloading its `package.json` and `package-lock.json` from
//     `pi.dev/api/installer/releases`, running `npm ci` in a staging directory and renaming that into
//     place, all under a `proper-lockfile` lock. This crate has no HTTP client and no lock file, so a
//     managed installation's update is not attempted rather than faked. The decision that routes to
//     that path - an explicit `DPI_MANAGED_INSTALL_ROOT` naming a directory that holds this package - is
//     not ported either, because it is what reaches it.
//   * **The project-trust question.** `createCommandSettingsManager` asks `cli/project-trust.ts`, which
//     is the interactive prompt and is excluded as TUI work. The answer arrives as
//     [`PackageCommandContext::project_trusted`]; `--approve`/`--no-approve` still override it for the
//     files this command writes.
//   * **`refreshModelCatalogs`' network half.** `dpi update --models` builds a `ModelRuntime` and
//     refreshes every provider's catalog with a 15-second budget. The runtime's built-in provider
//     catalogs are data a host supplies (`core/model_runtime.rs`), so the refresh is a
//     [`ModelCatalogRefresh`] and this module only renders its outcome.
//   * **The Windows pre-update quarantine.** `prepareWindowsNpmSelfUpdate` renames the native modules
//     of a running npm install aside so the update can replace them; it needs the running package
//     directory, which the callers of this module do not have.
//   * **`cleanupManagedInstall`** exists only for the managed layout, so it goes with it.

use std::path::Path;

use crate::child_process::{SpawnOptions, spawn_process, spawn_process_sync};
use crate::config::{
    DEFAULT_APP_NAME, DEFAULT_CONFIG_DIR_NAME, DEFAULT_PACKAGE_NAME, InstallChange, InstallMethod,
    InstallRuntime, SelfUpdateCommand, SelfUpdateCommandStep, SelfUpdatePackageTarget,
    detect_install_change, detect_install_method, get_configured_self_update_argv,
    get_self_update_command, get_self_update_unavailable_instruction,
    make_configured_self_update_command,
};
use crate::core::package_manager::{
    ConfiguredPackage, DefaultPackageManager, PackageAction, PackageCommandOutput,
    PackageManagerOptions, ProgressEvent, ProgressEventKind, is_offline_mode_enabled,
};
use crate::settings_manager::{FileSettingsStorage, NoLock, SettingsManager};
use crate::utils::paths::PathPlatform;
use crate::utils::version_check::LatestDpiRelease;

/// `PackageCommand`: which subcommand was asked for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PackageCommand {
    /// `install`.
    Install,
    /// `remove`, and its `uninstall` alias.
    Remove,
    /// `update`.
    Update,
    /// `list`.
    List,
}

impl PackageCommand {
    /// The spelling the usage line and the error messages quote.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            PackageCommand::Install => "install",
            PackageCommand::Remove => "remove",
            PackageCommand::Update => "update",
            PackageCommand::List => "list",
        }
    }
}

/// `UpdateTarget`: what `dpi update` updates.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UpdateTarget {
    /// Both dpi and the installed packages.
    All,
    /// dpi itself.
    SelfUpdate,
    /// The installed packages, or one of them.
    Extensions {
        /// The source `--extension` or a positional argument named.
        source: Option<String>,
    },
    /// The model catalogs.
    Models,
}

impl UpdateTarget {
    /// `updateTargetIncludesSelf`: whether this target updates this installation.
    #[must_use]
    pub fn includes_self(&self) -> bool {
        matches!(self, UpdateTarget::All | UpdateTarget::SelfUpdate)
    }

    /// `updateTargetIncludesExtensions`: whether this target updates installed packages.
    #[must_use]
    pub fn includes_extensions(&self) -> bool {
        matches!(self, UpdateTarget::All | UpdateTarget::Extensions { .. })
    }
}

/// Everything the option parser decided, `PackageCommandOptions`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PackageCommandOptions {
    /// The subcommand.
    pub command: PackageCommand,
    /// The positional source, when one was given.
    pub source: Option<String>,
    /// What `update` targets.
    pub update_target: Option<UpdateTarget>,
    /// Whether `update` fell through to dpi only and must say that extensions were skipped.
    pub show_extensions_skipped_note: bool,
    /// `-l`/`--local`.
    pub local: bool,
    /// `--force`.
    pub force: bool,
    /// `--approve`/`--no-approve`, when one was given.
    pub project_trust_override: Option<bool>,
    /// `-h`/`--help`.
    pub help: bool,
    /// The first option this command does not accept.
    pub invalid_option: Option<String>,
    /// The first positional argument past the one the command takes.
    pub invalid_argument: Option<String>,
    /// The option whose value was missing.
    pub missing_option_value: Option<String>,
    /// The first pair of options that cannot be combined.
    pub conflicting_options: Option<String>,
}

/// The usage line of one subcommand, `getPackageCommandUsage`.
#[must_use]
pub fn package_command_usage(command: PackageCommand) -> String {
    match command {
        PackageCommand::Install => {
            format!("{DEFAULT_APP_NAME} install <source> [-l] [--approve|--no-approve]")
        }
        PackageCommand::Remove => {
            format!("{DEFAULT_APP_NAME} remove <source> [-l] [--approve|--no-approve]")
        }
        PackageCommand::Update => format!(
            "{DEFAULT_APP_NAME} update [source|self|dpi] [--self|--extensions|--models|--all] [--extension <source>] [--approve|--no-approve] [--force]"
        ),
        PackageCommand::List => format!("{DEFAULT_APP_NAME} list [--approve|--no-approve]"),
    }
}

/// The `config` command's usage line, `CONFIG_COMMAND_USAGE`.
#[must_use]
pub fn config_command_usage() -> String {
    format!("{DEFAULT_APP_NAME} config [-l] [--approve|--no-approve]")
}

/// `printConfigCommandHelp`: the body the `config` command's help prints.
#[must_use]
pub fn config_command_help() -> String {
    format!(
        "Usage:
  {}

Open the resource configuration TUI to enable or disable package resources.
Without -l, starts in global settings (~/{DEFAULT_CONFIG_DIR_NAME}/agent/settings.json).
Press Tab in the TUI to switch between global and project-local modes.

Options:
  -l, --local       Edit project overrides ({DEFAULT_CONFIG_DIR_NAME}/settings.json)
  -a, --approve     Trust project-local files for this command with -l
  -na, --no-approve Ignore project-local files for this command with -l
",
        config_command_usage()
    )
}

/// `printPackageCommandHelp`: the body one subcommand's help prints.
#[must_use]
pub fn package_command_help(command: PackageCommand) -> String {
    let usage = package_command_usage(command);
    match command {
        PackageCommand::Install => format!(
            "Usage:
  {usage}

Install a package and add it to settings.

Options:
  -l, --local       Install project-locally ({DEFAULT_CONFIG_DIR_NAME}/settings.json)
  -a, --approve     Trust project-local files for this command
  -na, --no-approve Ignore project-local files for this command

Examples:
  {name} install npm:@foo/bar
  {name} install git:github.com/user/repo
  {name} install git:git@github.com:user/repo
  {name} install https://github.com/user/repo
  {name} install ssh://git@github.com/user/repo
  {name} install ./local/path
",
            name = DEFAULT_APP_NAME
        ),
        PackageCommand::Remove => format!(
            "Usage:
  {usage}

Remove a package and its source from settings.
Alias: {name} uninstall <source> [-l]

Options:
  -l, --local       Remove from project settings ({DEFAULT_CONFIG_DIR_NAME}/settings.json)
  -a, --approve     Trust project-local files for this command
  -na, --no-approve Ignore project-local files for this command

Examples:
  {name} remove npm:@foo/bar
  {name} uninstall npm:@foo/bar
",
            name = DEFAULT_APP_NAME
        ),
        PackageCommand::Update => format!(
            "Usage:
  {usage}

Update dpi, installed packages, or model catalogs.

Options:
  --self                  Update dpi only (default when no target is given)
  --extensions            Update installed packages only
  --models                Refresh model catalogs only
  --all                   Update dpi and installed packages
  --extension <source>    Update one package only
  -a, --approve           Trust project-local files for this command
  -na, --no-approve       Ignore project-local files for this command
  --force                 Reinstall dpi even if the current version is latest

Short forms:
  {name} update                Update dpi only
  {name} update --all          Update dpi and all extensions
  {name} update --models       Refresh model catalogs only
  {name} update <source>       Update one package
  {name} update dpi             Update dpi only (self works as alias to dpi)
",
            name = DEFAULT_APP_NAME
        ),
        PackageCommand::List => format!(
            "Usage:
  {usage}

List installed packages from user and project settings.

Options:
  -a, --approve      Trust project-local files for this command
  -na, --no-approve  Ignore project-local files for this command
"
        ),
    }
}

/// `parsePackageCommand`: the option parser, `None` when this is not a package command at all.
///
/// The parser accepts options in any order and keeps the *first* problem of each kind, which decides
/// which message a user with two mistakes sees.
#[must_use]
pub fn parse_package_command(args: &[String]) -> Option<PackageCommandOptions> {
    let command = match args.first()?.as_str() {
        "uninstall" => PackageCommand::Remove,
        "install" => PackageCommand::Install,
        "remove" => PackageCommand::Remove,
        "update" => PackageCommand::Update,
        "list" => PackageCommand::List,
        _ => return None,
    };
    let rest = &args[1..];

    let mut local = false;
    let mut force = false;
    let mut project_trust_override: Option<bool> = None;
    let mut help = false;
    let mut invalid_option: Option<String> = None;
    let mut invalid_argument: Option<String> = None;
    let mut missing_option_value: Option<String> = None;
    let mut conflicting_options: Option<String> = None;
    let mut source: Option<String> = None;
    let mut self_flag = false;
    let mut extensions_flag = false;
    let mut models_flag = false;
    let mut all_flag = false;
    let mut extension_flag_source: Option<String> = None;

    let mut index = 0;
    while index < rest.len() {
        let argument = rest[index].clone();
        index += 1;

        if argument == "-h" || argument == "--help" {
            help = true;
            continue;
        }
        if argument == "-l" || argument == "--local" {
            if matches!(command, PackageCommand::Install | PackageCommand::Remove) {
                local = true;
            } else {
                invalid_option.get_or_insert(argument);
            }
            continue;
        }
        if argument == "--self" {
            if command == PackageCommand::Update {
                self_flag = true;
            } else {
                invalid_option.get_or_insert(argument);
            }
            continue;
        }
        if argument == "--extensions" {
            if command == PackageCommand::Update {
                extensions_flag = true;
            } else {
                invalid_option.get_or_insert(argument);
            }
            continue;
        }
        if argument == "--models" {
            if command == PackageCommand::Update {
                models_flag = true;
            } else {
                invalid_option.get_or_insert(argument);
            }
            continue;
        }
        if argument == "--all" {
            if command == PackageCommand::Update {
                all_flag = true;
            } else {
                invalid_option.get_or_insert(argument);
            }
            continue;
        }
        if argument == "--approve" || argument == "-a" {
            project_trust_override = Some(true);
            continue;
        }
        if argument == "--no-approve" || argument == "-na" {
            project_trust_override = Some(false);
            continue;
        }
        if argument == "--force" {
            if command == PackageCommand::Update {
                force = true;
            } else {
                invalid_option.get_or_insert(argument);
            }
            continue;
        }
        if argument == "--extension" {
            if command != PackageCommand::Update {
                invalid_option.get_or_insert(argument);
                continue;
            }
            match rest.get(index).cloned() {
                // `!value` covers an empty argument, which the original also refuses as a value.
                Some(value) if !value.is_empty() && !value.starts_with('-') => {
                    if extension_flag_source.is_some() {
                        conflicting_options.get_or_insert_with(|| {
                            "--extension can only be provided once".to_owned()
                        });
                    } else {
                        extension_flag_source = Some(value);
                    }
                    index += 1;
                }
                // A missing value and a value that looks like an option are the same mistake.
                _ => {
                    missing_option_value.get_or_insert(argument);
                }
            }
            continue;
        }
        if argument.starts_with('-') {
            invalid_option.get_or_insert(argument);
            continue;
        }
        if source.is_none() {
            source = Some(argument);
        } else {
            invalid_argument.get_or_insert(argument);
        }
    }

    let mut update_target: Option<UpdateTarget> = None;
    let mut show_extensions_skipped_note = false;
    if command == PackageCommand::Update {
        if all_flag
            && (self_flag || extensions_flag || models_flag || extension_flag_source.is_some())
        {
            conflicting_options.get_or_insert_with(|| {
                "--all cannot be combined with --self, --extensions, --models, or --extension"
                    .to_owned()
            });
        }
        if all_flag && source.is_some() {
            conflicting_options.get_or_insert_with(|| {
                "--all cannot be combined with a positional source".to_owned()
            });
        }

        if models_flag {
            if self_flag || extensions_flag || all_flag || extension_flag_source.is_some() {
                conflicting_options.get_or_insert_with(|| {
                    "--models cannot be combined with --self, --extensions, --all, or --extension"
                        .to_owned()
                });
            }
            if source.is_some() {
                conflicting_options.get_or_insert_with(|| {
                    "--models cannot be combined with a positional source".to_owned()
                });
            }
            update_target = Some(UpdateTarget::Models);
        } else if let Some(extension_source) = extension_flag_source.clone() {
            if self_flag || extensions_flag || all_flag {
                conflicting_options.get_or_insert_with(|| {
                    "--extension cannot be combined with --self, --extensions, or --all".to_owned()
                });
            }
            if source.is_some() {
                conflicting_options.get_or_insert_with(|| {
                    "--extension cannot be combined with a positional source".to_owned()
                });
            }
            update_target = Some(UpdateTarget::Extensions {
                source: Some(extension_source),
            });
        } else if let Some(positional) = source.clone() {
            let source_is_self = positional == "self" || positional == "dpi";
            if source_is_self {
                update_target = Some(if extensions_flag {
                    UpdateTarget::All
                } else {
                    UpdateTarget::SelfUpdate
                });
            } else {
                if extensions_flag || self_flag || all_flag {
                    conflicting_options.get_or_insert_with(|| {
                        "positional update targets cannot be combined with --self, --extensions, or --all"
                            .to_owned()
                    });
                }
                update_target = Some(UpdateTarget::Extensions {
                    source: Some(positional),
                });
            }
        } else if all_flag || (self_flag && extensions_flag) {
            // The original spells these as two branches; they assign the same target.
            update_target = Some(UpdateTarget::All);
        } else if self_flag {
            update_target = Some(UpdateTarget::SelfUpdate);
        } else if extensions_flag {
            update_target = Some(UpdateTarget::Extensions { source: None });
        } else {
            update_target = Some(UpdateTarget::SelfUpdate);
            show_extensions_skipped_note = true;
        }
    }

    Some(PackageCommandOptions {
        command,
        source,
        update_target,
        show_extensions_skipped_note,
        local,
        force,
        project_trust_override,
        help,
        invalid_option,
        invalid_argument,
        missing_option_value,
        conflicting_options,
    })
}

/// `reportSettingsErrors`: the settings load failures, as the warning lines the original writes.
///
/// `settings.drainErrors()` is a drain, so a failure is reported once: startup and a command both ask.
/// The original also prints the error's JavaScript stack under the line; a Rust error has none, so the
/// message stands alone.
#[must_use]
pub fn report_settings_errors(settings: &mut SettingsManager, context: &str) -> Vec<String> {
    settings
        .drain_errors()
        .into_iter()
        .map(|error| {
            format!(
                "Warning ({context}, {} settings): {}",
                error.scope.as_str(),
                error.error
            )
        })
        .collect()
}

/// `dpi list`'s body, line for line.
///
/// User entries come first because that is the order `listConfiguredPackages` produces, and the project
/// section is preceded by a blank line only when the user section printed.
#[must_use]
pub fn list_packages_output(configured: &[ConfiguredPackage]) -> Vec<String> {
    if configured.is_empty() {
        return vec!["No packages installed.".to_owned()];
    }
    let user_packages: Vec<&ConfiguredPackage> = configured
        .iter()
        .filter(|package| package.scope == crate::core::package_manager::InstalledScope::User)
        .collect();
    let project_packages: Vec<&ConfiguredPackage> = configured
        .iter()
        .filter(|package| package.scope == crate::core::package_manager::InstalledScope::Project)
        .collect();

    let display = |package: &ConfiguredPackage| -> Vec<String> {
        let mut lines = vec![if package.filtered {
            format!("  {} (filtered)", package.source)
        } else {
            format!("  {}", package.source)
        }];
        if let Some(installed_path) = &package.installed_path {
            lines.push(format!("    {installed_path}"));
        }
        lines
    };

    let mut lines: Vec<String> = Vec::new();
    if !user_packages.is_empty() {
        lines.push("User packages:".to_owned());
        for package in &user_packages {
            lines.extend(display(package));
        }
    }
    if !project_packages.is_empty() {
        if !user_packages.is_empty() {
            lines.push(String::new());
        }
        lines.push("Project packages:".to_owned());
        for package in &project_packages {
            lines.extend(display(package));
        }
    }
    lines
}

/// `refreshModelCatalogs`: the one action `dpi update --models` takes.
///
/// The original builds a `ModelRuntime` over the agent directory, refreshes every provider's catalog
/// with a 15-second budget, warns about providers whose login is stale, and fails with the rest. A Rust
/// host supplies the runtime's built-in provider catalogs (`core/model_runtime.rs`), so the refresh
/// arrives as this trait and the module renders its outcome.
#[async_trait::async_trait]
pub trait ModelCatalogRefresh: Send + Sync {
    /// Refreshes the catalogs, answering the providers that could not be refreshed.
    ///
    /// # Errors
    ///
    /// The message to report when the refresh as a whole failed.
    async fn refresh(&self, agent_dir: &str) -> Result<Vec<ProviderRefreshFailure>, String>;
}

/// One provider whose catalog could not be refreshed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProviderRefreshFailure {
    /// The provider.
    pub provider: String,
    /// Its failure message.
    pub message: String,
}

/// Where and how a package command runs.
pub struct PackageCommandContext<'a> {
    /// The working tree.
    pub cwd: String,
    /// The user's agent directory.
    pub agent_dir: String,
    /// The home directory `~` expands to; `None` reads `HOME`.
    pub home_dir: Option<String>,
    /// The path rules path comparison uses.
    pub platform: PathPlatform,
    /// The version this installation reports, `VERSION`.
    pub version: String,
    /// What install-method detection reads.
    pub install_runtime: InstallRuntime,
    /// Whether the project's own settings may be read and written.
    pub project_trusted: bool,
    /// The latest published release, when the host looked one up.
    ///
    /// `getLatestPiRelease` is an HTTPS call this crate has no client for; the plan below is the same
    /// function with the answer supplied.
    pub latest_release: Option<LatestDpiRelease>,
    /// The model catalog refresh `--models` runs.
    pub refresh_model_catalogs: &'a dyn ModelCatalogRefresh,
    /// The terminal width the update note renders for: `process.stdout.columns ?? 80`.
    pub columns: Option<usize>,
    /// `process.argv[1]`, named in the "cannot self-update" message.
    pub entrypoint: Option<String>,
    /// The entrypoint's package directory, for the self-update command's managed-install check.
    pub entry_package_dir: Option<String>,
}

/// What one package command did, in the terms the original's terminal writes imply.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PackageCommandOutcome {
    /// The original's return value: whether this was a package command at all.
    pub handled: bool,
    /// The exit code the original set, when it set one.
    pub exit_code: Option<i32>,
    /// The lines the original wrote to stdout, in order.
    pub stdout: Vec<String>,
    /// The lines the original wrote to stderr, in order.
    pub stderr: Vec<String>,
}

impl PackageCommandOutcome {
    /// The original's `return false`: not this module's command.
    #[must_use]
    fn unhandled() -> Self {
        Self::default()
    }

    /// A command that finished without an error.
    #[must_use]
    fn handled() -> Self {
        Self {
            handled: true,
            ..Self::default()
        }
    }

    /// A command that reported an error and set exit code 1.
    #[must_use]
    fn failed(stderr: Vec<String>) -> Self {
        Self {
            handled: true,
            exit_code: Some(1),
            stdout: Vec::new(),
            stderr,
        }
    }
}

/// `getSelfUpdatePlan`: whether `dpi update` should replace this installation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SelfUpdatePlan {
    /// The package to install.
    pub package_name: String,
    /// The spec to install, `name@version`.
    pub install_spec: String,
    /// The version to install.
    pub version: String,
    /// Whether an update should run at all.
    pub should_run: bool,
    /// A note to show beside the update.
    pub note: Option<String>,
}

/// `getSelfUpdatePlan`: the latest release against this installation, and what to do about it.
///
/// `force` reinstalls even when the version matches, and a release that names a different package is
/// always installed, because that is how the package was renamed.
///
/// # Errors
///
/// The original's message when no release is known. Its other message - `Could not determine latest
/// dpi version: <cause>` - wraps the fetch failure, which belongs to the transport this crate does not
/// have.
pub fn get_self_update_plan(
    version: &str,
    latest_release: Option<&LatestDpiRelease>,
    force: bool,
) -> Result<SelfUpdatePlan, String> {
    let Some(latest_release) = latest_release else {
        return Err(format!(
            "Could not determine latest {DEFAULT_APP_NAME} version."
        ));
    };
    let package_name = latest_release
        .package_name
        .clone()
        .unwrap_or_else(|| DEFAULT_PACKAGE_NAME.to_owned());
    let install_spec = format!("{package_name}@{}", latest_release.version);
    let should_run = force
        || package_name != DEFAULT_PACKAGE_NAME
        || crate::utils::version_check::is_newer_package_version(&latest_release.version, version);
    Ok(SelfUpdatePlan {
        package_name,
        install_spec,
        version: latest_release.version.clone(),
        should_run,
        note: latest_release.note.clone(),
    })
}

/// `printSelfUpdateNote`: the note rendered as markdown for a terminal `width`.
///
/// The original renders with `dpi-tui`'s `Markdown` and falls back to the raw note when that throws.
/// Colour is dropped here, so the theme is identity - which is the text a non-terminal got anyway.
#[must_use]
pub fn self_update_note_lines(note: &str, width: usize) -> Vec<String> {
    let trimmed = note.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    let mut lines: Vec<String> = vec![String::new(), "Update note".to_owned()];
    let markdown = dpi_tui::components::markdown::Markdown::new(
        trimmed,
        0,
        0,
        identity_markdown_theme(),
        None,
        dpi_tui::components::markdown::MarkdownOptions::default(),
    );
    let rendered = dpi_tui::component::Component::render(&markdown, width.max(20));
    lines.extend(rendered.into_iter().map(|line| line.trim_end().to_owned()));
    lines.push(String::new());
    lines
}

/// The theme [`self_update_note_lines`] renders through: every element's text unchanged.
fn identity_markdown_theme() -> dpi_tui::components::markdown::MarkdownTheme {
    let identity: dpi_tui::components::basic::Styler =
        std::rc::Rc::new(|text: &str| text.to_owned());
    dpi_tui::components::markdown::MarkdownTheme {
        heading: identity.clone(),
        link: identity.clone(),
        link_url: identity.clone(),
        code: identity.clone(),
        code_block: identity.clone(),
        code_block_border: identity.clone(),
        quote: identity.clone(),
        quote_border: identity.clone(),
        hr: identity.clone(),
        list_bullet: identity.clone(),
        bold: identity.clone(),
        italic: identity.clone(),
        strikethrough: identity.clone(),
        underline: identity,
        highlight_code: None,
        code_block_indent: None,
    }
}

/// `printSelfUpdateUnavailable`: what a user is told when this install cannot update itself.
#[must_use]
pub fn self_update_unavailable_lines(
    context: &PackageCommandContext<'_>,
    npm_command: Option<&[String]>,
    target: &SelfUpdatePackageTarget,
    entrypoint: Option<&str>,
) -> Vec<String> {
    let mut lines = vec![
        format!("error: {DEFAULT_APP_NAME} cannot self-update this installation."),
        get_self_update_unavailable_instruction(
            DEFAULT_PACKAGE_NAME,
            npm_command,
            target,
            &context.install_runtime,
            context.home_dir.as_deref(),
        ),
        format!(
            "To make `{DEFAULT_APP_NAME} update` run your own update command, set DPI_SELF_UPDATE_COMMAND or the selfUpdateCommand setting."
        ),
    ];
    if let Some(entrypoint) = entrypoint {
        lines.push(String::new());
        lines.push(format!(
            "Location of {DEFAULT_APP_NAME} executable: {entrypoint}"
        ));
    }
    lines
}

/// `printPnpmSelfUpdateMetadataHint`: the two lines a failed pnpm update adds.
#[must_use]
pub fn pnpm_self_update_metadata_hint() -> Vec<String> {
    vec![
        "If pnpm reports missing package versions, its cached registry metadata may be stale."
            .to_owned(),
        format!("Run `pnpm store prune` and retry `{DEFAULT_APP_NAME} update --self`."),
    ]
}

/// `printSelfUpdateFallback`: the command a user can run themselves.
#[must_use]
pub fn self_update_fallback(command: &SelfUpdateCommand) -> String {
    format!(
        "If this keeps failing, run this command yourself: {}",
        command.display
    )
}

/// `installerCommand`: the pi.dev installer for this platform.
#[must_use]
fn installer_command() -> &'static str {
    if cfg!(windows) {
        "powershell -c \"irm https://pi.dev/install.ps1 | iex\""
    } else {
        "curl -fsSL https://pi.dev/install.sh | sh"
    }
}

/// `dpi update`'s migration note for an npm installation, which does not pin its dependencies.
#[must_use]
pub fn npm_installer_migration_lines() -> Vec<String> {
    vec![
        String::new(),
        format!("This npm installation of {DEFAULT_APP_NAME} does not pin its dependencies."),
        "Run the installer to migrate to a managed installation that does:".to_owned(),
        String::new(),
        format!("  {}", installer_command()),
    ]
}

/// `runSelfUpdate`: run the command's steps, one at a time.
async fn run_self_update(command: &SelfUpdateCommand) -> Result<(), String> {
    let steps: Vec<SelfUpdateCommandStep> = command.steps.clone().unwrap_or_else(|| {
        vec![SelfUpdateCommandStep {
            command: command.command.clone(),
            args: command.args.clone(),
            display: command.display.clone(),
        }]
    });
    for step in steps {
        let mut child = spawn_process(&step.command, &step.args, &SpawnOptions::default())
            .map_err(|error| error.to_string())?;
        let status = child.wait().await.map_err(|error| error.to_string())?;
        match status.code() {
            Some(0) => {}
            Some(code) => return Err(format!("{} exited with code {code}", step.display)),
            None => return Err(format!("{} terminated by a signal", step.display)),
        }
    }
    Ok(())
}

/// `readVersionOnPath`: the version the `dpi` on PATH reports.
///
/// `DPI_PACKAGE_DIR` is dropped from the environment, because it points at this installation and would
/// make the new `dpi` report the old version.
fn read_version_on_path() -> Option<String> {
    let mut env: std::collections::BTreeMap<String, String> = std::env::vars().collect();
    env.remove("DPI_PACKAGE_DIR");
    let options = SpawnOptions {
        env: Some(env),
        ..SpawnOptions::default()
    };
    let output = spawn_process_sync(DEFAULT_APP_NAME, &["--version".to_owned()], &options).ok()?;
    if output.status != Some(0) {
        return None;
    }
    let version = output.stdout.trim().to_owned();
    (!version.is_empty()).then_some(version)
}

/// The self-update command this installation would run, if any.
#[must_use]
pub fn self_update_command_for(
    context: &PackageCommandContext<'_>,
    plan: &SelfUpdatePlan,
    npm_command: Option<&[String]>,
    entry_package_dir: Option<&str>,
) -> Option<SelfUpdateCommand> {
    let target = SelfUpdatePackageTarget::Package {
        package_name: plan.package_name.clone(),
        install_spec: plan.install_spec.clone(),
    };
    get_self_update_command(
        DEFAULT_PACKAGE_NAME,
        npm_command,
        &target,
        &context.install_runtime,
        context.home_dir.as_deref(),
        entry_package_dir,
    )
}

/// The progress events one command produced, in the order the original printed them.
///
/// The original's callback writes a `start` message and a `progress` warning straight to stdout and
/// collects a `result` message for the summary the command prints at the end, so the two are kept
/// apart here.
#[derive(Default)]
struct ProgressLog {
    lines: Vec<String>,
    updated: Vec<String>,
    warnings: usize,
}

impl ProgressLog {
    /// Records one event, as the CLI's `setProgressCallback` does.
    fn record(&mut self, event: &ProgressEvent) {
        match event.kind {
            ProgressEventKind::Result if event.action == PackageAction::Update => {
                if let Some(message) = &event.message {
                    self.updated.push(message.clone());
                }
            }
            ProgressEventKind::Start => {
                if let Some(message) = &event.message {
                    self.lines.push(message.clone());
                }
            }
            ProgressEventKind::Progress => {
                if let Some(message) = &event.message {
                    self.warnings += 1;
                    self.lines.push(message.clone());
                }
            }
            ProgressEventKind::Result | ProgressEventKind::Complete | ProgressEventKind::Error => {}
        }
    }
}

/// `handlePackageCommand`: run one package command.
///
/// The outcome carries the lines the original wrote to each stream, in order, plus the exit code it
/// set; the caller prints them.
pub async fn handle_package_command(
    args: &[String],
    context: &PackageCommandContext<'_>,
) -> PackageCommandOutcome {
    let Some(options) = parse_package_command(args) else {
        return PackageCommandOutcome::unhandled();
    };
    let command = options.command;

    if options.help {
        return PackageCommandOutcome {
            handled: true,
            stdout: vec![package_command_help(command)],
            ..PackageCommandOutcome::default()
        };
    }
    if let Some(invalid_option) = &options.invalid_option {
        return PackageCommandOutcome::failed(vec![
            format!(
                "Unknown option {invalid_option} for \"{}\".",
                command.as_str()
            ),
            format!(
                "Use \"{DEFAULT_APP_NAME} --help\" or \"{}\".",
                package_command_usage(command)
            ),
        ]);
    }
    if let Some(missing_option_value) = &options.missing_option_value {
        return PackageCommandOutcome::failed(vec![
            format!("Missing value for {missing_option_value}."),
            format!("Usage: {}", package_command_usage(command)),
        ]);
    }
    if let Some(invalid_argument) = &options.invalid_argument {
        return PackageCommandOutcome::failed(vec![
            format!("Unexpected argument {invalid_argument}."),
            format!("Usage: {}", package_command_usage(command)),
        ]);
    }
    if let Some(conflicting_options) = &options.conflicting_options {
        return PackageCommandOutcome::failed(vec![
            conflicting_options.clone(),
            format!("Usage: {}", package_command_usage(command)),
        ]);
    }
    let source = options.source.clone();
    if matches!(command, PackageCommand::Install | PackageCommand::Remove) && source.is_none() {
        return PackageCommandOutcome::failed(vec![
            format!("Missing {} source.", command.as_str()),
            format!("Usage: {}", package_command_usage(command)),
        ]);
    }

    if command == PackageCommand::Update && options.update_target == Some(UpdateTarget::Models) {
        return match context
            .refresh_model_catalogs
            .refresh(&context.agent_dir)
            .await
        {
            Ok(failures) if failures.is_empty() => {
                let mut outcome = PackageCommandOutcome::handled();
                outcome.stdout.push("Model catalogs refreshed".to_owned());
                outcome
            }
            Ok(failures) => PackageCommandOutcome::failed(vec![format!(
                "Error: Could not refresh model catalogs: {}",
                failures
                    .iter()
                    .map(|failure| format!("{}: {}", failure.provider, failure.message))
                    .collect::<Vec<String>>()
                    .join("; ")
            )]),
            Err(message) => PackageCommandOutcome::failed(vec![format!("Error: {message}")]),
        };
    }

    // The original creates the manager with trust off and then sets it, which reloads the project
    // document; the port constructs it with the decision already made, which reads the same document.
    let project_trusted = options
        .project_trust_override
        .unwrap_or(context.project_trusted);
    let mut settings = command_settings(context, project_trusted);
    let writes_project_package_config =
        matches!(command, PackageCommand::Install | PackageCommand::Remove) && options.local;
    if !settings.is_project_trusted() && writes_project_package_config {
        return PackageCommandOutcome::failed(vec![
            "Project is not trusted. Use --approve to modify local package config.".to_owned(),
        ]);
    }
    let settings_errors = report_settings_errors(&mut settings, "package command");

    let mut package_manager = DefaultPackageManager::new(PackageManagerOptions {
        command_output: PackageCommandOutput::Inherit,
        home_dir: context.home_dir.clone(),
        platform: context.platform,
        ..PackageManagerOptions::new(context.cwd.clone(), context.agent_dir.clone())
    });
    let log = std::sync::Arc::new(std::sync::Mutex::new(ProgressLog::default()));
    package_manager.set_progress_callback(Some(std::sync::Arc::new({
        let log = std::sync::Arc::clone(&log);
        move |event: &ProgressEvent| {
            if let Ok(mut log) = log.lock() {
                log.record(event);
            }
        }
    })));

    let mut outcome = PackageCommandOutcome::handled();
    outcome.stderr.extend(settings_errors);
    let mut command_stdout: Vec<String> = Vec::new();
    let mut command_error: Option<String> = None;
    let mut not_found = false;

    match command {
        PackageCommand::Install => {
            let source = source
                .clone()
                .expect("a source was required and checked above");
            match package_manager
                .install_and_persist(&mut settings, &source, options.local)
                .await
            {
                Ok(()) => command_stdout.push(format!("Installed {source}")),
                Err(message) => command_error = Some(message),
            }
        }
        PackageCommand::Remove => {
            let source = source
                .clone()
                .expect("a source was required and checked above");
            match package_manager
                .remove_and_persist(&mut settings, &source, options.local)
                .await
            {
                Ok(true) => command_stdout.push(format!("Removed {source}")),
                Ok(false) => not_found = true,
                Err(message) => command_error = Some(message),
            }
        }
        PackageCommand::List => command_stdout.extend(list_packages_output(
            &package_manager.list_configured_packages(&settings),
        )),
        PackageCommand::Update => {
            let target = options
                .update_target
                .clone()
                .unwrap_or(UpdateTarget::SelfUpdate);
            if options.show_extensions_skipped_note {
                command_stdout.push(format!(
                    "Extensions are skipped. Run {DEFAULT_APP_NAME} update --extensions to update extensions."
                ));
            }
            if target.includes_extensions() {
                let update_source = match &target {
                    UpdateTarget::Extensions { source } => source.clone(),
                    _ => None,
                };
                match package_manager
                    .update(&settings, update_source.as_deref())
                    .await
                {
                    Ok(()) => {}
                    Err(message) => command_error = Some(message),
                }
                let (updated, warnings) = log
                    .lock()
                    .map(|log| (log.updated.clone(), log.warnings))
                    .unwrap_or_default();
                command_stdout.extend(update_summary_lines(
                    update_source.as_deref(),
                    &updated,
                    warnings,
                ));
            }
            if target.includes_self() && command_error.is_none() {
                match update_self(context, &options, &settings).await {
                    Ok(lines) => command_stdout.extend(lines),
                    Err((failed_stdout, stderr)) => {
                        if let Ok(log) = log.lock() {
                            outcome.stdout.extend(log.lines.iter().cloned());
                        }
                        outcome.stdout.extend(command_stdout);
                        outcome.stdout.extend(failed_stdout);
                        outcome.stderr.extend(stderr);
                        outcome.exit_code = Some(1);
                        return outcome;
                    }
                }
            }
        }
    }

    // The progress callback writes as events happen, so its lines come before the command's own.
    if let Ok(log) = log.lock() {
        outcome.stdout.extend(log.lines.iter().cloned());
    }
    outcome.stdout.extend(command_stdout);
    if let Some(message) = command_error {
        outcome.stderr.push(format!("Error: {message}"));
        outcome.exit_code = Some(1);
        return outcome;
    }
    if not_found {
        let source = source.expect("a source was required and checked above");
        outcome
            .stderr
            .push(format!("No matching package found for {source}"));
        outcome.exit_code = Some(1);
    }
    outcome
}

/// `dpi update`'s summary of what the package half did.
///
/// "Already up to date" is claimed only when the update actually checked and nothing warned, which is
/// why the warning count is a parameter: npm can reinstall the old version from stale registry
/// metadata and still exit 0, and claiming the packages were current would then be wrong.
#[must_use]
fn update_summary_lines(
    update_source: Option<&str>,
    updated: &[String],
    warnings: usize,
) -> Vec<String> {
    if is_offline_mode_enabled() {
        return vec!["Skipped package updates (offline mode)".to_owned()];
    }
    if updated.is_empty() && warnings > 0 {
        return vec![match update_source {
            Some(source) => format!("{source} was not updated, see the warnings above"),
            None => "No packages were updated, see the warnings above".to_owned(),
        }];
    }
    if updated.is_empty() {
        return vec![match update_source {
            Some(source) => format!("{source} is already up to date"),
            None => "Packages are already up to date".to_owned(),
        }];
    }
    let count = updated.len();
    let mut lines = vec![format!(
        "Updated {count} package{}:",
        if count == 1 { "" } else { "s" }
    )];
    lines.extend(updated.iter().map(|message| format!("  {message}")));
    lines
}

/// `dpi update --self`, and `--all`'s second half: the plan, then the command that carries it out.
///
/// `Ok` is the lines the run printed. `Err` is a run that failed: the stdout lines printed before the
/// failure and the stderr lines that explain it, with exit code 1 - the pair of streams the original
/// ends up with.
async fn update_self(
    context: &PackageCommandContext<'_>,
    options: &PackageCommandOptions,
    settings: &SettingsManager,
) -> Result<Vec<String>, (Vec<String>, Vec<String>)> {
    let npm_command = string_array_at(settings, "npmCommand");
    let configured_argv =
        get_configured_self_update_argv(string_array_at(settings, "selfUpdateCommand").as_deref());
    let plan = match get_self_update_plan(
        &context.version,
        context.latest_release.as_ref(),
        options.force,
    ) {
        Ok(plan) => plan,
        Err(message) => return Err((Vec::new(), vec![format!("Error: {message}")])),
    };
    if !plan.should_run {
        // `getSelfUpdatePlan` prints this itself.
        return Ok(vec![format!(
            "{DEFAULT_APP_NAME} is already up to date (v{})",
            context.version
        )]);
    }

    if let Some(argv) = configured_argv {
        let step = make_configured_self_update_command(&argv, &plan.package_name, &plan.version);
        let mut lines = Vec::new();
        if let Some(note) = &plan.note {
            lines.extend(self_update_note_lines(note, context.columns.unwrap_or(80)));
        }
        let command = SelfUpdateCommand {
            command: step.command,
            args: step.args,
            display: step.display,
            steps: None,
        };
        lines.push(format!(
            "Updating {DEFAULT_APP_NAME} with {}...",
            command.display
        ));
        if let Err(message) = run_self_update(&command).await {
            return Err((lines, vec![format!("Error: {message}")]));
        }
        // Exit code 0 does not prove an update: a wrapper such as mise or Nix installs each version
        // into its own directory and leaves this installation untouched, so the `dpi` on PATH decides.
        let installed_version = match detect_install_change(None, &plan.version) {
            Some(InstallChange::Updated { version }) if version == plan.version => Some(version),
            _ => read_version_on_path(),
        };
        lines.push(match installed_version {
            Some(version) if version == plan.version => format!(
                "Updated {DEFAULT_APP_NAME} from {} to {}",
                context.version, plan.version
            ),
            other => format!(
                "Ran {}, but `{DEFAULT_APP_NAME} --version` reports {}, not {}.",
                command.display,
                other.unwrap_or_else(|| "no version".to_owned()),
                plan.version
            ),
        });
        return Ok(lines);
    }

    // A managed installation - an explicit `DPI_MANAGED_INSTALL_ROOT` naming a directory that holds
    // this package - is what the original routes to here. That path downloads the release and runs
    // `npm ci` under a lock; the module header says why it is not ported.
    let install_method = detect_install_method(&context.install_runtime);
    if cfg!(windows)
        && install_method != InstallMethod::Npm
        && install_method != InstallMethod::Pnpm
    {
        return Err((
            Vec::new(),
            vec![
                format!(
                    "{DEFAULT_APP_NAME} self-update on Windows is only supported for npm and pnpm installs."
                ),
                format!(
                    "Detected install method: {}. Update {DEFAULT_APP_NAME} manually.",
                    install_method.as_str()
                ),
            ],
        ));
    }
    let target = SelfUpdatePackageTarget::Package {
        package_name: plan.package_name.clone(),
        install_spec: plan.install_spec.clone(),
    };
    let Some(self_update_command) = self_update_command_for(
        context,
        &plan,
        npm_command.as_deref(),
        context.entry_package_dir.as_deref(),
    ) else {
        return Err((
            Vec::new(),
            self_update_unavailable_lines(
                context,
                npm_command.as_deref(),
                &target,
                context.entrypoint.as_deref(),
            ),
        ));
    };

    let mut lines = Vec::new();
    if let Some(note) = &plan.note {
        lines.extend(self_update_note_lines(note, context.columns.unwrap_or(80)));
    }
    lines.push(format!(
        "Updating {DEFAULT_APP_NAME} with {}...",
        self_update_command.display
    ));
    if let Err(message) = run_self_update(&self_update_command).await {
        let mut stderr = vec![format!("Error: {message}")];
        if install_method == InstallMethod::Pnpm {
            stderr.extend(pnpm_self_update_metadata_hint());
        }
        stderr.push(self_update_fallback(&self_update_command));
        return Err((lines, stderr));
    }
    lines.push(format!(
        "Updated {DEFAULT_APP_NAME} from {} to {}",
        context.version, plan.version
    ));
    // The pi.dev installer migrates a global npm install to a managed one that pins every dependency.
    if install_method == InstallMethod::Npm {
        lines.extend(npm_installer_migration_lines());
    }
    Ok(lines)
}

/// A settings value read as a string array.
fn string_array_at(settings: &SettingsManager, key: &str) -> Option<Vec<String>> {
    settings
        .value_at(key)
        .and_then(serde_json::Value::as_array)
        .map(|entries| {
            entries
                .iter()
                .filter_map(serde_json::Value::as_str)
                .map(str::to_owned)
                .collect()
        })
}

/// A settings manager over the command's two documents, `createCommandSettingsManager`'s core.
///
/// The original loads the project document only once trust is known and reloads it when trust is set;
/// the port constructs the manager with the decision already made, which reads the same document.
fn command_settings(context: &PackageCommandContext<'_>, project_trusted: bool) -> SettingsManager {
    let storage = FileSettingsStorage::new(
        Path::new(&context.cwd),
        Path::new(&context.agent_dir),
        DEFAULT_CONFIG_DIR_NAME,
        Box::new(NoLock),
    );
    SettingsManager::new(Box::new(storage), project_trusted)
}

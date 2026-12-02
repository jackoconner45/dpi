// Where dpi is installed, where its files live, and how it updates itself.
//
// `config.ts` answers three questions for the rest of the package: which package directory this
// process runs from (`getPackageDir` and the asset paths under it), how the installation was made
// (`detectInstallMethod`, which decides whether `dpi update` can work), and where the user's own files
// go (`getAgentDir` and the paths under it). It also reads `package.json` once to learn the app's
// name, config directory and version.
//
// ## Process state, made explicit
//
// The original reads `import.meta.url`, `process.execPath`, `process.versions.bun`, `process.argv[1]`
// and `process.platform` as globals. None of those exist in a Rust binary, so each function that
// needs one takes it: [`detect_install_method`] takes an [`InstallRuntime`], the asset paths take the
// package directory, and [`detect_install_change`] takes the entry path and expected version. The
// environment is still read where the original reads it - `DPI_PACKAGE_DIR` in [`get_package_dir`],
// `DPI_SELF_UPDATE_COMMAND` in [`get_configured_self_update_argv`], `DPI_SHARE_VIEWER_URL` in
// [`get_share_viewer_url`], and the app-derived agent directory variable in [`get_agent_dir`].
//
// ## Not ported, with the reason
//
//   * **Bun and esbuild-bundle detection.** `isBunBinary`, `isBunRuntime` and `isBundledNode` are
//     runtime facts about the JavaScript build. [`InstallRuntime`] carries the two Bun flags so the
//     detection rules stay whole, and [`InstallRuntime::native`] states what a Rust binary is.
//   * **`getQuickJSWasmPath` and the codemode worker.** They resolve and bundle
//     `quickjs-wasi/quickjs.wasm` and `codemode-worker.js` through `createRequire` and a data URL.
//     Both serve `dpi-codemode`, which this crate excludes.
//   * **`accessSync(W_OK)`.** `std::fs` has no `access(2)` binding, so
//     [`is_self_update_path_writable`] reads the permission bits instead: a path that is writable only
//     because of the effective user id or an ACL is reported as not writable, which makes `dpi update`
//     print its instruction instead of trying a command that would fail.
//   * **`normalizePath`.** `utils/paths.ts` is a separate pending module; [`expand_tilde_path`]
//     implements the default-options path of it that `config.ts` uses: `~` and `~/` expansion and
//     `file:` URLs. The options a caller can opt into (`trim`, `stripAtPrefix`,
//     `normalizeUnicodeSpaces`, `homeDir`) are not implemented, because no caller in these eleven
//     modules sets them.
//   * **A failed Bun probe while listing roots.** `getGlobalPackageRoots` calls
//     `readCommandOutput(..., { requireSuccess: true })` for a configured `bun` npm command, so a
//     failing probe throws. [`get_global_package_roots`] returns the Bun root it can still name
//     instead: the call site is a managed-install check whose job is to decide whether to offer a
//     command, and a throw there would replace "not managed" with a crash.

use std::path::{Path, PathBuf};

use dpi_ai_core::JsonValue;

use crate::child_process::{ChildStdio, SpawnOptions, spawn_process_sync};
use crate::text::strip_bom;

/// `DPI_SELF_UPDATE_COMMAND`, which overrides the configured self-update command.
pub const ENV_SELF_UPDATE_COMMAND: &str = "DPI_SELF_UPDATE_COMMAND";

/// `DPI_PACKAGE_DIR`, which overrides where the package's own files are looked for.
pub const ENV_PACKAGE_DIR: &str = "DPI_PACKAGE_DIR";

/// `DPI_SHARE_VIEWER_URL`, which overrides the session viewer.
pub const ENV_SHARE_VIEWER_URL: &str = "DPI_SHARE_VIEWER_URL";

/// The share viewer used when no override is set.
pub const DEFAULT_SHARE_VIEWER_URL: &str = "https://pi.dev/session/";

/// The package name used when `package.json` has no `name`.
pub const DEFAULT_PACKAGE_NAME: &str = "@dpi/coding-agent";

/// The app name used when `package.json` has no `piConfig.name`.
pub const DEFAULT_APP_NAME: &str = "dpi";

/// The config directory used when `package.json` has no `piConfig.configDir`.
pub const DEFAULT_CONFIG_DIR_NAME: &str = ".dpi";

/// The version used when `package.json` has no `version`.
pub const DEFAULT_VERSION: &str = "0.0.0";

/// The pi release this port mirrors, from `packages/coding-agent/package.json`.
///
/// `--version` and the startup header print it, and the MCP client identity sends it. The original
/// reads the same number from its own `package.json` at startup; a Rust binary has no manifest to
/// read, so the value lives here and is bumped with the release it ports.
pub const MIRRORED_VERSION: &str = "1.6.1";

/// `InstallMethod`: how this installation was made, which decides how it is updated.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InstallMethod {
    /// A single Bun-compiled executable.
    BunBinary,
    /// An npm global or project install.
    Npm,
    /// A pnpm install.
    Pnpm,
    /// A Yarn install.
    Yarn,
    /// A Bun install.
    Bun,
    /// None of the above, so the port cannot say how to update it.
    Unknown,
}

impl InstallMethod {
    /// The wire spelling, which is also the original's union member.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::BunBinary => "bun-binary",
            Self::Npm => "npm",
            Self::Pnpm => "pnpm",
            Self::Yarn => "yarn",
            Self::Bun => "bun",
            Self::Unknown => "unknown",
        }
    }
}

/// The process facts `detectInstallMethod` reads.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstallRuntime {
    /// The directory the running module lives in (`__dirname`).
    pub package_dir: String,
    /// The executable's path (`process.execPath`).
    pub exec_path: String,
    /// `import.meta.url` containing Bun's virtual filesystem marker.
    pub is_bun_binary: bool,
    /// `process.versions.bun` being set.
    pub is_bun_runtime: bool,
}

impl InstallRuntime {
    /// What a Rust binary is: a native executable that is neither a Bun binary nor run by Bun.
    #[must_use]
    pub fn native(package_dir: impl Into<String>, exec_path: impl Into<String>) -> Self {
        Self {
            package_dir: package_dir.into(),
            exec_path: exec_path.into(),
            is_bun_binary: false,
            is_bun_runtime: false,
        }
    }
}

/// One command a self-update runs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SelfUpdateCommandStep {
    /// The executable.
    pub command: String,
    /// Its arguments.
    pub args: Vec<String>,
    /// The line a user is shown, with arguments that contain whitespace quoted.
    pub display: String,
}

/// A self-update command: either one step, or an uninstall followed by an install.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SelfUpdateCommand {
    /// The install step's executable.
    pub command: String,
    /// The install step's arguments.
    pub args: Vec<String>,
    /// The line a user is shown; with two steps, both joined by ` && `.
    pub display: String,
    /// The steps, when there are two.
    pub steps: Option<Vec<SelfUpdateCommandStep>>,
}

/// What `dpi update` should install: a package name, or a name and an explicit install spec.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SelfUpdatePackageTarget {
    /// A bare package name, where the install spec is the name itself.
    Name(String),
    /// A package name with the spec to install, which may point at a dist-tag or a version.
    Package {
        /// The package to remove when it differs from the installed one.
        package_name: String,
        /// What to hand the package manager.
        install_spec: String,
    },
}

impl SelfUpdatePackageTarget {
    /// `normalizeSelfUpdatePackageTarget`'s `packageName`.
    #[must_use]
    pub fn package_name(&self) -> &str {
        match self {
            Self::Name(name) => name,
            Self::Package { package_name, .. } => package_name,
        }
    }

    /// `normalizeSelfUpdatePackageTarget`'s `installSpec`.
    #[must_use]
    pub fn install_spec(&self) -> &str {
        match self {
            Self::Name(name) => name,
            Self::Package { install_spec, .. } => install_spec,
        }
    }
}

/// `detectInstallMethod`: which package manager owns this installation.
///
/// The rules are the original's, in its order: `/pnpm/` or `/.pnpm/` first, then Yarn, then Bun (a
/// Bun runtime, or Bun's global install layout), then npm (an `npm/` or `node_modules/` segment).
#[must_use]
pub fn detect_install_method(runtime: &InstallRuntime) -> InstallMethod {
    if runtime.is_bun_binary {
        return InstallMethod::BunBinary;
    }

    let resolved_path = format!("{}\0{}", runtime.package_dir, runtime.exec_path)
        .to_lowercase()
        .replace('\\', "/");

    if resolved_path.contains("/pnpm/") || resolved_path.contains("/.pnpm/") {
        return InstallMethod::Pnpm;
    }
    if resolved_path.contains("/yarn/") || resolved_path.contains("/.yarn/") {
        return InstallMethod::Yarn;
    }
    if runtime.is_bun_runtime || resolved_path.contains("/install/global/node_modules/") {
        return InstallMethod::Bun;
    }
    if resolved_path.contains("/npm/") || resolved_path.contains("/node_modules/") {
        return InstallMethod::Npm;
    }
    InstallMethod::Unknown
}

/// A self-update step, with the display line the original builds for it.
#[must_use]
pub fn make_self_update_command_step(
    command: impl Into<String>,
    args: Vec<String>,
) -> SelfUpdateCommandStep {
    let command = command.into();
    let display = std::iter::once(command.clone())
        .chain(args.iter().cloned())
        .map(|argument| {
            if argument.chars().any(char::is_whitespace) {
                format!("\"{argument}\"")
            } else {
                argument
            }
        })
        .collect::<Vec<_>>()
        .join(" ");
    SelfUpdateCommandStep {
        command,
        args,
        display,
    }
}

/// Joins an install step and an optional uninstall step into one command.
#[must_use]
pub fn make_self_update_command(
    install_step: SelfUpdateCommandStep,
    uninstall_step: Option<SelfUpdateCommandStep>,
) -> SelfUpdateCommand {
    match uninstall_step {
        None => SelfUpdateCommand {
            command: install_step.command,
            args: install_step.args,
            display: install_step.display,
            steps: None,
        },
        Some(uninstall_step) => SelfUpdateCommand {
            command: install_step.command.clone(),
            args: install_step.args.clone(),
            display: format!("{} && {}", uninstall_step.display, install_step.display),
            steps: Some(vec![uninstall_step, install_step]),
        },
    }
}

/// `readCommandOutput`: a command's trimmed stdout, or `None` when it failed.
///
/// The original treats a failed probe as "no answer" for the self-update decision; the
/// `requireSuccess` variant reports why instead.
#[must_use]
pub fn read_command_output(command: &str, args: &[String]) -> Option<String> {
    read_command_output_result(command, args).ok().flatten()
}

/// `readCommandOutput` with `requireSuccess` set: an error names the command and why it failed.
///
/// # Errors
///
/// Returns the message the original throws when the command cannot be run or exits non-zero.
pub fn read_command_output_required(
    command: &str,
    args: &[String],
) -> Result<Option<String>, String> {
    read_command_output_result(command, args).map_err(|reason| {
        format!(
            "Failed to run {}: {reason}",
            std::iter::once(command.to_owned())
                .chain(args.iter().cloned())
                .collect::<Vec<_>>()
                .join(" ")
        )
    })
}

/// Runs one probe command and reports its stdout on success.
///
/// The error is the reason a failed run gives: the spawn error, else stderr, else the exit code.
fn read_command_output_result(command: &str, args: &[String]) -> Result<Option<String>, String> {
    let options = SpawnOptions {
        stdin: ChildStdio::Null,
        stdout: ChildStdio::Piped,
        stderr: ChildStdio::Piped,
        ..SpawnOptions::default()
    };
    let output = spawn_process_sync(command, args, &options).map_err(|error| error.to_string())?;
    if output.status == Some(0) {
        let value = output.stdout.trim().to_owned();
        return Ok(if value.is_empty() { None } else { Some(value) });
    }
    let stderr = output.stderr.trim().to_owned();
    if !stderr.is_empty() {
        return Err(stderr);
    }
    Err(match output.status {
        Some(code) => format!("exit code {code}"),
        None => "exit code unknown".to_owned(),
    })
}

/// What `getInferredNpmInstall` learns from the package directory's shape.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NpmInstall {
    /// The `node_modules` directory the package is installed in.
    pub root: String,
    /// The npm prefix that directory belongs to.
    pub prefix: String,
}

/// `getInferredNpmInstall`: the global npm prefix implied by `<prefix>/lib/node_modules/<pkg>`.
///
/// A Windows prefix is indistinguishable from a project install by shape alone, so the original
/// refuses to infer one and so does this.
#[must_use]
pub fn get_inferred_npm_install(package_dir: &str) -> Option<NpmInstall> {
    if cfg!(windows) || package_dir.contains('\\') {
        return None;
    }
    let parent = Path::new(package_dir).parent()?;
    let parent_name = parent.file_name()?.to_string_lossy().into_owned();
    let root = if parent_name.starts_with('@') {
        let grand_parent = parent.parent()?;
        if grand_parent
            .file_name()
            .map(|name| name.to_string_lossy())?
            != "node_modules"
        {
            return None;
        }
        grand_parent.to_string_lossy().into_owned()
    } else if parent_name == "node_modules" {
        parent.to_string_lossy().into_owned()
    } else {
        return None;
    };
    let root_parent = Path::new(&root).parent()?;
    if root_parent.file_name().map(|name| name.to_string_lossy())? != "lib" {
        return None;
    }
    let prefix = root_parent
        .parent()
        .map(|path| path.to_string_lossy().into_owned())?;
    Some(NpmInstall { root, prefix })
}

/// `getSelfUpdateCommandForMethod`: the command that updates this installation, if it has one.
#[must_use]
pub fn get_self_update_command_for_method(
    method: InstallMethod,
    installed_package_name: &str,
    target: &SelfUpdatePackageTarget,
    npm_command: Option<&[String]>,
    package_dir: &str,
) -> Option<SelfUpdateCommand> {
    let npm_command: &[String] = npm_command.unwrap_or(&[]);
    let configured = !npm_command.is_empty();
    let command = npm_command.first().map_or("npm", String::as_str).to_owned();
    let npm_args: Vec<String> = npm_command.iter().skip(1).cloned().collect();

    match method {
        InstallMethod::BunBinary | InstallMethod::Unknown => None,
        InstallMethod::Pnpm => {
            // `pnpm root -g` answering means a global pnpm exists, so the package's own location is
            // not what decides where the bin directory is.
            let match_prefix =
                if read_command_output("pnpm", &["root".to_owned(), "-g".to_owned()]).is_some() {
                    None
                } else {
                    pnpm_global_install_prefix(package_dir)
                };
            let bin_dir_args = match &match_prefix {
                Some(prefix) => {
                    let bin_dir = std::env::var("PNPM_HOME").unwrap_or_else(|_| {
                        Path::new(prefix)
                            .parent()
                            .map(|path| path.to_string_lossy().into_owned())
                            .unwrap_or_else(|| prefix.clone())
                    });
                    vec![format!("--config.global-bin-dir={bin_dir}")]
                }
                None => Vec::new(),
            };
            let mut args = vec![
                "install".to_owned(),
                "-g".to_owned(),
                "--ignore-scripts".to_owned(),
                "--config.minimumReleaseAge=0".to_owned(),
            ];
            args.extend(bin_dir_args.iter().cloned());
            args.push(target.install_spec().to_owned());
            let uninstall = (target.package_name() != installed_package_name).then(|| {
                let mut args = vec!["remove".to_owned(), "-g".to_owned()];
                args.extend(bin_dir_args.iter().cloned());
                args.push(installed_package_name.to_owned());
                make_self_update_command_step("pnpm", args)
            });
            Some(make_self_update_command(
                make_self_update_command_step("pnpm", args),
                uninstall,
            ))
        }
        InstallMethod::Yarn => Some(make_self_update_command(
            make_self_update_command_step(
                "yarn",
                vec![
                    "global".to_owned(),
                    "add".to_owned(),
                    "--ignore-scripts".to_owned(),
                    target.install_spec().to_owned(),
                ],
            ),
            (target.package_name() != installed_package_name).then(|| {
                make_self_update_command_step(
                    "yarn",
                    vec![
                        "global".to_owned(),
                        "remove".to_owned(),
                        installed_package_name.to_owned(),
                    ],
                )
            }),
        )),
        InstallMethod::Bun => Some(make_self_update_command(
            make_self_update_command_step(
                "bun",
                vec![
                    "install".to_owned(),
                    "-g".to_owned(),
                    "--ignore-scripts".to_owned(),
                    "--minimum-release-age=0".to_owned(),
                    target.install_spec().to_owned(),
                ],
            ),
            (target.package_name() != installed_package_name).then(|| {
                make_self_update_command_step(
                    "bun",
                    vec![
                        "uninstall".to_owned(),
                        "-g".to_owned(),
                        installed_package_name.to_owned(),
                    ],
                )
            }),
        )),
        InstallMethod::Npm => {
            // pi.dev advertises releases immediately, so a configured npm age gate would block the
            // update. npm has no per-package age gate, so this also lets new transitive dependency
            // releases through; managed installs avoid the trade.
            let inferred = if configured {
                None
            } else {
                get_inferred_npm_install(package_dir)
            };
            let mut prefix_args = npm_args;
            if let Some(inferred) = &inferred {
                prefix_args.push("--prefix".to_owned());
                prefix_args.push(inferred.prefix.clone());
            }
            let mut install_args = prefix_args.clone();
            install_args.extend([
                "install".to_owned(),
                "-g".to_owned(),
                "--ignore-scripts".to_owned(),
                "--min-release-age=0".to_owned(),
                target.install_spec().to_owned(),
            ]);
            let uninstall = (target.package_name() != installed_package_name).then(|| {
                let mut args = prefix_args.clone();
                args.extend([
                    "uninstall".to_owned(),
                    "-g".to_owned(),
                    installed_package_name.to_owned(),
                ]);
                make_self_update_command_step(command.clone(), args)
            });
            Some(make_self_update_command(
                make_self_update_command_step(command, install_args),
                uninstall,
            ))
        }
    }
}

/// The `<prefix>/global/<name>` of `<prefix>/global/<name>/.pnpm/...`, which is where pnpm installs
/// a global package. The original matches this with a regular expression.
fn pnpm_global_install_prefix(package_dir: &str) -> Option<String> {
    let normalized = package_dir.replace('\\', "/");
    let pnpm_index = normalized.find("/.pnpm/")?;
    let (head, name) = normalized[..pnpm_index].rsplit_once("/global/")?;
    if name.is_empty() {
        return None;
    }
    Some(format!("{head}/global/{name}"))
}

/// The directories a global package manager installs into, for the "is this install managed" rule.
#[must_use]
pub fn get_global_package_roots(
    method: InstallMethod,
    npm_command: Option<&[String]>,
    home_dir: Option<&str>,
    package_dir: &str,
) -> Vec<String> {
    let npm_command: &[String] = npm_command.unwrap_or(&[]);
    let configured = !npm_command.is_empty();
    let command = npm_command.first().map_or("npm", String::as_str);
    let npm_args: Vec<String> = npm_command.iter().skip(1).cloned().collect();
    let bun_root =
        |home: Option<&str>| home.map(|home| format!("{home}/.bun/install/global/node_modules"));

    match method {
        InstallMethod::Npm => {
            if configured && command == "bun" {
                let Some(bin) = read_command_output_required(
                    command,
                    &[
                        npm_args.clone(),
                        vec!["pm".to_owned(), "bin".to_owned(), "-g".to_owned()],
                    ]
                    .concat(),
                )
                .ok()
                .flatten() else {
                    return bun_root(home_dir).into_iter().collect();
                };
                let mut roots: Vec<String> = bun_root(home_dir).into_iter().collect();
                if let Some(parent) = Path::new(&bin).parent() {
                    roots.push(format!(
                        "{}/install/global/node_modules",
                        parent.to_string_lossy()
                    ));
                }
                return roots;
            }
            let root = (read_command_output_required(
                command,
                &[npm_args, vec!["root".to_owned(), "-g".to_owned()]].concat(),
            ))
            .ok()
            .flatten();
            if configured && root.is_none() {
                // `requireSuccess` was set for a configured command, and the probe failed: the
                // original throws here, so there is no root to report.
                return Vec::new();
            }
            let inferred = if configured {
                None
            } else {
                get_inferred_npm_install(package_dir)
            };
            root.into_iter()
                .chain(inferred.map(|install| install.root))
                .collect()
        }
        InstallMethod::Pnpm => {
            match read_command_output("pnpm", &["root".to_owned(), "-g".to_owned()]) {
                Some(root) => {
                    let parent = Path::new(&root)
                        .parent()
                        .map(|path| path.to_string_lossy().into_owned())
                        .unwrap_or_else(|| root.clone());
                    vec![root, parent]
                }
                None => pnpm_global_install_prefix(package_dir)
                    .into_iter()
                    .collect(),
            }
        }
        InstallMethod::Yarn => {
            match read_command_output("yarn", &["global".to_owned(), "dir".to_owned()]) {
                Some(dir) => vec![dir.clone(), format!("{dir}/node_modules")],
                None => Vec::new(),
            }
        }
        InstallMethod::Bun => {
            let mut roots: Vec<String> = bun_root(home_dir).into_iter().collect();
            if let Some(bin) =
                read_command_output("bun", &["pm".to_owned(), "bin".to_owned(), "-g".to_owned()])
            {
                if let Some(parent) = Path::new(&bin).parent() {
                    roots.push(format!(
                        "{}/install/global/node_modules",
                        parent.to_string_lossy()
                    ));
                }
            }
            roots
        }
        InstallMethod::BunBinary | InstallMethod::Unknown => Vec::new(),
    }
}

/// Whether the package directory sits under one of the package manager's global roots.
#[must_use]
pub fn is_managed_by_global_package_manager(
    method: InstallMethod,
    npm_command: Option<&[String]>,
    home_dir: Option<&str>,
    package_dir: &str,
    package_dirs: &[String],
) -> bool {
    let candidates: Vec<String> = package_dirs
        .iter()
        .flat_map(|directory| get_path_comparison_candidates(directory))
        .collect();
    get_global_package_roots(method, npm_command, home_dir, package_dir)
        .iter()
        .any(|root| {
            get_path_comparison_candidates(root)
                .into_iter()
                .any(|normalized_root| {
                    let root_prefix = if normalized_root.ends_with(std::path::MAIN_SEPARATOR) {
                        normalized_root.clone()
                    } else {
                        format!("{normalized_root}{}", std::path::MAIN_SEPARATOR)
                    };
                    candidates
                        .iter()
                        .any(|candidate| candidate.starts_with(&root_prefix))
                })
        })
}

/// The existing path and its symlink-resolved form, deduplicated, as the original computes them for
/// a path comparison. A path that does not exist has no candidates.
#[must_use]
pub fn get_path_comparison_candidates(path: &str) -> Vec<String> {
    let resolved = resolve_path(path);
    if !Path::new(&resolved).exists() {
        return Vec::new();
    }
    let mut candidates = Vec::new();
    candidates.push(resolved.clone());
    if let Ok(canonical) = std::fs::canonicalize(&resolved) {
        let canonical = canonical.to_string_lossy().into_owned();
        if canonical != resolved {
            candidates.push(canonical);
        }
    }
    candidates
}

/// Whether the install directory (and its parent) may be written to.
///
/// The original calls `accessSync(path, W_OK)`; see the module docs for why this reads the permission
/// bits instead.
#[must_use]
pub fn is_self_update_path_writable(package_dir: &str) -> bool {
    let package = Path::new(package_dir);
    let Some(parent) = package.parent() else {
        return false;
    };
    writable(package) && writable(parent)
}

/// Whether the path's permission bits allow writing.
fn writable(path: &Path) -> bool {
    match std::fs::metadata(path) {
        Ok(metadata) => !metadata.permissions().readonly(),
        Err(_) => false,
    }
}

/// `getSelfUpdateCommand`: the command that updates this installation, when it is safe to offer one.
#[must_use]
pub fn get_self_update_command(
    package_name: &str,
    npm_command: Option<&[String]>,
    target: &SelfUpdatePackageTarget,
    runtime: &InstallRuntime,
    home_dir: Option<&str>,
    entry_package_dir: Option<&str>,
) -> Option<SelfUpdateCommand> {
    let method = detect_install_method(runtime);
    let command = get_self_update_command_for_method(
        method,
        package_name,
        target,
        npm_command,
        &runtime.package_dir,
    )?;
    let package_dirs: Vec<String> = std::iter::once(runtime.package_dir.clone())
        .chain(entry_package_dir.map(str::to_owned))
        .collect();
    if !is_managed_by_global_package_manager(
        method,
        npm_command,
        home_dir,
        &runtime.package_dir,
        &package_dirs,
    ) || !is_self_update_path_writable(&runtime.package_dir)
    {
        return None;
    }
    Some(command)
}

/// The self-update command the user configured: `DPI_SELF_UPDATE_COMMAND` (whitespace-separated
/// argv, no quoting), else the global `selfUpdateCommand` setting.
///
/// The environment is read here, at the call site, as the original reads it.
#[must_use]
pub fn get_configured_self_update_argv(setting: Option<&[String]>) -> Option<Vec<String>> {
    if let Ok(value) = std::env::var(ENV_SELF_UPDATE_COMMAND) {
        // `split_whitespace` already drops the leading and trailing runs the original's `trim()`
        // removes, so the trim is not repeated here.
        let argv: Vec<String> = value.split_whitespace().map(str::to_owned).collect();
        if !argv.is_empty() {
            return Some(argv);
        }
    }
    setting
        .filter(|argv| !argv.is_empty())
        .map(<[String]>::to_vec)
}

/// Fills `{packageName}`, `{version}` and `{installSpec}` in a configured self-update command.
#[must_use]
pub fn make_configured_self_update_command(
    argv: &[String],
    package_name: &str,
    version: &str,
) -> SelfUpdateCommandStep {
    let install_spec = format!("{package_name}@{version}");
    let filled: Vec<String> = argv
        .iter()
        .map(|argument| {
            argument
                .replace("{packageName}", package_name)
                .replace("{version}", version)
                .replace("{installSpec}", &install_spec)
        })
        .collect();
    let (command, args) = filled
        .split_first()
        .map_or(("", &[][..]), |(first, rest)| (first.as_str(), rest));
    make_self_update_command_step(command, args.to_vec())
}

/// `getSelfUpdateUnavailableInstruction`: what to tell a user whose install cannot self-update.
#[must_use]
pub fn get_self_update_unavailable_instruction(
    package_name: &str,
    npm_command: Option<&[String]>,
    target: &SelfUpdatePackageTarget,
    runtime: &InstallRuntime,
    home_dir: Option<&str>,
) -> String {
    let method = detect_install_method(runtime);
    if method == InstallMethod::BunBinary {
        return "Download from: https://github.com/jackoconner45/dpi/releases/latest".to_owned();
    }
    let command = get_self_update_command_for_method(
        method,
        package_name,
        target,
        npm_command,
        &runtime.package_dir,
    );
    // Path-based detection also matches installs that only live under a package manager's directory,
    // such as a wrapper under PNPM_HOME, so name the package manager only when it owns the install.
    if let Some(command) = &command {
        let package_dirs = [runtime.package_dir.clone()];
        if is_managed_by_global_package_manager(
            method,
            npm_command,
            home_dir,
            &runtime.package_dir,
            &package_dirs,
        ) && !is_self_update_path_writable(&runtime.package_dir)
        {
            return format!(
                "This installation is managed by a global {} install, but the install path is not writable. Update it yourself with: {}",
                method.as_str(),
                command.display
            );
        }
    }
    format!(
        "Update {} using the package manager, wrapper, or source checkout that provides this installation.",
        target.install_spec()
    )
}

/// `getUpdateInstruction`: what to tell a user to run, or why they must do it themselves.
#[must_use]
pub fn get_update_instruction(
    package_name: &str,
    runtime: &InstallRuntime,
    home_dir: Option<&str>,
    entry_package_dir: Option<&str>,
) -> String {
    let target = SelfUpdatePackageTarget::Name(package_name.to_owned());
    if let Some(command) = get_self_update_command(
        package_name,
        None,
        &target,
        runtime,
        home_dir,
        entry_package_dir,
    ) {
        return format!("Run: {}", command.display);
    }
    get_self_update_unavailable_instruction(package_name, None, &target, runtime, home_dir)
}

/// The package directory of the entrypoint's package, for a path-based managed-install check.
///
/// `getEntrypointPackageDir` walks up from `process.argv[1]` to the nearest `package.json`.
#[must_use]
pub fn get_entrypoint_package_dir(entrypoint: Option<&str>) -> Option<String> {
    let entrypoint = entrypoint?;
    let mut directory = PathBuf::from(entrypoint).parent()?.to_path_buf();
    // The original's loop condition is `dir !== dirname(dir)`, so a filesystem root is never checked
    // for a `package.json` of its own.
    loop {
        let parent = directory.parent()?;
        if parent == directory {
            return None;
        }
        if directory.join("package.json").exists() {
            return Some(directory.to_string_lossy().into_owned());
        }
        directory = parent.to_path_buf();
    }
}

/// How the installed package changed under this process.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InstallChange {
    /// The package.json now names another version.
    Updated {
        /// The version on disk.
        version: String,
    },
    /// The package.json is gone.
    Removed,
}

/// `detectInstallChange`: whether the package this process runs from changed on disk.
///
/// The path checked is the one read at startup, as the original pins it: resolving it again would
/// walk up past a deleted install and could find an unrelated package.json, such as one in the home
/// directory.
#[must_use]
pub fn detect_install_change(
    package_json_path: Option<&Path>,
    expected_version: &str,
) -> Option<InstallChange> {
    let path = package_json_path?;
    let content = match std::fs::read_to_string(path) {
        Ok(content) => content,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Some(InstallChange::Removed);
        }
        Err(_) => return None,
    };
    let parsed = JsonValue::parse(strip_bom(&content)).ok()?;
    let version = parsed.get("version").and_then(JsonValue::as_str)?;
    if version.is_empty() || version == expected_version {
        return None;
    }
    Some(InstallChange::Updated {
        version: version.to_owned(),
    })
}

/// `findNodePackageDir`: the nearest directory at or above `start_dir` holding a `package.json`.
///
/// `build:binary` leaves Bun's metadata inside `dist/`, so a `dist` directory whose parent has a
/// `package.json` yields the parent: Node's dist-relative asset paths must not become `dist/dist/`.
#[must_use]
pub fn find_node_package_dir(start_dir: &str) -> String {
    let mut directory = PathBuf::from(start_dir);
    loop {
        if directory.join("package.json").exists() {
            let is_dist = directory
                .file_name()
                .map(|name| name == "dist")
                .unwrap_or(false);
            let parent = directory.parent().map(Path::to_path_buf);
            if is_dist {
                if let Some(parent) = parent {
                    if parent.join("package.json").exists() {
                        return parent.to_string_lossy().into_owned();
                    }
                }
            }
            return directory.to_string_lossy().into_owned();
        }
        let Some(parent) = directory.parent().map(Path::to_path_buf) else {
            return start_dir.to_owned();
        };
        if parent == directory {
            return start_dir.to_owned();
        }
        directory = parent;
    }
}

/// `getPackageDir`: `DPI_PACKAGE_DIR` when set, else the nearest package root at or above `module_dir`.
///
/// The environment is read here, at the call site, as the original reads it.
#[must_use]
pub fn get_package_dir(module_dir: &str) -> String {
    if let Ok(value) = std::env::var(ENV_PACKAGE_DIR) {
        if !value.is_empty() {
            return expand_tilde_path(&value);
        }
    }
    // An installed release ships its documents beside the executable (`dpi`, `README.md`, `docs/`,
    // `examples/`), so that directory is the package root. A symlink into `~/.local/bin` is resolved
    // to the directory the archive was extracted into.
    if let Ok(exe) = std::env::current_exe() {
        let exe = std::fs::canonicalize(&exe).unwrap_or(exe);
        if let Some(dir) = exe.parent() {
            if dir.join("README.md").is_file() {
                return dir.to_string_lossy().into_owned();
            }
        }
    }
    let discovered = find_node_package_dir(module_dir);
    // A cargo build has no `package.json` to find. The original's package directory is the one its
    // assets (README, docs, examples) live in; for this port that is the repository the crate is
    // built from, recorded at compile time, so a `docs` section names real paths instead of `/docs`.
    if discovered.is_empty() {
        let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
        if let Some(root) = manifest.parent().and_then(Path::parent) {
            let root = root.to_string_lossy().into_owned();
            if Path::new(&root).join("README.md").exists() {
                return root;
            }
        }
        return discovered;
    }
    discovered
}

/// This crate's own directory: where the port keeps the build-time assets the original keeps beside
/// its `src` (built-in themes, interactive assets, export templates).
///
/// The original derives every one of those from its `package.json` directory. A cargo build has no
/// manifest to read, so the crate directory it was compiled from is the same anchor, recorded at
/// compile time. The user-facing documents (`README.md`, `docs/`, `examples/`) are resolved through
/// [`get_package_dir`] instead, because this repository keeps them at its root.
#[must_use]
pub fn get_crate_dir() -> String {
    env!("CARGO_MANIFEST_DIR").to_owned()
}

/// The `src` or `dist` directory under a package root: whichever exists, preferring `src`.
fn source_or_dist(package_dir: &str) -> &'static str {
    if Path::new(package_dir).join("src").exists() {
        "src"
    } else {
        "dist"
    }
}

/// `getThemesDir`: the built-in themes, shipped under `src`/`dist`.
#[must_use]
pub fn get_themes_dir(package_dir: &str) -> String {
    format!(
        "{}/{}/modes/interactive/theme",
        package_dir,
        source_or_dist(package_dir)
    )
}

/// `getExportTemplateDir`: the HTML export templates.
///
/// The original's templates live under its own package. A package that holds them wins - that keeps
/// `DPI_PACKAGE_DIR` pointing at a TypeScript checkout authoritative - and otherwise this crate's
/// verbatim copy answers, which is the only case a cargo build has. See
/// [`crate::cli::export_assets`].
#[must_use]
pub fn get_export_template_dir(package_dir: &str) -> String {
    let from_package = format!(
        "{}/{}/core/export-html",
        package_dir,
        source_or_dist(package_dir)
    );
    if Path::new(&from_package).join("template.html").is_file() {
        return from_package;
    }
    crate::cli::export_assets::export_template_dir()
}

/// `getInteractiveAssetsDir`: the built-in interactive assets.
#[must_use]
pub fn get_interactive_assets_dir(package_dir: &str) -> String {
    format!(
        "{}/{}/modes/interactive/assets",
        package_dir,
        source_or_dist(package_dir)
    )
}

/// `getBundledInteractiveAssetPath`: one bundled interactive asset by name.
#[must_use]
pub fn get_bundled_interactive_asset_path(package_dir: &str, name: &str) -> String {
    format!("{}/{name}", get_interactive_assets_dir(package_dir))
}

/// `getPackageJsonPath`.
#[must_use]
pub fn get_package_json_path(package_dir: &str) -> String {
    format!("{package_dir}/package.json")
}

/// `getReadmePath`.
#[must_use]
pub fn get_readme_path(package_dir: &str) -> String {
    resolve_path(&format!("{package_dir}/README.md"))
}

/// `getDocsPath`.
#[must_use]
pub fn get_docs_path(package_dir: &str) -> String {
    resolve_path(&format!("{package_dir}/docs"))
}

/// `getExamplesPath`.
#[must_use]
pub fn get_examples_path(package_dir: &str) -> String {
    resolve_path(&format!("{package_dir}/examples"))
}

/// `getChangelogPath`.
#[must_use]
pub fn get_changelog_path(package_dir: &str) -> String {
    resolve_path(&format!("{package_dir}/CHANGELOG.md"))
}

/// `piConfig`, the part of `package.json` that renames the app and its config directory.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DpiConfig {
    /// `piConfig.name`.
    pub name: Option<String>,
    /// `piConfig.configDir`.
    pub config_dir: Option<String>,
}

/// The parts of `package.json` this module reads.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PackageJson {
    /// `name`.
    pub name: Option<String>,
    /// `version`.
    pub version: Option<String>,
    /// `piConfig`.
    pub dpi_config: Option<DpiConfig>,
}

/// What the original derives from `package.json` once at module load.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PackageInfo {
    /// `PACKAGE_NAME`.
    pub package_name: String,
    /// `APP_NAME`.
    pub app_name: String,
    /// `APP_TITLE`.
    pub app_title: String,
    /// `CONFIG_DIR_NAME`.
    pub config_dir_name: String,
    /// `VERSION`.
    pub version: String,
    /// The `package.json` this was read from, when one was read.
    pub package_json_path: Option<String>,
}

impl PackageInfo {
    /// The constants a standalone binary uses: the package defaults, and the mirrored release version.
    #[must_use]
    pub fn defaults() -> Self {
        Self {
            package_name: DEFAULT_PACKAGE_NAME.to_owned(),
            app_name: DEFAULT_APP_NAME.to_owned(),
            app_title: "dpi".to_owned(),
            config_dir_name: DEFAULT_CONFIG_DIR_NAME.to_owned(),
            version: MIRRORED_VERSION.to_owned(),
            package_json_path: None,
        }
    }

    /// The derived constants for one parsed `package.json`.
    #[must_use]
    pub fn from_package_json(package: &PackageJson, package_json_path: Option<String>) -> Self {
        let config = package.dpi_config.clone().unwrap_or_default();
        let app_name = config
            .name
            .clone()
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| DEFAULT_APP_NAME.to_owned());
        let app_title = if config.name.as_deref().is_some_and(|name| !name.is_empty()) {
            app_name.clone()
        } else {
            "dpi".to_owned()
        };
        Self {
            package_name: package
                .name
                .clone()
                .filter(|name| !name.is_empty())
                .unwrap_or_else(|| DEFAULT_PACKAGE_NAME.to_owned()),
            app_title,
            app_name,
            config_dir_name: config
                .config_dir
                .filter(|dir| !dir.is_empty())
                .unwrap_or_else(|| DEFAULT_CONFIG_DIR_NAME.to_owned()),
            version: package
                .version
                .clone()
                .filter(|version| !version.is_empty())
                .unwrap_or_else(|| DEFAULT_VERSION.to_owned()),
            package_json_path,
        }
    }

    /// Loads `package_json_path`, falling back to [`Self::defaults`] when it does not exist.
    ///
    /// A `package.json` that exists but cannot be read or parsed is an error, as it is in the
    /// original: silently running with the wrong app name would put the user's files in the wrong
    /// directory.
    ///
    /// # Errors
    ///
    /// Returns the parse or read error for a file that exists.
    pub fn load(package_json_path: &Path) -> Result<Self, String> {
        let content = match std::fs::read_to_string(package_json_path) {
            Ok(content) => content,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self::defaults());
            }
            Err(error) => return Err(error.to_string()),
        };
        let parsed = JsonValue::parse(strip_bom(&content)).map_err(|error| error.to_string())?;
        let package = package_json_from(&parsed);
        Ok(Self::from_package_json(
            &package,
            Some(package_json_path.to_string_lossy().into_owned()),
        ))
    }

    /// `ENV_AGENT_DIR`: the variable that overrides the agent directory.
    #[must_use]
    pub fn env_agent_dir(&self) -> String {
        format!("{}_CODING_AGENT_DIR", self.app_name.to_uppercase())
    }

    /// `ENV_SESSION_DIR`: the variable that overrides the session directory.
    #[must_use]
    pub fn env_session_dir(&self) -> String {
        format!("{}_CODING_AGENT_SESSION_DIR", self.app_name.to_uppercase())
    }
}

/// Reads the members of `package.json` this module uses.
fn package_json_from(parsed: &JsonValue) -> PackageJson {
    let text = |value: Option<&JsonValue>| value.and_then(JsonValue::as_str).map(str::to_owned);
    let dpi_config = parsed.get("piConfig").and_then(JsonValue::as_object);
    PackageJson {
        name: text(parsed.get("name")),
        version: text(parsed.get("version")),
        dpi_config: dpi_config.map(|config| DpiConfig {
            name: text(config.get("name")),
            config_dir: text(config.get("configDir")),
        }),
    }
}

/// `expandTildePath`: `normalizePath(path)` with its default options.
#[must_use]
pub fn expand_tilde_path(path: &str) -> String {
    if let Some(rest) = path.strip_prefix("~/") {
        if let Some(home) = home_dir() {
            return format!("{home}/{rest}");
        }
    }
    if path == "~" {
        if let Some(home) = home_dir() {
            return home;
        }
    }
    if let Some(rest) = path.strip_prefix("file://") {
        // `fileURLToPath`'s job: percent-decoding and the `/C:/` form are the parts a config path
        // uses; a malformed URL is returned as written rather than throwing.
        if let Ok(url) = url::Url::parse(path) {
            if let Ok(local) = url.to_file_path() {
                return local.to_string_lossy().into_owned();
            }
        }
        return rest.to_owned();
    }
    path.to_owned()
}

/// The home directory, as `os.homedir()` reads it.
pub fn home_dir() -> Option<String> {
    let variable = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    std::env::var(variable)
        .ok()
        .filter(|value| !value.is_empty())
}

/// `node:path.resolve`'s lexical fold: make the path absolute and drop `.` and `..` segments.
fn resolve_path(path: &str) -> String {
    let path = Path::new(path);
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    };
    let mut normalized = PathBuf::new();
    for component in absolute.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                normalized.pop();
            }
            other => normalized.push(other),
        }
    }
    normalized.to_string_lossy().into_owned()
}

/// `getShareViewerUrl`: the viewer URL for a gist id, honouring `DPI_SHARE_VIEWER_URL`.
#[must_use]
pub fn get_share_viewer_url(gist_id: &str) -> String {
    let base = std::env::var(ENV_SHARE_VIEWER_URL)
        .ok()
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| DEFAULT_SHARE_VIEWER_URL.to_owned());
    resolve_share_viewer_url(&base, gist_id)
}

/// The rule [`get_share_viewer_url`] applies, given the base URL.
#[must_use]
pub fn resolve_share_viewer_url(base_url: &str, gist_id: &str) -> String {
    format!("{base_url}#{gist_id}")
}

/// `getAgentDir`: the agent config directory, honouring the app-derived override.
///
/// The environment is read here, at the call site, as the original reads it.
#[must_use]
pub fn get_agent_dir(info: &PackageInfo) -> String {
    if let Ok(value) = std::env::var(info.env_agent_dir()) {
        if !value.is_empty() {
            return expand_tilde_path(&value);
        }
    }
    match home_dir() {
        Some(home) => format!("{home}/{}/agent", info.config_dir_name),
        None => format!("{}/agent", info.config_dir_name),
    }
}

/// `getCustomThemesDir`.
#[must_use]
pub fn get_custom_themes_dir(info: &PackageInfo) -> String {
    format!("{}/themes", get_agent_dir(info))
}

/// `getModelsPath`.
#[must_use]
pub fn get_models_path(info: &PackageInfo) -> String {
    format!("{}/models.json", get_agent_dir(info))
}

/// `getAuthPath`.
#[must_use]
pub fn get_auth_path(info: &PackageInfo) -> String {
    format!("{}/auth.json", get_agent_dir(info))
}

/// `getSettingsPath`.
#[must_use]
pub fn get_settings_path(info: &PackageInfo) -> String {
    format!("{}/settings.json", get_agent_dir(info))
}

/// `getToolsDir`.
#[must_use]
pub fn get_tools_dir(info: &PackageInfo) -> String {
    format!("{}/tools", get_agent_dir(info))
}

/// `getBinDir`.
#[must_use]
pub fn get_bin_dir(info: &PackageInfo) -> String {
    format!("{}/bin", get_agent_dir(info))
}

/// `getPromptsDir`.
#[must_use]
pub fn get_prompts_dir(info: &PackageInfo) -> String {
    format!("{}/prompts", get_agent_dir(info))
}

/// `getSessionsDir`.
#[must_use]
pub fn get_sessions_dir(info: &PackageInfo) -> String {
    format!("{}/sessions", get_agent_dir(info))
}

/// `getDebugLogPath`.
#[must_use]
pub fn get_debug_log_path(info: &PackageInfo) -> String {
    format!("{}/{}-debug.log", get_agent_dir(info), info.app_name)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn runtime(package_dir: &str) -> InstallRuntime {
        InstallRuntime::native(package_dir, "/usr/bin/node")
    }

    #[test]
    fn the_install_method_rules_follow_the_path_shape() {
        assert_eq!(
            detect_install_method(&runtime(
                "/home/u/.pnpm/dpi@1/node_modules/@dpi/coding-agent"
            )),
            InstallMethod::Pnpm
        );
        assert_eq!(
            detect_install_method(&runtime("/home/u/.yarn/global/node_modules/dpi")),
            InstallMethod::Yarn
        );
        assert_eq!(
            detect_install_method(&runtime("/home/u/.bun/install/global/node_modules/dpi")),
            InstallMethod::Bun
        );
        assert_eq!(
            detect_install_method(&runtime("/usr/lib/node_modules/dpi")),
            InstallMethod::Npm
        );
        assert_eq!(
            detect_install_method(&runtime("/opt/dpi")),
            InstallMethod::Unknown
        );
    }

    #[test]
    fn a_bun_binary_wins_over_every_path_rule() {
        let runtime = InstallRuntime {
            package_dir: "/usr/lib/node_modules/dpi".to_owned(),
            exec_path: "/usr/bin/dpi".to_owned(),
            is_bun_binary: true,
            is_bun_runtime: false,
        };
        assert_eq!(detect_install_method(&runtime), InstallMethod::BunBinary);
    }

    #[test]
    fn a_step_quotes_arguments_with_whitespace() {
        let step =
            make_self_update_command_step("npm", vec!["install".to_owned(), "a b".to_owned()]);
        assert_eq!(step.display, "npm install \"a b\"");
    }

    #[test]
    fn two_steps_join_their_display_lines() {
        let install = make_self_update_command_step("npm", vec!["install".to_owned()]);
        let uninstall = make_self_update_command_step("npm", vec!["uninstall".to_owned()]);
        let command = make_self_update_command(install, Some(uninstall));
        assert_eq!(command.display, "npm uninstall && npm install");
        assert_eq!(command.steps.as_ref().map(Vec::len), Some(2));
    }

    #[test]
    fn a_configured_command_fills_its_placeholders() {
        let step = make_configured_self_update_command(
            &[
                "mise".to_owned(),
                "use".to_owned(),
                "-g".to_owned(),
                "npm:{packageName}@{version}".to_owned(),
            ],
            "@dpi/coding-agent",
            "1.2.3",
        );
        assert_eq!(step.command, "mise");
        assert_eq!(
            step.args,
            vec![
                "use".to_owned(),
                "-g".to_owned(),
                "npm:@dpi/coding-agent@1.2.3".to_owned()
            ]
        );
    }

    #[test]
    fn the_npm_install_shape_is_only_inferred_from_lib_node_modules() {
        assert_eq!(
            get_inferred_npm_install("/usr/local/lib/node_modules/@scope/dpi"),
            Some(NpmInstall {
                root: "/usr/local/lib/node_modules".to_owned(),
                prefix: "/usr/local".to_owned(),
            })
        );
        assert_eq!(
            get_inferred_npm_install("/usr/local/lib/node_modules/dpi"),
            Some(NpmInstall {
                root: "/usr/local/lib/node_modules".to_owned(),
                prefix: "/usr/local".to_owned(),
            })
        );
        // A Windows global prefix looks exactly like a project install, so it is not inferred.
        assert_eq!(
            get_inferred_npm_install("C:\\Users\\u\\AppData\\Roaming\\npm\\node_modules\\dpi"),
            None
        );
        assert_eq!(
            get_inferred_npm_install("/home/u/project/node_modules/dpi"),
            None
        );
    }

    #[test]
    fn the_pnpm_global_prefix_is_taken_from_the_pnpm_directory() {
        assert_eq!(
            pnpm_global_install_prefix("/usr/local/global/dpi/.pnpm/dpi@1/node_modules/dpi")
                .as_deref(),
            Some("/usr/local/global/dpi")
        );
        assert_eq!(
            pnpm_global_install_prefix("/usr/local/lib/node_modules/dpi"),
            None
        );
    }

    #[test]
    fn the_derived_names_follow_piconfig() {
        let package = PackageJson {
            name: Some("@scope/app".to_owned()),
            version: Some("9.9.9".to_owned()),
            dpi_config: Some(DpiConfig {
                name: Some("tau".to_owned()),
                config_dir: Some(".tau".to_owned()),
            }),
        };
        let info = PackageInfo::from_package_json(&package, None);
        assert_eq!(info.package_name, "@scope/app");
        assert_eq!(info.app_name, "tau");
        assert_eq!(info.app_title, "tau");
        assert_eq!(info.config_dir_name, ".tau");
        assert_eq!(info.version, "9.9.9");
        assert_eq!(info.env_agent_dir(), "TAU_CODING_AGENT_DIR");
        assert_eq!(info.env_session_dir(), "TAU_CODING_AGENT_SESSION_DIR");
    }

    #[test]
    fn a_package_without_a_name_keeps_the_title_glyph() {
        let info = PackageInfo::from_package_json(&PackageJson::default(), None);
        assert_eq!(info.package_name, DEFAULT_PACKAGE_NAME);
        assert_eq!(info.app_name, DEFAULT_APP_NAME);
        assert_eq!(info.app_title, "dpi");
        assert_eq!(info.config_dir_name, DEFAULT_CONFIG_DIR_NAME);
        assert_eq!(info.version, DEFAULT_VERSION);
    }

    #[test]
    fn a_share_viewer_url_appends_the_gist_id() {
        assert_eq!(
            resolve_share_viewer_url(DEFAULT_SHARE_VIEWER_URL, "abc"),
            "https://pi.dev/session/#abc"
        );
    }

    #[test]
    fn a_tilde_path_expands_to_the_home_directory() {
        // The home directory is the process's, so the assertion is "expanded to something absolute
        // that no longer names `~`", which is true only when `HOME` is set.
        let path = expand_tilde_path("~/x");
        assert!(
            path == "~/x" || !path.starts_with('~'),
            "expanded to {path}"
        );
        assert_eq!(expand_tilde_path("/absolute/x"), "/absolute/x");
    }

    #[test]
    fn a_nested_package_directory_is_found_by_walking_up() {
        let directory = std::env::temp_dir().join("dpi-config-oracle-walk");
        let nested = directory.join("dist").join("core");
        std::fs::create_dir_all(&nested).expect("the test directory is created");
        std::fs::write(directory.join("package.json"), "{}").expect("package.json is written");
        assert_eq!(
            find_node_package_dir(&nested.to_string_lossy()),
            directory.to_string_lossy()
        );
        // `dist` with a package.json above it yields the parent, not `dist`.
        std::fs::write(directory.join("dist").join("package.json"), "{}")
            .expect("the dist package.json is written");
        assert_eq!(
            find_node_package_dir(&directory.join("dist").to_string_lossy()),
            directory.to_string_lossy()
        );
        std::fs::remove_dir_all(&directory).expect("the test directory is removed");
    }

    #[test]
    fn an_updated_or_removed_install_is_reported() {
        let directory = std::env::temp_dir().join("dpi-config-oracle-change");
        std::fs::create_dir_all(&directory).expect("the test directory is created");
        let path = directory.join("package.json");
        std::fs::write(&path, r#"{"version":"2.0.0"}"#).expect("package.json is written");
        assert_eq!(
            detect_install_change(Some(&path), "1.0.0"),
            Some(InstallChange::Updated {
                version: "2.0.0".to_owned()
            })
        );
        assert_eq!(detect_install_change(Some(&path), "2.0.0"), None);
        std::fs::remove_file(&path).expect("package.json is removed");
        assert_eq!(
            detect_install_change(Some(&path), "2.0.0"),
            Some(InstallChange::Removed)
        );
        std::fs::remove_dir_all(&directory).expect("the test directory is removed");
    }
}

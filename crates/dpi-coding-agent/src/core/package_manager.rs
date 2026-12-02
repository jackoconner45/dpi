// `core/package-manager.ts`: the configured package sources, what each one contributes, and the
// commands that install, update and remove them.
//
// A package is one of three things: an npm spec (`npm:@scope/name@1.2.3`), a git repository
// (`git:github.com/user/repo`, or any URL `utils/git.ts` recognises), or a local path. Resolving
// walks the settings documents in a fixed order - project before user - collects the files each
// source contributes, and hands back one list per resource type, each entry carrying where it came
// from, whether it is enabled, and the precedence it was given when two entries claimed the same
// path.
//
// ## The two npm packages the original matches with, and what they map to
//
// The original imports `ignore` (gitignore matching) and `minimatch` (glob matching). Neither is a
// Node API: both are documented matching grammars, and a hand-written matcher would be a second
// implementation of them. So the port uses the crates that implement the same grammars:
//
//   * `ignore::gitignore::GitignoreBuilder` for `ignore()`. The original keeps one matcher and adds
//     rules as it descends, prefixing each pattern with the directory it came from; the port keeps
//     one `Gitignore` per directory level in [`IgnoreChain`] and prefixes the patterns the same way,
//     so a deeper `.gitignore` overrides a shallower one exactly as `ignore`'s `add` sequence does.
//   * `globset::Glob` for `minimatch`, built with `literal_separator(true)` (so `*` and `?` do not
//     cross `/`, which is `minimatch`'s default) and `backslash_escape(true)` (so `\` escapes). Both
//     `{a,b}` alternates and `**` are supported, as in `minimatch`.
//
// Two pattern forms the original accepts are not expressible with `globset`, and are **not**
// silently accepted: an extglob group (`@(a|b)`, `+(a|b)`, `!(a|b)`, `*(a|b)`, `?(a|b)`) compiles as a
// literal and therefore matches nothing, and `**` crossing a path segment that starts with `.` is
// accepted where `minimatch`'s `dot: false` would refuse it. [`minimatch`] reproduces `dot: false`
// for the segment-aligned case, which is every case the manager produces itself (directory scans skip
// dot entries, so the matched paths are dot-free); only a user pattern with `**` over a dot segment
// of an absolute path differs. `tests/coding_agent_package_manager.rs` records both the matching and
// the non-matching cases from the original.
//
// `globSync`, which `expandPackageGlob` uses for a manifest entry containing `*` or `?`, is a
// filesystem walk, so [`expand_package_glob`] walks the tree and applies [`minimatch`] to each
// candidate. `globset`'s documented difference - `a/**` does not match `a` itself, where Node's glob
// does - is closed explicitly in that function.
//
// ## Other deviations, each at its call site
//
//   * **Settings are a parameter, not a field.** The resource loader owns the manager and its
//     settings, mutates trust and reloads, then resolves; a Rust struct cannot alias a `SettingsManager`
//     mutably and immutably at once, so every method takes the manager it reads.
//   * **The platform and the home directory are options.** The original reads `process.platform`,
//     `HOME` and `os.homedir()`; a library owns neither, as `utils/paths.rs` already states.
//   * **Concurrency is sequential.** `update()` and `checkForAvailableUpdates()` run four checks at a
//     time. The port runs them in order: results are collected by index and every side effect is a
//     subprocess, so the answer and its order are unchanged, and the wall time is not.
//   * **A command whose stdout a TUI owns is captured and forwarded to stderr.** Node's
//     `stdio: ["ignore", 2, 2]` shares the parent's descriptor 2; Rust cannot hand a child a
//     descriptor it does not own, so the port pipes stdout and writes each chunk through
//     `output_guard::write_stdout`, which routes to stderr while the guard is installed. The bytes and
//     their destination match; the write granularity is per chunk.
//   * **A settings write is flushed immediately.** The original queues a save on a promise; the port
//     calls `SettingsManager::flush`, because nothing else will.
//   * **`markPathIgnoredByCloudSync` is not called.** It shells out to `xattr`/`setfattr` and has no
//     logic of its own; `utils/paths.rs` documents the same omission.
//   * **The npm `semver` rules come from `utils/npm_semver.rs`**, which records them against the real
//     package, rather than from the `semver` crate's different dialect.
//   * **A command that times out is not killed.** The original calls `child.kill()` when the network
//     timeout expires. `spawn_process` owns the `Command` that `kill_on_drop` would have to be set on,
//     so the port drops the wait instead: the error text and the failure are the same, and a `git
//     ls-remote` that outlived its timeout finishes on its own.
//   * **A captured command's tail is stdout followed by stderr.** The original appends both streams to
//     one buffer in arrival order and keeps its last 8000 characters; the port concatenates them, which
//     is the same text unless the two interleave, and keeps the same tail length.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use globset::GlobBuilder;
use ignore::Match;
use ignore::gitignore::{Gitignore, GitignoreBuilder};
use regex_lite::Regex;
use serde_json::Value as Json;
use sha2::{Digest, Sha256};

use crate::child_process::{
    ChildStdio, SpawnOptions, spawn_process, spawn_process_sync, wait_for_child_process,
};
use crate::core::source_info::{
    BUILTIN_PATH_PREFIX, SourceOrigin, SourceScope, get_resource_path_key,
};
use crate::dpi_manifest::{DpiManifest, read_dpi_manifest};
use crate::output_guard;
use crate::settings_manager::{SettingsManager, SettingsScope};
use crate::text::strip_bom;
use crate::utils::git::{GitSource, parse_git_url};
use crate::utils::npm_semver;
use crate::utils::paths::{
    PathInputOptions, PathPlatform, canonicalize_path, get_path_comparison_key, is_local_path,
    normalize_path, paths_equal, resolve_path, sorted_dir_entries,
};

/// How long a network command may run before it is killed and reported.
const NETWORK_TIMEOUT_MS: u64 = 10_000;

/// End of a captured command's output kept for its error message.
const CAPTURED_OUTPUT_TAIL_CHARS: usize = 8000;

/// The original's parallelism for update checks and git updates.
///
/// The port runs those checks in order; see the module header. The value is public so the difference
/// stays documented rather than looking like an oversight.
pub const UPDATE_CHECK_CONCURRENCY: usize = 4;

/// The original's parallelism for git updates, for the same reason as [`UPDATE_CHECK_CONCURRENCY`].
pub const GIT_UPDATE_CONCURRENCY: usize = 4;

/// Output of git, or of ssh run by git, that failed because it could not ask for credentials.
const GIT_PROMPT_FAILURE: &str = r"(?i)terminal prompts disabled|could not read (Username|Password)|Permission denied \(publickey|Host key verification failed|passphrase";

/// What to tell a user whose git could not prompt.
const GIT_CREDENTIALS_HINT: &str = "git cannot ask for a password or passphrase while dpi runs. Set up a git credential helper or an ssh agent, or install the package once from the shell with `dpi install <source>`.";

/// The name `ensureNpmProject` gives the managed `package.json`.
const NPM_PROJECT_NAME: &str = "dpi-extensions";

/// The three ignore files a directory scan honours, in the order their rules are added.
const IGNORE_FILE_NAMES: [&str; 3] = [".gitignore", ".ignore", ".fdignore"];

/// The directory name a scope's project resources live under, from `config.ts`.
pub const CONFIG_DIR_NAME: &str = crate::config::DEFAULT_CONFIG_DIR_NAME;

/// Whether `DPI_OFFLINE` is set; package installs and updates then skip all network access.
#[must_use]
pub fn is_offline_mode_enabled() -> bool {
    let Ok(value) = std::env::var("DPI_OFFLINE") else {
        return false;
    };
    if value.is_empty() {
        return false;
    }
    value == "1" || value.eq_ignore_ascii_case("true") || value.eq_ignore_ascii_case("yes")
}

/// One resource type a package can contribute, in the order the original resolves them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResourceType {
    /// Extension files.
    Extensions,
    /// Skill files.
    Skills,
    /// Prompt templates.
    Prompts,
    /// Theme files.
    Themes,
}

impl ResourceType {
    /// The four types in the original's order, `RESOURCE_TYPES`.
    pub const ALL: [ResourceType; 4] = [
        ResourceType::Extensions,
        ResourceType::Skills,
        ResourceType::Prompts,
        ResourceType::Themes,
    ];

    /// The settings key and convention directory name, which are the same word.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            ResourceType::Extensions => "extensions",
            ResourceType::Skills => "skills",
            ResourceType::Prompts => "prompts",
            ResourceType::Themes => "themes",
        }
    }

    /// Whether a file name is one of this type's files, `FILE_PATTERNS`.
    ///
    /// Extensions accept `.ts` and `.js`; skills and prompts accept `.md`; themes accept `.json`. The
    /// original spells these as `/\.(ts|js)$/` and friends, which is a suffix test.
    #[must_use]
    fn accepts_name(self, name: &str) -> bool {
        match self {
            ResourceType::Extensions => name.ends_with(".ts") || name.ends_with(".js"),
            ResourceType::Skills | ResourceType::Prompts => name.ends_with(".md"),
            ResourceType::Themes => name.ends_with(".json"),
        }
    }
}

/// A scope a package can be installed in.
///
/// The original's `InstalledSourceScope = Exclude<SourceScope, "temporary">`: a temporary source is
/// loaded for one run and has no `dpi update` path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InstalledScope {
    /// The user's own configuration.
    User,
    /// The project's configuration.
    Project,
}

impl InstalledScope {
    /// The wire spelling.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            InstalledScope::User => "user",
            InstalledScope::Project => "project",
        }
    }

    /// The scope as a [`SourceScope`], which is what metadata records.
    #[must_use]
    pub fn as_source_scope(self) -> SourceScope {
        match self {
            InstalledScope::User => SourceScope::User,
            InstalledScope::Project => SourceScope::Project,
        }
    }
}

impl From<SourceScope> for InstalledScope {
    /// Narrows a scope: only [`InstalledScope::User`] and [`InstalledScope::Project`] reach here.
    fn from(scope: SourceScope) -> Self {
        match scope {
            SourceScope::Project => InstalledScope::Project,
            // A temporary scope has no installed path; callers that can see one check first.
            SourceScope::User | SourceScope::Temporary => InstalledScope::User,
        }
    }
}

/// One resolved entry's provenance, `PathMetadata`.
///
/// `package_root` is the installed package's own directory, which the original carries here so a
/// caller can read the package's `package.json`; `baseDir` is what relative paths in the resource
/// resolve against, and the two differ for a resource found through a manifest.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PathMetadata {
    /// The source that loaded the resource: a package spec, `local`, `auto` or `builtin`.
    pub source: String,
    /// Whose configuration it belongs to.
    pub scope: SourceScope,
    /// Whether a package contributed it.
    pub origin: SourceOrigin,
    /// The directory relative paths in it resolve against.
    pub base_dir: Option<String>,
    /// The changelog the package ships, when it ships one.
    pub changelog_path: Option<String>,
    /// The installed package's directory.
    pub package_root: Option<String>,
}

impl PathMetadata {
    /// The metadata `createSourceInfo` reads.
    ///
    /// The same type, because `core/source_info.ts` re-exports this one; the named conversion exists so
    /// a caller states which module it is handing the value to. `create_source_info` copies five of the
    /// six members and drops `packageRoot`, which is why this is not the only path to a `SourceInfo`.
    #[must_use]
    pub fn to_source_info(&self) -> Self {
        self.clone()
    }
}

/// One resolved resource: where it is, whether it is enabled, and where it came from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedResource {
    /// The resource's path.
    pub path: String,
    /// Whether a pattern or an `autoload: false` delta turned it off.
    pub enabled: bool,
    /// Its provenance.
    pub metadata: PathMetadata,
}

/// Everything one resolution pass found, `ResolvedPaths`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ResolvedPaths {
    /// Extension files.
    pub extensions: Vec<ResolvedResource>,
    /// Skill files.
    pub skills: Vec<ResolvedResource>,
    /// Prompt templates.
    pub prompts: Vec<ResolvedResource>,
    /// Theme files.
    pub themes: Vec<ResolvedResource>,
    /// Configured packages that were skipped because installing them failed.
    pub install_failures: Vec<PackageInstallFailure>,
}

/// A configured package that could not be installed while resolving resources.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PackageInstallFailure {
    /// The source that failed.
    pub source: String,
    /// The scope it was configured in.
    pub scope: SourceScope,
    /// The failure's message.
    pub message: String,
}

/// What a caller does about a source that is configured but not installed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MissingSourceAction {
    /// Install it.
    Install,
    /// Skip its resources.
    Skip,
    /// Fail the resolution.
    Error,
}

/// Which half of a progress pair an event is, `ProgressEvent["type"]`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProgressEventKind {
    /// The operation started.
    Start,
    /// An intermediate message or warning.
    Progress,
    /// The operation succeeded.
    Complete,
    /// The operation failed.
    Error,
    /// An outcome outside the pair, such as one changed package after `update()`.
    Result,
}

impl ProgressEventKind {
    /// The wire spelling.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            ProgressEventKind::Start => "start",
            ProgressEventKind::Progress => "progress",
            ProgressEventKind::Complete => "complete",
            ProgressEventKind::Error => "error",
            ProgressEventKind::Result => "result",
        }
    }
}

/// What a progress event is about.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PackageAction {
    /// Installing a package.
    Install,
    /// Removing one.
    Remove,
    /// Updating one.
    Update,
    /// Cloning a git repository.
    Clone,
    /// Pulling one.
    Pull,
}

impl PackageAction {
    /// The wire spelling.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            PackageAction::Install => "install",
            PackageAction::Remove => "remove",
            PackageAction::Update => "update",
            PackageAction::Clone => "clone",
            PackageAction::Pull => "pull",
        }
    }
}

/// One progress event, `ProgressEvent`.
///
/// `start` is followed by exactly one `complete` or `error` for the same source; `progress` carries a
/// warning and `result` an outcome outside that pairing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProgressEvent {
    /// Which half of the pair this is.
    pub kind: ProgressEventKind,
    /// What is being done.
    pub action: PackageAction,
    /// The source it concerns.
    pub source: String,
    /// The line to show, when the event has one.
    pub message: Option<String>,
}

impl ProgressEvent {
    /// A start event.
    #[must_use]
    fn start(action: PackageAction, source: &str, message: String) -> Self {
        Self {
            kind: ProgressEventKind::Start,
            action,
            source: source.to_owned(),
            message: Some(message),
        }
    }

    /// A complete event, which carries no message.
    #[must_use]
    fn complete(action: PackageAction, source: &str) -> Self {
        Self {
            kind: ProgressEventKind::Complete,
            action,
            source: source.to_owned(),
            message: None,
        }
    }

    /// An error event carrying the failure's message.
    #[must_use]
    fn error(action: PackageAction, source: &str, message: String) -> Self {
        Self {
            kind: ProgressEventKind::Error,
            action,
            source: source.to_owned(),
            message: Some(message),
        }
    }

    /// A bare progress or result event.
    #[must_use]
    fn line(kind: ProgressEventKind, action: PackageAction, source: &str, message: String) -> Self {
        Self {
            kind,
            action,
            source: source.to_owned(),
            message: Some(message),
        }
    }
}

/// Where a caller puts progress events.
///
/// The original takes a `(event) => void`; the port takes an `Arc` so the manager can hold one while
/// the caller keeps a handle, and requires `Fn` rather than `FnMut` so emitting needs no exclusive
/// borrow of the manager.
pub type ProgressCallback = Arc<dyn Fn(&ProgressEvent) + Send + Sync>;

/// One package that has an update available, `PackageUpdate`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PackageUpdate {
    /// The configured source.
    pub source: String,
    /// What to show for it: the npm name, or `host/path` for a repository.
    pub display_name: String,
    /// Which kind of source it is.
    pub kind: PackageUpdateType,
    /// The scope it is configured in.
    pub scope: InstalledScope,
}

/// Which kind of source an update concerns.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PackageUpdateType {
    /// An npm package.
    Npm,
    /// A git repository.
    Git,
}

impl PackageUpdateType {
    /// The wire spelling.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            PackageUpdateType::Npm => "npm",
            PackageUpdateType::Git => "git",
        }
    }
}

/// One row of `dpi list`, `ConfiguredPackage`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConfiguredPackage {
    /// The configured source.
    pub source: String,
    /// The scope its entry lives in.
    pub scope: InstalledScope,
    /// Whether it uses the object form with resource patterns.
    pub filtered: bool,
    /// Where it is installed, when it is.
    pub installed_path: Option<String>,
}

/// Where git and npm output goes while packages are installed, updated or refreshed, `PackageCommandOutput`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PackageCommandOutput {
    /// The terminal, live.
    #[default]
    Inherit,
    /// Nothing is written to the terminal and git and ssh never prompt.
    Capture,
}

/// The object form of a package entry: resource patterns, or `autoload: false` for a delta.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PackageFilter {
    /// The source, which the object form carries inside itself.
    pub source: String,
    /// `false` means "start empty and only apply the explicit patterns".
    pub autoload: Option<bool>,
    /// Extension patterns.
    pub extensions: Option<Vec<String>>,
    /// Skill patterns.
    pub skills: Option<Vec<String>>,
    /// Prompt patterns.
    pub prompts: Option<Vec<String>>,
    /// Theme patterns.
    pub themes: Option<Vec<String>>,
}

impl PackageFilter {
    /// The patterns for one resource type, as the original's `filter[resourceType]`.
    #[must_use]
    fn patterns(&self, resource_type: ResourceType) -> Option<&Vec<String>> {
        match resource_type {
            ResourceType::Extensions => self.extensions.as_ref(),
            ResourceType::Skills => self.skills.as_ref(),
            ResourceType::Prompts => self.prompts.as_ref(),
            ResourceType::Themes => self.themes.as_ref(),
        }
    }
}

/// One `packages` entry: a bare source, or a source with resource patterns.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PackageSource {
    /// A bare string, which loads everything the package ships.
    Plain(String),
    /// The object form.
    Filtered(PackageFilter),
}

impl PackageSource {
    /// The source string either form names, `getPackageSourceString`.
    #[must_use]
    pub fn source(&self) -> &str {
        match self {
            PackageSource::Plain(source) => source,
            PackageSource::Filtered(filter) => &filter.source,
        }
    }

    /// The object form's filter, or `None` for a bare string.
    #[must_use]
    pub fn filter(&self) -> Option<&PackageFilter> {
        match self {
            PackageSource::Plain(_) => None,
            PackageSource::Filtered(filter) => Some(filter),
        }
    }

    /// The `JSON.stringify` form a settings document holds.
    #[must_use]
    pub fn to_json(&self) -> Json {
        match self {
            PackageSource::Plain(source) => Json::String(source.clone()),
            PackageSource::Filtered(filter) => {
                let mut object = serde_json::Map::new();
                object.insert("source".to_owned(), Json::String(filter.source.clone()));
                if let Some(autoload) = filter.autoload {
                    object.insert("autoload".to_owned(), Json::Bool(autoload));
                }
                for (key, value) in [
                    ("extensions", &filter.extensions),
                    ("skills", &filter.skills),
                    ("prompts", &filter.prompts),
                    ("themes", &filter.themes),
                ] {
                    if let Some(patterns) = value {
                        object.insert(
                            key.to_owned(),
                            Json::Array(patterns.iter().cloned().map(Json::String).collect()),
                        );
                    }
                }
                Json::Object(object)
            }
        }
    }

    /// Reads one settings entry.
    ///
    /// A settings document is a trust boundary: a value that is neither a string nor an object with a
    /// string `source` is dropped, where the original would carry it into a cast and fail later. A
    /// pattern list that is not an array of strings is dropped the same way, which the original's
    /// schema validation has already refused by the time it reaches the manager.
    #[must_use]
    pub fn from_json(value: &Json) -> Option<Self> {
        match value {
            Json::String(source) => Some(PackageSource::Plain(source.clone())),
            Json::Object(object) => {
                let source = object.get("source")?.as_str()?.to_owned();
                let patterns = |key: &str| -> Option<Vec<String>> {
                    let entries = object.get(key)?.as_array()?;
                    entries
                        .iter()
                        .map(|entry| entry.as_str().map(str::to_owned))
                        .collect()
                };
                Some(PackageSource::Filtered(PackageFilter {
                    source,
                    autoload: object.get("autoload").and_then(Json::as_bool),
                    extensions: patterns("extensions"),
                    skills: patterns("skills"),
                    prompts: patterns("prompts"),
                    themes: patterns("themes"),
                }))
            }
            _ => None,
        }
    }
}

/// What a manager is constructed with, `PackageManagerOptions`.
#[derive(Clone, Debug)]
pub struct PackageManagerOptions {
    /// The working tree the project's settings and packages belong to.
    pub cwd: String,
    /// The user's agent directory.
    pub agent_dir: String,
    /// Where command output goes. Default: [`PackageCommandOutput::Inherit`].
    pub command_output: PackageCommandOutput,
    /// Names of built-in extensions, resolved as `builtin:<name>` extension resources.
    pub builtin_extensions: Vec<String>,
    /// The home directory `~` expands to. `None` reads `HOME`.
    pub home_dir: Option<String>,
    /// The path rules path comparison uses.
    pub platform: PathPlatform,
}

impl PackageManagerOptions {
    /// The options the original's constructor requires, with its defaults for the rest.
    #[must_use]
    pub fn new(cwd: impl Into<String>, agent_dir: impl Into<String>) -> Self {
        Self {
            cwd: cwd.into(),
            agent_dir: agent_dir.into(),
            command_output: PackageCommandOutput::Inherit,
            builtin_extensions: Vec::new(),
            home_dir: None,
            platform: crate::utils::paths::host_path_platform(),
        }
    }
}

/// `resolveExtensionSources`'s options: which scope the given sources are loaded in.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ResolveExtensionSourcesOptions {
    /// `-l`: a project source.
    pub local: bool,
    /// `-e`: a source loaded for this run only.
    pub temporary: bool,
}

impl ResolveExtensionSourcesOptions {
    /// The scope the options select: temporary, then project, then user.
    #[must_use]
    fn scope(self) -> SourceScope {
        if self.temporary {
            SourceScope::Temporary
        } else if self.local {
            SourceScope::Project
        } else {
            SourceScope::User
        }
    }
}

/// A parsed npm source.
#[derive(Clone, Debug, PartialEq, Eq)]
struct NpmSource {
    /// The spec as configured, without the `npm:` prefix.
    spec: String,
    /// The package name the spec names.
    name: String,
    /// The version, when the spec pinned one.
    version: Option<String>,
    /// The range the version names, when it names a valid one.
    range: Option<String>,
    /// Whether the version is an exact version.
    pinned: bool,
}

/// A local source: anything that is neither npm nor a git URL.
#[derive(Clone, Debug, PartialEq, Eq)]
struct LocalSource {
    /// The path as configured.
    path: String,
}

/// A source before it is resolved, `ParsedSource`.
#[derive(Clone, Debug, PartialEq, Eq)]
enum ParsedSource {
    /// An npm package.
    Npm(NpmSource),
    /// A git repository.
    Git(GitSource),
    /// A local path.
    Local(LocalSource),
}

impl ParsedSource {
    /// The identity a configured source is matched by, `getPackageIdentity`.
    ///
    /// A git identity is `host/path`, so an SSH URL and an HTTPS URL for the same repository compare
    /// equal. A local identity is the resolved path under the scope's base directory, or under `cwd`
    /// when no scope is given.
    fn identity(&self, manager: &DefaultPackageManager, scope: Option<SourceScope>) -> String {
        match self {
            ParsedSource::Npm(npm) => format!("npm:{}", npm.name),
            ParsedSource::Git(git) => format!("git:{}/{}", git.host, git.path),
            ParsedSource::Local(local) => {
                let resolved = match scope {
                    Some(scope) => {
                        let base = manager.base_dir_for_scope(scope);
                        manager.resolve_path_from_base(&local.path, &base)
                    }
                    None => manager.resolve_path(&local.path),
                };
                format!(
                    "local:{}",
                    get_path_comparison_key(&resolved, manager.platform)
                )
            }
        }
    }
}

/// One configured source and the scope its entry lives in.
#[derive(Clone, Debug)]
struct ScopedPackage {
    source: PackageSource,
    scope: SourceScope,
}

/// One update target: a configured source and its scope.
#[derive(Clone, Debug)]
struct ConfiguredUpdateSource {
    source: String,
    scope: InstalledScope,
}

/// An npm update candidate, with what the registry lookup found.
#[derive(Clone, Debug)]
struct NpmUpdateTarget {
    source: String,
    scope: InstalledScope,
    parsed: NpmSource,
    /// Version installed before the update, if any.
    installed_version: Option<String>,
    /// Newer version reported by the registry, if the lookup succeeded.
    target_version: Option<String>,
}

/// A configured package that was updated, and the version or commit on each side.
#[derive(Clone, Debug)]
struct UpdatedPackage {
    source: String,
    scope: InstalledScope,
    kind: PackageUpdateType,
    /// npm version or git commit before the update.
    from: Option<String>,
    /// npm version or git commit after the update.
    to: Option<String>,
}

/// One resource entry in the accumulator.
#[derive(Clone, Debug)]
struct AccumulatedResource {
    metadata: PathMetadata,
    enabled: bool,
}

/// A map that keeps insertion order, which is what the original's `Map` does.
///
/// Order decides which entry survives a duplicate path (`addResource` keeps the first) and how ties in
/// the precedence sort are ordered, so a `BTreeMap` would silently reorder them.
#[derive(Clone, Debug, Default)]
struct ResourceMap {
    entries: Vec<(String, AccumulatedResource)>,
    present: std::collections::HashSet<String>,
}

impl ResourceMap {
    /// Adds `path` unless it is already present, `addResource`'s first-wins rule.
    fn insert(&mut self, path: &str, metadata: &PathMetadata, enabled: bool) {
        if path.is_empty() || !self.present.insert(path.to_owned()) {
            return;
        }
        self.entries.push((
            path.to_owned(),
            AccumulatedResource {
                metadata: metadata.clone(),
                enabled,
            },
        ));
    }
}

/// The four maps one resolution pass fills, `ResourceAccumulator`.
#[derive(Clone, Debug, Default)]
struct ResourceAccumulator {
    extensions: ResourceMap,
    skills: ResourceMap,
    prompts: ResourceMap,
    themes: ResourceMap,
}

impl ResourceAccumulator {
    /// The map for one resource type.
    fn target(&mut self, resource_type: ResourceType) -> &mut ResourceMap {
        match resource_type {
            ResourceType::Extensions => &mut self.extensions,
            ResourceType::Skills => &mut self.skills,
            ResourceType::Prompts => &mut self.prompts,
            ResourceType::Themes => &mut self.themes,
        }
    }
}

/// The numeric precedence a resolved resource is sorted by, `resourcePrecedenceRank`.
///
/// Lower is higher precedence, so a "first wins" collision resolution picks the right entry:
///
/// ```text
/// 0  project + settings entry (source: "local", scope: "project")
/// 1  project + auto-discovered (source: "auto", scope: "project")
/// 2  user + settings entry (source: "local", scope: "user")
/// 3  user + auto-discovered (source: "auto", scope: "user")
/// 4  package resource (origin: "package")
/// 5  built-in extension
/// ```
#[must_use]
pub fn resource_precedence_rank(metadata: &PathMetadata) -> u8 {
    // Built-in extensions load after file and package extensions, whichever scope enables them.
    if metadata.source == "builtin" {
        return 5;
    }
    if metadata.origin == SourceOrigin::Package {
        return 4;
    }
    let scope_base = if metadata.scope == SourceScope::Project {
        0
    } else {
        2
    };
    scope_base + u8::from(metadata.source != "local")
}

/// How a skills directory is scanned: `dpi` finds root markdown too, `agents` does not.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SkillDiscoveryMode {
    /// A `dpi` skills directory: markdown at the root is a skill.
    Dpi,
    /// An `.agents/skills` directory: only the subdirectories hold skills.
    Agents,
}

/// The ignore rules one directory scan has accumulated, one matcher per directory level.
///
/// The original keeps a single matcher and adds rules as it descends, prefixing each pattern with the
/// directory it came from. A `Gitignore` is immutable once built, so the port keeps one per level and
/// consults them deepest-first: a deeper file's rule wins over a shallower one, which is the order the
/// original's `add` sequence produces.
#[derive(Clone, Debug, Default)]
struct IgnoreChain {
    levels: Vec<Gitignore>,
}

impl IgnoreChain {
    /// Adds the ignore files of `dir`, re-anchored to `root`.
    ///
    /// A pattern in `root/sub/.gitignore` is added as `sub/<pattern>`, which is what
    /// `prefixIgnorePattern` produces, and every matcher is built with an empty root so the paths it
    /// is asked about are the same root-relative ones the original passes.
    fn add_dir(&mut self, dir: &str, root: &str) {
        let relative_dir = relative_path(root, dir);
        let prefix = if relative_dir.is_empty() {
            String::new()
        } else {
            format!("{}/", to_posix_path(&relative_dir))
        };
        let mut builder = GitignoreBuilder::new("");
        let mut added = false;
        for name in IGNORE_FILE_NAMES {
            let Ok(content) = std::fs::read_to_string(Path::new(dir).join(name)) else {
                continue;
            };
            // `content.split(/\r?\n/)`, without the regex: `\n` separates and a trailing `\r` goes.
            for line in content.split('\n') {
                let line = line.strip_suffix('\r').unwrap_or(line);
                if let Some(pattern) = prefix_ignore_pattern(line, &prefix) {
                    // A pattern neither dialect can compile is dropped rather than failing the scan;
                    // the original's `add` would keep it and throw when it was first matched.
                    let _ = builder.add_line(None, &pattern);
                    added = true;
                }
            }
        }
        if added {
            if let Ok(matcher) = builder.build() {
                self.levels.push(matcher);
            }
        }
    }

    /// The decision the deepest matcher that has an opinion makes, `ignore`'s last-rule-wins.
    fn decision(&self, path: &str, is_dir: bool) -> Option<bool> {
        for matcher in self.levels.iter().rev() {
            match matcher.matched(path, is_dir) {
                Match::None => continue,
                Match::Ignore(_) => return Some(true),
                Match::Whitelist(_) => return Some(false),
            }
        }
        None
    }

    /// Whether `rel_path` is ignored, which is `ignore`'s `ignores()`.
    ///
    /// A file inside an ignored directory is ignored and cannot be re-included, which git documents
    /// and the original implements by checking each parent before the path itself.
    fn ignores(&self, rel_path: &str, is_dir: bool) -> bool {
        if self.levels.is_empty() {
            return false;
        }
        let segments: Vec<&str> = rel_path
            .split('/')
            .filter(|part| !part.is_empty())
            .collect();
        let mut prefix = String::new();
        for (index, segment) in segments.iter().enumerate() {
            if !prefix.is_empty() {
                prefix.push('/');
            }
            prefix.push_str(segment);
            let last = index + 1 == segments.len();
            if let Some(ignored) = self.decision(&prefix, if last { is_dir } else { true }) {
                if ignored {
                    return true;
                }
            }
        }
        false
    }
}

/// `getExtensionTempFolder`: the directory temporary package checkouts live in, created `0o700`.
///
/// # Errors
///
/// Whatever creating or chmodding the directory reports.
pub fn get_extension_temp_folder(agent_dir: &str) -> std::io::Result<String> {
    let folder = Path::new(agent_dir).join("tmp").join("extensions");
    std::fs::create_dir_all(&folder)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(folder.to_string_lossy().into_owned())
}

/// `prefixIgnorePattern`: one ignore-file line, re-anchored to the directory it was read in.
///
/// `None` for a blank line and for a comment. A `\#` or `\!` line is kept but unescaped by exactly one
/// backslash, which is the original's own rule and not quite git's: git keeps the escape, and
/// `ignore`'s `add_line` would then treat `\#` as the literal `#`. Both spellings mean "a pattern,
/// not a comment", so the decision is the same.
fn prefix_ignore_pattern(line: &str, prefix: &str) -> Option<String> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.starts_with('#') && !trimmed.starts_with("\\#") {
        return None;
    }

    let mut pattern = line;
    let mut negated = false;
    if let Some(rest) = pattern.strip_prefix('!') {
        negated = true;
        pattern = rest;
    } else if let Some(rest) = pattern.strip_prefix("\\!") {
        pattern = rest;
    }
    if let Some(rest) = pattern.strip_prefix('/') {
        pattern = rest;
    }

    let prefixed = format!("{prefix}{pattern}");
    Some(if negated {
        format!("!{prefixed}")
    } else {
        prefixed
    })
}

/// `isPattern`: whether an entry is a glob or an override rather than a plain path.
fn is_pattern(entry: &str) -> bool {
    entry.starts_with('!')
        || entry.starts_with('+')
        || entry.starts_with('-')
        || entry.contains('*')
        || entry.contains('?')
}

/// `isOverridePattern`: whether an entry carries a `!`, `+` or `-` prefix.
fn is_override_pattern(entry: &str) -> bool {
    entry.starts_with('!') || entry.starts_with('+') || entry.starts_with('-')
}

/// `hasGlobPattern`: whether an entry names a pattern rather than a path.
fn has_glob_pattern(entry: &str) -> bool {
    entry.contains('*') || entry.contains('?')
}

/// `toPosixPath`: the platform's separators as `/`.
///
/// Only Windows has anything to convert: `node:path.relative` returns `\`-separated paths there, and a
/// backslash inside a posix path is a legal file-name character that must survive.
fn to_posix_path(path: &str) -> String {
    if cfg!(windows) {
        path.replace('\\', "/")
    } else {
        path.to_owned()
    }
}

/// `node:path.relative`: the path from `from` to `to`, empty when they are equal.
fn relative_path(from: &str, to: &str) -> String {
    let from_path = Path::new(from);
    let to_path = Path::new(to);
    if let Ok(stripped) = to_path.strip_prefix(from_path) {
        return stripped.to_string_lossy().into_owned();
    }
    // Two absolute paths with nothing in common still share their root, so the answer is the `..`
    // chain followed by `to` - which is what `node:path.relative` computes component by component.
    let from_components: Vec<std::path::Component<'_>> = from_path.components().collect();
    let to_components: Vec<std::path::Component<'_>> = to_path.components().collect();
    let mut shared = 0;
    while shared < from_components.len()
        && shared < to_components.len()
        && from_components[shared] == to_components[shared]
    {
        shared += 1;
    }
    let mut relative = PathBuf::new();
    for _ in shared..from_components.len() {
        relative.push("..");
    }
    for component in &to_components[shared..] {
        relative.push(component.as_os_str());
    }
    relative.to_string_lossy().into_owned()
}

/// `node:path.basename`.
fn basename(path: &str) -> String {
    Path::new(path)
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.to_owned())
}

/// `node:path.dirname`.
fn dirname(path: &str) -> String {
    match Path::new(path).parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.to_string_lossy().into_owned(),
        None if Path::new(path).is_absolute() => path.to_owned(),
        _ => ".".to_owned(),
    }
}

/// `node:path.join` for the two or three segments this module joins.
fn join(first: &str, then: &str) -> String {
    Path::new(first).join(then).to_string_lossy().into_owned()
}

/// `minimatch(path, pattern)`: whether a path matches one glob pattern.
///
/// `globset` carries the grammar - `*`, `?`, `{a,b}`, `[a-z]`, `**` and backslash escapes - and the two
/// options `minimatch` defaults to that `globset` does not: `*` and `?` stop at a separator
/// (`literal_separator`), and a wildcard segment does not match one that starts with `.`
/// ([`dot_rule_allows`]). The forms `globset` cannot express are named in the module header.
#[must_use]
fn minimatch(path: &str, pattern: &str) -> bool {
    let Ok(glob) = GlobBuilder::new(pattern)
        .literal_separator(true)
        .backslash_escape(true)
        .build()
    else {
        // `minimatch` answers false for the patterns it cannot compile, and so does this.
        return false;
    };
    glob.compile_matcher().is_match(path) && dot_rule_allows(path, pattern)
}

/// `minimatch`'s `dot: false`: a wildcard segment never matches one that starts with `.`.
///
/// Applied only where the pattern aligns segment for segment with the path, and not at all when the
/// pattern contains `**` or a brace group. The paths the manager itself matches are produced by
/// directory scans that skip dot entries, so the aligned case is the whole of its own use; a `**` over
/// a dot segment of a user's absolute pattern is the gap the module header names.
fn dot_rule_allows(path: &str, pattern: &str) -> bool {
    if pattern.contains("**") || pattern.contains('{') {
        return true;
    }
    let pattern_segments: Vec<&str> = pattern.split('/').collect();
    let path_segments: Vec<&str> = path.split('/').collect();
    if pattern_segments.len() != path_segments.len() {
        return true;
    }
    pattern_segments
        .iter()
        .zip(path_segments.iter())
        .all(|(pattern_segment, path_segment)| {
            !path_segment.starts_with('.') || pattern_segment.starts_with('.')
        })
}

/// `matchesAnyPattern`: whether a file matches any of these glob patterns.
///
/// A `SKILL.md` is matched by its parent directory's names too, so `skills/my-skill` names the skill a
/// user sees rather than the file inside it.
fn matches_any_pattern(file_path: &str, patterns: &[String], base_dir: &str) -> bool {
    let rel = to_posix_path(&relative_path(base_dir, file_path));
    let name = basename(file_path);
    let file_path_posix = to_posix_path(file_path);
    let is_skill_file = name == "SKILL.md";
    let parent_dir = if is_skill_file {
        Some(dirname(file_path))
    } else {
        None
    };
    let parent_rel = parent_dir
        .as_ref()
        .map(|parent| to_posix_path(&relative_path(base_dir, parent)));
    let parent_name = parent_dir.as_deref().map(basename);
    let parent_dir_posix = parent_dir.as_deref().map(to_posix_path);

    patterns.iter().any(|pattern| {
        let normalized = to_posix_path(&normalize_path(pattern, &PathInputOptions::default()));
        if minimatch(&rel, &normalized)
            || minimatch(&name, &normalized)
            || minimatch(&file_path_posix, &normalized)
        {
            return true;
        }
        if !is_skill_file {
            return false;
        }
        let candidates = [
            parent_rel.clone().unwrap_or_default(),
            parent_name.clone().unwrap_or_default(),
            parent_dir_posix.clone().unwrap_or_default(),
        ];
        candidates
            .iter()
            .any(|candidate| minimatch(candidate, &normalized))
    })
}

/// `normalizeExactPattern`: an exact override's path in the form paths compare in.
///
/// A `./` or `.\` prefix is dropped first, which is why it is *not* a call to `normalizePath`: that
/// function keeps `./`.
fn normalize_exact_pattern(pattern: &str) -> String {
    let normalized = pattern
        .strip_prefix("./")
        .or_else(|| pattern.strip_prefix(".\\"))
        .unwrap_or(pattern);
    to_posix_path(&normalize_path(normalized, &PathInputOptions::default()))
}

/// `matchesAnyExactPattern`: whether a file *is* one of these exact paths.
///
/// Exact patterns are compared as strings rather than matched as globs, because `+` and `-` name the
/// file a user pointed at; a `SKILL.md` is also named by its parent directory.
fn matches_any_exact_pattern(file_path: &str, patterns: &[String], base_dir: &str) -> bool {
    if patterns.is_empty() {
        return false;
    }
    let rel = to_posix_path(&relative_path(base_dir, file_path));
    let name = basename(file_path);
    let file_path_posix = to_posix_path(file_path);
    let is_skill_file = name == "SKILL.md";
    let parent_dir = if is_skill_file {
        Some(dirname(file_path))
    } else {
        None
    };
    let parent_rel = parent_dir
        .as_ref()
        .map(|parent| to_posix_path(&relative_path(base_dir, parent)));
    let parent_dir_posix = parent_dir.as_deref().map(to_posix_path);

    patterns.iter().any(|pattern| {
        let normalized = normalize_exact_pattern(pattern);
        if normalized == rel || normalized == file_path_posix {
            return true;
        }
        if !is_skill_file {
            return false;
        }
        Some(&normalized) == parent_rel.as_ref() || Some(&normalized) == parent_dir_posix.as_ref()
    })
}

/// `getOverridePatterns`: the `!`, `+` and `-` entries of a list.
fn get_override_patterns(entries: &[String]) -> Vec<String> {
    entries
        .iter()
        .filter(|entry| is_override_pattern(entry))
        .cloned()
        .collect()
}

/// `isEnabledByOverrides`: whether an auto-discovered resource survives the scope's override list.
///
/// A `!pattern` excludes a match, a `+path` forces an exact path back in, and a `-path` forces an exact
/// path out, in that order.
fn is_enabled_by_overrides(file_path: &str, patterns: &[String], base_dir: &str) -> bool {
    let overrides = get_override_patterns(patterns);
    let strip = |prefix: char| -> Vec<String> {
        overrides
            .iter()
            .filter(|pattern| pattern.starts_with(prefix))
            .map(|pattern| pattern[1..].to_owned())
            .collect()
    };
    let excludes = strip('!');
    let force_includes = strip('+');
    let force_excludes = strip('-');

    let mut enabled = true;
    if !excludes.is_empty() && matches_any_pattern(file_path, &excludes, base_dir) {
        enabled = false;
    }
    if !force_includes.is_empty() && matches_any_exact_pattern(file_path, &force_includes, base_dir)
    {
        enabled = true;
    }
    if !force_excludes.is_empty() && matches_any_exact_pattern(file_path, &force_excludes, base_dir)
    {
        enabled = false;
    }
    enabled
}

/// `applyPatterns`: which paths a pattern list enables, in the order they were given.
///
/// A plain pattern includes, `!pattern` excludes, `+path` force-includes an exact path and `-path`
/// force-excludes one, and the four steps run in that order so a later step can undo an earlier one.
#[must_use]
pub fn apply_patterns(all_paths: &[String], patterns: &[String], base_dir: &str) -> Vec<String> {
    let mut includes: Vec<String> = Vec::new();
    let mut excludes: Vec<String> = Vec::new();
    let mut force_includes: Vec<String> = Vec::new();
    let mut force_excludes: Vec<String> = Vec::new();
    for pattern in patterns {
        if let Some(rest) = pattern.strip_prefix('+') {
            force_includes.push(rest.to_owned());
        } else if let Some(rest) = pattern.strip_prefix('-') {
            force_excludes.push(rest.to_owned());
        } else if let Some(rest) = pattern.strip_prefix('!') {
            excludes.push(rest.to_owned());
        } else {
            includes.push(pattern.clone());
        }
    }

    let mut result: Vec<String> = if includes.is_empty() {
        all_paths.to_vec()
    } else {
        all_paths
            .iter()
            .filter(|path| matches_any_pattern(path, &includes, base_dir))
            .cloned()
            .collect()
    };
    if !excludes.is_empty() {
        result.retain(|path| !matches_any_pattern(path, &excludes, base_dir));
    }
    if !force_includes.is_empty() {
        for path in all_paths {
            if !result.contains(path) && matches_any_exact_pattern(path, &force_includes, base_dir)
            {
                result.push(path.clone());
            }
        }
    }
    if !force_excludes.is_empty() {
        result.retain(|path| !matches_any_exact_pattern(path, &force_excludes, base_dir));
    }
    result
}

/// `applyAutoloadDisabledPatterns`: the explicit states a delta's pattern list gives paths.
///
/// Each pattern's own prefix decides the state: `-` and `!` disable, a bare pattern or `+` enables, and
/// `+`/`-` are compared exactly while a bare pattern or `!` is matched as a glob. A later pattern
/// overwrites an earlier one for the same path, which is what the original's `Map.set` does.
fn apply_autoload_disabled_patterns(
    all_paths: &[String],
    patterns: &[String],
    base_dir: &str,
) -> Vec<(String, bool)> {
    let mut result: Vec<(String, bool)> = Vec::new();
    let mut set = |path: &str, enabled: bool| {
        if let Some(entry) = result.iter_mut().find(|(existing, _)| existing == path) {
            entry.1 = enabled;
        } else {
            result.push((path.to_owned(), enabled));
        }
    };
    for pattern in patterns {
        let exact = pattern.starts_with('+') || pattern.starts_with('-');
        let target = if exact || pattern.starts_with('!') {
            &pattern[1..]
        } else {
            pattern.as_str()
        };
        let enabled = !pattern.starts_with('-') && !pattern.starts_with('!');
        for path in all_paths {
            let matched = if exact {
                matches_any_exact_pattern(path, &[target.to_owned()], base_dir)
            } else {
                matches_any_pattern(path, &[target.to_owned()], base_dir)
            };
            if matched {
                set(path, enabled);
            }
        }
    }
    result
}

/// `expandPackageGlob`: the paths under `root` a manifest entry's glob names.
///
/// Node's `globSync` walks the tree, so this does too and applies [`minimatch`] to each candidate. Two
/// of its behaviours are reproduced explicitly: a `**` at the end of a pattern matches the directory
/// before it (`sub/**` names `sub` as well as its contents), which `globset` documents that it does
/// not, and a match with a `.`-prefixed segment is dropped even when the pattern named it literally,
/// which is the original's post-filter.
fn expand_package_glob(pattern: &str, root: &str) -> Vec<String> {
    let mut candidates: Vec<(String, bool)> = vec![(".".to_owned(), true)];
    collect_glob_candidates(root, root, &mut candidates);

    let mut matches: Vec<String> = Vec::new();
    for (relative, _) in &candidates {
        let matched = minimatch(relative, pattern)
            || pattern
                .strip_suffix("/**")
                .is_some_and(|prefix| prefix == relative);
        if !matched {
            continue;
        }
        let resolved = if relative == "." {
            resolve_path(root, root, &PathInputOptions::default())
        } else {
            resolve_path(relative, root, &PathInputOptions::default())
        };
        let keeps = relative_path(root, &resolved)
            .split('/')
            .all(|segment| segment == ".." || !segment.starts_with('.'));
        if keeps {
            matches.push(resolved);
        }
    }
    matches.sort();
    matches
}

/// Collects every path under `dir` as a root-relative posix path, without following symlinks.
fn collect_glob_candidates(root: &str, dir: &str, out: &mut Vec<(String, bool)>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        let relative = to_posix_path(&relative_path(root, &path.to_string_lossy()));
        let is_dir = file_type.is_dir();
        out.push((relative, is_dir));
        // A symlinked directory is not descended into: `globSync` does not follow one either, and
        // following it would let a loop run forever.
        if is_dir {
            collect_glob_candidates(root, &path.to_string_lossy(), out);
        }
    }
}

/// `splitPatterns`: the plain entries and the pattern entries of a list.
fn split_patterns(entries: &[String]) -> (Vec<String>, Vec<String>) {
    let mut plain: Vec<String> = Vec::new();
    let mut patterns: Vec<String> = Vec::new();
    for entry in entries {
        if is_pattern(entry) {
            patterns.push(entry.clone());
        } else {
            plain.push(entry.clone());
        }
    }
    (plain, patterns)
}

/// `collectFiles`: every file of one resource type under `dir`, honouring the ignore files.
///
/// Dot entries and `node_modules` are skipped by name, a symlink is classified by its target, and the
/// ignore rules of the directories walked so far apply.
fn collect_files(
    dir: &str,
    resource_type: ResourceType,
    skip_node_modules: bool,
    chain: Option<IgnoreChain>,
    root_dir: Option<&str>,
) -> Vec<String> {
    let mut files: Vec<String> = Vec::new();
    if !Path::new(dir).exists() {
        return files;
    }

    let root = root_dir.unwrap_or(dir).to_owned();
    let mut chain = chain.unwrap_or_default();
    chain.add_dir(dir, &root);

    let Ok(entries) = sorted_dir_entries(Path::new(dir)) else {
        return files;
    };
    // `readdirSync` order is byte-sorted names, and the order decides which of two package resources of
    // the same name is loaded first, so it is kept sorted.
    for (name, file_type) in entries {
        if name.starts_with('.') {
            continue;
        }
        if skip_node_modules && name == "node_modules" {
            continue;
        }
        let full_path = join(dir, &name);
        let Some((is_dir, is_file)) = entry_kind(&full_path, &file_type) else {
            continue;
        };

        let rel_path = to_posix_path(&relative_path(&root, &full_path));
        let ignore_path = if is_dir {
            format!("{rel_path}/")
        } else {
            rel_path.clone()
        };
        if chain.ignores(&ignore_path, is_dir) {
            continue;
        }

        if is_dir {
            files.extend(collect_files(
                &full_path,
                resource_type,
                skip_node_modules,
                Some(chain.clone()),
                Some(&root),
            ));
        } else if is_file && resource_type.accepts_name(&name) {
            files.push(full_path);
        }
    }
    files
}

/// One directory entry's `(is_dir, is_file)`, following a symlink to its target.
///
/// `None` when a symlink cannot be resolved, which is the original's `continue`.
fn entry_kind(path: &str, file_type: &std::fs::FileType) -> Option<(bool, bool)> {
    if file_type.is_symlink() {
        let metadata = std::fs::metadata(path).ok()?;
        return Some((metadata.is_dir(), metadata.is_file()));
    }
    Some((file_type.is_dir(), file_type.is_file()))
}

/// `collectSkillEntries`: the skills under `dir`, in the order the scan finds them.
///
/// A directory holding a `SKILL.md` is a skill and the recursion stops there. In `dpi` mode markdown at
/// the scanned root is a skill too; in `agents` mode only subdirectories hold skills.
fn collect_skill_entries(
    dir: &str,
    mode: SkillDiscoveryMode,
    chain: Option<IgnoreChain>,
    root_dir: Option<&str>,
) -> Vec<String> {
    let mut entries_out: Vec<String> = Vec::new();
    if !Path::new(dir).exists() {
        return entries_out;
    }

    let root = root_dir.unwrap_or(dir).to_owned();
    let mut chain = chain.unwrap_or_default();
    chain.add_dir(dir, &root);

    // `readdirSync` order is byte-sorted names: the skill list feeds the prompt and package discovery.
    let Ok(dir_entries) = sorted_dir_entries(Path::new(dir)) else {
        return entries_out;
    };

    for (name, file_type) in &dir_entries {
        if name != "SKILL.md" {
            continue;
        }
        let full_path = join(dir, "SKILL.md");
        let Some((_, is_file)) = entry_kind(&full_path, file_type) else {
            continue;
        };
        let rel_path = to_posix_path(&relative_path(&root, &full_path));
        if is_file && !chain.ignores(&rel_path, false) {
            entries_out.push(full_path);
            return entries_out;
        }
    }

    for (name, file_type) in &dir_entries {
        if name.starts_with('.') {
            continue;
        }
        if name == "node_modules" {
            continue;
        }
        let full_path = join(dir, name);
        let Some((is_dir, is_file)) = entry_kind(&full_path, file_type) else {
            continue;
        };

        let rel_path = to_posix_path(&relative_path(&root, &full_path));
        let mode_wants_markdown = match mode {
            SkillDiscoveryMode::Dpi => dir == root,
            SkillDiscoveryMode::Agents => dir != root,
        };
        let should_include_markdown_file = is_file
            && name.ends_with(".md")
            && !chain.ignores(&rel_path, false)
            && mode_wants_markdown;
        if should_include_markdown_file {
            entries_out.push(full_path);
            continue;
        }

        if !is_dir {
            continue;
        }
        if chain.ignores(&format!("{rel_path}/"), true) {
            continue;
        }
        entries_out.extend(collect_skill_entries(
            &full_path,
            mode,
            Some(chain.clone()),
            Some(&root),
        ));
    }

    entries_out
}

/// `collectAutoSkillEntries`: a skills directory scanned in `dpi` mode.
fn collect_auto_skill_entries(dir: &str, mode: SkillDiscoveryMode) -> Vec<String> {
    collect_skill_entries(dir, mode, None, None)
}

/// `findGitRepoRoot`: the nearest ancestor of `start_dir` that holds a `.git` entry.
fn find_git_repo_root(start_dir: &str) -> Option<String> {
    let mut dir = resolve_path(start_dir, start_dir, &PathInputOptions::default());
    loop {
        if Path::new(&dir).join(".git").exists() {
            return Some(dir);
        }
        let parent = dirname(&dir);
        if parent == dir {
            return None;
        }
        dir = parent;
    }
}

/// `collectAncestorAgentsSkillDirs`: every `.agents/skills` from `start_dir` up to its git root.
///
/// Without a repository the walk goes to the filesystem root, which is the original's rule: a project
/// that is not in git still reads the `.agents` directories above it.
fn collect_ancestor_agents_skill_dirs(start_dir: &str) -> Vec<String> {
    let mut skill_dirs: Vec<String> = Vec::new();
    let resolved_start_dir = resolve_path(start_dir, start_dir, &PathInputOptions::default());
    let git_repo_root = find_git_repo_root(&resolved_start_dir);

    let mut dir = resolved_start_dir;
    loop {
        skill_dirs.push(
            Path::new(&dir)
                .join(".agents")
                .join("skills")
                .to_string_lossy()
                .into_owned(),
        );
        if git_repo_root.as_ref() == Some(&dir) {
            break;
        }
        let parent = dirname(&dir);
        if parent == dir {
            break;
        }
        dir = parent;
    }
    skill_dirs
}

/// `collectAutoPromptEntries`: the markdown files directly in a prompts directory.
fn collect_auto_prompt_entries(dir: &str) -> Vec<String> {
    collect_flat_entries(dir, ResourceType::Prompts)
}

/// `collectAutoThemeEntries`: the JSON files directly in a themes directory.
fn collect_auto_theme_entries(dir: &str) -> Vec<String> {
    collect_flat_entries(dir, ResourceType::Themes)
}

/// The one-directory scan prompts and themes share: dot entries, `node_modules` and ignore rules are
/// honoured, and a symlink is classified by its target.
fn collect_flat_entries(dir: &str, resource_type: ResourceType) -> Vec<String> {
    let mut entries_out: Vec<String> = Vec::new();
    if !Path::new(dir).exists() {
        return entries_out;
    }
    let mut chain = IgnoreChain::default();
    chain.add_dir(dir, dir);

    let Ok(entries) = sorted_dir_entries(Path::new(dir)) else {
        return entries_out;
    };
    for (name, file_type) in entries {
        if name.starts_with('.') || name == "node_modules" {
            continue;
        }
        let full_path = join(dir, &name);
        let Some((_, is_file)) = entry_kind(&full_path, &file_type) else {
            continue;
        };
        let rel_path = to_posix_path(&relative_path(dir, &full_path));
        if chain.ignores(&rel_path, false) {
            continue;
        }
        if is_file && resource_type.accepts_name(&name) {
            entries_out.push(full_path);
        }
    }
    entries_out
}

/// `resolveExtensionEntries`: the extension entry points a directory declares.
///
/// A `package.json` with `pi.extensions` wins, then `index.ts`, then `index.js`; `None` means the
/// directory declares nothing and its contents are discovered instead.
fn resolve_extension_entries(dir: &str) -> Option<Vec<String>> {
    let package_json_path = join(dir, "package.json");
    if Path::new(&package_json_path).exists() {
        if let Some(manifest) = read_dpi_manifest(Path::new(&package_json_path)) {
            if let Some(extensions) = &manifest.extensions {
                if !extensions.is_empty() {
                    let entries: Vec<String> = extensions
                        .iter()
                        .map(|extension| resolve_path(extension, dir, &PathInputOptions::default()))
                        .filter(|resolved| Path::new(resolved).exists())
                        .collect();
                    if !entries.is_empty() {
                        return Some(entries);
                    }
                }
            }
        }
    }

    let index_ts = join(dir, "index.ts");
    if Path::new(&index_ts).exists() {
        return Some(vec![index_ts]);
    }
    let index_js = join(dir, "index.js");
    if Path::new(&index_js).exists() {
        return Some(vec![index_js]);
    }
    None
}

/// `collectAutoExtensionEntries`: the extensions an extensions directory holds.
///
/// A directory that declares its own entry points is one extension; otherwise every `.ts`/`.js` file is
/// one, and every subdirectory is resolved the same way.
fn collect_auto_extension_entries(dir: &str) -> Vec<String> {
    let mut entries_out: Vec<String> = Vec::new();
    if !Path::new(dir).exists() {
        return entries_out;
    }

    if let Some(root_entries) = resolve_extension_entries(dir) {
        return root_entries;
    }

    let mut chain = IgnoreChain::default();
    chain.add_dir(dir, dir);

    let Ok(entries) = sorted_dir_entries(Path::new(dir)) else {
        return entries_out;
    };
    for (name, file_type) in entries {
        if name.starts_with('.') || name == "node_modules" {
            continue;
        }
        let full_path = join(dir, &name);
        let Some((is_dir, is_file)) = entry_kind(&full_path, &file_type) else {
            continue;
        };
        let rel_path = to_posix_path(&relative_path(dir, &full_path));
        let ignore_path = if is_dir {
            format!("{rel_path}/")
        } else {
            rel_path
        };
        if chain.ignores(&ignore_path, is_dir) {
            continue;
        }
        if is_file && ResourceType::Extensions.accepts_name(&name) {
            entries_out.push(full_path);
        } else if is_dir {
            if let Some(resolved) = resolve_extension_entries(&full_path) {
                entries_out.extend(resolved);
            }
        }
    }
    entries_out
}

/// `collectResourceFiles`: the files of one resource type under `dir`.
///
/// Extensions get the smart discovery (`resolveExtensionEntries`) and skills the skill walk; the other
/// two are a recursive file scan.
fn collect_resource_files(dir: &str, resource_type: ResourceType) -> Vec<String> {
    match resource_type {
        ResourceType::Skills => collect_skill_entries(dir, SkillDiscoveryMode::Dpi, None, None),
        ResourceType::Extensions => collect_auto_extension_entries(dir),
        ResourceType::Prompts | ResourceType::Themes => {
            collect_files(dir, resource_type, true, None, None)
        }
    }
}

/// `hasManifestResourceFields`: whether a manifest lists resources.
///
/// A `dpi` object holding only metadata (`changelogPath`, a gallery image) is not a resource manifest,
/// so such a package still uses directory auto-discovery.
fn has_manifest_resource_fields(manifest: &DpiManifest) -> bool {
    ResourceType::ALL
        .iter()
        .any(|resource_type| match resource_type {
            ResourceType::Extensions => manifest.extensions.is_some(),
            ResourceType::Skills => manifest.skills.is_some(),
            ResourceType::Prompts => manifest.prompts.is_some(),
            ResourceType::Themes => manifest.themes.is_some(),
        })
}

/// `isPathInside`: whether `child` is below `parent`, not equal to it.
fn is_path_inside(parent: &str, child: &str) -> bool {
    let relative = relative_path(parent, child);
    !relative.is_empty()
        && relative != ".."
        && !relative.starts_with(&format!("..{}", std::path::MAIN_SEPARATOR))
        && !Path::new(&relative).is_absolute()
}

/// `resolvePackageChangelogPath`: the changelog a package ships, when it ships one.
///
/// The path comes from `dpi.changelogPath` or defaults to `CHANGELOG.md`; a path that escapes the
/// package root is refused, because a package must not point at a file outside itself.
fn resolve_package_changelog_path(
    package_root: &str,
    manifest: Option<&DpiManifest>,
) -> Option<String> {
    let configured = manifest
        .and_then(|manifest| manifest.changelog_path.clone())
        .unwrap_or_else(|| "CHANGELOG.md".to_owned());
    if configured.is_empty() {
        return None;
    }

    let resolved_path = resolve_path(&configured, package_root, &PathInputOptions::default());
    if !Path::new(&resolved_path).exists() {
        return None;
    }

    let canonical_package_root = canonicalize_path(package_root);
    let canonical_changelog_path = canonicalize_path(&resolved_path);
    if !is_path_inside(&canonical_package_root, &canonical_changelog_path) {
        return None;
    }
    if std::fs::metadata(&resolved_path).is_ok_and(|metadata| metadata.is_file()) {
        Some(resolved_path)
    } else {
        None
    }
}

/// The process environment, with the original's `/proc/self/environ` fallback.
///
/// A Linux process started with an empty environment (a container entrypoint, a bare `exec`) still has
/// its variables in `/proc/self/environ`, which is the only reason the original reads it.
fn get_env() -> std::collections::BTreeMap<String, String> {
    let environment: std::collections::BTreeMap<String, String> = std::env::vars().collect();
    if cfg!(target_os = "linux") && environment.is_empty() {
        if let Ok(data) = std::fs::read_to_string("/proc/self/environ") {
            return data
                .split('\0')
                .filter_map(|entry| entry.split_once('='))
                .filter(|(name, _)| !name.is_empty())
                .map(|(name, value)| (name.to_owned(), value.to_owned()))
                .collect();
        }
    }
    environment
}

/// `getNonInteractiveGitEnv`: make git and ssh fail instead of prompting.
///
/// A captured command has no terminal to answer a prompt on, so it would hang until its timeout.
fn get_non_interactive_git_env(
    mut env: std::collections::BTreeMap<String, String>,
) -> std::collections::BTreeMap<String, String> {
    env.insert("GIT_TERMINAL_PROMPT".to_owned(), "0".to_owned());
    // A user-defined GIT_SSH_COMMAND is kept: it may be needed to reach the host at all.
    env.entry("GIT_SSH_COMMAND".to_owned())
        .or_insert_with(|| "ssh -o BatchMode=yes".to_owned());
    env
}

/// The compiled [`GIT_PROMPT_FAILURE`] pattern.
fn git_prompt_failure() -> &'static Regex {
    static COMPILED: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    COMPILED.get_or_init(|| {
        Regex::new(GIT_PROMPT_FAILURE).expect("the git prompt failure pattern compiles")
    })
}

/// The four resolved resource lists after one resolution pass.
///
/// The original's `DefaultPackageManager` holds the settings manager and the cwd; the port holds the
/// paths it derives and takes the settings as a parameter, because the resource loader owns both and
/// reloads the settings between passes. Everything else - the npm command, the install roots, the
/// built-in extensions - is read from those fields.
pub struct DefaultPackageManager {
    cwd: String,
    agent_dir: String,
    builtin_extensions: Vec<String>,
    command_output: PackageCommandOutput,
    home_dir: Option<String>,
    platform: PathPlatform,
    progress_callback: Option<ProgressCallback>,
    offline: bool,
    /// `getGlobalNpmRoot`'s cache, keyed by the npm command that produced it.
    global_npm_root: RefCell<Option<(String, String)>>,
}

impl DefaultPackageManager {
    /// A manager over one working tree and one agent directory.
    #[must_use]
    pub fn new(options: PackageManagerOptions) -> Self {
        Self {
            cwd: resolve_path(&options.cwd, &options.cwd, &PathInputOptions::default()),
            agent_dir: resolve_path(
                &options.agent_dir,
                &options.agent_dir,
                &PathInputOptions::default(),
            ),
            builtin_extensions: options.builtin_extensions,
            command_output: options.command_output,
            home_dir: options.home_dir,
            platform: options.platform,
            progress_callback: None,
            offline: false,
            global_npm_root: RefCell::new(None),
        }
    }

    /// Where progress events go, `setProgressCallback`.
    pub fn set_progress_callback(&mut self, callback: Option<ProgressCallback>) {
        self.progress_callback = callback;
    }

    /// Disables automatic package installs and network update checks.
    pub fn set_offline(&mut self) {
        self.offline = true;
    }

    fn offline(&self) -> bool {
        self.offline || is_offline_mode_enabled()
    }

    /// The working tree this manager resolves against.
    #[must_use]
    pub fn cwd(&self) -> &str {
        &self.cwd
    }

    /// The user's agent directory.
    #[must_use]
    pub fn agent_dir(&self) -> &str {
        &self.agent_dir
    }

    /// The home directory `~` expands to: the option, else `HOME`.
    ///
    /// The original's `getHomeDir` is `process.env.HOME || homedir()`, and `homedir()` is `HOME` on
    /// every platform this crate targets, so the fallback is Windows' `USERPROFILE`.
    #[must_use]
    fn home_dir(&self) -> Option<String> {
        self.home_dir.clone().or_else(|| {
            let variable = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
            std::env::var(variable)
                .ok()
                .filter(|value| !value.is_empty())
        })
    }

    /// `resolvePath`: a path relative to the working tree.
    #[must_use]
    fn resolve_path(&self, input: &str) -> String {
        resolve_path(
            input,
            &self.cwd,
            &PathInputOptions {
                trim: true,
                home_dir: self.home_dir(),
                ..PathInputOptions::default()
            },
        )
    }

    /// `resolvePathFromBase`: a path relative to a given base directory.
    #[must_use]
    fn resolve_path_from_base(&self, input: &str, base_dir: &str) -> String {
        resolve_path(
            input,
            base_dir,
            &PathInputOptions {
                trim: true,
                home_dir: self.home_dir(),
                ..PathInputOptions::default()
            },
        )
    }

    /// `assertProjectTrustedForScope`, as a predicate.
    ///
    /// The original throws from several private helpers. A project's document is only loaded when it is
    /// trusted, so an untrusted manager has no project packages to resolve and the refusal only has to
    /// exist where a *write* is attempted; that is where the port returns the original's message.
    fn project_untrusted_error() -> String {
        "Project is not trusted; refusing to access project package storage".to_owned()
    }

    /// `getBaseDirForScope`: what a relative entry in a scope resolves against.
    #[must_use]
    fn base_dir_for_scope(&self, scope: SourceScope) -> String {
        match scope {
            SourceScope::Project => join(&self.cwd, CONFIG_DIR_NAME),
            SourceScope::User => self.agent_dir.clone(),
            SourceScope::Temporary => self.cwd.clone(),
        }
    }

    /// `emitProgress`.
    fn emit_progress(&self, event: ProgressEvent) {
        if let Some(callback) = &self.progress_callback {
            callback(&event);
        }
    }

    /// `parseSource`: npm, git or local, in the original's order.
    #[must_use]
    fn parse_source(&self, source: &str) -> ParsedSource {
        if let Some(spec) = source.strip_prefix("npm:") {
            let spec = spec.trim().to_owned();
            let (name, version) = parse_npm_spec(&spec);
            return ParsedSource::Npm(NpmSource {
                range: version.as_deref().and_then(npm_semver::valid_range),
                pinned: version
                    .as_deref()
                    .map(npm_semver::valid)
                    .is_some_and(|version| version.is_some()),
                spec,
                name,
                version,
            });
        }
        if is_local_path(source) {
            return ParsedSource::Local(LocalSource {
                path: source.to_owned(),
            });
        }
        match parse_git_url(source) {
            Some(git) => ParsedSource::Git(git),
            None => ParsedSource::Local(LocalSource {
                path: source.to_owned(),
            }),
        }
    }

    /// `getPackageIdentity`: what two configured sources are the same package by.
    #[must_use]
    fn package_identity(&self, source: &str, scope: Option<SourceScope>) -> String {
        self.parse_source(source).identity(self, scope)
    }

    /// `dedupePackages`: what one resolved path's installed location is, per source kind.
    #[must_use]
    fn dedupe_packages(&self, packages: &[ScopedPackage]) -> Vec<ScopedPackage> {
        let mut result: Vec<ScopedPackage> = Vec::new();
        let mut seen: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
        for entry in packages {
            let identity = self.package_identity(entry.source.source(), Some(entry.scope));
            let Some(index) = seen.get(&identity).copied() else {
                seen.insert(identity, result.len());
                result.push(entry.clone());
                continue;
            };
            let existing = result
                .get(index)
                .cloned()
                .expect("the index came from this list");
            let existing_autoload_disabled =
                existing.source.filter().and_then(|filter| filter.autoload) == Some(false);
            if existing.scope == SourceScope::Project
                && entry.scope == SourceScope::User
                && existing_autoload_disabled
            {
                // A project entry with `autoload: false` is a delta over the user's entry, so both are
                // kept and the delta comes first.
                result.push(entry.clone());
            } else if entry.scope == SourceScope::Project {
                result[index] = entry.clone();
            }
        }
        result
    }

    /// `addSourceToSettings`: add a source, or rewrite the entry that already names it.
    ///
    /// # Errors
    ///
    /// The original's refusal for an untrusted project, or whatever writing the settings file reports.
    pub fn add_source_to_settings(
        &self,
        settings: &mut SettingsManager,
        source: &str,
        local: bool,
    ) -> Result<bool, String> {
        let scope = if local {
            SourceScope::Project
        } else {
            SourceScope::User
        };
        if scope == SourceScope::Project && !settings.is_project_trusted() {
            return Err(Self::project_untrusted_error());
        }
        let current_document = match scope {
            SourceScope::Project => settings.project_settings().clone(),
            _ => settings.global_settings().clone(),
        };
        let current_packages = packages_from_settings(&current_document);
        let normalized_source = self.normalize_package_source_for_settings(source, scope);

        let match_index = current_packages
            .iter()
            .position(|existing| self.package_sources_match(existing, source, scope));
        let next_packages: Vec<PackageSource> = match match_index {
            Some(index) => {
                let existing = &current_packages[index];
                if existing.source() == normalized_source {
                    return Ok(false);
                }
                current_packages
                    .iter()
                    .enumerate()
                    .map(|(position, package)| {
                        if position != index {
                            return package.clone();
                        }
                        match package {
                            PackageSource::Plain(_) => {
                                PackageSource::Plain(normalized_source.clone())
                            }
                            PackageSource::Filtered(filter) => {
                                PackageSource::Filtered(PackageFilter {
                                    source: normalized_source.clone(),
                                    ..filter.clone()
                                })
                            }
                        }
                    })
                    .collect()
            }
            None => current_packages
                .iter()
                .cloned()
                .chain(std::iter::once(PackageSource::Plain(normalized_source)))
                .collect(),
        };
        self.write_packages(settings, scope, &next_packages)?;
        Ok(true)
    }

    /// `removeSourceFromSettings`: drop the entry that names this source.
    ///
    /// # Errors
    ///
    /// The same refusals as [`Self::add_source_to_settings`].
    pub fn remove_source_from_settings(
        &self,
        settings: &mut SettingsManager,
        source: &str,
        local: bool,
    ) -> Result<bool, String> {
        let scope = if local {
            SourceScope::Project
        } else {
            SourceScope::User
        };
        if scope == SourceScope::Project && !settings.is_project_trusted() {
            return Err(Self::project_untrusted_error());
        }
        let current_document = match scope {
            SourceScope::Project => settings.project_settings().clone(),
            _ => settings.global_settings().clone(),
        };
        let current_packages = packages_from_settings(&current_document);
        let next_packages: Vec<PackageSource> = current_packages
            .iter()
            .filter(|existing| !self.package_sources_match(existing, source, scope))
            .cloned()
            .collect();
        if next_packages.len() == current_packages.len() {
            return Ok(false);
        }
        self.write_packages(settings, scope, &next_packages)?;
        Ok(true)
    }

    /// Writes a scope's `packages` array, and flushes it.
    fn write_packages(
        &self,
        settings: &mut SettingsManager,
        scope: SourceScope,
        packages: &[PackageSource],
    ) -> Result<(), String> {
        let value = Json::Array(packages.iter().map(PackageSource::to_json).collect());
        match scope {
            SourceScope::Project => {
                settings.set_project("packages", value)?;
                settings.flush(SettingsScope::Project)?;
            }
            _ => {
                settings.set_global("packages", value);
                settings.flush(SettingsScope::Global)?;
            }
        }
        Ok(())
    }

    /// `getInstalledPath`: where a configured source is installed, when it is.
    #[must_use]
    pub fn get_installed_path(
        &self,
        settings: &SettingsManager,
        source: &str,
        scope: InstalledScope,
    ) -> Option<String> {
        let parsed = self.parse_source(source);
        let path = match &parsed {
            ParsedSource::Npm(npm) => {
                self.get_npm_install_path(npm, scope.as_source_scope(), settings)
            }
            // A git path that escapes the install root is refused by `resolve_managed_path`, and a
            // refused path is not an installed one.
            ParsedSource::Git(git) => self
                .get_git_install_path(git, scope.as_source_scope())
                .unwrap_or_default(),
            ParsedSource::Local(local) => {
                let base_dir = self.base_dir_for_scope(scope.as_source_scope());
                self.resolve_path_from_base(&local.path, &base_dir)
            }
        };
        Path::new(&path).exists().then_some(path)
    }

    /// `listConfiguredPackages`: every configured package, user entries first.
    #[must_use]
    pub fn list_configured_packages(&self, settings: &SettingsManager) -> Vec<ConfiguredPackage> {
        let mut configured: Vec<ConfiguredPackage> = Vec::new();
        for (document, scope) in [
            (settings.global_settings(), InstalledScope::User),
            (settings.project_settings(), InstalledScope::Project),
        ] {
            for package in packages_from_settings(document) {
                configured.push(ConfiguredPackage {
                    source: package.source().to_owned(),
                    scope,
                    filtered: package.filter().is_some(),
                    installed_path: self.get_installed_path(settings, package.source(), scope),
                });
            }
        }
        configured
    }

    /// `resolve`: the whole resolution pass.
    ///
    /// The original's optional `onMissing` callback is not ported: `resource-loader.ts` - its only
    /// caller in the package - calls `resolve()` with no argument, and the callback is an interactive
    /// question the crate has no UI for. Without it a missing source is installed, and a failed
    /// install is recorded in `install_failures` and skipped, which is the same outcome offline.
    pub async fn resolve(&self, settings: &SettingsManager) -> ResolvedPaths {
        let mut accumulator = ResourceAccumulator::default();
        let global_settings = settings.global_settings().clone();
        let project_settings = settings.project_settings().clone();

        // Project entries come first so a project's resource wins a collision against the user's.
        let mut all_packages: Vec<ScopedPackage> = Vec::new();
        for package in packages_from_settings(&project_settings) {
            all_packages.push(ScopedPackage {
                source: package,
                scope: SourceScope::Project,
            });
        }
        for package in packages_from_settings(&global_settings) {
            all_packages.push(ScopedPackage {
                source: package,
                scope: SourceScope::User,
            });
        }
        let package_sources = self.dedupe_packages(&all_packages);
        let install_failures = self
            .resolve_package_sources(&package_sources, &mut accumulator, settings)
            .await;

        let global_base_dir = self.agent_dir.clone();
        let project_base_dir = join(&self.cwd, CONFIG_DIR_NAME);

        for resource_type in ResourceType::ALL {
            let global_entries = string_list(&global_settings, resource_type.as_str());
            let project_entries = string_list(&project_settings, resource_type.as_str());
            self.resolve_local_entries(
                &project_entries,
                resource_type,
                &mut accumulator,
                &PathMetadata {
                    source: "local".to_owned(),
                    scope: SourceScope::Project,
                    origin: SourceOrigin::TopLevel,
                    ..PathMetadata::empty()
                },
                &project_base_dir,
            );
            self.resolve_local_entries(
                &global_entries,
                resource_type,
                &mut accumulator,
                &PathMetadata {
                    source: "local".to_owned(),
                    scope: SourceScope::User,
                    origin: SourceOrigin::TopLevel,
                    ..PathMetadata::empty()
                },
                &global_base_dir,
            );
        }

        self.add_auto_discovered_resources(
            &mut accumulator,
            &global_settings,
            &project_settings,
            &global_base_dir,
            &project_base_dir,
            settings,
        );

        // Built-in extensions are enabled unless the `extensions` setting excludes them, for example
        // with `-builtin:mcp`. A matching `+`, `-` or `!` entry in the project setting overrides that.
        for name in &self.builtin_extensions {
            let path = format!("{BUILTIN_PATH_PREFIX}{name}");
            let project_overrides =
                get_override_patterns(&string_list(&project_settings, "extensions"));
            let project_enabled = apply_autoload_disabled_patterns(
                std::slice::from_ref(&path),
                &project_overrides,
                &project_base_dir,
            )
            .into_iter()
            .find(|(candidate, _)| candidate == &path)
            .map(|(_, enabled)| enabled);
            let enabled = match project_enabled {
                Some(enabled) => enabled,
                None => is_enabled_by_overrides(
                    &path,
                    &string_list(&global_settings, "extensions"),
                    &global_base_dir,
                ),
            };
            accumulator.extensions.insert(
                &path,
                &PathMetadata {
                    source: "builtin".to_owned(),
                    scope: if project_enabled.is_some() {
                        SourceScope::Project
                    } else {
                        SourceScope::User
                    },
                    origin: SourceOrigin::TopLevel,
                    ..PathMetadata::empty()
                },
                enabled,
            );
        }

        let mut resolved = self.to_resolved_paths(&accumulator);
        resolved.install_failures = install_failures;
        resolved
    }

    /// `resolveExtensionSources`: resolve the sources a command line named.
    ///
    /// `-e builtin:<name>` loads a built-in extension; the resource loader reports an unknown name.
    pub async fn resolve_extension_sources(
        &self,
        sources: &[String],
        settings: &SettingsManager,
        options: ResolveExtensionSourcesOptions,
    ) -> ResolvedPaths {
        let mut accumulator = ResourceAccumulator::default();
        let scope = options.scope();
        for source in sources
            .iter()
            .filter(|source| source.starts_with(BUILTIN_PATH_PREFIX))
        {
            accumulator.extensions.insert(
                source,
                &PathMetadata {
                    source: "builtin".to_owned(),
                    scope,
                    origin: SourceOrigin::TopLevel,
                    ..PathMetadata::empty()
                },
                true,
            );
        }
        let package_sources: Vec<ScopedPackage> = sources
            .iter()
            .filter(|source| !source.starts_with(BUILTIN_PATH_PREFIX))
            .map(|source| ScopedPackage {
                source: PackageSource::Plain(source.clone()),
                scope,
            })
            .collect();
        let install_failures = self
            .resolve_package_sources(&package_sources, &mut accumulator, settings)
            .await;
        let mut resolved = self.to_resolved_paths(&accumulator);
        resolved.install_failures = install_failures;
        resolved
    }

    /// `toResolvedPaths`: the precedence sort and the real-path deduplication.
    fn to_resolved_paths(&self, accumulator: &ResourceAccumulator) -> ResolvedPaths {
        let to_resolved = |map: &ResourceMap| -> Vec<ResolvedResource> {
            let mut resolved: Vec<ResolvedResource> = map
                .entries
                .iter()
                .map(|(path, entry)| ResolvedResource {
                    path: path.clone(),
                    enabled: entry.enabled,
                    metadata: entry.metadata.clone(),
                })
                .collect();
            // A stable sort, as `Array.prototype.sort` is: equal ranks keep insertion order.
            resolved.sort_by_key(|entry| resource_precedence_rank(&entry.metadata));

            let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
            resolved.retain(|entry| seen.insert(get_resource_path_key(&entry.path, self.platform)));
            resolved
        };

        ResolvedPaths {
            extensions: to_resolved(&accumulator.extensions),
            skills: to_resolved(&accumulator.skills),
            prompts: to_resolved(&accumulator.prompts),
            themes: to_resolved(&accumulator.themes),
            install_failures: Vec::new(),
        }
    }
}

impl PathMetadata {
    /// The member values a caller fills in, with the optional ones absent.
    ///
    /// Not `Default`: a scope and an origin are the two members with no sensible empty value, and a
    /// caller that forgot one would get `user`/`top-level` metadata for a package resource.
    #[must_use]
    fn empty() -> Self {
        Self {
            source: String::new(),
            scope: SourceScope::Temporary,
            origin: SourceOrigin::TopLevel,
            base_dir: None,
            changelog_path: None,
            package_root: None,
        }
    }
}

/// `getTargetMap`'s caller helper: the `packages` entries of a settings document.
///
/// A settings file is a trust boundary, so an entry that is not a string or an object with a source is
/// dropped rather than carried into a cast.
fn packages_from_settings(settings: &Json) -> Vec<PackageSource> {
    let Some(entries) = settings.get("packages").and_then(Json::as_array) else {
        return Vec::new();
    };
    entries
        .iter()
        .filter_map(PackageSource::from_json)
        .collect()
}

/// A settings key read as a string list, `(settings[key] ?? []) as string[]`.
///
/// A value that is not an array of strings is empty, because the original's cast would carry it into a
/// `for...of` over something that is not iterable.
fn string_list(settings: &Json, key: &str) -> Vec<String> {
    settings
        .get(key)
        .and_then(Json::as_array)
        .map(|entries| {
            entries
                .iter()
                .filter_map(Json::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

/// `parseNpmSpec`: the name and version an npm spec names.
///
/// The original's grammar is `/^(@?[^@]+(?:\/[^@]+)?)(?:@(.+))?$/`: an optional leading `@` (a scope),
/// then a run without `@`, then optionally `/` and another run without `@`, then optionally `@` and a
/// non-empty version. A spec that does not fit is its own name, which is how `npm:` with a path or a
/// bare `@` is handled.
fn parse_npm_spec(spec: &str) -> (String, Option<String>) {
    if spec.is_empty() {
        return (spec.to_owned(), None);
    }
    let start = usize::from(spec.starts_with('@'));
    let bytes = spec.as_bytes();
    let mut index = start;
    while index < bytes.len() && bytes[index] != b'@' {
        index += 1;
    }
    if index == start {
        return (spec.to_owned(), None);
    }
    let mut name_end = index;
    if index < bytes.len() && bytes[index] == b'/' {
        let mut after_slash = index + 1;
        while after_slash < bytes.len() && bytes[after_slash] != b'@' {
            after_slash += 1;
        }
        if after_slash > index + 1 {
            name_end = after_slash;
            index = after_slash;
        }
    }
    let name = spec[..name_end].to_owned();
    if index < bytes.len() && bytes[index] == b'@' && index + 1 < bytes.len() {
        return (name, Some(spec[index + 1..].to_owned()));
    }
    (spec.to_owned(), None)
}

impl DefaultPackageManager {
    /// `resolvePackageSources`: the package half of a resolution pass.
    ///
    /// A source that cannot be installed (no network, a missing package, a failing git prepare step)
    /// must not abort startup: its resources are skipped and the failure is reported, exactly as the
    /// original does for offline mode.
    async fn resolve_package_sources(
        &self,
        sources: &[ScopedPackage],
        accumulator: &mut ResourceAccumulator,
        settings: &SettingsManager,
    ) -> Vec<PackageInstallFailure> {
        let mut install_failures: Vec<PackageInstallFailure> = Vec::new();
        for entry in sources {
            let source_str = entry.source.source().to_owned();
            let filter = entry.source.filter().cloned();
            let delta_base = self.find_autoload_delta_base(&entry.source, entry.scope, sources);
            let (resolved_source, resolved_scope) = match delta_base {
                Some(base) => base,
                None => (source_str.clone(), entry.scope),
            };
            let parsed = self.parse_source(&resolved_source);
            let mut metadata = PathMetadata {
                source: source_str,
                scope: entry.scope,
                origin: SourceOrigin::Package,
                ..PathMetadata::empty()
            };

            let ParsedSource::Local(local) = &parsed else {
                if let ParsedSource::Npm(npm) = &parsed {
                    let mut installed_path =
                        self.get_npm_install_path(npm, resolved_scope, settings);
                    let needs_install = !Path::new(&installed_path).exists()
                        || !self.installed_npm_matches_configured_version(npm, &installed_path);
                    if !needs_install
                        && resolved_scope == SourceScope::Temporary
                        && !npm.pinned
                        && self
                            .npm_has_available_update(npm, &installed_path, settings)
                            .await
                    {
                        // Temporary sources have no `dpi update` path, so an unpinned one is refreshed
                        // on load. `name@latest` is installed because a bare `npm install name` keeps
                        // the range already saved in the temporary package.json.
                        let spec = if npm.version.is_some() {
                            npm.spec.clone()
                        } else {
                            format!("{}@latest", npm.name)
                        };
                        let refreshed = NpmSource {
                            spec,
                            ..npm.clone()
                        };
                        // Keep the cached install if the refresh fails.
                        let _ = self
                            .install_npm(&refreshed, resolved_scope, true, settings)
                            .await;
                    }
                    if needs_install {
                        match self
                            .install_missing(&resolved_source, resolved_scope, &parsed, settings)
                            .await
                        {
                            Ok(true) => {}
                            Ok(false) => continue,
                            Err(failure) => {
                                install_failures.push(failure);
                                continue;
                            }
                        }
                        installed_path = self.get_npm_install_path(npm, resolved_scope, settings);
                    }
                    metadata.base_dir = Some(installed_path.clone());
                    metadata.package_root = Some(installed_path.clone());
                    self.collect_package_resources(
                        &installed_path,
                        accumulator,
                        filter.as_ref(),
                        &mut metadata,
                    );
                } else if let ParsedSource::Git(git) = &parsed {
                    let installed_path = self
                        .get_git_install_path(git, resolved_scope)
                        .unwrap_or_default();
                    if !Path::new(&installed_path).exists() {
                        match self
                            .install_missing(&resolved_source, resolved_scope, &parsed, settings)
                            .await
                        {
                            Ok(true) => {}
                            Ok(false) => continue,
                            Err(failure) => {
                                install_failures.push(failure);
                                continue;
                            }
                        }
                    } else if resolved_scope == SourceScope::Temporary && !self.offline() {
                        self.refresh_temporary_git_source(
                            git,
                            &resolved_source,
                            &installed_path,
                            settings,
                        )
                        .await;
                    }
                    metadata.base_dir = Some(installed_path.clone());
                    metadata.package_root = Some(installed_path.clone());
                    self.collect_package_resources(
                        &installed_path,
                        accumulator,
                        filter.as_ref(),
                        &mut metadata,
                    );
                }
                continue;
            };

            let base_dir = self.base_dir_for_scope(resolved_scope);
            self.resolve_local_extension_source(
                local,
                accumulator,
                filter.as_ref(),
                &mut metadata,
                &base_dir,
            );
        }
        install_failures
    }

    /// `findAutoloadDeltaBase`: the user entry a project `autoload: false` delta applies to.
    fn find_autoload_delta_base(
        &self,
        package: &PackageSource,
        scope: SourceScope,
        sources: &[ScopedPackage],
    ) -> Option<(String, SourceScope)> {
        if scope != SourceScope::Project {
            return None;
        }
        let filter = package.filter()?;
        if filter.autoload != Some(false) {
            return None;
        }
        let identity = self.package_identity(&filter.source, Some(scope));
        let user_entry = sources.iter().find(|entry| {
            entry.scope == SourceScope::User
                && self.package_identity(entry.source.source(), Some(SourceScope::User)) == identity
        })?;
        Some((user_entry.source.source().to_owned(), user_entry.scope))
    }

    /// `installMissing`: install a configured source that is not on disk.
    ///
    /// `Ok(true)` means it is installed, `Ok(false)` means skip it, and `Err` is the failure to record.
    async fn install_missing(
        &self,
        source: &str,
        scope: SourceScope,
        parsed: &ParsedSource,
        settings: &SettingsManager,
    ) -> Result<bool, PackageInstallFailure> {
        if self.offline() {
            return Ok(false);
        }
        self.emit_progress(ProgressEvent::start(
            PackageAction::Install,
            source,
            format!("Installing {source}..."),
        ));
        match self.install_parsed_source(parsed, scope, settings).await {
            Ok(()) => {
                self.emit_progress(ProgressEvent::complete(PackageAction::Install, source));
                Ok(true)
            }
            Err(message) => {
                self.emit_progress(ProgressEvent::error(
                    PackageAction::Install,
                    source,
                    message.clone(),
                ));
                Err(PackageInstallFailure {
                    source: source.to_owned(),
                    scope,
                    message,
                })
            }
        }
    }

    /// `installParsedSource`: install the source's kind.
    async fn install_parsed_source(
        &self,
        parsed: &ParsedSource,
        scope: SourceScope,
        settings: &SettingsManager,
    ) -> Result<(), String> {
        match parsed {
            ParsedSource::Npm(npm) => {
                self.install_npm(npm, scope, scope == SourceScope::Temporary, settings)
                    .await
            }
            ParsedSource::Git(git) => self.install_git(git, scope, settings).await,
            ParsedSource::Local(_) => Ok(()),
        }
    }

    /// `resolveLocalExtensionSource`: a local path is a file, or a directory of resources.
    fn resolve_local_extension_source(
        &self,
        source: &LocalSource,
        accumulator: &mut ResourceAccumulator,
        filter: Option<&PackageFilter>,
        metadata: &mut PathMetadata,
        base_dir: &str,
    ) {
        let resolved = self.resolve_path_from_base(&source.path, base_dir);
        let Ok(stats) = std::fs::metadata(&resolved) else {
            return;
        };
        if stats.is_file() {
            metadata.base_dir = Some(dirname(&resolved));
            accumulator.extensions.insert(&resolved, metadata, true);
            return;
        }
        if stats.is_dir() {
            metadata.base_dir = Some(resolved.clone());
            metadata.package_root = Some(resolved.clone());
            let collected =
                self.collect_package_resources(&resolved, accumulator, filter, metadata);
            if !collected {
                accumulator.extensions.insert(&resolved, metadata, true);
            }
        }
    }

    /// `collectPackageResources`: the resources a package directory contributes.
    ///
    /// Returns whether it found any, which decides whether a local path that is a directory is loaded
    /// as a package or as a single extension.
    fn collect_package_resources(
        &self,
        package_root: &str,
        accumulator: &mut ResourceAccumulator,
        filter: Option<&PackageFilter>,
        metadata: &mut PathMetadata,
    ) -> bool {
        let manifest = read_dpi_manifest(Path::new(&join(package_root, "package.json")));
        metadata.changelog_path = resolve_package_changelog_path(package_root, manifest.as_ref());

        if let Some(filter) = filter {
            for resource_type in ResourceType::ALL {
                let patterns = filter.patterns(resource_type).cloned();
                if filter.autoload == Some(false) {
                    let patterns = patterns.unwrap_or_default();
                    self.apply_package_delta_filter(
                        package_root,
                        &patterns,
                        resource_type,
                        accumulator,
                        metadata,
                    );
                } else if let Some(patterns) = patterns {
                    self.apply_package_filter(
                        package_root,
                        &patterns,
                        resource_type,
                        accumulator,
                        metadata,
                    );
                } else {
                    self.collect_default_resources(
                        package_root,
                        resource_type,
                        accumulator,
                        metadata,
                    );
                }
            }
            return true;
        }

        if let Some(manifest) = &manifest {
            if has_manifest_resource_fields(manifest) {
                for resource_type in ResourceType::ALL {
                    let entries = manifest_entries(manifest, resource_type);
                    self.add_manifest_entries(
                        entries,
                        package_root,
                        resource_type,
                        accumulator.target(resource_type),
                        metadata,
                    );
                }
                return true;
            }
        }

        let mut has_any_dir = false;
        for resource_type in ResourceType::ALL {
            let dir = join(package_root, resource_type.as_str());
            if Path::new(&dir).exists() {
                let files = collect_resource_files(&dir, resource_type);
                for file in files {
                    accumulator
                        .target(resource_type)
                        .insert(&file, metadata, true);
                }
                has_any_dir = true;
            }
        }
        has_any_dir
    }

    /// `collectDefaultResources`: one resource type, from the manifest or the convention directory.
    fn collect_default_resources(
        &self,
        package_root: &str,
        resource_type: ResourceType,
        accumulator: &mut ResourceAccumulator,
        metadata: &PathMetadata,
    ) {
        let manifest = read_dpi_manifest(Path::new(&join(package_root, "package.json")));
        if let Some(entries) = manifest
            .as_ref()
            .and_then(|manifest| manifest_entries(manifest, resource_type))
        {
            self.add_manifest_entries(
                Some(entries),
                package_root,
                resource_type,
                accumulator.target(resource_type),
                metadata,
            );
            return;
        }
        let dir = join(package_root, resource_type.as_str());
        if Path::new(&dir).exists() {
            let files = collect_resource_files(&dir, resource_type);
            for file in files {
                accumulator
                    .target(resource_type)
                    .insert(&file, metadata, true);
            }
        }
    }

    /// `applyPackageFilter`: the object form's patterns decide each file's enabled state.
    fn apply_package_filter(
        &self,
        package_root: &str,
        user_patterns: &[String],
        resource_type: ResourceType,
        accumulator: &mut ResourceAccumulator,
        metadata: &PathMetadata,
    ) {
        let all_files = self.collect_manifest_files(package_root, resource_type).0;
        let enabled_by_user: Vec<String> = if user_patterns.is_empty() {
            // An empty array explicitly disables every resource of this type.
            Vec::new()
        } else {
            apply_patterns(&all_files, user_patterns, package_root)
        };
        for file in &all_files {
            let enabled = enabled_by_user.contains(file);
            accumulator
                .target(resource_type)
                .insert(file, metadata, enabled);
        }
    }

    /// `applyPackageDeltaFilter`: an `autoload: false` delta only names the files it toggles.
    fn apply_package_delta_filter(
        &self,
        package_root: &str,
        user_patterns: &[String],
        resource_type: ResourceType,
        accumulator: &mut ResourceAccumulator,
        metadata: &PathMetadata,
    ) {
        if user_patterns.is_empty() {
            return;
        }
        let all_files = self.collect_manifest_files(package_root, resource_type).0;
        for (file, enabled) in
            apply_autoload_disabled_patterns(all_files.as_slice(), user_patterns, package_root)
        {
            accumulator
                .target(resource_type)
                .insert(&file, metadata, enabled);
        }
    }

    /// `collectManifestFiles`: every file of a type, and the subset the manifest's own patterns enable.
    fn collect_manifest_files(
        &self,
        package_root: &str,
        resource_type: ResourceType,
    ) -> (Vec<String>, Vec<String>) {
        let manifest = read_dpi_manifest(Path::new(&join(package_root, "package.json")));
        let entries = manifest
            .as_ref()
            .and_then(|manifest| manifest_entries(manifest, resource_type));
        if let Some(entries) = entries {
            if !entries.is_empty() {
                let all_files =
                    self.collect_files_from_manifest_entries(&entries, package_root, resource_type);
                let manifest_patterns = get_override_patterns(&entries);
                let enabled_by_manifest = if manifest_patterns.is_empty() {
                    all_files.clone()
                } else {
                    apply_patterns(&all_files, &manifest_patterns, package_root)
                };
                return (enabled_by_manifest.clone(), enabled_by_manifest);
            }
        }

        let convention_dir = join(package_root, resource_type.as_str());
        if !Path::new(&convention_dir).exists() {
            return (Vec::new(), Vec::new());
        }
        let all_files = collect_resource_files(&convention_dir, resource_type);
        (all_files.clone(), all_files)
    }

    /// `addManifestEntries`: the files a manifest lists, with its override patterns applied.
    fn add_manifest_entries(
        &self,
        entries: Option<Vec<String>>,
        root: &str,
        resource_type: ResourceType,
        target: &mut ResourceMap,
        metadata: &PathMetadata,
    ) {
        let Some(entries) = entries else {
            return;
        };
        let all_files = self.collect_files_from_manifest_entries(&entries, root, resource_type);
        let patterns = get_override_patterns(&entries);
        let enabled_paths = apply_patterns(&all_files, &patterns, root);
        for file in &all_files {
            if enabled_paths.contains(file) {
                target.insert(file, metadata, true);
            }
        }
    }

    /// `collectFilesFromManifestEntries`: the paths a manifest's plain and glob entries name.
    fn collect_files_from_manifest_entries(
        &self,
        entries: &[String],
        root: &str,
        resource_type: ResourceType,
    ) -> Vec<String> {
        let mut resolved: Vec<String> = Vec::new();
        for entry in entries.iter().filter(|entry| !is_override_pattern(entry)) {
            if !has_glob_pattern(entry) {
                resolved.push(resolve_path(entry, root, &PathInputOptions::default()));
            } else {
                resolved.extend(expand_package_glob(entry, root));
            }
        }
        self.collect_files_from_paths(&resolved, resource_type)
    }

    /// `collectFilesFromPaths`: the resource files under the given paths.
    fn collect_files_from_paths(
        &self,
        paths: &[String],
        resource_type: ResourceType,
    ) -> Vec<String> {
        let mut files: Vec<String> = Vec::new();
        for path in paths {
            let Ok(metadata) = std::fs::metadata(path) else {
                continue;
            };
            if metadata.is_file() {
                files.push(path.clone());
            } else if metadata.is_dir() {
                files.extend(collect_resource_files(path, resource_type));
            }
        }
        files
    }

    /// `resolveLocalEntries`: the settings entries that name paths directly.
    fn resolve_local_entries(
        &self,
        entries: &[String],
        resource_type: ResourceType,
        accumulator: &mut ResourceAccumulator,
        metadata: &PathMetadata,
        base_dir: &str,
    ) {
        if entries.is_empty() {
            return;
        }
        let (plain, patterns) = split_patterns(entries);
        let resolved_plain: Vec<String> = plain
            .iter()
            .map(|entry| self.resolve_path_from_base(entry, base_dir))
            .collect();
        let all_files = self.collect_files_from_paths(&resolved_plain, resource_type);
        let enabled_paths = apply_patterns(&all_files, &patterns, base_dir);
        for file in &all_files {
            let enabled = enabled_paths.contains(file);
            accumulator
                .target(resource_type)
                .insert(file, metadata, enabled);
        }
    }
}

/// The manifest's entries for one resource type.
fn manifest_entries(manifest: &DpiManifest, resource_type: ResourceType) -> Option<Vec<String>> {
    match resource_type {
        ResourceType::Extensions => manifest.extensions.clone(),
        ResourceType::Skills => manifest.skills.clone(),
        ResourceType::Prompts => manifest.prompts.clone(),
        ResourceType::Themes => manifest.themes.clone(),
    }
}

impl DefaultPackageManager {
    /// `addAutoDiscoveredResources`: the files a directory scan finds, without a settings entry.
    ///
    /// Project directories are only read when the project is trusted, because an untrusted project's
    /// files must not run. The `.agents/skills` walk applies to both scopes: the user's own
    /// `~/.agents/skills`, then every ancestor of the working tree up to its git root.
    fn add_auto_discovered_resources(
        &self,
        accumulator: &mut ResourceAccumulator,
        global_settings: &Json,
        project_settings: &Json,
        global_base_dir: &str,
        project_base_dir: &str,
        settings: &SettingsManager,
    ) {
        let user_metadata = PathMetadata {
            source: "auto".to_owned(),
            scope: SourceScope::User,
            origin: SourceOrigin::TopLevel,
            base_dir: Some(global_base_dir.to_owned()),
            ..PathMetadata::empty()
        };
        let project_metadata = PathMetadata {
            source: "auto".to_owned(),
            scope: SourceScope::Project,
            origin: SourceOrigin::TopLevel,
            base_dir: Some(project_base_dir.to_owned()),
            ..PathMetadata::empty()
        };
        let overrides = |settings: &Json, resource_type: ResourceType| {
            string_list(settings, resource_type.as_str())
        };
        let dir_in = |base: &str, resource_type: ResourceType| join(base, resource_type.as_str());

        let user_agents_skills_dir = self
            .home_dir()
            .map(|home| {
                Path::new(&home)
                    .join(".agents")
                    .join("skills")
                    .to_string_lossy()
                    .into_owned()
            })
            .unwrap_or_else(|| ".agents/skills".to_owned());
        let project_trusted = settings.is_project_trusted();
        let project_agents_skill_dirs: Vec<String> = if project_trusted {
            collect_ancestor_agents_skill_dirs(&self.cwd)
                .into_iter()
                .filter(|dir| !paths_equal(dir, &user_agents_skills_dir, self.platform))
                .collect()
        } else {
            Vec::new()
        };

        if project_trusted {
            self.add_auto_resources(
                accumulator,
                ResourceType::Extensions,
                collect_auto_extension_entries(&dir_in(project_base_dir, ResourceType::Extensions)),
                &project_metadata,
                &overrides(project_settings, ResourceType::Extensions),
                project_base_dir,
            );
            self.add_auto_resources(
                accumulator,
                ResourceType::Skills,
                collect_auto_skill_entries(
                    &dir_in(project_base_dir, ResourceType::Skills),
                    SkillDiscoveryMode::Dpi,
                ),
                &project_metadata,
                &overrides(project_settings, ResourceType::Skills),
                project_base_dir,
            );
        }

        // Project skills from `.agents/`, each with its own base directory.
        for agents_skills_dir in &project_agents_skill_dirs {
            let agents_base_dir = dirname(agents_skills_dir);
            let agents_metadata = PathMetadata {
                base_dir: Some(agents_base_dir.clone()),
                ..project_metadata.clone()
            };
            self.add_auto_resources(
                accumulator,
                ResourceType::Skills,
                collect_auto_skill_entries(agents_skills_dir, SkillDiscoveryMode::Agents),
                &agents_metadata,
                &overrides(project_settings, ResourceType::Skills),
                &agents_base_dir,
            );
        }

        if project_trusted {
            self.add_auto_resources(
                accumulator,
                ResourceType::Prompts,
                collect_auto_prompt_entries(&dir_in(project_base_dir, ResourceType::Prompts)),
                &project_metadata,
                &overrides(project_settings, ResourceType::Prompts),
                project_base_dir,
            );
            self.add_auto_resources(
                accumulator,
                ResourceType::Themes,
                collect_auto_theme_entries(&dir_in(project_base_dir, ResourceType::Themes)),
                &project_metadata,
                &overrides(project_settings, ResourceType::Themes),
                project_base_dir,
            );
        }

        // User resources, from the agent directory and `~/.agents/`.
        self.add_auto_resources(
            accumulator,
            ResourceType::Extensions,
            collect_auto_extension_entries(&dir_in(global_base_dir, ResourceType::Extensions)),
            &user_metadata,
            &overrides(global_settings, ResourceType::Extensions),
            global_base_dir,
        );
        self.add_auto_resources(
            accumulator,
            ResourceType::Skills,
            collect_auto_skill_entries(
                &dir_in(global_base_dir, ResourceType::Skills),
                SkillDiscoveryMode::Dpi,
            ),
            &user_metadata,
            &overrides(global_settings, ResourceType::Skills),
            global_base_dir,
        );

        let user_agents_base_dir = dirname(&user_agents_skills_dir);
        let user_agents_metadata = PathMetadata {
            base_dir: Some(user_agents_base_dir.clone()),
            ..user_metadata.clone()
        };
        self.add_auto_resources(
            accumulator,
            ResourceType::Skills,
            collect_auto_skill_entries(&user_agents_skills_dir, SkillDiscoveryMode::Agents),
            &user_agents_metadata,
            &overrides(global_settings, ResourceType::Skills),
            &user_agents_base_dir,
        );
        self.add_auto_resources(
            accumulator,
            ResourceType::Prompts,
            collect_auto_prompt_entries(&dir_in(global_base_dir, ResourceType::Prompts)),
            &user_metadata,
            &overrides(global_settings, ResourceType::Prompts),
            global_base_dir,
        );
        self.add_auto_resources(
            accumulator,
            ResourceType::Themes,
            collect_auto_theme_entries(&dir_in(global_base_dir, ResourceType::Themes)),
            &user_metadata,
            &overrides(global_settings, ResourceType::Themes),
            global_base_dir,
        );
    }

    /// The `addResources` helper inside `addAutoDiscoveredResources`.
    fn add_auto_resources(
        &self,
        accumulator: &mut ResourceAccumulator,
        resource_type: ResourceType,
        paths: Vec<String>,
        metadata: &PathMetadata,
        overrides: &[String],
        base_dir: &str,
    ) {
        for path in paths {
            let enabled = is_enabled_by_overrides(&path, overrides, base_dir);
            accumulator
                .target(resource_type)
                .insert(&path, metadata, enabled);
        }
    }

    /// `getPackageSourceString`'s comparison half: whether two entries name the same package.
    fn package_sources_match(
        &self,
        existing: &PackageSource,
        input_source: &str,
        scope: SourceScope,
    ) -> bool {
        let left = self.get_source_match_key_for_settings(existing.source(), scope);
        let right = self.get_source_match_key_for_input(input_source);
        left == right
    }

    /// `getSourceMatchKeyForInput`: an input source's match key, resolved against the working tree.
    fn get_source_match_key_for_input(&self, source: &str) -> String {
        let parsed = self.parse_source(source);
        match &parsed {
            ParsedSource::Npm(npm) => format!("npm:{}", npm.name),
            ParsedSource::Git(git) => format!("git:{}/{}", git.host, git.path),
            ParsedSource::Local(local) => format!(
                "local:{}",
                get_path_comparison_key(&self.resolve_path(&local.path), self.platform)
            ),
        }
    }

    /// `getSourceMatchKeyForSettings`: a settings entry's match key, resolved against its scope.
    fn get_source_match_key_for_settings(&self, source: &str, scope: SourceScope) -> String {
        let parsed = self.parse_source(source);
        match &parsed {
            ParsedSource::Npm(npm) => format!("npm:{}", npm.name),
            ParsedSource::Git(git) => format!("git:{}/{}", git.host, git.path),
            ParsedSource::Local(local) => {
                let base_dir = self.base_dir_for_scope(scope);
                format!(
                    "local:{}",
                    get_path_comparison_key(
                        &self.resolve_path_from_base(&local.path, &base_dir),
                        self.platform
                    )
                )
            }
        }
    }

    /// `normalizePackageSourceForSettings`: a local source stored relative to its scope's directory.
    ///
    /// An npm spec and a git URL are stored as configured; a local path is stored relative to the
    /// settings file's directory, so a project entry survives a move of the repository.
    fn normalize_package_source_for_settings(&self, source: &str, scope: SourceScope) -> String {
        let parsed = self.parse_source(source);
        let ParsedSource::Local(local) = &parsed else {
            return source.to_owned();
        };
        let base_dir = self.base_dir_for_scope(scope);
        let resolved = self.resolve_path(&local.path);
        let relative = relative_path(&base_dir, &resolved);
        if relative.is_empty() {
            ".".to_owned()
        } else {
            relative
        }
    }

    /// `buildNoMatchingPackageMessage`: what `dpi update <source>` says when nothing matches.
    fn build_no_matching_package_message(
        &self,
        source: &str,
        configured: &[PackageSource],
    ) -> String {
        match self.find_suggested_configured_source(source, configured) {
            Some(suggestion) => {
                format!("No matching package found for {source}. Did you mean {suggestion}?")
            }
            None => format!("No matching package found for {source}"),
        }
    }

    /// `findSuggestedConfiguredSource`: the configured entry a short name or a ref-less URL refers to.
    fn find_suggested_configured_source(
        &self,
        source: &str,
        configured: &[PackageSource],
    ) -> Option<String> {
        let trimmed_source = source.trim();
        let mut suggestions: Vec<String> = Vec::new();
        for package in configured {
            let source_str = package.source();
            match self.parse_source(source_str) {
                ParsedSource::Npm(npm) => {
                    if trimmed_source == npm.name || trimmed_source == npm.spec {
                        suggestions.push(source_str.to_owned());
                    }
                }
                ParsedSource::Git(git) => {
                    let shorthand = format!("{}/{}", git.host, git.path);
                    let shorthand_with_ref = git
                        .spec_ref
                        .as_ref()
                        .map(|git_ref| format!("{shorthand}@{git_ref}"));
                    if trimmed_source == shorthand
                        || shorthand_with_ref.as_deref() == Some(trimmed_source)
                    {
                        suggestions.push(source_str.to_owned());
                    }
                }
                ParsedSource::Local(_) => {}
            }
        }
        suggestions.into_iter().next()
    }

    /// `assertProjectTrustedForScope`, at the entry points that touch storage.
    fn assert_scope(&self, settings: &SettingsManager, scope: SourceScope) -> Result<(), String> {
        if scope == SourceScope::Project && !settings.is_project_trusted() {
            return Err(Self::project_untrusted_error());
        }
        Ok(())
    }

    /// `getNpmCommand`: the configured npm invocation, or plain `npm`.
    fn get_npm_command(&self, settings: &SettingsManager) -> Result<(String, Vec<String>), String> {
        let configured = settings
            .value_at("npmCommand")
            .and_then(Json::as_array)
            .map(|entries| {
                entries
                    .iter()
                    .filter_map(Json::as_str)
                    .map(str::to_owned)
                    .collect::<Vec<String>>()
            });
        let Some(configured) = configured.filter(|entries| !entries.is_empty()) else {
            return Ok(("npm".to_owned(), Vec::new()));
        };
        let (command, args) = configured
            .split_first()
            .expect("the list is not empty, which was just checked");
        if command.is_empty() {
            return Err(
                "Invalid npmCommand: first array entry must be a non-empty command".to_owned(),
            );
        }
        Ok((command.clone(), args.to_vec()))
    }

    /// `getPackageManagerName`: which package manager the npm command runs.
    fn get_package_manager_name(&self, settings: &SettingsManager) -> Result<String, String> {
        let (command, args) = self.get_npm_command(settings)?;
        let normalize = |value: &str| -> String { strip_binary_suffix(&basename(value)) };
        let supported = ["npm", "pnpm", "bun"];
        let direct_command = normalize(&command);
        if let Some(index) = args.iter().rposition(|argument| argument == "--") {
            return Ok(match args.get(index + 1) {
                Some(wrapped) => normalize(wrapped),
                None => direct_command,
            });
        }
        if supported.contains(&direct_command.as_str()) {
            return Ok(direct_command);
        }
        let mut wrapped: Vec<String> = Vec::new();
        for argument in &args {
            let name = normalize(argument);
            if supported.contains(&name.as_str()) && !wrapped.contains(&name) {
                wrapped.push(name);
            }
        }
        if wrapped.len() > 1 {
            return Err(format!(
                "Ambiguous npmCommand package managers: {}",
                wrapped.join(", ")
            ));
        }
        Ok(wrapped.into_iter().next().unwrap_or(direct_command))
    }

    /// `getGitDependencyInstallArgs`: the install command a checked-out repository's dependencies need.
    fn get_git_dependency_install_args(
        &self,
        settings: &SettingsManager,
    ) -> Result<Vec<String>, String> {
        let args = match self.get_package_manager_name(settings)?.as_str() {
            "bun" => vec!["install", "--omit=dev", "--omit=peer"],
            "pnpm" => vec![
                "install",
                "--prod",
                "--config.auto-install-peers=false",
                "--config.strict-peer-dependencies=false",
                "--config.strict-dep-builds=false",
            ],
            "npm" => vec![
                "install",
                "--omit=dev",
                "--legacy-peer-deps",
                "--no-audit",
                "--no-fund",
            ],
            _ => vec!["install"],
        };
        Ok(args.into_iter().map(str::to_owned).collect())
    }

    /// `getNpmInstallArgs`: the install command for one or more specs into a managed root.
    ///
    /// Peer dependency resolution is disabled for managed installs, because extension packages resolve
    /// the dpi APIs through loader aliases and a stale auto-installed peer would block an update.
    fn get_npm_install_args(
        &self,
        specs: &[String],
        root: &str,
        settings: &SettingsManager,
    ) -> Result<Vec<String>, String> {
        // npm writes broken nested package-lock.json paths when --prefix goes through a symlink.
        let install_root = std::fs::canonicalize(root)
            .map(|path| path.to_string_lossy().into_owned())
            .unwrap_or_else(|_| root.to_owned());
        let mut args: Vec<String> = vec!["install".to_owned()];
        args.extend(specs.iter().cloned());
        match self.get_package_manager_name(settings)?.as_str() {
            "bun" => {
                args.push("--cwd".to_owned());
                args.push(install_root);
                args.push("--omit=peer".to_owned());
            }
            "pnpm" => {
                args.push("--prefix".to_owned());
                args.push(install_root);
                args.push("--config.auto-install-peers=false".to_owned());
                args.push("--config.strict-peer-dependencies=false".to_owned());
                args.push("--config.strict-dep-builds=false".to_owned());
            }
            _ => {
                args.push("--prefix".to_owned());
                args.push(install_root);
                args.push("--legacy-peer-deps".to_owned());
                args.push("--no-audit".to_owned());
                args.push("--no-fund".to_owned());
            }
        }
        Ok(args)
    }

    /// `getNpmInstallRoot`: where a scope's npm packages are installed.
    fn get_npm_install_root(&self, scope: SourceScope, temporary: bool) -> Result<String, String> {
        if temporary {
            return self.get_temporary_dir("npm", None, None);
        }
        if scope == SourceScope::Project {
            return Ok(Path::new(&self.cwd)
                .join(CONFIG_DIR_NAME)
                .join("npm")
                .to_string_lossy()
                .into_owned());
        }
        Ok(Path::new(&self.agent_dir)
            .join("npm")
            .to_string_lossy()
            .into_owned())
    }

    /// `getGlobalNpmRoot`: the package manager's global module root, cached per command.
    fn get_global_npm_root(&self, settings: &SettingsManager) -> Result<String, String> {
        let (command, args) = self.get_npm_command(settings)?;
        let command_key = std::iter::once(command.clone())
            .chain(args.clone())
            .collect::<Vec<String>>()
            .join("\0");
        if let Some((_, root)) = self
            .global_npm_root
            .borrow()
            .as_ref()
            .filter(|(key, _)| key == &command_key)
        {
            return Ok(root.clone());
        }
        let root = if self.get_package_manager_name(settings)? == "bun" {
            let bin_dir = self.run_npm_command_sync(
                &["pm".to_owned(), "bin".to_owned(), "-g".to_owned()],
                settings,
            )?;
            Path::new(&bin_dir)
                .join("install")
                .join("global")
                .join("node_modules")
                .to_string_lossy()
                .into_owned()
        } else {
            self.run_npm_command_sync(&["root".to_owned(), "-g".to_owned()], settings)?
        };
        *self.global_npm_root.borrow_mut() = Some((command_key, root.clone()));
        Ok(root)
    }

    /// `getPnpmGlobalPackagePath`: where pnpm says a globally installed package lives.
    ///
    /// `Ok(None)` means "not pnpm", which is not an error: the caller then falls back to the global
    /// module root. `Err` is a lookup that failed, which the caller must not turn into that fallback -
    /// the original's `try` wraps both steps for exactly that reason.
    fn get_pnpm_global_package_path(
        &self,
        settings: &SettingsManager,
        package_name: &str,
    ) -> Result<Option<String>, String> {
        if self.get_package_manager_name(settings)? != "pnpm" {
            return Ok(None);
        }
        let output = self.run_npm_command_sync(
            &[
                "list".to_owned(),
                "-g".to_owned(),
                "--depth".to_owned(),
                "0".to_owned(),
                "--json".to_owned(),
            ],
            settings,
        )?;
        let entries: Json = serde_json::from_str(&output).map_err(|error| error.to_string())?;
        let Some(entries) = entries.as_array() else {
            return Err("Unexpected response from pnpm list".to_owned());
        };
        for entry in entries {
            if let Some(path) = entry
                .get("dependencies")
                .and_then(|dependencies| dependencies.get(package_name))
                .and_then(|package| package.get("path"))
                .and_then(Json::as_str)
            {
                if !path.is_empty() {
                    return Ok(Some(path.to_owned()));
                }
            }
        }
        Ok(None)
    }

    /// `getManagedNpmInstallPath`: the path a scope's install owns.
    fn get_managed_npm_install_path(&self, source: &NpmSource, scope: SourceScope) -> String {
        match scope {
            SourceScope::Temporary => Path::new(
                &self
                    .get_temporary_dir("npm", None, None)
                    .unwrap_or_default(),
            )
            .join("node_modules")
            .join(&source.name)
            .to_string_lossy()
            .into_owned(),
            SourceScope::Project => Path::new(&self.cwd)
                .join(CONFIG_DIR_NAME)
                .join("npm")
                .join("node_modules")
                .join(&source.name)
                .to_string_lossy()
                .into_owned(),
            SourceScope::User => Path::new(&self.agent_dir)
                .join("npm")
                .join("node_modules")
                .join(&source.name)
                .to_string_lossy()
                .into_owned(),
        }
    }

    /// `getLegacyGlobalNpmInstallPath`: a package installed globally before dpi managed its own root.
    ///
    /// A pnpm lookup that fails answers `None` for the whole thing, because the original's `try` wraps
    /// the `??` fallback too: a broken `pnpm list` must not be followed by a global-root query.
    fn get_legacy_global_npm_install_path(
        &self,
        settings: &SettingsManager,
        source: &NpmSource,
    ) -> Option<String> {
        if let Some(path) = self
            .get_pnpm_global_package_path(settings, &source.name)
            .ok()?
        {
            return Some(path);
        }
        Some(
            Path::new(&self.get_global_npm_root(settings).ok()?)
                .join(&source.name)
                .to_string_lossy()
                .into_owned(),
        )
    }

    /// `getNpmInstallPath`: the managed install, or the legacy global one when only that exists.
    fn get_npm_install_path(
        &self,
        source: &NpmSource,
        scope: SourceScope,
        settings: &SettingsManager,
    ) -> String {
        let managed_path = self.get_managed_npm_install_path(source, scope);
        if scope != SourceScope::User || Path::new(&managed_path).exists() {
            return managed_path;
        }
        match self.get_legacy_global_npm_install_path(settings, source) {
            Some(legacy) if Path::new(&legacy).exists() => legacy,
            _ => managed_path,
        }
    }

    /// `getGitInstallPath`: where a repository is checked out.
    fn get_git_install_path(
        &self,
        source: &GitSource,
        scope: SourceScope,
    ) -> Result<String, String> {
        if scope == SourceScope::Temporary {
            // The ref is part of the hash, so each pinned ref gets its own checkout.
            return self.get_temporary_dir(
                &format!("git-{}", source.host),
                Some(&source.path),
                source.spec_ref.as_deref(),
            );
        }
        let install_root = self
            .get_git_install_root(scope)
            .ok_or_else(|| "Missing git install root".to_owned())?;
        self.resolve_managed_path(&install_root, &[&source.host, &source.path])
    }

    /// `getGitInstallRoot`: the directory a scope's checkouts live under.
    fn get_git_install_root(&self, scope: SourceScope) -> Option<String> {
        match scope {
            SourceScope::Temporary => None,
            SourceScope::Project => Some(
                Path::new(&self.cwd)
                    .join(CONFIG_DIR_NAME)
                    .join("git")
                    .to_string_lossy()
                    .into_owned(),
            ),
            SourceScope::User => Some(
                Path::new(&self.agent_dir)
                    .join("git")
                    .to_string_lossy()
                    .into_owned(),
            ),
        }
    }

    /// `getTemporaryDir`: a directory under the extension temp folder, named by a hash of the source.
    fn get_temporary_dir(
        &self,
        prefix: &str,
        suffix: Option<&str>,
        git_ref: Option<&str>,
    ) -> Result<String, String> {
        let temp_folder =
            get_extension_temp_folder(&self.agent_dir).map_err(|error| error.to_string())?;
        let root = self.resolve_managed_path(&temp_folder, &[prefix])?;
        let mut hasher = Sha256::new();
        hasher.update(format!(
            "{prefix}-{}{}",
            suffix.unwrap_or(""),
            git_ref.map(|value| format!("@{value}")).unwrap_or_default()
        ));
        let digest = hasher.finalize();
        let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
        let hash: String = hex.chars().take(8).collect();
        self.resolve_managed_path(&root, &[&hash, suffix.unwrap_or("")])
    }

    /// `resolveManagedPath`: refuse a path that escapes the install root.
    ///
    /// A repository path arrives from a URL, so this is the guard that keeps a checkout inside the
    /// directory dpi owns.
    fn resolve_managed_path(&self, root: &str, parts: &[&str]) -> Result<String, String> {
        let resolved_root = resolve_path(root, root, &PathInputOptions::default());
        let mut resolved_path = PathBuf::from(&resolved_root);
        for part in parts.iter().filter(|part| !part.is_empty()) {
            resolved_path.push(part);
        }
        let resolved_path = resolved_path.to_string_lossy().into_owned();
        if resolved_path != resolved_root
            && !resolved_path.starts_with(&format!("{resolved_root}{}", std::path::MAIN_SEPARATOR))
        {
            return Err(format!(
                "Refusing to use path outside package install root: {resolved_path}"
            ));
        }
        Ok(resolved_path)
    }
}

/// `normalizeCommandName`'s suffix strip: `npm.cmd` and `npm.exe` are `npm`.
fn strip_binary_suffix(name: &str) -> String {
    let lower = name.to_ascii_lowercase();
    for suffix in [".cmd", ".exe"] {
        if lower.ends_with(suffix) {
            return name[..name.len() - suffix.len()].to_owned();
        }
    }
    name.to_owned()
}

impl DefaultPackageManager {
    /// `install`: install one source and report progress around it.
    ///
    /// # Errors
    ///
    /// The original's refusal for an untrusted project scope, `Path does not exist` for a local path,
    /// or whatever the package manager reported.
    pub async fn install(
        &self,
        settings: &SettingsManager,
        source: &str,
        local: bool,
    ) -> Result<(), String> {
        let parsed = self.parse_source(source);
        let scope = if local {
            SourceScope::Project
        } else {
            SourceScope::User
        };
        self.assert_scope(settings, scope)?;
        self.emit_progress(ProgressEvent::start(
            PackageAction::Install,
            source,
            format!("Installing {source}..."),
        ));
        let outcome = match &parsed {
            ParsedSource::Npm(npm) => self.install_npm(npm, scope, false, settings).await,
            ParsedSource::Git(git) => self.install_git(git, scope, settings).await,
            ParsedSource::Local(local_source) => {
                let resolved = self.resolve_path(&local_source.path);
                if Path::new(&resolved).exists() {
                    Ok(())
                } else {
                    Err(format!("Path does not exist: {resolved}"))
                }
            }
        };
        self.finish_progress(PackageAction::Install, source, outcome)
    }

    /// `installAndPersist`: install, then add the source to the settings.
    ///
    /// # Errors
    ///
    /// Whatever [`Self::install`] or the settings write reports.
    pub async fn install_and_persist(
        &self,
        settings: &mut SettingsManager,
        source: &str,
        local: bool,
    ) -> Result<(), String> {
        self.install(settings, source, local).await?;
        self.add_source_to_settings(settings, source, local)?;
        Ok(())
    }

    /// `remove`: uninstall one source, and report progress around it.
    ///
    /// A local source removes nothing: the file is the user's, and only the settings entry goes.
    ///
    /// # Errors
    ///
    /// The original's refusal for an untrusted project scope, or whatever the package manager
    /// reported.
    pub async fn remove(
        &self,
        settings: &SettingsManager,
        source: &str,
        local: bool,
    ) -> Result<(), String> {
        let parsed = self.parse_source(source);
        let scope = if local {
            SourceScope::Project
        } else {
            SourceScope::User
        };
        self.assert_scope(settings, scope)?;
        self.emit_progress(ProgressEvent::start(
            PackageAction::Remove,
            source,
            format!("Removing {source}..."),
        ));
        let outcome = match &parsed {
            ParsedSource::Npm(npm) => self.uninstall_npm(npm, scope, settings).await,
            ParsedSource::Git(git) => {
                self.remove_git(git, scope);
                Ok(())
            }
            ParsedSource::Local(_) => Ok(()),
        };
        self.finish_progress(PackageAction::Remove, source, outcome)
    }

    /// `removeAndPersist`: remove, then drop the settings entry.
    ///
    /// # Errors
    ///
    /// Whatever [`Self::remove`] or the settings write reports.
    pub async fn remove_and_persist(
        &self,
        settings: &mut SettingsManager,
        source: &str,
        local: bool,
    ) -> Result<bool, String> {
        self.remove(settings, source, local).await?;
        self.remove_source_from_settings(settings, source, local)
    }

    /// Emits `complete` or `error` for an operation that just finished, and passes its outcome on.
    fn finish_progress(
        &self,
        action: PackageAction,
        source: &str,
        outcome: Result<(), String>,
    ) -> Result<(), String> {
        match outcome {
            Ok(()) => {
                self.emit_progress(ProgressEvent::complete(action, source));
                Ok(())
            }
            Err(message) => {
                self.emit_progress(ProgressEvent::error(action, source, message.clone()));
                Err(message)
            }
        }
    }

    /// `update`: update every configured source, or only those a source names.
    ///
    /// # Errors
    ///
    /// `No matching package found for <source>` when a source was named and nothing matched, or
    /// whatever a package manager reported.
    pub async fn update(
        &self,
        settings: &SettingsManager,
        source: Option<&str>,
    ) -> Result<(), String> {
        let global_settings = settings.global_settings().clone();
        let project_settings = settings.project_settings().clone();
        let identity = source.map(|source| self.package_identity(source, None));
        let mut matched = false;
        let mut update_sources: Vec<ConfiguredUpdateSource> = Vec::new();

        for (document, scope) in [
            (&global_settings, InstalledScope::User),
            (&project_settings, InstalledScope::Project),
        ] {
            for package in packages_from_settings(document) {
                let source_str = package.source().to_owned();
                if let Some(identity) = &identity {
                    if &self.package_identity(&source_str, Some(scope.as_source_scope()))
                        != identity
                    {
                        continue;
                    }
                }
                matched = true;
                update_sources.push(ConfiguredUpdateSource {
                    source: source_str,
                    scope,
                });
            }
        }

        if let Some(source) = source {
            if !matched {
                let configured: Vec<PackageSource> = packages_from_settings(&global_settings)
                    .into_iter()
                    .chain(packages_from_settings(&project_settings))
                    .collect();
                return Err(self.build_no_matching_package_message(source, &configured));
            }
        }

        self.update_configured_sources(&update_sources, settings)
            .await
    }

    /// `updateConfiguredSources`: the npm and git halves of an update.
    ///
    /// Pinned npm versions are fixed; a pinned git ref is a configured checkout target, so it is
    /// included to reconcile an existing clone when the configured ref changes.
    async fn update_configured_sources(
        &self,
        sources: &[ConfiguredUpdateSource],
        settings: &SettingsManager,
    ) -> Result<(), String> {
        if self.offline() || sources.is_empty() {
            return Ok(());
        }

        let mut npm_candidates: Vec<NpmUpdateTarget> = Vec::new();
        let mut git_candidates: Vec<(ConfiguredUpdateSource, GitSource)> = Vec::new();
        for entry in sources {
            match self.parse_source(&entry.source) {
                ParsedSource::Npm(npm) => {
                    if !npm.pinned {
                        npm_candidates.push(NpmUpdateTarget {
                            source: entry.source.clone(),
                            scope: entry.scope,
                            parsed: npm,
                            installed_version: None,
                            target_version: None,
                        });
                    }
                }
                ParsedSource::Git(git) => git_candidates.push((entry.clone(), git)),
                ParsedSource::Local(_) => {}
            }
        }

        let mut npm_updates: Vec<NpmUpdateTarget> = Vec::new();
        for candidate in npm_candidates {
            let (should_update, installed_version, target_version) = self
                .should_update_npm_source(&candidate.parsed, candidate.scope, settings)
                .await;
            if should_update {
                npm_updates.push(NpmUpdateTarget {
                    installed_version,
                    target_version,
                    ..candidate
                });
            }
        }
        let user_updates: Vec<NpmUpdateTarget> = npm_updates
            .iter()
            .filter(|entry| entry.scope == InstalledScope::User)
            .cloned()
            .collect();
        let project_updates: Vec<NpmUpdateTarget> = npm_updates
            .iter()
            .filter(|entry| entry.scope == InstalledScope::Project)
            .cloned()
            .collect();
        if !user_updates.is_empty() {
            self.update_npm_batch(&user_updates, InstalledScope::User, settings)
                .await?;
        }
        if !project_updates.is_empty() {
            self.update_npm_batch(&project_updates, InstalledScope::Project, settings)
                .await?;
        }

        let mut git_updates: Vec<UpdatedPackage> = Vec::new();
        for (entry, git) in &git_candidates {
            self.emit_progress(ProgressEvent::start(
                PackageAction::Update,
                &entry.source,
                format!("Updating {}...", entry.source),
            ));
            let target_dir = self
                .get_git_install_path(git, entry.scope.as_source_scope())
                .unwrap_or_default();
            let from = self.get_git_head(&target_dir).await;
            let outcome = self
                .update_git(git, entry.scope.as_source_scope(), settings)
                .await;
            self.finish_progress(PackageAction::Update, &entry.source, outcome)?;
            let to = self.get_git_head(&target_dir).await;
            if from != to {
                git_updates.push(UpdatedPackage {
                    source: entry.source.clone(),
                    scope: entry.scope,
                    kind: PackageUpdateType::Git,
                    from,
                    to,
                });
            }
        }

        let mut updated: Vec<UpdatedPackage> = Vec::new();
        for entry in &npm_updates {
            let installed_path =
                self.get_managed_npm_install_path(&entry.parsed, entry.scope.as_source_scope());
            let to = if Path::new(&installed_path).exists() {
                self.get_installed_npm_version(&installed_path)
            } else {
                None
            };
            if to != entry.installed_version {
                updated.push(UpdatedPackage {
                    source: entry.source.clone(),
                    scope: entry.scope,
                    kind: PackageUpdateType::Npm,
                    from: entry.installed_version.clone(),
                    to,
                });
            }
        }
        // Git results are reported in configured order, independent of completion order.
        for (entry, _) in &git_candidates {
            if let Some(update) = git_updates
                .iter()
                .find(|update| update.source == entry.source && update.scope == entry.scope)
            {
                updated.push(update.clone());
            }
        }

        for package in &updated {
            let format = |value: &Option<String>| -> String {
                match value {
                    None => "(none)".to_owned(),
                    Some(value) => match package.kind {
                        // A commit hash is reported by its first seven characters.
                        PackageUpdateType::Git => value.chars().take(7).collect(),
                        PackageUpdateType::Npm => value.clone(),
                    },
                }
            };
            let scope_suffix = if package.scope == InstalledScope::Project {
                " (project)"
            } else {
                ""
            };
            self.emit_progress(ProgressEvent::line(
                ProgressEventKind::Result,
                PackageAction::Update,
                &package.source,
                format!(
                    "{}{scope_suffix} {} -> {}",
                    package.source,
                    format(&package.from),
                    format(&package.to)
                ),
            ));
        }
        Ok(())
    }

    /// `getGitHead`: the commit a checkout is on.
    async fn get_git_head(&self, target_dir: &str) -> Option<String> {
        if !Path::new(target_dir).exists() {
            return None;
        }
        let head = self
            .run_command_capture(
                "git",
                &["rev-parse".to_owned(), "HEAD".to_owned()],
                Some(target_dir),
                Some(NETWORK_TIMEOUT_MS),
                None,
            )
            .await
            .ok()?;
        let head = head.trim();
        (!head.is_empty()).then(|| head.to_owned())
    }

    /// `shouldUpdateNpmSource`: whether an installed npm package has a newer version.
    async fn should_update_npm_source(
        &self,
        source: &NpmSource,
        scope: InstalledScope,
        settings: &SettingsManager,
    ) -> (bool, Option<String>, Option<String>) {
        let installed_path = self.get_managed_npm_install_path(source, scope.as_source_scope());
        let installed_version = if Path::new(&installed_path).exists() {
            self.get_installed_npm_version(&installed_path)
        } else {
            None
        };
        let Some(installed_version) = installed_version else {
            return (true, None, None);
        };

        let package_spec = if source.version.is_some() {
            source.spec.as_str()
        } else {
            source.name.as_str()
        };
        match self
            .get_latest_npm_version(package_spec, source.range.as_deref(), settings)
            .await
        {
            Ok(target_version) => (
                npm_semver::gt_strings(&target_version, &installed_version),
                Some(installed_version),
                Some(target_version),
            ),
            // Preserve the existing update behaviour when the version lookup fails.
            Err(_) => (true, Some(installed_version), None),
        }
    }

    /// `updateNpmBatch`: install the newest versions of a scope's npm packages in one command.
    async fn update_npm_batch(
        &self,
        sources: &[NpmUpdateTarget],
        scope: InstalledScope,
        settings: &SettingsManager,
    ) -> Result<(), String> {
        if sources.is_empty() {
            return Ok(());
        }
        let (source_label, message) = match sources {
            [single] => (
                single.source.clone(),
                format!("Updating {}...", single.source),
            ),
            _ => (
                format!("{} npm packages", scope.as_str()),
                format!("Updating {} npm packages...", scope.as_str()),
            ),
        };
        // An unversioned spec installs `name@latest`: a bare `npm install name` would keep the range
        // already saved in the managed package.json.
        let specs: Vec<String> = sources
            .iter()
            .map(|entry| {
                if entry.parsed.version.is_some() {
                    entry.parsed.spec.clone()
                } else {
                    format!("{}@latest", entry.parsed.name)
                }
            })
            .collect();

        self.emit_progress(ProgressEvent::start(
            PackageAction::Update,
            &source_label,
            message,
        ));
        let outcome = self
            .install_npm_batch(&specs, scope.as_source_scope(), settings)
            .await;
        self.finish_progress(PackageAction::Update, &source_label, outcome)?;
        self.report_unchanged_npm_updates(sources, scope);
        Ok(())
    }

    /// `reportUnchangedNpmUpdates`: warn when an announced update did not change the version.
    ///
    /// npm can resolve stale registry metadata right after a publish and install the old version
    /// without an error, so the warning is the only sign the update did nothing.
    fn report_unchanged_npm_updates(&self, sources: &[NpmUpdateTarget], scope: InstalledScope) {
        for entry in sources {
            let (Some(installed_version), Some(target_version)) =
                (&entry.installed_version, &entry.target_version)
            else {
                continue;
            };
            let installed_path =
                self.get_managed_npm_install_path(&entry.parsed, scope.as_source_scope());
            let Some(version_after) = self.get_installed_npm_version(&installed_path) else {
                continue;
            };
            if &version_after != installed_version {
                continue;
            }
            self.emit_progress(ProgressEvent::line(
                ProgressEventKind::Progress,
                PackageAction::Update,
                &entry.source,
                format!(
                    "{} is still {version_after} (registry reports {target_version}); npm registry metadata may be stale, try again in a few minutes",
                    entry.source
                ),
            ));
        }
    }

    /// `installNpmBatch`: install several specs into a scope's managed root.
    async fn install_npm_batch(
        &self,
        specs: &[String],
        scope: SourceScope,
        settings: &SettingsManager,
    ) -> Result<(), String> {
        let install_root = self.get_npm_install_root(scope, false)?;
        self.ensure_npm_project(&install_root);
        let args = self.get_npm_install_args(specs, &install_root, settings)?;
        self.run_npm_command(&args, None, settings).await
    }

    /// `installNpm`: install one npm source.
    async fn install_npm(
        &self,
        source: &NpmSource,
        scope: SourceScope,
        temporary: bool,
        settings: &SettingsManager,
    ) -> Result<(), String> {
        let install_root = self.get_npm_install_root(scope, temporary)?;
        self.ensure_npm_project(&install_root);
        let args =
            self.get_npm_install_args(std::slice::from_ref(&source.spec), &install_root, settings)?;
        self.run_npm_command(&args, None, settings).await
    }

    /// `uninstallNpm`: uninstall one npm source, when the scope has a managed root at all.
    async fn uninstall_npm(
        &self,
        source: &NpmSource,
        scope: SourceScope,
        settings: &SettingsManager,
    ) -> Result<(), String> {
        let root = self.get_npm_install_root(scope, false)?;
        if !Path::new(&root).exists() {
            return Ok(());
        }
        // npm writes broken nested package-lock.json paths when --prefix goes through a symlink.
        let install_root = std::fs::canonicalize(&root)
            .map(|path| path.to_string_lossy().into_owned())
            .unwrap_or(root);
        let package_manager = self.get_package_manager_name(settings)?;
        if package_manager == "bun" {
            return self
                .run_npm_command(
                    &[
                        "uninstall".to_owned(),
                        source.name.clone(),
                        "--cwd".to_owned(),
                        install_root,
                    ],
                    None,
                    settings,
                )
                .await;
        }
        let mut args = vec![
            "uninstall".to_owned(),
            source.name.clone(),
            "--prefix".to_owned(),
            install_root,
        ];
        if package_manager != "pnpm" {
            args.push("--legacy-peer-deps".to_owned());
            args.push("--no-audit".to_owned());
            args.push("--no-fund".to_owned());
        }
        self.run_npm_command(&args, None, settings).await
    }

    /// `ensureNpmProject`: the managed root, its `.gitignore` and its `package.json`.
    ///
    /// `markPathIgnoredByCloudSync` is not called; see the module header.
    fn ensure_npm_project(&self, install_root: &str) {
        if !Path::new(install_root).exists() {
            let _ = std::fs::create_dir_all(install_root);
        }
        self.ensure_git_ignore(install_root);
        let package_json_path = join(install_root, "package.json");
        if !Path::new(&package_json_path).exists() {
            // `JSON.stringify({ name, private: true }, null, 2)`, which writes no trailing newline.
            let document =
                format!("{{\n  \"name\": \"{NPM_PROJECT_NAME}\",\n  \"private\": true\n}}");
            let _ = std::fs::write(&package_json_path, document);
        }
    }

    /// `ensureGitIgnore`: a directory whose contents are all ignored but its own `.gitignore`.
    fn ensure_git_ignore(&self, dir: &str) {
        if !Path::new(dir).exists() {
            let _ = std::fs::create_dir_all(dir);
        }
        let ignore_path = join(dir, ".gitignore");
        if !Path::new(&ignore_path).exists() {
            let _ = std::fs::write(&ignore_path, "*\n!.gitignore\n");
        }
    }
}

/// What a checkout's upstream resolves to, `getLocalGitUpdateTarget`'s answer.
struct GitUpdateTarget {
    /// The ref to reset to, e.g. `@{upstream}`.
    ref_name: String,
    /// The fetch that brings that ref's commit into the checkout.
    fetch_args: Vec<String>,
}

impl DefaultPackageManager {
    /// `installGit`: clone a repository, or reconcile an existing checkout.
    async fn install_git(
        &self,
        source: &GitSource,
        scope: SourceScope,
        settings: &SettingsManager,
    ) -> Result<(), String> {
        let target_dir = self.get_git_install_path(source, scope)?;
        if Path::new(&target_dir).exists() {
            if let Some(git_ref) = &source.spec_ref {
                return self
                    .ensure_git_ref(
                        &target_dir,
                        &["fetch".to_owned(), "origin".to_owned(), git_ref.clone()],
                        "FETCH_HEAD",
                        settings,
                    )
                    .await;
            }
            let target = self.get_local_git_update_target(&target_dir).await;
            return self
                .ensure_git_ref(&target_dir, &target.fetch_args, &target.ref_name, settings)
                .await;
        }
        let git_root = self.get_git_install_root(scope);
        if let Some(root) = &git_root {
            self.ensure_git_ignore(root);
        }
        let _ = std::fs::create_dir_all(dirname(&target_dir));
        let _ = std::fs::remove_file(self.get_git_update_marker_path(&target_dir));

        let outcome = self.clone_into(source, &target_dir, settings).await;
        if outcome.is_err() {
            let _ = std::fs::remove_dir_all(&target_dir);
            self.prune_empty_git_parents(&target_dir, git_root.as_deref());
        }
        outcome
    }

    /// The body of `installGit`'s clone, split out so its failure has one cleanup path.
    async fn clone_into(
        &self,
        source: &GitSource,
        target_dir: &str,
        settings: &SettingsManager,
    ) -> Result<(), String> {
        self.run_command(
            "git",
            &[
                "clone".to_owned(),
                source.repo.clone(),
                target_dir.to_owned(),
            ],
            None,
        )
        .await?;
        if let Some(git_ref) = &source.spec_ref {
            self.run_command(
                "git",
                &["checkout".to_owned(), git_ref.clone()],
                Some(target_dir),
            )
            .await?;
        }
        if Path::new(&join(target_dir, "package.json")).exists() {
            let args = self.get_git_dependency_install_args(settings)?;
            self.run_npm_command(&args, Some(target_dir), settings)
                .await?;
        }
        Ok(())
    }

    /// `updateGit`: bring an existing checkout to its configured ref or its upstream.
    async fn update_git(
        &self,
        source: &GitSource,
        scope: SourceScope,
        settings: &SettingsManager,
    ) -> Result<(), String> {
        let target_dir = self.get_git_install_path(source, scope)?;
        if !Path::new(&target_dir).exists() {
            return self.install_git(source, scope, settings).await;
        }
        if let Some(git_ref) = &source.spec_ref {
            return self
                .ensure_git_ref(
                    &target_dir,
                    &["fetch".to_owned(), "origin".to_owned(), git_ref.clone()],
                    "FETCH_HEAD",
                    settings,
                )
                .await;
        }
        let target = self.get_local_git_update_target(&target_dir).await;
        self.ensure_git_ref(&target_dir, &target.fetch_args, &target.ref_name, settings)
            .await
    }

    /// `getLocalGitUpdateTarget`: the upstream a checkout follows, and how to fetch it.
    ///
    /// A checkout with no usable upstream falls back to `origin/HEAD`, which `git remote set-head`
    /// resolves first; the branch name is only known when `symbolic-ref` reports one.
    async fn get_local_git_update_target(&self, installed_path: &str) -> GitUpdateTarget {
        let upstream = self
            .run_command_capture(
                "git",
                &[
                    "rev-parse".to_owned(),
                    "--abbrev-ref".to_owned(),
                    "@{upstream}".to_owned(),
                ],
                Some(installed_path),
                Some(NETWORK_TIMEOUT_MS),
                None,
            )
            .await;
        if let Ok(upstream) = upstream {
            let trimmed = upstream.trim();
            if let Some(branch) = trimmed.strip_prefix("origin/") {
                if !branch.is_empty() {
                    return GitUpdateTarget {
                        ref_name: "@{upstream}".to_owned(),
                        fetch_args: vec![
                            "fetch".to_owned(),
                            "--prune".to_owned(),
                            "--no-tags".to_owned(),
                            "origin".to_owned(),
                            format!("+refs/heads/{branch}:refs/remotes/origin/{branch}"),
                        ],
                    };
                }
            }
        }

        // No usable upstream: point `origin/HEAD` at the remote's default branch first.
        let _ = self
            .run_command(
                "git",
                &[
                    "remote".to_owned(),
                    "set-head".to_owned(),
                    "origin".to_owned(),
                    "-a".to_owned(),
                ],
                Some(installed_path),
            )
            .await;
        let origin_head_ref = self
            .run_command_capture(
                "git",
                &[
                    "symbolic-ref".to_owned(),
                    "refs/remotes/origin/HEAD".to_owned(),
                ],
                Some(installed_path),
                Some(NETWORK_TIMEOUT_MS),
                None,
            )
            .await
            .unwrap_or_default();
        let branch = origin_head_ref
            .trim()
            .strip_prefix("refs/remotes/origin/")
            .unwrap_or("")
            .to_owned();
        let fetch_args = if branch.is_empty() {
            vec![
                "fetch".to_owned(),
                "--prune".to_owned(),
                "--no-tags".to_owned(),
                "origin".to_owned(),
                "+HEAD:refs/remotes/origin/HEAD".to_owned(),
            ]
        } else {
            vec![
                "fetch".to_owned(),
                "--prune".to_owned(),
                "--no-tags".to_owned(),
                "origin".to_owned(),
                format!("+refs/heads/{branch}:refs/remotes/origin/{branch}"),
            ]
        };
        GitUpdateTarget {
            ref_name: "origin/HEAD".to_owned(),
            fetch_args,
        }
    }

    /// `ensureGitRef`: fetch the ref, and reset to it only when the checkout is behind it.
    async fn ensure_git_ref(
        &self,
        target_dir: &str,
        fetch_args: &[String],
        ref_name: &str,
        settings: &SettingsManager,
    ) -> Result<(), String> {
        // Only the ref that will be reset to is fetched, which avoids unrelated branch and tag noise.
        self.run_command("git", fetch_args, Some(target_dir))
            .await?;

        let local_head = self
            .run_command_capture(
                "git",
                &["rev-parse".to_owned(), "HEAD".to_owned()],
                Some(target_dir),
                Some(NETWORK_TIMEOUT_MS),
                None,
            )
            .await?;
        let commit_ref = format!("{ref_name}^{{commit}}");
        let target_head = self
            .run_command_capture(
                "git",
                &["rev-parse".to_owned(), commit_ref.clone()],
                Some(target_dir),
                Some(NETWORK_TIMEOUT_MS),
                None,
            )
            .await?;
        let marker_path = self.get_git_update_marker_path(target_dir);
        if local_head.trim() == target_head.trim() {
            if Path::new(&marker_path).exists() {
                self.clean_and_install_git_dependencies(target_dir, &marker_path, settings)
                    .await;
            } else {
                self.repair_missing_git_dependencies(target_dir, settings)
                    .await;
            }
            return Ok(());
        }

        let _ = std::fs::write(&marker_path, "");
        self.run_command(
            "git",
            &["reset".to_owned(), "--hard".to_owned(), commit_ref],
            Some(target_dir),
        )
        .await?;
        self.clean_and_install_git_dependencies(target_dir, &marker_path, settings)
            .await;
        Ok(())
    }

    /// `cleanAndInstallGitDependencies`: remove untracked files, then install dependencies.
    ///
    /// On Windows a file another process loaded cannot be deleted, so `git clean` fails; the
    /// dependencies are still installed for the new commit and the marker is kept so the next update
    /// retries the clean.
    async fn clean_and_install_git_dependencies(
        &self,
        target_dir: &str,
        marker_path: &str,
        settings: &SettingsManager,
    ) {
        let cleaned = match self
            .run_command(
                "git",
                &["clean".to_owned(), "-fdx".to_owned()],
                Some(target_dir),
            )
            .await
        {
            Ok(()) => true,
            Err(reason) => {
                self.emit_progress(ProgressEvent::line(
                    ProgressEventKind::Progress,
                    PackageAction::Update,
                    target_dir,
                    format!(
                        "Could not remove all untracked files in {target_dir} ({reason}). Files may be in use by another dpi session; close it and run the update again."
                    ),
                ));
                false
            }
        };

        if Path::new(&join(target_dir, "package.json")).exists() {
            if let Ok(args) = self.get_git_dependency_install_args(settings) {
                let _ = self
                    .run_npm_command(&args, Some(target_dir), settings)
                    .await;
            }
        }
        if cleaned {
            let _ = std::fs::remove_file(marker_path);
        }
    }

    /// `hasMissingGitDependencies`: whether a checkout's `dependencies` are absent from `node_modules`.
    fn has_missing_git_dependencies(&self, target_dir: &str) -> bool {
        let package_json_path = join(target_dir, "package.json");
        if !Path::new(&package_json_path).exists() {
            return false;
        }
        let Ok(content) = std::fs::read_to_string(&package_json_path) else {
            return false;
        };
        let Ok(manifest) = serde_json::from_str::<Json>(strip_bom(&content)) else {
            return false;
        };
        let Some(dependencies) = manifest.get("dependencies").and_then(Json::as_object) else {
            return false;
        };
        let node_modules_dir =
            resolve_path("node_modules", target_dir, &PathInputOptions::default());
        let separator = std::path::MAIN_SEPARATOR;
        dependencies.keys().any(|name| {
            let dependency_path =
                resolve_path(name, &node_modules_dir, &PathInputOptions::default());
            if !dependency_path.starts_with(&format!("{node_modules_dir}{separator}")) {
                return false;
            }
            !Path::new(&dependency_path).exists()
        })
    }

    /// `repairMissingGitDependencies`: install a checkout's dependencies when they are missing.
    async fn repair_missing_git_dependencies(&self, target_dir: &str, settings: &SettingsManager) {
        if !self.has_missing_git_dependencies(target_dir) {
            return;
        }
        if let Ok(args) = self.get_git_dependency_install_args(settings) {
            let _ = self
                .run_npm_command(&args, Some(target_dir), settings)
                .await;
        }
    }

    /// `getGitUpdateMarkerPath`: the marker that records an interrupted update.
    fn get_git_update_marker_path(&self, target_dir: &str) -> String {
        join(
            &dirname(target_dir),
            &format!(".{}.dpi-update-incomplete", basename(target_dir)),
        )
    }

    /// `refreshTemporaryGitSource`: bring a `-e` checkout up to date, keeping it when that fails.
    async fn refresh_temporary_git_source(
        &self,
        source: &GitSource,
        source_str: &str,
        installed_path: &str,
        settings: &SettingsManager,
    ) {
        if self.offline() {
            return;
        }
        // A ref can name a moving branch, so refs are refreshed too. The network call is skipped only
        // when the ref is a commit already checked out.
        if let Some(git_ref) = &source.spec_ref {
            if is_commit_hash(git_ref) {
                let head = self
                    .run_command_capture(
                        "git",
                        &["rev-parse".to_owned(), "HEAD".to_owned()],
                        Some(installed_path),
                        Some(NETWORK_TIMEOUT_MS),
                        None,
                    )
                    .await
                    .unwrap_or_default();
                if head
                    .trim()
                    .to_ascii_lowercase()
                    .starts_with(&git_ref.to_ascii_lowercase())
                {
                    return;
                }
            }
        }
        self.emit_progress(ProgressEvent::start(
            PackageAction::Pull,
            source_str,
            format!("Refreshing {source_str}..."),
        ));
        // A refresh that fails keeps the cached checkout, which is a warning rather than a failure.
        let outcome = match self
            .update_git(source, SourceScope::Temporary, settings)
            .await
        {
            Ok(()) => Ok(()),
            Err(_) => Ok(()),
        };
        let _ = self.finish_progress(PackageAction::Pull, source_str, outcome);
    }

    /// `removeGit`: delete a checkout, its marker, and the directories it leaves empty.
    fn remove_git(&self, source: &GitSource, scope: SourceScope) {
        let Ok(target_dir) = self.get_git_install_path(source, scope) else {
            return;
        };
        let _ = std::fs::remove_dir_all(&target_dir);
        let _ = std::fs::remove_file(self.get_git_update_marker_path(&target_dir));
        self.prune_empty_git_parents(&target_dir, self.get_git_install_root(scope).as_deref());
    }

    /// `pruneEmptyGitParents`: remove the host directories a deleted checkout leaves behind.
    fn prune_empty_git_parents(&self, target_dir: &str, install_root: Option<&str>) {
        let Some(install_root) = install_root else {
            return;
        };
        let resolved_root = resolve_path(install_root, install_root, &PathInputOptions::default());
        let mut current = dirname(target_dir);
        while current.starts_with(&resolved_root) && current != resolved_root {
            if !Path::new(&current).exists() {
                current = dirname(&current);
                continue;
            }
            let has_entries = std::fs::read_dir(&current)
                .map(|entries| entries.count() > 0)
                .unwrap_or(true);
            if has_entries {
                break;
            }
            if std::fs::remove_dir_all(&current).is_err() {
                break;
            }
            current = dirname(&current);
        }
    }

    /// `getInstalledNpmVersion`: the version an installed package's `package.json` names.
    fn get_installed_npm_version(&self, installed_path: &str) -> Option<String> {
        let package_json_path = join(installed_path, "package.json");
        if !Path::new(&package_json_path).exists() {
            return None;
        }
        let content = std::fs::read_to_string(&package_json_path).ok()?;
        let package: Json = serde_json::from_str(strip_bom(&content)).ok()?;
        package
            .get("version")
            .and_then(Json::as_str)
            .map(str::to_owned)
    }

    /// `getLatestNpmVersion`: what the registry says the newest version is.
    ///
    /// `npm view <spec> version --json` answers a string for one version and an array for several; a
    /// range picks the newest member of the array, otherwise the highest version wins.
    async fn get_latest_npm_version(
        &self,
        package_spec: &str,
        range: Option<&str>,
        settings: &SettingsManager,
    ) -> Result<String, String> {
        let (command, mut args) = self.get_npm_command(settings)?;
        args.extend([
            "view".to_owned(),
            package_spec.to_owned(),
            "version".to_owned(),
            "--json".to_owned(),
        ]);
        let stdout = self
            .run_command_capture(
                &command,
                &args,
                Some(&self.cwd),
                Some(NETWORK_TIMEOUT_MS),
                None,
            )
            .await?;
        let raw = stdout.trim();
        if raw.is_empty() {
            return Err("Empty response from npm view".to_owned());
        }
        let parsed: Json = serde_json::from_str(raw)
            .map_err(|_| "Unexpected response from npm view".to_owned())?;
        if let Some(version) = parsed.as_str() {
            return Ok(version.to_owned());
        }
        if let Some(versions) = parsed.as_array() {
            let versions: Vec<String> = versions
                .iter()
                .filter_map(Json::as_str)
                .filter(|version| !version.is_empty())
                .map(str::to_owned)
                .collect();
            if let Some(range) = range {
                if let Some(latest) = npm_semver::max_satisfying(&versions, range) {
                    return Ok(latest.clone());
                }
            } else if let Some(latest) = newest_version(&versions) {
                return Ok(latest);
            }
        }
        Err("Unexpected response from npm view".to_owned())
    }

    /// `installedNpmMatchesConfiguredVersion`: whether the installed version satisfies the range.
    fn installed_npm_matches_configured_version(
        &self,
        source: &NpmSource,
        installed_path: &str,
    ) -> bool {
        let Some(installed_version) = self.get_installed_npm_version(installed_path) else {
            return false;
        };
        match &source.range {
            Some(range) => npm_semver::satisfies(&installed_version, range),
            None => true,
        }
    }

    /// `npmHasAvailableUpdate`: whether the registry has a newer version than the installed one.
    async fn npm_has_available_update(
        &self,
        source: &NpmSource,
        installed_path: &str,
        settings: &SettingsManager,
    ) -> bool {
        if self.offline() {
            return false;
        }
        let Some(installed_version) = self.get_installed_npm_version(installed_path) else {
            return false;
        };
        let package_spec = if source.version.is_some() {
            source.spec.as_str()
        } else {
            source.name.as_str()
        };
        match self
            .get_latest_npm_version(package_spec, source.range.as_deref(), settings)
            .await
        {
            Ok(target_version) => npm_semver::gt_strings(&target_version, &installed_version),
            Err(_) => false,
        }
    }

    /// `gitHasAvailableUpdate`: whether the remote's head differs from the checkout's.
    async fn git_has_available_update(&self, installed_path: &str) -> bool {
        if self.offline() {
            return false;
        }
        let Ok(local_head) = self
            .run_command_capture(
                "git",
                &["rev-parse".to_owned(), "HEAD".to_owned()],
                Some(installed_path),
                Some(NETWORK_TIMEOUT_MS),
                None,
            )
            .await
        else {
            return false;
        };
        let Ok(remote_head) = self.get_remote_git_head(installed_path).await else {
            return false;
        };
        local_head.trim() != remote_head.trim()
    }

    /// `getRemoteGitHead`: the commit the tracked remote branch, or else `HEAD`, names.
    async fn get_remote_git_head(&self, installed_path: &str) -> Result<String, String> {
        if let Some(upstream_ref) = self.get_git_upstream_ref(installed_path).await {
            let remote_head = self
                .run_git_remote_command(installed_path, &["ls-remote", "origin", &upstream_ref])
                .await?;
            if let Some(commit) = first_commit(&remote_head) {
                return Ok(commit);
            }
        }
        let remote_head = self
            .run_git_remote_command(installed_path, &["ls-remote", "origin", "HEAD"])
            .await?;
        head_commit(&remote_head).ok_or_else(|| "Failed to determine remote HEAD".to_owned())
    }

    /// `getGitUpstreamRef`: the `refs/heads/...` a checkout tracks on `origin`.
    async fn get_git_upstream_ref(&self, installed_path: &str) -> Option<String> {
        let upstream = self
            .run_command_capture(
                "git",
                &[
                    "rev-parse".to_owned(),
                    "--abbrev-ref".to_owned(),
                    "@{upstream}".to_owned(),
                ],
                Some(installed_path),
                Some(NETWORK_TIMEOUT_MS),
                None,
            )
            .await
            .ok()?;
        let branch = upstream.trim().strip_prefix("origin/")?;
        (!branch.is_empty()).then(|| format!("refs/heads/{branch}"))
    }

    /// `runGitRemoteCommand`: a git command that talks to the remote, with prompting disabled.
    async fn run_git_remote_command(
        &self,
        installed_path: &str,
        args: &[&str],
    ) -> Result<String, String> {
        let args: Vec<String> = args.iter().map(|argument| (*argument).to_owned()).collect();
        let mut env = std::collections::BTreeMap::new();
        env.insert("GIT_TERMINAL_PROMPT".to_owned(), "0".to_owned());
        self.run_command_capture(
            "git",
            &args,
            Some(installed_path),
            Some(NETWORK_TIMEOUT_MS),
            Some(env),
        )
        .await
    }

    /// `checkForAvailableUpdates`: which configured packages have a newer version available.
    pub async fn check_for_available_updates(
        &self,
        settings: &SettingsManager,
    ) -> Vec<PackageUpdate> {
        if self.offline() {
            return Vec::new();
        }
        let global_settings = settings.global_settings().clone();
        let project_settings = settings.project_settings().clone();
        let mut all_packages: Vec<ScopedPackage> = Vec::new();
        for package in packages_from_settings(&project_settings) {
            all_packages.push(ScopedPackage {
                source: package,
                scope: SourceScope::Project,
            });
        }
        for package in packages_from_settings(&global_settings) {
            all_packages.push(ScopedPackage {
                source: package,
                scope: SourceScope::User,
            });
        }
        let package_sources = self.dedupe_packages(&all_packages);

        let mut updates: Vec<PackageUpdate> = Vec::new();
        for entry in package_sources
            .iter()
            .filter(|entry| entry.scope != SourceScope::Temporary)
        {
            let source = entry.source.source().to_owned();
            let parsed = self.parse_source(&source);
            let scope = InstalledScope::from(entry.scope);
            match &parsed {
                ParsedSource::Local(_) => continue,
                ParsedSource::Npm(npm) => {
                    if npm.pinned {
                        continue;
                    }
                    let installed_path = self.get_npm_install_path(npm, entry.scope, settings);
                    if !Path::new(&installed_path).exists() {
                        continue;
                    }
                    if !self
                        .npm_has_available_update(npm, &installed_path, settings)
                        .await
                    {
                        continue;
                    }
                    updates.push(PackageUpdate {
                        source,
                        display_name: npm.name.clone(),
                        kind: PackageUpdateType::Npm,
                        scope,
                    });
                }
                ParsedSource::Git(git) => {
                    if git.pinned {
                        continue;
                    }
                    let installed_path = self
                        .get_git_install_path(git, entry.scope)
                        .unwrap_or_default();
                    if !Path::new(&installed_path).exists() {
                        continue;
                    }
                    if !self.git_has_available_update(&installed_path).await {
                        continue;
                    }
                    updates.push(PackageUpdate {
                        source,
                        display_name: format!("{}/{}", git.host, git.path),
                        kind: PackageUpdateType::Git,
                        scope,
                    });
                }
            }
        }
        updates
    }
}

/// The newest version of a list, `[...versions].sort(rcompare)[0]`.
fn newest_version(versions: &[String]) -> Option<String> {
    let mut best: Option<(npm_semver::Version, &String)> = None;
    for version in versions {
        let Some(parsed) = npm_semver::Version::parse(version) else {
            continue;
        };
        let replaces = match &best {
            Some((current, _)) => npm_semver::rcompare(&parsed, current).is_lt(),
            None => true,
        };
        if replaces {
            best = Some((parsed, version));
        }
    }
    best.map(|(_, version)| version.clone())
}

/// `resolvePackageSources`'s helper: whether a git ref is a commit hash.
fn is_commit_hash(git_ref: &str) -> bool {
    (7..=64).contains(&git_ref.len())
        && git_ref
            .chars()
            .all(|character| character.is_ascii_hexdigit())
}

impl DefaultPackageManager {
    /// `spawnCommand`: start a command whose output goes to the terminal.
    ///
    /// With a TUI owning stdout, the original shares the parent's stderr for both streams
    /// (`["ignore", 2, 2]`). A Rust child cannot be handed a descriptor this process does not own, so
    /// stdout is piped and forwarded to `output_guard::write_stdout`, which is the same destination.
    fn spawn_command(
        &self,
        command: &str,
        args: &[String],
        cwd: Option<&str>,
    ) -> Result<tokio::process::Child, String> {
        let diverted = output_guard::is_stdout_taken_over();
        let options = SpawnOptions {
            cwd: cwd.map(PathBuf::from),
            env: Some(get_env()),
            stdin: if diverted {
                ChildStdio::Null
            } else {
                ChildStdio::Inherit
            },
            stdout: if diverted {
                ChildStdio::Piped
            } else {
                ChildStdio::Inherit
            },
            stderr: ChildStdio::Inherit,
        };
        spawn_process(command, args, &options).map_err(|error| error.to_string())
    }

    /// `runCommand`: run a command, and fail on a non-zero exit.
    async fn run_command(
        &self,
        command: &str,
        args: &[String],
        cwd: Option<&str>,
    ) -> Result<(), String> {
        if self.command_output == PackageCommandOutput::Capture {
            return self.run_command_captured(command, args, cwd).await;
        }
        let mut child = self.spawn_command(command, args, cwd)?;
        // Only present when the guard diverted stdout; the forwarder ends when the pipe closes.
        let forwarder = child.stdout.take().map(|mut stdout| {
            tokio::spawn(async move {
                let mut buffer = [0u8; 8192];
                loop {
                    match tokio::io::AsyncReadExt::read(&mut stdout, &mut buffer).await {
                        Ok(0) | Err(_) => break,
                        Ok(count) => {
                            let text = String::from_utf8_lossy(&buffer[..count]).into_owned();
                            let _ = output_guard::write_stdout(&text);
                        }
                    }
                }
            })
        });
        let status = child.wait().await.map_err(|error| error.to_string())?;
        if let Some(forwarder) = forwarder {
            let _ = forwarder.await;
        }
        match status.code() {
            Some(0) => Ok(()),
            // A signal leaves no code; the original interpolates `null`, so the message says so.
            code => Err(format!(
                "{command} {} failed with code {}",
                args.join(" "),
                code.map_or_else(|| "null".to_owned(), |code| code.to_string())
            )),
        }
    }

    /// `runCommandCaptured`: run a command with its output captured, for a host that draws on the
    /// terminal. Git and ssh are made non-interactive, and only the end of the output is kept.
    async fn run_command_captured(
        &self,
        command: &str,
        args: &[String],
        cwd: Option<&str>,
    ) -> Result<(), String> {
        let child = spawn_process(
            command,
            args,
            &SpawnOptions {
                cwd: cwd.map(PathBuf::from),
                env: Some(get_non_interactive_git_env(get_env())),
                stdin: ChildStdio::Null,
                stdout: ChildStdio::Piped,
                stderr: ChildStdio::Piped,
            },
        )
        .map_err(|error| error.to_string())?;
        // Waits for the pipes too, but not for a background process an npm script left holding them.
        let result = wait_for_child_process(child)
            .await
            .map_err(|error| error.to_string())?;
        let code = result.exit_code;
        if code == Some(0) {
            return Ok(());
        }
        // The original appends both streams to one buffer in arrival order; the port concatenates
        // them, which is the same text unless stdout and stderr interleave, and keeps the tail.
        let mut output = String::from_utf8_lossy(&result.stdout).into_owned();
        output.push_str(&String::from_utf8_lossy(&result.stderr));
        let characters: Vec<char> = output.chars().collect();
        let start = characters.len().saturating_sub(CAPTURED_OUTPUT_TAIL_CHARS);
        let tail = characters[start..]
            .iter()
            .collect::<String>()
            .trim()
            .to_owned();
        let hint = if command == "git" && git_prompt_failure().is_match(&tail) {
            format!("\n{GIT_CREDENTIALS_HINT}")
        } else {
            String::new()
        };
        let tail_text = if tail.is_empty() {
            String::new()
        } else {
            format!(":\n{tail}")
        };
        Err(format!(
            "{command} {} failed with code {}{tail_text}{hint}",
            args.join(" "),
            code.map_or_else(|| "null".to_owned(), |code| code.to_string())
        ))
    }

    /// `runCommandCapture`: run a command and answer its trimmed stdout.
    ///
    /// `timeout_ms` kills the child when it runs out; `env` is merged over the process environment,
    /// which is how a git command is made non-interactive for one call.
    async fn run_command_capture(
        &self,
        command: &str,
        args: &[String],
        cwd: Option<&str>,
        timeout_ms: Option<u64>,
        env: Option<std::collections::BTreeMap<String, String>>,
    ) -> Result<String, String> {
        let mut environment = get_env();
        if let Some(extra) = env {
            environment.extend(extra);
        }
        let child = spawn_process(
            command,
            args,
            &SpawnOptions {
                cwd: cwd.map(PathBuf::from),
                env: Some(environment),
                stdin: ChildStdio::Null,
                stdout: ChildStdio::Piped,
                stderr: ChildStdio::Piped,
            },
        )
        .map_err(|error| error.to_string())?;

        let result = match timeout_ms {
            Some(timeout_ms) => {
                // A timeout drops the wait, and the child with it. The original kills it; tokio only
                // kills on drop when the `Command` asked for that, and `spawn_process` owns the
                // `Command`, so a timed-out command is left to finish on its own. The error text and
                // the failure are the same.
                match tokio::time::timeout(
                    std::time::Duration::from_millis(timeout_ms),
                    wait_for_child_process(child),
                )
                .await
                {
                    Err(_) => {
                        return Err(format!(
                            "{command} {} timed out after {timeout_ms}ms",
                            args.join(" ")
                        ));
                    }
                    Ok(result) => result.map_err(|error| error.to_string())?,
                }
            }
            None => wait_for_child_process(child)
                .await
                .map_err(|error| error.to_string())?,
        };

        let stderr = String::from_utf8_lossy(&result.stderr).into_owned();
        let stdout = String::from_utf8_lossy(&result.stdout).into_owned();
        if result.exit_code == Some(0) {
            return Ok(stdout.trim().to_owned());
        }
        let exit_status = match result.exit_code {
            Some(code) => format!("code {code}"),
            // The original reports the signal's name; this crate's wait does not capture it.
            None => "signal unknown".to_owned(),
        };
        let detail = if stderr.is_empty() { stdout } else { stderr };
        Err(format!(
            "{command} {} failed with {exit_status}: {detail}",
            args.join(" ")
        ))
    }

    /// `runCommandSync`: run a command to completion on this thread, and trim its output.
    fn run_command_sync(&self, command: &str, args: &[String]) -> Result<String, String> {
        let options = SpawnOptions {
            cwd: None,
            env: Some(get_env()),
            stdin: ChildStdio::Null,
            stdout: ChildStdio::Piped,
            stderr: ChildStdio::Piped,
        };
        let output = spawn_process_sync(command, args, &options)
            .map_err(|error| format!("Failed to run {command} {}: {error}", args.join(" ")))?;
        if output.status != Some(0) {
            let detail = if output.stderr.is_empty() {
                output.stdout
            } else {
                output.stderr
            };
            return Err(format!(
                "Failed to run {command} {}: {detail}",
                args.join(" ")
            ));
        }
        let text = if output.stdout.is_empty() {
            output.stderr
        } else {
            output.stdout
        };
        Ok(text.trim().to_owned())
    }

    /// `runNpmCommand`: the configured npm invocation with these arguments.
    async fn run_npm_command(
        &self,
        args: &[String],
        cwd: Option<&str>,
        settings: &SettingsManager,
    ) -> Result<(), String> {
        let (command, mut all_args) = self.get_npm_command(settings)?;
        all_args.extend(args.iter().cloned());
        self.run_command(&command, &all_args, cwd).await
    }

    /// `runNpmCommandSync`: the synchronous variant, whose stdout is the answer.
    fn run_npm_command_sync(
        &self,
        args: &[String],
        settings: &SettingsManager,
    ) -> Result<String, String> {
        let (command, mut all_args) = self.get_npm_command(settings)?;
        all_args.extend(args.iter().cloned());
        self.run_command_sync(&command, &all_args)
    }
}

/// `getRemoteGitHead`'s first commit hash: `^([0-9a-f]{40})\s+`, at the start of any line.
fn first_commit(remote_head: &str) -> Option<String> {
    static PATTERN: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    let pattern = PATTERN.get_or_init(|| {
        Regex::new(r"(?m)^([0-9a-f]{40})[ \t]+").expect("the commit pattern compiles")
    });
    pattern
        .captures(remote_head)
        .and_then(|captures| captures.get(1))
        .map(|commit| commit.as_str().to_owned())
}

/// `^([0-9a-f]{40})\s+HEAD$`, at the start of any line: the remote's default branch commit.
fn head_commit(remote_head: &str) -> Option<String> {
    static PATTERN: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    let pattern = PATTERN.get_or_init(|| {
        Regex::new(r"(?m)^([0-9a-f]{40})[ \t]+HEAD$").expect("the HEAD pattern compiles")
    });
    pattern
        .captures(remote_head)
        .and_then(|captures| captures.get(1))
        .map(|commit| commit.as_str().to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parent_of_filesystem_root_is_root() {
        let cwd = std::env::current_dir().unwrap();
        let root = cwd.ancestors().last().unwrap();
        assert_eq!(dirname(root.to_str().unwrap()), root.to_str().unwrap());
        assert_eq!(dirname("single"), ".");
    }

    /// `resourcePrecedenceRank` is private in the original, so it cannot be recorded; the table in its
    /// doc comment is the specification, and this is that table.
    #[test]
    fn precedence_ranks_follow_the_documented_table() {
        let metadata = |source: &str, scope: SourceScope, origin: SourceOrigin| PathMetadata {
            source: source.to_owned(),
            scope,
            origin,
            ..PathMetadata::empty()
        };
        assert_eq!(
            resource_precedence_rank(&metadata(
                "local",
                SourceScope::Project,
                SourceOrigin::TopLevel
            )),
            0
        );
        assert_eq!(
            resource_precedence_rank(&metadata(
                "auto",
                SourceScope::Project,
                SourceOrigin::TopLevel
            )),
            1
        );
        assert_eq!(
            resource_precedence_rank(&metadata(
                "local",
                SourceScope::User,
                SourceOrigin::TopLevel
            )),
            2
        );
        assert_eq!(
            resource_precedence_rank(&metadata("auto", SourceScope::User, SourceOrigin::TopLevel)),
            3
        );
        assert_eq!(
            resource_precedence_rank(&metadata("./pkg", SourceScope::User, SourceOrigin::Package)),
            4
        );
        // A package resource is rank 4 in either scope, and never outranks a settings entry.
        assert_eq!(
            resource_precedence_rank(&metadata(
                "./pkg",
                SourceScope::Project,
                SourceOrigin::Package
            )),
            4
        );
        // A built-in loads after both, whichever scope enables it.
        assert_eq!(
            resource_precedence_rank(&metadata(
                "builtin",
                SourceScope::Project,
                SourceOrigin::TopLevel
            )),
            5
        );
    }

    /// `parseNpmSpec`'s grammar, at the forms a settings entry actually holds.
    #[test]
    fn npm_specs_split_into_a_name_and_a_version() {
        for (spec, name, version) in [
            ("@scope/name", "@scope/name", None),
            ("@scope/name@1.2.3", "@scope/name", Some("1.2.3")),
            ("name@^1.0.0", "name", Some("^1.0.0")),
            ("name@latest", "name", Some("latest")),
            ("name/sub", "name/sub", None),
            // An empty version, an empty name and a trailing slash are not a version split.
            ("name@", "name@", None),
            ("@", "@", None),
            ("name/", "name/", None),
            ("", "", None),
        ] {
            assert_eq!(
                parse_npm_spec(spec),
                (name.to_owned(), version.map(str::to_owned)),
                "parseNpmSpec({spec:?})"
            );
        }
    }

    /// `minimatch`'s `dot: false`: a wildcard segment does not match a segment starting with `.`.
    #[test]
    fn a_wildcard_does_not_match_a_dot_segment() {
        assert!(minimatch("a.md", "*.md"));
        assert!(!minimatch(".a.md", "*.md"));
        assert!(minimatch(".a.md", ".*.md"));
        assert!(minimatch("sub/a.md", "**/*.md"));
        // `*` and `?` stop at a separator, as `minimatch`'s and `globset`'s default do.
        assert!(!minimatch("sub/a.md", "*.md"));
        assert!(minimatch("a.md", "?.md"));
        assert!(!minimatch("a/b.md", "?.b.md"));
        // Braces are `minimatch`'s, and an extglob is the form the port cannot express.
        assert!(minimatch("b.md", "{a,b}.md"));
        assert!(!minimatch("b.md", "!(a).md"));
    }

    /// `prefixIgnorePattern`'s four rewrites, which is how a nested ignore file is re-anchored.
    #[test]
    fn ignore_patterns_are_prefixed_and_kept_in_their_order() {
        assert_eq!(prefix_ignore_pattern("  ", "sub/"), None);
        assert_eq!(prefix_ignore_pattern("# a comment", "sub/"), None);
        // A `\\#` line is a pattern, not a comment, and the escape is kept: only `\\!` is unescaped,
        // which is the original's rule and what `ignore`'s `add_line` then reads as a literal `#`.
        assert_eq!(
            prefix_ignore_pattern("\\#not-a-comment", "sub/"),
            Some("sub/\\#not-a-comment".to_owned())
        );
        assert_eq!(
            prefix_ignore_pattern("name.md", "sub/"),
            Some("sub/name.md".to_owned())
        );
        assert_eq!(
            prefix_ignore_pattern("!name.md", "sub/"),
            Some("!sub/name.md".to_owned())
        );
        assert_eq!(
            prefix_ignore_pattern("/name.md", ""),
            Some("name.md".to_owned())
        );
        assert_eq!(
            prefix_ignore_pattern("\\!name.md", ""),
            Some("name.md".to_owned())
        );
    }

    /// `applyPatterns`' four steps: include, exclude, force-include, force-exclude.
    ///
    /// Every expectation here was checked against the original by driving `resolve()` with the same
    /// pattern lists over the same tree (`skills/a.md`, `skills/b.md`, `skills/one/SKILL.md`), because
    /// `applyPatterns` itself is private.
    #[test]
    fn patterns_apply_in_the_originals_order() {
        let base = "/pkg";
        let paths = vec![
            "/pkg/a.md".to_owned(),
            "/pkg/b.md".to_owned(),
            "/pkg/skills/one/SKILL.md".to_owned(),
        ];
        // A skill file's own name is matched too, so `*.md` keeps the `SKILL.md` as well.
        assert_eq!(apply_patterns(&paths, &["*.md".to_owned()], base), paths);
        // `!` is a glob that also sees a `SKILL.md`'s parent directory.
        assert_eq!(
            apply_patterns(&paths, &["!one".to_owned()], base),
            vec!["/pkg/a.md".to_owned(), "/pkg/b.md".to_owned()]
        );
        assert_eq!(
            apply_patterns(&paths, &["!b.md".to_owned()], base),
            vec![
                "/pkg/a.md".to_owned(),
                "/pkg/skills/one/SKILL.md".to_owned()
            ]
        );
        // A force-exclude after a force-include: the exclusion runs first, then the exact path is put
        // back at the end, which is the order the original's four steps have.
        assert_eq!(
            apply_patterns(
                &paths,
                &[
                    "!skills/one/SKILL.md".to_owned(),
                    "+skills/one/SKILL.md".to_owned()
                ],
                base
            ),
            paths
        );
        // `+` and `-` compare exact paths, so a glob form removes nothing.
        assert_eq!(
            apply_patterns(&paths, &["-*.md".to_owned()], base),
            paths,
            "a force-exclude is an exact path, so a glob removes nothing"
        );
    }

    /// `expandPackageGlob`: a trailing `**` names the directory before it, which `globset` alone does
    /// not, and a dot segment is dropped even when a pattern names it.
    #[test]
    fn package_globs_match_the_directory_before_a_trailing_double_star() {
        let root = std::env::temp_dir().join(format!("dpi-pm-glob-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("sub/deep")).expect("the tree is creatable");
        std::fs::write(root.join("sub/a.md"), "a").expect("the file is writable");
        std::fs::write(root.join("sub/deep/b.md"), "b").expect("the file is writable");
        std::fs::create_dir_all(root.join(".hidden")).expect("the tree is creatable");
        std::fs::write(root.join(".hidden/c.md"), "c").expect("the file is writable");

        let root_text = root.to_string_lossy().into_owned();
        let matched = expand_package_glob("sub/**", &root_text);
        let relative: Vec<String> = matched
            .iter()
            .map(|path| relative_path(&root_text, path))
            .collect();
        // `sub` itself is matched, which `globset`'s `a/**` does not do; see the function's doc.
        assert_eq!(
            relative,
            vec![
                "sub".to_owned(),
                "sub/a.md".to_owned(),
                "sub/deep".to_owned(),
                "sub/deep/b.md".to_owned()
            ]
        );
        assert!(
            expand_package_glob("**/*.md", &root_text)
                .iter()
                .all(|path| !path.contains(".hidden")),
            "a dot directory is not discovered by a wildcard"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The package scans mirror `readdirSync`: names sorted, not filesystem order. Each directory is
    /// filled in reverse, so a filesystem that returns creation order would answer differently.
    #[test]
    fn package_file_scans_follow_readdir_order() {
        let root = std::env::temp_dir().join(format!("dpi-pm-order-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("the tree is creatable");
        for name in ["zeta.md", "mid.md", "alpha.md"] {
            std::fs::write(root.join(name), "x").expect("the file is writable");
        }
        let root_text = root.to_string_lossy().into_owned();
        let expected = ["alpha.md", "mid.md", "zeta.md"];
        let relative = |paths: Vec<String>| -> Vec<String> {
            paths
                .iter()
                .map(|path| relative_path(&root_text, path))
                .collect()
        };

        assert_eq!(
            relative(collect_files(
                &root_text,
                ResourceType::Prompts,
                true,
                None,
                None
            )),
            expected
        );
        assert_eq!(
            relative(collect_flat_entries(&root_text, ResourceType::Prompts)),
            expected
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A skills scan lists its directories in `readdirSync` order.
    #[test]
    fn package_skill_scans_follow_readdir_order() {
        let root = std::env::temp_dir().join(format!("dpi-pm-skills-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for name in ["zeta", "mid", "alpha"] {
            let dir = root.join(name);
            std::fs::create_dir_all(&dir).expect("the skill directory is creatable");
            std::fs::write(dir.join("SKILL.md"), "---\ndescription: d\n---\nBody.\n")
                .expect("the skill file is writable");
        }
        let root_text = root.to_string_lossy().into_owned();
        let entries = collect_skill_entries(&root_text, SkillDiscoveryMode::Dpi, None, None);
        let relative: Vec<String> = entries
            .iter()
            .map(|path| relative_path(&root_text, path))
            .collect();
        assert_eq!(
            relative,
            ["alpha/SKILL.md", "mid/SKILL.md", "zeta/SKILL.md"]
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// An extensions scan lists its files in `readdirSync` order.
    #[test]
    fn package_extension_scans_follow_readdir_order() {
        let root = std::env::temp_dir().join(format!("dpi-pm-ext-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("the tree is creatable");
        for name in ["zeta.ts", "mid.ts", "alpha.ts"] {
            std::fs::write(root.join(name), "export default 1;\n").expect("the file is writable");
        }
        let root_text = root.to_string_lossy().into_owned();
        let entries = collect_auto_extension_entries(&root_text);
        let relative: Vec<String> = entries
            .iter()
            .map(|path| relative_path(&root_text, path))
            .collect();
        assert_eq!(relative, ["alpha.ts", "mid.ts", "zeta.ts"]);
        let _ = std::fs::remove_dir_all(&root);
    }
}

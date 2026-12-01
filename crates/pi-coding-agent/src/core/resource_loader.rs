// The resource loader: settings, packages, auto-discovered directories and built-ins, resolved into
// one extension/skill/prompt/theme set. Port of `core/resource-loader.ts`.
//
// `reload()` is the one place where every configuration source meets, and almost every line of it is
// an ordering decision that only shows up in what it hands back:
//
//   * **Packages first, then the paths a CLI passed, then built-ins.** Project entries are resolved
//     before user entries, so a project's resource wins a name collision against the user's.
//   * **A pre-trust pass exists because trust is not known yet.** `resolveProjectTrust` asks a user a
//     question, so extensions load *before* the answer with project settings forced off; the final
//     pass then reuses what loaded and skips the paths that failed. An extension cannot be unloaded,
//     which is also why built-ins wait for the final pass: project settings can disable them.
//   * **A resource that loses a name collision is reported, never dropped silently.** Skills, prompts
//     and themes each deduplicate by name and record a `collision` diagnostic naming both paths.
//   * **An extension that claims a tool or flag name another extension registered stays loaded.** The
//     conflict is an error next to its path; precedence is the load order.
//   * **A replaceable extension is the exception.** A built-in MCP extension and a third-party MCP
//     extension both register `/mcp`, and running both would connect the same servers twice, so the
//     replaceable one is dropped with a warning that says how to get it back.
//
// ## What this module owns and what it delegates
//
// Discovery belongs to `core/package_manager.rs`: it answers "which paths, from where, enabled or
// not" and this module never re-derives it. Loading belongs to `core/extensions/loader.rs`,
// `core/skills.rs`, `core/prompt_templates.rs` and the theme loader. What is left - and what is here -
// is the wiring: which paths to ask for, in which order, what to do with the answers, and the source
// info every resource carries so a user can see where it came from.
//
// ## Documented deviations
//
//   * **A warning the original prints is a sink here.** `resolvePromptInput` and
//     `loadContextFileFromDir` write `console.error(chalk.yellow(...))` when a file cannot be read.
//     [`WarningSink`] is the caller's, defaulting to the same text on stderr. Colour is decided by
//     whether stderr is a terminal: `chalk` also reads `NO_COLOR` and `FORCE_COLOR`, and the crate
//     leaves that kind of environment decision to the host.
//   * **A theme's source info is kept beside its themes.** The original stores `sourceInfo` on the
//     `Theme` object. The ported `Theme` has no such member and lives in the interactive-mode tree,
//     which this slice does not own, so [`DefaultResourceLoader::theme_source_info`] answers the same
//     question from a map keyed by the theme's source path.
//   * **Per-tool and per-command source info is not copied.** The original sets
//     `command.sourceInfo = extension.sourceInfo` and the same for tools. The ported
//     `LoadedExtension` records its own `source_info` and its tools as names, so only the extension's
//     own record is set; see [`apply_extension_source_info`].
//   * **A malformed theme file's message is the JSON parser's.** The original reports `JSON.parse`'s
//     `SyntaxError` text, this crate `serde_json`'s. The diagnostic's severity and path are the
//     original's, so a caller renders the line it rendered before.
//   * **`resetTimings("extensions")` is not called.** `core/timings.ts` is ported as a value the host
//     owns (no module-level singleton), and the ported extension loader records no spans, so there is
//     nothing here to reset.
//   * **A caller-supplied settings manager is not re-read.** `reload()` re-reads it in the original.
//     The ported `SettingsManager` has no `reload()` and its `set_project_trusted` only records the
//     flag, so the loader rebuilds the manager it created itself (exactly `SettingsManager.create`)
//     and, for a supplied one, leaves the re-read to the caller. See `reload_settings`.
//   * **`resolve(path)` uses the loader's cwd as its base.** The original's `path.resolve` resolves
//     against `process.cwd()` and this crate keeps the working directory out of a library. Every path
//     that reaches those calls comes from discovery and is already absolute, so the base is unread.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use pi_tui::colors::TerminalColorMode;

use crate::config::DEFAULT_CONFIG_DIR_NAME;
use crate::core::extensions::loader::{
    FileModuleLoader, LoadContext, SharedEventBus, clear_extension_cache,
    load_extension_from_factory, load_extensions_cached,
};
use crate::core::extensions::types::{
    ExtensionLoadError, ExtensionLoadWarning, InlineExtension, LoadExtensionsResult,
    LoadedExtension,
};
use crate::core::footer_data_provider::find_git_paths;
use crate::core::package_manager::{
    DefaultPackageManager, PackageCommandOutput, PackageInstallFailure, PackageManagerOptions,
    PathMetadata, ResolveExtensionSourcesOptions, ResolvedResource,
};
use crate::core::prompt_templates::{
    LoadPromptTemplatesOptions, PromptTemplate, load_prompt_templates,
};
use crate::core::skills::{LoadSkillsOptions, LoadSkillsResult, Skill, load_skills};
use crate::core::source_info::{
    BUILTIN_PATH_PREFIX, SourceInfo, SourceOrigin, SourceScope, create_source_info,
    get_resource_path_key, get_synthetic_path_source, is_synthetic_path,
};
use crate::diagnostics::{DiagnosticLevel, ResourceCollision, ResourceDiagnostic, ResourceType};
use crate::extensions::ExtensionMode;
use crate::modes::diagnostics_stderr::{ColorSupport, RuntimeDiagnostic, format_diagnostic};
use crate::modes::interactive::theme::theme::{Theme, load_theme_from_path};
use crate::settings_manager::SettingsManager;
use crate::utils::paths::{
    PathInputOptions, canonicalize_path, host_path_platform, is_local_path, is_path_within,
    paths_equal, resolve_path, sorted_dir_entries,
};

/// The packages an extension must declare in `peerDependencies`, not `dependencies`.
///
/// A copy in `dependencies` makes the extension's own module resolution find a second copy of a module
/// the host already loaded, and two copies of a registry - a tool registry, a schema library - are two
/// registries: a tool an extension registers against its own copy is invisible to the host.
pub const HOST_PROVIDED_EXTENSION_PACKAGES: [&str; 10] = [
    "@earendil-works/pi-agent-core",
    "@earendil-works/pi-ai",
    "@earendil-works/pi-coding-agent",
    "@earendil-works/pi-tui",
    "@mariozechner/pi-agent-core",
    "@mariozechner/pi-ai",
    "@mariozechner/pi-coding-agent",
    "@mariozechner/pi-tui",
    "@sinclair/typebox",
    "typebox",
];

/// Where the original's `console.error(chalk.yellow(...))` lines go.
///
/// The text arrives without its colour, because the sink decides how to render it;
/// [`stderr_warning_sink`] is the original's yellow line on stderr.
pub type WarningSink = Box<dyn Fn(&str) + Send + Sync>;

/// The default [`WarningSink`]: the line `chalk.yellow` writes, on stderr.
///
/// The prefix is part of the text, as in every other diagnostic this crate renders, and the colour is
/// `chalk`'s warning sequence so a coloured line is the bytes the original wrote.
#[must_use]
pub fn stderr_warning_sink() -> WarningSink {
    Box::new(|message: &str| {
        use std::io::Write;
        let colour = if std::io::IsTerminal::is_terminal(&std::io::stderr()) {
            ColorSupport::Ansi
        } else {
            ColorSupport::None
        };
        let line = format_diagnostic(&RuntimeDiagnostic::warning(message), colour);
        let _ = writeln!(std::io::stderr(), "{line}");
    })
}

/// `formatPackageInstallWarning`: the one-line startup warning for a package that would not install.
#[must_use]
pub fn format_package_install_warning(failure: &PackageInstallFailure) -> String {
    format!(
        "Extension package \"{}\": {}",
        failure.source,
        describe_package_install_failure(failure)
    )
}

/// `describePackageInstallFailure`: why it failed, and how to drop it from the settings.
///
/// A temporary source has no settings entry to remove, so the hint is "check the source and try
/// again"; a project source needs `--local` on the `remove` command, which is the difference between
/// removing the project's entry and the user's.
fn describe_package_install_failure(failure: &PackageInstallFailure) -> String {
    let hint = match failure.scope {
        SourceScope::Temporary => "Check the source and try again.".to_owned(),
        SourceScope::Project => format!(
            "Run \"{} remove {} --local\" to remove it from settings.json.",
            crate::config::DEFAULT_APP_NAME,
            failure.source
        ),
        SourceScope::User => format!(
            "Run \"{} remove {}\" to remove it from settings.json.",
            crate::config::DEFAULT_APP_NAME,
            failure.source
        ),
    };
    format!("failed to install ({}). {}", failure.message, hint)
}

/// `collectExtensionPackageWarnings`: extensions whose package.json copies a host-provided package.
///
/// The check runs over the packages the *extension paths* came from, so an installed package that
/// contributes no extension is not reported: the duplicate-module problem only exists once code runs.
#[must_use]
pub fn collect_extension_package_warnings(
    extension_paths: &[String],
    metadata_by_path: &BTreeMap<String, PathMetadata>,
) -> Vec<ExtensionLoadWarning> {
    let mut warnings: Vec<ExtensionLoadWarning> = Vec::new();
    let mut package_roots: Vec<String> = Vec::new();
    for extension_path in extension_paths {
        if let Some(package_root) = metadata_by_path
            .get(extension_path)
            .and_then(|metadata| metadata.package_root.clone())
        {
            if !package_roots.contains(&package_root) {
                package_roots.push(package_root);
            }
        }
    }
    for package_root in package_roots {
        let package_json_path = join(&package_root, "package.json");
        if !exists(&package_json_path) {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&package_json_path) else {
            continue;
        };
        let Ok(manifest) = serde_json::from_str::<serde_json::Value>(crate::text::strip_bom(&text))
        else {
            continue;
        };
        let Some(dependencies) = manifest
            .get("dependencies")
            .and_then(|value| value.as_object())
        else {
            continue;
        };
        let mut host_dependencies: Vec<&str> = dependencies
            .keys()
            .filter(|name| HOST_PROVIDED_EXTENSION_PACKAGES.contains(&name.as_str()))
            .map(String::as_str)
            .collect();
        host_dependencies.sort_unstable();
        if host_dependencies.is_empty() {
            continue;
        }
        warnings.push(ExtensionLoadWarning {
            path: package_json_path,
            warning: format!(
                "Host-provided extension packages must be declared in peerDependencies with a \"*\" range, not dependencies: {}. Installed copies can bypass the extension loader and create duplicate runtime modules.",
                host_dependencies.join(", ")
            ),
        });
    }
    warnings
}

/// `collectPackageInstallWarnings`: one warning per package that could not be installed.
fn collect_package_install_warnings(
    failures: &[PackageInstallFailure],
) -> Vec<ExtensionLoadWarning> {
    failures
        .iter()
        .map(|failure| ExtensionLoadWarning {
            path: failure.source.clone(),
            warning: describe_package_install_failure(failure),
        })
        .collect()
}

/// `mergeExtensionWarnings`: add warnings to a load result, keyed by path.
///
/// The original builds `new Map([...existing, ...added].map(w => [w.path, w]))`, so a warning for a
/// path already present replaces that path's text *in place* - the order is the first appearance's,
/// which is how the startup list prints them.
pub fn merge_extension_warnings(
    result: &mut LoadExtensionsResult,
    warnings: Vec<ExtensionLoadWarning>,
) {
    let mut order: Vec<String> = Vec::new();
    let mut by_path: BTreeMap<String, ExtensionLoadWarning> = BTreeMap::new();
    for warning in std::mem::take(&mut result.warnings)
        .into_iter()
        .chain(warnings)
    {
        if !by_path.contains_key(&warning.path) {
            order.push(warning.path.clone());
        }
        by_path.insert(warning.path.clone(), warning);
    }
    result.warnings = order
        .into_iter()
        .filter_map(|path| by_path.remove(&path))
        .collect();
}

/// `isBuiltinExtension`: whether an inline extension supplies the code of a `builtin:<name>` path.
#[must_use]
pub fn is_builtin_extension(input: &InlineExtension) -> bool {
    matches!(input, InlineExtension::Named { builtin: true, .. })
}

/// `omitReplacedExtensions`: drop replaceable extensions whose names a fixed extension claimed.
///
/// A replaceable extension is a built-in that a third-party one is meant to supersede. The warning is
/// only for a `builtin:` path, because that is the case a user can act on (`pi config` lists it); a
/// replaceable inline extension disappears silently, as in the original.
pub fn omit_replaced_extensions(
    extensions: Vec<LoadedExtension>,
    warnings: &mut Vec<ExtensionLoadWarning>,
) -> Vec<LoadedExtension> {
    let mut taken: BTreeMap<String, String> = BTreeMap::new();
    for extension in extensions.iter().filter(|extension| !extension.replaceable) {
        for name in claimed_names(extension) {
            taken.entry(name).or_insert_with(|| extension.path.clone());
        }
    }
    extensions
        .into_iter()
        .filter(|extension| {
            if !extension.replaceable {
                return true;
            }
            let replacement = claimed_names(extension)
                .into_iter()
                .find_map(|name| taken.get(&name).map(|owner| (name, owner.clone())));
            let Some((name, owner)) = replacement else {
                return true;
            };
            if let Some(builtin_name) = extension.path.strip_prefix(BUILTIN_PATH_PREFIX) {
                let (kind, raw_name) = name.split_once(':').unwrap_or((name.as_str(), ""));
                let registered_name = match kind {
                    "command" => format!("/{raw_name}"),
                    "flag" => format!("--{raw_name}"),
                    _ => raw_name.to_owned(),
                };
                warnings.push(ExtensionLoadWarning {
                    path: extension.path.clone(),
                    warning: format!(
                        "Extension {owner} registers {kind} `{registered_name}`, so built-in extension `{builtin_name}` was not loaded. To use `{builtin_name}`, run `pi config` and make sure it is enabled under Built-in extensions, then disable or remove the existing extension. We recommend only having one or the other loaded at a time."
                    ),
                });
            }
            false
        })
        .collect()
}

/// The names an extension claims in the shared namespaces, as `tool:x`, `command:x`, `flag:x`.
fn claimed_names(extension: &LoadedExtension) -> Vec<String> {
    let mut names: Vec<String> = extension
        .tools
        .iter()
        .map(|name| format!("tool:{name}"))
        .collect();
    names.extend(
        extension
            .commands
            .iter()
            .map(|command| format!("command:{}", command.name)),
    );
    names.extend(
        extension
            .flags
            .iter()
            .map(|flag| format!("flag:{}", flag.name())),
    );
    names
}

/// One tool or flag name two extensions both registered, `{ path, message }`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExtensionConflict {
    /// The extension that registered it second, which is the one the diagnostic names.
    pub path: String,
    /// The message, `Tool "x" conflicts with <owner>` or the flag spelling.
    pub message: String,
}

/// `detectExtensionConflicts`: tools and flags two different extensions both registered.
///
/// Commands are not checked, which is the original's asymmetry: two extensions registering one command
/// name is what [`omit_replaced_extensions`] exists for, and the command list resolves a duplicate by
/// load order. Every conflict is reported and every extension stays loaded.
#[must_use]
pub fn detect_extension_conflicts(extensions: &[LoadedExtension]) -> Vec<ExtensionConflict> {
    let mut conflicts: Vec<ExtensionConflict> = Vec::new();
    let mut tool_owners: BTreeMap<String, String> = BTreeMap::new();
    let mut flag_owners: BTreeMap<String, String> = BTreeMap::new();

    for extension in extensions {
        for tool_name in &extension.tools {
            match tool_owners.get(tool_name) {
                Some(owner) if *owner != extension.path => conflicts.push(ExtensionConflict {
                    path: extension.path.clone(),
                    message: format!("Tool \"{tool_name}\" conflicts with {owner}"),
                }),
                Some(_) => {}
                None => {
                    tool_owners.insert(tool_name.clone(), extension.path.clone());
                }
            }
        }
        for flag in &extension.flags {
            let name = flag.name();
            match flag_owners.get(name) {
                Some(owner) if *owner != extension.path => conflicts.push(ExtensionConflict {
                    path: extension.path.clone(),
                    message: format!("Flag \"--{name}\" conflicts with {owner}"),
                }),
                Some(_) => {}
                None => {
                    flag_owners.insert(name.to_owned(), extension.path.clone());
                }
            }
        }
    }

    conflicts
}

/// One file loaded from a directory's context candidates, `{ path, content }`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContextFile {
    /// The file's absolute path.
    pub path: String,
    /// Its text, with a leading BOM removed.
    pub content: String,
}

/// The context files a directory could contribute, in the order the original prefers them.
///
/// `AGENTS.override.md` beats `AGENTS.md` beats the upper-case spellings, and a `CLAUDE.md` in the
/// same directory loses to any of them: one directory contributes exactly one context file.
const CONTEXT_FILE_NAMES: [&str; 5] = [
    "AGENTS.override.md",
    "AGENTS.md",
    "AGENTS.MD",
    "CLAUDE.md",
    "CLAUDE.MD",
];

/// `resolvePromptInput`: a system prompt given as text, or as a path to a file.
///
/// A value that names an existing file is read (BOM stripped); a read failure warns and falls back to
/// the value as text, which is the reason a prompt can be a sentence that happens to look like a path.
#[must_use]
pub fn resolve_prompt_input(
    input: Option<&str>,
    description: &str,
    warn: &dyn Fn(&str),
) -> Option<String> {
    let input = input.filter(|value| !value.is_empty())?;
    if exists(input) {
        return match std::fs::read_to_string(input) {
            Ok(text) => Some(crate::text::strip_bom(&text).to_owned()),
            Err(error) => {
                warn(&format!(
                    "Warning: Could not read {description} file {input}: {error}"
                ));
                Some(input.to_owned())
            }
        };
    }
    Some(input.to_owned())
}

/// `loadContextFileFromDir`: the first context file in `dir`, if it has one.
///
/// A candidate that exists but is not a file is skipped silently (`AGENTS.md` as a directory is not a
/// context file); a candidate that cannot be read warns and the walk moves to the next name.
#[must_use]
pub fn load_context_file_from_dir(dir: &str, warn: &dyn Fn(&str)) -> Option<ContextFile> {
    for name in CONTEXT_FILE_NAMES {
        let path = join(dir, name);
        // A candidate that exists but is not a file is skipped silently: `AGENTS.md` as a directory is
        // not a context file, and reading it would report an error the original does not.
        match std::fs::metadata(&path) {
            Ok(metadata) if metadata.is_file() => {}
            _ => continue,
        }
        match std::fs::read_to_string(&path) {
            Ok(text) => {
                return Some(ContextFile {
                    path,
                    content: crate::text::strip_bom(&text).to_owned(),
                });
            }
            Err(error) => warn(&format!("Warning: Could not read {path}: {error}")),
        }
    }
    None
}

/// What [`load_project_context_files`] is told.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProjectContextFilesOptions {
    /// The working directory whose ancestors are walked.
    pub cwd: String,
    /// The global config directory, whose own context file loads first.
    pub agent_dir: String,
}

/// `loadProjectContextFiles`: the global context file, then the ancestors' from the shallowest.
///
/// The order is what makes a deeper file's instructions last, and so able to override a shallower
/// one's. The global file comes first and is exempt from the ancestor walk's shadowing rule.
#[must_use]
pub fn load_project_context_files(
    options: &ProjectContextFilesOptions,
    warn: &dyn Fn(&str),
) -> Vec<ContextFile> {
    let resolved_cwd = resolve_path(&options.cwd, &options.cwd, &PathInputOptions::default());
    let resolved_agent_dir = resolve_path(
        &options.agent_dir,
        &options.agent_dir,
        &PathInputOptions::default(),
    );

    let mut context_files: Vec<ContextFile> = Vec::new();
    let mut seen_paths: Vec<String> = Vec::new();

    if let Some(global) = load_context_file_from_dir(&resolved_agent_dir, warn) {
        seen_paths.push(global.path.clone());
        context_files.push(global);
    }

    let mut ancestor_context_files: Vec<ContextFile> = Vec::new();
    let shadowed_context_file = find_shadowed_context_file(&resolved_cwd, warn);
    let platform = host_path_platform();
    let mut current_dir = resolved_cwd;
    loop {
        let context_file = load_context_file_from_dir(&current_dir, warn);
        // Compare the directory's real path, not the file's: a worktree AGENTS.md that symlinks to
        // the main repository's file resolves to the shadowed path itself.
        let is_shadowed = match (&shadowed_context_file, &context_file) {
            (Some(shadowed), Some(file)) => paths_equal(
                &join(&canonicalize_path(&current_dir), &basename(&file.path)),
                shadowed,
                platform,
            ),
            _ => false,
        };
        if let Some(file) = context_file
            && !is_shadowed
            && !seen_paths.contains(&file.path)
        {
            seen_paths.push(file.path.clone());
            ancestor_context_files.insert(0, file);
        }

        let parent_dir = dirname(&current_dir);
        if parent_dir == current_dir {
            break;
        }
        current_dir = parent_dir;
    }

    context_files.extend(ancestor_context_files);
    context_files
}

/// `findShadowedContextFile`: the main repository's context file that a linked worktree's copy shadows.
///
/// `git worktree add` checks a second working tree out of the same repository. The worktree has its own
/// `AGENTS.md`, which duplicates the main checkout's: both occupy one logical repository scope, so
/// loading both would apply the same instructions twice. The answer is the main checkout's path when
/// this working directory is such a worktree, and `None` otherwise - which leaves ordinary ancestor
/// inheritance alone.
///
/// Returned canonicalized, because `git worktree add` writes the `.git` file's `gitdir:` target in
/// real-path form while the working directory may still be reached through a symlink.
#[must_use]
pub fn find_shadowed_context_file(cwd: &str, warn: &dyn Fn(&str)) -> Option<String> {
    let git_paths = find_git_paths(cwd)?;
    let platform = host_path_platform();
    let common_git_dir = canonicalize_path(&git_paths.common_git_dir.to_string_lossy());
    let worktree_root = canonicalize_path(&git_paths.repo_dir.to_string_lossy());
    let main_repo_root = dirname(&common_git_dir);
    // False for an ordinary repository, where the two are the same directory, and for a sibling
    // worktree (`git worktree add ../feat`), whose main repository is not an ancestor.
    if !is_path_within(&main_repo_root, &worktree_root, platform)
        || paths_equal(&worktree_root, &main_repo_root, platform)
    {
        return None;
    }
    // The directory holding the common git dir is the main worktree root only when that directory is
    // itself checked out from the same repository. In a bare layout (`proj/.bare` + `proj/main`) it is
    // just the directory holding `.bare`, which tracks nothing; a submodule's git dir has no
    // `commondir`, so it lands under `.git/modules`.
    if !paths_equal(
        &canonicalize_path(&join(&main_repo_root, ".git")),
        &common_git_dir,
        platform,
    ) {
        return None;
    }
    let worktree_context_file = load_context_file_from_dir(&worktree_root, warn)?;
    Some(join(
        &main_repo_root,
        &basename(&worktree_context_file.path),
    ))
}

/// A prompt set with what loading it reported, which is what a `promptsOverride` receives.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PromptSet {
    /// The templates, in discovery order.
    pub prompts: Vec<PromptTemplate>,
    /// What discovery and deduplication reported.
    pub diagnostics: Vec<ResourceDiagnostic>,
}

/// A theme set with what loading it reported, which is what a `themesOverride` receives.
#[derive(Clone, Debug, Default)]
pub struct ThemeSet {
    /// The themes, in discovery order.
    pub themes: Vec<Theme>,
    /// What discovery and deduplication reported.
    pub diagnostics: Vec<ResourceDiagnostic>,
}

/// `dedupePrompts`: drop a prompt whose name an earlier one already claimed.
///
/// The loser is reported with both paths. The winner keeps its discovery position, because the list is
/// what the user's `/` menu shows.
#[must_use]
pub fn dedupe_prompts(prompts: Vec<PromptTemplate>) -> PromptSet {
    let mut seen: Vec<PromptTemplate> = Vec::new();
    let mut diagnostics: Vec<ResourceDiagnostic> = Vec::new();
    for prompt in prompts {
        match seen.iter().find(|existing| existing.name == prompt.name) {
            Some(existing) => diagnostics.push(ResourceDiagnostic {
                level: DiagnosticLevel::Collision,
                message: format!("name \"/{}\" collision", prompt.name),
                path: Some(prompt.file_path.clone()),
                collision: Some(ResourceCollision {
                    resource_type: ResourceType::Prompt,
                    name: prompt.name.clone(),
                    winner_path: existing.file_path.clone(),
                    loser_path: prompt.file_path.clone(),
                    winner_source: None,
                    loser_source: None,
                }),
            }),
            None => seen.push(prompt),
        }
    }
    PromptSet {
        prompts: seen,
        diagnostics,
    }
}

/// `dedupeThemes`: drop a theme whose name an earlier one already claimed.
///
/// A theme with no name is called `unnamed`, which is the original's spelling, and an absent source
/// path reads as `<builtin>` in the collision record - the only themes that can have neither are
/// generated ones.
#[must_use]
pub fn dedupe_themes(themes: Vec<Theme>) -> ThemeSet {
    let mut seen: Vec<Theme> = Vec::new();
    let mut diagnostics: Vec<ResourceDiagnostic> = Vec::new();
    for theme in themes {
        let name = theme.name().unwrap_or("unnamed").to_owned();
        match seen
            .iter()
            .find(|existing| existing.name().unwrap_or("unnamed") == name)
        {
            Some(existing) => {
                let winner = existing.source_path().unwrap_or("<builtin>").to_owned();
                let loser = theme.source_path().unwrap_or("<builtin>").to_owned();
                diagnostics.push(ResourceDiagnostic {
                    level: DiagnosticLevel::Collision,
                    message: format!("name \"{name}\" collision"),
                    path: theme.source_path().map(str::to_owned),
                    collision: Some(ResourceCollision {
                        resource_type: ResourceType::Theme,
                        name,
                        winner_path: winner,
                        loser_path: loser,
                        winner_source: None,
                        loser_source: None,
                    }),
                });
            }
            None => seen.push(theme),
        }
    }
    ThemeSet {
        themes: seen,
        diagnostics,
    }
}

/// The themes those paths name, and what loading them reported, `loadThemes`.
///
/// A path that does not exist, one that is neither a directory nor a `.json` file, and a file that does
/// not parse are warnings rather than failures: a theme is presentation, so a broken one must not stop
/// a session from starting. A directory is scanned one level deep, which is what the original's custom
/// theme directories and a `--theme` path both point at.
#[must_use]
pub fn load_themes(
    paths: &[String],
    include_defaults: bool,
    color_mode: TerminalColorMode,
    agent_dir: &str,
    cwd: &str,
) -> ThemeSet {
    let mut themes: Vec<Theme> = Vec::new();
    let mut diagnostics: Vec<ResourceDiagnostic> = Vec::new();
    if include_defaults {
        for dir in [
            join(agent_dir, "themes"),
            join(&join(cwd, DEFAULT_CONFIG_DIR_NAME), "themes"),
        ] {
            load_themes_from_dir(&dir, &mut themes, &mut diagnostics, color_mode);
        }
    }
    for path in paths {
        if !exists(path) {
            diagnostics.push(theme_warning("theme path does not exist", path));
            continue;
        }
        match std::fs::metadata(path) {
            Ok(metadata) if metadata.is_dir() => {
                load_themes_from_dir(path, &mut themes, &mut diagnostics, color_mode);
            }
            Ok(metadata) if metadata.is_file() && path.ends_with(".json") => {
                load_theme_from_file(path, &mut themes, &mut diagnostics, color_mode);
            }
            Ok(_) => diagnostics.push(theme_warning("theme path is not a json file", path)),
            Err(error) => diagnostics.push(theme_warning(&error.to_string(), path)),
        }
    }
    ThemeSet {
        themes,
        diagnostics,
    }
}

fn theme_warning(message: &str, path: &str) -> ResourceDiagnostic {
    ResourceDiagnostic {
        level: DiagnosticLevel::Warning,
        message: message.to_owned(),
        path: Some(path.to_owned()),
        collision: None,
    }
}

/// `loadThemesFromDir`: every `.json` file in `dir`, one level deep, symlinks followed.
fn load_themes_from_dir(
    dir: &str,
    themes: &mut Vec<Theme>,
    diagnostics: &mut Vec<ResourceDiagnostic>,
    color_mode: TerminalColorMode,
) {
    if !exists(dir) {
        return;
    }
    // `readdirSync` order is byte-sorted names; the theme list is built in it, so it is kept sorted.
    let entries = match sorted_dir_entries(Path::new(dir)) {
        Ok(entries) => entries,
        Err(error) => {
            diagnostics.push(theme_warning(&error.to_string(), dir));
            return;
        }
    };
    for (name, file_type) in entries {
        let path = join(dir, &name);
        // A symlink is followed: a theme directory linked out of a dotfiles repository is why the
        // original stats the target instead of trusting the entry's type.
        let is_file = if file_type.is_symlink() {
            std::fs::metadata(&path)
                .map(|metadata| metadata.is_file())
                .unwrap_or(false)
        } else {
            file_type.is_file()
        };
        if !is_file || !path.ends_with(".json") {
            continue;
        }
        load_theme_from_file(&path, themes, diagnostics, color_mode);
    }
}

/// `loadThemeFromFile`: one theme file, or a warning naming it.
fn load_theme_from_file(
    file_path: &str,
    themes: &mut Vec<Theme>,
    diagnostics: &mut Vec<ResourceDiagnostic>,
    color_mode: TerminalColorMode,
) {
    match load_theme_from_path(file_path, Some(color_mode)) {
        Ok(theme) => themes.push(theme),
        Err(message) => diagnostics.push(theme_warning(&message, file_path)),
    }
}

/// The colour mode the theme loader resolves against: `getTerminalColorMode` over the detected
/// capabilities with the settings' `terminal.trueColor` override spread over them.
///
/// Only `trueColor` reaches the answer, because that is all a colour mode is. The tmux hyperlink probe
/// is skipped (`false`) as the original does here: it shells out, and this call needs a colour depth.
#[must_use]
pub fn terminal_color_mode(settings_manager: &SettingsManager) -> TerminalColorMode {
    let detected = pi_tui::terminal_image::detect_capabilities(
        &|name| std::env::var(name).ok(),
        cfg!(windows),
        &|| false,
    );
    let true_color = match settings_manager.value_at("terminal.trueColor") {
        Some(serde_json::Value::Bool(value)) => *value,
        _ => detected.true_color,
    };
    if true_color {
        TerminalColorMode::Truecolor
    } else {
        TerminalColorMode::Palette256
    }
}

/// `getDefaultSourceInfoForPath`: the source a path implies when no metadata claims it.
///
/// A synthetic path's source is its prefix. A real path is `user` under the agent directory's four
/// resource directories and `project` under the project's, with that directory as its `baseDir`;
/// anything else is `temporary` with its own directory as the base.
#[must_use]
pub fn default_source_info_for_path(file_path: &str, agent_dir: &str, cwd: &str) -> SourceInfo {
    if let Some(synthetic_source) = get_synthetic_path_source(file_path) {
        return SourceInfo {
            path: file_path.to_owned(),
            source: synthetic_source,
            scope: SourceScope::Temporary,
            origin: SourceOrigin::TopLevel,
            base_dir: None,
            changelog_path: None,
        };
    }

    // A package's install directory is its own provenance, which the metadata registry supplies when
    // it has an entry; a path no entry claimed still names its package by where it sits.
    if let Some(installed) =
        crate::core::source_info::installed_package_source_info(file_path, agent_dir, cwd)
    {
        return installed;
    }

    let normalized_path = resolve_path(file_path, cwd, &PathInputOptions::default());
    let project_config_dir = join(cwd, DEFAULT_CONFIG_DIR_NAME);
    let agent_roots = [
        join(agent_dir, "skills"),
        join(agent_dir, "prompts"),
        join(agent_dir, "themes"),
        join(agent_dir, "extensions"),
    ];
    let project_roots = [
        join(&project_config_dir, "skills"),
        join(&project_config_dir, "prompts"),
        join(&project_config_dir, "themes"),
        join(&project_config_dir, "extensions"),
    ];

    for root in agent_roots {
        if is_under_path(&normalized_path, &root) {
            return SourceInfo {
                path: file_path.to_owned(),
                source: "local".to_owned(),
                scope: SourceScope::User,
                origin: SourceOrigin::TopLevel,
                base_dir: Some(root),
                changelog_path: None,
            };
        }
    }
    for root in project_roots {
        if is_under_path(&normalized_path, &root) {
            return SourceInfo {
                path: file_path.to_owned(),
                source: "local".to_owned(),
                scope: SourceScope::Project,
                origin: SourceOrigin::TopLevel,
                base_dir: Some(root),
                changelog_path: None,
            };
        }
    }

    let base_dir = match std::fs::metadata(&normalized_path) {
        Ok(metadata) if metadata.is_dir() => normalized_path,
        _ => dirname(&normalized_path),
    };
    SourceInfo {
        path: file_path.to_owned(),
        source: "local".to_owned(),
        scope: SourceScope::Temporary,
        origin: SourceOrigin::TopLevel,
        base_dir: Some(base_dir),
        changelog_path: None,
    }
}

/// `isUnderPath`: whether `target` is `root` or inside it, under the host's path rules.
fn is_under_path(target: &str, root: &str) -> bool {
    let platform = host_path_platform();
    let normalized_root = crate::utils::paths::normalize_path(root, &PathInputOptions::default());
    if target == normalized_root {
        return true;
    }
    is_path_within(&normalized_root, target, platform)
}

fn join(dir: &str, name: &str) -> String {
    Path::new(dir).join(name).to_string_lossy().into_owned()
}

fn basename(path: &str) -> String {
    Path::new(path)
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.to_owned())
}

fn dirname(path: &str) -> String {
    match Path::new(path).parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.to_string_lossy().into_owned(),
        Some(_) => ".".to_owned(),
        None => path.to_owned(),
    }
}

/// Whether a path exists, which the original asks with `existsSync` (symlinks followed).
fn exists(path: &str) -> bool {
    Path::new(path).exists()
}

/// One path an extension handed the loader, `{ path, metadata }`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResourceExtensionPath {
    /// The path, resolved against the loader's cwd when it is used.
    pub path: String,
    /// Where it came from, which its source info is built from.
    pub metadata: PathMetadata,
}

/// `ResourceExtensionPaths`: the skills, prompts and themes an extension contributed.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ResourceExtensionPaths {
    /// Skill paths to add.
    pub skill_paths: Vec<ResourceExtensionPath>,
    /// Prompt paths to add.
    pub prompt_paths: Vec<ResourceExtensionPath>,
    /// Theme paths to add.
    pub theme_paths: Vec<ResourceExtensionPath>,
}

/// `resolveProjectTrust`: asks whether the project's own configuration may be applied.
///
/// The original types this as a callback on the reload options. It is a trait here because it is
/// `async` - it asks a user a question - and a boxed async closure would have to name its own future.
#[async_trait::async_trait]
pub trait ProjectTrustResolver: Send + Sync {
    /// Whether the project's settings, packages and resources may be used.
    ///
    /// `extensions_result` is what the pre-trust pass loaded with project settings forced off, which
    /// is what a caller shows a user before asking.
    async fn resolve_project_trust(&self, extensions_result: &LoadExtensionsResult) -> bool;
}

/// What [`DefaultResourceLoader::reload`] is told, `ResourceLoaderReloadOptions`.
#[derive(Default)]
pub struct ResourceLoaderReloadOptions<'a> {
    /// Asked once per reload, before the project's settings are applied.
    pub resolve_project_trust: Option<&'a dyn ProjectTrustResolver>,
}

/// `extensionsOverride`: replaces the loaded extension set.
pub type ExtensionsOverride =
    Box<dyn Fn(LoadExtensionsResult) -> LoadExtensionsResult + Send + Sync>;
/// `skillsOverride`: replaces the loaded skills and their diagnostics.
pub type SkillsOverride = Box<dyn Fn(LoadSkillsResult) -> LoadSkillsResult + Send + Sync>;
/// `promptsOverride`: replaces the loaded prompts and their diagnostics.
pub type PromptsOverride = Box<dyn Fn(PromptSet) -> PromptSet + Send + Sync>;
/// `themesOverride`: replaces the loaded themes and their diagnostics.
pub type ThemesOverride = Box<dyn Fn(ThemeSet) -> ThemeSet + Send + Sync>;
/// `agentsFilesOverride`: replaces the project context files.
pub type AgentsFilesOverride = Box<dyn Fn(Vec<ContextFile>) -> Vec<ContextFile> + Send + Sync>;
/// `systemPromptOverride`: replaces the resolved system prompt.
pub type SystemPromptOverride = Box<dyn Fn(Option<String>) -> Option<String> + Send + Sync>;
/// `appendSystemPromptOverride`: replaces the resolved append-system-prompt lines.
pub type AppendSystemPromptOverride = Box<dyn Fn(Vec<String>) -> Vec<String> + Send + Sync>;

/// What [`DefaultResourceLoader::new`] is told, `DefaultResourceLoaderOptions`.
///
/// The `no_*` flags are the CLI's `--no-extensions`, `--no-skills`, `--no-prompt-templates`,
/// `--no-themes` and `--no-context-files`: each one stops a resource type from being *discovered*
/// while still honouring the paths the same command line passed explicitly.
pub struct ResourceLoaderOptions {
    /// The working directory, resolved before it is stored.
    pub cwd: String,
    /// The global config directory, resolved before it is stored.
    pub agent_dir: String,
    /// The configuration store, created from `cwd` and `agent_dir` when absent.
    pub settings_manager: Option<SettingsManager>,
    /// The bus extensions publish on. A fresh one when absent.
    pub event_bus: Option<SharedEventBus>,
    /// Where git and npm output goes while packages are installed or refreshed.
    pub package_command_output: Option<PackageCommandOutput>,
    /// Called when packages are installed or refreshed.
    pub on_package_progress: Option<crate::core::package_manager::ProgressCallback>,
    /// `-e`: extension sources on top of the configured ones, of any package kind.
    pub additional_extension_paths: Vec<String>,
    /// `--skill`: skill paths on top of the discovered ones.
    pub additional_skill_paths: Vec<String>,
    /// `--prompt-template`: prompt paths on top of the discovered ones.
    pub additional_prompt_template_paths: Vec<String>,
    /// `--theme`: theme paths on top of the discovered ones.
    pub additional_theme_paths: Vec<String>,
    /// Extensions supplied as code: a `builtin: true` member supplies a built-in's body.
    pub extension_factories: Vec<InlineExtension>,
    /// `--no-extensions`.
    pub no_extensions: bool,
    /// Built-in extensions not to load, by name, even when the settings enable them.
    pub disabled_builtin_extensions: Vec<String>,
    /// `--no-skills`.
    pub no_skills: bool,
    /// `--no-prompt-templates`.
    pub no_prompt_templates: bool,
    /// `--no-themes`.
    pub no_themes: bool,
    /// `--no-context-files`.
    pub no_context_files: bool,
    /// A system prompt given on the command line: text, or a path to a file.
    pub system_prompt: Option<String>,
    /// Append-system-prompt sources given on the command line.
    pub append_system_prompt: Option<Vec<String>>,
    /// The mode reported to an extension as `ctx.mode`.
    pub extension_mode: ExtensionMode,
    /// Replaces the loaded extension set.
    pub extensions_override: Option<ExtensionsOverride>,
    /// Replaces the loaded skills.
    pub skills_override: Option<SkillsOverride>,
    /// Replaces the loaded prompts.
    pub prompts_override: Option<PromptsOverride>,
    /// Replaces the loaded themes.
    pub themes_override: Option<ThemesOverride>,
    /// Replaces the project context files.
    pub agents_files_override: Option<AgentsFilesOverride>,
    /// Replaces the system prompt.
    pub system_prompt_override: Option<SystemPromptOverride>,
    /// Replaces the append-system-prompt lines.
    pub append_system_prompt_override: Option<AppendSystemPromptOverride>,
    /// Where read-failure warnings go. [`stderr_warning_sink`] when absent.
    pub warn: Option<WarningSink>,
}

impl ResourceLoaderOptions {
    /// Options for `cwd` and `agent_dir` with every flag off and every resource at its default.
    #[must_use]
    pub fn new(cwd: &str, agent_dir: &str) -> Self {
        Self {
            cwd: cwd.to_owned(),
            agent_dir: agent_dir.to_owned(),
            settings_manager: None,
            event_bus: None,
            package_command_output: None,
            on_package_progress: None,
            additional_extension_paths: Vec::new(),
            additional_skill_paths: Vec::new(),
            additional_prompt_template_paths: Vec::new(),
            additional_theme_paths: Vec::new(),
            extension_factories: Vec::new(),
            no_extensions: false,
            disabled_builtin_extensions: Vec::new(),
            no_skills: false,
            no_prompt_templates: false,
            no_themes: false,
            no_context_files: false,
            system_prompt: None,
            append_system_prompt: None,
            extension_mode: ExtensionMode::Print,
            extensions_override: None,
            skills_override: None,
            prompts_override: None,
            themes_override: None,
            agents_files_override: None,
            system_prompt_override: None,
            append_system_prompt_override: None,
            warn: None,
        }
    }
}

/// `DefaultResourceLoader`: everything a session needs from the user's and the project's configuration.
///
/// One value rather than a set of free functions, because the answers are re-read together: `reload()`
/// rebuilds all of them, and [`DefaultResourceLoader::extend_resources`] adds to the same path lists a
/// reload would rebuild, so the two must agree about what was loaded.
pub struct DefaultResourceLoader {
    cwd: String,
    agent_dir: String,
    settings_manager: SettingsManager,
    /// Whether the loader built the manager itself, and so can re-read it at each `reload()`.
    owns_settings: bool,
    package_manager: DefaultPackageManager,
    load_context: LoadContext,
    module_loader: FileModuleLoader,
    extension_factories: Vec<InlineExtension>,
    builtin_extensions: BTreeMap<String, InlineExtension>,
    additional_extension_paths: Vec<String>,
    additional_skill_paths: Vec<String>,
    additional_prompt_template_paths: Vec<String>,
    additional_theme_paths: Vec<String>,
    no_extensions: bool,
    disabled_builtin_extensions: BTreeSet<String>,
    no_skills: bool,
    no_prompt_templates: bool,
    no_themes: bool,
    no_context_files: bool,
    system_prompt_source: Option<String>,
    append_system_prompt_source: Option<Vec<String>>,
    extensions_override: Option<ExtensionsOverride>,
    skills_override: Option<SkillsOverride>,
    prompts_override: Option<PromptsOverride>,
    themes_override: Option<ThemesOverride>,
    agents_files_override: Option<AgentsFilesOverride>,
    system_prompt_override: Option<SystemPromptOverride>,
    append_system_prompt_override: Option<AppendSystemPromptOverride>,
    warn: WarningSink,

    extensions_result: LoadExtensionsResult,
    skills: Vec<Skill>,
    skill_diagnostics: Vec<ResourceDiagnostic>,
    prompts: Vec<PromptTemplate>,
    prompt_diagnostics: Vec<ResourceDiagnostic>,
    themes: Vec<Theme>,
    theme_diagnostics: Vec<ResourceDiagnostic>,
    agents_files: Vec<ContextFile>,
    system_prompt: Option<String>,
    system_prompt_source_path: Option<String>,
    append_system_prompt: Vec<String>,
    append_system_prompt_source_paths: Vec<String>,
    last_skill_paths: Vec<String>,
    last_prompt_paths: Vec<String>,
    last_theme_paths: Vec<String>,
    extension_skill_source_infos: BTreeMap<String, SourceInfo>,
    extension_prompt_source_infos: BTreeMap<String, SourceInfo>,
    extension_theme_source_infos: BTreeMap<String, SourceInfo>,
    theme_source_infos: BTreeMap<String, SourceInfo>,
    resource_metadata_by_path: BTreeMap<String, PathMetadata>,
    extension_paths: Vec<String>,
    defer_extensions: bool,
    loaded: bool,
}

impl DefaultResourceLoader {
    /// Keeps installed package resources available while disabling package network access.
    pub fn set_offline(&mut self) {
        self.package_manager.set_offline();
    }

    /// A loader for `options`, with nothing loaded until [`Self::reload`] runs.
    #[must_use]
    pub fn new(options: ResourceLoaderOptions) -> Self {
        let ResourceLoaderOptions {
            cwd,
            agent_dir,
            settings_manager,
            event_bus,
            package_command_output,
            on_package_progress,
            additional_extension_paths,
            additional_skill_paths,
            additional_prompt_template_paths,
            additional_theme_paths,
            extension_factories,
            no_extensions,
            disabled_builtin_extensions,
            no_skills,
            no_prompt_templates,
            no_themes,
            no_context_files,
            system_prompt,
            append_system_prompt,
            extension_mode,
            extensions_override,
            skills_override,
            prompts_override,
            themes_override,
            agents_files_override,
            system_prompt_override,
            append_system_prompt_override,
            warn,
        } = options;

        let cwd = resolve_path(&cwd, &cwd, &PathInputOptions::default());
        let agent_dir = resolve_path(&agent_dir, &agent_dir, &PathInputOptions::default());
        let owns_settings = settings_manager.is_none();
        let settings_manager =
            settings_manager.unwrap_or_else(|| Self::file_settings_manager(&cwd, &agent_dir, true));
        let event_bus: SharedEventBus =
            event_bus.unwrap_or_else(|| std::sync::Arc::new(crate::event_bus::create_event_bus()));

        let mut inline_factories: Vec<InlineExtension> = Vec::new();
        let mut builtin_extensions: BTreeMap<String, InlineExtension> = BTreeMap::new();
        for input in extension_factories {
            match &input {
                InlineExtension::Named {
                    name,
                    builtin: true,
                    ..
                } => {
                    let name = name.clone();
                    builtin_extensions.insert(name, input);
                }
                _ => inline_factories.push(input),
            }
        }

        let mut package_options = PackageManagerOptions::new(cwd.clone(), agent_dir.clone());
        package_options.builtin_extensions = builtin_extensions.keys().cloned().collect();
        package_options.command_output = package_command_output.unwrap_or_default();
        let mut package_manager = DefaultPackageManager::new(package_options);
        package_manager.set_progress_callback(on_package_progress);

        let runtime = crate::core::extensions::loader::create_extension_runtime();
        let load_context = LoadContext {
            cwd: cwd.clone(),
            event_bus: std::sync::Arc::clone(&event_bus),
            runtime: std::sync::Arc::clone(&runtime),
            mode: extension_mode,
        };

        Self {
            cwd,
            agent_dir,
            settings_manager,
            owns_settings,
            package_manager,
            load_context,
            module_loader: FileModuleLoader,
            extension_factories: inline_factories,
            builtin_extensions,
            additional_extension_paths,
            additional_skill_paths,
            additional_prompt_template_paths,
            additional_theme_paths,
            no_extensions,
            disabled_builtin_extensions: disabled_builtin_extensions.into_iter().collect(),
            no_skills,
            no_prompt_templates,
            no_themes,
            no_context_files,
            system_prompt_source: system_prompt,
            append_system_prompt_source: append_system_prompt,
            extensions_override,
            skills_override,
            prompts_override,
            themes_override,
            agents_files_override,
            system_prompt_override,
            append_system_prompt_override,
            warn: warn.unwrap_or_else(stderr_warning_sink),
            extensions_result: LoadExtensionsResult {
                extensions: Vec::new(),
                errors: Vec::new(),
                warnings: Vec::new(),
                runtime,
            },
            skills: Vec::new(),
            skill_diagnostics: Vec::new(),
            prompts: Vec::new(),
            prompt_diagnostics: Vec::new(),
            themes: Vec::new(),
            theme_diagnostics: Vec::new(),
            agents_files: Vec::new(),
            system_prompt: None,
            system_prompt_source_path: None,
            append_system_prompt: Vec::new(),
            append_system_prompt_source_paths: Vec::new(),
            last_skill_paths: Vec::new(),
            last_prompt_paths: Vec::new(),
            last_theme_paths: Vec::new(),
            extension_skill_source_infos: BTreeMap::new(),
            extension_prompt_source_infos: BTreeMap::new(),
            extension_theme_source_infos: BTreeMap::new(),
            theme_source_infos: BTreeMap::new(),
            resource_metadata_by_path: BTreeMap::new(),
            extension_paths: Vec::new(),
            defer_extensions: false,
            loaded: false,
        }
    }

    /// The loader's own settings manager: `<agent_dir>/settings.json` over `<cwd>/.pi/settings.json`.
    ///
    /// The lock is [`NoLock`](crate::settings_manager::NoLock) because the crate's storage seam takes
    /// one from the caller: a host that wants `proper-lockfile`'s behaviour passes its own manager.
    fn file_settings_manager(cwd: &str, agent_dir: &str, project_trusted: bool) -> SettingsManager {
        let storage = crate::settings_manager::FileSettingsStorage::new(
            Path::new(cwd),
            Path::new(agent_dir),
            DEFAULT_CONFIG_DIR_NAME,
            Box::new(crate::settings_manager::NoLock),
        );
        SettingsManager::new(Box::new(storage), project_trusted)
    }

    /// `getExtensions`: the loaded extensions, their errors, their warnings and the shared runtime.
    #[must_use]
    pub fn extensions(&self) -> &LoadExtensionsResult {
        &self.extensions_result
    }

    /// Returns extension entry paths resolved during the last reload.
    #[must_use]
    pub fn extension_paths(&self) -> &[String] {
        &self.extension_paths
    }

    /// Defers final extension loading to the host; a trust resolver can still request a pre-trust pass.
    pub fn defer_extension_loading(&mut self) {
        self.defer_extensions = true;
    }

    /// `getSkills`: the loaded skills and what loading them reported.
    #[must_use]
    pub fn skills(&self) -> &[Skill] {
        &self.skills
    }

    /// The diagnostics skill loading reported.
    #[must_use]
    pub fn skill_diagnostics(&self) -> &[ResourceDiagnostic] {
        &self.skill_diagnostics
    }

    /// `getPrompts`: the loaded prompt templates.
    #[must_use]
    pub fn prompts(&self) -> &[PromptTemplate] {
        &self.prompts
    }

    /// The diagnostics prompt loading reported.
    #[must_use]
    pub fn prompt_diagnostics(&self) -> &[ResourceDiagnostic] {
        &self.prompt_diagnostics
    }

    /// `getThemes`: the loaded themes.
    #[must_use]
    pub fn themes(&self) -> &[Theme] {
        &self.themes
    }

    /// The diagnostics theme loading reported.
    #[must_use]
    pub fn theme_diagnostics(&self) -> &[ResourceDiagnostic] {
        &self.theme_diagnostics
    }

    /// `theme.sourceInfo` for a theme this loader produced.
    ///
    /// See the module note: the ported `Theme` has no `source_info` member, so the record lives here,
    /// keyed by the theme's source path. A theme with no source path has none.
    #[must_use]
    pub fn theme_source_info(&self, theme: &Theme) -> Option<&SourceInfo> {
        theme
            .source_path()
            .and_then(|path| self.theme_source_infos.get(path))
    }

    /// `getAgentsFiles`: the global context file, then the project's ancestors'.
    #[must_use]
    pub fn agents_files(&self) -> &[ContextFile] {
        &self.agents_files
    }

    /// `getSystemPrompt`: the resolved system prompt, when there is one.
    #[must_use]
    pub fn system_prompt(&self) -> Option<&str> {
        self.system_prompt.as_deref()
    }

    /// `getSystemPromptSource`: the file the system prompt was read from.
    #[must_use]
    pub fn system_prompt_source(&self) -> Option<&str> {
        self.system_prompt_source_path.as_deref()
    }

    /// `getAppendSystemPrompt`: the lines appended to every system prompt.
    #[must_use]
    pub fn append_system_prompt(&self) -> &[String] {
        &self.append_system_prompt
    }

    /// `getAppendSystemPromptSources`: the files those lines came from.
    #[must_use]
    pub fn append_system_prompt_sources(&self) -> &[String] {
        &self.append_system_prompt_source_paths
    }

    /// The settings the loader resolved against, for a caller that reads them after a reload.
    #[must_use]
    pub fn settings_manager(&self) -> &SettingsManager {
        &self.settings_manager
    }

    /// The pre-trust passes: load the extension set with project settings forced off.
    ///
    /// Project-local extensions and packages stay out while user, global and temporary CLI extensions
    /// load, because those are the ones a user has already trusted by installing them. The result is
    /// what a caller shows before asking whether the project may be applied.
    pub async fn load_project_trust_extensions(&mut self) -> LoadExtensionsResult {
        self.settings_manager.set_project_trusted(false);
        self.reload_settings();
        self.load_current_extension_set(true).await
    }

    /// `settingsManager.reload()` for the settings this loader resolves against.
    ///
    /// The loader's own manager is rebuilt from the config files with the current trust flag, which is
    /// what `reload()` does: both documents are re-read, the merge recomputed, and an untrusted
    /// project's document dropped. A manager the caller supplied is not rebuilt - the ported
    /// `SettingsManager` has no `reload()` of its own yet, so the loader sets the trust flag it is
    /// given and the caller re-reads its own store, which is what the session's `/reload` does through
    /// its settings seam.
    fn reload_settings(&mut self) {
        if self.owns_settings {
            self.settings_manager = Self::file_settings_manager(
                &self.cwd,
                &self.agent_dir,
                self.settings_manager.is_project_trusted(),
            );
        }
    }

    /// `reload`: re-read every resource from disk.
    ///
    /// The order is the contract. Timings are not reset (see the module note), a loaded set clears the
    /// extension module cache so an edited extension is re-read, the trust question is asked with
    /// project settings forced off, and only then are the settings, the packages and the resources
    /// read - so the answer decides what the rest of the function sees.
    ///
    /// # Errors
    ///
    /// The settings reload's failure, when the host's storage reports one.
    pub async fn reload(
        &mut self,
        options: &ResourceLoaderReloadOptions<'_>,
    ) -> Result<(), String> {
        if self.loaded {
            clear_extension_cache();
        }

        let mut pre_trust: Option<LoadExtensionsResult> = None;
        if let Some(resolver) = options.resolve_project_trust {
            let pre_trust_extensions = self.load_project_trust_extensions().await;
            let project_trusted = resolver.resolve_project_trust(&pre_trust_extensions).await;
            self.settings_manager.set_project_trusted(project_trusted);
            pre_trust = Some(pre_trust_extensions);
        }

        self.reload_settings();

        let resolved = self.package_manager.resolve(&self.settings_manager).await;
        let cli = self
            .package_manager
            .resolve_extension_sources(
                &self.additional_extension_paths,
                &self.settings_manager,
                ResolveExtensionSourcesOptions {
                    local: false,
                    temporary: true,
                },
            )
            .await;
        let mut install_warnings = collect_package_install_warnings(&resolved.install_failures);
        install_warnings.extend(collect_package_install_warnings(&cli.install_failures));

        // Kept on the instance so a later `extend_resources` can still resolve package metadata. It is
        // built locally first and stored at the end because the update helpers take `&mut self`.
        let mut metadata: BTreeMap<String, PathMetadata> = BTreeMap::new();
        self.extension_skill_source_infos = BTreeMap::new();
        self.extension_prompt_source_infos = BTreeMap::new();
        self.extension_theme_source_infos = BTreeMap::new();
        self.theme_source_infos = BTreeMap::new();

        let enabled_extensions = enabled_paths(&mut metadata, &resolved.extensions);
        let enabled_skill_resources = enabled_resources(&mut metadata, &resolved.skills);
        let enabled_prompts = enabled_paths(&mut metadata, &resolved.prompts);
        let enabled_themes = enabled_paths(&mut metadata, &resolved.themes);
        let enabled_skills: Vec<String> = enabled_skill_resources
            .iter()
            .map(|resource| self.map_skill_path(resource, &mut metadata))
            .collect();

        // The CLI's own sources are temporary and are the only ones `-e`/`--skill` can add, so their
        // metadata is decided here rather than by a package.
        for resource in cli.extensions.iter().chain(cli.skills.iter()) {
            metadata
                .entry(resource.path.clone())
                .or_insert(PathMetadata {
                    source: "cli".to_owned(),
                    scope: SourceScope::Temporary,
                    origin: SourceOrigin::TopLevel,
                    base_dir: None,
                    changelog_path: None,
                    package_root: None,
                });
        }

        let cli_enabled_extensions = enabled_paths(&mut metadata, &cli.extensions);
        let cli_enabled_skills = enabled_paths(&mut metadata, &cli.skills);
        let cli_enabled_prompts = enabled_paths(&mut metadata, &cli.prompts);
        let cli_enabled_themes = enabled_paths(&mut metadata, &cli.themes);

        let merged_extensions = if self.no_extensions {
            cli_enabled_extensions
        } else {
            self.merge_paths(&cli_enabled_extensions, &enabled_extensions)
        };
        let extension_paths: Vec<String> = merged_extensions
            .into_iter()
            .filter(|path| {
                !path.starts_with(BUILTIN_PATH_PREFIX)
                    || !self
                        .disabled_builtin_extensions
                        .contains(&path[BUILTIN_PATH_PREFIX.len()..])
            })
            .collect();
        self.extension_paths.clone_from(&extension_paths);

        let package_warnings = collect_extension_package_warnings(&extension_paths, &metadata);
        let mut extensions_result = if self.defer_extensions {
            LoadExtensionsResult {
                extensions: Vec::new(),
                errors: Vec::new(),
                warnings: Vec::new(),
                runtime: std::sync::Arc::clone(&self.load_context.runtime),
            }
        } else {
            self.load_final_extension_set(&extension_paths, pre_trust.as_ref())
                .await
        };
        install_warnings.extend(package_warnings);
        merge_extension_warnings(&mut extensions_result, install_warnings);
        for path in &self.additional_extension_paths {
            if is_local_path(path) {
                let resolved_path = self.resolve_resource_path(path);
                if !exists(&resolved_path) {
                    extensions_result.errors.push(ExtensionLoadError {
                        path: resolved_path.clone(),
                        error: format!("Extension path does not exist: {resolved_path}"),
                    });
                }
            }
        }
        let mut extensions_result = match &self.extensions_override {
            Some(apply) => apply(extensions_result),
            None => extensions_result,
        };
        self.apply_extension_source_info(&mut extensions_result.extensions, &metadata);
        self.extensions_result = extensions_result;

        let skill_paths = if self.no_skills {
            self.merge_paths(&cli_enabled_skills, &self.additional_skill_paths)
        } else {
            self.merge_paths(
                &[cli_enabled_skills, enabled_skills].concat(),
                &self.additional_skill_paths,
            )
        };
        self.last_skill_paths = skill_paths.clone();
        self.update_skills_from_paths(&skill_paths, Some(&metadata));
        for path in &self.additional_skill_paths {
            if is_local_path(path) {
                let resolved_path = self.resolve_resource_path(path);
                if !exists(&resolved_path)
                    && !self.skill_diagnostics.iter().any(|diagnostic| {
                        diagnostic.path.as_deref() == Some(resolved_path.as_str())
                    })
                {
                    self.skill_diagnostics.push(ResourceDiagnostic {
                        level: DiagnosticLevel::Error,
                        message: "Skill path does not exist".to_owned(),
                        path: Some(resolved_path),
                        collision: None,
                    });
                }
            }
        }

        let prompt_paths = if self.no_prompt_templates {
            self.merge_paths(&cli_enabled_prompts, &self.additional_prompt_template_paths)
        } else {
            self.merge_paths(
                &[cli_enabled_prompts, enabled_prompts].concat(),
                &self.additional_prompt_template_paths,
            )
        };
        self.last_prompt_paths = prompt_paths.clone();
        self.update_prompts_from_paths(&prompt_paths, Some(&metadata));
        for path in &self.additional_prompt_template_paths {
            if is_local_path(path) {
                let resolved_path = self.resolve_resource_path(path);
                if !exists(&resolved_path)
                    && !self.prompt_diagnostics.iter().any(|diagnostic| {
                        diagnostic.path.as_deref() == Some(resolved_path.as_str())
                    })
                {
                    self.prompt_diagnostics.push(ResourceDiagnostic {
                        level: DiagnosticLevel::Error,
                        message: "Prompt template path does not exist".to_owned(),
                        path: Some(resolved_path),
                        collision: None,
                    });
                }
            }
        }

        let theme_paths = if self.no_themes {
            self.merge_paths(&cli_enabled_themes, &self.additional_theme_paths)
        } else {
            self.merge_paths(
                &[cli_enabled_themes, enabled_themes].concat(),
                &self.additional_theme_paths,
            )
        };
        self.last_theme_paths = theme_paths.clone();
        self.update_themes_from_paths(&theme_paths, Some(&metadata));
        for path in &self.additional_theme_paths {
            let resolved_path = self.resolve_resource_path(path);
            if !exists(&resolved_path)
                && !self
                    .theme_diagnostics
                    .iter()
                    .any(|diagnostic| diagnostic.path.as_deref() == Some(resolved_path.as_str()))
            {
                self.theme_diagnostics.push(ResourceDiagnostic {
                    level: DiagnosticLevel::Error,
                    message: "Theme path does not exist".to_owned(),
                    path: Some(resolved_path),
                    collision: None,
                });
            }
        }

        // Context files are not trust-gated, which is the original's rule: `AGENTS.md` describes the
        // working tree the user opened, and refusing to read it would make an untrusted project's
        // instructions silently different rather than simply untrusted.
        let agents_files = if self.no_context_files {
            Vec::new()
        } else {
            load_project_context_files(
                &ProjectContextFilesOptions {
                    cwd: self.cwd.clone(),
                    agent_dir: self.agent_dir.clone(),
                },
                &*self.warn,
            )
        };
        self.agents_files = match &self.agents_files_override {
            Some(apply) => apply(agents_files),
            None => agents_files,
        };

        let system_prompt_source = self
            .system_prompt_source
            .clone()
            .or_else(|| self.discover_system_prompt_file());
        let base_system_prompt = resolve_prompt_input(
            system_prompt_source.as_deref(),
            "system prompt",
            &*self.warn,
        );
        self.system_prompt = match &self.system_prompt_override {
            Some(apply) => apply(base_system_prompt),
            None => base_system_prompt,
        };
        self.system_prompt_source_path = system_prompt_source
            .filter(|source| exists(source))
            .map(|source| resolve_path(&source, &self.cwd, &PathInputOptions::default()));

        let append_sources = match self.append_system_prompt_source.clone() {
            Some(sources) => sources,
            None => self
                .discover_append_system_prompt_file()
                .map(|file| vec![file])
                .unwrap_or_default(),
        };
        let base_append: Vec<String> = append_sources
            .iter()
            .filter_map(|source| {
                resolve_prompt_input(Some(source), "append system prompt", &*self.warn)
            })
            .collect();
        self.append_system_prompt = match &self.append_system_prompt_override {
            Some(apply) => apply(base_append),
            None => base_append,
        };
        self.append_system_prompt_source_paths = append_sources
            .into_iter()
            .filter(|source| exists(source))
            .map(|source| resolve_path(&source, &self.cwd, &PathInputOptions::default()))
            .collect();

        self.resource_metadata_by_path = metadata;
        self.loaded = true;
        Ok(())
    }

    /// `loadCurrentExtensionSet`: the extension set without the final pass's built-ins and conflicts.
    ///
    /// Used by the pre-trust pass, where built-ins must not load yet: a project setting can disable
    /// one, and a loaded extension cannot be unloaded.
    async fn load_current_extension_set(
        &mut self,
        include_inline_factories: bool,
    ) -> LoadExtensionsResult {
        let resolved = self.package_manager.resolve(&self.settings_manager).await;
        let cli = self
            .package_manager
            .resolve_extension_sources(
                &self.additional_extension_paths,
                &self.settings_manager,
                ResolveExtensionSourcesOptions {
                    local: false,
                    temporary: true,
                },
            )
            .await;
        let enabled_extensions = enabled_paths(&mut BTreeMap::new(), &resolved.extensions);
        let cli_enabled_extensions = enabled_paths(&mut BTreeMap::new(), &cli.extensions);
        let merged = if self.no_extensions {
            cli_enabled_extensions
        } else {
            self.merge_paths(&cli_enabled_extensions, &enabled_extensions)
        };
        let extension_paths: Vec<String> = merged
            .into_iter()
            .filter(|path| !path.starts_with(BUILTIN_PATH_PREFIX))
            .collect();
        let mut metadata: BTreeMap<String, PathMetadata> = BTreeMap::new();
        for resource in resolved.extensions.iter().chain(cli.extensions.iter()) {
            metadata.insert(resource.path.clone(), resource.metadata.clone());
        }
        let package_warnings = collect_extension_package_warnings(&extension_paths, &metadata);
        let mut install_warnings = collect_package_install_warnings(&resolved.install_failures);
        install_warnings.extend(collect_package_install_warnings(&cli.install_failures));

        let mut extensions_result =
            load_extensions_cached(&extension_paths, &self.load_context, &self.module_loader).await;
        install_warnings.extend(package_warnings);
        merge_extension_warnings(&mut extensions_result, install_warnings);
        if !include_inline_factories {
            return extensions_result;
        }

        let inline_extensions = self.load_extension_factories().await;
        extensions_result
            .extensions
            .extend(inline_extensions.extensions);
        extensions_result.errors.extend(inline_extensions.errors);
        let mut replacement_warnings: Vec<ExtensionLoadWarning> = Vec::new();
        extensions_result.extensions =
            omit_replaced_extensions(extensions_result.extensions, &mut replacement_warnings);
        merge_extension_warnings(&mut extensions_result, replacement_warnings);
        extensions_result
    }

    /// `loadFinalExtensionSet`: the configured paths, the pre-trust preload and the inline factories.
    ///
    /// Without a pre-trust pass nothing is preloaded and the inline factories load here; with one, the
    /// extensions it already loaded are reused by path - including the inline ones, which is why they
    /// are filtered out of the path map and read back from the pre-trust result.
    async fn load_final_extension_set(
        &mut self,
        extension_paths: &[String],
        pre_trust: Option<&LoadExtensionsResult>,
    ) -> LoadExtensionsResult {
        let platform = host_path_platform();
        let preloaded: Vec<LoadedExtension> = pre_trust
            .map(|result| result.extensions.clone())
            .unwrap_or_default();
        let mut preloaded_by_path: BTreeMap<String, LoadedExtension> = BTreeMap::new();
        for extension in preloaded
            .iter()
            .filter(|extension| !extension.path.starts_with("<inline:"))
        {
            preloaded_by_path.insert(
                get_resource_path_key(&extension.resolved_path, platform),
                extension.clone(),
            );
        }
        let failed_preload_paths: BTreeSet<String> = pre_trust
            .map(|result| {
                result
                    .errors
                    .iter()
                    .map(|error| self.extension_path_key(&error.path))
                    .collect()
            })
            .unwrap_or_default();
        let remaining_paths: Vec<String> = extension_paths
            .iter()
            .filter(|path| {
                let path_key = self.extension_path_key(path.as_str());
                !preloaded_by_path.contains_key(&path_key)
                    && !failed_preload_paths.contains(&path_key)
            })
            .cloned()
            .collect();
        let remaining = self
            .load_extension_paths(&remaining_paths, pre_trust.map(|result| &result.runtime))
            .await;
        let mut loaded_by_path = preloaded_by_path;
        for extension in &remaining.extensions {
            loaded_by_path.insert(
                get_resource_path_key(&extension.resolved_path, platform),
                extension.clone(),
            );
        }

        let (inline_extensions, inline_errors) = match pre_trust {
            Some(_) => (
                preloaded
                    .iter()
                    .filter(|extension| extension.path.starts_with("<inline:"))
                    .cloned()
                    .collect::<Vec<LoadedExtension>>(),
                Vec::new(),
            ),
            None => {
                let inline = self.load_extension_factories().await;
                (inline.extensions, inline.errors)
            }
        };
        let mut ordered: Vec<LoadedExtension> = extension_paths
            .iter()
            .filter_map(|path| {
                loaded_by_path
                    .get(&self.extension_path_key(path.as_str()))
                    .cloned()
            })
            .collect();
        ordered.extend(inline_extensions);

        let mut replacement_warnings: Vec<ExtensionLoadWarning> = Vec::new();
        let mut errors = pre_trust
            .map(|result| result.errors.clone())
            .unwrap_or_default();
        errors.extend(remaining.errors);
        errors.extend(inline_errors);
        let mut warnings = pre_trust
            .map(|result| result.warnings.clone())
            .unwrap_or_default();
        warnings.extend(remaining.warnings);
        let mut extensions_result = LoadExtensionsResult {
            extensions: omit_replaced_extensions(ordered, &mut replacement_warnings),
            errors,
            warnings,
            runtime: std::sync::Arc::clone(&remaining.runtime),
        };
        merge_extension_warnings(&mut extensions_result, replacement_warnings);
        self.add_extension_conflict_diagnostics(&mut extensions_result);
        extensions_result
    }

    /// `addExtensionConflictDiagnostics`: a collision between two extensions is an error, not a drop.
    fn add_extension_conflict_diagnostics(&self, extensions_result: &mut LoadExtensionsResult) {
        for conflict in detect_extension_conflicts(&extensions_result.extensions) {
            extensions_result.errors.push(ExtensionLoadError {
                path: conflict.path,
                error: conflict.message,
            });
        }
    }

    /// Loads extension paths: files from disk and `builtin:<name>` paths from the built-in extensions.
    async fn load_extension_paths(
        &self,
        paths: &[String],
        runtime: Option<&std::sync::Arc<crate::core::extensions::types::ExtensionRuntimeState>>,
    ) -> LoadExtensionsResult {
        let mut context = self.load_context.clone();
        if let Some(runtime) = runtime {
            context.runtime = std::sync::Arc::clone(runtime);
        }
        let file_paths: Vec<String> = paths
            .iter()
            .filter(|path| !path.starts_with(BUILTIN_PATH_PREFIX))
            .cloned()
            .collect();
        let mut result = load_extensions_cached(&file_paths, &context, &self.module_loader).await;
        for path in paths {
            if !path.starts_with(BUILTIN_PATH_PREFIX) {
                continue;
            }
            let Some(builtin) = self
                .builtin_extensions
                .get(&path[BUILTIN_PATH_PREFIX.len()..])
            else {
                result.errors.push(ExtensionLoadError {
                    path: path.clone(),
                    error: format!("Unknown built-in extension: {path}"),
                });
                continue;
            };
            match load_extension_from_factory(
                std::sync::Arc::clone(builtin.factory()),
                &context,
                path,
            )
            .await
            {
                Ok(mut extension) => {
                    extension.hidden = true;
                    extension.replaceable = builtin.replaceable();
                    result.extensions.push(extension);
                }
                Err(error) => result.errors.push(ExtensionLoadError {
                    path: path.clone(),
                    error,
                }),
            }
        }
        result
    }

    /// `loadExtensionFactories`: the inline extensions, in the order they were supplied.
    ///
    /// A named member's path is `<inline:name>`; a bare factory's is `<inline:N>` with `N` its
    /// one-based position, which is what a load error quotes.
    async fn load_extension_factories(&self) -> LoadExtensionsResult {
        let mut extensions: Vec<LoadedExtension> = Vec::new();
        let mut errors: Vec<ExtensionLoadError> = Vec::new();
        for (index, input) in self.extension_factories.iter().enumerate() {
            let is_named = matches!(input, InlineExtension::Named { .. });
            let path = input.path(index);
            match load_extension_from_factory(
                std::sync::Arc::clone(input.factory()),
                &self.load_context,
                &path,
            )
            .await
            {
                Ok(mut extension) => {
                    extension.hidden = is_named && input.hidden();
                    extension.replaceable = is_named && input.replaceable();
                    extensions.push(extension);
                }
                Err(error) => errors.push(ExtensionLoadError { path, error }),
            }
        }
        LoadExtensionsResult {
            extensions,
            errors,
            warnings: Vec::new(),
            runtime: std::sync::Arc::clone(&self.load_context.runtime),
        }
    }

    /// `applyExtensionSourceInfo`: give every extension the source its path came from.
    fn apply_extension_source_info(
        &self,
        extensions: &mut [LoadedExtension],
        metadata_by_path: &BTreeMap<String, PathMetadata>,
    ) {
        for extension in extensions.iter_mut() {
            extension.source_info = self
                .find_source_info_for_path(&extension.path, None, Some(metadata_by_path))
                .unwrap_or_else(|| {
                    default_source_info_for_path(&extension.path, &self.agent_dir, &self.cwd)
                });
            // The original assigns the same record to everything the extension registered
            // (`applyExtensionSourceInfo`): a command's and a tool's provenance is the extension's, not
            // the loader's guess from the file's directory.
            for command in extension.commands.iter_mut() {
                command.source_info = extension.source_info.clone();
            }
        }
    }

    /// `findSourceInfoForPath`: the source info for a resource path, looking in three places.
    ///
    /// A synthetic path is its own default. An extension-provided source info wins, then a package's
    /// metadata - exactly first, then by containment, because a package contributes a directory and the
    /// resource is a file inside it.
    ///
    /// Containment is checked against a sorted map here where the original iterates insertion order.
    /// The two agree whenever a package directory and one of its own resources both match, because the
    /// directory sorts first and is also what was registered first; `packageManager.resolve` registers
    /// package roots before the files inside them.
    fn find_source_info_for_path(
        &self,
        resource_path: &str,
        extra_source_infos: Option<&BTreeMap<String, SourceInfo>>,
        metadata_by_path: Option<&BTreeMap<String, PathMetadata>>,
    ) -> Option<SourceInfo> {
        if resource_path.is_empty() {
            return None;
        }
        if is_synthetic_path(resource_path) {
            return Some(default_source_info_for_path(
                resource_path,
                &self.agent_dir,
                &self.cwd,
            ));
        }

        let platform = host_path_platform();
        let normalized_resource_path =
            resolve_path(resource_path, &self.cwd, &PathInputOptions::default());
        if let Some(extra_source_infos) = extra_source_infos {
            for (source_path, source_info) in extra_source_infos {
                if is_path_within(source_path, &normalized_resource_path, platform) {
                    return Some(SourceInfo {
                        path: resource_path.to_owned(),
                        ..source_info.clone()
                    });
                }
            }
        }

        if let Some(metadata_by_path) = metadata_by_path {
            if let Some(exact) = metadata_by_path
                .get(&normalized_resource_path)
                .or_else(|| metadata_by_path.get(resource_path))
            {
                return Some(create_source_info(resource_path, exact));
            }
            for (source_path, metadata) in metadata_by_path {
                if is_path_within(source_path, &normalized_resource_path, platform) {
                    return Some(create_source_info(resource_path, metadata));
                }
            }
        }

        None
    }

    /// `mapSkillPath`: a skill directory becomes the `SKILL.md` inside it.
    ///
    /// Only an auto-discovered or package-contributed resource is a directory rather than a file. The
    /// skill loader accepts the directory and finds the file, but the source info and the path a user
    /// sees should name the file that was loaded.
    fn map_skill_path(
        &self,
        resource: &ResolvedResource,
        metadata_by_path: &mut BTreeMap<String, PathMetadata>,
    ) -> String {
        if resource.metadata.source != "auto" && resource.metadata.origin != SourceOrigin::Package {
            return resource.path.clone();
        }
        match std::fs::metadata(&resource.path) {
            Ok(metadata) if metadata.is_dir() => {}
            _ => return resource.path.clone(),
        }
        let skill_file = join(&resource.path, "SKILL.md");
        if exists(&skill_file) {
            metadata_by_path
                .entry(skill_file.clone())
                .or_insert_with(|| resource.metadata.clone());
            return skill_file;
        }
        resource.path.clone()
    }

    /// `normalizeExtensionPaths`: resolve each path and its `baseDir` against the loader's cwd.
    fn normalize_extension_paths(
        &self,
        entries: &[ResourceExtensionPath],
    ) -> Vec<ResourceExtensionPath> {
        entries
            .iter()
            .map(|entry| {
                let mut metadata = entry.metadata.clone();
                if let Some(base_dir) = &metadata.base_dir {
                    metadata.base_dir = Some(self.resolve_resource_path(base_dir));
                }
                ResourceExtensionPath {
                    path: self.resolve_resource_path(&entry.path),
                    metadata,
                }
            })
            .collect()
    }

    /// `updateSkillsFromPaths`: load the skills those paths name and attach their source info.
    ///
    /// With `--no-skills` and no paths at all, nothing is read: the flag means "do not discover", and
    /// the empty list is the answer rather than a scan that returns nothing anyway.
    fn update_skills_from_paths(
        &mut self,
        skill_paths: &[String],
        metadata_by_path: Option<&BTreeMap<String, PathMetadata>>,
    ) {
        let mut skills_result = if self.no_skills && skill_paths.is_empty() {
            LoadSkillsResult::default()
        } else {
            load_skills(&LoadSkillsOptions {
                cwd: self.cwd.clone(),
                agent_dir: self.agent_dir.clone(),
                skill_paths: skill_paths.to_vec(),
                include_defaults: false,
            })
        };
        if let Some(apply) = &self.skills_override {
            skills_result = apply(skills_result);
        }
        let mut skills: Vec<Skill> = Vec::with_capacity(skills_result.skills.len());
        for skill in skills_result.skills {
            let source_info = self
                .find_source_info_for_path(
                    &skill.file_path,
                    Some(&self.extension_skill_source_infos),
                    metadata_by_path,
                )
                .unwrap_or_else(|| skill.source_info.clone());
            skills.push(Skill {
                source_info,
                ..skill
            });
        }
        self.skills = skills;
        self.skill_diagnostics = skills_result.diagnostics;
    }

    /// `updatePromptsFromPaths`: load the prompt templates those paths name, deduplicated by name.
    fn update_prompts_from_paths(
        &mut self,
        prompt_paths: &[String],
        metadata_by_path: Option<&BTreeMap<String, PathMetadata>>,
    ) {
        let mut prompts_result = if self.no_prompt_templates && prompt_paths.is_empty() {
            PromptSet::default()
        } else {
            let loaded = load_prompt_templates(&LoadPromptTemplatesOptions {
                cwd: self.cwd.clone(),
                agent_dir: self.agent_dir.clone(),
                prompt_paths: prompt_paths.to_vec(),
                include_defaults: false,
            });
            let mut deduped = dedupe_prompts(loaded.templates);
            let mut diagnostics = loaded.diagnostics;
            diagnostics.extend(deduped.diagnostics);
            deduped.diagnostics = diagnostics;
            deduped
        };
        if let Some(apply) = &self.prompts_override {
            prompts_result = apply(prompts_result);
        }
        let mut prompts: Vec<PromptTemplate> = Vec::with_capacity(prompts_result.prompts.len());
        for prompt in prompts_result.prompts {
            let source_info = self
                .find_source_info_for_path(
                    &prompt.file_path,
                    Some(&self.extension_prompt_source_infos),
                    metadata_by_path,
                )
                .unwrap_or_else(|| prompt.source_info.clone());
            prompts.push(PromptTemplate {
                source_info,
                ..prompt
            });
        }
        self.prompts = prompts;
        self.prompt_diagnostics = prompts_result.diagnostics;
    }

    /// `updateThemesFromPaths`: load the themes those paths name, deduplicated by name.
    ///
    /// Theme construction only needs a colour depth, so the unrelated tmux hyperlink probe is skipped.
    fn update_themes_from_paths(
        &mut self,
        theme_paths: &[String],
        metadata_by_path: Option<&BTreeMap<String, PathMetadata>>,
    ) {
        let mut themes_result = if self.no_themes && theme_paths.is_empty() {
            ThemeSet::default()
        } else {
            let color_mode = terminal_color_mode(&self.settings_manager);
            let loaded = load_themes(theme_paths, false, color_mode, &self.agent_dir, &self.cwd);
            let mut deduped = dedupe_themes(loaded.themes);
            let mut diagnostics = loaded.diagnostics;
            diagnostics.extend(deduped.diagnostics);
            deduped.diagnostics = diagnostics;
            deduped
        };
        if let Some(apply) = &self.themes_override {
            themes_result = apply(themes_result);
        }
        for theme in &themes_result.themes {
            let Some(source_path) = theme.source_path() else {
                continue;
            };
            let source_info = self
                .find_source_info_for_path(
                    source_path,
                    Some(&self.extension_theme_source_infos),
                    metadata_by_path,
                )
                .or_else(|| self.theme_source_infos.get(source_path).cloned())
                .unwrap_or_else(|| {
                    default_source_info_for_path(source_path, &self.agent_dir, &self.cwd)
                });
            self.theme_source_infos
                .insert(source_path.to_owned(), source_info);
        }
        self.themes = themes_result.themes;
        self.theme_diagnostics = themes_result.diagnostics;
    }

    /// `extendResources`: add the resources an extension contributed.
    ///
    /// The new paths join the ones the last reload produced, deduplicated by real path, and only the
    /// affected resource type is re-read - an extension that adds a skill must not make the themes
    /// reload.
    pub fn extend_resources(&mut self, paths: &ResourceExtensionPaths) {
        let skill_paths = self.normalize_extension_paths(&paths.skill_paths);
        let prompt_paths = self.normalize_extension_paths(&paths.prompt_paths);
        let theme_paths = self.normalize_extension_paths(&paths.theme_paths);

        for entry in &skill_paths {
            self.extension_skill_source_infos.insert(
                entry.path.clone(),
                create_source_info(&entry.path, &entry.metadata),
            );
        }
        for entry in &prompt_paths {
            self.extension_prompt_source_infos.insert(
                entry.path.clone(),
                create_source_info(&entry.path, &entry.metadata),
            );
        }
        for entry in &theme_paths {
            self.extension_theme_source_infos.insert(
                entry.path.clone(),
                create_source_info(&entry.path, &entry.metadata),
            );
        }

        let metadata = self.resource_metadata_by_path.clone();
        if !skill_paths.is_empty() {
            let added: Vec<String> = skill_paths.iter().map(|entry| entry.path.clone()).collect();
            let merged = self.merge_paths(&self.last_skill_paths, &added);
            self.last_skill_paths = merged.clone();
            self.update_skills_from_paths(&merged, Some(&metadata));
        }
        if !prompt_paths.is_empty() {
            let added: Vec<String> = prompt_paths
                .iter()
                .map(|entry| entry.path.clone())
                .collect();
            let merged = self.merge_paths(&self.last_prompt_paths, &added);
            self.last_prompt_paths = merged.clone();
            self.update_prompts_from_paths(&merged, Some(&metadata));
        }
        if !theme_paths.is_empty() {
            let added: Vec<String> = theme_paths.iter().map(|entry| entry.path.clone()).collect();
            let merged = self.merge_paths(&self.last_theme_paths, &added);
            self.last_theme_paths = merged.clone();
            self.update_themes_from_paths(&merged, Some(&metadata));
        }
    }

    /// `mergePaths`: both lists, resolved and deduplicated by real path, in order.
    fn merge_paths(&self, primary: &[String], additional: &[String]) -> Vec<String> {
        let platform = host_path_platform();
        let mut merged: Vec<String> = Vec::new();
        let mut seen: Vec<String> = Vec::new();
        for path in primary.iter().chain(additional) {
            let resolved = self.resolve_resource_path(path);
            let path_key = get_resource_path_key(&resolved, platform);
            if seen.contains(&path_key) {
                continue;
            }
            seen.push(path_key);
            merged.push(resolved);
        }
        merged
    }

    /// `resolveResourcePath`: a synthetic path stays as it is, everything else resolves against the cwd.
    ///
    /// `trim` is the original's, because a path copied out of a shell prompt keeps its padding.
    fn resolve_resource_path(&self, path: &str) -> String {
        if is_synthetic_path(path) {
            return path.to_owned();
        }
        resolve_path(
            path,
            &self.cwd,
            &PathInputOptions {
                trim: true,
                ..PathInputOptions::default()
            },
        )
    }

    /// `resolveExtensionLoadPath`: the path the extension loader is given for a configured path.
    fn resolve_extension_load_path(&self, path: &str) -> String {
        if is_synthetic_path(path) {
            return path.to_owned();
        }
        resolve_path(
            path,
            &self.cwd,
            &PathInputOptions {
                normalize_unicode_spaces: true,
                ..PathInputOptions::default()
            },
        )
    }

    /// `getExtensionPathKey`: the key a preloaded extension is matched to its configured path by.
    fn extension_path_key(&self, path: &str) -> String {
        get_resource_path_key(
            &self.resolve_extension_load_path(path),
            host_path_platform(),
        )
    }

    /// `discoverSystemPromptFile`: the project's `SYSTEM.md` when the project is trusted, else the
    /// global one.
    fn discover_system_prompt_file(&self) -> Option<String> {
        let project_path = join(&join(&self.cwd, DEFAULT_CONFIG_DIR_NAME), "SYSTEM.md");
        if self.settings_manager.is_project_trusted() && exists(&project_path) {
            return Some(project_path);
        }
        let global_path = join(&self.agent_dir, "SYSTEM.md");
        if exists(&global_path) {
            return Some(global_path);
        }
        None
    }

    /// `discoverAppendSystemPromptFile`: the same rule for `APPEND_SYSTEM.md`.
    fn discover_append_system_prompt_file(&self) -> Option<String> {
        let project_path = join(
            &join(&self.cwd, DEFAULT_CONFIG_DIR_NAME),
            "APPEND_SYSTEM.md",
        );
        if self.settings_manager.is_project_trusted() && exists(&project_path) {
            return Some(project_path);
        }
        let global_path = join(&self.agent_dir, "APPEND_SYSTEM.md");
        if exists(&global_path) {
            return Some(global_path);
        }
        None
    }
}

/// `getEnabledResources`: record every resource's metadata and keep the enabled ones.
///
/// Metadata is recorded for disabled resources too, because `extendResources` may later add the same
/// path from an extension and it should keep the metadata discovery gave it.
fn enabled_resources(
    metadata_by_path: &mut BTreeMap<String, PathMetadata>,
    resources: &[ResolvedResource],
) -> Vec<ResolvedResource> {
    for resource in resources {
        metadata_by_path
            .entry(resource.path.clone())
            .or_insert_with(|| resource.metadata.clone());
    }
    resources
        .iter()
        .filter(|resource| resource.enabled)
        .cloned()
        .collect()
}

/// `getEnabledPaths`: [`enabled_resources`], reduced to the paths.
fn enabled_paths(
    metadata_by_path: &mut BTreeMap<String, PathMetadata>,
    resources: &[ResolvedResource],
) -> Vec<String> {
    enabled_resources(metadata_by_path, resources)
        .into_iter()
        .map(|resource| resource.path)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A theme directory loads its files in `readdirSync` order, not filesystem order.
    #[test]
    fn themes_load_in_readdir_order() {
        let root = std::env::temp_dir().join(format!("pi-themes-order-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("the tree is creatable");
        // Created in reverse order: a filesystem that returns creation order would list `zeta` first.
        // Each file is a complete theme, because a theme is validated as it loads and a document
        // missing colour tokens is refused (`validateThemeJson`), which would leave the list empty.
        let template = include_str!("../../assets/theme/dark.json");
        for name in ["zeta", "mid", "alpha"] {
            let document = template.replace("\"name\": \"dark\"", &format!("\"name\": \"{name}\""));
            std::fs::write(root.join(format!("{name}.json")), document)
                .expect("the theme is writable");
        }

        let mut themes = Vec::new();
        let mut diagnostics = Vec::new();
        load_themes_from_dir(
            &root.to_string_lossy(),
            &mut themes,
            &mut diagnostics,
            TerminalColorMode::Truecolor,
        );
        let names: Vec<&str> = themes.iter().filter_map(Theme::name).collect();
        assert_eq!(names, ["alpha", "mid", "zeta"]);
        assert!(diagnostics.is_empty(), "{diagnostics:?}");
        let _ = std::fs::remove_dir_all(&root);
    }
}

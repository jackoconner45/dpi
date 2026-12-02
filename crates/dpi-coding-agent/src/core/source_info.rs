// Where a resource came from: its path, the source that loaded it, its scope and its origin.
//
// `core/source-info.ts`. Four small decisions, each of which a plausible port gets wrong:
//
//   * **A synthetic path names no file.** `builtin:read` and `<inline:name>` are resources the
//     package itself provides, so they are deduplicated by their path text and never resolved
//     through the filesystem.
//   * **A synthetic path's source is its prefix.** `builtin:read` is `builtin`; `<inline:x>` is
//     `inline`; a bare `<>` (or `<:x>`) is `temporary`, because an empty prefix is not a name.
//   * **A real path's key is its real path**, so a symlink and its target deduplicate. That is why
//     [`get_resource_path_key`] canonicalizes before it builds a comparison key.
//   * **`changelogPath` is only present when it is non-empty**, which is the original's
//     `...(metadata.changelogPath ? { changelogPath } : {})` spread: an empty string would claim a
//     changelog at the current directory.
//
// ## What the caller has to supply
//
// `createSourceInfo` takes `core/package-manager.ts`'s `PathMetadata`, which is that module's own type
// and is re-exported here: discovery produces it, this module reads five of its six members
// (`packageRoot` is not copied into a `SourceInfo`).
//
// `canonicalizePath` reads the filesystem and `getPathComparisonKey` folds case on Windows, so the
// platform is a parameter, as it is in [`crate::utils::paths`]: the crate does not read
// `process.platform`.

use dpi_ai_core::{JsonObject, JsonValue};

use crate::utils::paths::{PathPlatform, canonicalize_path, get_path_comparison_key};

/// `SourceScope`: who the resource belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SourceScope {
    /// The user's own configuration.
    User,
    /// The project's configuration.
    Project,
    /// Loaded for this run only, or of no lasting scope.
    Temporary,
}

impl SourceScope {
    /// The wire spelling, which is the original's union member.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            SourceScope::User => "user",
            SourceScope::Project => "project",
            SourceScope::Temporary => "temporary",
        }
    }
}

/// `SourceOrigin`: whether a package contributed the resource or it was declared directly.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SourceOrigin {
    /// Loaded as part of an installed package.
    Package,
    /// Declared by the user or the project itself.
    TopLevel,
}

impl SourceOrigin {
    /// The wire spelling, which is the original's union member.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            SourceOrigin::Package => "package",
            SourceOrigin::TopLevel => "top-level",
        }
    }
}

/// One resource's provenance, `SourceInfo`.
///
/// Member order is the original's, because an extension reads this object through the API and a
/// reader that prints it sees `JSON.stringify`'s order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SourceInfo {
    /// The resource's path. Synthetic for a built-in or in-memory resource.
    pub path: String,
    /// Who provided it: `builtin`, `sdk`, `local`, a package name, a synthetic prefix.
    pub source: String,
    /// Whose configuration it belongs to.
    pub scope: SourceScope,
    /// Whether a package contributed it.
    pub origin: SourceOrigin,
    /// The directory relative paths in the resource resolve against.
    pub base_dir: Option<String>,
    /// The changelog the package ships, when it ships one.
    pub changelog_path: Option<String>,
}

impl SourceInfo {
    /// The object `JSON.stringify` would write for this value, in the original's member order.
    #[must_use]
    pub fn to_json(&self) -> JsonValue {
        let mut object = JsonObject::new();
        object.insert("path", self.path.clone());
        object.insert("source", self.source.clone());
        object.insert("scope", self.scope.as_str());
        object.insert("origin", self.origin.as_str());
        if let Some(base_dir) = &self.base_dir {
            object.insert("baseDir", base_dir.clone());
        }
        if let Some(changelog_path) = &self.changelog_path {
            object.insert("changelogPath", changelog_path.clone());
        }
        JsonValue::Object(object)
    }
}

/// `SourcePackageIdentity`: the two members that name a package's contribution.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SourcePackageIdentity {
    /// The source, as in [`SourceInfo::source`].
    pub source: String,
    /// The scope, as in [`SourceInfo::scope`].
    pub scope: SourceScope,
}

/// `getSourcePackageKey`: a deduplication key for one package's contribution.
///
/// `JSON.stringify({source, scope})`, so the member order and the escaping are the original's.
#[must_use]
pub fn get_source_package_key(identity: &SourcePackageIdentity) -> String {
    let mut object = JsonObject::new();
    object.insert("source", identity.source.clone());
    object.insert("scope", identity.scope.as_str());
    JsonValue::Object(object).to_json_text()
}

/// Prefix of built-in tool and extension paths, such as `builtin:read` or `builtin:mcp`.
pub const BUILTIN_PATH_PREFIX: &str = "builtin:";

/// `getSyntheticPathSource`: the source a path that names no file implies.
///
/// `builtin` for `builtin:<name>`; the angle-bracket prefix for `<prefix:name>`; `temporary` when that
/// prefix is empty. `None` for a path that names a file, and for a `builtin:`-less path that only
/// starts with `<` (which [`is_synthetic_path`] still calls synthetic).
#[must_use]
pub fn get_synthetic_path_source(path: &str) -> Option<String> {
    if path.starts_with(BUILTIN_PATH_PREFIX) {
        return Some("builtin".to_owned());
    }
    if path.starts_with('<') && path.ends_with('>') {
        // `<` and `>` are one byte each, so the inner slice is always a character boundary.
        let inner = &path[1..path.len() - 1];
        let prefix = inner.split(':').next().unwrap_or("");
        return Some(if prefix.is_empty() {
            "temporary".to_owned()
        } else {
            prefix.to_owned()
        });
    }
    None
}

/// `isSyntheticPath`: whether the path names no file.
///
/// Note the asymmetry with [`get_synthetic_path_source`]: a lone `<foo` is synthetic here (it starts
/// with `<`) but has no source, because the original's second test also requires a closing `>`.
#[must_use]
pub fn is_synthetic_path(path: &str) -> bool {
    path.starts_with(BUILTIN_PATH_PREFIX) || path.starts_with('<')
}

/// `getResourcePathKey`: the key resources are deduplicated by.
///
/// Synthetic paths are their own key; a file path is its real path (symlinks followed) under the
/// platform's comparison rules.
#[must_use]
pub fn get_resource_path_key(path: &str, platform: PathPlatform) -> String {
    if is_synthetic_path(path) {
        return path.to_owned();
    }
    get_path_comparison_key(&canonicalize_path(path), platform)
}

/// `core/package-manager.ts`'s `PathMetadata`, re-exported so this module's callers keep their path.
///
/// Discovery produces it and [`create_source_info`] reads five of its six members; `packageRoot` is a
/// package's own directory and is not copied into a `SourceInfo`.
pub use crate::core::package_manager::PathMetadata;

/// `createSourceInfo`: a provenance record for a path that exists in a metadata registry.
///
/// An empty `changelogPath` is dropped, which is the original's truthiness test: the member is
/// present only when it names a file.
#[must_use]
pub fn create_source_info(path: &str, metadata: &PathMetadata) -> SourceInfo {
    SourceInfo {
        path: path.to_owned(),
        source: metadata.source.clone(),
        scope: metadata.scope,
        origin: metadata.origin,
        base_dir: metadata.base_dir.clone(),
        changelog_path: metadata
            .changelog_path
            .clone()
            .filter(|changelog| !changelog.is_empty()),
    }
}

/// What [`create_synthetic_source_info`] is told about a synthetic resource.
///
/// The defaults live here rather than in the function signature because Rust has no optional named
/// arguments: `Default` is the original's `options` with nothing but `source` set.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SyntheticSourceInfoOptions {
    /// Who provides the resource: `builtin`, `sdk`, `local`, or a synthetic prefix.
    pub source: String,
    /// Whose configuration it belongs to. Default: `temporary`.
    pub scope: SourceScope,
    /// Whether a package contributed it. Default: `top-level`.
    pub origin: SourceOrigin,
    /// The directory relative paths in it resolve against.
    pub base_dir: Option<String>,
    /// The changelog the package ships, when it ships one.
    pub changelog_path: Option<String>,
}

impl SyntheticSourceInfoOptions {
    /// The scope and origin the original defaults to, with the required `source`.
    #[must_use]
    pub fn new(source: &str) -> Self {
        Self {
            source: source.to_owned(),
            scope: SourceScope::Temporary,
            origin: SourceOrigin::TopLevel,
            base_dir: None,
            changelog_path: None,
        }
    }
}

/// `createSyntheticSourceInfo`: provenance for a resource that names no file.
#[must_use]
pub fn create_synthetic_source_info(
    path: &str,
    options: &SyntheticSourceInfoOptions,
) -> SourceInfo {
    SourceInfo {
        path: path.to_owned(),
        source: options.source.clone(),
        scope: options.scope,
        origin: options.origin,
        base_dir: options.base_dir.clone(),
        changelog_path: options
            .changelog_path
            .clone()
            .filter(|changelog| !changelog.is_empty()),
    }
}

/// The roots a scope installs packages into, user first: `<agent_dir>` and `<cwd>/.dpi`.
fn package_scope_roots(agent_dir: &str, cwd: &str) -> [(String, SourceScope); 2] {
    [
        (agent_dir.to_owned(), SourceScope::User),
        (
            std::path::Path::new(cwd)
                .join(crate::config::DEFAULT_CONFIG_DIR_NAME)
                .to_string_lossy()
                .into_owned(),
            SourceScope::Project,
        ),
    ]
}

/// The part of `path` inside `root`, or `None` when it is `root` itself or outside it.
///
/// Both sides are already normalized absolute paths, so the comparison is a component prefix test:
/// no filesystem access, and a package name's case survives because nothing is folded.
fn path_below(path: &str, root: &str) -> Option<String> {
    if root.is_empty() {
        return None;
    }
    let rest = std::path::Path::new(path).strip_prefix(root).ok()?;
    let rest = rest.to_string_lossy().into_owned();
    (!rest.is_empty()).then_some(rest)
}

/// The provenance an installed package's path implies: the npm package or the git checkout the path
/// sits in.
///
/// The package manager's metadata registry is the authority for this (`PathMetadata::source` is
/// `npm:<pkg>` or the configured repository string, and `origin` is `package`), and
/// `core/resource_loader.rs`'s `apply_extension_source_info` copies it onto every extension and the
/// commands and tools it registered. This function answers the same question from the path alone, for
/// the caller that is handed paths rather than the registry: the runtime binding, which evaluates an
/// extension from its path and had no provenance to report (`[t]` for an npm package's command where
/// the original shows `[u:npm:pi-goal-x]`).
///
/// The layout this recognises is the one whose package identity the path carries unambiguously:
/// `<root>/npm/node_modules/<pkg>/...` is that package, `npm:<pkg>`, in `root`'s scope, origin
/// `package`, with the package's own directory as `baseDir`. A scoped package keeps both of its
/// segments, so `@scope/name` is one package and not two.
///
/// A repository checkout (`<root>/git/<host>/<path>/...`) is deliberately *not* read this way: the
/// directory says where the checkout starts but not where the repository path ends (`host/acme/tools`
/// and `host/group/sub/repo` are both valid install roots), and it does not carry the ref the spec
/// pinned. Guessing there would report a source string the registry never wrote, so a git source's
/// record comes from the registry - [`crate::core::extensions::runtime_binding::ExtensionRuntimeBinding::attach_source_infos`]
/// is the seam that hands it over.
///
/// `None` for every other path: an extension declared directly has no package identity, and the
/// caller's `auto`/`local` rules decide it.
#[must_use]
pub fn installed_package_source_info(
    file_path: &str,
    agent_dir: &str,
    cwd: &str,
) -> Option<SourceInfo> {
    if file_path.is_empty() || is_synthetic_path(file_path) {
        return None;
    }
    let normalized = crate::utils::paths::resolve_path(
        file_path,
        cwd,
        &crate::utils::paths::PathInputOptions::default(),
    );
    for (root, scope) in package_scope_roots(agent_dir, cwd) {
        let npm_root = std::path::Path::new(&root)
            .join("npm")
            .join("node_modules")
            .to_string_lossy()
            .into_owned();
        if let Some(rest) = path_below(&normalized, &npm_root) {
            let mut segments = rest.split(['/', '\\']).filter(|part| !part.is_empty());
            let first = segments.next()?;
            let name = if first.starts_with('@') {
                // An npm scope is a directory of its own; the package is the pair.
                match segments.next() {
                    Some(second) => format!("{first}/{second}"),
                    None => continue,
                }
            } else {
                first.to_owned()
            };
            let package_root = std::path::Path::new(&npm_root)
                .join(&name)
                .to_string_lossy()
                .into_owned();
            return Some(SourceInfo {
                path: file_path.to_owned(),
                source: format!("npm:{name}"),
                scope,
                origin: SourceOrigin::Package,
                base_dir: Some(package_root),
                changelog_path: None,
            });
        }
    }
    None
}

/// `getAutocompleteSourceTag`: the tag a command's palette row carries, `[u:npm:pi-goal-x]`.
///
/// Built-in sources are untagged, like the built-in commands themselves. Otherwise the prefix is the
/// scope (`u`, `p`, or `t` for anything that is not user or project), and the suffix names the
/// package: `auto`, `local` and `cli` render the bare prefix, an npm source is passed through
/// (`npm:<pkg>`), a repository renders `git:<host>/<path>@<ref>`, and any other source renders the
/// bare prefix.
///
/// This is the rule `modes/interactive/tui_renderer.rs`'s private
/// `autocomplete_source_tag` implements for the palette; it lives here as well because the tag is a
/// property of a [`SourceInfo`], and a caller that reports provenance without the interactive mode
/// needs the same answer.
#[must_use]
pub fn get_autocomplete_source_tag(source_info: &SourceInfo) -> Option<String> {
    if source_info.source == "builtin" {
        return None;
    }
    let scope_prefix = match source_info.scope {
        SourceScope::User => "u",
        SourceScope::Project => "p",
        SourceScope::Temporary => "t",
    };
    let source = source_info.source.trim();
    if source.is_empty() {
        return Some(scope_prefix.to_owned());
    }
    if matches!(source, "auto" | "local" | "cli") {
        return Some(scope_prefix.to_owned());
    }
    if source.starts_with("npm:") {
        return Some(format!("{scope_prefix}:{source}"));
    }
    if let Some(git) = crate::utils::git::parse_git_url(source) {
        let reference = git
            .spec_ref
            .as_deref()
            .map(|spec_ref| format!("@{spec_ref}"))
            .unwrap_or_default();
        return Some(format!(
            "{scope_prefix}:git:{}/{}{reference}",
            git.host, git.path
        ));
    }
    Some(scope_prefix.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scope_info(source: &str, scope: SourceScope) -> SourceInfo {
        SourceInfo {
            path: "/tmp/extension.js".to_owned(),
            source: source.to_owned(),
            scope,
            origin: SourceOrigin::TopLevel,
            base_dir: None,
            changelog_path: None,
        }
    }

    /// The three shapes a palette row can take, `getAutocompleteSourceTag`'s branches: a package's
    /// name after the scope, a repository as `git:host/path@ref`, and the bare scope for a resource
    /// declared directly. A built-in is untagged, which is the fourth case.
    #[test]
    fn the_palette_tag_names_the_package_repository_or_bare_scope() {
        // `npm:<pkg>` passes through, so `pi-goal-x` tags as the original's `[u:npm:pi-goal-x]`.
        assert_eq!(
            get_autocomplete_source_tag(&scope_info("npm:pi-goal-x", SourceScope::User)),
            Some("u:npm:pi-goal-x".to_owned())
        );
        assert_eq!(
            get_autocomplete_source_tag(&scope_info(
                "npm:@narumitw/pi-usage",
                SourceScope::Project
            )),
            Some("p:npm:@narumitw/pi-usage".to_owned())
        );
        // A repository renders `git:<host>/<path>` with the ref it pinned.
        assert_eq!(
            get_autocomplete_source_tag(&scope_info(
                "git:github.com/acme/tools@v1",
                SourceScope::Temporary
            )),
            Some("t:git:github.com/acme/tools@v1".to_owned())
        );
        // A source that is none of those renders the bare scope prefix.
        assert_eq!(
            get_autocomplete_source_tag(&scope_info("auto", SourceScope::User)),
            Some("u".to_owned())
        );
        assert_eq!(
            get_autocomplete_source_tag(&scope_info("local", SourceScope::Project)),
            Some("p".to_owned())
        );
        assert_eq!(
            get_autocomplete_source_tag(&scope_info("something-else", SourceScope::Temporary)),
            Some("t".to_owned())
        );
        // A built-in extension's command is untagged, like the built-in commands themselves.
        assert_eq!(
            get_autocomplete_source_tag(&scope_info("builtin", SourceScope::Temporary)),
            None
        );
    }

    /// A package's own install directory is its provenance: the npm name (both segments of a scoped
    /// one), the scope of the root it was installed under, and `package` as its origin.
    #[test]
    fn a_package_install_directory_names_its_package_and_scope() {
        let agent = "/home/user/.dpi/agent";
        let cwd = "/home/user/project";

        let user = installed_package_source_info(
            "/home/user/.dpi/agent/npm/node_modules/pi-goal-x/extensions/goal.ts",
            agent,
            cwd,
        )
        .expect("a user npm package");
        assert_eq!(user.source, "npm:pi-goal-x");
        assert_eq!(user.scope, SourceScope::User);
        assert_eq!(user.origin, SourceOrigin::Package);
        assert_eq!(
            user.base_dir.as_deref(),
            Some("/home/user/.dpi/agent/npm/node_modules/pi-goal-x")
        );

        let scoped = installed_package_source_info(
            "/home/user/.dpi/agent/npm/node_modules/@narumitw/pi-usage/extensions/usage.js",
            agent,
            cwd,
        )
        .expect("a scoped npm package");
        assert_eq!(scoped.source, "npm:@narumitw/pi-usage");
        assert_eq!(scoped.scope, SourceScope::User);

        let project = installed_package_source_info(
            "/home/user/project/.dpi/npm/node_modules/pi-subagents/index.js",
            agent,
            cwd,
        )
        .expect("a project npm package");
        assert_eq!(project.source, "npm:pi-subagents");
        assert_eq!(project.scope, SourceScope::Project);

        // A checkout's directory does not say where the repository path ends or which ref it pinned,
        // so a git source's record comes from the registry (`attach_source_infos`), not from the path.
        assert_eq!(
            installed_package_source_info(
                "/home/user/.dpi/agent/git/github.com/acme/tools/extensions/tools.ts",
                agent,
                cwd
            ),
            None
        );

        // A path that is not a package's install directory has no package identity of its own.
        assert_eq!(
            installed_package_source_info("/home/user/.dpi/agent/extensions/local.js", agent, cwd),
            None
        );
        assert_eq!(
            installed_package_source_info("/home/user/project/extension.ts", agent, cwd),
            None
        );
        assert_eq!(
            installed_package_source_info("builtin:read", agent, cwd),
            None
        );
    }
}

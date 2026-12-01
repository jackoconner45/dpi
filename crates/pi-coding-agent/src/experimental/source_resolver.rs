// Resolving the workspace packages' source aliases at runtime.
//
// `experimental/source-resolver.ts` preloads a Node module resolver hook so an internal source
// process resolves `@earendil-works/*` specifiers through `tsconfig.json`'s `compilerOptions.paths`
// instead of falling through to a stale `dist/` file. Node 26 strips TypeScript but does not apply
// those aliases, which is the whole reason the module exists.
//
// What is portable is the rule, not the hook: parse the alias table, match a specifier, try each
// replacement in order, and accept the first candidate that exists on disk and is a file. The hook
// itself is a Node API (`registerHooks`), so here [`resolve_source_specifier`] is the answer the
// hook would return and the host installs it.
//
// ## The orderings that are part of the contract
//
//   * **Aliases sort by pattern length, longest first**, so the specific
//     `@earendil-works/pi-ai/dist/*` is tried before the general `@earendil-works/pi-ai/*`.
//   * **Replacements are tried in declaration order**, and the first existing file wins.
//   * **A matched alias with no existing replacement is a refusal, not a fallthrough.** A module
//     that is ours but not on disk must not silently resolve to a package's `dist/`, which is the
//     failure this whole file exists to prevent.
//
// ## Deviations, and why
//
//   * **The alias table is data.** The original reads `tsconfig.json` and validates it at module
//     load, throwing before anything else runs. The filesystem is a trust boundary, so the parse is
//     a function a caller applies to the document it read ([`parse_source_aliases`]); an entry with
//     two wildcards is reported rather than thrown, because a library that aborts a process on a
//     config error is not one a Rust caller can guard.
//   * **`file:` URL formatting is the caller's.** The hook answers a URL; a Rust resolver answers
//     the path, and `url::Url::from_file_path` is the one-line conversion at the call site.

use std::path::{Component, Path, PathBuf};

use pi_ai_core::JsonValue;

/// The prefix a tsconfig `paths` entry must have to be an alias this resolver owns.
pub const ALIAS_PREFIX: &str = "@earendil-works/";

/// One `compilerOptions.paths` entry, split around its wildcard.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SourceAlias {
    /// The entry as the tsconfig wrote it, which is what a refusal names.
    pub pattern: String,
    /// The text before the wildcard, or the whole pattern when it has none.
    pub prefix: String,
    /// The text after the wildcard, empty when it has none.
    pub suffix: String,
    /// The paths the alias may resolve to, in declaration order.
    pub replacements: Vec<String>,
}

/// Why an alias could not be built or applied.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SourceResolverError {
    /// The tsconfig has no `compilerOptions.paths` object.
    MissingPaths {
        /// The `tsconfig.json` that was read.
        tsconfig_path: String,
    },
    /// A pattern has more than one `*`, which the original refuses to guess about.
    MultipleWildcards {
        /// The offending pattern.
        pattern: String,
    },
    /// A pattern matched the specifier, but none of its replacements is a file.
    Unresolved {
        /// The specifier that was asked for.
        specifier: String,
        /// The pattern that matched it.
        pattern: String,
    },
}

impl SourceResolverError {
    /// The error's message, as the original's `throw new Error` builds it.
    #[must_use]
    pub fn message(&self) -> String {
        match self {
            SourceResolverError::MissingPaths { tsconfig_path } => {
                format!("Source runtime requires compilerOptions.paths in {tsconfig_path}")
            }
            SourceResolverError::MultipleWildcards { pattern } => {
                format!("Source runtime does not support multiple wildcards in {pattern}")
            }
            SourceResolverError::Unresolved { specifier, pattern } => format!(
                "Source runtime could not resolve {specifier} through tsconfig path {pattern}"
            ),
        }
    }
}

impl std::fmt::Display for SourceResolverError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message())
    }
}

impl std::error::Error for SourceResolverError {}

/// The aliases a `compilerOptions.paths` document declares, longest pattern first.
///
/// Only `@earendil-works/` entries are aliases this resolver owns; a `paths` entry for any other
/// package is Node's business. The sort is stable, so two patterns of the same length keep the
/// order the tsconfig gave them, as the original's `sort` does.
///
/// # Errors
///
/// [`SourceResolverError::MultipleWildcards`] for a pattern with two `*`, which the original
/// refuses because it cannot decide which to substitute.
pub fn parse_source_aliases(paths: &JsonValue) -> Result<Vec<SourceAlias>, SourceResolverError> {
    let mut aliases = Vec::new();
    let Some(object) = paths.as_object() else {
        return Ok(aliases);
    };
    for (pattern, replacements) in object.iter() {
        if !pattern.starts_with(ALIAS_PREFIX) {
            continue;
        }
        let Some(replacements) = replacements.as_array() else {
            continue;
        };
        let wildcard = pattern.find('*');
        if let Some(index) = wildcard {
            if pattern[index + 1..].contains('*') {
                return Err(SourceResolverError::MultipleWildcards {
                    pattern: pattern.to_owned(),
                });
            }
        }
        let (prefix, suffix) = match wildcard {
            Some(index) => (&pattern[..index], &pattern[index + 1..]),
            None => (pattern, ""),
        };
        aliases.push(SourceAlias {
            pattern: pattern.to_owned(),
            prefix: prefix.to_owned(),
            suffix: suffix.to_owned(),
            replacements: replacements
                .iter()
                .filter_map(|entry| entry.as_str().map(str::to_owned))
                .collect(),
        });
    }
    // Stable, so two patterns of the same length keep the order the tsconfig gave them.
    aliases.sort_by_key(|alias| std::cmp::Reverse(alias.pattern.len()));
    Ok(aliases)
}

/// The text an alias's wildcard matched, or `None` when the alias does not apply.
///
/// A pattern without a wildcard matches only itself and captures the empty string, which is what
/// the original's exact-equality branch returns.
#[must_use]
pub fn match_alias(alias: &SourceAlias, specifier: &str) -> Option<String> {
    if !alias.pattern.contains('*') {
        return (specifier == alias.pattern).then(String::new);
    }
    let rest = specifier
        .strip_prefix(&alias.prefix)?
        .strip_suffix(&alias.suffix)?;
    Some(rest.to_owned())
}

/// The file an alias replacement names, or `None` when it names nothing on disk.
///
/// `node:path.resolve`'s fold, the root guard, and the extension rule are the original's: a `.js`,
/// `.mjs` or `.cjs` replacement names a source file with the matching TypeScript extension; a
/// `.ts`, `.mts`, `.cts` or `.json` replacement is already a source file; anything else is tried as
/// written, then with `.ts`, then as a directory's `index.ts`.
#[must_use]
pub fn resolve_source_path(repository_root: &Path, replacement: &str) -> Option<PathBuf> {
    let base = resolve_against(repository_root, replacement);
    // A replacement may not escape the repository: the tsconfig is the only place an alias comes
    // from, and a path outside the root would load someone else's file under our name.
    if !base.starts_with(repository_root) || base == repository_root {
        return None;
    }
    let extension = base.extension().and_then(|extension| extension.to_str());
    let candidates: Vec<PathBuf> = match extension {
        Some("js") | Some("mjs") | Some("cjs") => {
            let source = match extension {
                Some("js") => "ts",
                Some("mjs") => "mts",
                _ => "cts",
            };
            vec![base.clone(), base.with_extension(source)]
        }
        Some("ts" | "mts" | "cts" | "json") => vec![base.clone()],
        _ => vec![
            base.clone(),
            base.with_extension("ts"),
            base.join("index.ts"),
        ],
    };
    candidates.into_iter().find(|candidate| candidate.is_file())
}

/// The file `specifier` resolves to, `Ok(None)` when no alias owns it, or the refusal.
///
/// `Ok(None)` is the original's `nextResolve` path: the specifier is Node's to resolve, and it is
/// what `typebox` or `node:fs` answers. An aliased specifier that resolves to nothing is the
/// refusal instead, so a stale `dist/` cannot be picked up silently.
///
/// # Errors
///
/// [`SourceResolverError::Unresolved`] when an alias matched and no replacement is a file.
pub fn resolve_source_specifier(
    aliases: &[SourceAlias],
    repository_root: &Path,
    specifier: &str,
) -> Result<Option<PathBuf>, SourceResolverError> {
    let mut matched: Option<&SourceAlias> = None;
    for alias in aliases {
        let Some(wildcard) = match_alias(alias, specifier) else {
            continue;
        };
        matched.get_or_insert(alias);
        for replacement in &alias.replacements {
            let candidate = replacement.replace('*', &wildcard);
            if let Some(resolved) = resolve_source_path(repository_root, &candidate) {
                return Ok(Some(resolved));
            }
        }
    }
    match matched {
        Some(alias) => Err(SourceResolverError::Unresolved {
            specifier: specifier.to_owned(),
            pattern: alias.pattern.clone(),
        }),
        None => Ok(None),
    }
}

/// `node:path.resolve`'s lexical fold of `relative` against `root`.
///
/// Only the components a module specifier can contain are folded: `.`, `..` and separators. An
/// absolute replacement discards the root, as `resolve` does.
fn resolve_against(root: &Path, relative: &str) -> PathBuf {
    let mut out = if Path::new(relative).is_absolute() {
        PathBuf::new()
    } else {
        root.to_path_buf()
    };
    for component in Path::new(relative).components() {
        match component {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paths(document: &str) -> JsonValue {
        JsonValue::parse(document).expect("the test document is JSON")
    }

    #[test]
    fn only_the_workspace_packages_are_aliases() {
        let aliases = parse_source_aliases(&paths(
            r#"{"@earendil-works/pi-ai": ["./packages/ai/src/index.ts"], "typebox": ["./node_modules/typebox"]}"#,
        ))
        .expect("one wildcard-free alias");
        assert_eq!(aliases.len(), 1);
        assert_eq!(aliases[0].pattern, "@earendil-works/pi-ai");
    }

    #[test]
    fn a_longer_pattern_comes_first() {
        let aliases = parse_source_aliases(&paths(
            r#"{
                "@earendil-works/pi-ai/*": ["./packages/ai/src/*.ts"],
                "@earendil-works/pi-ai": ["./packages/ai/src/index.ts"],
                "@earendil-works/pi-ai/dist/*": ["./packages/ai/src/*"]
            }"#,
        ))
        .expect("wildcard aliases");
        let patterns: Vec<&str> = aliases.iter().map(|alias| alias.pattern.as_str()).collect();
        assert_eq!(
            patterns,
            [
                "@earendil-works/pi-ai/dist/*",
                "@earendil-works/pi-ai/*",
                "@earendil-works/pi-ai",
            ]
        );
    }

    #[test]
    fn two_wildcards_are_refused() {
        let error = parse_source_aliases(&paths(r#"{"@earendil-works/a/*/b/*": ["./x"]}"#))
            .expect_err("two wildcards cannot be substituted");
        assert_eq!(
            error.message(),
            "Source runtime does not support multiple wildcards in @earendil-works/a/*/b/*"
        );
    }

    #[test]
    fn a_wildcardless_pattern_matches_only_itself() {
        let alias = SourceAlias {
            pattern: "@earendil-works/pi-ai".to_owned(),
            prefix: "@earendil-works/pi-ai".to_owned(),
            suffix: String::new(),
            replacements: vec!["./packages/ai/src/index.ts".to_owned()],
        };
        assert_eq!(
            match_alias(&alias, "@earendil-works/pi-ai"),
            Some(String::new())
        );
        assert_eq!(match_alias(&alias, "@earendil-works/pi-ai/utils/sse"), None);
    }

    #[test]
    fn a_wildcard_captures_the_middle_text() {
        let alias = SourceAlias {
            pattern: "@earendil-works/pi-ai/*".to_owned(),
            prefix: "@earendil-works/pi-ai/".to_owned(),
            suffix: String::new(),
            replacements: vec!["./packages/ai/src/*.ts".to_owned()],
        };
        assert_eq!(
            match_alias(&alias, "@earendil-works/pi-ai/utils/sse"),
            Some("utils/sse".to_owned())
        );
        assert_eq!(match_alias(&alias, "@earendil-works/pi-tui"), None);
    }

    #[test]
    fn a_replacement_outside_the_root_is_refused() {
        let root = Path::new("/repository");
        assert!(resolve_source_path(root, "../outside.ts").is_none());
        assert!(resolve_source_path(root, "/elsewhere/file.ts").is_none());
    }
}

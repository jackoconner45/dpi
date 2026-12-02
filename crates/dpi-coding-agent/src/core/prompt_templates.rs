// `core/prompt-templates.ts`: the `/name args` templates a project or a user installs.
//
// Three pieces, and each is the reason the module exists:
//
//   * **Discovery.** Two default directories (the agent's `prompts/`, then the project's
//     `.dpi/prompts/`) are scanned non-recursively for `.md` files, then the explicit `--prompt-template`
//     paths are added in the order given. A directory is one level only, because a prompt's name is its
//     file's stem and a nested file would claim a name a sibling could not be told from.
//   * **The frontmatter parse.** `description` comes from the block, else from the body's first
//     non-blank line, cut at 60 characters with an ellipsis; `argument-hint` is present only when it is
//     a non-empty string, so `argument-hint: ""` is absent rather than empty.
//   * **Expansion.** `parseCommandArgs` splits with bash quoting rules, and `substituteArgs` replaces
//     four placeholder forms in one pass - never recursively, so an argument that happens to contain
//     `$1` stays literal text.
//
// ## Why the substitution is a scanner
//
// The original is one `/g` regular expression with three alternatives. The crate has no
// regular-expression dependency, and the alternatives are decidable by looking at a few characters, so
// [`substitute_args`] is a scanner that tries them in the same order at each `$`: `${target:-default}`,
// then `${@:start[:length]}`, then `$target`. Leftmost-first at a position is what makes `${@:-x}` a
// default rather than a slice, and it is the only ordering subtlety in the grammar.
//
// ## Two documented deviations
//
//   * **The 60-character cut is by code point**, where `String.prototype.slice` cuts by UTF-16 code
//     unit. They agree for every ASCII line; they differ only for a first line holding an astral
//     character at the boundary, where the original would produce a lone surrogate.
//   * **A file read error's message is the host's**, where Node's is `ENOENT: no such file …`. The
//     diagnostic keeps the original's shape (`type: warning`, the message, the path).

use std::path::{Path, PathBuf};

use crate::config::DEFAULT_CONFIG_DIR_NAME;
use crate::core::source_info::{
    SourceInfo, SourceOrigin, SourceScope, SyntheticSourceInfoOptions, create_synthetic_source_info,
};
use crate::diagnostics::{DiagnosticLevel, ResourceDiagnostic};
use crate::utils::frontmatter::parse_frontmatter;
use crate::utils::paths::{
    PathInputOptions, PathPlatform, host_path_platform, resolve_path, sorted_dir_entries,
};

/// One prompt template, `PromptTemplate`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PromptTemplate {
    /// The file's stem, which is the name `/name` expands.
    pub name: String,
    /// The one-line description a menu shows.
    pub description: String,
    /// The argument hint, when the frontmatter carries a non-empty one.
    pub argument_hint: Option<String>,
    /// The body, with placeholders expanded on use.
    pub content: String,
    /// Where it came from.
    pub source_info: SourceInfo,
    /// The file's absolute path.
    pub file_path: String,
}

/// What [`load_prompt_templates`] is told, `LoadPromptTemplatesOptions`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoadPromptTemplatesOptions {
    /// Working directory for project-local templates.
    pub cwd: String,
    /// Agent config directory for global templates.
    pub agent_dir: String,
    /// Explicit template paths: files or directories.
    pub prompt_paths: Vec<String>,
    /// Whether the two default directories are scanned.
    pub include_defaults: bool,
}

/// What [`load_prompt_templates`] answers, `LoadPromptTemplatesResult`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LoadPromptTemplatesResult {
    /// The templates, in the order discovery found them.
    pub templates: Vec<PromptTemplate>,
    /// What discovery reported.
    pub diagnostics: Vec<ResourceDiagnostic>,
}

/// `parseCommandArgs`: split a command line with bash quoting rules.
///
/// Quotes only open at the *start* of an argument, so an apostrophe inside a word stays literal and
/// `it's` is one argument. A backslash before the open quote's own character keeps that character: in
/// `"say \"hi\""` the escaped quotes are text. An unclosed quote is not an error: the quote character
/// becomes text and parsing resumes from where it opened, which is what makes `"abc` one argument
/// spelled `"abc`.
#[must_use]
pub fn parse_command_args(args: &str) -> Vec<String> {
    let characters: Vec<char> = args.chars().collect();
    let mut arguments: Vec<String> = Vec::new();
    let mut current = String::new();
    // Whether a token has started, so a quoted empty string is kept as an argument.
    let mut has_token = false;
    let mut in_quote: Option<char> = None;
    let mut quote_start = 0usize;

    let mut index = 0usize;
    while index < characters.len() {
        let character = characters[index];
        if let Some(open) = in_quote {
            if character == '\\' && characters.get(index + 1) == Some(&open) {
                current.push(open);
                index += 2;
                // The unclosed-quote re-read tests the last index, so a skipped character has to be
                // measured against the same index the original would see.
                if index > characters.len() {
                    break;
                }
                continue;
            }
            if character == open {
                in_quote = None;
            } else {
                current.push(character);
            }
        } else if (character == '"' || character == '\'') && !has_token {
            in_quote = Some(character);
            quote_start = index;
            has_token = true;
        } else if character.is_whitespace() {
            if has_token {
                arguments.push(std::mem::take(&mut current));
                has_token = false;
            }
        } else {
            current.push(character);
            has_token = true;
        }

        if in_quote.is_some() && index == characters.len() - 1 {
            // Unclosed: the quote is text, and the rest is re-read normally. `current` was empty when
            // the quote opened, because a quote only ever opens a new argument.
            in_quote = None;
            current.clear();
            current.push(characters[quote_start]);
            index = quote_start;
        }
        index += 1;
    }

    if has_token {
        arguments.push(current);
    }
    arguments
}

/// `substituteArgs`: replace the four placeholder forms in `content`.
///
/// The forms, in the order they are tried at each `$`:
///
///   * `${N:-default}`, `${@:-default}`, `${ARGUMENTS:-default}` - the value, or the default when the
///     value is empty *or absent*.
///   * `${@:N}` and `${@:N:L}` - the arguments from the 1-based `N`, optionally only `L` of them.
///     `N` of 0 is treated as 1, which is bash's convention.
///   * `$N`, `$@`, `$ARGUMENTS` - the argument, all arguments joined by one space.
///
/// A placeholder is replaced with its value once: a value that itself looks like a placeholder is not
/// rescanned, which is what stops an argument from injecting the rest of the template.
///
/// The alternatives are tried in the original's order, and that order *is* the grammar: `${@:-x}` is a
/// default only because the default form is tried first, since a slice needs a digit run where the
/// default has `-`.
#[must_use]
pub fn substitute_args(content: &str, args: &[String]) -> String {
    let all_args = args.join(" ");
    let mut out = String::with_capacity(content.len());
    let characters: Vec<char> = content.chars().collect();
    let mut index = 0usize;
    while index < characters.len() {
        if characters[index] != '$' {
            out.push(characters[index]);
            index += 1;
            continue;
        }
        match match_placeholder(&characters, index, args, &all_args) {
            Some((replacement, next)) => {
                out.push_str(&replacement);
                index = next;
            }
            None => {
                // A `$` that starts no placeholder stays literal, which is what the original's
                // replacement leaves when no alternative matched.
                out.push('$');
                index += 1;
            }
        }
    }
    out
}

/// The replacement for the placeholder at `dollar`, and the index after it.
///
/// `None` when no alternative matches, which leaves the `$` as literal text. Matching and expanding are
/// one function because the index that ends the placeholder is the index the expansion consumed;
/// splitting them would duplicate the grammar in a length calculation.
fn match_placeholder(
    characters: &[char],
    dollar: usize,
    args: &[String],
    all_args: &str,
) -> Option<(String, usize)> {
    let after_dollar = dollar + 1;
    if characters.get(after_dollar) != Some(&'{') {
        let (target, next) = read_target(characters, after_dollar)?;
        return Some((expand_target(&target, args, all_args), next));
    }
    let inner = after_dollar + 1;
    if let Some((target, after_target)) = read_target(characters, inner)
        && characters.get(after_target) == Some(&':')
        && characters.get(after_target + 1) == Some(&'-')
    {
        let default_start = after_target + 2;
        if let Some(close) = characters[default_start..]
            .iter()
            .position(|character| *character == '}')
        {
            let default: String = characters[default_start..default_start + close]
                .iter()
                .collect();
            // The default applies to an absent value *and* to an empty one.
            let replaced = match expand_target(&target, args, all_args) {
                value if value.is_empty() => default,
                value => value,
            };
            return Some((replaced, default_start + close + 1));
        }
        return None;
    }
    if characters.get(inner) == Some(&'@') && characters.get(inner + 1) == Some(&':') {
        let (start, after_start) = read_digits(characters, inner + 2)?;
        let mut position = after_start;
        let mut length = None;
        if characters.get(position) == Some(&':')
            && let Some((value, after_length)) = read_digits(characters, position + 1)
        {
            length = Some(value);
            position = after_length;
        }
        if characters.get(position) == Some(&'}') {
            // 1-based, and 0 is treated as 1, as bash does.
            let first = start.saturating_sub(1);
            let last = match length {
                Some(length) => first.saturating_add(length),
                None => args.len(),
            };
            let joined = args
                .iter()
                .skip(first)
                .take(last.saturating_sub(first))
                .cloned()
                .collect::<Vec<String>>()
                .join(" ");
            return Some((joined, position + 1));
        }
    }
    None
}

/// A target's text and the index after it: `ARGUMENTS`, `@`, or a run of ASCII digits.
///
/// The keyword is tried before the digit run because neither can start with the other's first
/// character, so the order only matters for readability.
fn read_target(characters: &[char], from: usize) -> Option<(String, usize)> {
    for keyword in ["ARGUMENTS", "@"] {
        if starts_with_at(characters, from, keyword) {
            let next = from + keyword.chars().count();
            return Some((keyword.to_owned(), next));
        }
    }
    let (value, next) = read_digits(characters, from)?;
    Some((value.to_string(), next))
}

/// A run of ASCII digits at `from`, and the index after it.
fn read_digits(characters: &[char], from: usize) -> Option<(usize, usize)> {
    let length = characters[from.min(characters.len())..]
        .iter()
        .take_while(|character| character.is_ascii_digit())
        .count();
    if length == 0 {
        return None;
    }
    let text: String = characters[from..from + length].iter().collect();
    // The original parses with `parseInt`, which saturates rather than failing, so this does too.
    Some((text.parse().unwrap_or(usize::MAX), from + length))
}

/// Whether `keyword` appears at `from`.
fn starts_with_at(characters: &[char], from: usize, keyword: &str) -> bool {
    keyword
        .chars()
        .enumerate()
        .all(|(offset, expected)| characters.get(from + offset) == Some(&expected))
}

/// A target's value: every argument joined by one space, or the one argument.
fn expand_target(target: &str, args: &[String], all_args: &str) -> String {
    if target == "ARGUMENTS" || target == "@" {
        return all_args.to_owned();
    }
    target
        .parse::<usize>()
        .ok()
        .and_then(|index| index.checked_sub(1))
        .and_then(|index| args.get(index))
        .cloned()
        .unwrap_or_default()
}

/// `expandPromptTemplate`: the template's body with its arguments, or `text` unchanged.
///
/// The first token is the name and the rest of the message is the argument string, so a body that
/// contains newlines still expands. A `/` with nothing after it is not a command.
#[must_use]
pub fn expand_prompt_template(text: &str, templates: &[PromptTemplate]) -> String {
    let Some(rest) = text.strip_prefix('/') else {
        return text.to_owned();
    };
    let name_end = rest.find(char::is_whitespace).unwrap_or(rest.len());
    let name = &rest[..name_end];
    if name.is_empty() {
        return text.to_owned();
    }
    let Some(template) = templates.iter().find(|template| template.name == name) else {
        return text.to_owned();
    };
    // `(?:\s+([\s\S]*))?`: the arguments start after a run of whitespace, and keep every newline.
    let after_name = &rest[name_end..];
    let trimmed = after_name.trim_start_matches(char::is_whitespace);
    let arguments = if trimmed.len() == after_name.len() {
        ""
    } else {
        trimmed
    };
    let args = parse_command_args(arguments);
    substitute_args(&template.content, &args)
}

/// One template file's contents, as `loadTemplateFromFile` reads it.
fn load_template_from_file(
    file_path: &str,
    source_info: SourceInfo,
) -> (Option<PromptTemplate>, Vec<ResourceDiagnostic>) {
    let mut diagnostics = Vec::new();
    let raw = match std::fs::read_to_string(file_path) {
        Ok(text) => text,
        Err(error) => {
            diagnostics.push(warning(error.to_string(), file_path));
            return (None, diagnostics);
        }
    };
    let parsed = match parse_frontmatter(&raw) {
        Ok(parsed) => parsed,
        Err(error) => {
            diagnostics.push(warning(error.message.clone(), file_path));
            return (None, diagnostics);
        }
    };
    let name = file_stem(file_path);
    let mut description = parsed
        .frontmatter
        .as_object()
        .and_then(|object| object.get("description"))
        .and_then(|value| value.as_str())
        .unwrap_or_default()
        .to_owned();
    if description.is_empty() {
        if let Some(first_line) = parsed.body.lines().find(|line| !line.trim().is_empty()) {
            // `slice(0, 60)`, then `...` when the line was longer.
            let truncated: String = first_line.chars().take(60).collect();
            description = truncated;
            if first_line.chars().count() > 60 {
                description.push_str("...");
            }
        }
    }
    let argument_hint = parsed
        .frontmatter
        .as_object()
        .and_then(|object| object.get("argument-hint"))
        .and_then(|value| value.as_str())
        .filter(|hint| !hint.is_empty())
        .map(str::to_owned);
    (
        Some(PromptTemplate {
            name,
            description,
            argument_hint,
            content: parsed.body,
            source_info,
            file_path: file_path.to_owned(),
        }),
        diagnostics,
    )
}

/// The file's name without its `.md` suffix, which is `basename(filePath).replace(/\.md$/, "")`.
fn file_stem(file_path: &str) -> String {
    let base = Path::new(file_path)
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    base.strip_suffix(".md").unwrap_or(&base).to_owned()
}

/// One warning, in the original's shape.
fn warning(message: String, path: &str) -> ResourceDiagnostic {
    ResourceDiagnostic {
        level: DiagnosticLevel::Warning,
        message,
        path: Some(path.to_owned()),
        collision: None,
    }
}

/// Entries of one directory, as `readdirSync(dir, { withFileTypes: true })` yields them.
///
/// Sorted by name, which is `readdirSync`'s order and the order the loaded templates are listed in.
/// A symlink is resolved, because `entry.isFile()`/`entry.isDirectory()` describe the link and the
/// original re-stats it to describe the target. A broken link is skipped, which is the original's
/// `catch { continue }`.
fn directory_entries(dir: &str) -> Vec<(String, EntryKind)> {
    let Ok(entries) = sorted_dir_entries(Path::new(dir)) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for (name, file_type) in entries {
        let path = join(dir, &name);
        let kind = if file_type.is_symlink() {
            match std::fs::metadata(&path) {
                Ok(metadata) if metadata.is_file() => EntryKind::File,
                Ok(metadata) if metadata.is_dir() => EntryKind::Directory,
                _ => continue,
            }
        } else if file_type.is_file() {
            EntryKind::File
        } else if file_type.is_dir() {
            EntryKind::Directory
        } else {
            continue;
        };
        out.push((path, kind));
    }
    out
}

/// What a directory entry is, after following a symlink.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EntryKind {
    /// A regular file.
    File,
    /// A directory.
    Directory,
}

/// `loadTemplatesFromDir`: the `.md` files directly inside `dir`, plus what failed.
fn load_templates_from_dir(
    dir: &str,
    source_info: &dyn Fn(&str) -> SourceInfo,
) -> LoadPromptTemplatesResult {
    let mut result = LoadPromptTemplatesResult::default();
    if !Path::new(dir).exists() {
        return result;
    }
    for (path, kind) in directory_entries(dir) {
        if kind == EntryKind::File && path.ends_with(".md") {
            let (template, diagnostics) = load_template_from_file(&path, source_info(&path));
            if let Some(template) = template {
                result.templates.push(template);
            }
            result.diagnostics.extend(diagnostics);
        }
    }
    result
}

/// `loadPromptTemplates`: every template the defaults and the explicit paths provide.
///
/// The order is discovery's, and it is behaviour: the project's templates come after the agent's, so a
/// later `/name` lookup finds the project's copy, and the explicit paths come last.
#[must_use]
pub fn load_prompt_templates(options: &LoadPromptTemplatesOptions) -> LoadPromptTemplatesResult {
    let platform = host_path_platform();
    let resolved_cwd = resolve_path(&options.cwd, &options.cwd, &PathInputOptions::default());
    let resolved_agent_dir = resolve_path(
        &options.agent_dir,
        &options.agent_dir,
        &PathInputOptions::default(),
    );

    let mut result = LoadPromptTemplatesResult::default();
    let global_prompts_dir = join(&resolved_agent_dir, "prompts");
    let project_prompts_dir = resolve_path(
        DEFAULT_CONFIG_DIR_NAME,
        &resolved_cwd,
        &PathInputOptions::default(),
    );
    let project_prompts_dir = join(&project_prompts_dir, "prompts");

    let get_source_info = |resolved_path: &str| -> SourceInfo {
        if is_under_path(resolved_path, &global_prompts_dir, platform) {
            return create_synthetic_source_info(
                resolved_path,
                &SyntheticSourceInfoOptions {
                    source: "local".to_owned(),
                    scope: SourceScope::User,
                    origin: SourceOrigin::TopLevel,
                    base_dir: Some(global_prompts_dir.clone()),
                    changelog_path: None,
                },
            );
        }
        if is_under_path(resolved_path, &project_prompts_dir, platform) {
            return create_synthetic_source_info(
                resolved_path,
                &SyntheticSourceInfoOptions {
                    source: "local".to_owned(),
                    scope: SourceScope::Project,
                    origin: SourceOrigin::TopLevel,
                    base_dir: Some(project_prompts_dir.clone()),
                    changelog_path: None,
                },
            );
        }
        let base_dir = if Path::new(resolved_path).is_dir() {
            resolved_path.to_owned()
        } else {
            parent_dir(resolved_path)
        };
        create_synthetic_source_info(
            resolved_path,
            &SyntheticSourceInfoOptions {
                source: "local".to_owned(),
                scope: SourceScope::Temporary,
                origin: SourceOrigin::TopLevel,
                base_dir: Some(base_dir),
                changelog_path: None,
            },
        )
    };

    let add = |result: &mut LoadPromptTemplatesResult, found: LoadPromptTemplatesResult| {
        result.templates.extend(found.templates);
        result.diagnostics.extend(found.diagnostics);
    };

    if options.include_defaults {
        add(
            &mut result,
            load_templates_from_dir(&global_prompts_dir, &get_source_info),
        );
        add(
            &mut result,
            load_templates_from_dir(&project_prompts_dir, &get_source_info),
        );
    }

    for raw_path in &options.prompt_paths {
        let resolved = resolve_path(
            raw_path,
            &resolved_cwd,
            &PathInputOptions {
                trim: true,
                ..PathInputOptions::default()
            },
        );
        if !Path::new(&resolved).exists() {
            continue;
        }
        match std::fs::metadata(&resolved) {
            Ok(metadata) if metadata.is_dir() => {
                add(
                    &mut result,
                    load_templates_from_dir(&resolved, &get_source_info),
                );
            }
            Ok(metadata) if metadata.is_file() && resolved.ends_with(".md") => {
                let (template, diagnostics) =
                    load_template_from_file(&resolved, get_source_info(&resolved));
                if let Some(template) = template {
                    result.templates.push(template);
                }
                result.diagnostics.extend(diagnostics);
            }
            Ok(_) => {}
            Err(error) => {
                result
                    .diagnostics
                    .push(warning(error.to_string(), &resolved));
            }
        }
    }

    result
}

/// `join(a, b)` with the host's separator.
fn join(base: &str, name: &str) -> String {
    let joined = PathBuf::from(base).join(name);
    joined.to_string_lossy().into_owned()
}

/// The parent directory, as `dirname` answers it.
fn parent_dir(path: &str) -> String {
    Path::new(path)
        .parent()
        .map(|parent| parent.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// `isUnderPath`: `target` is `root` or inside it, compared under `platform`'s rules.
fn is_under_path(target: &str, root: &str, platform: PathPlatform) -> bool {
    let normalized_root = resolve_path(root, root, &PathInputOptions::default());
    if target == normalized_root {
        return true;
    }
    let separator = crate::utils::paths::separator(platform);
    let prefix = if normalized_root.ends_with(separator) {
        normalized_root
    } else {
        format!("{normalized_root}{separator}")
    };
    target.starts_with(&prefix)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The templates of one directory load in `readdirSync` order, not filesystem order.
    #[test]
    fn discovery_lists_templates_in_readdir_order() {
        let root = std::env::temp_dir().join(format!("dpi-prompts-order-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let agent_dir = root.join("agent");
        let prompts_dir = agent_dir.join("prompts");
        std::fs::create_dir_all(&prompts_dir).expect("the tree is creatable");
        // Created in reverse order: a filesystem that returns creation order would list `zeta` first.
        for name in ["zeta", "mid", "alpha"] {
            std::fs::write(prompts_dir.join(format!("{name}.md")), "Body.\n")
                .expect("the template is writable");
        }

        let loaded = load_prompt_templates(&LoadPromptTemplatesOptions {
            cwd: root.to_string_lossy().into_owned(),
            agent_dir: agent_dir.to_string_lossy().into_owned(),
            prompt_paths: Vec::new(),
            include_defaults: true,
        });
        let names: Vec<&str> = loaded
            .templates
            .iter()
            .map(|template| template.name.as_str())
            .collect();
        assert_eq!(names, ["alpha", "mid", "zeta"]);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn quotes_open_only_at_the_start_of_an_argument() {
        assert_eq!(parse_command_args("it's fine"), vec!["it's", "fine"]);
        assert_eq!(
            parse_command_args("one \"two three\" four"),
            vec!["one", "two three", "four"]
        );
    }

    #[test]
    fn an_escaped_quote_inside_a_quote_is_text() {
        assert_eq!(
            parse_command_args("one \"say \\\"hi\\\"\""),
            vec!["one", "say \"hi\""]
        );
    }

    #[test]
    fn an_unclosed_quote_is_reread_as_text() {
        assert_eq!(
            parse_command_args("one \"unclosed"),
            vec!["one", "\"unclosed"]
        );
    }

    #[test]
    fn a_quoted_empty_string_is_an_argument() {
        assert_eq!(parse_command_args("\"\""), vec![""]);
        assert_eq!(parse_command_args("  "), Vec::<String>::new());
    }

    #[test]
    fn the_slice_forms_follow_bash() {
        let args: Vec<String> = ["a", "b", "c"]
            .iter()
            .map(|value| (*value).to_owned())
            .collect();
        assert_eq!(substitute_args("${@:2}", &args), "b c");
        assert_eq!(substitute_args("${@:0}", &args), "a b c");
        assert_eq!(substitute_args("${@:1:2}", &args), "a b");
        assert_eq!(substitute_args("${@:9}", &args), "");
    }

    #[test]
    fn a_default_applies_to_an_absent_or_empty_value() {
        let args = vec!["".to_owned()];
        assert_eq!(substitute_args("${1:-x}", &args), "x");
        assert_eq!(substitute_args("${2:-x}", &args), "x");
        assert_eq!(substitute_args("${@:-x}", &[]), "x");
    }

    #[test]
    fn substitution_is_not_recursive() {
        let args = vec!["$2".to_owned(), "b".to_owned()];
        assert_eq!(substitute_args("$1", &args), "$2");
    }
}

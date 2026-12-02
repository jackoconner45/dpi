// `core/skills.ts`: discovering skills, validating them, and reporting name collisions.
//
// A skill is a markdown file: either a `SKILL.md` whose directory name (or `name` in its
// frontmatter) is the skill, or a `.md` file directly inside a scanned directory that carries a
// description. Discovery has four rules, and each is a decision the original made for a reason:
//
//   * **A directory holding `SKILL.md` is a skill root and is not recursed further.** That is what
//     makes a skill's supporting files stay out of the skill list.
//   * **A name that is not a valid skill name still loads.** An invalid name is a warning; a missing
//     description is not, because a skill with no description is invisible to the model and so is not
//     a skill at all.
//   * **Two directories may claim one name.** The first loaded wins and the loser is reported as a
//     `collision` diagnostic naming both paths, because a silent overwrite would make the reason a
//     `/skill:name` resolves where it does unknowable.
//   * **The same file reached twice is loaded once, silently.** Deduplication is by real path, so a
//     symlinked skill directory is not a collision with itself.
//
// ## `.gitignore` support
//
// The original honours `.gitignore`, `.ignore` and `.fdignore` through the npm `ignore` package, with
// the patterns re-anchored to the scanned directory. The workspace has no gitignore matcher and the
// package is 1,400 lines, so [`IgnoreMatcher`] implements the subset these files actually use: the
// comment and blank-line rules, `!` negation, a trailing space run trimmed unless escaped, `\`
// escapes, a leading `/` for an anchored pattern, a trailing `/` for directories only, `*`, `?`,
// `[...]` classes, and `**` as a whole segment. Two things it does not reproduce are stated where they
// matter: the extended bracket forms (`[[:alpha:]]`, `[a-]`) and `ignore`'s rule-count-dependent
// basename shortcut, which only changes *which* rule index matches, never whether a path is ignored.
//
// A quirk is reproduced deliberately: `prefixIgnorePattern` unescapes a leading `\!` and then hands
// the result to the matcher, so a `\!`-escaped pattern becomes a negation. That is what the original
// does, and a port that "fixed" it would ignore a different set of files than the original.

use std::path::Path;

use crate::core::source_info::{
    SourceInfo, SourceOrigin, SourceScope, SyntheticSourceInfoOptions,
    create_synthetic_source_info, get_resource_path_key,
};
use crate::core::system_prompt::{PromptSkill, format_skills_for_prompt};
use crate::diagnostics::{DiagnosticLevel, ResourceCollision, ResourceDiagnostic, ResourceType};
use crate::utils::frontmatter::parse_frontmatter;
use crate::utils::paths::{
    PathInputOptions, PathPlatform, host_path_platform, is_path_within, resolve_path,
    sorted_dir_entries,
};

/// Max name length per spec.
const MAX_NAME_LENGTH: usize = 64;

/// Max description length per spec.
const MAX_DESCRIPTION_LENGTH: usize = 1024;

/// The files a directory's ignore rules are read from, in this order.
const IGNORE_FILE_NAMES: [&str; 3] = [".gitignore", ".ignore", ".fdignore"];

/// One loaded skill, `Skill`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Skill {
    /// The name `/skill:name` uses.
    pub name: String,
    /// The one-line description the prompt lists.
    pub description: String,
    /// The skill file's absolute path.
    pub file_path: String,
    /// The directory relative references resolve against: the file's own directory.
    pub base_dir: String,
    /// Where it came from.
    pub source_info: SourceInfo,
    /// Excluded from the prompt; reachable only as `/skill:name`.
    pub disable_model_invocation: bool,
}

/// What [`load_skills_from_dir`] is told, `LoadSkillsFromDirOptions`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoadSkillsFromDirOptions {
    /// The directory to scan.
    pub dir: String,
    /// The source identifier: `user`, `project`, `path`, or a package name.
    pub source: String,
}

/// What a loader answers, `LoadSkillsResult`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LoadSkillsResult {
    /// The skills, in discovery order.
    pub skills: Vec<Skill>,
    /// What discovery reported, before collisions are counted.
    pub diagnostics: Vec<ResourceDiagnostic>,
}

/// What [`load_skills`] is told, `LoadSkillsOptions`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoadSkillsOptions {
    /// Working directory for project-local skills.
    pub cwd: String,
    /// Agent config directory for global skills.
    pub agent_dir: String,
    /// Explicit skill paths: files or directories.
    pub skill_paths: Vec<String>,
    /// Whether the two default directories are scanned.
    pub include_defaults: bool,
}

/// The tool a caller tells the prompt it can load a skill file with, `fileReadTool`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SkillReader {
    /// The `read` tool.
    Read,
    /// `bash`.
    Bash,
    /// No tool of its own: a reader reachable only through another tool.
    Indirect,
}

impl SkillReader {
    /// The spelling [`format_skills_for_prompt`] switches on.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            SkillReader::Read => "read",
            SkillReader::Bash => "bash",
            SkillReader::Indirect => "indirect",
        }
    }
}

/// A skill as the prompt needs it: the loader's [`Skill`] restricted to what the formatter reads.
///
/// The formatter lives in [`crate::core::system_prompt`] because the prompt builder is its other
/// caller; this conversion is the join, and it is here so a caller never restates the mapping.
#[must_use]
pub fn prompt_skills(skills: &[Skill]) -> Vec<PromptSkill> {
    skills
        .iter()
        .map(|skill| PromptSkill {
            name: skill.name.clone(),
            description: skill.description.clone(),
            file_path: skill.file_path.clone(),
            disable_model_invocation: skill.disable_model_invocation,
        })
        .collect()
}

/// `formatSkillsForPrompt`: the `<available_skills>` block, or the empty string.
///
/// Delegates to the prompt builder's formatter, which is the one implementation of the XML shape; the
/// only work here is the conversion from a loaded skill to a prompt skill.
#[must_use]
pub fn format_skills_for_prompt_from(skills: &[Skill], reader: SkillReader) -> String {
    format_skills_for_prompt(&prompt_skills(skills), reader.as_str())
}

/// `loadSkillsFromDir`: the skills in `dir`, with `source` recorded on each.
#[must_use]
pub fn load_skills_from_dir(options: &LoadSkillsFromDirOptions) -> LoadSkillsResult {
    load_skills_from_dir_internal(&options.dir, &options.source, true, None, None)
}

/// The recursion, with the matcher and root carried through so a nested `.gitignore` applies to its
/// own subtree.
fn load_skills_from_dir_internal(
    dir: &str,
    source: &str,
    include_root_files: bool,
    ignore: Option<&IgnoreMatcher>,
    root: Option<&str>,
) -> LoadSkillsResult {
    let mut result = LoadSkillsResult::default();
    if !Path::new(dir).exists() {
        return result;
    }
    let root = root.unwrap_or(dir);
    let matcher = match ignore {
        Some(matcher) => matcher.clone(),
        None => IgnoreMatcher::new(),
    };
    let mut matcher = matcher;
    add_ignore_rules(&mut matcher, dir, root);

    let Ok(entries) = sorted_dir_entries(Path::new(dir)) else {
        return result;
    };
    // `readdirSync` order is byte-sorted names, not the filesystem's: the order is what the
    // `<available_skills>` block lists, so a shuffled list would change the system prompt.

    // A directory holding `SKILL.md` is a skill root: load it and stop, so the skill's own
    // subdirectories are not scanned for more.
    for (name, kind) in &entries {
        if name != "SKILL.md" {
            continue;
        }
        let full_path = join(dir, name);
        let is_file = entry_is_file(&full_path, kind);
        let relative = to_posix_path(&relative_from(root, &full_path));
        if !is_file || matcher.ignores(&relative) {
            continue;
        }
        let (skill, diagnostics) = load_skill_from_file(&full_path, source);
        if let Some(skill) = skill {
            result.skills.push(skill);
        }
        result.diagnostics.extend(diagnostics);
        // The original returns from the whole function here, whatever the load's verdict was: a
        // `SKILL.md` that failed to load still marks the directory as a skill root.
        return result;
    }

    for (name, kind) in &entries {
        if name.starts_with('.') || name == "node_modules" {
            continue;
        }
        let full_path = join(dir, name);
        let (is_directory, is_file) = entry_kinds(&full_path, kind);
        if !is_directory && !is_file {
            // A broken symlink, which the original skips.
            continue;
        }
        let relative = to_posix_path(&relative_from(root, &full_path));
        let ignore_path = if is_directory {
            format!("{relative}/")
        } else {
            relative
        };
        if matcher.ignores(&ignore_path) {
            continue;
        }
        if is_directory {
            let sub = load_skills_from_dir_internal(
                &full_path,
                source,
                false,
                Some(&matcher),
                Some(root),
            );
            result.skills.extend(sub.skills);
            result.diagnostics.extend(sub.diagnostics);
            continue;
        }
        if !include_root_files || !name.ends_with(".md") {
            continue;
        }
        let (skill, diagnostics) = load_skill_from_file(&full_path, source);
        if let Some(skill) = skill {
            result.skills.push(skill);
        }
        result.diagnostics.extend(diagnostics);
    }

    result
}

/// One skill file's record, `loadSkillFromFile`.
fn load_skill_from_file(file_path: &str, source: &str) -> (Option<Skill>, Vec<ResourceDiagnostic>) {
    let mut diagnostics = Vec::new();
    let is_declared_skill = file_name(file_path) == "SKILL.md";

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
            // A malformed block in a `.md` that is not a `SKILL.md` is silent: such a file is only a
            // candidate when it has a description, and there is none to be had.
            if is_declared_skill {
                diagnostics.push(warning(error.message, file_path));
            }
            return (None, diagnostics);
        }
    };
    let frontmatter = parsed.frontmatter.as_object();

    let description = frontmatter
        .and_then(|object| object.get("description"))
        .and_then(|value| value.as_str());
    let has_description = description.is_some_and(|text| !text.trim().is_empty());
    if !is_declared_skill && !has_description {
        return (None, diagnostics);
    }

    let skill_dir = parent_dir(file_path);
    let parent_dir_name = file_name(&skill_dir);

    for error in validate_description(description) {
        diagnostics.push(warning(error, file_path));
    }

    // The frontmatter's name, or the parent directory's. An empty string in the frontmatter falls
    // back to the directory, because the original tests the value with `||`.
    let frontmatter_name = frontmatter
        .and_then(|object| object.get("name"))
        .and_then(|value| value.as_str())
        .filter(|name| !name.is_empty());
    let name = frontmatter_name.unwrap_or(&parent_dir_name).to_owned();

    for error in validate_name(&name) {
        diagnostics.push(warning(error, file_path));
    }

    // A skill without a description is dropped, but its name warnings above are kept.
    let Some(description) = description.filter(|_| has_description) else {
        return (None, diagnostics);
    };

    let skill = Skill {
        name,
        description: description.to_owned(),
        file_path: file_path.to_owned(),
        base_dir: skill_dir.clone(),
        source_info: create_skill_source_info(file_path, &skill_dir, source),
        // Only the literal `true`: `"true"` as a string is not the flag, which the fixture records.
        disable_model_invocation: frontmatter
            .and_then(|object| object.get("disable-model-invocation"))
            .and_then(|value| value.as_bool())
            == Some(true),
    };
    (Some(skill), diagnostics)
}

/// `createSkillSourceInfo`: the scope a source identifier implies.
fn create_skill_source_info(file_path: &str, base_dir: &str, source: &str) -> SourceInfo {
    let (scope, named) = match source {
        "user" => (SourceScope::User, true),
        "project" => (SourceScope::Project, true),
        "path" => (SourceScope::Temporary, true),
        _ => (SourceScope::Temporary, false),
    };
    let options = if named {
        SyntheticSourceInfoOptions {
            source: "local".to_owned(),
            scope,
            origin: SourceOrigin::TopLevel,
            base_dir: Some(base_dir.to_owned()),
            changelog_path: None,
        }
    } else {
        // A package's own identifier is used as the source, and the scope stays the default.
        SyntheticSourceInfoOptions {
            source: source.to_owned(),
            ..SyntheticSourceInfoOptions::new(source)
        }
    };
    create_synthetic_source_info(file_path, &options)
}

/// `validateName`: the spec violations, in the original's order.
///
/// All four are reported rather than the first, because a name can break several rules at once and a
/// user fixing them one round-trip at a time is a worse experience than seeing the list.
#[must_use]
fn validate_name(name: &str) -> Vec<String> {
    let mut errors = Vec::new();
    let length = name.chars().count();
    if length > MAX_NAME_LENGTH {
        errors.push(format!(
            "name exceeds {MAX_NAME_LENGTH} characters ({length})"
        ));
    }
    // `^[a-z0-9-]+$`.
    if name.is_empty()
        || !name.chars().all(|character| {
            character.is_ascii_lowercase() || character.is_ascii_digit() || character == '-'
        })
    {
        errors.push(
            "name contains invalid characters (must be lowercase a-z, 0-9, hyphens only)"
                .to_owned(),
        );
    }
    if name.starts_with('-') || name.ends_with('-') {
        errors.push("name must not start or end with a hyphen".to_owned());
    }
    if name.contains("--") {
        errors.push("name must not contain consecutive hyphens".to_owned());
    }
    errors
}

/// `validateDescription`: required, and bounded.
#[must_use]
fn validate_description(description: Option<&str>) -> Vec<String> {
    match description {
        Some(text) if !text.trim().is_empty() => {
            let length = text.chars().count();
            if length > MAX_DESCRIPTION_LENGTH {
                vec![format!(
                    "description exceeds {MAX_DESCRIPTION_LENGTH} characters ({length})"
                )]
            } else {
                Vec::new()
            }
        }
        _ => vec!["description is required".to_owned()],
    }
}

/// `loadSkills`: the defaults, then the explicit paths, with collisions across them reported.
///
/// Collisions are collected separately and appended after every other diagnostic, which is the
/// original's two-list split: a warning about a file and a warning about a name are read in different
/// places by a caller.
#[must_use]
pub fn load_skills(options: &LoadSkillsOptions) -> LoadSkillsResult {
    let platform = host_path_platform();
    let resolved_cwd = resolve_path(&options.cwd, &options.cwd, &PathInputOptions::default());
    let resolved_agent_dir = resolve_path(
        &options.agent_dir,
        &options.agent_dir,
        &PathInputOptions::default(),
    );

    let mut skills: Vec<Skill> = Vec::new();
    let mut real_paths: Vec<String> = Vec::new();
    let mut all_diagnostics: Vec<ResourceDiagnostic> = Vec::new();
    let mut collision_diagnostics: Vec<ResourceDiagnostic> = Vec::new();

    let user_skills_dir = join(&resolved_agent_dir, "skills");
    let project_skills_dir = join(
        &resolve_path(
            crate::config::DEFAULT_CONFIG_DIR_NAME,
            &resolved_cwd,
            &PathInputOptions::default(),
        ),
        "skills",
    );

    let add = |result: LoadSkillsResult,
               skills: &mut Vec<Skill>,
               real_paths: &mut Vec<String>,
               all_diagnostics: &mut Vec<ResourceDiagnostic>,
               collision_diagnostics: &mut Vec<ResourceDiagnostic>| {
        all_diagnostics.extend(result.diagnostics);
        for skill in result.skills {
            let real_path = get_resource_path_key(&skill.file_path, platform);
            // The same file reached twice is loaded once and is not a collision.
            if real_paths.contains(&real_path) {
                continue;
            }
            match skills.iter().find(|existing| existing.name == skill.name) {
                Some(existing) => collision_diagnostics.push(ResourceDiagnostic {
                    level: DiagnosticLevel::Collision,
                    message: format!("name \"{}\" collision", skill.name),
                    path: Some(skill.file_path.clone()),
                    collision: Some(ResourceCollision {
                        resource_type: ResourceType::Skill,
                        name: skill.name.clone(),
                        winner_path: existing.file_path.clone(),
                        loser_path: skill.file_path.clone(),
                        winner_source: Some(existing.source_info.source.clone()),
                        loser_source: Some(skill.source_info.source.clone()),
                    }),
                }),
                None => {
                    skills.push(skill);
                    real_paths.push(real_path);
                }
            }
        }
    };

    if options.include_defaults {
        let user = load_skills_from_dir_internal(&user_skills_dir, "user", true, None, None);
        add(
            user,
            &mut skills,
            &mut real_paths,
            &mut all_diagnostics,
            &mut collision_diagnostics,
        );
        let project =
            load_skills_from_dir_internal(&project_skills_dir, "project", true, None, None);
        add(
            project,
            &mut skills,
            &mut real_paths,
            &mut all_diagnostics,
            &mut collision_diagnostics,
        );
    }

    // An explicit path that happens to be a default directory keeps its default scope only when the
    // defaults were scanned; otherwise it is just a path, because nothing has claimed it as one.
    let source_for = |resolved: &str| -> &'static str {
        if !options.include_defaults {
            if is_path_within(&user_skills_dir, resolved, platform) {
                return "user";
            }
            if is_path_within(&project_skills_dir, resolved, platform) {
                return "project";
            }
        }
        "path"
    };

    for raw_path in &options.skill_paths {
        let resolved = resolve_path(
            raw_path,
            &resolved_cwd,
            &PathInputOptions {
                trim: true,
                ..PathInputOptions::default()
            },
        );
        if !Path::new(&resolved).exists() {
            all_diagnostics.push(warning("skill path does not exist".to_owned(), &resolved));
            continue;
        }
        let source = source_for(&resolved);
        match std::fs::metadata(&resolved) {
            Ok(metadata) if metadata.is_dir() => {
                let found = load_skills_from_dir_internal(&resolved, source, true, None, None);
                add(
                    found,
                    &mut skills,
                    &mut real_paths,
                    &mut all_diagnostics,
                    &mut collision_diagnostics,
                );
            }
            Ok(metadata) if metadata.is_file() && resolved.ends_with(".md") => {
                let (skill, diagnostics) = load_skill_from_file(&resolved, source);
                match skill {
                    Some(skill) => {
                        add(
                            LoadSkillsResult {
                                skills: vec![skill],
                                diagnostics,
                            },
                            &mut skills,
                            &mut real_paths,
                            &mut all_diagnostics,
                            &mut collision_diagnostics,
                        );
                    }
                    None => all_diagnostics.extend(diagnostics),
                }
            }
            Ok(_) => all_diagnostics.push(warning(
                "skill path is not a markdown file".to_owned(),
                &resolved,
            )),
            Err(error) => all_diagnostics.push(warning(error.to_string(), &resolved)),
        }
    }

    let mut diagnostics = all_diagnostics;
    diagnostics.extend(collision_diagnostics);
    LoadSkillsResult {
        skills,
        diagnostics,
    }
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

/// `toPosixPath`: `/`-separated, whatever the host's separator is.
fn to_posix_path(path: &str) -> String {
    path.split(std::path::MAIN_SEPARATOR)
        .collect::<Vec<_>>()
        .join("/")
}

/// `basename`.
fn file_name(path: &str) -> String {
    Path::new(path)
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// `dirname`.
fn parent_dir(path: &str) -> String {
    Path::new(path)
        .parent()
        .map(|parent| parent.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// `join(dir, name)` with the host's separator.
fn join(dir: &str, name: &str) -> String {
    Path::new(dir).join(name).to_string_lossy().into_owned()
}

/// `relative(root, path)`, with `..` segments when the path is not under the root.
fn relative_from(root: &str, path: &str) -> String {
    let root = Path::new(root);
    let path = Path::new(path);
    let root_components: Vec<_> = root.components().collect();
    let path_components: Vec<_> = path.components().collect();
    if !root.is_absolute() || !path.is_absolute() {
        return path.to_string_lossy().into_owned();
    }
    let shared = root_components
        .iter()
        .zip(path_components.iter())
        .take_while(|(left, right)| left == right)
        .count();
    let mut out = String::new();
    for _ in shared..root_components.len() {
        out.push_str("../");
    }
    let tail: Vec<String> = path_components[shared..]
        .iter()
        .map(|component| component.as_os_str().to_string_lossy().into_owned())
        .collect();
    out.push_str(&tail.join("/"));
    out
}

/// Whether an entry is a regular file, following a symlink as `statSync` does.
fn entry_is_file(full_path: &str, kind: &std::fs::FileType) -> bool {
    if kind.is_symlink() {
        return std::fs::metadata(full_path).is_ok_and(|metadata| metadata.is_file());
    }
    kind.is_file()
}

/// Whether an entry is a directory and/or a file, following a symlink.
///
/// Both false for a broken symlink, which the original's `catch { continue }` skips.
fn entry_kinds(full_path: &str, kind: &std::fs::FileType) -> (bool, bool) {
    if kind.is_symlink() {
        return match std::fs::metadata(full_path) {
            Ok(metadata) => (metadata.is_dir(), metadata.is_file()),
            Err(_) => (false, false),
        };
    }
    (kind.is_dir(), kind.is_file())
}

/// `prefixIgnorePattern`: one `.gitignore` line, re-anchored to `prefix`.
///
/// `None` for a blank line, a comment, and a line with no content left after the prefix step. A
/// leading `/` is dropped because the prefix already anchors the pattern at the scanned directory.
///
/// The `\!` case is the quirk the module note describes: the backslash is removed and the result is
/// handed on as-is, so it arrives as a negation.
#[must_use]
pub fn prefix_ignore_pattern(line: &str, prefix: &str) -> Option<String> {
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
    } else if let Some(rest) = pattern.strip_prefix('\\') {
        // Only the backslash goes: the `!` that follows is then read as a negation by the matcher.
        pattern = rest;
    }
    if let Some(rest) = pattern.strip_prefix('/') {
        pattern = rest;
    }
    let prefixed = if prefix.is_empty() {
        pattern.to_owned()
    } else {
        format!("{prefix}{pattern}")
    };
    Some(if negated {
        format!("!{prefixed}")
    } else {
        prefixed
    })
}

/// `addIgnoreRules`: the three ignore files in `dir`, re-anchored to `dir`'s position under `root`.
fn add_ignore_rules(matcher: &mut IgnoreMatcher, dir: &str, root: &str) {
    let relative_dir = relative_from(root, dir);
    let prefix = if relative_dir.is_empty() {
        String::new()
    } else {
        format!("{}/", to_posix_path(&relative_dir))
    };
    for file_name in IGNORE_FILE_NAMES {
        let ignore_path = join(dir, file_name);
        if !Path::new(&ignore_path).exists() {
            continue;
        }
        let Ok(content) = std::fs::read_to_string(&ignore_path) else {
            continue;
        };
        // `split(/\r?\n/)`: a CRLF file yields the same lines as an LF one.
        let patterns: Vec<String> = content
            .split('\n')
            .map(|line| line.strip_suffix('\r').unwrap_or(line))
            .filter_map(|line| prefix_ignore_pattern(line, &prefix))
            .collect();
        if !patterns.is_empty() {
            matcher.add(&patterns);
        }
    }
}

/// The `.gitignore` subset the skill scanner uses.
///
/// `ignore`'s own model, in the parts that decide an answer: rules are added in order, the last one
/// that matches decides, and a path is ignored when it or any of its ancestor directories is. Case is
/// folded, because the package defaults to `ignorecase: true`.
#[derive(Clone, Debug, Default)]
pub struct IgnoreMatcher {
    /// The rules, in the order they were added.
    rules: Vec<IgnoreRule>,
}

/// One compiled rule, `IgnoreRule`.
#[derive(Clone, Debug)]
struct IgnoreRule {
    /// `!`: a match re-includes rather than excludes.
    negated: bool,
    /// A trailing `/`: the rule only matches a directory.
    dir_only: bool,
    /// Whether the pattern has a `/` in it, which anchors it at the scanned directory.
    anchored: bool,
    /// The pattern's segments.
    segments: Vec<IgnoreSegment>,
}

/// One segment of a compiled ignore pattern.
#[derive(Clone, Debug, PartialEq, Eq)]
enum IgnoreSegment {
    /// `**`: any number of whole segments.
    AnySegments,
    /// Tokens that must match one segment in full.
    Tokens(Vec<IgnoreToken>),
}

/// One token inside a segment.
#[derive(Clone, Debug, PartialEq, Eq)]
enum IgnoreToken {
    /// A literal character.
    Literal(char),
    /// `?`: one character other than `/`.
    Any,
    /// `*`: any run of characters other than `/`.
    Star,
    /// `[...]`, `[!...]` or `[^...]`.
    Class {
        /// The members.
        members: Vec<IgnoreClassMember>,
        /// Whether the class is negated.
        negated: bool,
    },
}

/// One member of a bracket expression.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum IgnoreClassMember {
    /// One character.
    Char(char),
    /// An inclusive range.
    Range(char, char),
}

impl IgnoreMatcher {
    /// An empty matcher, which ignores nothing.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// `ig.add(patterns)`.
    pub fn add(&mut self, patterns: &[String]) {
        for pattern in patterns {
            if let Some(rule) = compile_ignore_rule(pattern) {
                self.rules.push(rule);
            }
        }
    }

    /// `ig.ignores(path)`: a `/`-separated path relative to the scanned directory.
    ///
    /// A trailing `/` means the path is a directory, which is how the loader distinguishes a directory
    /// it may recurse into from a file it may read.
    #[must_use]
    pub fn ignores(&self, path: &str) -> bool {
        let is_dir = path.ends_with('/');
        let trimmed = path.trim_end_matches('/');
        if trimmed.is_empty() {
            return false;
        }
        // A file cannot be re-included when a parent directory is excluded, so the ancestors decide
        // first and a match there is final.
        let segments: Vec<&str> = trimmed.split('/').collect();
        for depth in 1..segments.len() {
            let ancestor = segments[..depth].join("/");
            if self.decide(&ancestor, true) == Some(true) {
                return true;
            }
        }
        self.decide(trimmed, is_dir) == Some(true)
    }

    /// The last rule that matches, as `Some(ignored)`, or `None` when no rule matched.
    fn decide(&self, path: &str, is_dir: bool) -> Option<bool> {
        let folded = path.to_lowercase();
        let basename = folded.rsplit('/').next().unwrap_or(&folded).to_owned();
        let mut verdict = None;
        for rule in &self.rules {
            if rule.dir_only && !is_dir {
                continue;
            }
            let candidate = if rule.anchored { &folded } else { &basename };
            if match_ignore_segments(&rule.segments, &candidate.split('/').collect::<Vec<_>>()) {
                verdict = Some(!rule.negated);
            }
        }
        verdict
    }
}

/// Compiles one pattern, or `None` when the line is not a pattern at all.
///
/// The rejections are `checkPattern`'s: a blank or space-only line, a comment, and a line ending in an
/// odd number of backslashes (which has no valid reading).
fn compile_ignore_rule(pattern: &str) -> Option<IgnoreRule> {
    if pattern.is_empty() || pattern.chars().all(|character| character == ' ') {
        return None;
    }
    if pattern.starts_with('#') && !pattern.starts_with("\\#") {
        return None;
    }
    if has_trailing_odd_backslash(pattern) {
        return None;
    }
    let mut body = pattern;
    let mut negated = false;
    if let Some(rest) = body.strip_prefix('!') {
        negated = true;
        body = rest;
    }
    // `\!` and `\#` are the two literals a pattern may start with; only the backslash goes.
    if let Some(rest) = body.strip_prefix('\\') {
        if rest.starts_with('!') || rest.starts_with('#') {
            body = rest;
        }
    }
    // Trailing spaces are trimmed unless the last one is escaped, which git does with a `case ' '`.
    body = trim_trailing_spaces(body);
    if body.is_empty() {
        return None;
    }
    let mut dir_only = false;
    if let Some(rest) = body.strip_suffix('/') {
        dir_only = true;
        body = rest;
    }
    if body.is_empty() {
        return None;
    }
    // A leading `/` anchors the pattern at the scanned directory and is not part of it.
    let mut anchored = body.starts_with('/');
    body = body.strip_prefix('/').unwrap_or(body);
    anchored = anchored || body.contains('/');
    Some(IgnoreRule {
        negated,
        dir_only,
        anchored,
        segments: compile_ignore_segments(body),
    })
}

/// Whether a pattern ends in an odd number of backslashes, which git rejects.
fn has_trailing_odd_backslash(pattern: &str) -> bool {
    let trailing = pattern
        .chars()
        .rev()
        .take_while(|character| *character == '\\')
        .count();
    pattern.chars().rev().nth(trailing).is_some() && trailing % 2 == 1
}

/// Trims a trailing run of spaces, keeping the last one when it is escaped.
fn trim_trailing_spaces(body: &str) -> &str {
    let trimmed = body.trim_end_matches(' ');
    if trimmed.len() == body.len() {
        return body;
    }
    // An escaped space at the end is kept, minus its backslash; anything before it is trimmed.
    if let Some(without_escape) = trimmed.strip_suffix('\\') {
        return &body[..without_escape.len() + 1];
    }
    trimmed
}

/// Compiles a pattern body into segments, treating a whole `**` as [`IgnoreSegment::AnySegments`].
fn compile_ignore_segments(body: &str) -> Vec<IgnoreSegment> {
    let characters: Vec<char> = body.chars().collect();
    let mut segments = Vec::new();
    let mut current: Vec<IgnoreToken> = Vec::new();
    let mut index = 0;
    while index < characters.len() {
        match characters[index] {
            '/' => {
                segments.push(IgnoreSegment::Tokens(std::mem::take(&mut current)));
                index += 1;
            }
            '*' if characters.get(index + 1) == Some(&'*') => {
                // `**` is a whole-segment wildcard only when it stands alone; inside a segment it is
                // two stars, which the package treats as one.
                let at_start = current.is_empty();
                let at_end = characters.get(index + 2).is_none_or(|next| *next == '/');
                if at_start && at_end {
                    segments.push(IgnoreSegment::AnySegments);
                    index += 2;
                    if characters.get(index) == Some(&'/') {
                        index += 1;
                    }
                } else {
                    current.push(IgnoreToken::Star);
                    index += 2;
                }
            }
            '*' => {
                current.push(IgnoreToken::Star);
                index += 1;
            }
            '?' => {
                current.push(IgnoreToken::Any);
                index += 1;
            }
            '[' => match compile_ignore_class(&characters, index) {
                Some((class, next)) => {
                    current.push(class);
                    index = next;
                }
                // An unclosed `[` is a literal one, as git treats it.
                None => {
                    current.push(IgnoreToken::Literal('['));
                    index += 1;
                }
            },
            '\\' => match characters.get(index + 1) {
                Some(escaped) => {
                    current.push(IgnoreToken::Literal(*escaped));
                    index += 2;
                }
                None => {
                    current.push(IgnoreToken::Literal('\\'));
                    index += 1;
                }
            },
            other => {
                current.push(IgnoreToken::Literal(other));
                index += 1;
            }
        }
    }
    // A pattern ending in `**` has no trailing segment; the empty one a literal push would add is what
    // made `a/**` fail on `a/b`.
    if !current.is_empty() || segments.is_empty() {
        segments.push(IgnoreSegment::Tokens(current));
    }
    segments
}

/// A bracket expression at `start`, and the index after its `]`.
fn compile_ignore_class(characters: &[char], start: usize) -> Option<(IgnoreToken, usize)> {
    let mut index = start + 1;
    let mut negated = false;
    if matches!(characters.get(index), Some('!') | Some('^')) {
        negated = true;
        index += 1;
    }
    let mut members = Vec::new();
    // A `]` in the first position is a member, not the terminator.
    let mut first = true;
    while index < characters.len() {
        let character = characters[index];
        if character == ']' && !first {
            return Some((IgnoreToken::Class { members, negated }, index + 1));
        }
        first = false;
        if character == '\\' {
            let escaped = *characters.get(index + 1)?;
            members.push(IgnoreClassMember::Char(escaped));
            index += 2;
            continue;
        }
        if characters.get(index + 1) == Some(&'-')
            && characters.get(index + 2).is_some_and(|next| *next != ']')
        {
            let end = characters[index + 2];
            members.push(IgnoreClassMember::Range(character, end));
            index += 3;
            continue;
        }
        members.push(IgnoreClassMember::Char(character));
        index += 1;
    }
    None
}

/// Whether `segments` matches `candidate` in full.
///
/// `**` at the end requires at least one segment, because the package compiles a trailing `/**` to
/// `/.+`: `a/**` matches `a/b` but not `a` or `a/`.
fn match_ignore_segments(segments: &[IgnoreSegment], candidate: &[&str]) -> bool {
    match segments.split_first() {
        None => candidate.is_empty(),
        Some((IgnoreSegment::AnySegments, rest)) => {
            if rest.is_empty() {
                // A trailing `**` needs at least one segment left.
                return !candidate.is_empty();
            }
            // Zero or more segments, tried shortest first so a later literal decides the split.
            for taken in 0..=candidate.len() {
                if match_ignore_segments(rest, &candidate[taken..]) {
                    return true;
                }
            }
            false
        }
        Some((IgnoreSegment::Tokens(tokens), rest)) => match candidate.split_first() {
            Some((segment, tail)) => {
                match_ignore_tokens(tokens, &segment.chars().collect::<Vec<_>>())
                    && match_ignore_segments(rest, tail)
            }
            None => false,
        },
    }
}

/// Whether `tokens` consume `text` in full, with backtracking for `*`.
fn match_ignore_tokens(tokens: &[IgnoreToken], text: &[char]) -> bool {
    let Some(token) = tokens.first() else {
        return text.is_empty();
    };
    match token {
        IgnoreToken::Literal(expected) => match text.split_first() {
            Some((actual, rest)) => actual == expected && match_ignore_tokens(&tokens[1..], rest),
            None => false,
        },
        IgnoreToken::Any => match text.split_first() {
            Some((actual, rest)) => *actual != '/' && match_ignore_tokens(&tokens[1..], rest),
            None => false,
        },
        IgnoreToken::Star => {
            for taken in 0..=text.len() {
                if text[..taken].contains(&'/') {
                    return false;
                }
                if match_ignore_tokens(&tokens[1..], &text[taken..]) {
                    return true;
                }
            }
            false
        }
        IgnoreToken::Class { members, negated } => match text.split_first() {
            Some((actual, rest)) => {
                let inside = members.iter().any(|member| match member {
                    IgnoreClassMember::Char(expected) => expected == actual,
                    IgnoreClassMember::Range(start, end) => start <= actual && actual <= end,
                });
                if inside == *negated {
                    return false;
                }
                match_ignore_tokens(&tokens[1..], rest)
            }
            None => false,
        },
    }
}

/// `PathPlatform` is part of the loader's signature through `host_path_platform`, which every path
/// comparison goes through; naming the type here keeps the import honest for a reader.
const _: fn() -> PathPlatform = host_path_platform;

#[cfg(test)]
mod tests {
    use super::*;

    /// A directory of skills lists in `readdirSync` order, not filesystem order.
    #[test]
    fn discovery_lists_skills_in_readdir_order() {
        let root = std::env::temp_dir().join(format!("dpi-skills-order-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("the tree is creatable");
        // Created in reverse order: a filesystem that returns creation order would list `zeta` first.
        for name in ["zeta-skill", "mid-skill", "alpha-skill"] {
            let dir = root.join(name);
            std::fs::create_dir_all(&dir).expect("the skill directory is creatable");
            std::fs::write(
                dir.join("SKILL.md"),
                format!("---\nname: {name}\ndescription: {name} description\n---\nBody.\n"),
            )
            .expect("the skill file is writable");
        }

        let loaded = load_skills_from_dir(&LoadSkillsFromDirOptions {
            dir: root.to_string_lossy().into_owned(),
            source: "user".to_owned(),
        });
        let names: Vec<&str> = loaded
            .skills
            .iter()
            .map(|skill| skill.name.as_str())
            .collect();
        assert_eq!(names, ["alpha-skill", "mid-skill", "zeta-skill"]);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_valid_name_has_no_errors() {
        assert!(validate_name("valid-skill-1").is_empty());
    }

    #[test]
    fn every_name_rule_is_reported_not_just_the_first() {
        let errors = validate_name("-Bad_Name-");
        assert_eq!(
            errors,
            vec![
                "name contains invalid characters (must be lowercase a-z, 0-9, hyphens only)"
                    .to_owned(),
                "name must not start or end with a hyphen".to_owned(),
            ]
        );
    }

    #[test]
    fn a_description_is_required_and_bounded() {
        assert_eq!(
            validate_description(None),
            vec!["description is required".to_owned()]
        );
        assert_eq!(
            validate_description(Some("   ")),
            vec!["description is required".to_owned()]
        );
        assert!(validate_description(Some("fine")).is_empty());
    }

    /// `ig.ignores` over a recorded rule set, as the port's matcher answers it.
    fn ignores_all(patterns: &[&str], paths: &[&str]) -> Vec<bool> {
        let mut matcher = IgnoreMatcher::new();
        matcher.add(
            &patterns
                .iter()
                .map(|pattern| (*pattern).to_owned())
                .collect::<Vec<String>>(),
        );
        paths.iter().map(|path| matcher.ignores(path)).collect()
    }

    #[test]
    fn a_bare_name_matches_at_any_depth_but_only_as_a_whole_segment() {
        // Recorded from the package: `a` matches `a`, `a/` and `b/a`, but not `ab`.
        assert_eq!(
            ignores_all(&["a"], &["a", "a/", "b/a", "ab", "a/b"]),
            vec![true, true, true, false, true]
        );
    }

    #[test]
    fn a_leading_slash_anchors_the_pattern() {
        assert_eq!(
            ignores_all(&["/a"], &["a", "a/b", "b/a"]),
            vec![true, true, false]
        );
    }

    #[test]
    fn a_trailing_slash_matches_directories_only() {
        assert_eq!(
            ignores_all(&["foo/"], &["foo", "foo/", "foo/x", "a/foo", "a/foo/x"]),
            vec![false, true, true, false, true]
        );
    }

    #[test]
    fn a_trailing_globstar_needs_a_segment_below_it() {
        assert_eq!(
            ignores_all(&["a/**"], &["a", "a/", "a/b", "a/b/c"]),
            vec![false, false, true, true]
        );
    }

    #[test]
    fn a_globstar_in_the_middle_matches_zero_segments() {
        assert_eq!(
            ignores_all(&["a/**/b"], &["a/b", "a/x/b", "a/x/y/b", "b"]),
            vec![true, true, true, false]
        );
    }

    #[test]
    fn a_negation_re_includes_what_an_earlier_rule_took() {
        assert_eq!(
            ignores_all(&["*.md", "!keep.md"], &["x.md", "keep.md", "a/keep.md"]),
            vec![true, false, false]
        );
    }

    #[test]
    fn a_file_cannot_be_re_included_below_an_excluded_directory() {
        // `x/` excludes the directory, so `!x/keep.md` cannot reach back in.
        assert_eq!(
            ignores_all(&["x/", "!x/keep.md"], &["x/keep.md", "x/other.md"]),
            vec![true, true]
        );
    }

    #[test]
    fn comments_blanks_and_escapes() {
        assert_eq!(
            ignores_all(&["# comment", "", "  ", "\\#x"], &["#x", "comment", "  "]),
            vec![true, false, false]
        );
    }

    #[test]
    fn a_character_class_is_a_class_and_a_question_mark_does_not_cross_a_slash() {
        assert_eq!(
            ignores_all(&["[abc].md", "a?c"], &["a.md", "d.md", "abc", "a/c"]),
            vec![true, false, true, false]
        );
    }

    #[test]
    fn a_prefix_re_anchors_a_pattern_and_keeps_a_negation() {
        assert_eq!(
            prefix_ignore_pattern("deep/", "nested/").as_deref(),
            Some("nested/deep/")
        );
        assert_eq!(
            prefix_ignore_pattern("/root-only", "sub/").as_deref(),
            Some("sub/root-only")
        );
        assert_eq!(
            prefix_ignore_pattern("!keep.md", "sub/").as_deref(),
            Some("!sub/keep.md")
        );
        assert_eq!(prefix_ignore_pattern("# a comment", "sub/"), None);
        assert_eq!(prefix_ignore_pattern("   ", "sub/"), None);
    }

    #[test]
    fn an_escaped_bang_becomes_a_negation() {
        // The original's `prefixIgnorePattern` drops the backslash and hands the pattern on, so this
        // arrives as a negation. Reproduced rather than fixed.
        assert_eq!(
            prefix_ignore_pattern("\\!important", "").as_deref(),
            Some("!important")
        );
    }
}

// Finding files by glob pattern, with fd, plus the glob matcher the original borrows from minimatch.
//
// `core/tools/find.ts`. Two jobs:
//
//   * **fd's argument construction.** It is the fiddly half: `--full-path` changes what the pattern is
//     matched against, a relative path pattern is anchored by prefixing the glob-escaped search root,
//     fd's "smart case" is decided by the pattern's own letters, and `--max-results` is one past the
//     limit so "exactly N" and "more than N" can be told apart.
//   * **Path relativisation**, which is pure and is where the output shape comes from.
//
// ## The Windows path
//
// fd before 10.5.1 never matched `--full-path` globs on Windows, and the workarounds broke on 10.5.1
// (sharkdp/fd#2067), so the original lists every entry and filters with `minimatch` on that one
// platform. Rust has no minimatch, so [`GlobPattern`] implements the subset the tool's `pattern`
// argument uses - `*`, `**`, `?`, `[...]`, `[!...]`, `{a,b}` and `\` escapes - with minimatch's
// segment rules. It is **not** full minimatch parity: the extended glob operators (`+(a|b)` and
// friends), `!` negation of the whole pattern, and `?(...)`/`@(...)` groups are absent, and each is
// refused as a literal rather than silently mis-matched. On every non-Windows platform the matcher is
// unused, because fd does the matching.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use dpi_agent::{AgentTool, AgentToolResult, ToolFailure};
use dpi_ai_core::content::UserContentBlock;
use dpi_ai_core::{
    ConstrainedSampling, ConstrainedSamplingConfig, Extra, JsonObject, JsonValue, SchemaStrictness,
};

use crate::child_process::{ChildStdio, SpawnOptions, spawn_process};
use crate::core::tools::grep::{InstalledTools, ToolLocator, relative_path};
use crate::core::tools::tool_definition_wrapper::{ExecutableTool, ToolExecuteFn, ToolInvocation};
use crate::extensions::tool_definition::ToolDefinition;
use crate::path_utils::{path_exists, resolve_to_cwd};
use crate::truncate::{
    DEFAULT_MAX_BYTES, TruncationOptions, TruncationResult, format_size, truncate_head,
};
use crate::typebox::{Schema, optional, required};
use crate::utils::tools_manager::Tool;

/// How many results one call returns before it stops listing.
const DEFAULT_LIMIT: u64 = 1000;

/// How long a cancellation is waited for before the child is checked again.
const CANCEL_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(10);

/// `findToolSystemPromptContribution`.
pub const FIND_TOOL_SNIPPET: &str = "Find files by glob pattern (respects .gitignore)";

/// `findToolSystemPromptContribution.guidelines`, which is empty for this tool.
pub const FIND_TOOL_GUIDELINES: &[&str] = &[];

/// The tool's parameter schema, `findSchema`.
#[must_use]
pub fn find_schema() -> Schema {
    Schema::object(vec![
        required(
            "pattern",
            Schema::string().described(
                "Glob pattern relative to the search directory, e.g. 'src/**/*.ts'. Without '/', e.g. '*.ts', it matches file names at any depth",
            ),
        ),
        optional(
            "path",
            Schema::string().described("Directory to search in (default: current directory)"),
        ),
        optional(
            "limit",
            Schema::number().described("Maximum number of results (default: 1000)"),
        ),
    ])
}

/// `relativizeFindResultPath`: relativise against the search root and normalise to posix separators.
///
/// A trailing separator is preserved as a trailing `/`. `result_path` is passed through unchanged when
/// it is already relative, which is what the custom-operations path relies on.
#[must_use]
pub fn relativize_find_result_path(result_path: &str, search_path: &str) -> String {
    let had_trailing_separator =
        result_path.ends_with('/') || (cfg!(windows) && result_path.ends_with('\\'));
    let relative = if Path::new(result_path).is_absolute() {
        relative_path(search_path, result_path)
    } else {
        result_path.to_owned()
    };
    let posix = relative.replace('\\', "/");
    if had_trailing_separator && !posix.ends_with('/') {
        format!("{posix}/")
    } else {
        posix
    }
}

/// The details find attaches to a result, `FindToolDetails`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct FindToolDetails {
    /// How the output was truncated, when it was.
    pub truncation: Option<TruncationResult>,
    /// The result limit that was reached, when one was.
    pub result_limit_reached: Option<u64>,
}

impl FindToolDetails {
    /// The object the tool returns as `details`, or `None` when nothing was truncated.
    #[must_use]
    pub fn to_json(&self) -> Option<JsonValue> {
        if self.truncation.is_none() && self.result_limit_reached.is_none() {
            return None;
        }
        let mut object = JsonObject::new();
        if let Some(limit) = self.result_limit_reached {
            object.insert("resultLimitReached", JsonValue::from(limit));
        }
        if let Some(truncation) = &self.truncation {
            object.insert(
                "truncation",
                crate::core::tools::grep::truncation_json(truncation),
            );
        }
        Some(JsonValue::Object(object))
    }
}

/// The filesystem questions find asks, `FindOperations` minus the glob.
///
/// `exists` is separate from the search because fd resolves the root once and the custom path only
/// checks it, and `inside_git_repo` is a walk up from the root that decides `--no-require-git`.
/// The original asks `pathExists(path.join(current, ".git"))` directly; that is the default.
pub trait FindOperations: Send + Sync {
    /// Whether `absolute_path` exists.
    fn exists(&self, absolute_path: &str) -> bool;

    /// Whether a `.git` entry is at `directory`; used by the walk that decides `--no-require-git`.
    fn has_git_entry(&self, directory: &str) -> bool {
        self.exists(&format!("{directory}/.git"))
    }
}

/// The default operations: the local filesystem.
#[derive(Clone, Copy, Debug, Default)]
pub struct LocalFindOperations;

impl FindOperations for LocalFindOperations {
    fn exists(&self, absolute_path: &str) -> bool {
        path_exists(absolute_path)
    }
}

/// The tool's options, `FindToolOptions`.
#[derive(Clone, Default)]
pub struct FindToolOptions {
    /// Custom filesystem operations. Default: the local filesystem.
    pub operations: Option<Arc<dyn FindOperations>>,
    /// How `fd` is found. Default: [`InstalledTools`].
    pub locator: Option<Arc<dyn ToolLocator>>,
}

/// `createFindToolDefinition`: the tool as an extension declares it.
#[must_use]
pub fn create_find_tool_definition(cwd: &str, options: FindToolOptions) -> ExecutableTool {
    let operations = options
        .operations
        .unwrap_or_else(|| Arc::new(LocalFindOperations));
    let locator = options
        .locator
        .unwrap_or_else(|| Arc::new(InstalledTools::host()));
    let definition = {
        let mut definition = ToolDefinition::new("find", find_description(), find_schema());
        definition.prompt_snippet = Some(FIND_TOOL_SNIPPET.to_owned());
        definition.constrained_sampling = Some(ConstrainedSampling::Config(
            ConstrainedSamplingConfig::JsonSchema {
                strict: SchemaStrictness::Prefer,
                extra: Extra::new(),
            },
        ));
        definition.renderer = Some(Arc::new(crate::core::tools::renderers::find::FindRenderers));
        definition
    };
    let cwd = cwd.to_owned();
    let execute: ToolExecuteFn = Arc::new(move |invocation: ToolInvocation| {
        let operations = Arc::clone(&operations);
        let locator = Arc::clone(&locator);
        let cwd = cwd.clone();
        Box::pin(async move {
            run_find(
                &invocation.arguments,
                &cwd,
                operations.as_ref(),
                locator.as_ref(),
                Some(&invocation.signal),
            )
            .await
        })
    });
    ExecutableTool::new(definition, execute)
}

/// The tool the runtime executes, `createFindTool`.
#[must_use]
pub fn create_find_tool(cwd: &str, options: FindToolOptions) -> Arc<dyn AgentTool> {
    create_find_tool_definition(cwd, options).into_agent_tool()
}

/// The description the model reads, with the limits interpolated.
fn find_description() -> String {
    format!(
        "Search for files by glob pattern. Returns matching file paths relative to the search directory. Respects .gitignore. Output is truncated to {DEFAULT_LIMIT} results or {}KB (whichever is hit first).",
        DEFAULT_MAX_BYTES / 1024
    )
}

/// One fd invocation, as the argument construction in `execute` decides it.
///
/// Split out from the spawn so the decisions (`--full-path`, `--ignore-case`, the anchored pattern,
/// the relative-path test) can be asserted without a child process or a Windows host.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FdInvocation {
    /// The argument vector, without the program.
    pub args: Vec<String>,
    /// Whether a Windows host must filter the listed paths itself, and with what.
    ///
    /// The original has `windowsPathMatcher` for exactly this; it is `Some` only on Windows with a
    /// path pattern.
    pub windows_matcher: Option<GlobPattern>,
    /// Whether the matcher is applied to the relativised path rather than to fd's own line.
    pub matcher_uses_relative: bool,
}

/// The decisions `execute` makes before it spawns fd, without a filesystem or a platform read.
///
/// `platform_is_windows` and `inside_git_repo` are arguments because the original reads
/// `process.platform` and walks the filesystem; a pure function can be asked about either.
#[must_use]
pub fn fd_invocation(
    pattern: &str,
    search_path: &str,
    effective_limit: u64,
    inside_git_repo: bool,
    platform_is_windows: bool,
) -> FdInvocation {
    let mut args: Vec<String> = ["--color=never", "--hidden"]
        .iter()
        .map(|argument| (*argument).to_owned())
        .collect();

    // fd normally ignores .gitignore outside git repos, so keep --no-require-git there. Inside repos,
    // use fd's default git-aware behavior so parent .gitignore rules stop at nested repo boundaries.
    if !inside_git_repo {
        args.push("--no-require-git".to_owned());
    }

    // fd --glob matches against the basename unless --full-path is set; in --full-path mode it matches
    // against the absolute candidate path. On Windows `\` is a separator, so native patterns are
    // normalised to '/'. On POSIX `\` stays a glob escape character.
    let mut effective_pattern = if platform_is_windows {
        pattern.replace('\\', "/")
    } else {
        pattern.to_owned()
    };
    // fd's full paths never contain "/./", so "./src/*.ts" would find nothing; drop the "./".
    effective_pattern = strip_leading_dot_slashes(&effective_pattern);
    let is_path_pattern = effective_pattern.contains('/');
    // fd's smart case: an all-lowercase pattern matches case-insensitively.
    let ignore_case = effective_pattern.to_lowercase() == effective_pattern;
    // A relative path pattern is anchored at the search path, like grep's glob: 'src/*.ts' finds
    // 'src/a.ts' but not 'pkg/src/b.ts'; '**/src/*.ts' finds both. Absolute patterns match as given.
    let is_relative_path_pattern = is_path_pattern && !is_absolute_glob(&effective_pattern);

    // A trailing '/**' becomes '/**/*' because minimatch's 'src/**' also matches 'src' itself and
    // fd's does not.
    let windows_matcher = if platform_is_windows && is_path_pattern {
        let anchored = if effective_pattern.ends_with("/**") {
            format!("{effective_pattern}/*")
        } else {
            effective_pattern.clone()
        };
        Some(GlobPattern::new(&anchored, !ignore_case))
    } else {
        None
    };

    if windows_matcher.is_some() {
        args.push("--".to_owned());
        args.push(String::new());
        args.push(search_path.to_owned());
    } else {
        // One result past the limit tells "exactly N matches" apart from "more than N".
        args.push("--glob".to_owned());
        args.push("--max-results".to_owned());
        args.push(effective_limit.saturating_add(1).to_string());
        if is_path_pattern {
            args.push("--full-path".to_owned());
        }
        if is_relative_path_pattern {
            // fd matches the absolute path, so the pattern is prefixed with the glob-escaped search
            // path. Smart case is decided by the user's pattern, not by the search root's letters, so
            // it is set explicitly.
            let escaped_root = escape_glob_root(search_path.trim_end_matches('/'));
            effective_pattern = format!("{escaped_root}/{effective_pattern}");
            if ignore_case {
                args.push("--ignore-case".to_owned());
            }
        }
        args.push("--".to_owned());
        args.push(effective_pattern);
        args.push(search_path.to_owned());
    }

    FdInvocation {
        args,
        windows_matcher,
        matcher_uses_relative: is_relative_path_pattern,
    }
}

/// `pattern.replace(/^(?:\.\/)+/, "")`.
fn strip_leading_dot_slashes(pattern: &str) -> String {
    let mut remainder = pattern;
    while let Some(stripped) = remainder.strip_prefix("./") {
        remainder = stripped;
    }
    remainder.to_owned()
}

/// `path.isAbsolute` for a glob: a POSIX root or a Windows drive or UNC prefix.
fn is_absolute_glob(pattern: &str) -> bool {
    pattern.starts_with('/')
        || pattern.as_bytes().get(1).is_some_and(|colon| {
            *colon == b':' && pattern.starts_with(|character: char| character.is_ascii_alphabetic())
        })
}

/// `searchPath.replace(/\/+$/, "").replace(/[\\*?[\]{}]/g, "\\$&")`: escape what a glob treats specially.
fn escape_glob_root(root: &str) -> String {
    let mut escaped = String::with_capacity(root.len());
    for character in root.chars() {
        if matches!(character, '\\' | '*' | '?' | '[' | ']' | '{' | '}') {
            escaped.push('\\');
        }
        escaped.push(character);
    }
    escaped
}

/// Whether a `.git` entry is at `search` or any ancestor, which decides `--no-require-git`.
#[must_use]
pub fn inside_git_repo(search: &str, operations: &dyn FindOperations) -> bool {
    let mut current = PathBuf::from(search);
    loop {
        if operations.has_git_entry(&current.to_string_lossy()) {
            return true;
        }
        let Some(parent) = current.parent() else {
            return false;
        };
        if parent == current.as_path() {
            return false;
        }
        current = parent.to_path_buf();
    }
}

/// Runs one find call, `execute`.
pub async fn run_find(
    arguments: &JsonValue,
    cwd: &str,
    operations: &dyn FindOperations,
    locator: &dyn ToolLocator,
    signal: Option<&dpi_ai_core::CancelToken>,
) -> Result<AgentToolResult, ToolFailure> {
    if signal.is_some_and(dpi_ai_core::CancelToken::is_cancelled) {
        return Err(ToolFailure::new("Operation aborted"));
    }
    let pattern = arguments
        .get("pattern")
        .and_then(JsonValue::as_str)
        .unwrap_or_default()
        .to_owned();
    let search_dir = arguments
        .get("path")
        .and_then(JsonValue::as_str)
        .filter(|value| !value.is_empty());
    // fd treats --max-results 0 as unlimited, so a limit below 1 means 1.
    let effective_limit = arguments
        .get("limit")
        .and_then(|value| match value {
            JsonValue::Number(number) => Some(number.get()),
            _ => None,
        })
        .map_or(DEFAULT_LIMIT, |value| value.floor().max(1.0) as u64);

    let search_path = resolve_to_cwd(search_dir.unwrap_or("."), cwd);
    let Some(fd_path) = locator.locate(Tool::Fd).await else {
        return Err(ToolFailure::new(
            "fd is not available and could not be downloaded",
        ));
    };
    if signal.is_some_and(dpi_ai_core::CancelToken::is_cancelled) {
        return Err(ToolFailure::new("Operation aborted"));
    }

    let repo = inside_git_repo(&search_path, operations);
    let invocation = fd_invocation(&pattern, &search_path, effective_limit, repo, cfg!(windows));

    if signal.is_some_and(dpi_ai_core::CancelToken::is_cancelled) {
        // An abort during the .git walk above already rejected the call, but there was no child to
        // stop yet. Do not start fd.
        return Err(ToolFailure::new("Operation aborted"));
    }

    let spawn_options = SpawnOptions {
        stdin: ChildStdio::Null,
        stdout: ChildStdio::Piped,
        stderr: ChildStdio::Piped,
        ..SpawnOptions::default()
    };
    let mut child = spawn_process(&fd_path, &invocation.args, &spawn_options)
        .map_err(|error| ToolFailure::new(format!("Failed to run fd: {error}")))?;

    let (line_sender, mut line_receiver) = tokio::sync::mpsc::unbounded_channel::<String>();
    let stdout_reader = child.stdout.take().map(|stdout| {
        tokio::spawn(async move {
            use tokio::io::AsyncBufReadExt;
            let mut lines = tokio::io::BufReader::new(stdout).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                if line_sender.send(line).is_err() {
                    return;
                }
            }
        })
    });
    let stderr_reader = child.stderr.take().map(|stderr| {
        tokio::spawn(async move {
            let mut bytes = Vec::new();
            let _ = tokio::io::AsyncReadExt::read_to_end(&mut { stderr }, &mut bytes).await;
            String::from_utf8_lossy(&bytes).into_owned()
        })
    });

    // Results within the limit, stored only up to the first one past the byte cap: truncateHead drops
    // the rest anyway, so they are counted but not kept.
    let mut stored: Vec<String> = Vec::new();
    let mut result_count: u64 = 0;
    let mut output_bytes: i64 = 0;
    let mut result_limit_reached = false;
    let mut aborted = false;
    loop {
        if signal.is_some_and(dpi_ai_core::CancelToken::is_cancelled) {
            aborted = true;
            break;
        }
        tokio::select! {
            line = line_receiver.recv() => {
                let Some(raw_line) = line else { break };
                let line = raw_line.trim_end_matches('\r').trim();
                if line.is_empty() {
                    continue;
                }
                let result = relativize_find_result_path(line, &search_path);
                if let Some(matcher) = &invocation.windows_matcher {
                    let candidate = if invocation.matcher_uses_relative { &result } else { line };
                    if !matcher.matches(candidate) {
                        continue;
                    }
                }
                if result_count == effective_limit {
                    result_limit_reached = true;
                    // Without --max-results, fd keeps listing after the limit.
                    if invocation.windows_matcher.is_some() {
                        let _ = child.start_kill();
                    }
                    continue;
                }
                result_count += 1;
                if output_bytes - 1 <= DEFAULT_MAX_BYTES as i64 {
                    stored.push(result.clone());
                }
                output_bytes += result.len() as i64 + 1;
            }
            () = tokio::time::sleep(CANCEL_POLL_INTERVAL) => {}
        }
    }
    drop(line_receiver);

    let exit_code = child
        .wait()
        .await
        .map_err(|error| ToolFailure::new(format!("Failed to run fd: {error}")))?;
    if let Some(reader) = stdout_reader {
        reader.abort();
    }
    let stderr = match stderr_reader {
        Some(reader) => reader.await.unwrap_or_default(),
        None => String::new(),
    };

    if aborted {
        return Err(ToolFailure::new("Operation aborted"));
    }
    let code = exit_code.code();
    if code != Some(0) && result_count == 0 {
        let trimmed = stderr.trim();
        let message = if trimmed.is_empty() {
            format!(
                "fd exited with code {}",
                code.map_or("null".to_owned(), |code| code.to_string())
            )
        } else {
            trimmed.to_owned()
        };
        return Err(ToolFailure::new(message));
    }
    if result_count == 0 {
        return Ok(AgentToolResult {
            content: vec![UserContentBlock::Text(dpi_ai_core::TextContent::new(
                "No files found matching pattern",
            ))],
            details: None,
            ..AgentToolResult::default()
        });
    }

    // Stored results extend past the byte cap when more exist, so truncateHead decides truncation as
    // for the full output; only the totals need the unstored rest.
    let mut truncation = truncate_head(
        &stored.join("\n"),
        TruncationOptions {
            max_lines: Some(usize::MAX),
            max_bytes: None,
        },
    );
    truncation.total_lines = result_count as usize;
    truncation.total_bytes = (output_bytes - 1).max(0) as usize;
    let mut output = truncation.content.clone();
    let mut details = FindToolDetails::default();
    let mut notices: Vec<String> = Vec::new();
    if result_limit_reached {
        notices.push(format!(
            "{effective_limit} results limit reached. Use limit={} for more, or refine pattern",
            effective_limit.saturating_mul(2)
        ));
        details.result_limit_reached = Some(effective_limit);
    }
    if truncation.truncated {
        notices.push(format!("{} limit reached", format_size(DEFAULT_MAX_BYTES)));
        details.truncation = Some(truncation);
    }
    if !notices.is_empty() {
        output.push_str(&format!("\n\n[{}]", notices.join(". ")));
    }
    Ok(AgentToolResult {
        content: vec![UserContentBlock::Text(dpi_ai_core::TextContent::new(
            output,
        ))],
        details: details.to_json(),
        ..AgentToolResult::default()
    })
}

/// A glob pattern, as the subset of minimatch the find tool's `pattern` argument uses.
///
/// The grammar is minimatch's for the constructs it supports:
///
///   * `?` matches one character other than `/`.
///   * `*` matches any run of characters other than `/`.
///   * `**` as a whole segment matches any number of segments. `a/**` also matches `a`, which is what
///     minimatch does and why the caller appends `/*`.
///   * `[...]` is a character class, `[!...]` or `[^...]` its negation, `[a-z]` a range; an unclosed `[`
///     is a literal `[`.
///   * `{a,b}` is an alternation, nested, expanded into one pattern per alternative before compiling -
///     which is what minimatch's `brace-expansion` does, so `a{b,c}d` and `{x,y}/{1,2}` both work.
///   * `\x` is a literal `x`.
///
/// A leading `!` is **not** negation: the port's callers never pass one (fd handles `--glob` negation
/// itself) and minimatch's whole-pattern negation would silently invert a pattern the tool documents as
/// a match. Everything else minimatch supports beyond this subset - the extended operators `+(a|b)`,
/// `@(a)`, `?(a)`, `*(a)`, `!(a)`, `!(pattern)`, and numeric brace ranges `{1..3}` - is matched
/// literally, so a pattern using one finds nothing rather than finding the wrong thing. That is the
/// documented gap, not full minimatch parity.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GlobPattern {
    /// The pattern as given, which is what a caller's error message shows.
    source: String,
    /// One compiled alternative list per brace expansion.
    alternatives: Vec<Vec<GlobSegment>>,
    /// Whether matching ignores case, minimatch's `nocase`.
    nocase: bool,
}

/// One segment of a compiled pattern.
#[derive(Clone, Debug, PartialEq, Eq)]
enum GlobSegment {
    /// `**`: any number of whole segments.
    AnySegments,
    /// A sequence of tokens that must match one segment in full.
    Tokens(Vec<GlobToken>),
}

/// One token inside a segment.
#[derive(Clone, Debug, PartialEq, Eq)]
enum GlobToken {
    /// A literal character.
    Literal(char),
    /// `?`.
    Any,
    /// `*`.
    Star,
    /// `[...]`, with its members and whether it is negated.
    Class {
        /// Individual members.
        members: Vec<ClassMember>,
        /// Whether the class is `[!...]`.
        negated: bool,
    },
}

/// One member of a character class.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ClassMember {
    /// A single character.
    Char(char),
    /// An inclusive range.
    Range(char, char),
}

impl GlobPattern {
    /// Compiles `source`, with `ignore_case` selecting case-insensitive matching.
    ///
    /// The flag is named for fd's "smart case" call site, which computes `ignoreCase` and passes it
    /// straight in; minimatch spells the same thing `nocase`.
    #[must_use]
    pub fn new(source: &str, ignore_case: bool) -> Self {
        Self {
            alternatives: expand_braces(source)
                .iter()
                .map(|alternative| compile_segments(alternative))
                .collect(),
            source: source.to_owned(),
            nocase: ignore_case,
        }
    }

    /// The pattern as given.
    #[must_use]
    pub fn source(&self) -> &str {
        &self.source
    }

    /// Whether `path` matches any alternative.
    ///
    /// `/` separates segments, so a `*` never crosses one. A trailing `/` is ignored, which is how a
    /// directory listing normalises to its own relative path.
    #[must_use]
    pub fn matches(&self, path: &str) -> bool {
        let trimmed = path.trim_end_matches('/');
        let candidate: Vec<String> = trimmed
            .split('/')
            .map(|segment| self.fold(segment))
            .collect();
        self.alternatives
            .iter()
            .any(|segments| match_segments(segments, &candidate))
    }

    /// Folds a segment for a case-insensitive comparison.
    fn fold(&self, segment: &str) -> String {
        if self.nocase {
            segment.to_lowercase()
        } else {
            segment.to_owned()
        }
    }
}

/// Matches `segments` against `candidate`, allowing `**` to consume any run of segments.
fn match_segments(segments: &[GlobSegment], candidate: &[String]) -> bool {
    match segments.first() {
        None => candidate.is_empty(),
        Some(GlobSegment::AnySegments) => {
            // `**` may consume zero or more segments; every split has to be tried because a later
            // literal segment decides which split works.
            if match_segments(&segments[1..], candidate) {
                return true;
            }
            match candidate.split_first() {
                Some((_, rest)) => match_segments(segments, rest),
                None => false,
            }
        }
        Some(GlobSegment::Tokens(tokens)) => match candidate.split_first() {
            Some((segment, rest)) => {
                match_tokens(tokens, &segment.chars().collect::<Vec<_>>())
                    && match_segments(&segments[1..], rest)
            }
            None => false,
        },
    }
}

/// Whether `tokens` consume `text` in full, with backtracking for `*`.
fn match_tokens(tokens: &[GlobToken], text: &[char]) -> bool {
    let Some(token) = tokens.first() else {
        return text.is_empty();
    };
    match token {
        GlobToken::Literal(expected) => match text.split_first() {
            Some((actual, rest)) => actual == expected && match_tokens(&tokens[1..], rest),
            None => false,
        },
        GlobToken::Any => match text.split_first() {
            Some((actual, rest)) => *actual != '/' && match_tokens(&tokens[1..], rest),
            None => false,
        },
        GlobToken::Star => {
            // Try the shortest match first so the rest of the pattern gets the longest chance, which
            // is what minimatch's backtracking does.
            for taken in 0..=text.len() {
                if text[..taken].contains(&'/') {
                    return false;
                }
                if match_tokens(&tokens[1..], &text[taken..]) {
                    return true;
                }
            }
            false
        }
        GlobToken::Class { members, negated } => match text.split_first() {
            Some((actual, rest)) => {
                let inside = members.iter().any(|member| match member {
                    ClassMember::Char(expected) => expected == actual,
                    ClassMember::Range(start, end) => *start <= *actual && *actual <= *end,
                });
                if inside == *negated {
                    return false;
                }
                match_tokens(&tokens[1..], rest)
            }
            None => false,
        },
    }
}

/// `brace-expansion`'s comma alternation, nested: `a{b,c}d` becomes `abd` and `acd`.
///
/// A group with no top-level comma is left as written, which is bash's and minimatch's rule, and a
/// numeric range (`{1..3}`) is left as written because the tool's callers never use one.
fn expand_braces(pattern: &str) -> Vec<String> {
    let characters: Vec<char> = pattern.chars().collect();
    let Some((open, close)) = first_brace_group(&characters) else {
        return vec![pattern.to_owned()];
    };
    let inner: String = characters[open + 1..close].iter().collect();
    let alternatives = split_top_level(&inner);
    if alternatives.len() < 2 {
        return vec![pattern.to_owned()];
    }
    let prefix: String = characters[..open].iter().collect();
    let suffix: String = characters[close + 1..].iter().collect();
    let mut expanded = Vec::new();
    for alternative in alternatives {
        // The alternative and the suffix may themselves contain groups, so expansion recurses.
        for tail in expand_braces(&format!("{alternative}{suffix}")) {
            expanded.push(format!("{prefix}{tail}"));
        }
    }
    expanded
}

/// The first balanced `{...}` group with a top-level comma, as its brace positions.
fn first_brace_group(characters: &[char]) -> Option<(usize, usize)> {
    let mut index = 0;
    while index < characters.len() {
        if characters[index] == '\\' {
            index += 2;
            continue;
        }
        if characters[index] == '{' {
            let mut depth = 0usize;
            for (offset, character) in characters.iter().enumerate().skip(index) {
                match character {
                    '{' => depth += 1,
                    '}' => {
                        depth -= 1;
                        if depth == 0 {
                            let inner: String = characters[index + 1..offset].iter().collect();
                            if split_top_level(&inner).len() > 1 {
                                return Some((index, offset));
                            }
                            index = offset;
                            break;
                        }
                    }
                    _ => {}
                }
            }
        }
        index += 1;
    }
    None
}

/// Splits a brace group's body on its own top-level commas.
fn split_top_level(inner: &str) -> Vec<String> {
    let mut parts: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut depth = 0usize;
    for character in inner.chars() {
        match character {
            '{' => {
                depth += 1;
                current.push(character);
            }
            '}' => {
                depth = depth.saturating_sub(1);
                current.push(character);
            }
            ',' if depth == 0 => parts.push(std::mem::take(&mut current)),
            other => current.push(other),
        }
    }
    parts.push(current);
    parts
}

/// Compiles a pattern's `/`-separated segments.
fn compile_segments(source: &str) -> Vec<GlobSegment> {
    let characters: Vec<char> = source.chars().collect();
    let mut segments: Vec<GlobSegment> = Vec::new();
    let mut current: Vec<GlobToken> = Vec::new();
    let mut index = 0;
    while index < characters.len() {
        match characters[index] {
            '/' => {
                segments.push(finish_segment(&mut current));
                index += 1;
            }
            '*' if characters.get(index + 1) == Some(&'*') => {
                // `**` is a whole-segment wildcard only when it stands alone; inside a segment it is
                // two stars, which minimatch treats as one.
                let at_start = current.is_empty();
                let at_end = characters.get(index + 2).is_none_or(|next| *next == '/');
                if at_start && at_end {
                    if !current.is_empty() {
                        segments.push(finish_segment(&mut current));
                    }
                    segments.push(GlobSegment::AnySegments);
                    index += 2;
                    // Consume the slash that closes `**/` so the next segment starts cleanly.
                    if characters.get(index) == Some(&'/') {
                        index += 1;
                    }
                } else {
                    current.push(GlobToken::Star);
                    index += 2;
                }
            }
            '*' => {
                current.push(GlobToken::Star);
                index += 1;
            }
            '?' => {
                current.push(GlobToken::Any);
                index += 1;
            }
            '[' => match compile_class(&characters, index) {
                Some((class, next)) => {
                    current.push(class);
                    index = next;
                }
                None => {
                    current.push(GlobToken::Literal('['));
                    index += 1;
                }
            },
            '\\' => match characters.get(index + 1) {
                Some(escaped) => {
                    current.push(GlobToken::Literal(*escaped));
                    index += 2;
                }
                None => {
                    current.push(GlobToken::Literal('\\'));
                    index += 1;
                }
            },
            '{' => {
                // A group that was not expanded was a literal one, which is what bash does with `{a}`.
                current.push(GlobToken::Literal('{'));
                index += 1;
            }
            '}' => {
                current.push(GlobToken::Literal('}'));
                index += 1;
            }
            other => {
                current.push(GlobToken::Literal(other));
                index += 1;
            }
        }
    }
    segments.push(finish_segment(&mut current));
    // A trailing empty segment comes from a trailing `/`, which `matches` already strips.
    if segments.len() > 1
        && matches!(segments.last(), Some(GlobSegment::Tokens(tokens)) if tokens.is_empty())
    {
        segments.pop();
    }
    segments
}

/// Closes one segment.
fn finish_segment(current: &mut Vec<GlobToken>) -> GlobSegment {
    GlobSegment::Tokens(std::mem::take(current))
}

/// Compiles a `[...]` class at `start`, returning it and the index after its `]`.
fn compile_class(characters: &[char], start: usize) -> Option<(GlobToken, usize)> {
    let mut index = start + 1;
    let mut negated = false;
    if let Some(first) = characters.get(index) {
        if *first == '!' || *first == '^' {
            negated = true;
            index += 1;
        }
    }
    let mut members: Vec<ClassMember> = Vec::new();
    let mut first_member = true;
    while index < characters.len() {
        let character = characters[index];
        // A `]` in the first position is a literal member, as minimatch and POSIX both treat it.
        if character == ']' && !first_member {
            return Some((GlobToken::Class { members, negated }, index + 1));
        }
        first_member = false;
        // A range is `a-z` with both ends plain characters.
        if let (Some('-'), Some(end)) = (characters.get(index + 1), characters.get(index + 2)) {
            if *end != ']' {
                members.push(ClassMember::Range(character, *end));
                index += 3;
                continue;
            }
        }
        members.push(ClassMember::Char(character));
        index += 1;
    }
    // An unclosed class is a literal `[`, which is minimatch's behaviour.
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_star_does_not_cross_a_separator() {
        let pattern = GlobPattern::new("*.ts", false);
        assert!(pattern.matches("a.ts"));
        assert!(!pattern.matches("src/a.ts"));
        assert!(!pattern.matches("a.tsx"));
    }

    #[test]
    fn a_double_star_consumes_any_number_of_segments() {
        let pattern = GlobPattern::new("src/**/*.rs", false);
        assert!(pattern.matches("src/a.rs"));
        assert!(pattern.matches("src/deep/nested/a.rs"));
        assert!(!pattern.matches("other/a.rs"));
        assert!(!pattern.matches("src/a.ts"));
    }

    #[test]
    fn a_trailing_double_star_matches_the_directory_itself() {
        // minimatch's `src/**` matches `src`, which is why the caller appends `/*`.
        let pattern = GlobPattern::new("src/**", false);
        assert!(pattern.matches("src"));
        assert!(pattern.matches("src/a"));
        assert!(!pattern.matches("other/a"));
    }

    #[test]
    fn a_question_mark_matches_exactly_one_character() {
        let pattern = GlobPattern::new("a?c", false);
        assert!(pattern.matches("abc"));
        assert!(!pattern.matches("ac"));
        assert!(!pattern.matches("abbc"));
    }

    #[test]
    fn a_character_class_matches_a_set_and_a_range() {
        let pattern = GlobPattern::new("file[0-9].txt", false);
        assert!(pattern.matches("file7.txt"));
        assert!(!pattern.matches("filex.txt"));
        let negated = GlobPattern::new("file[!0-9].txt", false);
        assert!(negated.matches("filex.txt"));
        assert!(!negated.matches("file7.txt"));
    }

    #[test]
    fn a_brace_group_offers_each_alternative() {
        let pattern = GlobPattern::new("*.{ts,tsx}", false);
        assert!(pattern.matches("a.ts"));
        assert!(pattern.matches("a.tsx"));
        assert!(!pattern.matches("a.js"));
    }

    #[test]
    fn nested_brace_groups_compile() {
        let pattern = GlobPattern::new("{src,test}/{a,b}.ts", false);
        assert!(pattern.matches("src/a.ts"));
        assert!(pattern.matches("test/b.ts"));
        assert!(!pattern.matches("other/a.ts"));
    }

    #[test]
    fn a_backslash_escapes_the_next_character() {
        let pattern = GlobPattern::new("a\\*b", false);
        assert!(pattern.matches("a*b"));
        assert!(!pattern.matches("axb"));
    }

    #[test]
    fn case_folding_follows_the_nocase_flag() {
        let sensitive = GlobPattern::new("Src/*.TS", false);
        assert!(sensitive.matches("Src/a.TS"));
        assert!(!sensitive.matches("src/a.ts"));
        let insensitive = GlobPattern::new("src/*.ts", true);
        assert!(insensitive.matches("SRC/A.TS"));
    }

    #[test]
    fn an_absolute_pattern_needs_an_absolute_path() {
        let pattern = GlobPattern::new("/work/src/*.ts", false);
        assert!(pattern.matches("/work/src/a.ts"));
        assert!(!pattern.matches("work/src/a.ts"));
    }

    #[test]
    fn an_unsupported_construct_is_literal_rather_than_wrong() {
        // `+(a|b)` and `@(a)` are extglobs minimatch supports and this port does not; matching them
        // literally means the tool finds nothing, which is better than finding the wrong file.
        let pattern = GlobPattern::new("+(a|b).ts", false);
        assert!(!pattern.matches("a.ts"));
        assert!(pattern.matches("+(a|b).ts"));
    }

    #[test]
    fn an_unclosed_class_and_brace_are_literal() {
        assert!(GlobPattern::new("a[b", false).matches("a[b"));
        assert!(GlobPattern::new("a{b", false).matches("a{b"));
        assert!(GlobPattern::new("{a}", false).matches("{a}"));
    }

    #[test]
    fn a_dot_slash_prefix_is_dropped() {
        assert_eq!(strip_leading_dot_slashes("./src/*.ts"), "src/*.ts");
        assert_eq!(strip_leading_dot_slashes("././a"), "a");
        assert_eq!(strip_leading_dot_slashes("a/./b"), "a/./b");
    }

    #[test]
    fn a_relative_path_pattern_is_anchored_at_the_search_root() {
        let invocation = fd_invocation("src/*.ts", "/work", 10, true, false);
        // The escaped root is the second-to-last argument and the root itself is last.
        let pattern = &invocation.args[invocation.args.len() - 2];
        assert_eq!(pattern, "/work/src/*.ts");
        assert!(invocation.args.contains(&"--full-path".to_owned()));
        assert!(invocation.windows_matcher.is_none());
        assert!(invocation.args.contains(&"--max-results".to_owned()));
        assert!(invocation.args.contains(&"11".to_owned()));
    }

    #[test]
    fn an_all_lowercase_relative_pattern_sets_ignore_case_explicitly() {
        let invocation = fd_invocation("src/*.ts", "/work", 10, true, false);
        assert!(invocation.args.contains(&"--ignore-case".to_owned()));
        let upper = fd_invocation("src/*.TS", "/work", 10, true, false);
        assert!(!upper.args.contains(&"--ignore-case".to_owned()));
    }

    #[test]
    fn a_bare_pattern_is_not_a_path_pattern() {
        let invocation = fd_invocation("*.ts", "/work", 10, true, false);
        assert!(!invocation.args.contains(&"--full-path".to_owned()));
        let pattern = &invocation.args[invocation.args.len() - 2];
        assert_eq!(pattern, "*.ts");
    }

    #[test]
    fn outside_a_git_repo_fd_is_told_not_to_require_one() {
        let outside = fd_invocation("*.ts", "/work", 10, false, false);
        assert!(outside.args.contains(&"--no-require-git".to_owned()));
        let inside = fd_invocation("*.ts", "/work", 10, true, false);
        assert!(!inside.args.contains(&"--no-require-git".to_owned()));
    }

    #[test]
    fn backslashes_are_separators_only_on_windows() {
        let windows = fd_invocation(r"src\**\*.ts", "/work", 10, true, true);
        // On Windows a path pattern is filtered here rather than by fd, so the matcher is what carries
        // the normalised separators.
        let matcher = windows.windows_matcher.expect("a windows path matcher");
        assert_eq!(matcher.source(), "src/**/*.ts");
        assert!(matcher.matches("src/deep/a.ts"));

        // On POSIX `\` is a glob escape and not a separator, so `src\*.ts` contains no `/`: it is not a
        // path pattern at all and fd matches it against each basename, which is what the original does.
        let posix = fd_invocation(r"src\*.ts", "/work", 10, true, false);
        let pattern = &posix.args[posix.args.len() - 2];
        assert_eq!(pattern, r"src\*.ts");
        assert!(!posix.args.contains(&"--full-path".to_owned()));
    }

    #[test]
    fn a_windows_path_pattern_list_lists_everything_and_filters_itself() {
        let invocation = fd_invocation("src/**", r"C:\work", 10, true, true);
        assert!(invocation.windows_matcher.is_some());
        assert!(invocation.matcher_uses_relative);
        // `--` then an empty pattern: fd lists every entry and the matcher decides.
        assert_eq!(
            &invocation.args[invocation.args.len() - 3..],
            ["--".to_owned(), String::new(), r"C:\work".to_owned()]
        );
        let matcher = invocation.windows_matcher.expect("a matcher");
        // The trailing `/**` became `/**/ *`, so the directory itself is not a match but its
        // descendants are.
        assert_eq!(matcher.source(), "src/**/*");
        assert!(matcher.matches("src/a.ts"));
    }

    #[test]
    fn a_root_with_glob_characters_is_escaped() {
        assert_eq!(escape_glob_root("/a[b]{c}*d"), "/a\\[b\\]\\{c\\}\\*d");
        assert_eq!(escape_glob_root("/plain/path"), "/plain/path");
    }

    #[test]
    fn relativisation_strips_the_root_and_normalises_separators() {
        assert_eq!(
            relativize_find_result_path("/work/src/a.ts", "/work"),
            "src/a.ts"
        );
        assert_eq!(
            relativize_find_result_path("/work/src/dir/", "/work"),
            "src/dir/"
        );
        // Already relative: passed through, which is what custom operations return.
        assert_eq!(relativize_find_result_path("src/a.ts", "/work"), "src/a.ts");
    }

    #[test]
    fn a_path_outside_the_root_is_relativised_with_dot_dot() {
        assert_eq!(
            relativize_find_result_path("/other/a.ts", "/work"),
            "../other/a.ts"
        );
    }

    #[test]
    fn the_default_limit_is_one_result_past_the_ask() {
        let invocation = fd_invocation("*.ts", "/work", 1000, true, false);
        assert!(invocation.args.contains(&"1001".to_owned()));
    }

    #[test]
    fn the_schema_requires_a_pattern() {
        let json = crate::typebox::to_json_schema(&find_schema());
        let object = json.as_object().expect("an object schema");
        assert_eq!(
            object
                .get("required")
                .and_then(JsonValue::as_array)
                .map(<[JsonValue]>::len),
            Some(1)
        );
    }
}

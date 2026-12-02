// Searching file contents with ripgrep: the tool, its schema, and its streaming parser.
//
// `core/tools/grep.ts`. The search is `rg --json`, and the interesting part is not the spawn but the
// line protocol. `rg` emits one JSON object per line (`begin`, `match`, `context`, `end`); the match
// limit has to cut the child off *while* it is still writing, and the trailing context of the last
// allowed match has to survive that cut. So the parser is a small state machine ([`GrepCollector`])
// holding exactly the original's flags - `limitHit`, `trailingContextEnd`, `matchLimitReached` - and
// the tool above it only moves bytes.
//
// ## Why some helpers live here
//
// A line number is printed with `${n}`, a path is relativised with `node:path.relative`/`basename`, and
// every truncating tool returns a `TruncationResult` as JSON. The original gets those from the language
// and from `node:path`; this crate has no single module for either, so they live beside their first
// user and find and ls import them.
//
// ## What the host supplies
//
// `ensureTool` reads dpi's bin directory, `process.platform`, `DPI_OFFLINE` and the network. Those are a
// [`ToolLocator`]: [`InstalledTools`] resolves what is already installed (bin directory, then `PATH`),
// and [`DownloadingTools`] runs the real `ensure_tool` through a host-supplied transport. The
// resolution rules themselves are `utils/tools_manager.rs`, unchanged.

use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use dpi_agent::{AgentTool, AgentToolResult, ToolFailure};
use dpi_ai_core::content::{TextContent, UserContentBlock};
use dpi_ai_core::{CancelToken, SchemaStrictness};
use dpi_ai_core::{ConstrainedSampling, ConstrainedSamplingConfig, Extra, JsonObject, JsonValue};

use crate::child_process::{ChildStdio, SpawnOptions, spawn_process};
use crate::config::PackageInfo;
use crate::core::tools::tool_definition_wrapper::{ExecutableTool, ToolExecuteFn, ToolInvocation};
use crate::extensions::tool_definition::ToolDefinition;
use crate::path_utils::resolve_to_cwd;
use crate::truncate::{
    DEFAULT_MAX_BYTES, GREP_MAX_LINE_LENGTH, TruncatedBy, TruncationOptions, TruncationResult,
    format_size, truncate_head, truncate_line,
};
use crate::typebox::{Schema, optional, required};
use crate::utils::management_http::ManagementFetch;
use crate::utils::tools_manager::{HostTarget, Tool, command_exists, ensure_tool, get_tool_path};

/// How many matches one call returns before it stops the search.
const DEFAULT_LIMIT: f64 = 100.0;

/// How often a cancellation is looked at while the child runs.
///
/// [`CancelToken`] has no listener registry, so a cancellation can only be observed by polling; 10 ms
/// is the interval `abort.rs` uses for the same reason.
const CANCEL_POLL_INTERVAL: Duration = Duration::from_millis(10);

/// `grepToolSystemPromptContribution.snippet`.
pub const GREP_TOOL_SNIPPET: &str = "Search file contents for patterns (respects .gitignore)";

/// `grepToolSystemPromptContribution.guidelines`, which is empty for this tool.
pub const GREP_TOOL_GUIDELINES: &[&str] = &[];

/// The tool's parameter schema, `grepSchema`.
#[must_use]
pub fn grep_schema() -> Schema {
    Schema::object(vec![
        required(
            "pattern",
            Schema::string().described("Search pattern (regex or literal string)"),
        ),
        optional(
            "path",
            Schema::string().described("Directory or file to search (default: current directory)"),
        ),
        optional(
            "glob",
            Schema::string().described(
                "Filter files by glob pattern relative to path, e.g. 'src/**/*.ts'. Without '/', e.g. '*.ts', it matches file names at any depth",
            ),
        ),
        optional(
            "ignoreCase",
            Schema::boolean().described("Case-insensitive search (default: false)"),
        ),
        optional(
            "literal",
            Schema::boolean()
                .described("Treat pattern as literal string instead of regex (default: false)"),
        ),
        optional(
            "context",
            Schema::number().described("Number of lines to show before and after each match (default: 0)"),
        ),
        optional(
            "limit",
            Schema::number().described("Maximum number of matches to return (default: 100)"),
        ),
    ])
}

/// The description the model reads, with the limits interpolated as the original interpolates them.
#[must_use]
pub fn grep_tool_description() -> String {
    format!(
        "Search file contents for a pattern. Returns matching lines with file paths and line numbers. Respects .gitignore. Output is truncated to {DEFAULT_LIMIT} matches or {}KB (whichever is hit first). Long lines are truncated to {GREP_MAX_LINE_LENGTH} chars.",
        DEFAULT_MAX_BYTES / 1024
    )
}

/// The details grep attaches to a result, `GrepToolDetails`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct GrepToolDetails {
    /// How the output was truncated, when it was.
    pub truncation: Option<TruncationResult>,
    /// The match limit that was reached, when one was.
    pub match_limit_reached: Option<u64>,
    /// Whether long lines were cut.
    pub lines_truncated: bool,
}

impl GrepToolDetails {
    /// The object the tool returns as `details`, or `None` when nothing was truncated.
    #[must_use]
    pub fn to_json(&self) -> Option<JsonValue> {
        if self.truncation.is_none() && self.match_limit_reached.is_none() && !self.lines_truncated
        {
            return None;
        }
        let mut object = JsonObject::new();
        if let Some(limit) = self.match_limit_reached {
            object.insert("matchLimitReached", JsonValue::from(limit));
        }
        if let Some(truncation) = &self.truncation {
            object.insert("truncation", truncation_json(truncation));
        }
        if self.lines_truncated {
            object.insert("linesTruncated", JsonValue::Bool(true));
        }
        Some(JsonValue::Object(object))
    }
}

/// The filesystem question the grep tool asks, `GrepOperations.isDirectory`.
///
/// `Err` means the path could not be inspected, which the original's `fsStat` throw turns into
/// `Path not found: <path>`; the error value is not used.
pub trait GrepOperations: Send + Sync {
    /// Whether `absolute_path` is a directory.
    fn is_directory(&self, absolute_path: &str) -> std::io::Result<bool>;
}

/// The default operations: the local filesystem, as `fsStat` is.
#[derive(Clone, Copy, Debug, Default)]
pub struct LocalGrepOperations;

impl GrepOperations for LocalGrepOperations {
    fn is_directory(&self, absolute_path: &str) -> std::io::Result<bool> {
        std::fs::metadata(absolute_path).map(|metadata| metadata.is_dir())
    }
}

/// How the search tools find the programs they shell out to, `ensureTool`.
///
/// The original reads dpi's configuration and downloads a missing tool; a library owns neither, so the
/// host supplies the answer. [`InstalledTools`] looks at what is installed, [`DownloadingTools`] runs
/// the real download over a host transport.
#[async_trait]
pub trait ToolLocator: Send + Sync {
    /// The path of `tool`, or `None` when it is unavailable.
    async fn locate(&self, tool: Tool) -> Option<String>;
}

/// `ensureTool` without the download: dpi's bin directory, then `PATH`.
///
/// The original attempts a download when neither has the program. That attempt is what
/// [`DownloadingTools`] adds; this locator answers `None`, and the tool reports the same
/// "not available and could not be downloaded" message that a failed download produces.
#[derive(Clone, Debug)]
pub struct InstalledTools {
    /// dpi's bin directory, `getToolsDir()`.
    pub tools_dir: PathBuf,
}

impl InstalledTools {
    /// The locator for this host, whose bin directory comes from the environment.
    #[must_use]
    pub fn host() -> Self {
        Self {
            // `getBinDir`: the managed fd/rg installs live there, not under `tools`.
            tools_dir: PathBuf::from(crate::config::get_bin_dir(&PackageInfo::defaults())),
        }
    }
}

impl Default for InstalledTools {
    fn default() -> Self {
        Self::host()
    }
}

#[async_trait]
impl ToolLocator for InstalledTools {
    async fn locate(&self, tool: Tool) -> Option<String> {
        get_tool_path(tool, &self.tools_dir, &command_exists)
    }
}

/// `ensureTool` with the download, over the transport the host supplies.
///
/// The download runs on a blocking task with its own single-threaded runtime, and that is a real
/// constraint rather than a preference: `utils/tools_manager.rs`'s `ensure_tool` takes a
/// `&dyn ManagementFetch`, and that trait is not `Sync`, so the future it returns is not `Send` and
/// cannot be awaited inside a tool's `execute` (whose future must be `Send` because the agent loop
/// shares it across workers). Driving it on a blocking task keeps the transport's lifetime inside one
/// thread and the tool's `execute` `Send`; the resolution and download rules are the module's, unchanged.
pub struct DownloadingTools {
    /// The HTTP transport `utils/tools_manager.rs` downloads through.
    pub transport: Arc<dyn ManagementFetch + Send + Sync>,
    /// dpi's bin directory, where a downloaded tool is installed.
    pub tools_dir: PathBuf,
    /// The host's platform and architecture, which select a release asset.
    pub target: HostTarget,
    /// Whether downloads are disabled, `DPI_OFFLINE`.
    pub offline: bool,
    /// The user agent the download sends.
    pub user_agent: String,
}

impl std::fmt::Debug for DownloadingTools {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("DownloadingTools")
            .field("tools_dir", &self.tools_dir)
            .field("target", &self.target)
            .field("offline", &self.offline)
            .finish_non_exhaustive()
    }
}

#[async_trait]
impl ToolLocator for DownloadingTools {
    async fn locate(&self, tool: Tool) -> Option<String> {
        // The installed check needs no network, so it stays on this thread.
        if let Some(path) = get_tool_path(tool, &self.tools_dir, &command_exists) {
            return Some(path);
        }
        let transport = Arc::clone(&self.transport);
        let tools_dir = self.tools_dir.clone();
        let target = self.target.clone();
        let offline = self.offline;
        let user_agent = self.user_agent.clone();
        tokio::task::spawn_blocking(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .ok()?;
            runtime.block_on(async move {
                ensure_tool(
                    tool,
                    transport.as_ref(),
                    &tools_dir,
                    &target,
                    offline,
                    &user_agent,
                    command_exists,
                )
                .await
                .ok()
                .map(|ensured| ensured.path)
            })
        })
        .await
        .ok()
        .flatten()
    }
}

/// The tool's options, `GrepToolOptions`.
#[derive(Clone, Default)]
pub struct GrepToolOptions {
    /// Custom filesystem operations. Default: the local filesystem.
    pub operations: Option<Arc<dyn GrepOperations>>,
    /// How `rg` is found. Default: [`InstalledTools::host`].
    pub locator: Option<Arc<dyn ToolLocator>>,
}

/// `createGrepToolDefinition`: the tool as an extension declares it.
#[must_use]
pub fn create_grep_tool_definition(cwd: &str, options: GrepToolOptions) -> ExecutableTool {
    let operations = options
        .operations
        .unwrap_or_else(|| Arc::new(LocalGrepOperations));
    let locator = options
        .locator
        .unwrap_or_else(|| Arc::new(InstalledTools::host()));
    let definition = {
        let mut definition = ToolDefinition::new("grep", grep_tool_description(), grep_schema());
        definition.prompt_snippet = Some(GREP_TOOL_SNIPPET.to_owned());
        // `{ type: "json_schema", strict: "prefer" }`: every built-in tool of the original asks the
        // provider to constrain sampling.
        definition.constrained_sampling = Some(ConstrainedSampling::Config(
            ConstrainedSamplingConfig::JsonSchema {
                strict: SchemaStrictness::Prefer,
                extra: Extra::new(),
            },
        ));
        definition.renderer = Some(Arc::new(crate::core::tools::renderers::grep::GrepRenderers));
        definition
    };
    let cwd = cwd.to_owned();
    let execute: ToolExecuteFn = Arc::new(move |invocation: ToolInvocation| {
        let operations = Arc::clone(&operations);
        let locator = Arc::clone(&locator);
        let cwd = cwd.clone();
        Box::pin(async move {
            run_grep(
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

/// The tool the runtime executes, `createGrepTool`.
#[must_use]
pub fn create_grep_tool(cwd: &str, options: GrepToolOptions) -> Arc<dyn AgentTool> {
    create_grep_tool_definition(cwd, options).into_agent_tool()
}

/// What one grep call needs from its arguments, after the original's defaulting.
#[derive(Clone, Debug, PartialEq)]
pub struct GrepArguments {
    /// The pattern, which the schema requires.
    pub pattern: String,
    /// The directory or file to search, before `resolveToCwd`.
    pub path: Option<String>,
    /// The `--glob` filter.
    pub glob: Option<String>,
    /// `--ignore-case`.
    pub ignore_case: bool,
    /// `--fixed-strings`.
    pub literal: bool,
    /// Lines of context on each side, clamped to `[0, MAX_SAFE_INTEGER]` and floored.
    pub context: f64,
    /// How many matches to return, at least 1.
    pub limit: f64,
}

impl Default for GrepArguments {
    fn default() -> Self {
        Self {
            pattern: String::new(),
            path: None,
            glob: None,
            ignore_case: false,
            literal: false,
            context: 0.0,
            limit: DEFAULT_LIMIT,
        }
    }
}

impl GrepArguments {
    /// Reads the arguments the way the original destructures them.
    ///
    /// The arguments are validated wire input, so a member of the wrong type is treated as absent -
    /// which is what the original's `if (ignoreCase)` and `searchDir || "."` do.
    #[must_use]
    pub fn from_json(arguments: &JsonValue) -> Self {
        Self {
            pattern: argument_str(arguments, "pattern").unwrap_or_default(),
            path: argument_str(arguments, "path").filter(|value| !value.is_empty()),
            glob: argument_str(arguments, "glob").filter(|value| !value.is_empty()),
            ignore_case: argument_truthy(arguments, "ignoreCase"),
            literal: argument_truthy(arguments, "literal"),
            context: {
                let value = argument_number(arguments, "context").unwrap_or(0.0);
                if value > 0.0 {
                    value.floor().min(crate::typebox::MAX_SAFE_INTEGER)
                } else {
                    0.0
                }
            },
            limit: argument_number(arguments, "limit")
                .map(|value| value.floor().max(1.0))
                .unwrap_or(DEFAULT_LIMIT),
        }
    }
}

/// One argument as a string, or `None` when it is absent or not a string.
#[must_use]
pub fn argument_str(arguments: &JsonValue, key: &str) -> Option<String> {
    arguments
        .get(key)
        .and_then(JsonValue::as_str)
        .map(str::to_owned)
}

/// One argument's JavaScript truthiness.
#[must_use]
pub fn argument_truthy(arguments: &JsonValue, key: &str) -> bool {
    match arguments.get(key) {
        None | Some(JsonValue::Null) => false,
        Some(JsonValue::Bool(flag)) => *flag,
        Some(JsonValue::Number(number)) => number.get() != 0.0 && !number.get().is_nan(),
        Some(JsonValue::String(text)) => !text.is_empty(),
        Some(JsonValue::Array(_) | JsonValue::Object(_)) => true,
    }
}

/// One argument as a number, or `None` when it is absent or not a number.
#[must_use]
pub fn argument_number(arguments: &JsonValue, key: &str) -> Option<f64> {
    match arguments.get(key) {
        Some(JsonValue::Number(number)) => Some(number.get()),
        _ => None,
    }
}

/// Runs one grep call, the body of `execute`.
pub async fn run_grep(
    arguments: &JsonValue,
    cwd: &str,
    operations: &dyn GrepOperations,
    locator: &dyn ToolLocator,
    signal: Option<&CancelToken>,
) -> Result<AgentToolResult, ToolFailure> {
    if signal.is_some_and(CancelToken::is_cancelled) {
        return Err(ToolFailure::new("Operation aborted"));
    }
    let args = GrepArguments::from_json(arguments);
    let Some(rg_path) = locator.locate(Tool::Rg).await else {
        return Err(ToolFailure::new(
            "ripgrep (rg) is not available and could not be downloaded",
        ));
    };

    let search_path = resolve_to_cwd(args.path.as_deref().unwrap_or("."), cwd);
    let Ok(is_directory) = operations.is_directory(&search_path) else {
        return Err(ToolFailure::new(format!("Path not found: {search_path}")));
    };

    // `--no-config`: the tool contract (literal, glob, limit, ...) must not depend on ambient user
    // config such as RIPGREP_CONFIG_PATH.
    let mut rg_args: Vec<String> = [
        "--no-config",
        "--json",
        "--line-number",
        "--color=never",
        "--hidden",
    ]
    .iter()
    .map(|argument| (*argument).to_owned())
    .collect();
    if args.ignore_case {
        rg_args.push("--ignore-case".to_owned());
    }
    if args.literal {
        rg_args.push("--fixed-strings".to_owned());
    }
    if let Some(glob) = &args.glob {
        // rg never matches a leading "./" ("./src/*.ts" finds nothing), so drop it; "!" negates.
        rg_args.push("--glob".to_owned());
        rg_args.push(strip_leading_globs(glob));
    }
    if args.context > 0.0 {
        rg_args.push("--context".to_owned());
        rg_args.push(format_js_number(args.context));
    }
    // rg roots --glob at its own cwd, so a directory search runs inside searchPath. It searches "."
    // because rg canonicalizes its cwd: with an absolute path, a symlinked searchPath (macOS /tmp)
    // would no longer lie under the glob root.
    rg_args.push("--".to_owned());
    rg_args.push(args.pattern.clone());
    rg_args.push(if is_directory {
        ".".to_owned()
    } else {
        search_path.clone()
    });

    let spawn_options = SpawnOptions {
        cwd: is_directory.then(|| PathBuf::from(&search_path)),
        stdin: ChildStdio::Null,
        stdout: ChildStdio::Piped,
        stderr: ChildStdio::Piped,
        ..SpawnOptions::default()
    };
    let mut child = spawn_process(&rg_path, &rg_args, &spawn_options)
        .map_err(|error| ToolFailure::new(format!("Failed to run ripgrep: {error}")))?;

    let mut collector = GrepCollector::new(is_directory, &search_path, args.context, args.limit);
    let (line_sender, mut line_receiver) = tokio::sync::mpsc::unbounded_channel::<String>();
    let mut stdout_reader = child
        .stdout
        .take()
        .map(|stdout| tokio::spawn(read_lines(stdout, line_sender)));
    let mut stderr_reader = child.stderr.take().map(|stderr| {
        tokio::spawn(async move {
            let mut bytes = Vec::new();
            let mut stream = stderr;
            let _ = tokio::io::AsyncReadExt::read_to_end(&mut stream, &mut bytes).await;
            String::from_utf8_lossy(&bytes).into_owned()
        })
    });

    let mut aborted = false;
    let mut killed_due_to_limit = false;
    loop {
        if collector.is_done() {
            break;
        }
        if signal.is_some_and(CancelToken::is_cancelled) {
            aborted = true;
            break;
        }
        tokio::select! {
            line = line_receiver.recv() => {
                match line {
                    Some(line) => {
                        collector.handle_line(&line);
                        if collector.is_done() {
                            break;
                        }
                    }
                    None => break,
                }
            }
            () = tokio::time::sleep(CANCEL_POLL_INTERVAL) => {}
        }
    }
    if collector.is_done() || aborted {
        // The original kills the child for the match limit and for an abort alike. The kill is
        // SIGKILL here because the crate has no `libc`, where Node sends SIGTERM; the exit code is
        // ignored in both cases, so only rg's own cleanup differs.
        let _ = child.start_kill();
        killed_due_to_limit = collector.is_done();
    }
    drop(line_receiver);

    let exit_code = child
        .wait()
        .await
        .map_err(|error| ToolFailure::new(format!("Failed to run ripgrep: {error}")))?;
    if let Some(reader) = stdout_reader.take() {
        reader.abort();
    }
    let stderr = match stderr_reader.take() {
        Some(reader) => reader.await.unwrap_or_default(),
        None => String::new(),
    };

    if aborted {
        return Err(ToolFailure::new("Operation aborted"));
    }
    let code = exit_code.code();
    if !killed_due_to_limit && code != Some(0) && code != Some(1) {
        let trimmed = stderr.trim();
        let message = if trimmed.is_empty() {
            format!(
                "ripgrep exited with code {}",
                code.map_or_else(|| "null".to_owned(), |code| code.to_string())
            )
        } else {
            trimmed.to_owned()
        };
        return Err(ToolFailure::new(message));
    }

    if collector.match_count == 0 {
        return Ok(AgentToolResult::text("No matches found"));
    }

    let (text, details) = collector.finish_output();
    Ok(AgentToolResult {
        content: vec![UserContentBlock::Text(TextContent::new(text))],
        details: details.and_then(|details| details.to_json()),
        ..AgentToolResult::default()
    })
}

/// Reads a child's stdout as lines and forwards each one, so the caller may stop reading at any time
/// without losing a partly-read line.
async fn read_lines(
    stdout: tokio::process::ChildStdout,
    sender: tokio::sync::mpsc::UnboundedSender<String>,
) {
    use tokio::io::AsyncBufReadExt;
    let mut lines = tokio::io::BufReader::new(stdout).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        if sender.send(line).is_err() {
            return;
        }
    }
}

/// The parser for ripgrep's JSON line protocol: `rl.on("line", ...)` plus `pushLine`.
///
/// Public so the protocol can be tested without running `rg`: every field the original tracks is
/// here, including the two that only matter at the limit (`limit_hit`, `trailing_context_end`).
#[derive(Clone, Debug)]
pub struct GrepCollector {
    is_directory: bool,
    search_path: String,
    context_value: f64,
    effective_limit: f64,
    /// Matches seen, not lines: a context line never counts.
    pub match_count: usize,
    /// Whether a match after the limit proved that results were cut off.
    pub match_limit_reached: bool,
    /// Whether any line was cut by the per-line length limit.
    pub lines_truncated: bool,
    done: bool,
    output_lines: Vec<String>,
    /// Bytes of the full output, counting a newline after every line.
    output_bytes: i64,
    output_line_count: usize,
    last_file: Option<String>,
    limit_hit: bool,
    trailing_context_end: f64,
}

impl GrepCollector {
    /// A collector for one search.
    #[must_use]
    pub fn new(
        is_directory: bool,
        search_path: &str,
        context_value: f64,
        effective_limit: f64,
    ) -> Self {
        Self {
            is_directory,
            search_path: search_path.to_owned(),
            context_value,
            effective_limit,
            match_count: 0,
            match_limit_reached: false,
            lines_truncated: false,
            done: false,
            output_lines: Vec::new(),
            output_bytes: 0,
            output_line_count: 0,
            last_file: None,
            limit_hit: false,
            trailing_context_end: 0.0,
        }
    }

    /// Whether the search has been cut off and the child should stop.
    #[must_use]
    pub fn is_done(&self) -> bool {
        self.done
    }

    /// The output lines kept so far, before byte truncation.
    #[must_use]
    pub fn output_lines(&self) -> &[String] {
        &self.output_lines
    }

    /// Handles one stdout line, ignoring anything that is not a match or a context event.
    pub fn handle_line(&mut self, line: &str) {
        if self.done || line.trim().is_empty() {
            return;
        }
        let Ok(event) = JsonValue::parse(line) else {
            return;
        };
        let event_type = event.get("type").and_then(JsonValue::as_str);
        let is_match = event_type == Some("match");
        if !is_match && event_type != Some("context") {
            return;
        }
        let Some(data) = event.get("data") else {
            return;
        };
        let file_path = decode_rg_text(data.get("path"));
        let Some(line_number) = argument_number(data, "line_number") else {
            return;
        };
        if file_path.is_empty() {
            return;
        }
        let line_text = decode_rg_text(data.get("lines"));
        if !self.limit_hit {
            self.push_line(&file_path, line_number, &line_text, is_match);
            if !is_match {
                return;
            }
            self.match_count += 1;
            if self.match_count as f64 >= self.effective_limit {
                self.limit_hit = true;
                self.trailing_context_end = line_number + self.context_value;
            }
            return;
        }
        let in_window = self.last_file.as_deref() == Some(file_path.as_str())
            && line_number <= self.trailing_context_end;
        // A match inside the last match's trailing context is shown as context.
        if in_window {
            self.push_line(&file_path, line_number, &line_text, false);
        }
        // Only another match proves that the limit cut results off.
        if is_match {
            self.match_limit_reached = true;
        }
        if self.match_limit_reached && !(in_window && line_number < self.trailing_context_end) {
            self.done = true;
        }
    }

    /// Appends one output line, counting bytes even past the cap, as the original does.
    fn push_line(&mut self, file_path: &str, line_number: f64, line_text: &str, is_match: bool) {
        self.last_file = Some(file_path.to_owned());
        let relative_path = self.format_path(file_path);
        // Strip only the line terminator: a lone CR inside a line is content, as in the read tool.
        let sanitized = strip_line_terminator(line_text);
        let truncated = truncate_line(&sanitized, GREP_MAX_LINE_LENGTH);
        if truncated.was_truncated {
            self.lines_truncated = true;
        }
        let number = format_js_number(line_number);
        let line = if is_match {
            format!("{relative_path}:{number}: {}", truncated.text)
        } else {
            format!("{relative_path}-{number}- {}", truncated.text)
        };
        // Byte truncation below drops everything past the cap, so keep counting but stop storing.
        if self.output_bytes - 1 <= DEFAULT_MAX_BYTES as i64 {
            self.output_lines.push(line.clone());
        }
        self.output_bytes += line.len() as i64 + 1;
        self.output_line_count += 1;
    }

    /// `formatPath`: relative to the search root for a directory search, else the basename.
    fn format_path(&self, file_path: &str) -> String {
        if self.is_directory {
            // `path.resolve(searchPath, filePath)`: an absolute filePath wins, a relative one is joined.
            let resolved = if Path::new(file_path).is_absolute() {
                resolve_lexically(file_path)
            } else {
                resolve_lexically(&format!("{}/{file_path}", self.search_path))
            };
            let relative = relative_path(&self.search_path, &resolved);
            if !relative.is_empty() && !relative.starts_with("..") {
                return relative.replace('\\', "/");
            }
        }
        path_basename(file_path)
    }

    /// The result text and details: `truncateHead` plus the notices.
    fn finish_output(&self) -> (String, Option<GrepToolDetails>) {
        let raw_output = self.output_lines.join("\n");
        // There is no line limit here because the match limit already capped rows.
        let mut truncation = truncate_head(
            &raw_output,
            TruncationOptions {
                max_lines: Some(usize::MAX),
                max_bytes: None,
            },
        );
        truncation.total_lines = self.output_line_count;
        truncation.total_bytes = (self.output_bytes - 1).max(0) as usize;
        let mut output = truncation.content.clone();
        let mut details = GrepToolDetails::default();
        let mut notices: Vec<String> = Vec::new();
        if self.match_limit_reached {
            let limit = format_js_number(self.effective_limit);
            notices.push(format!(
                "{limit} matches limit reached. Use limit={} for more, or refine pattern",
                format_js_number(self.effective_limit * 2.0)
            ));
            details.match_limit_reached = Some(self.effective_limit as u64);
        }
        if truncation.truncated {
            notices.push(format!("{} limit reached", format_size(DEFAULT_MAX_BYTES)));
            details.truncation = Some(truncation);
        }
        if self.lines_truncated {
            notices.push(format!(
                "Some lines truncated to {GREP_MAX_LINE_LENGTH} chars. Use read tool to see full lines"
            ));
            details.lines_truncated = true;
        }
        if !notices.is_empty() {
            output.push_str(&format!("\n\n[{}]", notices.join(". ")));
        }
        (output, Some(details))
    }
}

/// `decodeRgText`: the `text` member, else the base64 `bytes` member, else empty.
#[must_use]
pub fn decode_rg_text(data: Option<&JsonValue>) -> String {
    let Some(data) = data else {
        return String::new();
    };
    if let Some(text) = data.get("text").and_then(JsonValue::as_str) {
        return text.to_owned();
    }
    if let Some(bytes) = data.get("bytes").and_then(JsonValue::as_str) {
        return String::from_utf8_lossy(&decode_base64(bytes)).into_owned();
    }
    String::new()
}

/// `Buffer.from(value, "base64").toString("utf-8")`.
///
/// Node's decoder never fails: it ignores characters outside the alphabet (accepting both the standard
/// and the URL-safe one) and a remainder that is not a whole four-character group contributes what it
/// can. That tolerance is why this is not `base64::engine::decode`.
#[must_use]
pub fn decode_base64(value: &str) -> Vec<u8> {
    let mut bytes = Vec::new();
    let mut accumulator: u32 = 0;
    let mut bits = 0u32;
    for character in value.chars() {
        let digit = match character {
            'A'..='Z' => character as u32 - 'A' as u32,
            'a'..='z' => character as u32 - 'a' as u32 + 26,
            '0'..='9' => character as u32 - '0' as u32 + 52,
            '+' | '-' => 62,
            '/' | '_' => 63,
            _ => continue,
        };
        accumulator = (accumulator << 6) | digit;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            bytes.push((accumulator >> bits) as u8);
            accumulator &= (1 << bits) - 1;
        }
    }
    bytes
}

/// `text.replace(/\r?\n?$/, "")`: at most one line terminator is removed.
#[must_use]
pub fn strip_line_terminator(text: &str) -> String {
    if let Some(stripped) = text.strip_suffix("\r\n") {
        return stripped.to_owned();
    }
    if let Some(stripped) = text.strip_suffix('\n') {
        return stripped.to_owned();
    }
    if let Some(stripped) = text.strip_suffix('\r') {
        return stripped.to_owned();
    }
    text.to_owned()
}

/// `glob.replace(/^(!?)(?:\.\/)+/, "$1")`: keep a leading negation, drop leading `./` runs.
#[must_use]
pub fn strip_leading_globs(glob: &str) -> String {
    let (negation, rest) = match glob.strip_prefix('!') {
        Some(rest) => ("!", rest),
        None => ("", glob),
    };
    let mut remainder = rest;
    while let Some(stripped) = remainder.strip_prefix("./") {
        remainder = stripped;
    }
    format!("{negation}{remainder}")
}

/// `${number}`: an integral value has no fractional part, and the non-finite spellings are JS's.
#[must_use]
pub fn format_js_number(value: f64) -> String {
    if value.is_nan() {
        return "NaN".to_owned();
    }
    if value.is_infinite() {
        return if value > 0.0 { "Infinity" } else { "-Infinity" }.to_owned();
    }
    if value.fract() == 0.0 && value.abs() < 1e21 {
        return format!("{}", value as i64);
    }
    format!("{value}")
}

/// The JSON shape of a [`TruncationResult`], which every tool that truncates returns as details.
///
/// The member names are the original's `TruncationResult`, spread into the details object rather than
/// renamed, so every field is written and `truncatedBy` is `null` when nothing was cut.
#[must_use]
pub fn truncation_json(result: &TruncationResult) -> JsonValue {
    let mut object = JsonObject::new();
    object.insert("content", JsonValue::from(result.content.clone()));
    object.insert("truncated", JsonValue::Bool(result.truncated));
    object.insert(
        "truncatedBy",
        match result.truncated_by {
            Some(TruncatedBy::Lines) => JsonValue::from("lines"),
            Some(TruncatedBy::Bytes) => JsonValue::from("bytes"),
            None => JsonValue::Null,
        },
    );
    object.insert("totalLines", JsonValue::from(result.total_lines as u64));
    object.insert("totalBytes", JsonValue::from(result.total_bytes as u64));
    object.insert("outputLines", JsonValue::from(result.output_lines as u64));
    object.insert("outputBytes", JsonValue::from(result.output_bytes as u64));
    object.insert("lastLinePartial", JsonValue::Bool(result.last_line_partial));
    object.insert(
        "firstLineExceedsLimit",
        JsonValue::Bool(result.first_line_exceeds_limit),
    );
    object.insert("maxLines", JsonValue::from(result.max_lines as u64));
    object.insert("maxBytes", JsonValue::from(result.max_bytes as u64));
    JsonValue::Object(object)
}

/// `node:path.resolve`'s lexical fold: relative paths are resolved against the process's cwd.
#[must_use]
pub fn resolve_lexically(path: &str) -> String {
    let path = Path::new(path);
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        match std::env::current_dir() {
            Ok(cwd) => cwd.join(path),
            Err(_) => path.to_path_buf(),
        }
    };
    let mut out = PathBuf::new();
    for component in absolute.components() {
        match component {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out.to_string_lossy().into_owned()
}

/// `node:path.relative`: the path from `from` to `to`, both resolved first.
#[must_use]
pub fn relative_path(from: &str, to: &str) -> String {
    let from = resolve_lexically(from);
    let to = resolve_lexically(to);
    let from_parts: Vec<&str> = from.split('/').filter(|part| !part.is_empty()).collect();
    let to_parts: Vec<&str> = to.split('/').filter(|part| !part.is_empty()).collect();
    let mut common = 0;
    while common < from_parts.len()
        && common < to_parts.len()
        && from_parts[common] == to_parts[common]
    {
        common += 1;
    }
    // One `..` per segment the target is above the source, then the target's own remainder.
    let mut parts: Vec<&str> = vec![".."; from_parts.len() - common];
    parts.extend_from_slice(&to_parts[common..]);
    parts.join("/")
}

/// `node:path.basename`, which drops trailing separators before taking the last segment.
#[must_use]
pub fn path_basename(path: &str) -> String {
    let trimmed = path.trim_end_matches('/');
    match trimmed.rsplit('/').next() {
        Some(name) => name.to_owned(),
        None => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(kind: &str, path: &str, line: u64, text: &str) -> String {
        format!(
            r#"{{"type":"{kind}","data":{{"path":{{"text":"{path}"}},"lines":{{"text":"{text}\n"}},"line_number":{line}}}}}"#
        )
    }

    fn collector(limit: f64, context: f64) -> GrepCollector {
        GrepCollector::new(true, "/work", context, limit)
    }

    #[test]
    fn a_match_line_is_formatted_with_a_colon_and_a_context_line_with_a_dash() {
        let mut state = collector(100.0, 0.0);
        state.handle_line(&event("match", "./src/a.ts", 7, "let x = 1;"));
        state.handle_line(&event("context", "./src/a.ts", 8, "let y = 2;"));
        assert_eq!(
            state.output_lines(),
            ["src/a.ts:7: let x = 1;", "src/a.ts-8- let y = 2;"]
        );
        assert_eq!(state.match_count, 1, "a context line is not a match");
    }

    #[test]
    fn the_search_root_is_stripped_and_a_path_outside_it_falls_back_to_the_basename() {
        let mut state = collector(100.0, 0.0);
        state.handle_line(&event("match", "./src/deep/a.ts", 1, "x"));
        state.handle_line(&event("match", "/etc/passwd", 2, "y"));
        assert_eq!(state.output_lines()[0], "src/deep/a.ts:1: x");
        assert_eq!(state.output_lines()[1], "passwd:2: y");
    }

    #[test]
    fn a_file_search_prints_only_the_basename() {
        let mut state = GrepCollector::new(false, "/work/a.txt", 0.0, 100.0);
        state.handle_line(&event("match", "/work/a.txt", 3, "x"));
        assert_eq!(state.output_lines(), ["a.txt:3: x"]);
    }

    #[test]
    fn non_matching_events_and_broken_json_are_ignored() {
        let mut state = collector(100.0, 0.0);
        state.handle_line(r#"{"type":"begin","data":{"path":{"text":"./a.ts"}}}"#);
        state.handle_line("not json at all");
        state.handle_line("");
        state.handle_line("   ");
        assert!(state.output_lines().is_empty());
        assert_eq!(state.match_count, 0);
    }

    #[test]
    fn the_match_limit_keeps_the_trailing_context_of_the_last_allowed_match() {
        // Limit 2 with one line of context: matches at 10 and 20, then context at 21 (kept, inside the
        // window), a match at 30 (proves the cut) and its context at 31 (outside the window).
        let mut state = collector(2.0, 1.0);
        state.handle_line(&event("match", "./a.ts", 10, "one"));
        state.handle_line(&event("context", "./a.ts", 11, "after one"));
        state.handle_line(&event("match", "./a.ts", 20, "two"));
        assert!(
            !state.is_done(),
            "the limit alone does not finish the search"
        );
        state.handle_line(&event("context", "./a.ts", 21, "after two"));
        assert!(!state.is_done());
        state.handle_line(&event("match", "./a.ts", 30, "three"));
        assert_eq!(
            state.match_count, 2,
            "a match past the limit is not counted"
        );
        assert!(state.match_limit_reached);
        assert!(state.is_done());
        assert!(
            !state
                .output_lines()
                .iter()
                .any(|line| line.contains("three"))
        );
        assert!(
            state
                .output_lines()
                .iter()
                .any(|line| line.contains("after two"))
        );
    }

    #[test]
    fn exactly_the_limit_reports_no_limit_notice() {
        // Two matches and then the stream ends: nothing proves there was another one.
        let mut state = collector(2.0, 0.0);
        state.handle_line(&event("match", "./a.ts", 1, "one"));
        state.handle_line(&event("match", "./a.ts", 2, "two"));
        let (text, details) = state.finish_output();
        assert!(!state.match_limit_reached);
        assert_eq!(text, "a.ts:1: one\na.ts:2: two");
        assert_eq!(details.expect("details").match_limit_reached, None);
        assert!(!state.is_done(), "nothing proved the results were cut");
    }

    #[test]
    fn a_long_line_is_cut_and_reported() {
        let mut state = collector(100.0, 0.0);
        let long = "x".repeat(GREP_MAX_LINE_LENGTH + 10);
        state.handle_line(&event("match", "./a.ts", 1, &long));
        assert!(state.lines_truncated);
        let (text, details) = state.finish_output();
        assert!(text.contains("... [truncated]"));
        assert!(text.ends_with(&format!(
            "[Some lines truncated to {GREP_MAX_LINE_LENGTH} chars. Use read tool to see full lines]"
        )));
        assert!(details.expect("details").lines_truncated);
    }

    #[test]
    fn the_details_carry_the_byte_truncation_when_the_cap_is_passed() {
        let mut state = collector(1_000_000.0, 0.0);
        let line = "y".repeat(1_000);
        for index in 0..200 {
            state.handle_line(&event("match", "./a.ts", index + 1, &line));
        }
        let (text, details) = state.finish_output();
        let truncation = details
            .expect("details")
            .truncation
            .expect("the byte cap was passed");
        assert!(truncation.truncated);
        assert_eq!(truncation.total_lines, 200);
        assert_eq!(truncation.total_bytes, state.output_bytes as usize - 1);
        // The notices are joined with `. `, so the byte limit is the first of two here: every stored
        // line was longer than the per-line cap, so the line notice follows it.
        assert!(
            text.contains("[50.0KB limit reached. Some lines truncated"),
            "the notice block names the byte limit, got {}",
            &text[text.len().saturating_sub(80)..]
        );
    }

    #[test]
    fn both_notices_are_joined_with_a_period() {
        let mut state = collector(1.0, 0.0);
        let long = "z".repeat(GREP_MAX_LINE_LENGTH + 1);
        state.handle_line(&event("match", "./a.ts", 1, &long));
        state.handle_line(&event("match", "./a.ts", 2, "second"));
        let (text, _) = state.finish_output();
        let notice = text.rsplit_once("\n\n[").expect("a notice block").1;
        assert!(
            notice.contains("1 matches limit reached. Use limit=2 for more, or refine pattern")
        );
        assert!(notice.contains(". Some lines truncated"));
    }

    #[test]
    fn rg_bytes_are_decoded_as_utf8() {
        let data = JsonValue::parse(r#"{"bytes":"Zm9vIGJhcg=="}"#).expect("valid json");
        assert_eq!(decode_rg_text(Some(&data)), "foo bar");
        let text = JsonValue::parse(r#"{"text":"plain"}"#).expect("valid json");
        assert_eq!(decode_rg_text(Some(&text)), "plain");
        assert_eq!(decode_rg_text(None), "");
    }

    #[test]
    fn base64_decoding_is_as_tolerant_as_buffers() {
        // `Buffer.from` ignores characters outside the alphabet; the URL-safe ones are accepted.
        assert_eq!(decode_base64("Zm9v\nYmFy"), b"foobar");
        // Verified against `Buffer.from("Zm9v-YmFy", "base64")`: `-` is a URL-safe `+`, so the group
        // decodes as six bytes rather than two four-byte runs.
        assert_eq!(decode_base64("Zm9v-YmFy"), [102, 111, 111, 249, 137, 133]);
        assert_eq!(decode_base64("!!!"), b"");
    }

    #[test]
    fn a_leading_negation_and_dot_slashes_are_handled() {
        assert_eq!(strip_leading_globs("./src/*.ts"), "src/*.ts");
        assert_eq!(strip_leading_globs("!././src/*.ts"), "!src/*.ts");
        assert_eq!(strip_leading_globs("*.ts"), "*.ts");
    }

    #[test]
    fn a_line_terminator_is_stripped_once() {
        assert_eq!(strip_line_terminator("a\r\n"), "a");
        assert_eq!(strip_line_terminator("a\n"), "a");
        assert_eq!(strip_line_terminator("a\r"), "a");
        assert_eq!(strip_line_terminator("a\n\n"), "a\n");
        assert_eq!(strip_line_terminator("a\rb"), "a\rb");
    }

    #[test]
    fn line_numbers_print_without_a_fraction() {
        assert_eq!(format_js_number(7.0), "7");
        assert_eq!(format_js_number(0.0), "0");
        assert_eq!(format_js_number(-1.0), "-1");
        assert_eq!(format_js_number(f64::NAN), "NaN");
    }

    #[test]
    fn arguments_default_the_way_the_original_destructures_them() {
        let arguments = JsonValue::parse(r#"{"pattern":"x"}"#).expect("valid json");
        let args = GrepArguments::from_json(&arguments);
        assert_eq!(args.pattern, "x");
        assert_eq!(args.limit, 100.0);
        assert_eq!(args.context, 0.0);
        assert!(!args.ignore_case);

        let arguments = JsonValue::parse(
            r#"{"pattern":"x","path":"","glob":"a","ignoreCase":true,"literal":1,"context":2.9,"limit":0}"#,
        )
        .expect("valid json");
        let args = GrepArguments::from_json(&arguments);
        assert_eq!(args.path, None, "an empty path falls back to the cwd");
        assert_eq!(args.glob.as_deref(), Some("a"));
        assert!(args.ignore_case);
        assert!(args.literal, "a non-zero number is truthy");
        assert_eq!(args.context, 2.0, "context is floored");
        assert_eq!(args.limit, 1.0, "a limit below one means one");
    }

    #[test]
    fn a_base64_match_line_from_ripgrep_is_read_as_text() {
        let mut state = collector(100.0, 0.0);
        // Non-UTF-8 bytes arrive base64-encoded in `bytes`; they are shown lossily, as `Buffer` does.
        state.handle_line(
            r#"{"type":"match","data":{"path":{"text":"./a.ts"},"lines":{"bytes":"/+0="},"line_number":1}}"#,
        );
        assert_eq!(state.output_lines(), ["a.ts:1: \u{FFFD}\u{FFFD}"]);
    }

    #[test]
    fn the_schema_declares_one_required_member_and_six_optional_ones() {
        let json = crate::typebox::to_json_schema(&grep_schema());
        let object = json.as_object().expect("an object schema");
        assert_eq!(
            object
                .get("required")
                .and_then(JsonValue::as_array)
                .map(<[JsonValue]>::len),
            Some(1)
        );
        let properties = object
            .get("properties")
            .and_then(JsonValue::as_object)
            .expect("properties");
        assert_eq!(properties.len(), 7);
        assert!(properties.contains_key("pattern"));
    }
}

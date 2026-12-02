// The bash tool (and the shell-tool factory the PowerShell tool shares): run a command, stream its
// output, and report it truncated to the two limits.
//
// `core/tools/bash.ts` (496 lines). The tool's shape is a factory: [`create_shell_tool_definition`]
// builds a command-running tool from a [`ShellToolConfig`], and `bash` is one instance of it. The
// PowerShell tool is the same factory with a different shell, which is why the factory is public.
//
// ## The pieces that are not obvious
//
//   * **Output is accumulated, not buffered.** [`OutputAccumulator`] keeps a rolling tail and writes
//     the full output to a temp file once it outgrows the limits, so a command that prints a gigabyte
//     does not cost a gigabyte of memory. Updates to the UI are throttled to
//     [`BASH_UPDATE_THROTTLE_MS`], and the throttle is applied where the original's timer would fire.
//   * **A timeout kills the process group, also after the shell exited.** A shell that exits while a
//     background child keeps the inherited pipe open would otherwise look like a hang, and on Unix the
//     group kill still reaches that child (#11613). The timeout message therefore carries two facts
//     when both are known: that it timed out, and what the shell itself returned.
//   * **Cancellation kills the group too**, and the reply says `Command aborted` with whatever output
//     had arrived, so the model sees how far the command got.
//   * **`structuredContent.output` is a separate limit.** Codemode callers receive up to 1 MB of the
//     full output, not the display tail.
//
// ## What is not ported
//
// `createShellRenderers` from `renderers/bash.ts` is the TUI's, and the crate's [`ToolDefinition`]
// takes a renderer trait object instead; [`BASH_UPDATE_THROTTLE_MS`] is the one constant this module
// needs from that file and is restated here with its source. `BashRenderState` is kept because it is
// part of this module's exported surface, though nothing here reads it.
//
// ## Why the spawn is built here
//
// `crate::child_process::spawn_process` has no process-group option, and the tool needs one: both the
// timeout and a cancellation kill the *group* (`kill_process_tree` signals `-pid`), which only reaches
// descendants when the shell is a group leader. So the command is built with `tokio::process::Command`
// here; everything else - the shell resolution, the environment, the tree kill, the pid tracking - is
// the ported `shell.rs`.

use std::collections::BTreeMap;
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use dpi_agent::{AgentToolResult, ToolFailure};
use dpi_ai_core::{
    CancelToken, ConstrainedSampling, ConstrainedSamplingConfig, Extra, JsNumber, JsonObject,
    JsonValue, SchemaStrictness,
};
use tokio::io::AsyncWriteExt as _;

use crate::core::tools::tool_definition_wrapper::{ExecutableTool, ToolExecuteFn, ToolInvocation};
use crate::extensions::tool_definition::ToolDefinition;
use crate::output_accumulator::{
    OutputAccumulator, OutputAccumulatorOptions, OutputSnapshot, SnapshotOptions,
};
use crate::shell::{
    CommandTransport, ShellConfig, get_shell_config, get_shell_env, kill_process_tree,
    track_detached_child_pid, untrack_detached_child_pid,
};
use crate::truncate::{DEFAULT_MAX_BYTES, DEFAULT_MAX_LINES, format_size};
use crate::typebox::{Schema, optional, required};

/// The largest timeout `setTimeout` accepts, and what this tool accepts.
const MAX_TIMEOUT_MS: f64 = 2_147_483_647.0;

/// The limit on `structuredContent.output`, which programmatic callers such as codemode scripts get.
const STRUCTURED_OUTPUT_MAX_BYTES: usize = 1024 * 1024;

/// How long the tool waits between output updates to the UI, `BASH_UPDATE_THROTTLE_MS` in
/// `renderers/bash.ts`.
pub const BASH_UPDATE_THROTTLE_MS: u64 = 100;

/// How often a cancellation and the update throttle are looked at while a command runs.
///
/// [`CancelToken`] has no waker, so both are observed by polling; 10 ms is the interval `abort.rs` uses
/// for the same reason and is well below the 100 ms update throttle.
const POLL_INTERVAL: Duration = Duration::from_millis(10);

/// `bashToolSystemPromptContribution.snippet`.
pub const BASH_TOOL_SNIPPET: &str = "Execute bash commands (ls, grep, find, etc.)";

/// `bashToolSystemPromptContribution.guidelines`.
pub const BASH_TOOL_GUIDELINES: [&str; 1] =
    ["You can inspect DPI_* environment variables for current model and session details."];

/// The tool's parameter schema, `bashSchema`.
#[must_use]
pub fn bash_schema() -> Schema {
    Schema::object(vec![
        required(
            "command",
            Schema::string().described("Shell command to execute"),
        ),
        optional(
            "timeout",
            Schema::number().described("Timeout in seconds (optional, no default timeout)"),
        ),
    ])
}

/// The result a programmatic caller receives, `bashOutputSchema`.
///
/// `output` is not limited the way the model-facing output is: the caller decides how much of it
/// reaches the model.
#[must_use]
pub fn bash_output_schema() -> Schema {
    Schema::object(vec![
        required(
            "output",
            Schema::string().described("Combined stdout and stderr, possibly truncated"),
        ),
        required("truncated", Schema::boolean()),
        optional(
            "full_output_path",
            Schema::string().described("Full output, when truncated"),
        ),
        optional(
            "full_output_error",
            Schema::string().described(
                "Why the full output could not be saved, when truncated and saving failed",
            ),
        ),
        required("exit_code", Schema::number()),
        required("wall_time_seconds", Schema::number()),
    ])
}

/// What the bash tool reports as its details, `BashToolDetails`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BashToolDetails {
    /// How the output was truncated, when it was.
    pub truncation: Option<crate::truncate::TruncationResult>,
    /// Where the full output was saved, when it was.
    pub full_output_path: Option<String>,
    /// Why the full output could not be saved, when it could not.
    pub full_output_error: Option<String>,
}

impl BashToolDetails {
    /// The object the tool returns as `details`, or `None` when there is nothing to report.
    #[must_use]
    pub fn to_json(&self) -> Option<JsonValue> {
        if self.truncation.is_none()
            && self.full_output_path.is_none()
            && self.full_output_error.is_none()
        {
            return None;
        }
        let mut object = JsonObject::new();
        if let Some(truncation) = &self.truncation {
            object.insert(
                "truncation",
                crate::core::tools::read::truncation_to_json(truncation),
            );
        }
        if let Some(path) = &self.full_output_path {
            object.insert("fullOutputPath", path.clone());
        }
        if let Some(error) = &self.full_output_error {
            object.insert("fullOutputError", error.clone());
        }
        Some(JsonValue::Object(object))
    }

    /// The details with a snapshot's full-output file folded in, `outputFileDetails`.
    fn with_output_file(mut self, snapshot: &OutputSnapshot) -> Self {
        if let Some(file) = &snapshot.full_output_file {
            match file {
                crate::output_files::OutputFileResult::Saved { path } => {
                    self.full_output_path = Some(path.to_string_lossy().into_owned());
                }
                crate::output_files::OutputFileResult::Failed { error } => {
                    self.full_output_error = Some(error.clone());
                }
            }
        }
        self
    }
}

/// Why a command could not be run, `ShellTimeoutError` and the two plain failures.
#[derive(Clone, Debug, PartialEq)]
pub enum ExecError {
    /// The caller cancelled while the command was running.
    Aborted,
    /// The command did not finish before its timeout.
    TimedOut {
        /// The timeout that was asked for, in seconds.
        timeout: f64,
        /// The shell's own result when it exited before the deadline, which is #11613's case: the
        /// tool was still waiting only because background processes kept writing to the pipes.
        shell_exit: Option<ShellExitInfo>,
    },
    /// The command could not be started, or the working directory does not exist.
    Failed {
        /// The message the tool reports.
        message: String,
    },
}

/// A shell that exited before its command's deadline, and how long it ran.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ShellExitInfo {
    /// What the shell returned, by the standard shell convention for a signal death.
    pub exit_code: i32,
    /// Seconds it ran, rounded to a tenth the way the original rounds.
    pub after_seconds: i32,
}

/// Pluggable command execution, `BashOperations`.
///
/// The original's comments say to override this to delegate to a remote system; the trait is that
/// seam, and [`LocalShellOperations`] is the default.
#[async_trait]
pub trait BashOperations: Send + Sync {
    /// Runs `command` in `cwd`, streaming its combined output to `on_data`.
    ///
    /// `timeout` is in **seconds**, as the tool's argument is; an implementation is expected to report
    /// a timeout as [`ExecError::TimedOut`] so the tool's message keeps its shape.
    async fn exec(
        &self,
        command: &str,
        cwd: &str,
        options: ExecOptions<'_>,
    ) -> Result<i32, ExecError>;
}

/// What one `exec` is told, `BashOperations.exec`'s options.
pub struct ExecOptions<'a> {
    /// Receives each chunk of stdout and stderr, in arrival order.
    pub on_data: &'a mut (dyn FnMut(&[u8]) + Send),
    /// Cancellation.
    pub signal: CancelToken,
    /// Timeout in seconds.
    pub timeout: Option<f64>,
    /// The environment, or the shell's default when absent.
    pub env: Option<BTreeMap<String, String>>,
}

/// The local shell, `createLocalShellOperations`'s result.
pub struct LocalShellOperations {
    /// The shell's name, which only appears in the error for a missing working directory.
    shell_name: String,
    /// Resolves the shell configuration, called per command so a changed setting takes effect.
    resolve_shell_config:
        Arc<dyn Fn() -> Result<ShellConfig, crate::shell::ShellError> + Send + Sync>,
}

impl std::fmt::Debug for LocalShellOperations {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("LocalShellOperations")
            .field("shell_name", &self.shell_name)
            .finish_non_exhaustive()
    }
}

/// The timeout in milliseconds, `resolveTimeoutMs`.
///
/// `None` when no timeout was asked for; an error for a value `setTimeout` would not accept, which the
/// tool reports as `Invalid timeout: ...`.
pub fn resolve_timeout_ms(timeout: Option<f64>) -> Result<Option<f64>, String> {
    let Some(timeout) = timeout else {
        return Ok(None);
    };
    if !timeout.is_finite() || timeout <= 0.0 {
        return Err("Invalid timeout: must be a finite number of seconds".to_owned());
    }
    let timeout_ms = timeout * 1000.0;
    if timeout_ms > MAX_TIMEOUT_MS {
        return Err(format!(
            "Invalid timeout: maximum is {} seconds",
            JsNumber::new(MAX_TIMEOUT_MS / 1000.0).to_json_text()
        ));
    }
    Ok(Some(timeout_ms))
}

impl LocalShellOperations {
    /// Operations for a named shell that resolves its configuration per command.
    #[must_use]
    pub fn new(
        shell_name: impl Into<String>,
        resolve_shell_config: Arc<
            dyn Fn() -> Result<ShellConfig, crate::shell::ShellError> + Send + Sync,
        >,
    ) -> Self {
        Self {
            shell_name: shell_name.into(),
            resolve_shell_config,
        }
    }
}

#[async_trait]
impl BashOperations for LocalShellOperations {
    async fn exec(
        &self,
        command: &str,
        cwd: &str,
        options: ExecOptions<'_>,
    ) -> Result<i32, ExecError> {
        let ExecOptions {
            on_data,
            signal,
            timeout,
            env,
        } = options;
        let timeout_ms =
            resolve_timeout_ms(timeout).map_err(|message| ExecError::Failed { message })?;
        if signal.is_cancelled() {
            return Err(ExecError::Aborted);
        }
        let shell_config = (self.resolve_shell_config)().map_err(|error| ExecError::Failed {
            message: error.to_string(),
        })?;
        if !Path::new(cwd).exists() {
            return Err(ExecError::Failed {
                message: format!(
                    "Working directory does not exist: {cwd}\nCannot execute {} commands.",
                    self.shell_name
                ),
            });
        }

        let from_stdin = shell_config.command_transport == CommandTransport::Stdin;
        let mut process = tokio::process::Command::new(&shell_config.shell);
        process.args(&shell_config.args);
        if !from_stdin {
            process.arg(command);
        }
        process
            .current_dir(cwd)
            // `detached: process.platform !== "win32"`, which makes the shell a group leader so a
            // timeout or a cancellation can kill the whole tree through `kill_process_tree`.
            .process_group(0)
            .envs(env.unwrap_or_else(default_shell_env))
            .stdin(if from_stdin {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = process.spawn().map_err(|error| ExecError::Failed {
            message: error.to_string(),
        })?;
        let pid = child.id();
        if let Some(pid) = pid {
            track_detached_child_pid(pid);
        }
        if from_stdin {
            if let Some(mut stdin) = child.stdin.take() {
                let command = command.to_owned();
                // The original attaches an error handler that ignores a write to a closed stdin, then
                // ends the stream. A short command may close it before the write lands.
                tokio::spawn(async move {
                    let _ = stdin.write_all(command.as_bytes()).await;
                    let _ = stdin.shutdown().await;
                });
            }
        }

        let started_at = Instant::now();
        let deadline =
            timeout_ms.map(|ms| started_at + Duration::from_micros((ms * 1000.0) as u64));
        let mut shell_exited_after: Option<Duration> = None;

        let (sender, mut events) = tokio::sync::mpsc::unbounded_channel::<StreamEvent>();
        for source in [
            child
                .stdout
                .take()
                .map(|stream| Box::new(stream) as Box<dyn tokio::io::AsyncRead + Unpin + Send>),
            child
                .stderr
                .take()
                .map(|stream| Box::new(stream) as Box<dyn tokio::io::AsyncRead + Unpin + Send>),
        ]
        .into_iter()
        {
            let Some(mut source) = source else { continue };
            let sender = sender.clone();
            tokio::spawn(async move {
                let mut buffer = [0u8; 8192];
                loop {
                    match tokio::io::AsyncReadExt::read(&mut source, &mut buffer).await {
                        Ok(0) | Err(_) => break,
                        Ok(count) => {
                            if sender
                                .send(StreamEvent::Chunk(buffer[..count].to_vec()))
                                .is_err()
                            {
                                return;
                            }
                        }
                    }
                }
            });
        }
        drop(sender);

        let mut exit_status: Option<std::process::ExitStatus> = None;
        let mut timed_out = false;
        let mut aborted = false;
        loop {
            if exit_status.is_some() {
                // Everything the pipes will deliver has arrived once the readers exit; the loop ends
                // when the channel closes.
                match events.recv().await {
                    Some(StreamEvent::Chunk(bytes)) => on_data(&bytes),
                    None => break,
                }
                continue;
            }
            let poll = tokio::time::sleep(POLL_INTERVAL);
            tokio::select! {
                status = child.wait() => {
                    let status = status.map_err(|error| ExecError::Failed { message: error.to_string() })?;
                    shell_exited_after = Some(started_at.elapsed());
                    exit_status = Some(status);
                }
                event = events.recv() => {
                    match event {
                        Some(StreamEvent::Chunk(bytes)) => on_data(&bytes),
                        None => {}
                    }
                }
                () = poll => {
                    if signal.is_cancelled() {
                        aborted = true;
                        break;
                    }
                    if let Some(deadline) = deadline {
                        if Instant::now() >= deadline {
                            timed_out = true;
                            break;
                        }
                    }
                }
            }
        }

        if aborted || timed_out {
            if let Some(pid) = pid {
                kill_process_tree(pid);
            }
            // Drain what the killed process had already written.
            while let Ok(StreamEvent::Chunk(bytes)) = events.try_recv() {
                on_data(&bytes);
            }
        }
        if let Some(pid) = pid {
            untrack_detached_child_pid(pid);
        }
        if aborted {
            return Err(ExecError::Aborted);
        }

        let exit_code = match exit_status {
            Some(status) => resolved_exit_code(status),
            // Killed by the timeout, so the status is whatever the short reaping wait reports.
            None => {
                let status = child.wait().await.map_err(|error| ExecError::Failed {
                    message: error.to_string(),
                })?;
                resolved_exit_code(status)
            }
        };
        if timed_out {
            return Err(ExecError::TimedOut {
                timeout: timeout.unwrap_or_default(),
                shell_exit: shell_exited_after.map(|after| ShellExitInfo {
                    exit_code,
                    // `Math.round(ms / 100) / 10`.
                    after_seconds: ((after.as_secs_f64() * 10.0).round()) as i32,
                }),
            });
        }
        Ok(exit_code)
    }
}

/// What a reader task reports.
enum StreamEvent {
    /// A chunk from either stream; the tool merges both.
    Chunk(Vec<u8>),
}

/// `child.exitCode ?? (signalCode ? 128 + signals[signalCode] : 1)`.
fn resolved_exit_code(status: std::process::ExitStatus) -> i32 {
    if let Some(code) = status.code() {
        return code;
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt as _;
        if let Some(signal) = status.signal() {
            return 128 + signal;
        }
    }
    1
}

/// The environment a command runs with: the process's, with dpi's bin directory first on `PATH`.
fn default_shell_env() -> BTreeMap<String, String> {
    let bin_dir = crate::config::get_bin_dir(&crate::config::PackageInfo::defaults());
    get_shell_env(Path::new(&bin_dir))
}

/// Operations using dpi's local shell, `createLocalBashOperations`.
#[must_use]
pub fn create_local_bash_operations(shell_path: Option<String>) -> Arc<dyn BashOperations> {
    Arc::new(LocalShellOperations::new(
        "bash",
        Arc::new(move || get_shell_config(shell_path.as_deref())),
    ))
}

/// What a spawned command's environment and working directory are, `BashSpawnContext`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BashSpawnContext {
    /// The command, after any prefix.
    pub command: String,
    /// The working directory.
    pub cwd: String,
    /// The environment.
    pub env: BTreeMap<String, String>,
}

/// A hook that may rewrite the command, directory or environment before execution, `BashSpawnHook`.
pub type BashSpawnHook = Arc<dyn Fn(BashSpawnContext) -> BashSpawnContext + Send + Sync>;

/// Builds the command's environment, `resolveSpawnContext`.
///
/// The `DPI_*` variables are removed first and re-added only when the session exposes them, so a stale
/// value from the parent's environment never reaches the command.
fn resolve_spawn_context(
    command: String,
    cwd: String,
    spawn_hook: Option<&BashSpawnHook>,
    expose_session_environment: bool,
    context: Option<&Arc<dyn crate::extensions::ExtensionToolContext>>,
) -> BashSpawnContext {
    let mut env = default_shell_env();
    for name in [
        "DPI_SESSION_ID",
        "DPI_SESSION_FILE",
        "DPI_PROVIDER",
        "DPI_MODEL",
        "DPI_REASONING_LEVEL",
    ] {
        env.remove(name);
    }
    if expose_session_environment {
        if let Some(context) = context {
            // The original's order, exactly: the session id, then the file when there is one, then
            // the provider and model, then the thinking level. `DPI_SESSION_ID` is unconditional once
            // a context exists, so a host that knows its session always exports the id.
            if let Some(session_id) = context.session_id() {
                env.insert("DPI_SESSION_ID".to_owned(), session_id.to_owned());
            }
            if let Some(session_file) = context.session_file() {
                env.insert("DPI_SESSION_FILE".to_owned(), session_file.to_owned());
            }
            if let Some((provider, model_id)) = context.model() {
                env.insert("DPI_PROVIDER".to_owned(), provider.to_owned());
                env.insert("DPI_MODEL".to_owned(), model_id.to_owned());
            }
            if let Some(level) = context.thinking_level() {
                env.insert("DPI_REASONING_LEVEL".to_owned(), level.to_owned());
            }
        }
    }
    let base = BashSpawnContext { command, cwd, env };
    match spawn_hook {
        Some(hook) => hook(base),
        None => base,
    }
}

/// Options a caller may pass, `BashToolOptions`.
#[derive(Default)]
pub struct BashToolOptions {
    /// Custom operations. Default: the local shell.
    pub operations: Option<Arc<dyn BashOperations>>,
    /// A command prefix prepended to every command, such as shell setup.
    pub command_prefix: Option<String>,
    /// An explicit shell path from settings.
    pub shell_path: Option<String>,
    /// Whether the session's `DPI_*` variables are exposed. Default: true.
    pub expose_session_environment: Option<bool>,
    /// A hook that may rewrite the command, directory or environment.
    pub spawn_hook: Option<BashSpawnHook>,
}

impl std::fmt::Debug for BashToolOptions {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("BashToolOptions")
            .field("operations", &self.operations.is_some())
            .field("command_prefix", &self.command_prefix)
            .field("shell_path", &self.shell_path)
            .field(
                "expose_session_environment",
                &self.expose_session_environment,
            )
            .field("spawn_hook", &self.spawn_hook.is_some())
            .finish()
    }
}

/// The timestamps a renderer reads, `BashRenderState`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BashRenderState {
    /// When the command started.
    pub started_at: Option<u64>,
    /// When it ended.
    pub ended_at: Option<u64>,
    /// Whether a throttle interval is pending. The original holds a `NodeJS.Timeout` here; a renderer
    /// only asks whether one is pending, so the flag is what this carries.
    pub interval_pending: bool,
}

/// A factory's description of the shell it runs, `ShellToolConfig`.
#[derive(Clone, Debug)]
pub struct ShellToolConfig {
    /// The tool's name.
    pub name: String,
    /// The UI label.
    pub label: String,
    /// The shell's name, used in the description and the missing-directory error.
    pub shell_name: String,
    /// The prompt glyph the renderer shows.
    pub prompt: String,
    /// The system prompt's one-line snippet.
    pub prompt_snippet: String,
    /// The Guidelines bullets, when the shell exposes the session environment.
    pub prompt_guidelines: Option<Vec<String>>,
    /// The temp file's name prefix.
    pub temp_file_prefix: String,
}

/// The full output a caller gets, `structuredContent`'s six members.
struct StructuredOutput {
    output: String,
    truncated: bool,
    full_output_path: Option<String>,
    full_output_error: Option<String>,
    exit_code: i32,
    wall_time_seconds: f64,
}

impl StructuredOutput {
    /// The object the result carries, with the original's member order and optional members.
    fn to_json(&self) -> JsonValue {
        let mut object = JsonObject::new();
        object.insert("output", self.output.clone());
        object.insert("truncated", self.truncated);
        if let Some(path) = &self.full_output_path {
            object.insert("full_output_path", path.clone());
        }
        if let Some(error) = &self.full_output_error {
            object.insert("full_output_error", error.clone());
        }
        object.insert("exit_code", i64::from(self.exit_code));
        object.insert("wall_time_seconds", self.wall_time_seconds);
        JsonValue::Object(object)
    }
}

/// `text ? `${text}\n\n${status}` : status`.
fn append_status(text: &str, status: &str) -> String {
    if text.is_empty() {
        status.to_owned()
    } else {
        format!("{text}\n\n{status}")
    }
}

/// Renders a snapshot's tail with the truncation notice, `formatOutput`.
fn format_output(
    snapshot: &OutputSnapshot,
    accumulator: &OutputAccumulator,
    empty_text: &str,
) -> (String, BashToolDetails) {
    let truncation = &snapshot.truncation;
    let mut text = if snapshot.content.is_empty() {
        empty_text.to_owned()
    } else {
        snapshot.content.clone()
    };
    let mut details = BashToolDetails::default();
    if truncation.truncated {
        details.truncation = Some(truncation.clone());
        details = details.with_output_file(snapshot);
        let full_output = match &snapshot.full_output_file {
            Some(crate::output_files::OutputFileResult::Failed { error }) => {
                format!("Could not save the full output: {error}")
            }
            Some(crate::output_files::OutputFileResult::Saved { path }) => {
                format!("Full output: {}", path.to_string_lossy())
            }
            // `file?.path` on an absent file interpolates as `undefined`.
            None => "Full output: undefined".to_owned(),
        };
        let start_line = truncation.total_lines + 1 - truncation.output_lines;
        let end_line = truncation.total_lines;
        if truncation.last_line_partial {
            let last_line_size = format_size(accumulator.last_line_bytes());
            text.push_str(&format!(
                "\n\n[Showing last {} of line {start_line} (line is {last_line_size}). {full_output}]",
                format_size(truncation.output_bytes)
            ));
        } else if truncation.truncated_by == Some(crate::truncate::TruncatedBy::Lines) {
            text.push_str(&format!(
                "\n\n[Showing lines {start_line}-{end_line} of {}. {full_output}]",
                truncation.total_lines
            ));
        } else {
            text.push_str(&format!(
                "\n\n[Showing lines {start_line}-{end_line} of {} ({} limit). {full_output}]",
                truncation.total_lines,
                format_size(DEFAULT_MAX_BYTES)
            ));
        }
    }
    (text, details)
}

/// The shell tool factory, `createShellToolDefinition`.
#[must_use]
pub fn create_shell_tool_definition(
    cwd: &str,
    config: &ShellToolConfig,
    options: BashToolOptions,
) -> ExecutableTool {
    let operations = options
        .operations
        .unwrap_or_else(|| create_local_bash_operations(options.shell_path.clone()));
    let command_prefix = options.command_prefix.clone();
    let expose_session_environment = options.expose_session_environment.unwrap_or(true);
    let spawn_hook = options.spawn_hook.clone();

    let description = format!(
        "Execute a {} command in the current working directory. Returns stdout and stderr. Output is truncated to last {DEFAULT_MAX_LINES} lines or {}KB (whichever is hit first). If truncated, full output is saved to a temp file. Optionally provide a timeout in seconds.",
        config.shell_name,
        DEFAULT_MAX_BYTES / 1024
    );
    let definition = {
        let mut definition = ToolDefinition::new(config.name.clone(), description, bash_schema());
        definition.label = config.label.clone();
        definition.prompt_snippet = Some(config.prompt_snippet.clone());
        definition.prompt_guidelines = match (&config.prompt_guidelines, expose_session_environment)
        {
            (Some(guidelines), true) => guidelines.clone(),
            _ => Vec::new(),
        };
        definition.output_schema = Some(bash_output_schema());
        definition.constrained_sampling = Some(ConstrainedSampling::Config(
            ConstrainedSamplingConfig::JsonSchema {
                strict: SchemaStrictness::Prefer,
                extra: Extra::new(),
            },
        ));
        definition
    };

    let tool_cwd = cwd.to_owned();
    let temp_file_prefix = config.temp_file_prefix.clone();
    let execute: ToolExecuteFn = Arc::new(move |invocation| {
        let operations = Arc::clone(&operations);
        let command_prefix = command_prefix.clone();
        let spawn_hook = spawn_hook.clone();
        let cwd = tool_cwd.clone();
        let temp_file_prefix = temp_file_prefix.clone();
        Box::pin(async move {
            run_shell_command(
                &cwd,
                operations.as_ref(),
                &temp_file_prefix,
                command_prefix.as_deref(),
                spawn_hook.as_ref(),
                expose_session_environment,
                invocation,
            )
            .await
        })
    });
    ExecutableTool::new(definition, execute)
}

/// One shell tool call, `createShellToolDefinition`'s `execute`.
///
/// The throttle: the original arms a `setTimeout` for the remainder of the window, so a pending update
/// goes out when the timer fires. Here the pending update goes out on the first chunk that arrives after
/// the window, or at the end of the command. The updates are the same values in the same order -
/// `emitOutputUpdate` never emits without a dirty flag, which is why a timer with no new output produces
/// nothing - and only their arrival is a few milliseconds later.
#[allow(clippy::too_many_arguments)]
async fn run_shell_command(
    cwd: &str,
    operations: &dyn BashOperations,
    temp_file_prefix: &str,
    command_prefix: Option<&str>,
    spawn_hook: Option<&BashSpawnHook>,
    expose_session_environment: bool,
    invocation: ToolInvocation,
) -> Result<AgentToolResult, ToolFailure> {
    let command = invocation
        .arguments
        .get("command")
        .and_then(|value| value.as_str())
        .unwrap_or_default()
        .to_owned();
    let timeout = invocation
        .arguments
        .get("timeout")
        .and_then(|value| value.as_number())
        .map(|number| number.get());
    let resolved_command = match command_prefix {
        Some(prefix) => format!("{prefix}\n{command}"),
        None => command,
    };
    let effective_cwd = invocation
        .context
        .as_ref()
        .map_or_else(|| cwd.to_owned(), |context| context.cwd().to_owned());
    let spawn_context = resolve_spawn_context(
        resolved_command,
        effective_cwd,
        spawn_hook,
        expose_session_environment,
        invocation.context.as_ref(),
    );

    let mut output = OutputAccumulator::new(OutputAccumulatorOptions {
        max_lines: None,
        max_bytes: None,
        temp_file_prefix: Some(temp_file_prefix.to_owned()),
    });
    let on_update = invocation.on_update.clone();
    // `lastUpdateAt` starts at 0 in the original, so the first update is never delayed.
    let mut last_update_at: Option<Instant> = None;
    let mut update_dirty = false;

    if let Some(callback) = &on_update {
        // `onUpdate({ content: [], details: undefined })`: the empty first update that marks the row
        // as started.
        callback(AgentToolResult::default());
    }

    let started_at = Instant::now();
    let exec_result = {
        // The original also drops a chunk that arrives after `finishOutput` set `acceptingOutput`
        // false, because a Node `data` listener can still fire while the stream closes. Here `exec`
        // delivers every chunk before it returns, so the only chunk it can refuse is one that arrives
        // after a failed `append` call, which is what the early return covers.
        let mut handle_data = |data: &[u8]| {
            if output.append(data).is_err() {
                return;
            }
            let Some(callback) = &on_update else {
                return;
            };
            update_dirty = true;
            let delay_elapsed = last_update_at.is_none_or(|last| {
                last.elapsed() >= Duration::from_millis(BASH_UPDATE_THROTTLE_MS)
            });
            if !delay_elapsed {
                return;
            }
            update_dirty = false;
            last_update_at = Some(Instant::now());
            let snapshot = output.snapshot(SnapshotOptions {
                persist_if_truncated: true,
            });
            let (text, details) = progress_details(&snapshot);
            callback(AgentToolResult {
                content: vec![dpi_ai_core::TextContent::new(text).into()],
                details,
                ..AgentToolResult::default()
            });
        };
        let signal = invocation.signal.clone();
        operations
            .exec(
                &spawn_context.command,
                &spawn_context.cwd,
                ExecOptions {
                    on_data: &mut handle_data,
                    signal,
                    timeout,
                    env: Some(spawn_context.env.clone()),
                },
            )
            .await
    };

    // `finishOutput`: flush the decoder, emit the update still owed, close the temp file, snapshot.
    output.finish();
    if update_dirty {
        if let Some(callback) = &on_update {
            let snapshot = output.snapshot(SnapshotOptions {
                persist_if_truncated: true,
            });
            let (text, details) = progress_details(&snapshot);
            callback(AgentToolResult {
                content: vec![dpi_ai_core::TextContent::new(text).into()],
                details,
                ..AgentToolResult::default()
            });
        }
    }
    output.close_temp_file();
    let snapshot = output.snapshot(SnapshotOptions {
        persist_if_truncated: true,
    });

    let exit_code = match exec_result {
        Ok(exit_code) => exit_code,
        Err(ExecError::Aborted) => {
            let (text, _) = format_output(&snapshot, &output, "");
            return Err(ToolFailure::new(append_status(&text, "Command aborted")));
        }
        Err(ExecError::TimedOut {
            timeout,
            shell_exit,
        }) => {
            let (text, _) = format_output(&snapshot, &output, "");
            let seconds = JsNumber::new(timeout).to_json_text();
            let mut status = format!("Command timed out after {seconds} seconds");
            if let Some(shell_exit) = shell_exit {
                // Both facts matter: the command's real result, and that its background processes
                // were still writing output when the timeout hit (#11613).
                status.push_str(&format!(
                    ". The shell exited with code {} after {} seconds, but background processes it started kept writing output until the timeout.",
                    shell_exit.exit_code, shell_exit.after_seconds
                ));
            }
            return Err(ToolFailure::new(append_status(&text, &status)));
        }
        Err(ExecError::Failed { message }) => return Err(ToolFailure::new(message)),
    };

    let (output_text, details) = format_output(&snapshot, &output, "(no output)");
    // The original reports a null exit code (a signal-killed shell whose signal it could not map) as
    // "Command terminated without an exit code". `resolved_exit_code` always answers a number - the
    // standard shell convention of 128 + signal - so that reply is unreachable here.
    let wall_time = (started_at.elapsed().as_secs_f64() * 10.0).round() / 10.0;
    let full_output = output
        .read_full_output(STRUCTURED_OUTPUT_MAX_BYTES)
        .map_err(|error| ToolFailure::new(error.to_string()))?;
    let (full_output_path, full_output_error) = match &snapshot.full_output_file {
        Some(crate::output_files::OutputFileResult::Saved { path }) if full_output.truncated => {
            (Some(path.to_string_lossy().into_owned()), None)
        }
        Some(crate::output_files::OutputFileResult::Failed { error }) if full_output.truncated => {
            (None, Some(error.clone()))
        }
        _ => (None, None),
    };
    let structured = StructuredOutput {
        output: full_output.content,
        truncated: full_output.truncated,
        full_output_path,
        full_output_error,
        exit_code,
        wall_time_seconds: wall_time,
    };

    if exit_code != 0 {
        let mut result = AgentToolResult::text(append_status(
            &output_text,
            &format!("Command exited with code {exit_code}"),
        ));
        result.details = details.to_json();
        result.structured_content = Some(structured.to_json());
        result.is_error = Some(true);
        return Ok(result);
    }
    let mut result = AgentToolResult::text(output_text);
    result.details = details.to_json();
    result.structured_content = Some(structured.to_json());
    Ok(result)
}

/// What a mid-stream update carries: the tail so far, and the same details the final result has.
fn progress_details(snapshot: &OutputSnapshot) -> (String, Option<JsonValue>) {
    let mut details = BashToolDetails::default();
    if snapshot.truncation.truncated {
        details.truncation = Some(snapshot.truncation.clone());
    }
    let details = details.with_output_file(snapshot);
    (snapshot.content.clone(), details.to_json())
}

/// `bashToolConfig`.
#[must_use]
pub fn bash_tool_config() -> ShellToolConfig {
    ShellToolConfig {
        name: "bash".to_owned(),
        label: "bash".to_owned(),
        shell_name: "bash".to_owned(),
        prompt: "$".to_owned(),
        prompt_snippet: BASH_TOOL_SNIPPET.to_owned(),
        prompt_guidelines: Some(
            BASH_TOOL_GUIDELINES
                .iter()
                .map(|line| (*line).to_owned())
                .collect(),
        ),
        temp_file_prefix: "dpi-bash".to_owned(),
    }
}

/// The bash tool as an extension declares it, `createBashToolDefinition`.
#[must_use]
pub fn create_bash_tool_definition(cwd: &str, options: BashToolOptions) -> ExecutableTool {
    create_shell_tool_definition(cwd, &bash_tool_config(), options)
}

/// The tool the runtime executes, `createBashTool`.
#[must_use]
pub fn create_bash_tool(cwd: &str, options: BashToolOptions) -> Arc<dyn dpi_agent::AgentTool> {
    create_bash_tool_definition(cwd, options).into_agent_tool()
}

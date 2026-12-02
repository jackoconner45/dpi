// Running a child process and collecting its output under a byte cap.
//
// `core/exec.ts` is the shared command runner the bash tool, extensions and custom tools use. Its
// contract has four parts, and each is why this is not `Command::output()`:
//
//   * **A combined stdout/stderr byte cap.** The two streams share one budget; exceeding it marks
//     the result `truncated`, closes both pipes and stops the process. A result that was cut off
//     must never read as success, hence the `code == 0` correction at the end.
//   * **Timeout and cancellation.** Either one sends `SIGTERM` and escalates to `SIGKILL` after five
//     seconds. `killed` says dpi stopped it, as opposed to the command exiting by itself.
//   * **Signal exit codes.** A child killed by a signal has no exit code, so the shell convention
//     `128 + signal` is reported (143 for `SIGTERM`), not `1`.
//   * **Incremental UTF-8 decoding.** A multi-byte character can be split across two pipe reads.
//
// ## Deviations, and why
//
//   * **`SIGTERM` is delivered by `kill(1)`.** The crate has no `libc` dependency and denies
//     `unsafe`, so `kill(2)` is not reachable; tokio's `Child::kill` is `SIGKILL`, which would rob a
//     command of the chance to clean up and would report 137 instead of 143. The port runs
//     `kill -TERM <pid>` and falls back to `SIGKILL` when that fails.
//   * **The wait grace is inlined.** The original awaits `waitForChildProcess`, which after the
//     child exits keeps reading for 100 ms of quiet before giving up on inherited pipe handles. That
//     helper is `utils/child-process.ts`, which this slice does not carry, so [`exec_command`]
//     implements the same rule inline; when the shared helper lands, this copy should go.
//   * **Cancellation is polled.** `AbortSignal` is an event; [`CancelToken`] is a flag with no
//     notification, so the loop checks it on a short timer while a process is running.
//   * **Spawn failures carry the OS message.** Node reports `spawn foo ENOENT`; this reports the
//     `std::io::Error` text. Both arrive as `code: 1` with the message in `stderr`, which is what a
//     caller reads.

use std::fmt;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use dpi_ai_core::CancelToken;
use tokio::io::AsyncReadExt;
use tokio::process::{Child, ChildStderr, ChildStdout, Command};
use tokio::time::{Instant, sleep_until};

/// `buffer.constants.MAX_STRING_LENGTH` on a 64-bit Node build: the largest string V8 can hold.
///
/// The original validates `maxBuffer` against it. A Rust `String` has no such cap, so the constant is
/// kept only to answer the same `RangeError` for the same input.
pub const MAX_STRING_LENGTH: usize = 536_870_888;

/// The default cap: 256 MiB, capped by [`MAX_STRING_LENGTH`] (which is larger, so the cap wins).
pub const DEFAULT_EXEC_MAX_BUFFER: usize = 256 * 1024 * 1024;

/// How long a command gets between `SIGTERM` and `SIGKILL`.
const FORCE_KILL_DELAY: Duration = Duration::from_secs(5);

/// How long the pipes are read after the child exits, re-armed on every chunk.
const EXIT_STDIO_GRACE: Duration = Duration::from_millis(100);

/// How often a supplied [`CancelToken`] is checked while the command runs.
const CANCEL_POLL: Duration = Duration::from_millis(25);

/// Options for [`exec_command`].
#[derive(Clone, Debug, Default)]
pub struct ExecOptions {
    /// Cancels the command when it is set.
    pub cancel: Option<CancelToken>,
    /// How long the command may run before it is stopped.
    pub timeout: Option<Duration>,
    /// The combined stdout/stderr byte cap. Defaults to [`DEFAULT_EXEC_MAX_BUFFER`].
    pub max_buffer: Option<usize>,
}

/// What a command produced.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExecResult {
    /// Everything the command wrote to stdout.
    pub stdout: String,
    /// Everything it wrote to stderr.
    pub stderr: String,
    /// The exit code, or `128 + signal number` when a signal terminated it.
    pub code: i64,
    /// Whether dpi terminated it: a timeout, a cancellation or the byte cap.
    pub killed: bool,
    /// Whether the output exceeded `max_buffer`, in which case it is incomplete and `code` is not
    /// zero.
    pub truncated: bool,
}

/// The one way [`exec_command`] refuses to run: a cap larger than the runtime's string limit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExecError {
    /// `maxBuffer` is above [`MAX_STRING_LENGTH`].
    MaxBufferTooLarge {
        /// The rejected cap.
        max_buffer: usize,
    },
}

impl fmt::Display for ExecError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ExecError::MaxBufferTooLarge { .. } => write!(
                formatter,
                "maxBuffer must be an integer between 0 and {MAX_STRING_LENGTH} bytes"
            ),
        }
    }
}

impl std::error::Error for ExecError {}

/// Runs a command without a shell and collects its output.
///
/// A failure to spawn is a result, not an error: the original treats `ENOENT` as an execution that
/// exited 1 with the message on stderr.
pub async fn exec_command(
    command: &str,
    args: &[String],
    cwd: &Path,
    options: &ExecOptions,
) -> Result<ExecResult, ExecError> {
    let max_buffer = options.max_buffer.unwrap_or(DEFAULT_EXEC_MAX_BUFFER);
    if max_buffer > MAX_STRING_LENGTH {
        return Err(ExecError::MaxBufferTooLarge { max_buffer });
    }

    let mut child = match Command::new(command)
        .args(args)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
    {
        Ok(child) => child,
        Err(error) => {
            return Ok(ExecResult {
                stdout: String::new(),
                stderr: error.to_string(),
                code: 1,
                killed: false,
                truncated: false,
            });
        }
    };

    let mut capture = Capture::new(max_buffer);
    let mut stdout_pipe = child.stdout.take();
    let mut stderr_pipe = child.stderr.take();
    let mut stdout_buffer = [0u8; 64 * 1024];
    let mut stderr_buffer = [0u8; 64 * 1024];
    let mut status = None;
    let mut killed = false;
    // Not reassigned: the overall budget is fixed at the start, unlike the escalation timer.
    let timeout_at = options
        .timeout
        .filter(|timeout| !timeout.is_zero())
        .map(|timeout| Instant::now() + timeout);
    let mut force_kill_at = None;
    let mut idle_deadline = None;

    loop {
        if status.is_some() && stdout_pipe.is_none() && stderr_pipe.is_none() {
            break;
        }

        tokio::select! {
            biased;

            // The escalation timer: a child that ignored SIGTERM is killed.
            _ = sleep_until(force_kill_at.unwrap_or_else(Instant::now)), if force_kill_at.is_some() => {
                let _ = child.start_kill();
                force_kill_at = None;
            }

            // The post-exit idle deadline. It needs a timer branch of its own: once the child has
            // exited and no pipe is writing, nothing else would wake the loop to notice that the
            // pipes have gone quiet and an inherited handle is keeping them open.
            _ = sleep_until(idle_deadline.unwrap_or_else(Instant::now)), if idle_deadline.is_some() => {
                break;
            }

            // The overall budget.
            _ = sleep_until(timeout_at.unwrap_or_else(Instant::now)), if timeout_at.is_some() && !killed => {
                killed = true;
                terminate(&mut child);
                force_kill_at = Some(Instant::now() + FORCE_KILL_DELAY);
            }

            // The cancellation flag, polled because a `CancelToken` has no notification.
            _ = sleep_until(Instant::now() + CANCEL_POLL), if options.cancel.is_some() && !killed => {
                if options.cancel.as_ref().is_some_and(CancelToken::is_cancelled) {
                    killed = true;
                    terminate(&mut child);
                    force_kill_at = Some(Instant::now() + FORCE_KILL_DELAY);
                }
            }

            read = read_stdout(&mut stdout_pipe, &mut stdout_buffer), if stdout_pipe.is_some() => {
                match read {
                    Ok(len) if len > 0 => record_chunk(&stdout_buffer[..len], &mut capture,
                        Stream::Stdout, &mut stdout_pipe, &mut stderr_pipe, &mut child, &mut killed,
                        &mut force_kill_at),
                    // End of stream, or a read error: close our end and stop reading this pipe.
                    _ => {
                        let _ = stdout_pipe.take();
                    }
                }
            }

            read = read_stderr(&mut stderr_pipe, &mut stderr_buffer), if stderr_pipe.is_some() => {
                match read {
                    Ok(len) if len > 0 => record_chunk(&stderr_buffer[..len], &mut capture,
                        Stream::Stderr, &mut stdout_pipe, &mut stderr_pipe, &mut child, &mut killed,
                        &mut force_kill_at),
                    _ => {
                        let _ = stderr_pipe.take();
                    }
                }
            }

            result = child.wait(), if status.is_none() => {
                if let Ok(exit) = result {
                    status = Some(exit);
                    idle_deadline = Some(Instant::now() + EXIT_STDIO_GRACE);
                } else {
                    // The wait itself failed, which no ported caller can trigger; treat it as an
                    // execution with no status, exactly as a signal death does.
                    status = None;
                    idle_deadline = Some(Instant::now());
                }
            }
        }

        // A chunk after the exit re-arms the idle timer, so a descendant that keeps writing is read
        // and a quiet inherited handle still releases us.
        if idle_deadline.is_some() && capture.received_since_exit {
            idle_deadline = Some(Instant::now() + EXIT_STDIO_GRACE);
            capture.received_since_exit = false;
        }
    }

    // On truncation the decoders are not flushed: the original drops the incomplete UTF-8 suffix
    // rather than appending a replacement character that was never in the accepted output.
    let flush = !capture.truncated;
    let stdout = decode_utf8(&capture.stdout, flush);
    let stderr = decode_utf8(&capture.stderr, flush);

    let code = match status {
        Some(status) => match status.code() {
            Some(code) => i64::from(code),
            None => signal_exit_code(&status),
        },
        None => 1,
    };

    Ok(ExecResult {
        stdout,
        stderr,
        // A truncated result must never read as success.
        code: if capture.truncated && code == 0 {
            1
        } else {
            code
        },
        killed,
        truncated: capture.truncated,
    })
}

/// Which stream a chunk belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stream {
    /// Standard output.
    Stdout,
    /// Standard error.
    Stderr,
}

/// The output collected so far, and the cap it is collected under.
struct Capture {
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    max_buffer: usize,
    written: usize,
    truncated: bool,
    /// Set by a read, cleared by the loop when it re-arms the post-exit idle timer.
    received_since_exit: bool,
}

impl Capture {
    /// An empty capture with the given combined cap.
    fn new(max_buffer: usize) -> Self {
        Self {
            stdout: Vec::new(),
            stderr: Vec::new(),
            max_buffer,
            written: 0,
            truncated: false,
            received_since_exit: false,
        }
    }

    /// Records a chunk, keeping only what fits under the combined cap.
    ///
    /// Returns `false` when the cap was exceeded, which means the caller must close both pipes and
    /// stop the command, as the original does: pausing is not enough, because Node resumes the
    /// child's stdio on exit and the port has no way to pause a pipe at all.
    fn take(&mut self, stream: Stream, chunk: &[u8]) -> bool {
        if self.truncated {
            return true;
        }
        self.received_since_exit = true;
        let remaining = self.max_buffer - self.written;
        if chunk.len() <= remaining {
            self.written += chunk.len();
            self.buffer(stream).extend_from_slice(chunk);
            return true;
        }
        self.buffer(stream).extend_from_slice(&chunk[..remaining]);
        self.written = self.max_buffer;
        self.truncated = true;
        false
    }

    /// The byte buffer of one stream.
    fn buffer(&mut self, stream: Stream) -> &mut Vec<u8> {
        match stream {
            Stream::Stdout => &mut self.stdout,
            Stream::Stderr => &mut self.stderr,
        }
    }
}

/// Reads one chunk from stdout, if the pipe is still open.
async fn read_stdout(pipe: &mut Option<ChildStdout>, buffer: &mut [u8]) -> std::io::Result<usize> {
    let pipe = pipe
        .as_mut()
        .expect("the select branch is guarded by the pipe being present");
    pipe.read(buffer).await
}

/// Reads one chunk from stderr, if the pipe is still open.
async fn read_stderr(pipe: &mut Option<ChildStderr>, buffer: &mut [u8]) -> std::io::Result<usize> {
    let pipe = pipe
        .as_mut()
        .expect("the select branch is guarded by the pipe being present");
    pipe.read(buffer).await
}

/// Records a chunk and, on overflow, closes both pipes and stops the child.
///
/// A separate function because the read buffer's borrow must end before the pipes and the child are
/// touched; the select arm slices the buffer and hands the slice here.
#[allow(clippy::too_many_arguments)]
fn record_chunk(
    chunk: &[u8],
    capture: &mut Capture,
    stream: Stream,
    stdout_pipe: &mut Option<ChildStdout>,
    stderr_pipe: &mut Option<ChildStderr>,
    child: &mut Child,
    killed: &mut bool,
    force_kill_at: &mut Option<Instant>,
) {
    if capture.take(stream, chunk) {
        return;
    }
    let _ = stdout_pipe.take();
    let _ = stderr_pipe.take();
    if !*killed {
        *killed = true;
        terminate(child);
        *force_kill_at = Some(Instant::now() + FORCE_KILL_DELAY);
    }
}

/// Asks a child to terminate, escalating later rather than immediately.
///
/// `SIGTERM` goes through `kill(1)`: the crate cannot call `kill(2)` (no `libc`, `unsafe` denied),
/// and tokio's `Child::kill` is `SIGKILL`. A `SIGKILL` from the start would deny a command its
/// cleanup and report 137 where the original reports 143.
fn terminate(child: &mut Child) {
    let Some(pid) = child.id() else {
        return;
    };
    let sent = std::process::Command::new("kill")
        .arg("-TERM")
        .arg(pid.to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success());
    if !sent {
        let _ = child.start_kill();
    }
}

/// The shell convention for a signal death: `128 + signal number`, or 1 where there is no signal.
fn signal_exit_code(status: &std::process::ExitStatus) -> i64 {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        match status.signal() {
            Some(signal) => 128 + i64::from(signal),
            None => 1,
        }
    }
    #[cfg(not(unix))]
    {
        let _ = status;
        1
    }
}

/// Decodes UTF-8, replacing invalid sequences with U+FFFD and, when `flush` is false, dropping an
/// incomplete trailing sequence instead of inventing a replacement for it.
fn decode_utf8(bytes: &[u8], flush: bool) -> String {
    let mut out = String::with_capacity(bytes.len());
    let mut rest = bytes;
    loop {
        match std::str::from_utf8(rest) {
            Ok(text) => {
                out.push_str(text);
                break;
            }
            Err(error) => {
                let (valid, after) = rest.split_at(error.valid_up_to());
                out.push_str(std::str::from_utf8(valid).expect("the prefix is valid UTF-8"));
                match error.error_len() {
                    Some(length) => {
                        out.push('\u{fffd}');
                        rest = &after[length..];
                    }
                    None => {
                        if flush {
                            out.push('\u{fffd}');
                        }
                        break;
                    }
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A command line for `/bin/sh -c`, which is what the tests run.
    fn shell(script: &str) -> (String, Vec<String>) {
        ("sh".to_owned(), vec!["-c".to_owned(), script.to_owned()])
    }

    fn cwd() -> &'static Path {
        Path::new("/")
    }

    #[tokio::test]
    async fn output_and_exit_code_are_collected() {
        let (command, args) = shell("printf hello; printf ' oops' >&2; exit 3");
        let result = exec_command(&command, &args, cwd(), &ExecOptions::default())
            .await
            .expect("a valid cap");
        assert_eq!(result.stdout, "hello");
        assert_eq!(result.stderr, " oops");
        assert_eq!(result.code, 3);
        assert!(!result.killed);
        assert!(!result.truncated);
    }

    #[tokio::test]
    async fn a_missing_command_is_an_execution_that_failed() {
        let result = exec_command(
            "definitely-not-a-command",
            &[],
            cwd(),
            &ExecOptions::default(),
        )
        .await
        .expect("a valid cap");
        assert_eq!(result.code, 1);
        assert!(!result.stderr.is_empty());
        assert!(!result.killed);
    }

    #[tokio::test]
    async fn the_byte_cap_truncates_and_never_reports_success() {
        let (command, args) = shell("printf abcdefghij; sleep 5");
        let options = ExecOptions {
            max_buffer: Some(4),
            ..ExecOptions::default()
        };
        let result = exec_command(&command, &args, cwd(), &options)
            .await
            .expect("a valid cap");
        assert_eq!(result.stdout, "abcd");
        assert!(result.truncated);
        assert!(result.killed);
        assert_ne!(result.code, 0);
    }

    #[tokio::test]
    async fn a_timeout_stops_the_command() {
        let (command, args) = shell("sleep 5");
        let options = ExecOptions {
            timeout: Some(Duration::from_millis(100)),
            ..ExecOptions::default()
        };
        let started = Instant::now();
        let result = exec_command(&command, &args, cwd(), &options)
            .await
            .expect("a valid cap");
        assert!(
            started.elapsed() < Duration::from_secs(4),
            "the command was stopped"
        );
        assert!(result.killed);
        assert_eq!(result.code, 143);
    }

    #[tokio::test]
    async fn a_cancelled_token_stops_the_command() {
        let token = CancelToken::new();
        token.cancel();
        let (command, args) = shell("sleep 5");
        let options = ExecOptions {
            cancel: Some(token),
            ..ExecOptions::default()
        };
        let result = exec_command(&command, &args, cwd(), &options)
            .await
            .expect("a valid cap");
        assert!(result.killed);
        assert_eq!(result.code, 143);
    }

    #[tokio::test]
    async fn a_character_split_across_reads_is_decoded_once() {
        // The two bytes of "é" are written in separate chunks, with a pause so they cannot be
        // coalesced into one read.
        let (command, args) = shell(r"printf '\303'; sleep 0.1; printf '\251'");
        let result = exec_command(&command, &args, cwd(), &ExecOptions::default())
            .await
            .expect("a valid cap");
        assert_eq!(result.stdout, "é");
    }

    #[tokio::test]
    async fn truncated_output_drops_an_incomplete_character() {
        // Four bytes of output under a three-byte cap: the fourth byte is the first half of "é", so
        // a flushed decoder would invent a replacement character for it.
        let (command, args) = shell(r"printf 'abc\303'; sleep 5");
        let options = ExecOptions {
            max_buffer: Some(3),
            ..ExecOptions::default()
        };
        let result = exec_command(&command, &args, cwd(), &options)
            .await
            .expect("a valid cap");
        assert_eq!(result.stdout, "abc");
        assert!(result.truncated);
    }

    #[tokio::test]
    async fn invalid_bytes_become_replacement_characters() {
        let (command, args) = shell(r"printf '\377'");
        let result = exec_command(&command, &args, cwd(), &ExecOptions::default())
            .await
            .expect("a valid cap");
        assert_eq!(result.stdout, "\u{fffd}");
    }

    #[tokio::test]
    async fn a_cap_above_the_string_limit_is_refused() {
        let options = ExecOptions {
            max_buffer: Some(MAX_STRING_LENGTH + 1),
            ..ExecOptions::default()
        };
        assert_eq!(
            exec_command("true", &[], cwd(), &options).await,
            Err(ExecError::MaxBufferTooLarge {
                max_buffer: MAX_STRING_LENGTH + 1
            })
        );
    }
}

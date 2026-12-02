// Spawning child processes, and waiting for one without losing its tail output.
//
// `utils/child-process.ts`. Two concerns live here because they are the same call site's: how a
// command is started, and how its termination is observed.
//
// ## Why the wait is not just `child.wait()`
//
// A short-lived child can exit while a detached descendant keeps its stdout/stderr pipe open. Node
// signals that as `exit` (the process) versus `close` (the streams), and the original waits for the
// pipes to fall *idle* rather than for them to close: every chunk re-arms a 100 ms grace timer, so an
// actively writing descendant keeps the wait alive while a quiet inherited handle still releases it.
// Without that, a Windows daemonised descendant that never closes its handle would hang the run, and
// a fixed deadline after `exit` would cut off output written just after it.
//
// The port keeps the rule and changes one thing: it owns the pipes. Node callers attach `data`
// listeners themselves and `waitForChildProcess` only resolves; a Rust `AsyncRead` cannot be shared
// that way, so the wait collects what the listeners would have received and returns it with the exit
// code.
//
// `cross-spawn`, which the original uses on Windows to run `.cmd` shims, has no counterpart here:
// `tokio::process::Command` is used on every platform, and a caller on Windows that needs a batch
// shim must invoke `cmd /C` itself.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::io;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use tokio::io::AsyncRead;
use tokio::process::{Child, Command};

/// How long an exited child's pipes may stay silent before the wait stops reading them.
const EXIT_STDIO_GRACE: Duration = Duration::from_millis(100);

/// Where a child's standard input, output or error goes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ChildStdio {
    /// Shared with the parent, which is the default for a shell a user watches.
    #[default]
    Inherit,
    /// A pipe the caller reads or writes.
    Piped,
    /// Discarded, as `stdio: "ignore"` does.
    Null,
}

/// How a child is started.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpawnOptions {
    /// Working directory, or the parent's when absent.
    pub cwd: Option<PathBuf>,
    /// The complete environment when given; the parent's is not inherited, as Node's `env` replaces
    /// it. A caller that wants the parent's environment spreads it in first.
    pub env: Option<BTreeMap<String, String>>,
    /// Where standard input goes.
    pub stdin: ChildStdio,
    /// Where standard output goes.
    pub stdout: ChildStdio,
    /// Where standard error goes.
    pub stderr: ChildStdio,
}

impl Default for SpawnOptions {
    fn default() -> Self {
        Self {
            cwd: None,
            env: None,
            stdin: ChildStdio::Inherit,
            stdout: ChildStdio::Inherit,
            stderr: ChildStdio::Inherit,
        }
    }
}

/// A finished child: its exit code and everything it wrote to the pipes the wait collected.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ChildProcessResult {
    /// The exit code, or `None` when a signal ended the process.
    pub exit_code: Option<i32>,
    /// Everything read from standard output.
    pub stdout: Vec<u8>,
    /// Everything read from standard error.
    pub stderr: Vec<u8>,
}

/// A child process started by [`spawn_process`].
pub type ChildProcess = Child;

/// What a synchronous command produced.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SyncOutput {
    /// The exit code, or `None` when a signal ended the process.
    pub status: Option<i32>,
    /// Standard output, decoded as UTF-8.
    pub stdout: String,
    /// Standard error, decoded as UTF-8.
    pub stderr: String,
}

/// Starts a process without waiting for it.
pub fn spawn_process(
    command: impl AsRef<OsStr>,
    args: &[String],
    options: &SpawnOptions,
) -> io::Result<ChildProcess> {
    let mut process = Command::new(command);
    apply_options(&mut process, args, options);
    process.spawn()
}

/// Runs a process to completion and returns what it wrote.
///
/// The streams are always captured, even when the options name `Inherit`: `std::process` cannot
/// report what a child wrote to the parent's own descriptors, and every caller of the original's
/// synchronous variant is a short probe whose output is the answer.
pub fn spawn_process_sync(
    command: impl AsRef<OsStr>,
    args: &[String],
    options: &SpawnOptions,
) -> io::Result<SyncOutput> {
    let mut process = std::process::Command::new(command);
    process.args(args);
    if let Some(cwd) = &options.cwd {
        process.current_dir(cwd);
    }
    if let Some(env) = &options.env {
        process.env_clear();
        process.envs(env);
    }
    process.stdin(stdio(options.stdin));
    process.stdout(Stdio::piped());
    process.stderr(Stdio::piped());
    let output = process.output()?;
    Ok(SyncOutput {
        status: output.status.code(),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    })
}

/// Waits for a child to terminate without hanging on an inherited stdio handle.
///
/// Resolves when the process exited and both pipes closed, or 100 ms after the last chunk once it
/// exited and they did not. Pipes the caller did not pipe are treated as already closed.
pub async fn wait_for_child_process(mut child: Child) -> io::Result<ChildProcessResult> {
    let (sender, mut events) = tokio::sync::mpsc::unbounded_channel();
    let mut readers = Vec::new();
    let mut open = [false, false];
    for (index, source) in [
        child
            .stdout
            .take()
            .map(|stream| Box::new(stream) as BoxedReader),
        child
            .stderr
            .take()
            .map(|stream| Box::new(stream) as BoxedReader),
    ]
    .into_iter()
    .enumerate()
    {
        let Some(mut source) = source else {
            continue;
        };
        open[index] = true;
        let sender = sender.clone();
        readers.push(tokio::spawn(async move {
            let mut buffer = [0u8; 8192];
            loop {
                match tokio::io::AsyncReadExt::read(&mut source, &mut buffer).await {
                    Ok(0) => break,
                    Ok(count) => {
                        let event = StreamEvent::Chunk(index, buffer[..count].to_vec());
                        if sender.send(event).is_err() {
                            return;
                        }
                    }
                    // A read error is the end of the pipe, which is what a `close` event reports on
                    // the original's side.
                    Err(_) => break,
                }
            }
            let _ = sender.send(StreamEvent::Ended(index));
        }));
    }
    drop(sender);

    let mut result = ChildProcessResult::default();
    let mut exited = false;
    let mut idle_deadline: Option<tokio::time::Instant> = None;
    loop {
        if exited && !open[0] && !open[1] {
            break;
        }
        let idle = async {
            match idle_deadline {
                Some(deadline) => tokio::time::sleep_until(deadline).await,
                None => std::future::pending::<()>().await,
            }
        };
        tokio::select! {
            status = child.wait(), if !exited => {
                result.exit_code = status?.code();
                exited = true;
                idle_deadline = Some(tokio::time::Instant::now() + EXIT_STDIO_GRACE);
            }
            event = events.recv() => {
                match event {
                    Some(StreamEvent::Chunk(index, bytes)) => {
                        let buffer = if index == 0 { &mut result.stdout } else { &mut result.stderr };
                        buffer.extend_from_slice(&bytes);
                        // Output is still arriving after exit; defer the finalize so the stream is
                        // not dropped mid-write and its tail lost.
                        if exited {
                            idle_deadline = Some(tokio::time::Instant::now() + EXIT_STDIO_GRACE);
                        }
                    }
                    Some(StreamEvent::Ended(index)) => open[index] = false,
                    None => {
                        open = [false, false];
                    }
                }
            }
            () = idle => break,
        }
    }
    for reader in &readers {
        reader.abort();
    }
    Ok(result)
}

/// A pipe the wait reads; boxed so stdout and stderr can share one reader loop.
type BoxedReader = Box<dyn AsyncRead + Unpin + Send>;

/// What a reader task reports.
enum StreamEvent {
    /// A chunk from stream 0 (stdout) or 1 (stderr).
    Chunk(usize, Vec<u8>),
    /// That stream reached its end.
    Ended(usize),
}

/// Applies the options that both spawn paths share.
fn apply_options(process: &mut Command, args: &[String], options: &SpawnOptions) {
    process.args(args);
    if let Some(cwd) = &options.cwd {
        process.current_dir(cwd);
    }
    if let Some(env) = &options.env {
        process.env_clear();
        process.envs(env);
    }
    process
        .stdin(stdio(options.stdin))
        .stdout(stdio(options.stdout))
        .stderr(stdio(options.stderr));
}

/// The `Stdio` a stream selection asks for.
fn stdio(selection: ChildStdio) -> Stdio {
    match selection {
        ChildStdio::Inherit => Stdio::inherit(),
        ChildStdio::Piped => Stdio::piped(),
        ChildStdio::Null => Stdio::null(),
    }
}

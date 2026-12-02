// Running a clipboard tool and collecting what it wrote, with a timeout.
//
// `utils/clipboard-command.ts`. Clipboard writers (xclip, wl-paste, powershell.exe) can daemonize, so
// the original gives them no error pipe, starts them detached on POSIX so they leave pi's process
// group (a terminal's Ctrl+Z signals the group, and a daemon must not stop with it, #11179), and runs
// them from the filesystem root: clipboard tools ignore the cwd, and WSL cannot start a Windows
// executable when the inherited cwd is a `\\wsl.localhost\...` path past `MAX_PATH` (#11592).
//
// The timeout is 3 seconds by default and a buffer over 50 MiB aborts the read, both from the
// original. `undefined` means the command failed - a non-zero exit, a spawn error, a timeout or an
// oversize write - and an empty buffer is a successful empty result, which is the distinction the
// callers read (`clipboard.ts` falls through to the next tool on `undefined`, not on empty).
//
// ## What the port models
//
// Node's `close` event (the pipes are drained) versus `error`; here [`ChildProcessResult`] already
// collects both streams to an exit and `tokio::time::timeout` is the timer, which the host's runtime
// supplies. Detaching is `process_group(0)` on Unix; Windows' `windowsHide` has no counterpart and is
// noted where the spawn happens.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use tokio::process::Command;

/// How long a clipboard command may run before it is killed, when the caller names no timeout.
pub const DEFAULT_TIMEOUT_MS: u64 = 3000;

/// The largest output a clipboard command may produce before the read is abandoned.
pub const DEFAULT_MAX_BUFFER_BYTES: usize = 50 * 1024 * 1024;

/// How long the drain of an exited command's pipe may take before its output is abandoned.
///
/// Node resolves on `close`, a daemonised descendant holding the pipe would keep that from firing;
/// the original has no drain timeout because it never owns the pipe. A short one keeps the port from
/// hanging on a descendant that inherited stdout.
pub const DRAIN_GRACE: Duration = Duration::from_millis(100);

/// How a clipboard command is invoked.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ClipboardCommandOptions {
    /// Text for the tool's stdin, which is `Some` for a writer. When absent, stdin is a pipe the
    /// caller never writes and the child sees EOF, which is Node's `"pipe"` with `.end()`.
    pub input: Option<String>,
    /// The timeout in milliseconds. `None` is [`DEFAULT_TIMEOUT_MS`].
    pub timeout_ms: Option<u64>,
    /// The output ceiling in bytes. `None` is [`DEFAULT_MAX_BUFFER_BYTES`].
    pub max_buffer_bytes: Option<usize>,
    /// The environment, or `None` for the parent's. A trust boundary, so it is passed in.
    pub env: Option<BTreeMap<String, String>>,
}

/// Why a clipboard command produced no output.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClipboardError {
    /// The tool could not be started at all.
    Spawn(String),
    /// It exited non-zero or was killed by a signal.
    Failed,
    /// The timeout expired and it was killed.
    TimedOut,
    /// It wrote more than the ceiling and the read was abandoned.
    TooLarge,
}

/// `runClipboardCommand`: the tool's stdout, or `None` when it failed in any way.
///
/// The result is `Result<Vec<u8>, ClipboardError>` rather than `Option` so a caller can tell a timeout
/// from a missing tool; the original's callers only test for `undefined`, which is
/// [`Option::is_none`] on this signature's `Err`.
pub async fn run_clipboard_command(
    command: &str,
    args: &[String],
    options: &ClipboardCommandOptions,
) -> Result<Vec<u8>, ClipboardError> {
    let timeout = Duration::from_millis(options.timeout_ms.unwrap_or(DEFAULT_TIMEOUT_MS));
    let ceiling = options.max_buffer_bytes.unwrap_or(DEFAULT_MAX_BUFFER_BYTES);

    let mut process = Command::new(command);
    process
        .args(args)
        // The cwd is `/`, not the inherited one: a WSL launcher fails from a long UNC path and a
        // clipboard tool ignores the cwd. On Windows that is the current drive's root, as Node's `"/"`
        // resolves there.
        .current_dir(root_directory())
        .stdin(if options.input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    if let Some(env) = &options.env {
        process.env_clear();
        process.envs(env);
    }
    // Detach so a daemonising writer leaves dpi's process group. Windows has no equivalent, and Node's
    // `detached` is false there too.
    #[cfg(unix)]
    process.process_group(0);

    let mut child = process
        .spawn()
        .map_err(|error| ClipboardError::Spawn(error.to_string()))?;

    if let Some(input) = &options.input {
        if let Some(mut stdin) = child.stdin.take() {
            // A writer may exit before consuming all of its input, which is not an error.
            let _ = tokio::io::AsyncWriteExt::write_all(&mut stdin, input.as_bytes()).await;
        }
    }

    // The reader is a task of its own because the wait below must be able to answer while a
    // daemonising writer still holds the pipe open: Node reports the two as `close` and `exit`.
    let reader = child.stdout.take().map(|mut stdout| {
        tokio::spawn(async move {
            let mut collected = Vec::new();
            let mut buffer = [0u8; 8192];
            loop {
                match tokio::io::AsyncReadExt::read(&mut stdout, &mut buffer).await {
                    Ok(0) => return collected,
                    Ok(count) => {
                        collected.extend_from_slice(&buffer[..count]);
                        if collected.len() > ceiling {
                            return collected;
                        }
                    }
                    // A read error is the end of the pipe, which is what Node's `close` reports.
                    Err(_) => return collected,
                }
            }
        })
    });

    let status = match tokio::time::timeout(timeout, child.wait()).await {
        Err(_) => {
            // The original kills the child on timeout and reports `undefined`.
            let _ = child.kill().await;
            if let Some(reader) = reader {
                reader.abort();
            }
            return Err(ClipboardError::TimedOut);
        }
        Ok(Err(error)) => return Err(ClipboardError::Spawn(error.to_string())),
        Ok(Ok(status)) => status,
    };

    // Once the process exited, the pipe is what is left to drain; a descendant holding it open is not
    // this command's output, so the drain gets its own short budget.
    let collected = match reader {
        Some(reader) => match tokio::time::timeout(DRAIN_GRACE, reader).await {
            Ok(Ok(collected)) => collected,
            Ok(Err(_)) => Vec::new(),
            Err(_) => Vec::new(),
        },
        None => Vec::new(),
    };

    if collected.len() > ceiling {
        return Err(ClipboardError::TooLarge);
    }
    if status.success() {
        Ok(collected)
    } else {
        Err(ClipboardError::Failed)
    }
}

/// The directory a clipboard tool runs from: `/` on POSIX, the drive root elsewhere.
fn root_directory() -> PathBuf {
    PathBuf::from("/")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_successful_command_returns_its_stdout() {
        // `printf` is in every POSIX userland the workspace targets; the test skips on Windows.
        #[cfg(unix)]
        {
            let output = run_clipboard_command(
                "sh",
                &["-c".to_owned(), "printf hello".to_owned()],
                &ClipboardCommandOptions::default(),
            )
            .await
            .expect("printf succeeds");
            assert_eq!(output, b"hello");
        }
    }

    #[tokio::test]
    async fn a_non_zero_exit_is_a_failure() {
        #[cfg(unix)]
        {
            let result = run_clipboard_command(
                "sh",
                &["-c".to_owned(), "printf x; exit 3".to_owned()],
                &ClipboardCommandOptions::default(),
            )
            .await;
            assert_eq!(result, Err(ClipboardError::Failed));
        }
    }

    #[tokio::test]
    async fn a_missing_tool_is_a_spawn_error() {
        let result = run_clipboard_command(
            "dpi-no-such-clipboard-tool",
            &[],
            &ClipboardCommandOptions::default(),
        )
        .await;
        assert!(matches!(result, Err(ClipboardError::Spawn(_))));
    }

    #[tokio::test]
    async fn an_oversize_write_aborts_the_read() {
        #[cfg(unix)]
        {
            let options = ClipboardCommandOptions {
                max_buffer_bytes: Some(4),
                ..ClipboardCommandOptions::default()
            };
            let result = run_clipboard_command(
                "sh",
                &["-c".to_owned(), "printf 123456789".to_owned()],
                &options,
            )
            .await;
            assert_eq!(result, Err(ClipboardError::TooLarge));
        }
    }

    #[tokio::test]
    async fn a_slow_command_times_out() {
        #[cfg(unix)]
        {
            let options = ClipboardCommandOptions {
                timeout_ms: Some(20),
                ..ClipboardCommandOptions::default()
            };
            let result =
                run_clipboard_command("sh", &["-c".to_owned(), "sleep 5".to_owned()], &options)
                    .await;
            assert_eq!(result, Err(ClipboardError::TimedOut));
        }
    }
}

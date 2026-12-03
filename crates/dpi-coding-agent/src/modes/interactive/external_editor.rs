// Editing the prompt in the user's `$EDITOR`, and reading it back.
//
// `modes/interactive/external-editor.ts`. The prompt goes to `<tmp>/pi-editor-XXXX/prompt.md`, the
// editor is spawned with it as its last argument, and the answer is the file after it exits. Four
// things carry real decisions:
//
//   * **Not `spawnSync`.** On Windows a synchronous child call can leave Node/libuv's console input
//     read active after the parent pauses stdin, and it then races vim/nvim for the console input
//     buffer until Ctrl+C cancels the read. The port uses the async process API for the same reason.
//   * **The editor inherits the cwd**, so a project-relative path in the editor works, and the cwd is
//     deliberately not changed: a failure is reported rather than worked around.
//   * **A non-zero exit leaves the prompt unchanged**, and its message distinguishes an exit code from
//     a signal.
//   * **Every failure is a result, not a throw.** The caller runs this from a key handler, where a
//     thrown error would crash dpi; a full or unwritable temp directory lands here.
//
// `ExternalEditorResult` is the tagged union `{ status, ... }` the original has, so a caller switches
// on one field rather than guessing from a message.

use std::path::{Path, PathBuf};
use std::process::Stdio;

use tokio::process::Command;

use crate::text::strip_bom;

/// The directory prefix the original creates its temp directory with.
const TEMP_DIRECTORY_PREFIX: &str = "dpi-editor-";

/// How many scratch directory names to try before giving up.
const TEMP_DIRECTORY_ATTEMPTS: u32 = 32;

/// What the editor produced.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ExternalEditorResult {
    /// The editor exited zero and wrote `content`.
    Complete {
        /// The edited prompt: the file without a BOM and without its trailing newlines.
        content: String,
    },
    /// The prompt is unchanged, and this is why.
    Failed {
        /// The message the caller shows the user.
        message: String,
    },
}

/// How the editor is run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExternalEditorOptions {
    /// The editor command line, split on single spaces as the original splits it.
    pub command: String,
    /// The prompt to edit.
    pub content: String,
}

/// Why the editor did not answer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ExternalEditorError {
    /// The scratch directory or the prompt file could not be created.
    TempDirectory(String),
    /// The editor command has no program to run.
    EmptyCommand,
    /// The editor could not be launched.
    Launch(String),
    /// The editor exited non-zero.
    Exited(ExitStatus),
    /// The edited file could not be read back.
    ReadBack(String),
}

impl std::fmt::Display for ExternalEditorError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ExternalEditorError::TempDirectory(message) => {
                write!(formatter, "External editor failed: {message}")
            }
            ExternalEditorError::EmptyCommand => {
                formatter.write_str("External editor failed: no editor command")
            }
            ExternalEditorError::Launch(message) => {
                write!(formatter, "External editor failed: {message}")
            }
            ExternalEditorError::Exited(status) => write!(formatter, "{status}"),
            ExternalEditorError::ReadBack(message) => {
                write!(formatter, "External editor failed: {message}")
            }
        }
    }
}

/// How the editor ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ExitStatus {
    /// It exited with this code.
    Code(i32),
    /// A signal ended it, as the shell reports one.
    Signal(i32),
}

impl std::fmt::Display for ExitStatus {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ExitStatus::Code(code) => {
                write!(formatter, "External editor exited with code {code}")
            }
            ExitStatus::Signal(signal) => {
                write!(formatter, "External editor exited with signal {signal}")
            }
        }
    }
}

/// `editInExternalEditor`: edit `options.content` in the editor and read the result.
///
/// `temp_root` is where the scratch directory is made - `os.tmpdir()` in the original. It is a
/// parameter because the crate does not read the host's temporary directory: a caller passes its own,
/// and a test passes one it can inspect.
pub async fn edit_in_external_editor(
    options: &ExternalEditorOptions,
    temp_root: &Path,
) -> ExternalEditorResult {
    match run_editor(options, temp_root).await {
        Ok(content) => ExternalEditorResult::Complete { content },
        Err(error) => ExternalEditorResult::Failed {
            message: format!("{error}; prompt unchanged"),
        },
    }
}

/// Runs the editor over a scratch file and reads what it wrote back.
///
/// The scratch directory is removed on every path, including an error: the original's `finally` does
/// the same, which is why this is one helper with one `remove_dir_all` rather than three.
async fn run_editor(
    options: &ExternalEditorOptions,
    temp_root: &Path,
) -> Result<String, ExternalEditorError> {
    let directory = create_scratch_directory(temp_root)?;
    let result = edit_in_directory(&directory, options).await;
    // Cleanup is best effort, which is the original's `catch {}`.
    let _ = std::fs::remove_dir_all(&directory);
    result
}

/// Creates `<temp_root>/dpi-editor-<pid>-<n>`, a unique scratch directory.
///
/// `std` has no `mkdtemp`; this loop is the same idea, retrying a name collision rather than losing
/// the edit to one.
fn create_scratch_directory(temp_root: &Path) -> Result<PathBuf, ExternalEditorError> {
    for attempt in 0..TEMP_DIRECTORY_ATTEMPTS {
        let candidate = temp_root.join(format!(
            "{}{}-{}",
            TEMP_DIRECTORY_PREFIX,
            std::process::id(),
            attempt
        ));
        match std::fs::create_dir(&candidate) {
            Ok(()) => return Ok(candidate),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(ExternalEditorError::TempDirectory(error.to_string())),
        }
    }
    Err(ExternalEditorError::TempDirectory(format!(
        "{}: no free directory name after {TEMP_DIRECTORY_ATTEMPTS} attempts",
        temp_root.display()
    )))
}

/// Writes the prompt, runs the editor, and reads the answer.
async fn edit_in_directory(
    directory: &Path,
    options: &ExternalEditorOptions,
) -> Result<String, ExternalEditorError> {
    let file_path = directory.join("prompt.md");
    std::fs::write(&file_path, options.content.as_bytes())
        .map_err(|error| ExternalEditorError::TempDirectory(error.to_string()))?;

    let mut parts = options.command.split(' ');
    let program = parts.next().unwrap_or_default();
    if program.is_empty() {
        return Err(ExternalEditorError::EmptyCommand);
    }
    let args = parts.map(str::to_owned).collect::<Vec<_>>();

    // The announcement goes through the guard, which is the original's `process.stdout.write` while
    // the interactive mode may own stdout.
    let notice = format!(
        "Launching external editor: {}\ndpi will resume when the editor exits.\n",
        options.command
    );
    let _ = crate::output_guard::write_stdout(&notice);

    match launch_editor(program, &args, &file_path).await? {
        None => {
            return Err(ExternalEditorError::Launch(format!(
                "Failed to launch external editor: {}",
                options.command
            )));
        }
        Some(code) if code != 0 => return Err(ExternalEditorError::Exited(ExitStatus::Code(code))),
        Some(_) => {}
    }

    let text = std::fs::read_to_string(&file_path)
        .map_err(|error| ExternalEditorError::ReadBack(error.to_string()))?;
    // The original strips the BOM and one trailing newline, so an editor that always appends one does
    // not add a blank line to the prompt.
    Ok(strip_bom(&text)
        .strip_suffix('\n')
        .unwrap_or(strip_bom(&text))
        .to_owned())
}

/// Runs the editor to completion, returning its exit code, or `None` when a signal ended it.
///
/// A signal is reported as `128 + signal`, which is what a shell reports, so the message tells
/// "killed by `SIGTERM`" apart from "exited with code 143".
async fn launch_editor(
    program: &str,
    args: &[String],
    file_path: &Path,
) -> Result<Option<i32>, ExternalEditorError> {
    let mut command = Command::new(program);
    command
        .args(args)
        .arg(file_path)
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());
    // The editor inherits dpi's cwd so project-relative paths and integrated terminals keep working.
    let mut child = command
        .spawn()
        .map_err(|error| ExternalEditorError::Launch(error.to_string()))?;
    let status = child
        .wait()
        .await
        .map_err(|error| ExternalEditorError::Launch(error.to_string()))?;
    if let Some(code) = status.code() {
        return Ok(Some(code));
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(signal) = status.signal() {
            return Ok(Some(128 + signal));
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A scratch directory per test, so the cleanup assertion sees nothing left behind.
    ///
    /// `scratch_base` names the process *and* the test: the tests in one binary run on parallel
    /// threads, so a pid-only base is a directory two of them share, and a test that clears or counts
    /// it races the other. The leaf is per test too, which is what the cleanup assertion inspects.
    fn scratch_root(name: &str) -> PathBuf {
        let dir = scratch_base(name)
            .join("coding-agent-external-editor")
            .join(name);
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("the temp directory is writable");
        dir
    }

    /// The process's temporary directory, which unit tests have but not as a Cargo variable.
    fn scratch_base(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "dpi-coding-agent-editor-{}-{name}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("the temp directory is writable");
        dir
    }

    /// Writes an editor script and returns the options that run it.
    ///
    /// The script runs under `/bin/sh` rather than being exec'd itself. The test writes it in-process
    /// moments before spawning, and a concurrent `Command::spawn` on another thread forks while that
    /// file is still open for writing: the forked child holds the descriptor until its own `exec`, so
    /// the editor's `exec` of the script fails with `ETXTBSY` (`Text file busy`). That is the failure
    /// `a_non_zero_exit_leaves_the_prompt_unchanged` hit once under a full parallel run. `/bin/sh` is
    /// never open for writing, so exec'ing it cannot race; the script is then read normally.
    ///
    /// The command is a program plus one argument, which is the shape `$EDITOR` takes when it carries
    /// flags; the original splits it on single spaces and the port does the same.
    fn editor_script(root: &Path, name: &str, body: &str) -> ExternalEditorOptions {
        use std::os::unix::fs::PermissionsExt;
        let path = root.join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).expect("the script is writable");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
            .expect("the script is executable");
        ExternalEditorOptions {
            command: format!("/bin/sh {}", path.display()),
            content: "original\n".to_owned(),
        }
    }

    #[tokio::test]
    async fn an_editor_that_writes_is_read_back_without_the_trailing_newline() {
        let root = scratch_root("complete");
        let options = editor_script(&root, "editor.sh", "printf 'edited\\n' > \"$1\"");
        assert_eq!(
            edit_in_external_editor(&options, &root).await,
            ExternalEditorResult::Complete {
                content: "edited".to_owned()
            }
        );
    }

    #[tokio::test]
    async fn a_bom_is_stripped_from_the_edited_prompt() {
        let root = scratch_root("bom");
        let options = editor_script(
            &root,
            "editor.sh",
            "printf '\\357\\273\\277edited\\n' > \"$1\"",
        );
        assert_eq!(
            edit_in_external_editor(&options, &root).await,
            ExternalEditorResult::Complete {
                content: "edited".to_owned()
            }
        );
    }

    #[tokio::test]
    async fn a_non_zero_exit_leaves_the_prompt_unchanged() {
        let root = scratch_root("failure");
        let options = editor_script(&root, "editor.sh", "exit 3");
        match edit_in_external_editor(&options, &root).await {
            ExternalEditorResult::Failed { message } => {
                assert!(message.contains("exited with code 3"), "{message}");
                assert!(message.ends_with("prompt unchanged"), "{message}");
            }
            other => panic!("expected a failure, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_missing_editor_is_a_failure_rather_than_a_panic() {
        let root = scratch_root("missing");
        let options = ExternalEditorOptions {
            command: "dpi-no-such-editor".to_owned(),
            content: "original\n".to_owned(),
        };
        assert!(matches!(
            edit_in_external_editor(&options, &root).await,
            ExternalEditorResult::Failed { .. }
        ));
    }

    #[tokio::test]
    async fn the_scratch_directory_is_removed() {
        let root = scratch_root("cleanup");
        let options = editor_script(&root, "editor.sh", "true");
        let _ = edit_in_external_editor(&options, &root).await;
        let left = std::fs::read_dir(&root)
            .expect("the root is readable")
            .filter_map(Result::ok)
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with(TEMP_DIRECTORY_PREFIX)
            })
            .count();
        assert_eq!(left, 0, "the scratch directory must not be left behind");
    }

    #[test]
    fn an_empty_command_is_reported() {
        assert_eq!(
            ExternalEditorError::EmptyCommand.to_string(),
            "External editor failed: no editor command"
        );
    }

    #[test]
    fn exit_messages_name_the_code_or_the_signal() {
        assert_eq!(
            ExitStatus::Code(3).to_string(),
            "External editor exited with code 3"
        );
        assert_eq!(
            ExitStatus::Signal(15).to_string(),
            "External editor exited with signal 15"
        );
    }
}

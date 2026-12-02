// The shell a command runs in, the environment it runs with, and killing what it started.
//
// `utils/shell.ts`. The resolution order is the original's, including the Windows one: a user's
// `shellPath`, then Git Bash (known directories, then the installation the `git.exe` on PATH
// reports, then any `bash.exe` on PATH), then on Unix `/bin/bash`, `bash` on PATH, and finally `sh`.
// Git Bash for Windows is preferred because `usr\bin\bash.exe` on its own cannot find tools such as
// `ls`, while `bin\bash.exe` sets `MSYSTEM` and `PATH`.
//
// ## Deviations
//
//   * **`process.kill` is `kill(1)`.** `libc` is not a dependency of this crate and `unsafe` is
//     denied, so a signal to a process group is sent by running the system's `kill`; the fallback to
//     a single process, and the `SIGSTOP`-before-`SIGKILL` order on macOS, are the original's.
//   * **No timeout on the executable lookup.** `spawnSync` is given five seconds; `std::process` has
//     no timeout, so a `which` that hangs hangs the caller. The lookup is used once per run.
//   * **`get_shell_env` takes the bin directory.** The original reads it from `config.ts`'s
//     `getBinDir()`, which is not part of this slice, so the caller supplies it.
//   * **`commandTransport` is explicit.** The original omits the field for the usual `-c` case; here
//     it is a value and the default is [`CommandTransport::Argv`].

use std::collections::{BTreeMap, HashSet};
use std::path::Path;
use std::process::Stdio;
use std::sync::{LazyLock, Mutex};

/// The arguments every PowerShell invocation gets.
pub const POWERSHELL_ARGS: [&str; 5] = [
    "-NoProfile",
    "-NonInteractive",
    "-ExecutionPolicy",
    "Bypass",
    "-Command",
];

/// How a command is handed to the shell.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CommandTransport {
    /// As the final argument after `-c`, which is the usual case.
    #[default]
    Argv,
    /// On standard input after `-s`, which a legacy WSL bash launcher needs.
    Stdin,
}

/// A shell executable and the arguments that make it run a command.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShellConfig {
    /// The executable.
    pub shell: String,
    /// Its arguments, before the command.
    pub args: Vec<String>,
    /// How the command is passed.
    pub command_transport: CommandTransport,
}

/// Why a shell could not be resolved.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ShellError {
    /// A `shellPath` was configured but does not exist.
    CustomPathNotFound {
        /// The configured path.
        path: String,
    },
    /// No bash was found on Windows.
    NoBashShell {
        /// The Git Bash paths that were tried, in order.
        searched: Vec<String>,
    },
    /// PowerShell was asked for on a platform that does not have it.
    PowerShellRequiresWindows,
    /// No PowerShell executable was found.
    NoPowerShell,
}

impl std::fmt::Display for ShellError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ShellError::CustomPathNotFound { path } => {
                write!(formatter, "Custom shell path not found: {path}")
            }
            ShellError::NoBashShell { searched } => {
                formatter.write_str(
                    "No bash shell found. Options:\n  1. Install Git for Windows: https://git-scm.com/download/win\n  2. Add your bash to PATH (Cygwin, MSYS2, etc.)\n  3. Set shellPath in settings.json\n\nSearched Git Bash in:\n",
                )?;
                for path in searched {
                    writeln!(formatter, "  {path}")?;
                }
                formatter.write_str("  the Git for Windows installation of git.exe on PATH")
            }
            ShellError::PowerShellRequiresWindows => {
                formatter.write_str("The powershell tool is only available on Windows.")
            }
            ShellError::NoPowerShell => formatter.write_str(
                "No PowerShell executable found. Install PowerShell or add powershell.exe/pwsh.exe to PATH.",
            ),
        }
    }
}

impl std::error::Error for ShellError {}

/// Where `git.exe` reports its POSIX shell, relative to the installation root.
const GIT_FOR_WINDOWS_SHELL_SUFFIX: &str = "usr\\bin\\sh.exe";

/// The detached children that must be killed when the parent shuts down.
static TRACKED_DETACHED_CHILD_PIDS: LazyLock<Mutex<HashSet<u32>>> =
    LazyLock::new(|| Mutex::new(HashSet::new()));

/// Resolves the shell configuration for this platform, honouring an explicit shell path.
pub fn get_shell_config(custom_shell_path: Option<&str>) -> Result<ShellConfig, ShellError> {
    if let Some(path) = custom_shell_path {
        if path_exists(path) {
            return Ok(bash_shell_config(path));
        }
        return Err(ShellError::CustomPathNotFound {
            path: path.to_owned(),
        });
    }

    if cfg!(windows) {
        return windows_shell_config();
    }

    if path_exists("/bin/bash") {
        return Ok(bash_shell_config("/bin/bash"));
    }
    if let Some(bash) = find_executable_on_path("bash") {
        return Ok(bash_shell_config(&bash));
    }
    Ok(ShellConfig {
        shell: "sh".to_owned(),
        args: vec!["-c".to_owned()],
        command_transport: CommandTransport::Argv,
    })
}

/// Resolves PowerShell, preferring PowerShell 7 when it is installed.
///
/// Windows only: elsewhere the original throws, because the tool it serves does not exist there.
pub fn get_power_shell_config() -> Result<ShellConfig, ShellError> {
    if !cfg!(windows) {
        return Err(ShellError::PowerShellRequiresWindows);
    }

    let mut shell = find_executable_on_path("pwsh.exe");
    if shell.is_none() {
        // Installation directories may be on any drive and need not be on PATH.
        if let Some(program_files) = non_empty_env("ProgramFiles") {
            let candidate = win32_join(&program_files, "PowerShell\\7\\pwsh.exe");
            if path_exists(&candidate) {
                shell = Some(candidate);
            }
        }
    }
    if shell.is_none() {
        shell = find_executable_on_path("powershell.exe");
    }
    if shell.is_none() {
        if let Some(system_root) = non_empty_env("SystemRoot") {
            let candidate = win32_join(
                &system_root,
                "System32\\WindowsPowerShell\\v1.0\\powershell.exe",
            );
            if path_exists(&candidate) {
                shell = Some(candidate);
            }
        }
    }

    let Some(shell) = shell else {
        return Err(ShellError::NoPowerShell);
    };
    Ok(ShellConfig {
        shell,
        args: POWERSHELL_ARGS
            .iter()
            .map(|argument| (*argument).to_owned())
            .collect(),
        command_transport: CommandTransport::Argv,
    })
}

/// The process environment with `bin_dir` first on `PATH`.
///
/// `bin_dir` is what `getBinDir()` computes in `config.ts`; that module is not part of this slice, so
/// the caller supplies it. A key whose name differs only in case (`Path` on Windows) is updated
/// rather than duplicated.
#[must_use]
pub fn get_shell_env(bin_dir: &Path) -> BTreeMap<String, String> {
    let mut environment: BTreeMap<String, String> = std::env::vars_os()
        .map(|(key, value)| {
            (
                key.to_string_lossy().into_owned(),
                value.to_string_lossy().into_owned(),
            )
        })
        .collect();
    let path_key = environment
        .keys()
        .find(|key| key.eq_ignore_ascii_case("path"))
        .cloned()
        .unwrap_or_else(|| "PATH".to_owned());
    let current = environment.get(&path_key).cloned().unwrap_or_default();
    let separator = if cfg!(windows) { ';' } else { ':' };
    let bin = bin_dir.to_string_lossy();
    let present = current
        .split(separator)
        .any(|entry| !entry.is_empty() && entry == bin);
    if !present {
        let updated = if current.is_empty() {
            bin.into_owned()
        } else {
            format!("{bin}{separator}{current}")
        };
        environment.insert(path_key, updated);
    }
    environment
}

/// Removes the characters that crash a width calculation or corrupt a terminal.
///
/// Control characters other than tab, newline and carriage return are dropped, and so are the
/// interlinear annotation characters U+FFF9..U+FFFB, which a width calculation mishandles. Every
/// removed code point is a single UTF-16 unit, so no surrogate pair is ever split.
#[must_use]
pub fn sanitize_binary_output(text: &str) -> String {
    text.chars()
        .filter(|character| {
            !matches!(
                character,
                '\u{0}'..='\u{8}' | '\u{B}' | '\u{C}' | '\u{E}'..='\u{1F}' | '\u{FFF9}'..='\u{FFFB}'
            )
        })
        .collect()
}

/// Starts tracking a detached child so a shutdown can kill it.
pub fn track_detached_child_pid(pid: u32) {
    TRACKED_DETACHED_CHILD_PIDS
        .lock()
        .expect("the detached child registry is not poisoned")
        .insert(pid);
}

/// Stops tracking a detached child that exited on its own.
pub fn untrack_detached_child_pid(pid: u32) {
    TRACKED_DETACHED_CHILD_PIDS
        .lock()
        .expect("the detached child registry is not poisoned")
        .remove(&pid);
}

/// Kills every tracked shell process tree and forgets them.
pub fn kill_tracked_detached_children() {
    let mut tracked = TRACKED_DETACHED_CHILD_PIDS
        .lock()
        .expect("the detached child registry is not poisoned");
    if tracked.is_empty() {
        return;
    }
    if cfg!(windows) {
        // Callers exit right after this. Exiting kills the shell's job object, and `taskkill /T` then
        // no longer finds its descendants, so this waits for taskkill to finish.
        let mut command = std::process::Command::new(taskkill_path());
        command.args(["/F", "/T"]);
        for pid in tracked.iter() {
            command.arg("/PID").arg(pid.to_string());
        }
        let _ = command.stdout(Stdio::null()).stderr(Stdio::null()).status();
    } else {
        for pid in tracked.iter() {
            kill_process_tree(*pid);
        }
    }
    tracked.clear();
}

/// Kills a process and its children, using the process group where the platform has one.
pub fn kill_process_tree(pid: u32) {
    if cfg!(windows) {
        let _ = std::process::Command::new(taskkill_path())
            .args(["/F", "/T", "/PID", &pid.to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        return;
    }
    // macOS signals group members individually after releasing the group lock, so a killed child can
    // wake its waiting shell before the shell is signalled. Stopping the group first narrows that
    // window; it is best effort, not an atomic freeze. Linux holds its task list lock across group
    // signalling, so it needs no stop.
    if cfg!(target_os = "macos") {
        let _ = kill_command(&["-STOP", &format!("-{pid}")]);
    }
    if kill_command(&["-KILL", &format!("-{pid}")]).is_err() {
        let _ = kill_command(&["-KILL", &pid.to_string()]);
    }
}

/// Resolves the Windows shell: known Git Bash directories first, then git's own, then any bash.
fn windows_shell_config() -> Result<ShellConfig, ShellError> {
    let mut searched = Vec::new();
    if let Some(program_files) = non_empty_env("ProgramFiles") {
        searched.push(win32_join(&program_files, "Git\\bin\\bash.exe"));
    }
    if let Some(program_files_x86) = non_empty_env("ProgramFiles(x86)") {
        searched.push(win32_join(&program_files_x86, "Git\\bin\\bash.exe"));
    }
    for path in &searched {
        if path_exists(path) {
            return Ok(bash_shell_config(path));
        }
    }

    // Git Bash installed elsewhere, found through git on PATH. This must precede the generic
    // `bash.exe` lookup, which usually finds the WSL launcher in System32 first.
    if let Some(git_bash) = find_git_bash_of_git_on_path() {
        return Ok(bash_shell_config(&git_bash));
    }
    if let Some(bash) = find_executable_on_path("bash.exe") {
        return Ok(bash_shell_config(&bash));
    }
    Err(ShellError::NoBashShell { searched })
}

/// The configuration for a bash: `-s` with the command on stdin for a legacy WSL launcher, `-c`
/// otherwise.
fn bash_shell_config(shell: &str) -> ShellConfig {
    if is_legacy_wsl_bash_path(shell) {
        ShellConfig {
            shell: shell.to_owned(),
            args: vec!["-s".to_owned()],
            command_transport: CommandTransport::Stdin,
        }
    } else {
        ShellConfig {
            shell: shell.to_owned(),
            args: vec!["-c".to_owned()],
            command_transport: CommandTransport::Argv,
        }
    }
}

/// Whether a path is the WSL launcher Windows ships in System32.
///
/// That launcher does not read a command from `-c`; it reads a script from standard input.
fn is_legacy_wsl_bash_path(path: &str) -> bool {
    let normalized = win32_normalize(path).to_lowercase();
    match non_empty_env("SystemRoot") {
        Some(system_root) => {
            if !has_drive_prefix(&system_root) {
                return false;
            }
            ["System32", "Sysnative"].iter().any(|directory| {
                normalized
                    == win32_normalize(&format!("{system_root}\\{directory}\\bash.exe"))
                        .to_lowercase()
            })
        }
        // Conventional launcher paths only when the Windows directory is unknown.
        None => strip_drive_prefix(&normalized).is_some_and(|rest| {
            matches!(
                rest,
                "windows\\system32\\bash.exe" | "windows\\sysnative\\bash.exe"
            )
        }),
    }
}

/// The Git Bash that belongs to the `git.exe` on PATH, if there is one.
///
/// Git itself reports where it is installed (`git var GIT_SHELL_PATH`), so any installation
/// directory and PATH layout works. The launcher returned is `<root>\bin\bash.exe`, not the shell git
/// reports: that one sets up `MSYSTEM` and PATH, without which `usr\bin\bash.exe` cannot find tools.
fn find_git_bash_of_git_on_path() -> Option<String> {
    let git = find_executable_on_path("git.exe")?;
    let output = std::process::Command::new(&git)
        .args(["var", "GIT_SHELL_PATH"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let reported = String::from_utf8_lossy(&output.stdout);
    let git_shell = win32_normalize(reported.trim());
    let suffix = format!("\\{GIT_FOR_WINDOWS_SHELL_SUFFIX}");
    let suffix_start = git_shell.len().checked_sub(suffix.len())?;
    if !git_shell
        .get(suffix_start..)
        .is_some_and(|tail| tail.eq_ignore_ascii_case(&suffix))
    {
        return None;
    }
    let bash = win32_join(git_shell.get(..suffix_start)?, "bin\\bash.exe");
    path_exists(&bash).then_some(bash)
}

/// Finds an executable with `where` on Windows and `which` elsewhere, trusting its answer.
fn find_executable_on_path(executable: &str) -> Option<String> {
    let tool = if cfg!(windows) { "where" } else { "which" };
    let output = std::process::Command::new(tool)
        .arg(executable)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let first = stdout.trim().lines().next()?.trim();
    if first.is_empty() {
        return None;
    }
    // Windows' `where` can report a shim that is not runnable; Unix's `which` handles Termux and
    // special filesystems, so its answer is taken as it is.
    if cfg!(windows) && !path_exists(first) {
        return None;
    }
    Some(first.to_owned())
}

/// The taskkill shipped with Windows, addressed directly so clean-up does not depend on PATH.
fn taskkill_path() -> String {
    let system_root = non_empty_env("SystemRoot").unwrap_or_else(|| "C:\\Windows".to_owned());
    win32_join(&system_root, "System32\\taskkill.exe")
}

/// Runs `kill` with the given arguments, reporting a non-zero exit as an error.
fn kill_command(args: &[&str]) -> std::io::Result<()> {
    let status = std::process::Command::new(kill_binary())
        .args(args)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()?;
    if status.success() {
        Ok(())
    } else {
        Err(std::io::Error::other("kill failed"))
    }
}

/// The `kill` binary: the system one when it exists, so PATH is not consulted.
fn kill_binary() -> &'static str {
    if Path::new("/bin/kill").exists() {
        "/bin/kill"
    } else {
        "kill"
    }
}

/// Whether an environment variable is set to something other than the empty string.
fn non_empty_env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|value| !value.is_empty())
}

/// Whether `file_path` exists, as `accessSync(path, F_OK)` answers.
fn path_exists(file_path: &str) -> bool {
    Path::new(file_path).exists()
}

/// Whether a path starts with a drive letter and a separator.
fn has_drive_prefix(path: &str) -> bool {
    let bytes = path.as_bytes();
    bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/')
}

/// The part of a path after `C:\`, when it starts that way.
fn strip_drive_prefix(path: &str) -> Option<&str> {
    has_drive_prefix(path).then(|| &path[3..])
}

/// Joins two Windows path fragments with a backslash and collapses the result.
fn win32_join(left: &str, right: &str) -> String {
    win32_normalize(&format!("{left}\\{right}"))
}

/// `win32.normalize`: forward slashes to backslashes, `.` and `..` folded away.
fn win32_normalize(path: &str) -> String {
    let replaced = path.replace('/', "\\");
    let (prefix, rest) = match has_drive_prefix(&replaced) {
        true => (&replaced[..2], &replaced[2..]),
        false => ("", replaced.as_str()),
    };
    let mut parts: Vec<&str> = Vec::new();
    for part in rest.split('\\') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            other => parts.push(other),
        }
    }
    if prefix.is_empty() {
        parts.join("\\")
    } else {
        format!("{prefix}\\{}", parts.join("\\"))
    }
}

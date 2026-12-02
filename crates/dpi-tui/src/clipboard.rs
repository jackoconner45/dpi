// Clipboard access, replacing the Node N-API addon the original loads.
//
// The original resolves a compiled `.node` addon (`native-platform.ts` plus
// `native-module-path.ts`) that talks to the platform clipboard through C: X11 selections on Linux,
// `NSPasteboard` on macOS, the Win32 clipboard on Windows. A pure-Rust crate has no addon to load,
// and the addon itself falls back to command-line tools on Linux to keep clipboard ownership alive,
// so this port goes straight to the tools the platforms ship.
//
// The three-way result matters and is preserved exactly:
//
//   * `Unavailable` is the original's `undefined`: this platform or session cannot read that kind.
//   * `Empty` is the original's `null`: the clipboard is readable but holds nothing of that kind.
//   * `Err(ClipboardError)` is the original's rejected promise: the transfer failed.
//
// A caller that has a better source (a GUI toolkit, a headless test) implements the trait itself;
// [`native_clipboard`] returns the command-backed implementation for the current platform.

use std::io::Write;
use std::process::{Command, Stdio};

/// What the clipboard holds, mirroring the original's `undefined` / `null` / value distinction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClipboardContent<T> {
    /// The capability does not exist here: no tool, unsupported platform, or no display.
    Unavailable,
    /// Readable, but nothing of this kind is on the clipboard.
    Empty,
    /// The clipboard contents.
    Value(T),
}

/// A clipboard transfer failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClipboardError {
    pub message: String,
}

impl std::fmt::Display for ClipboardError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "clipboard transfer failed: {}", self.message)
    }
}

impl std::error::Error for ClipboardError {}

/// The clipboard surface the original exposes through its native helper.
pub trait NativeClipboard {
    /// Text on the clipboard.
    fn get_text(&self) -> Result<ClipboardContent<String>, ClipboardError>;

    /// An image on the clipboard, as encoded bytes.
    fn get_image(&self) -> Result<ClipboardContent<Vec<u8>>, ClipboardError>;

    /// POSIX paths of the file URLs on the clipboard.
    ///
    /// Unsupported platforms report `Unavailable`; a supported one with no files reports `Empty`.
    fn get_file_paths(&self) -> Result<ClipboardContent<Vec<String>>, ClipboardError>;

    /// Put text on the clipboard.
    ///
    /// A platform whose clipboard is owned by a process rather than a server reports `Unavailable`
    /// rather than blocking, which is why the original marks this optional.
    fn set_text(&self, text: &str) -> Result<(), ClipboardError>;
}

/// The command-backed clipboard for this platform.
///
/// Returns `None` on a platform this module does not implement, so a caller can fall back to its own
/// source rather than silently reading nothing.
pub fn native_clipboard() -> Option<Box<dyn NativeClipboard>> {
    #[cfg(target_os = "linux")]
    {
        Some(Box::new(UnixClipboard::linux()))
    }
    #[cfg(target_os = "macos")]
    {
        Some(Box::new(UnixClipboard::macos()))
    }
    #[cfg(target_os = "windows")]
    {
        Some(Box::new(WindowsClipboard))
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    {
        None
    }
}

/// Run a command and return its stdout, or `None` when the program is missing.
fn run(program: &str, args: &[&str]) -> Option<Result<Vec<u8>, ClipboardError>> {
    let output = match Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
    {
        Ok(output) => output,
        // A missing program is "this tool is not here", not a transfer failure.
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
        Err(error) => {
            return Some(Err(ClipboardError {
                message: format!("{program}: {error}"),
            }));
        }
    };
    if !output.status.success() {
        return Some(Err(ClipboardError {
            message: format!("{program} exited with {}", output.status),
        }));
    }
    Some(Ok(output.stdout))
}

/// Feed `input` to a command's stdin and report whether it succeeded.
fn feed(program: &str, args: &[&str], input: &[u8]) -> Option<Result<(), ClipboardError>> {
    let mut child = match Command::new(program)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(child) => child,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
        Err(error) => {
            return Some(Err(ClipboardError {
                message: format!("{program}: {error}"),
            }));
        }
    };
    if let Some(stdin) = child.stdin.as_mut() {
        if let Err(error) = stdin.write_all(input) {
            return Some(Err(ClipboardError {
                message: format!("{program} stdin: {error}"),
            }));
        }
    }
    // Dropping stdin closes the pipe, which is what makes the tool finish reading.
    drop(child.stdin.take());
    match child.wait() {
        Ok(status) if status.success() => Some(Ok(())),
        Ok(status) => Some(Err(ClipboardError {
            message: format!("{program} exited with {status}"),
        })),
        Err(error) => Some(Err(ClipboardError {
            message: format!("{program}: {error}"),
        })),
    }
}

/// Try each candidate program in turn, returning the first that exists.
///
/// The order is fixed rather than discovered, so a machine with two tools installed reads from the
/// same one the original's Linux path prefers: Wayland's `wl-paste` before X11's tools.
fn first_available<T>(
    candidates: &[(&str, &[&str])],
    read: impl Fn(&str, &[&str]) -> Option<Result<T, ClipboardError>>,
) -> Result<ClipboardContent<T>, ClipboardError> {
    for (program, args) in candidates {
        match read(program, args) {
            Some(result) => return result.map(ClipboardContent::Value),
            None => continue,
        }
    }
    Ok(ClipboardContent::Unavailable)
}

/// Linux and macOS clipboard, which differ only in the program names.
#[cfg(any(target_os = "linux", target_os = "macos"))]
struct UnixClipboard {
    /// Readers for text, in preference order.
    text_readers: &'static [(&'static str, &'static [&'static str])],
    /// Writers for text, in preference order.
    text_writers: &'static [(&'static str, &'static [&'static str])],
    /// Readers for an image, in preference order.
    image_readers: &'static [(&'static str, &'static [&'static str])],
    /// Readers that list the clipboard's file URLs, if the platform has one.
    file_readers: &'static [(&'static str, &'static [&'static str])],
}

#[cfg(target_os = "linux")]
impl UnixClipboard {
    fn linux() -> Self {
        // `wl-paste` first: on a Wayland session the X11 tools read a different clipboard.
        Self {
            text_readers: &[
                ("wl-paste", &["--no-newline"]),
                ("xclip", &["-selection", "clipboard", "-o"]),
            ],
            text_writers: &[("wl-copy", &[]), ("xclip", &["-selection", "clipboard"])],
            image_readers: &[("wl-paste", &["--type", "image/png"])],
            file_readers: &[("wl-paste", &["--list-types"])],
        }
    }
}

#[cfg(target_os = "macos")]
impl UnixClipboard {
    fn macos() -> Self {
        Self {
            text_readers: &[("pbpaste", &[])],
            text_writers: &[("pbcopy", &[])],
            image_readers: &[("pngpaste", &["-"])],
            file_readers: &[],
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl NativeClipboard for UnixClipboard {
    fn get_text(&self) -> Result<ClipboardContent<String>, ClipboardError> {
        let content = first_available(self.text_readers, run)?;
        Ok(match content {
            // An empty clipboard reads as empty output; the original reports that as `null`.
            ClipboardContent::Value(bytes) if bytes.is_empty() => ClipboardContent::Empty,
            ClipboardContent::Value(bytes) => {
                ClipboardContent::Value(String::from_utf8_lossy(&bytes).into_owned())
            }
            ClipboardContent::Unavailable => ClipboardContent::Unavailable,
            ClipboardContent::Empty => ClipboardContent::Empty,
        })
    }

    fn get_image(&self) -> Result<ClipboardContent<Vec<u8>>, ClipboardError> {
        first_available(self.image_readers, run)
    }

    fn get_file_paths(&self) -> Result<ClipboardContent<Vec<String>>, ClipboardError> {
        if self.file_readers.is_empty() {
            return Ok(ClipboardContent::Unavailable);
        }
        // `--list-types` reports the MIME types the clipboard offers; files only arrive as
        // `text/uri-list`, and reading it is a second call.
        let types = match first_available(self.file_readers, run)? {
            ClipboardContent::Value(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
            ClipboardContent::Empty => return Ok(ClipboardContent::Empty),
            ClipboardContent::Unavailable => return Ok(ClipboardContent::Unavailable),
        };
        if !types.lines().any(|line| line.trim() == "text/uri-list") {
            return Ok(ClipboardContent::Empty);
        }
        let listing = match run("wl-paste", &["--type", "text/uri-list"]) {
            Some(Ok(bytes)) => bytes,
            Some(Err(error)) => return Err(error),
            None => return Ok(ClipboardContent::Unavailable),
        };
        let paths: Vec<String> = String::from_utf8_lossy(&listing)
            .lines()
            .filter_map(|line| line.strip_prefix("file://"))
            .filter_map(percent_decode)
            .collect();
        if paths.is_empty() {
            Ok(ClipboardContent::Empty)
        } else {
            Ok(ClipboardContent::Value(paths))
        }
    }

    fn set_text(&self, text: &str) -> Result<(), ClipboardError> {
        for (program, args) in self.text_writers {
            if let Some(result) = feed(program, args, text.as_bytes()) {
                return result;
            }
        }
        Err(ClipboardError {
            message: "no clipboard writer available".to_string(),
        })
    }
}

/// Decode the percent escapes a `file://` URL carries.
fn percent_decode(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let high = *bytes.get(index + 1)?;
            let low = *bytes.get(index + 2)?;
            let value = u8::from_str_radix(&format!("{}{}", high as char, low as char), 16).ok()?;
            out.push(value);
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// Windows clipboard through PowerShell, which is present on every supported Windows.
#[cfg(target_os = "windows")]
struct WindowsClipboard;

#[cfg(target_os = "windows")]
impl NativeClipboard for WindowsClipboard {
    fn get_text(&self) -> Result<ClipboardContent<String>, ClipboardError> {
        match run("powershell", &["-NoProfile", "-Command", "Get-Clipboard"]) {
            Some(Ok(bytes)) if bytes.is_empty() => Ok(ClipboardContent::Empty),
            Some(Ok(bytes)) => Ok(ClipboardContent::Value(
                // PowerShell writes CRLF; the clipboard's own line endings are LF.
                String::from_utf8_lossy(&bytes).trim_end().to_string(),
            )),
            Some(Err(error)) => Err(error),
            None => Ok(ClipboardContent::Unavailable),
        }
    }

    fn get_image(&self) -> Result<ClipboardContent<Vec<u8>>, ClipboardError> {
        // Reading an image needs a Win32 call the shell cannot make directly.
        Ok(ClipboardContent::Unavailable)
    }

    fn get_file_paths(&self) -> Result<ClipboardContent<Vec<String>>, ClipboardError> {
        Ok(ClipboardContent::Unavailable)
    }

    fn set_text(&self, text: &str) -> Result<(), ClipboardError> {
        match feed("clip", &[], text.as_bytes()) {
            Some(result) => result,
            None => Err(ClipboardError {
                message: "clip not found".to_string(),
            }),
        }
    }
}

/// A clipboard that reports nothing as available, for headless sessions and tests.
#[derive(Debug, Default)]
pub struct NoClipboard;

impl NativeClipboard for NoClipboard {
    fn get_text(&self) -> Result<ClipboardContent<String>, ClipboardError> {
        Ok(ClipboardContent::Unavailable)
    }

    fn get_image(&self) -> Result<ClipboardContent<Vec<u8>>, ClipboardError> {
        Ok(ClipboardContent::Unavailable)
    }

    fn get_file_paths(&self) -> Result<ClipboardContent<Vec<String>>, ClipboardError> {
        Ok(ClipboardContent::Unavailable)
    }

    fn set_text(&self, _text: &str) -> Result<(), ClipboardError> {
        Err(ClipboardError {
            message: "no clipboard available".to_string(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_program_is_unavailable_not_a_failure() {
        // No platform ships a tool with this name, so `run` reports "not here".
        assert_eq!(run("dpi-tui-no-such-clipboard-tool", &[]), None);
    }

    #[test]
    fn the_headless_clipboard_reports_unavailable() {
        let clipboard = NoClipboard;
        assert_eq!(clipboard.get_text(), Ok(ClipboardContent::Unavailable));
        assert!(clipboard.set_text("x").is_err());
    }

    #[test]
    fn first_available_skips_missing_tools() {
        let candidates: &[(&str, &[&str])] =
            &[("dpi-tui-missing-a", &[]), ("dpi-tui-missing-b", &[])];
        let result: Result<ClipboardContent<Vec<u8>>, ClipboardError> =
            first_available(candidates, run);
        assert_eq!(result, Ok(ClipboardContent::Unavailable));
    }

    #[test]
    fn percent_escapes_in_file_urls_decode() {
        assert_eq!(
            percent_decode("/a%20b/c.txt"),
            Some("/a b/c.txt".to_string())
        );
        assert_eq!(percent_decode("/plain"), Some("/plain".to_string()));
        // A truncated escape is not decodable.
        assert_eq!(percent_decode("/a%2"), None);
    }

    #[test]
    fn an_unknown_platform_returns_no_clipboard() {
        // The function compiles on every platform; on the ones implemented it returns Some.
        let clipboard = native_clipboard();
        #[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
        assert!(clipboard.is_some());
        #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
        assert!(clipboard.is_none());
    }
}

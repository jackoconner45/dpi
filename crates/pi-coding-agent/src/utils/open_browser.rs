// Opening a URL or a file in the platform's browser or default handler.
//
// `utils/open-browser.ts`. The original's one real decision is that it never goes through a shell:
// on Windows it calls `rundll32 url.dll,FileProtocolHandler` rather than `cmd /c start`, because
// `cmd.exe` re-parses `&`, `|` and `^` before `start` runs, which would make an attacker-controlled
// URL injectable.
//
// The launch is best effort. Node reports a missing launcher (`xdg-open` on a headless box) through an
// `error` event and the original swallows it; here the child is spawned and its handle dropped, so a
// failed exec is equally invisible. The child is started from the filesystem root, as the original
// does: a WSL launcher fails when the inherited cwd is a `\\wsl.localhost\...` path past `MAX_PATH`,
// and a URL needs no working directory.

use std::process::{Command, Stdio};

/// The launcher table: which program and arguments open `target` on `platform`.
///
/// Split out so the Windows entry is readable next to the reason it exists, and so a test can assert
/// the table without spawning anything.
#[must_use]
pub fn browser_command(target: &str, platform: BrowserPlatform) -> (String, Vec<String>) {
    match platform {
        BrowserPlatform::MacOs => ("open".to_owned(), vec![target.to_owned()]),
        BrowserPlatform::Windows => (
            "rundll32".to_owned(),
            vec!["url.dll,FileProtocolHandler".to_owned(), target.to_owned()],
        ),
        BrowserPlatform::Other => ("xdg-open".to_owned(), vec![target.to_owned()]),
    }
}

/// Which launcher table [`browser_command`] answers from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BrowserPlatform {
    /// `darwin`.
    MacOs,
    /// `win32`.
    Windows,
    /// Everything else, which gets `xdg-open`.
    Other,
}

/// The platform this build targets.
#[must_use]
pub fn host_browser_platform() -> BrowserPlatform {
    if cfg!(target_os = "macos") {
        BrowserPlatform::MacOs
    } else if cfg!(windows) {
        BrowserPlatform::Windows
    } else {
        BrowserPlatform::Other
    }
}

/// `openBrowser`: hand `target` to the platform's default handler, never through a shell.
pub fn open_browser(target: &str) {
    let (program, args) = browser_command(target, host_browser_platform());
    // Dropping the handle is Node's `unref()`: the launcher outlives this call and its exit status is
    // nobody's business.
    let _ = Command::new(program)
        .args(args)
        .current_dir("/")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_never_goes_through_cmd() {
        let (command, args) =
            browser_command("https://example.com/a?x=1&y=2", BrowserPlatform::Windows);
        assert_eq!(command, "rundll32");
        assert_eq!(args[0], "url.dll,FileProtocolHandler");
        // The URL is one argv entry, so `&` cannot be re-parsed by a shell.
        assert_eq!(args[1], "https://example.com/a?x=1&y=2");
    }

    #[test]
    fn other_platforms_use_their_default_opener() {
        assert_eq!(browser_command("x", BrowserPlatform::MacOs).0, "open");
        assert_eq!(browser_command("x", BrowserPlatform::Other).0, "xdg-open");
    }
}

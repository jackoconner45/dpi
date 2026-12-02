// Clipboard text read/write across native backends, CLI tools, WSL, and OSC 52, ported from
// `utils/clipboard.ts`.

use std::io::Write as _;
use std::sync::atomic::{AtomicU64, Ordering};

use dpi_tui::base64::base64_encode;
use dpi_tui::clipboard::{ClipboardContent, native_clipboard};

use crate::resolve_config_value::EnvValues;
use crate::utils::clipboard_command::{ClipboardCommandOptions, run_clipboard_command};
use crate::utils::wsl::is_wsl;

const MAX_OSC52_ENCODED_LENGTH: usize = 100_000;
static WSL_TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

fn current_env_map() -> EnvValues {
    std::env::vars().collect()
}

fn is_remote_session(env: &EnvValues) -> bool {
    let has = |k: &str| env.get(k).is_some_and(|v| !v.is_empty());
    has("SSH_CONNECTION")
        || has("SSH_CLIENT")
        || has("MOSH_CONNECTION")
        || env.get("DPI_CLIPBOARD_OSC52").is_some_and(|v| v == "1")
}

fn emit_osc52(text: &str) -> bool {
    let encoded = base64_encode(text.as_bytes());
    if encoded.len() > MAX_OSC52_ENCODED_LENGTH {
        return false;
    }
    let mut stdout = std::io::stdout();
    let _ = write!(stdout, "\x1b]52;c;{encoded}\x07");
    let _ = stdout.flush();
    true
}

async fn copy_via_windows_clipboard(text: &str) -> bool {
    let n = WSL_TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp_file =
        std::env::temp_dir().join(format!("dpi-wsl-clip-{}-{n}.txt", std::process::id()));
    #[cfg(unix)]
    let write_ok = {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp_file)
            .and_then(|mut f| f.write_all(text.as_bytes()))
            .is_ok()
    };
    #[cfg(not(unix))]
    let write_ok = std::fs::write(&tmp_file, text.as_bytes()).is_ok();

    if !write_ok {
        return false;
    }
    let tmp_str = tmp_file.to_string_lossy().into_owned();
    let win_path = run_clipboard_command(
        "wslpath",
        &["-w".to_owned(), tmp_str],
        &ClipboardCommandOptions {
            timeout_ms: Some(1000),
            ..ClipboardCommandOptions::default()
        },
    )
    .await
    .ok()
    .and_then(|bytes| String::from_utf8(bytes).ok())
    .map(|s| s.trim().to_owned())
    .filter(|s| !s.is_empty());

    let ok = if let Some(win_path) = win_path {
        let escaped = win_path.replace('\'', "''");
        let script = format!(
            "Set-Clipboard -Value ([System.IO.File]::ReadAllText('{escaped}', [System.Text.Encoding]::UTF8))"
        );
        run_clipboard_command(
            "powershell.exe",
            &["-NoProfile".to_owned(), "-Command".to_owned(), script],
            &ClipboardCommandOptions {
                timeout_ms: Some(5000),
                ..ClipboardCommandOptions::default()
            },
        )
        .await
        .is_ok()
    } else {
        false
    };
    let _ = std::fs::remove_file(&tmp_file);
    ok
}

/// Read plain text from the system clipboard.
pub async fn read_clipboard_text() -> Option<String> {
    let env = current_env_map();
    let mut commands: Vec<(&'static str, Vec<String>)> = Vec::new();
    if env.get("TERMUX_VERSION").is_some_and(|v| !v.is_empty()) {
        commands.push(("termux-clipboard-get", Vec::new()));
    }
    if cfg!(target_os = "linux") {
        if env.get("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty()) {
            commands.push((
                "wl-paste",
                vec![
                    "--no-newline".to_owned(),
                    "--type".to_owned(),
                    "text".to_owned(),
                ],
            ));
        }
        if env.get("DISPLAY").is_some_and(|v| !v.is_empty()) {
            commands.push((
                "xclip",
                vec![
                    "-selection".to_owned(),
                    "clipboard".to_owned(),
                    "-out".to_owned(),
                ],
            ));
            commands.push((
                "xsel",
                vec!["--clipboard".to_owned(), "--output".to_owned()],
            ));
        }
    }
    for (command, args) in commands {
        if let Ok(bytes) = run_clipboard_command(
            command,
            &args,
            &ClipboardCommandOptions {
                timeout_ms: Some(5000),
                ..ClipboardCommandOptions::default()
            },
        )
        .await
        {
            let text = String::from_utf8_lossy(&bytes).into_owned();
            return if text.is_empty() { None } else { Some(text) };
        }
    }
    if let Some(native) = native_clipboard()
        && let Ok(ClipboardContent::Value(text)) = native.get_text()
    {
        return if text.is_empty() { None } else { Some(text) };
    }
    None
}

/// Read file paths from the native clipboard when supported.
#[must_use]
pub fn read_clipboard_file_paths() -> Option<Vec<String>> {
    let native = native_clipboard()?;
    match native.get_file_paths() {
        Ok(ClipboardContent::Value(paths)) if !paths.is_empty() => Some(paths),
        _ => None,
    }
}

/// Copy `text` to the system clipboard (with platform/WSL/OSC 52 fallbacks).
pub async fn copy_to_clipboard(text: &str) -> Result<(), String> {
    let env = current_env_map();
    let mut copied = false;
    if !cfg!(target_os = "linux")
        && let Some(native) = native_clipboard()
        && native.set_text(text).is_ok()
    {
        copied = true;
    }

    if !copied {
        let mut commands: Vec<(&'static str, Vec<String>)> = Vec::new();
        if cfg!(target_os = "macos") {
            commands.push(("pbcopy", Vec::new()));
        } else if cfg!(target_os = "windows") {
            commands.push(("clip", Vec::new()));
        } else {
            if env.get("TERMUX_VERSION").is_some_and(|v| !v.is_empty()) {
                commands.push(("termux-clipboard-set", Vec::new()));
            }
            if env.get("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty()) {
                commands.push(("wl-copy", vec!["-t".to_owned(), "text/plain".to_owned()]));
            }
            if env.get("DISPLAY").is_some_and(|v| !v.is_empty()) {
                commands.push((
                    "xclip",
                    vec!["-selection".to_owned(), "clipboard".to_owned()],
                ));
                commands.push(("xsel", vec!["--clipboard".to_owned(), "--input".to_owned()]));
            }
        }
        for (command, args) in commands {
            if run_clipboard_command(
                command,
                &args,
                &ClipboardCommandOptions {
                    input: Some(text.to_owned()),
                    timeout_ms: Some(5000),
                    ..ClipboardCommandOptions::default()
                },
            )
            .await
            .is_ok()
            {
                copied = true;
                break;
            }
        }
    }

    let mut osc52_emitted = false;
    if !copied && cfg!(target_os = "linux") && is_wsl(Some(&env)) {
        if env.get("WT_SESSION").is_some_and(|v| !v.is_empty()) {
            osc52_emitted = emit_osc52(text);
        }
        copied = osc52_emitted || copy_via_windows_clipboard(text).await;
    }

    let has = |k: &str| env.get(k).is_some_and(|v| !v.is_empty());
    let headless = cfg!(target_os = "linux")
        && !has("DISPLAY")
        && !has("WAYLAND_DISPLAY")
        && !has("TERMUX_VERSION");
    let mut oversized = false;
    if !osc52_emitted && (is_remote_session(&env) || (!copied && headless)) {
        if emit_osc52(text) {
            copied = true;
        } else {
            oversized = true;
        }
    }
    if copied {
        return Ok(());
    }
    if oversized {
        return Err("Clipboard unavailable: text exceeds the OSC 52 size limit".to_owned());
    }
    if has("TERMUX_VERSION") {
        return Err(
            "Clipboard unavailable: install the Termux:API app and `termux-api` package".to_owned(),
        );
    }
    if cfg!(target_os = "linux") {
        if has("WAYLAND_DISPLAY") {
            return Err(
                "Clipboard unavailable: install `wl-clipboard` (`wl-copy`) or check Wayland access"
                    .to_owned(),
            );
        }
        if has("DISPLAY") {
            return Err(
                "Clipboard unavailable: install `xclip` or `xsel`, or check X11 access".to_owned(),
            );
        }
    }
    Err("Clipboard unavailable".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_session_detects_ssh_mosh_or_osc52_env() {
        let mut env = EnvValues::new();
        assert!(!is_remote_session(&env));
        env.insert("DPI_CLIPBOARD_OSC52".to_owned(), "1".to_owned());
        assert!(is_remote_session(&env));
    }
}

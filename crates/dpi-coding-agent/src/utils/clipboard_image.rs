// Reads image payloads from the system clipboard (Wayland, X11, WSL PowerShell, or native),
// ported from `utils/clipboard-image.ts`.
//
// `photon.ts` (`Reason::NativeModule`) is not present in pure Rust, so [`set_clipboard_png_converter`]
// exposes a host seam for converting non-PNG clipboard payloads (e.g. Windows DIB/BMP) to PNG.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use dpi_tui::clipboard::{ClipboardContent, native_clipboard};

use crate::mime::detect_supported_image_mime_type;
use crate::resolve_config_value::EnvValues;
use crate::utils::clipboard_command::{ClipboardCommandOptions, run_clipboard_command};
use crate::utils::wsl::is_wsl;

/// Decoded image payload read from the clipboard.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClipboardImage {
    /// Raw image bytes.
    pub bytes: Vec<u8>,
    /// Normalized MIME type (without parameters).
    pub mime_type: String,
}

const SUPPORTED_IMAGE_MIME_TYPES: &[&str] = &["image/png", "image/jpeg", "image/webp", "image/gif"];
const DEFAULT_LIST_TIMEOUT_MS: u64 = 1000;
const DEFAULT_POWERSHELL_TIMEOUT_MS: u64 = 5000;
static WSL_IMAGE_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Host callback that converts unsupported image bytes (such as BMP/DIB) into PNG.
pub type ClipboardPngConverter = Arc<dyn Fn(&[u8]) -> Option<Vec<u8>> + Send + Sync>;

fn png_converter_slot() -> &'static Mutex<Option<ClipboardPngConverter>> {
    static CONVERTER: OnceLock<Mutex<Option<ClipboardPngConverter>>> = OnceLock::new();
    CONVERTER.get_or_init(|| Mutex::new(None))
}

/// Register an optional converter for non-PNG clipboard image formats.
pub fn set_clipboard_png_converter(converter: Option<ClipboardPngConverter>) {
    *png_converter_slot()
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = converter;
}

/// Whether `env` indicates a Wayland session.
#[must_use]
pub fn is_wayland_session(env: &EnvValues) -> bool {
    env.get("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty())
        || env.get("XDG_SESSION_TYPE").is_some_and(|v| v == "wayland")
}

fn base_mime_type(mime_type: &str) -> String {
    mime_type
        .split(';')
        .next()
        .unwrap_or(mime_type)
        .trim()
        .to_ascii_lowercase()
}

/// File extension corresponding to a supported clipboard image MIME type.
#[must_use]
pub fn extension_for_image_mime_type(mime_type: &str) -> Option<&'static str> {
    match base_mime_type(mime_type).as_str() {
        "image/png" => Some("png"),
        "image/jpeg" => Some("jpg"),
        "image/webp" => Some("webp"),
        "image/gif" => Some("gif"),
        _ => None,
    }
}

fn select_preferred_image_mime_type(mime_types: &[String]) -> Option<String> {
    let normalized: Vec<(String, String)> = mime_types
        .iter()
        .map(|t| t.trim())
        .filter(|t| !t.is_empty())
        .map(|raw| (raw.to_owned(), base_mime_type(raw)))
        .collect();
    for preferred in SUPPORTED_IMAGE_MIME_TYPES {
        if let Some((raw, _)) = normalized.iter().find(|(_, base)| base == preferred) {
            return Some(raw.clone());
        }
    }
    normalized
        .into_iter()
        .find(|(_, base)| base.starts_with("image/"))
        .map(|(raw, _)| raw)
}

fn is_supported_image_mime_type(mime_type: &str) -> bool {
    let base = base_mime_type(mime_type);
    SUPPORTED_IMAGE_MIME_TYPES.contains(&base.as_str())
}

fn convert_to_png(bytes: &[u8]) -> Option<Vec<u8>> {
    let converter = png_converter_slot()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()?;
    converter(bytes)
}

enum BackendOutcome {
    Unavailable,
    Empty,
    Image(ClipboardImage),
}

async fn read_via_wl_paste() -> BackendOutcome {
    let Ok(list) = run_clipboard_command(
        "wl-paste",
        &["--list-types".to_owned()],
        &ClipboardCommandOptions {
            timeout_ms: Some(DEFAULT_LIST_TIMEOUT_MS),
            ..ClipboardCommandOptions::default()
        },
    )
    .await
    else {
        return BackendOutcome::Unavailable;
    };
    let types: Vec<String> = String::from_utf8_lossy(&list)
        .lines()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .collect();
    let Some(selected_type) = select_preferred_image_mime_type(&types) else {
        return BackendOutcome::Empty;
    };
    let Ok(data) = run_clipboard_command(
        "wl-paste",
        &[
            "--type".to_owned(),
            selected_type.clone(),
            "--no-newline".to_owned(),
        ],
        &ClipboardCommandOptions::default(),
    )
    .await
    else {
        return BackendOutcome::Unavailable;
    };
    if data.is_empty() {
        return BackendOutcome::Empty;
    }
    BackendOutcome::Image(ClipboardImage {
        bytes: data,
        mime_type: base_mime_type(&selected_type),
    })
}

async fn read_via_xclip() -> BackendOutcome {
    let Ok(targets) = run_clipboard_command(
        "xclip",
        &[
            "-selection".to_owned(),
            "clipboard".to_owned(),
            "-t".to_owned(),
            "TARGETS".to_owned(),
            "-o".to_owned(),
        ],
        &ClipboardCommandOptions {
            timeout_ms: Some(DEFAULT_LIST_TIMEOUT_MS),
            ..ClipboardCommandOptions::default()
        },
    )
    .await
    else {
        return BackendOutcome::Unavailable;
    };
    let types: Vec<String> = String::from_utf8_lossy(&targets)
        .lines()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .collect();
    let Some(preferred) = select_preferred_image_mime_type(&types) else {
        return BackendOutcome::Empty;
    };
    let Ok(data) = run_clipboard_command(
        "xclip",
        &[
            "-selection".to_owned(),
            "clipboard".to_owned(),
            "-t".to_owned(),
            preferred.clone(),
            "-o".to_owned(),
        ],
        &ClipboardCommandOptions::default(),
    )
    .await
    else {
        return BackendOutcome::Unavailable;
    };
    if data.is_empty() {
        return BackendOutcome::Empty;
    }
    BackendOutcome::Image(ClipboardImage {
        bytes: data,
        mime_type: base_mime_type(&preferred),
    })
}

async fn read_via_powershell() -> Option<ClipboardImage> {
    let n = WSL_IMAGE_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp_file =
        std::env::temp_dir().join(format!("dpi-wsl-clip-{}-{n}.png", std::process::id()));
    let tmp_str = tmp_file.to_string_lossy().into_owned();
    let win_path = run_clipboard_command(
        "wslpath",
        &["-w".to_owned(), tmp_str],
        &ClipboardCommandOptions {
            timeout_ms: Some(DEFAULT_LIST_TIMEOUT_MS),
            ..ClipboardCommandOptions::default()
        },
    )
    .await
    .ok()
    .and_then(|bytes| String::from_utf8(bytes).ok())
    .map(|s| s.trim().to_owned())
    .filter(|s| !s.is_empty());

    let image = if let Some(win_path) = win_path {
        let escaped = win_path.replace('\'', "''");
        let ps_script = format!(
            "Add-Type -AssemblyName System.Windows.Forms; \
             Add-Type -AssemblyName System.Drawing; \
             $path = '{escaped}'; \
             $img = [System.Windows.Forms.Clipboard]::GetImage(); \
             if ($img) {{ $img.Save($path, [System.Drawing.Imaging.ImageFormat]::Png); Write-Output 'ok' }} else {{ Write-Output 'empty' }}"
        );
        let ok = run_clipboard_command(
            "powershell.exe",
            &["-NoProfile".to_owned(), "-Command".to_owned(), ps_script],
            &ClipboardCommandOptions {
                timeout_ms: Some(DEFAULT_POWERSHELL_TIMEOUT_MS),
                ..ClipboardCommandOptions::default()
            },
        )
        .await
        .ok()
        .and_then(|b| String::from_utf8(b).ok())
        .is_some_and(|out| out.trim() == "ok");
        if ok {
            std::fs::read(&tmp_file)
                .ok()
                .filter(|b| !b.is_empty())
                .map(|bytes| ClipboardImage {
                    bytes,
                    mime_type: "image/png".to_owned(),
                })
        } else {
            None
        }
    } else {
        None
    };
    let _ = std::fs::remove_file(&tmp_file);
    image
}

fn read_via_native_clipboard() -> BackendOutcome {
    let Some(native) = native_clipboard() else {
        return BackendOutcome::Unavailable;
    };
    match native.get_image() {
        Ok(ClipboardContent::Unavailable) | Err(_) => BackendOutcome::Unavailable,
        Ok(ClipboardContent::Empty) => BackendOutcome::Empty,
        Ok(ClipboardContent::Value(bytes)) => {
            if bytes.is_empty() {
                BackendOutcome::Empty
            } else {
                let mime = detect_supported_image_mime_type(&bytes)
                    .unwrap_or("application/octet-stream")
                    .to_owned();
                BackendOutcome::Image(ClipboardImage {
                    bytes,
                    mime_type: mime,
                })
            }
        }
    }
}

/// Read an image from the system clipboard, returning `None` when none is available.
pub async fn read_clipboard_image(env: Option<&EnvValues>) -> Option<ClipboardImage> {
    let owned_env;
    let env = match env {
        Some(env) => env,
        None => {
            owned_env = std::env::vars().collect::<EnvValues>();
            &owned_env
        }
    };
    if env.get("TERMUX_VERSION").is_some_and(|v| !v.is_empty()) {
        return None;
    }

    let mut outcome = if cfg!(target_os = "linux") {
        let wsl = is_wsl(Some(env));
        let mut current = if is_wayland_session(env) || wsl {
            read_via_wl_paste().await
        } else {
            BackendOutcome::Unavailable
        };
        if matches!(current, BackendOutcome::Unavailable) {
            current = read_via_xclip().await;
        }
        if !matches!(current, BackendOutcome::Image(_))
            && wsl
            && let Some(ps) = read_via_powershell().await
        {
            current = BackendOutcome::Image(ps);
        }
        if matches!(current, BackendOutcome::Unavailable) {
            current = read_via_native_clipboard();
        }
        current
    } else {
        read_via_native_clipboard()
    };

    let image = match std::mem::replace(&mut outcome, BackendOutcome::Empty) {
        BackendOutcome::Image(img) => img,
        BackendOutcome::Empty | BackendOutcome::Unavailable => return None,
    };

    if !is_supported_image_mime_type(&image.mime_type) {
        let png = convert_to_png(&image.bytes)?;
        return Some(ClipboardImage {
            bytes: png,
            mime_type: "image/png".to_owned(),
        });
    }
    Some(image)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefers_png_then_jpeg_then_webp_then_gif() {
        let candidates = vec![
            "text/plain".to_owned(),
            "image/gif".to_owned(),
            "image/jpeg;charset=binary".to_owned(),
            "image/png".to_owned(),
        ];
        assert_eq!(
            select_preferred_image_mime_type(&candidates).as_deref(),
            Some("image/png")
        );
        assert_eq!(
            extension_for_image_mime_type("image/jpeg;foo=bar"),
            Some("jpg")
        );
    }
}

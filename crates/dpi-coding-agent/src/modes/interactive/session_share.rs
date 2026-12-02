// Session sharing: `/share` through Radius or a private GitHub gist, `modes/interactive/session-share.ts`.
//
// The flow is the original's: serialise the branch with a trailing `pi.share` entry, offer it to Radius
// when the destination allows it and a token exists, check the GitHub CLI, write the standalone HTML
// document, and create a private gist whose id becomes the viewer URL. Each failure stops at the same
// point as the original and shows the same line.
//
// What differs, and why:
//
//   * The original mounts a `BorderedLoader` that renders while the upload or the gist runs and can be
//     aborted with Escape. This port's `BorderedLoader` has no signal, and the host loop is synchronous,
//     so the loader is mounted for the same span but Escape does not cancel a share: the step finishes
//     and the loader is replaced by its result. A cancelled share has no line of its own there either.
//   * `gh` is a [`GhCommands`] seam rather than `spawnSync`/`spawn` at the call site, so a test can
//     refuse without a GitHub CLI on the machine. The default, [`SystemGh`], runs the two commands the
//     original runs, with the same arguments.
//   * The original's HTML export is `session.exportToHtml(htmlFile, { themeName })`. The port's session
//     exporter seam (`core::agent_session::seams::SessionExporter`) takes no output path, so the flow
//     takes an export hook instead; [`export_session_html`] is that hook's implementation for a host
//     that has the session's manager and agent state.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use dpi_agent::AgentState;
use dpi_ai_core::{JsonObject, JsonValue};
use dpi_tui::ansi::hyperlink;
use dpi_tui::component::SharedComponent;

use crate::config::{PackageInfo, get_crate_dir, get_export_template_dir, get_share_viewer_url};
use crate::core::export_html::index::{ExportOptions, ExportTemplates, export_session_to_html};
use crate::core::session_export::export_session_to_jsonl;
use crate::modes::interactive::components::bordered_loader::BorderedLoader;
use crate::modes::interactive::components::settings_selector::SessionShareDestination;
use crate::modes::interactive::theme::theme::default_theme;
use crate::radius::get_radius_gateway_url;
use crate::session_manager::SessionManager;

static SHARE_ENTRY_COUNTER: AtomicU64 = AtomicU64::new(1);

/// Tool declaration metadata recorded in `dpi.share` trailing export entries.
#[derive(Clone, Debug, PartialEq)]
pub struct ShareToolSchema {
    /// Tool identifier.
    pub name: String,
    /// Human-readable description.
    pub description: String,
    /// JSON Schema parameters object.
    pub parameters: JsonValue,
}

/// Result of uploading a serialized session JSONL archive to Radius.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RadiusUploadResult {
    /// Upload succeeded and returned the canonical artifact URL.
    Uploaded { canonical_url: String },
    /// No Radius credentials configured or upload skipped in auto mode.
    Unavailable,
    /// Upload failed with an error message.
    Failed(String),
}

/// Callback uploading NDJSON session contents to `{gateway}/v1/artifacts?visibility=organization&title=dpi+session`.
pub type RadiusUploadFn<'a> = &'a mut dyn FnMut(&str, &[u8], &str) -> RadiusUploadResult;

/// Callback exporting the current session to a standalone HTML file.
pub type HtmlExportFn<'a> = &'a mut dyn FnMut(&Path, Option<&str>) -> Result<(), String>;

/// Result of running `gh gist create --public=false <file>`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GistProcessOutput {
    /// Standard output, the gist URL when the command succeeded.
    pub stdout: String,
    /// Standard error, the reason when it did not.
    pub stderr: String,
    /// The exit code, or `None` when the command never ran.
    pub exit_code: Option<i32>,
}

/// The two `gh` invocations `/share` makes.
///
/// The original calls `spawnSync` and `spawn` at the call site; a seam here lets the refusal paths be
/// tested on a machine without `gh`, which is also the machine that has to run the tests.
pub trait GhCommands {
    /// `gh auth status`, with the failure line the original shows.
    ///
    /// # Errors
    /// "not installed" when `gh` cannot be started, "not logged in" when it exits non-zero.
    fn auth_status(&mut self) -> Result<(), String>;
    /// `gh gist create --public=false <file>`.
    fn gist_create(&mut self, html_file: &Path) -> GistProcessOutput;
}

/// The real `gh` CLI.
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemGh;

impl GhCommands for SystemGh {
    fn auth_status(&mut self) -> Result<(), String> {
        let output = Command::new("gh")
            .args(["auth", "status"])
            .stdin(Stdio::null())
            .output()
            .map_err(|_| {
                "GitHub CLI (gh) is not installed. Install it from https://cli.github.com/"
                    .to_owned()
            })?;
        if !output.status.success() {
            return Err("GitHub CLI is not logged in. Run 'gh auth login' first.".to_owned());
        }
        Ok(())
    }

    fn gist_create(&mut self, html_file: &Path) -> GistProcessOutput {
        match Command::new("gh")
            .args(["gist", "create", "--public=false"])
            .arg(html_file)
            .stdin(Stdio::null())
            .output()
        {
            Ok(output) => GistProcessOutput {
                stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
                stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
                exit_code: output.status.code(),
            },
            Err(err) => GistProcessOutput {
                stdout: String::new(),
                stderr: err.to_string(),
                exit_code: None,
            },
        }
    }
}

/// Where a modal flow shows itself: the editor's place, the transcript's status lines.
///
/// The original's flow contexts carry the `ui`, the editor container and two line callbacks. This port
/// has no editor container (`State::redraw` draws the editor or one overlay in its place), so the host
/// is one trait with the four things a flow does to it. `/bug` adds its background summary step on top
/// of it (`bug_report::BugReportHost`).
pub trait FlowUi {
    /// Replaces the editor with `component` and focuses it.
    fn show(&mut self, component: SharedComponent);
    /// Puts the editor back and focuses it, `restoreEditor`.
    fn restore_editor(&mut self);
    /// A dim transcript line, `showStatus`.
    fn status(&mut self, message: &str);
    /// An error line, `showError`.
    fn error(&mut self, message: &str);
}

/// Host context required to share the current session from interactive mode.
pub struct SessionShareContext<'a> {
    /// The session's manager, the source of the branch that is exported.
    pub session_manager: &'a SessionManager,
    /// The rendered system prompt, recorded in the `dpi.share` entry.
    pub system_prompt: &'a str,
    /// The tools the model saw, recorded in the `dpi.share` entry.
    pub tools: &'a [ShareToolSchema],
    /// `sessionShareDestination`'s setting.
    pub destination: SessionShareDestination,
    /// The session's working directory, for resolving the export path.
    pub cwd: &'a str,
    /// The Radius credential, when the host has one valid for the upload.
    pub radius_token: Option<&'a str>,
    /// The editor/transcript side of the host.
    pub ui: &'a mut dyn FlowUi,
    /// The `gh` CLI, `SystemGh` in the running host.
    pub gh: &'a mut dyn GhCommands,
    /// The Radius upload, `None` when the host has no network-facing upload.
    pub upload_radius: Option<RadiusUploadFn<'a>>,
    /// The HTML export, [`export_session_html`] bound to the session in the running host.
    pub export_html: Option<HtmlExportFn<'a>>,
}

/// Generates a deterministic-length 8-character hex ID for trailing export entries.
fn next_share_entry_id() -> String {
    let seq = SHARE_ENTRY_COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.subsec_nanos() as u64)
        .unwrap_or(0);
    let mixed = nanos ^ seq.wrapping_mul(0x9e37_79b9_7f4a_7c15);
    format!("{:08x}", mixed as u32)
}

/// Builds the trailing `dpi.share` entry carrying the system prompt and tool schemas for the viewer.
#[must_use]
pub fn create_share_trailing_entries(
    system_prompt: &str,
    tools: &[ShareToolSchema],
    parent_id: Option<&str>,
    timestamp: &str,
) -> Vec<JsonValue> {
    let tool_values = tools
        .iter()
        .map(|tool| {
            let mut obj = JsonObject::default();
            obj.insert("name", tool.name.as_str());
            obj.insert("description", tool.description.as_str());
            obj.insert("parameters", tool.parameters.clone());
            JsonValue::Object(obj)
        })
        .collect::<Vec<_>>();

    let mut data = JsonObject::default();
    data.insert("systemPrompt", system_prompt);
    data.insert("tools", JsonValue::Array(tool_values));

    let mut entry = JsonObject::default();
    entry.insert("type", "custom");
    entry.insert("customType", "dpi.share");
    entry.insert("id", next_share_entry_id());
    match parent_id {
        Some(parent) => entry.insert("parentId", parent),
        None => entry.insert("parentId", JsonValue::Null),
    }
    entry.insert("timestamp", timestamp);
    entry.insert("data", JsonValue::Object(data));

    vec![JsonValue::Object(entry)]
}

/// Exports the active session branch with trailing share presentation metadata to `file_path`.
///
/// # Errors
/// Returns any serialization or file-write error message.
pub fn export_session_for_share(
    file_path: &Path,
    session_manager: &SessionManager,
    now_ms: f64,
    cwd: &str,
    system_prompt: &str,
    tools: &[ShareToolSchema],
) -> Result<String, String> {
    let path_str = file_path.to_string_lossy();
    let create = |parent_id: Option<&str>, timestamp: &str| {
        create_share_trailing_entries(system_prompt, tools, parent_id, timestamp)
    };
    export_session_to_jsonl(session_manager, Some(&path_str), now_ms, cwd, Some(&create))
}

/// Writes the session as the standalone HTML document a gist carries, `session.exportToHtml(path)`.
///
/// The original also pre-renders custom tool rows through the extension runner's tool renderers. The
/// port's `export_session_to_html` accepts one, but a host that is not the extension runner has none, so
/// custom tools fall back to the template's structured rendering; the document is the same for every
/// tool the template draws itself (`bash`, `read`, `write`, `edit`, `ls`).
///
/// # Errors
/// The export's own message: an in-memory session, an empty one, a missing template, or a write failure.
pub fn export_session_html(
    session_manager: &SessionManager,
    state: Option<&AgentState>,
    output_path: &Path,
    theme_name: Option<&str>,
) -> Result<(), String> {
    let templates = ExportTemplates::from_dir(get_export_template_dir(&get_crate_dir()))
        .map_err(|error| error.to_string())?;
    export_session_to_html(
        session_manager,
        state,
        &ExportOptions {
            output_path: Some(output_path.to_string_lossy().into_owned()),
            theme_name: theme_name.map(str::to_owned),
            tool_renderer: None,
        },
        &templates,
        &PackageInfo::defaults(),
    )
    .map(|_| ())
    .map_err(|error| error.to_string())
}

/// Extracts the trailing gist id segment from a `gh gist create` output URL.
#[must_use]
pub fn parse_gist_id(gist_url: &str) -> Option<&str> {
    let trimmed = gist_url.trim();
    if trimmed.is_empty() {
        return None;
    }
    trimmed
        .rsplit('/')
        .next()
        .filter(|segment| !segment.is_empty())
}

/// Formats the clickable share preview URL and gist URL shown in status notifications.
#[must_use]
pub fn format_gist_share_status(preview_url: &str, gist_url: &str) -> String {
    format!(
        "Share URL: {}\nGist: {}",
        hyperlink(preview_url, preview_url),
        hyperlink(gist_url, gist_url)
    )
}

/// Formats the Radius artifact share status notification with an OSC 8 hyperlink.
#[must_use]
pub fn format_radius_share_status(canonical_url: &str) -> String {
    format!("Share URL: {}", hyperlink(canonical_url, canonical_url))
}

/// The line `/share` shows when the destination is Radius and no credential was usable.
pub const RADIUS_NOT_CONFIGURED: &str =
    "Radius authentication is not configured. Run '/login radius' first.";

fn show_loader(ui: &mut dyn FlowUi, message: &str) {
    let loader = std::rc::Rc::new(std::cell::RefCell::new(BorderedLoader::new(
        default_theme(),
        message,
    ))) as SharedComponent;
    ui.show(loader);
}

/// Shares the current session through Radius, falling back to a private GitHub gist when configured.
///
/// Every branch ends with exactly one line: a status carrying the URL, or the error the original shows.
pub fn share_session(context: &mut SessionShareContext<'_>, now_ms: f64) {
    let temp_dir = share_temp_dir();
    if let Err(err) = std::fs::create_dir_all(&temp_dir) {
        context
            .ui
            .error(&format!("Failed to export session: {err}"));
        return;
    }

    let jsonl_file = temp_dir.join("session.jsonl");
    let html_file = temp_dir.join("session.html");

    share_into(context, &jsonl_file, &html_file, now_ms);

    let _ = std::fs::remove_dir_all(&temp_dir);
}

/// The temporary directory one share writes into, `dpi-share-*`.
fn share_temp_dir() -> PathBuf {
    let unique = format!(
        "dpi-share-{}-{}",
        std::process::id(),
        SHARE_ENTRY_COUNTER.fetch_add(1, Ordering::Relaxed)
    );
    std::env::temp_dir().join(unique)
}

fn share_into(
    context: &mut SessionShareContext<'_>,
    jsonl_file: &Path,
    html_file: &Path,
    now_ms: f64,
) {
    if let Err(err) = export_session_for_share(
        jsonl_file,
        context.session_manager,
        now_ms,
        context.cwd,
        context.system_prompt,
        context.tools,
    ) {
        context
            .ui
            .error(&format!("Failed to export session: {err}"));
        return;
    }

    if context.destination != SessionShareDestination::Gist {
        if try_share_via_radius(context, jsonl_file) {
            return;
        }
        if context.destination == SessionShareDestination::Radius {
            context.ui.error(RADIUS_NOT_CONFIGURED);
            return;
        }
    }

    if let Err(message) = context.gh.auth_status() {
        context.ui.error(&message);
        return;
    }

    let theme_name = crate::modes::interactive::theme::theme::current_theme();
    let theme_name = theme_name.name();
    match context.export_html.as_deref_mut() {
        Some(exporter) => {
            if let Err(err) = exporter(html_file, theme_name) {
                context
                    .ui
                    .error(&format!("Failed to export session: {err}"));
                return;
            }
        }
        None => {
            // The host must supply the export; a gist cannot be created without the document.
            context
                .ui
                .error("Failed to export session: this host has no HTML export");
            return;
        }
    }

    share_via_gist(context, html_file);
}

/// Returns whether the share is finished: uploaded, or failed with its line already shown.
fn try_share_via_radius(context: &mut SessionShareContext<'_>, jsonl_file: &Path) -> bool {
    let Some(token) = context.radius_token else {
        return false;
    };
    if context.upload_radius.is_none() {
        return false;
    }

    show_loader(context.ui, "Uploading to Radius...");
    let gateway = get_radius_gateway_url();
    let outcome = match (
        std::fs::read(jsonl_file),
        context.upload_radius.as_deref_mut(),
    ) {
        (Ok(bytes), Some(uploader)) => uploader(token, &bytes, &gateway),
        (Err(err), _) => RadiusUploadResult::Failed(err.to_string()),
        (Ok(_), None) => RadiusUploadResult::Unavailable,
    };
    context.ui.restore_editor();

    match outcome {
        RadiusUploadResult::Uploaded { canonical_url } => {
            let line = format_radius_share_status(&canonical_url);
            context.ui.status(&line);
            true
        }
        RadiusUploadResult::Failed(err) => {
            context
                .ui
                .error(&format!("Failed to upload Radius artifact: {err}"));
            true
        }
        RadiusUploadResult::Unavailable => false,
    }
}

fn share_via_gist(context: &mut SessionShareContext<'_>, html_file: &Path) {
    show_loader(context.ui, "Creating gist...");
    let result = context.gh.gist_create(html_file);
    context.ui.restore_editor();

    if result.exit_code != Some(0) {
        let detail = result.stderr.trim();
        let message = if detail.is_empty() {
            "Unknown error"
        } else {
            detail
        };
        context
            .ui
            .error(&format!("Failed to create gist: {message}"));
        return;
    }

    let gist_url = result.stdout.trim();
    let Some(gist_id) = parse_gist_id(gist_url) else {
        context.ui.error("Failed to parse gist ID from gh output");
        return;
    };
    let preview_url = get_share_viewer_url(gist_id);
    let line = format_gist_share_status(&preview_url, gist_url);
    context.ui.status(&line);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trailing_entry_matches_pi_share_contract() {
        let mut params = JsonObject::default();
        params.insert("type", "object");
        let tools = [ShareToolSchema {
            name: "read".to_owned(),
            description: "Read file".to_owned(),
            parameters: JsonValue::Object(params),
        }];
        let entries = create_share_trailing_entries(
            "You are helpful.",
            &tools,
            Some("abc12345"),
            "2026-01-01T00:00:00.000Z",
        );
        assert_eq!(entries.len(), 1);
        let obj = entries[0].as_object().expect("entry is object");
        assert_eq!(obj.get("type").and_then(JsonValue::as_str), Some("custom"));
        assert_eq!(
            obj.get("customType").and_then(JsonValue::as_str),
            Some("dpi.share")
        );
        assert_eq!(
            obj.get("parentId").and_then(JsonValue::as_str),
            Some("abc12345")
        );
        let id = obj.get("id").and_then(JsonValue::as_str).expect("id");
        assert_eq!(id.len(), 8);
        let data = obj
            .get("data")
            .and_then(JsonValue::as_object)
            .expect("data");
        assert_eq!(
            data.get("systemPrompt").and_then(JsonValue::as_str),
            Some("You are helpful.")
        );
        let recorded_tools = data
            .get("tools")
            .and_then(JsonValue::as_array)
            .expect("tools");
        assert_eq!(recorded_tools.len(), 1);
        assert_eq!(
            recorded_tools[0].get("name").and_then(JsonValue::as_str),
            Some("read")
        );
    }

    #[test]
    fn parses_gist_id_and_formats_links() {
        assert_eq!(
            parse_gist_id("https://gist.github.com/user/0123456789abcdef\n"),
            Some("0123456789abcdef")
        );
        assert_eq!(parse_gist_id("   "), None);
        let status = format_gist_share_status("https://pi.dev/session/#123", "https://gist/123");
        assert!(status.contains("https://pi.dev/session/#123"));
        assert!(status.contains("https://gist/123"));
    }
}

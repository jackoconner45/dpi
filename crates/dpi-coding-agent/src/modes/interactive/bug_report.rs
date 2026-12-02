// Interactive `/bug` flow: consent prompts, the metadata/diagnostics bundle, the archive export and the
// session record, ported from `modes/interactive/bug-report.ts`.
//
// The original is one async function that awaits four dialogs, the model's summary and the upload. This
// port's host loop is synchronous, so the same flow is a state machine: [`BugReportRun`] answers one
// dialog at a time and returns what the host does next ([`BugReportAction`]). The model summary is the
// one step that cannot run on the UI thread, so it is handed to the host (`FlowUi::summarize`) and
// resumed through [`resume_summary`]. Everything else - the prompts' words, the bundle, the archive and
// the lines - is here and runs without a terminal.
//
// What differs, and why:
//
//   * `collectBugReportMetadata` and `collectBugReportDiagnostics` are ported here rather than in
//     `core::bug_report`, whose module doc names them as the part it left out for want of a caller; this
//     is that caller. The values they describe (the model, the provider's auth status, the extension
//     list, the settings documents) come from [`BugReportSession`], which the host fills from the
//     session it already has, so the collector itself reads no live state but the environment.
//   * `uploadBugReport` (`core/bug-report-upload.ts`) is ported as `core::bug_report_upload`: the
//     multipart body and the response parse are pure and oracle-tested, and the running host
//     supplies the uploader over `dpi-mcp`'s fetch. A flow constructed without one still reports
//     [`UPLOAD_UNAVAILABLE`] and the original's "Upload failed" fallback offers the zip.
//   * The original's "Failed to build bug report" line has no ported path: `build_bug_report_bundle`
//     serialises and returns, so there is no failure to catch for it.
//   * The report's `environment.runtime` is `null`: the original writes `node/<version>` or
//     `bun/<version>`, and this port has no such runtime segment (`dpi_ai_core::Runtime::host` leaves it
//     absent for the same reason). `osRelease`/`osVersion` come from `/proc/sys/kernel/osrelease` and
//     `uname`, and are `null` on a platform that answers neither.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use dpi_ai_core::{JsonObject, JsonValue, Model, ModelThinkingLevel};
use dpi_tui::component::SharedComponent;
use url::Url;

use crate::config::MIRRORED_VERSION;
use crate::core::bug_report::{
    BUG_REPORT_CUSTOM_ENTRY_TYPE, BUG_REPORT_SCHEMA_VERSION, BugReportBundle,
    bug_report_archive_file_name, redact_json_value, redact_url, write_bug_report_archive,
};
use crate::core::crash_log::{CrashRecord, clear_crash_log, read_crash_log};
use crate::core::keybindings::KeybindingsManager;
use crate::core::session_export::serialize_session_branch;
use crate::modes::interactive::components::bordered_loader::BorderedLoader;
use crate::modes::interactive::components::extension_editor::{
    ExtensionEditorComponent, ExtensionEditorOptions,
};
use crate::modes::interactive::components::extension_selector::{
    ExtensionSelectorComponent, ExtensionSelectorOptions,
};
use crate::modes::interactive::session_share::{
    FlowUi, ShareToolSchema, create_share_trailing_entries,
};
use crate::modes::interactive::theme::theme::default_theme;
use crate::radius::get_radius_gateway_url;
use crate::session_manager::{SessionEntry, SessionManager, iso_timestamp};
use crate::utils::dpi_user_agent::get_dpi_user_agent;
use crate::utils::tools_manager::is_offline_mode_enabled;
use crate::utils::zip::DosDateTime;

/// Consent disclosure shown at the start of `/bug`.
pub const BUG_REPORT_DISCLAIMER: &str = "This report goes to the dpi developers (Earendil) and is not shared publicly. It includes your dpi version, operating system, the current model and provider configuration (without API keys), loaded extensions, settings, and provider error diagnostics from this session.";

/// Warning shown when asking whether to include the full transcript.
pub const BUG_REPORT_TRANSCRIPT_NOTE: &str = "The transcript contains your messages, model output, tool calls and their results, including file contents and command output read during this session.";

/// The line an upload delivery shows while `core/bug-report-upload.ts` is unported.
pub const UPLOAD_UNAVAILABLE: &str =
    "Bug report upload is not available in this build; export a zip archive instead";

/// The refusal `/bug` gives an upload while `DPI_OFFLINE` is set.
pub const OFFLINE_UPLOAD_REFUSAL: &str =
    "Uploading bug reports requires online mode. Use Export as Zip instead.";

/// The line a cancelled `/bug` leaves behind.
pub const BUG_REPORT_CANCELLED: &str = "Bug report cancelled";

/// How the user chooses to deliver a bug report.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BugReportDelivery {
    /// Upload directly to the Radius bug-report endpoint.
    Upload,
    /// Write `dpi-bug-report-<id>.zip` to the current directory.
    Zip,
}

/// Collected options from the `/bug` prompt flow.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BugReportOptions {
    /// The trimmed description, when the user wrote one.
    pub hint: Option<String>,
    /// Whether the transcript travels with the report.
    pub include_session: bool,
    /// Whether a model-written summary travels instead.
    pub include_summary: bool,
    /// How the report is delivered.
    pub delivery: BugReportDelivery,
}

/// One loaded extension as a report describes it, `describeExtension`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ExtensionDescription {
    /// The extension's file.
    pub path: String,
    /// Where it came from, before redaction.
    pub source: String,
    /// Its scope, such as `project` or `user`.
    pub scope: String,
    /// Its origin, such as `package` or `local`.
    pub origin: String,
    /// Whether the extension asked not to be listed.
    pub hidden: bool,
}

/// One provider as a report describes it, `describeProvider`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ProviderDescription {
    /// The provider id.
    pub id: String,
    /// The provider's display name.
    pub name: String,
    /// Its base URL, before redaction.
    pub base_url: Option<String>,
    /// The header names it sends, sorted.
    pub header_names: Vec<String>,
    /// `["api_key"]`, `["oauth"]`, or both, in the original's order.
    pub auth_types: Vec<String>,
    /// `modelRuntime.getProviderAuthStatus`, as the `{ configured, source?, label? }` object.
    pub auth_status: JsonValue,
    /// `modelRuntime.isUsingOAuth`.
    pub using_oauth: bool,
    /// `modelRuntime.getRegisteredProviderIds().includes(id)`.
    pub registered_by_extension: bool,
}

/// Everything `/bug` reports that is not the user's answers, gathered from the running session.
pub struct BugReportSession {
    /// The session's manager, the source of the transcript and the record.
    pub session_manager: Arc<SessionManager>,
    /// The working directory the archive is written to, `process.cwd()` in the original.
    pub cwd: PathBuf,
    /// The rendered system prompt, recorded in the transcript's `dpi.share` entry.
    pub system_prompt: String,
    /// The tools the model saw, recorded in the transcript's `dpi.share` entry.
    pub tools: Vec<ShareToolSchema>,
    /// `session.sessionId`.
    pub session_id: String,
    /// `session.messages.length`.
    pub message_count: usize,
    /// The model the session is on, when it has one.
    pub model: Option<Model>,
    /// The provider the model belongs to, when the host could describe it.
    pub provider: Option<ProviderDescription>,
    /// `session.thinkingLevel`.
    pub thinking_level: ModelThinkingLevel,
    /// The extensions that were loaded.
    pub extensions: Vec<ExtensionDescription>,
    /// The extensions that failed to load, as `(path, error)`.
    pub extension_errors: Vec<(String, String)>,
    /// The global settings document.
    pub global_settings: JsonValue,
    /// The project settings document.
    pub project_settings: JsonValue,
    /// `DPI_OFFLINE`, through the port's own reading of it.
    pub offline: bool,
}

impl BugReportSession {
    /// A session with everything the manager itself can answer already filled in.
    ///
    /// The host still supplies the model, the provider description, the thinking level, the loaded
    /// extensions and the two settings documents, because none of them live in the manager.
    #[must_use]
    pub fn new(session_manager: Arc<SessionManager>) -> Self {
        Self {
            cwd: PathBuf::from(session_manager.cwd()),
            session_id: session_manager.session_id(),
            message_count: session_manager.entries().len(),
            system_prompt: String::new(),
            tools: Vec::new(),
            model: None,
            provider: None,
            thinking_level: ModelThinkingLevel::Off,
            extensions: Vec::new(),
            extension_errors: Vec::new(),
            global_settings: JsonValue::Object(JsonObject::default()),
            project_settings: JsonValue::Object(JsonObject::default()),
            offline: offline_from_environment(),
            session_manager,
        }
    }

    /// The name the prompts and the report use for the current model.
    #[must_use]
    pub fn model_name(&self) -> String {
        self.model.as_ref().map_or_else(
            || "the current model".to_owned(),
            |model| model.name.clone(),
        )
    }

    /// The provider id the summary note names, `model.provider`.
    fn provider_id(&self) -> String {
        self.model.as_ref().map_or_else(
            || "your provider".to_owned(),
            |model| model.provider.as_str().to_owned(),
        )
    }
}

/// Custom transcript entry payload persisted under [`BUG_REPORT_CUSTOM_ENTRY_TYPE`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BugReportSessionEntryData {
    /// The report id.
    pub id: String,
    /// When the report was created.
    pub created_at: String,
    /// The user's description, when any.
    pub hint: Option<String>,
    /// Whether the transcript was included.
    pub session_included: bool,
    /// Whether a summary was included.
    pub summary_included: bool,
    /// How it was delivered.
    pub delivery: BugReportDelivery,
    /// The archive's path, for a zip export.
    pub path: Option<String>,
}

impl BugReportSessionEntryData {
    /// Serializes this entry payload to the JSON shape recorded in the transcript.
    #[must_use]
    pub fn to_json(&self) -> JsonValue {
        let mut obj = JsonObject::default();
        obj.insert("id", self.id.as_str());
        obj.insert("createdAt", self.created_at.as_str());
        if let Some(hint) = &self.hint {
            obj.insert("hint", hint.as_str());
        }
        obj.insert("sessionIncluded", self.session_included);
        obj.insert("summaryIncluded", self.summary_included);
        obj.insert(
            "delivery",
            match self.delivery {
                BugReportDelivery::Upload => "upload",
                BugReportDelivery::Zip => "zip",
            },
        );
        if let Some(path) = &self.path {
            obj.insert("path", path.as_str());
        }
        JsonValue::Object(obj)
    }
}

/// Host upload callback for `BugReportDelivery::Upload`, `uploadBugReport`.
pub type BugReportUploader = Box<dyn FnMut(&BugReportBundle) -> Result<String, String>>;

/// Extracts the hostname displayed in the final upload consent prompt.
#[must_use]
pub fn bug_report_gateway_host() -> String {
    let url = get_radius_gateway_url();
    Url::parse(&url)
        .ok()
        .and_then(|parsed| parsed.host_str().map(str::to_owned))
        .unwrap_or(url)
}

/// Formats the final delivery choice prompt description matching the TypeScript `/bug` dialog.
#[must_use]
pub fn format_bug_report_delivery_description(
    description: &str,
    include_session: bool,
    include_summary: bool,
    model_name: Option<&str>,
) -> String {
    let desc_label = if description.trim().is_empty() {
        "none"
    } else {
        description.trim()
    };
    let session_label = if include_session {
        "included"
    } else {
        "not included"
    };
    let summary_label = if include_summary {
        format!("written by {}", model_name.unwrap_or("the current model"))
    } else {
        "none".to_owned()
    };
    let host = bug_report_gateway_host();
    format!(
        "Description: {desc_label}\nTranscript: {session_label}\nSummary: {summary_label}\n\nUpload sends the report to {host}. Export writes a zip archive to the current directory instead."
    )
}

/// `collectEnvironment`: the machine and terminal a report is filed from.
///
/// `runtime` is `null` because the port has no `node`/`bun` runtime to name, and the user agent is the
/// port's own (`Runtime::host` leaves the runtime segment absent for the same reason).
#[must_use]
pub fn collect_bug_report_environment() -> JsonValue {
    let mut terminal = JsonObject::default();
    terminal.insert("term", env_or_null("TERM"));
    terminal.insert("program", env_or_null("TERM_PROGRAM"));
    terminal.insert("programVersion", env_or_null("TERM_PROGRAM_VERSION"));
    terminal.insert("colorterm", env_or_null("COLORTERM"));
    terminal.insert("tmux", std::env::var_os("TMUX").is_some());
    terminal.insert(
        "ssh",
        std::env::var_os("SSH_CONNECTION").is_some()
            || std::env::var_os("SSH_CLIENT").is_some()
            || std::env::var_os("SSH_TTY").is_some(),
    );
    terminal.insert("ci", std::env::var_os("CI").is_some());

    let mut names: Vec<String> = std::env::vars()
        .map(|(name, _)| name)
        .filter(|name| name.starts_with("DPI_"))
        .collect();
    names.sort();

    let mut object = JsonObject::default();
    object.insert("version", MIRRORED_VERSION);
    object.insert(
        "userAgent",
        get_dpi_user_agent(MIRRORED_VERSION, Some(&dpi_ai_core::Runtime::host())),
    );
    object.insert("runtime", JsonValue::Null);
    object.insert("platform", node_platform_name());
    object.insert("arch", node_arch_name());
    object.insert(
        "osRelease",
        os_release().map_or(JsonValue::Null, JsonValue::String),
    );
    object.insert(
        "osVersion",
        os_version().map_or(JsonValue::Null, JsonValue::String),
    );
    object.insert(
        "shell",
        shell_name().map_or(JsonValue::Null, JsonValue::String),
    );
    object.insert("terminal", JsonValue::Object(terminal));
    object.insert(
        "piEnvironmentVariables",
        JsonValue::Array(names.into_iter().map(JsonValue::String).collect()),
    );
    JsonValue::Object(object)
}

/// One environment variable's value, or `null` when it is unset or empty (`process.env[name] || null`).
fn env_or_null(name: &str) -> JsonValue {
    std::env::var(name)
        .ok()
        .filter(|value| !value.is_empty())
        .map_or(JsonValue::Null, JsonValue::String)
}

/// `process.platform`'s spelling: `darwin`, `win32`, `linux`.
#[must_use]
pub fn node_platform_name() -> String {
    match std::env::consts::OS {
        "macos" => "darwin",
        "windows" => "win32",
        other => other,
    }
    .to_owned()
}

/// `process.arch`'s spelling: `x64`, `arm64`, `ia32`.
#[must_use]
pub fn node_arch_name() -> String {
    match std::env::consts::ARCH {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        "x86" => "ia32",
        other => other,
    }
    .to_owned()
}

/// `os.release()`: the kernel release.
fn os_release() -> Option<String> {
    if let Ok(release) = std::fs::read_to_string("/proc/sys/kernel/osrelease") {
        let release = release.trim();
        if !release.is_empty() {
            return Some(release.to_owned());
        }
    }
    uname_field("-r")
}

/// `os.version()`: the kernel version string.
fn os_version() -> Option<String> {
    if cfg!(target_os = "linux") {
        if let Ok(version) = std::fs::read_to_string("/proc/version") {
            let version = version.trim();
            if !version.is_empty() {
                return Some(version.to_owned());
            }
        }
    }
    uname_field("-v")
}

/// One `uname` field, for the platforms that do not expose it as a file.
fn uname_field(flag: &str) -> Option<String> {
    let output = std::process::Command::new("uname")
        .arg(flag)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let value = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    (!value.is_empty()).then_some(value)
}

/// `process.env.SHELL?.split(/[\\/]/).pop()`.
fn shell_name() -> Option<String> {
    let shell = std::env::var("SHELL")
        .ok()
        .filter(|value| !value.is_empty())?;
    shell
        .rsplit(['/', '\\'])
        .next()
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
}

/// `describeModel`: what a report says about the current model, with no credential in it.
#[must_use]
pub fn describe_model(model: &Model) -> JsonValue {
    let mut object = JsonObject::default();
    object.insert("provider", model.provider.as_str());
    object.insert("id", model.id.as_str());
    object.insert("name", model.name.as_str());
    object.insert("api", model.api.as_str());
    object.insert("baseUrl", redact_url(&model.base_url));
    object.insert("reasoning", model.reasoning);
    object.insert(
        "input",
        JsonValue::Array(
            model
                .input
                .iter()
                .filter_map(|modality| serde_json::to_value(modality).ok())
                .map(JsonValue::from)
                .collect(),
        ),
    );
    object.insert("contextWindow", model.context_window.get());
    object.insert("maxTokens", model.max_tokens.get());
    object.insert(
        "samplingParams",
        optional_redacted(model.sampling_params.as_ref()),
    );
    object.insert("compat", optional_redacted(model.compat.as_ref()));
    object.insert(
        "thinkingLevelMap",
        model
            .thinking_level_map
            .as_ref()
            .map_or(JsonValue::Null, |map| {
                JsonValue::from(serde_json::to_value(map).unwrap_or_default())
            }),
    );
    let mut header_names: Vec<String> = model
        .headers
        .as_ref()
        .map(|headers| headers.keys().map(str::to_owned).collect())
        .unwrap_or_default();
    header_names.sort();
    object.insert(
        "headerNames",
        JsonValue::Array(header_names.into_iter().map(JsonValue::String).collect()),
    );
    JsonValue::Object(object)
}

/// A serializable member, redacted, or `null` when the model has none.
fn optional_redacted<T: serde::Serialize>(value: Option<&T>) -> JsonValue {
    value.map_or(JsonValue::Null, |value| {
        let json = serde_json::to_string(value).unwrap_or_else(|_| "null".to_owned());
        JsonValue::parse(&json).map_or(JsonValue::Null, |json| redact_json_value(&json))
    })
}

/// `describeProvider`: the provider's identity and auth shape, without a credential.
#[must_use]
pub fn describe_provider(provider: &ProviderDescription) -> JsonValue {
    let mut object = JsonObject::default();
    object.insert("id", provider.id.as_str());
    object.insert("name", provider.name.as_str());
    object.insert(
        "baseUrl",
        provider
            .base_url
            .as_ref()
            .map_or(JsonValue::Null, |url| JsonValue::String(redact_url(url))),
    );
    object.insert(
        "headerNames",
        JsonValue::Array(
            provider
                .header_names
                .iter()
                .cloned()
                .map(JsonValue::String)
                .collect(),
        ),
    );
    object.insert(
        "authTypes",
        JsonValue::Array(
            provider
                .auth_types
                .iter()
                .cloned()
                .map(JsonValue::String)
                .collect(),
        ),
    );
    object.insert("authStatus", provider.auth_status.clone());
    object.insert("usingOAuth", provider.using_oauth);
    object.insert("registeredByExtension", provider.registered_by_extension);
    JsonValue::Object(object)
}

/// [`describe_provider`]'s inputs, read from the running runtime for the session's model.
///
/// The original's provider object carries the base URL and headers `models.json` declared; this crate's
/// `Provider` keeps the id, the name and the auth semantics, and the URL/header members arrive through
/// the config this runtime was built from, so they are reported empty here rather than guessed.
#[must_use]
pub fn provider_description(
    runtime: &crate::core::model_runtime::ModelRuntime,
    model: &Model,
) -> Option<ProviderDescription> {
    let provider = runtime.get_provider(model.provider.as_str())?;
    let status = runtime.get_provider_auth_status(&provider.id);
    let mut auth_types = Vec::new();
    if provider.auth.api_key.is_some() {
        auth_types.push("api_key".to_owned());
    }
    if provider.auth.oauth.is_some() {
        auth_types.push("oauth".to_owned());
    }
    let mut auth_status = JsonObject::default();
    auth_status.insert("configured", status.configured);
    if let Some(source) = status.source {
        auth_status.insert("source", source.as_str());
    }
    if let Some(label) = &status.label {
        auth_status.insert("label", label.as_str());
    }
    Some(ProviderDescription {
        id: provider.id.clone(),
        name: provider.name.clone(),
        base_url: None,
        header_names: Vec::new(),
        auth_types,
        auth_status: JsonValue::Object(auth_status),
        using_oauth: runtime.is_using_oauth(&provider.id),
        registered_by_extension: runtime
            .get_registered_provider_ids()
            .iter()
            .any(|id| id == &provider.id),
    })
}

/// `describeExtension`.
#[must_use]
pub fn describe_extension(extension: &ExtensionDescription) -> JsonValue {
    let mut object = JsonObject::default();
    object.insert("path", extension.path.as_str());
    object.insert("source", redact_url(&extension.source));
    object.insert("scope", extension.scope.as_str());
    object.insert("origin", extension.origin.as_str());
    object.insert("hidden", extension.hidden);
    JsonValue::Object(object)
}

/// `redactSettings`: the settings a report may carry, with the device identities removed.
#[must_use]
pub fn redact_settings(settings: &JsonValue) -> JsonValue {
    let mut object = match settings {
        JsonValue::Object(object) => object.clone(),
        other => return redact_json_value(other),
    };
    object.remove("trackingId");
    object.remove("deviceId");
    redact_json_value(&JsonValue::Object(object))
}

/// What [`collect_bug_report_metadata`] describes beyond the session: the user's answers, the id, and
/// the clock the report was started at.
pub struct BugReportMetadataInputs<'a> {
    /// The user's description, already trimmed.
    pub hint: Option<&'a str>,
    /// Whether the transcript is attached.
    pub include_session: bool,
    /// Whether a summary is attached.
    pub include_summary: bool,
    /// The report id, a UUIDv7 in the original.
    pub id: &'a str,
    /// `new Date().toISOString()`.
    pub created_at: &'a str,
    /// The session the report is about.
    pub session: &'a BugReportSession,
}

/// `collectBugReportMetadata`.
#[must_use]
pub fn collect_bug_report_metadata(inputs: &BugReportMetadataInputs<'_>) -> JsonValue {
    let session = inputs.session;
    let mut about = JsonObject::default();
    about.insert("id", session.session_id.as_str());
    about.insert("included", inputs.include_session);
    about.insert("summaryIncluded", inputs.include_summary);
    about.insert("messageCount", session.message_count as f64);
    if inputs.include_session {
        about.insert("cwd", session.cwd.to_string_lossy().into_owned());
    }

    let mut settings = JsonObject::default();
    settings.insert("global", redact_settings(&session.global_settings));
    settings.insert("project", redact_settings(&session.project_settings));

    let mut object = JsonObject::default();
    object.insert("schemaVersion", f64::from(BUG_REPORT_SCHEMA_VERSION));
    object.insert("id", inputs.id);
    object.insert("createdAt", inputs.created_at);
    object.insert(
        "hint",
        inputs
            .hint
            .map_or(JsonValue::Null, |hint| JsonValue::String(hint.to_owned())),
    );
    object.insert("environment", collect_bug_report_environment());
    object.insert("session", JsonValue::Object(about));
    object.insert(
        "model",
        session
            .model
            .as_ref()
            .map_or(JsonValue::Null, describe_model),
    );
    object.insert(
        "provider",
        session
            .provider
            .as_ref()
            .map_or(JsonValue::Null, describe_provider),
    );
    object.insert(
        "thinkingLevel",
        JsonValue::from(serde_json::to_value(session.thinking_level).unwrap_or_default()),
    );
    object.insert(
        "extensions",
        JsonValue::Array(session.extensions.iter().map(describe_extension).collect()),
    );
    object.insert(
        "extensionErrors",
        JsonValue::Array(
            session
                .extension_errors
                .iter()
                .map(|(path, error)| {
                    let mut entry = JsonObject::default();
                    entry.insert("path", path.as_str());
                    entry.insert("error", error.as_str());
                    JsonValue::Object(entry)
                })
                .collect(),
        ),
    );
    object.insert("settings", JsonValue::Object(settings));
    JsonValue::Object(object)
}

/// `collectBugReportDiagnostics`: every failed assistant turn, without its content.
#[must_use]
pub fn collect_bug_report_diagnostics(
    session_manager: &SessionManager,
    crashes: &[CrashRecord],
) -> JsonValue {
    let entries = session_manager.entries();
    let mut assistant = Vec::new();
    let mut assistant_message_count = 0_usize;
    for entry in &entries {
        let SessionEntry::Message {
            id,
            timestamp,
            message,
            ..
        } = entry
        else {
            continue;
        };
        if message.get("role").and_then(JsonValue::as_str) != Some("assistant") {
            continue;
        }
        assistant_message_count += 1;
        let diagnostics = message
            .get("diagnostics")
            .and_then(JsonValue::as_array)
            .map(<[JsonValue]>::to_vec)
            .unwrap_or_default();
        let stop_reason = message.get("stopReason").and_then(JsonValue::as_str);
        let error_message = message.get("errorMessage").and_then(JsonValue::as_str);
        if diagnostics.is_empty()
            && stop_reason != Some("error")
            && stop_reason != Some("aborted")
            && error_message.is_none()
        {
            continue;
        }

        let mut record = JsonObject::default();
        record.insert("entryId", id.as_str());
        record.insert("timestamp", timestamp.as_str());
        for field in ["provider", "model", "api"] {
            record.insert(
                field,
                message.get(field).cloned().unwrap_or(JsonValue::Null),
            );
        }
        record.insert(
            "stopReason",
            stop_reason.map_or(JsonValue::Null, |reason| {
                JsonValue::String(reason.to_owned())
            }),
        );
        if let Some(raw) = message.get("rawStopReason") {
            record.insert("rawStopReason", raw.clone());
        }
        if let Some(error) = error_message {
            record.insert("errorMessage", error);
        }
        record.insert("diagnostics", JsonValue::Array(diagnostics));
        assistant.push(JsonValue::Object(record));
    }

    let crash_values = crashes
        .iter()
        .filter_map(|record| serde_json::to_string(record).ok())
        .filter_map(|json| JsonValue::parse(&json).ok())
        .map(|value| match value {
            JsonValue::Object(mut object) => {
                object.remove("notified");
                JsonValue::Object(object)
            }
            other => other,
        })
        .collect::<Vec<_>>();

    let mut object = JsonObject::default();
    object.insert("schemaVersion", f64::from(BUG_REPORT_SCHEMA_VERSION));
    object.insert("sessionId", session_manager.session_id());
    object.insert("entryCount", entries.len() as f64);
    object.insert("assistantMessageCount", assistant_message_count as f64);
    object.insert("assistant", JsonValue::Array(assistant));
    object.insert("crashes", JsonValue::Array(crash_values));
    JsonValue::Object(object)
}

/// Serializes diagnostics containing session metadata and crash records read from the crash log.
///
/// Kept for a caller that has no session manager; the flow uses [`collect_bug_report_diagnostics`].
#[must_use]
pub fn collect_basic_bug_report_diagnostics(crashes: &[CrashRecord]) -> JsonValue {
    let crash_values = crashes
        .iter()
        .filter_map(|record| serde_json::to_string(record).ok())
        .filter_map(|json| JsonValue::parse(&json).ok())
        .collect::<Vec<_>>();
    let mut obj = JsonObject::default();
    obj.insert("crashes", JsonValue::Array(crash_values));
    JsonValue::Object(obj)
}

/// Builds a [`BugReportBundle`] from prebuilt metadata and optionally serializes the active branch.
#[must_use]
#[allow(clippy::too_many_arguments)]
pub fn build_bug_report_bundle(
    metadata: JsonValue,
    diagnostics: Option<JsonValue>,
    summary: Option<String>,
    session_manager: &SessionManager,
    system_prompt: &str,
    tools: &[ShareToolSchema],
    include_session: bool,
    now_ms: f64,
) -> BugReportBundle {
    let crashes = read_crash_log(None);
    let diag = diagnostics.unwrap_or_else(|| collect_basic_bug_report_diagnostics(&crashes));
    let session_jsonl = if include_session {
        let create = |parent_id: Option<&str>, timestamp: &str| {
            create_share_trailing_entries(system_prompt, tools, parent_id, timestamp)
        };
        Some(serialize_session_branch(
            session_manager,
            now_ms,
            Some(&create),
        ))
    } else {
        None
    };

    BugReportBundle {
        metadata,
        diagnostics: diag,
        session_jsonl,
        summary,
    }
}

/// Resolves the output zip archive path inside `cwd` for `report_id`.
#[must_use]
pub fn bug_report_archive_output_path(cwd: &Path, report_id: &str) -> PathBuf {
    cwd.join(bug_report_archive_file_name(report_id))
}

/// Records the submitted/exported bug report in the session transcript and clears notified crash logs.
pub fn record_bug_report_in_session(
    session_manager: &SessionManager,
    report_id: &str,
    created_at: &str,
    options: &BugReportOptions,
    delivery_path: Option<String>,
    has_crashes: bool,
) -> String {
    let entry = BugReportSessionEntryData {
        id: report_id.to_owned(),
        created_at: created_at.to_owned(),
        hint: options.hint.clone(),
        session_included: options.include_session,
        summary_included: options.include_summary,
        delivery: options.delivery,
        path: delivery_path,
    };
    let entry_id =
        session_manager.append_custom_entry(BUG_REPORT_CUSTOM_ENTRY_TYPE, Some(entry.to_json()));
    if has_crashes {
        clear_crash_log(None);
    }
    entry_id
}

/// Exports `bundle` as a zip archive in `cwd` and records the export in `session_manager`.
///
/// # Errors
/// Returns any archive creation error message.
pub fn export_bug_report_zip(
    bundle: &BugReportBundle,
    report_id: &str,
    created_at: &str,
    cwd: &Path,
    session_manager: &SessionManager,
    options: &BugReportOptions,
    modified: DosDateTime,
) -> Result<PathBuf, String> {
    let archive_path = bug_report_archive_output_path(cwd, report_id);
    write_bug_report_archive(bundle, &archive_path, modified)
        .map_err(|err| format!("Failed to write bug report: {err}"))?;
    let has_crashes = bundle
        .diagnostics
        .get("crashes")
        .and_then(JsonValue::as_array)
        .is_some_and(|arr| !arr.is_empty());
    record_bug_report_in_session(
        session_manager,
        report_id,
        created_at,
        options,
        Some(archive_path.to_string_lossy().into_owned()),
        has_crashes,
    );
    Ok(archive_path)
}

/// What delivering a report produced.
pub enum BugReportDeliveryOutcome {
    /// One line: a status carrying the report id or the archive, or the error the original shows.
    Line {
        /// Whether the line is `showError`.
        error: bool,
        /// The line's text.
        message: String,
    },
    /// The upload failed; the original asks whether to export a zip instead.
    UploadFailed {
        /// The upload's error message.
        failure: String,
    },
}

/// Builds and delivers one report: upload first, or the zip archive.
///
/// The upload's failure is returned rather than shown, because the original answers it with another
/// dialog; [`BugReportRun`] turns it into that dialog.
pub fn deliver_bug_report(
    session: &BugReportSession,
    options: &BugReportOptions,
    summary: Option<String>,
    upload: Option<&mut BugReportUploader>,
    now_ms: f64,
) -> BugReportDeliveryOutcome {
    let id = dpi_ai::uuid::uuidv7()
        .unwrap_or_else(|_| "00000000-0000-7000-8000-000000000000".to_owned());
    let created_at = iso_timestamp(now_ms);
    let metadata = collect_bug_report_metadata(&BugReportMetadataInputs {
        hint: options.hint.as_deref(),
        include_session: options.include_session,
        include_summary: options.include_summary,
        id: &id,
        created_at: &created_at,
        session,
    });
    let diagnostics =
        collect_bug_report_diagnostics(&session.session_manager, &read_crash_log(None));
    let bundle = build_bug_report_bundle(
        metadata,
        Some(diagnostics),
        summary,
        &session.session_manager,
        &session.system_prompt,
        &session.tools,
        options.include_session,
        now_ms,
    );

    if options.delivery == BugReportDelivery::Upload {
        let Some(upload) = upload else {
            return BugReportDeliveryOutcome::UploadFailed {
                failure: UPLOAD_UNAVAILABLE.to_owned(),
            };
        };
        let has_crashes = bundle
            .diagnostics
            .get("crashes")
            .and_then(JsonValue::as_array)
            .is_some_and(|arr| !arr.is_empty());
        return match upload(&bundle) {
            Ok(report_id) => {
                record_bug_report_in_session(
                    &session.session_manager,
                    &id,
                    &created_at,
                    options,
                    None,
                    has_crashes,
                );
                BugReportDeliveryOutcome::Line {
                    error: false,
                    message: format!("Bug report uploaded. Report ID: {report_id}"),
                }
            }
            Err(failure) => BugReportDeliveryOutcome::UploadFailed { failure },
        };
    }

    match export_bug_report_zip(
        &bundle,
        &id,
        &created_at,
        &session.cwd,
        &session.session_manager,
        options,
        DosDateTime::utc((now_ms / 1000.0) as i64),
    ) {
        Ok(path) => BugReportDeliveryOutcome::Line {
            error: false,
            message: format!(
                "Bug report exported to: {}\nReport ID: {id}",
                path.display()
            ),
        },
        Err(message) => BugReportDeliveryOutcome::Line {
            error: true,
            message,
        },
    }
}

/// A dialog the flow is waiting on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BugReportPrompt {
    /// The description editor, `ExtensionEditorComponent`.
    Hint {
        /// The dialog's title.
        title: String,
        /// The disclaimer and the question.
        description: String,
        /// The text the user already typed after `/bug`.
        initial: Option<String>,
    },
    /// A choice list, `ExtensionSelectorComponent`.
    Choice {
        /// The list's title.
        title: String,
        /// The rows, in the original's order.
        options: Vec<String>,
        /// The explanatory text under the title.
        description: Option<String>,
    },
}

/// What the host does after one answer.
pub enum BugReportAction {
    /// Mount this dialog and route its answer back through [`BugReportRun::answer`].
    Prompt(BugReportPrompt),
    /// Ask the session for the summary; the host resumes through [`resume_summary`].
    Summarize {
        /// The description the summary should account for.
        hint: Option<String>,
    },
    /// Show one line and leave the flow.
    Line {
        /// Whether the line is `showError`.
        error: bool,
        /// The line's text.
        message: String,
    },
}

/// One answer to a dialog.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BugReportAnswer {
    /// The description editor's value.
    Hint(String),
    /// The chosen row's label.
    Choice(String),
    /// The dialog was dismissed, Escape or a cancel row.
    Cancel,
}

/// The step the prompt flow is on, `promptForOptions`'s position.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Step {
    Hint,
    Transcript,
    Summary,
    Delivery,
    UploadFallback,
    Done,
}

/// The `/bug` flow as the host holds it: the dialogs' answers, the report's inputs and the clock.
pub struct BugReportRun {
    session: BugReportSession,
    step: Step,
    /// The text typed after `/bug`, prefilled into the editor exactly as it was typed.
    initial_hint: Option<String>,
    /// The trimmed description, set once the editor is submitted.
    hint: Option<String>,
    include_session: bool,
    include_summary: bool,
    summary: Option<String>,
    delivery: BugReportDelivery,
    fallback_failure: Option<String>,
    keybindings: Rc<RefCell<KeybindingsManager>>,
    external_editor_command: Option<String>,
    upload: Option<BugReportUploader>,
    now_ms: f64,
}

impl BugReportRun {
    /// Starts the flow at the description editor, prefilled with the text typed after `/bug`.
    #[must_use]
    pub fn new(
        session: BugReportSession,
        initial_hint: Option<&str>,
        keybindings: Rc<RefCell<KeybindingsManager>>,
        external_editor_command: Option<&str>,
        upload: Option<BugReportUploader>,
        now_ms: f64,
    ) -> Self {
        Self {
            session,
            step: Step::Hint,
            initial_hint: initial_hint.map(str::to_owned),
            hint: None,
            include_session: true,
            include_summary: false,
            summary: None,
            delivery: BugReportDelivery::Zip,
            fallback_failure: None,
            keybindings,
            external_editor_command: external_editor_command.map(str::to_owned),
            upload,
            now_ms,
        }
    }

    /// The dialog for the current step, or `None` once the flow has ended.
    #[must_use]
    pub fn prompt(&self) -> Option<BugReportPrompt> {
        match self.step {
            Step::Hint => Some(BugReportPrompt::Hint {
                title: "Report a bug".to_owned(),
                description: format!("{BUG_REPORT_DISCLAIMER}\n\nWhat went wrong? (optional)"),
                initial: self.initial_hint.clone(),
            }),
            Step::Transcript => Some(BugReportPrompt::Choice {
                title: "Include the session transcript?".to_owned(),
                options: vec!["Yes, include the transcript".to_owned(), "No".to_owned()],
                description: Some(BUG_REPORT_TRANSCRIPT_NOTE.to_owned()),
            }),
            Step::Summary => Some(BugReportPrompt::Choice {
                title: format!(
                    "Attach a summary written by {} instead?",
                    self.session.model_name()
                ),
                options: vec!["Yes, generate a summary".to_owned(), "No".to_owned()],
                description: Some(format!(
                    "The transcript is sent to {} with your credentials and tokens. Only the generated summary is attached; the transcript stays on your machine.",
                    self.session.provider_id()
                )),
            }),
            Step::Delivery => Some(BugReportPrompt::Choice {
                title: "Bug report".to_owned(),
                options: vec![
                    "Upload Report".to_owned(),
                    "Export as Zip".to_owned(),
                    "Cancel".to_owned(),
                ],
                description: Some(format_bug_report_delivery_description(
                    self.hint.as_deref().unwrap_or_default(),
                    self.include_session,
                    self.include_summary,
                    self.session.model.as_ref().map(|model| model.name.as_str()),
                )),
            }),
            Step::UploadFallback => Some(BugReportPrompt::Choice {
                title: "Upload failed".to_owned(),
                options: vec!["Export as Zip".to_owned(), "Cancel".to_owned()],
                description: Some(format!(
                    "{}\n\nExport the report as a zip archive instead?",
                    self.fallback_failure
                        .as_deref()
                        .unwrap_or(UPLOAD_UNAVAILABLE)
                )),
            }),
            Step::Done => None,
        }
    }

    /// The keybindings the description editor needs.
    #[must_use]
    pub fn keybindings(&self) -> Rc<RefCell<KeybindingsManager>> {
        Rc::clone(&self.keybindings)
    }

    /// The external editor the description editor may open.
    #[must_use]
    pub fn external_editor_command(&self) -> Option<&str> {
        self.external_editor_command.as_deref()
    }

    /// Answers the mounted dialog and returns what the host does next.
    pub fn answer(&mut self, answer: BugReportAnswer) -> BugReportAction {
        match answer {
            BugReportAnswer::Cancel => self.cancel(),
            BugReportAnswer::Hint(value) => {
                let trimmed = value.trim();
                self.hint = (!trimmed.is_empty()).then(|| trimmed.to_owned());
                self.step = Step::Transcript;
                self.next_prompt()
            }
            BugReportAnswer::Choice(label) => self.choose(&label),
        }
    }

    /// Takes the model's summary, once the host has it.
    pub fn apply_summary(&mut self, result: Result<String, String>) -> BugReportAction {
        match result {
            Ok(summary) => {
                self.summary = Some(summary);
                self.deliver()
            }
            Err(message) => {
                self.step = Step::Done;
                BugReportAction::Line {
                    error: true,
                    message: format!("Failed to write bug report summary: {message}"),
                }
            }
        }
    }

    /// The options collected so far, once the flow has them.
    #[must_use]
    pub fn options(&self) -> BugReportOptions {
        BugReportOptions {
            hint: self.hint.clone(),
            include_session: self.include_session,
            include_summary: self.include_summary,
            delivery: self.delivery,
        }
    }

    fn cancel(&mut self) -> BugReportAction {
        self.step = Step::Done;
        BugReportAction::Line {
            error: false,
            message: BUG_REPORT_CANCELLED.to_owned(),
        }
    }

    fn choose(&mut self, label: &str) -> BugReportAction {
        match self.step {
            Step::Transcript => {
                self.include_session = label != "No";
                self.step = if self.include_session {
                    Step::Delivery
                } else {
                    Step::Summary
                };
                self.next_prompt()
            }
            Step::Summary => {
                self.include_summary = label != "No";
                self.step = Step::Delivery;
                self.next_prompt()
            }
            Step::Delivery => {
                if label == "Cancel" {
                    return self.cancel();
                }
                self.delivery = if label == "Upload Report" {
                    BugReportDelivery::Upload
                } else {
                    BugReportDelivery::Zip
                };
                // The original refuses an upload in offline mode before it asks for a summary.
                if self.delivery == BugReportDelivery::Upload && self.session.offline {
                    self.step = Step::Done;
                    return BugReportAction::Line {
                        error: true,
                        message: OFFLINE_UPLOAD_REFUSAL.to_owned(),
                    };
                }
                if self.include_summary {
                    // The summary arrives through `apply_summary`, which delivers; no prompt is mounted
                    // in between, so the step stays where it is.
                    return BugReportAction::Summarize {
                        hint: self.hint.clone(),
                    };
                }
                self.deliver()
            }
            Step::UploadFallback => {
                if label != "Export as Zip" {
                    return self.cancel();
                }
                self.delivery = BugReportDelivery::Zip;
                self.deliver()
            }
            Step::Hint | Step::Done => self.next_prompt(),
        }
    }

    fn next_prompt(&mut self) -> BugReportAction {
        match self.prompt() {
            Some(prompt) => BugReportAction::Prompt(prompt),
            None => self.cancel(),
        }
    }

    /// Delivers with the answers collected so far.
    ///
    /// A zip after a failed upload builds the bundle again, where the original exports the bundle it
    /// already built; the only difference is the fresh report id, and the failed upload left no record
    /// naming the old one.
    fn deliver(&mut self) -> BugReportAction {
        let options = self.options();
        let outcome = deliver_bug_report(
            &self.session,
            &options,
            self.summary.clone(),
            self.upload.as_mut(),
            self.now_ms,
        );
        match outcome {
            BugReportDeliveryOutcome::Line { error, message } => {
                self.step = Step::Done;
                BugReportAction::Line { error, message }
            }
            BugReportDeliveryOutcome::UploadFailed { failure } => {
                self.fallback_failure = Some(failure);
                self.step = Step::UploadFallback;
                self.next_prompt()
            }
        }
    }
}

/// The host side of `/bug`: the shared flow seam plus the one background step.
pub trait BugReportHost: FlowUi {
    /// Starts `session.summarize_for_bug_report` for `hint` in the background.
    ///
    /// The answer comes back through [`resume_summary`]: it needs the session's transport, which lives
    /// on the agent thread, while the dialogs live on the UI thread.
    fn summarize(&mut self, hint: Option<String>);
}

/// Mounts the flow's first dialog and every dialog after it, until the flow leaves a line.
pub fn run_bug_report(run: Rc<RefCell<BugReportRun>>, ui: Rc<RefCell<dyn BugReportHost>>) {
    let Some(prompt) = run.borrow().prompt() else {
        return;
    };
    next_step(prompt, run, ui);
}

/// Resumes the flow with the summary the host asked the session for.
pub fn resume_summary(
    run: Rc<RefCell<BugReportRun>>,
    ui: Rc<RefCell<dyn BugReportHost>>,
    result: Result<String, String>,
) {
    ui.borrow_mut().restore_editor();
    let action = run.borrow_mut().apply_summary(result);
    apply(action, run, ui);
}

/// What happens after one answer: mount the next dialog, ask for the summary, or show the line.
fn apply(
    action: BugReportAction,
    run: Rc<RefCell<BugReportRun>>,
    ui: Rc<RefCell<dyn BugReportHost>>,
) {
    match action {
        BugReportAction::Prompt(prompt) => next_step(prompt, run, ui),
        BugReportAction::Summarize { hint } => {
            ui.borrow_mut().restore_editor();
            let label = format!(
                "Writing summary with {}...",
                run.borrow().session.model_name()
            );
            let loader = Rc::new(RefCell::new(BorderedLoader::new(default_theme(), label)))
                as SharedComponent;
            ui.borrow_mut().show(loader);
            ui.borrow_mut().summarize(hint);
        }
        BugReportAction::Line { error, message } => {
            ui.borrow_mut().restore_editor();
            if error {
                ui.borrow_mut().error(&message);
            } else {
                ui.borrow_mut().status(&message);
            }
        }
    }
}

/// Mounts one dialog, routing its submit/select and cancel answers back into the flow.
fn next_step(
    prompt: BugReportPrompt,
    run: Rc<RefCell<BugReportRun>>,
    ui: Rc<RefCell<dyn BugReportHost>>,
) {
    let component: SharedComponent = match prompt {
        BugReportPrompt::Hint {
            title,
            description,
            initial,
        } => {
            let submit_run = Rc::clone(&run);
            let submit_ui = Rc::clone(&ui);
            let cancel_run = Rc::clone(&run);
            let cancel_ui = Rc::clone(&ui);
            let editor = ExtensionEditorComponent::new(
                run.borrow().keybindings(),
                &title,
                initial.as_deref(),
                Box::new(move |value| {
                    let action = submit_run.borrow_mut().answer(BugReportAnswer::Hint(value));
                    apply(action, Rc::clone(&submit_run), Rc::clone(&submit_ui));
                }),
                Box::new(move || {
                    let action = cancel_run.borrow_mut().answer(BugReportAnswer::Cancel);
                    apply(action, Rc::clone(&cancel_run), Rc::clone(&cancel_ui));
                }),
                ExtensionEditorOptions {
                    description: Some(description),
                    ..ExtensionEditorOptions::default()
                },
                run.borrow().external_editor_command(),
            );
            Rc::new(RefCell::new(editor))
        }
        BugReportPrompt::Choice {
            title,
            options,
            description,
        } => {
            let submit_run = Rc::clone(&run);
            let submit_ui = Rc::clone(&ui);
            let cancel_run = Rc::clone(&run);
            let cancel_ui = Rc::clone(&ui);
            let selector = ExtensionSelectorComponent::new(
                &title,
                options,
                Box::new(move |label: &str| {
                    let action = submit_run
                        .borrow_mut()
                        .answer(BugReportAnswer::Choice(label.to_owned()));
                    apply(action, Rc::clone(&submit_run), Rc::clone(&submit_ui));
                }),
                Box::new(move || {
                    let action = cancel_run.borrow_mut().answer(BugReportAnswer::Cancel);
                    apply(action, Rc::clone(&cancel_run), Rc::clone(&cancel_ui));
                }),
                ExtensionSelectorOptions {
                    description,
                    ..ExtensionSelectorOptions::default()
                },
            );
            Rc::new(RefCell::new(selector))
        }
    };
    ui.borrow_mut().show(component);
}

/// The `DPI_OFFLINE` reading the flow uses, matching the host's own helper.
#[must_use]
pub fn offline_from_environment() -> bool {
    is_offline_mode_enabled(std::env::var("DPI_OFFLINE").ok().as_deref())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_delivery_description_with_summary_and_gateway_host() {
        let text = format_bug_report_delivery_description(
            "crash on save",
            false,
            true,
            Some("claude-sonnet-4"),
        );
        assert!(text.contains("Description: crash on save"));
        assert!(text.contains("Transcript: not included"));
        assert!(text.contains("Summary: written by claude-sonnet-4"));
        assert!(text.contains("radius.pi.dev"));
    }

    #[test]
    fn a_provider_description_redacts_its_base_url() {
        let provider = ProviderDescription {
            id: "custom".to_owned(),
            name: "Custom".to_owned(),
            base_url: Some("https://user:pw@example.com/v1".to_owned()),
            header_names: vec!["X-Custom".to_owned()],
            auth_types: vec!["api_key".to_owned()],
            auth_status: JsonValue::parse(r#"{"configured":true,"source":"stored"}"#)
                .expect("JSON"),
            using_oauth: false,
            registered_by_extension: true,
        };
        let json = describe_provider(&provider);
        assert_eq!(
            json.get("baseUrl").and_then(JsonValue::as_str),
            Some("https://example.com/v1")
        );
        assert_eq!(
            json.get("authStatus")
                .and_then(|status| status.get("configured"))
                .and_then(JsonValue::as_bool),
            Some(true)
        );
        assert_eq!(
            json.get("registeredByExtension")
                .and_then(JsonValue::as_bool),
            Some(true)
        );
    }

    #[test]
    fn archive_output_path_joins_cwd_and_report_name() {
        let path = bug_report_archive_output_path(Path::new("/tmp/project"), "rpt-42");
        assert_eq!(
            path,
            PathBuf::from("/tmp/project/dpi-bug-report-rpt-42.zip")
        );
    }

    #[test]
    fn session_entry_data_serializes_expected_fields() {
        let data = BugReportSessionEntryData {
            id: "019abc".to_owned(),
            created_at: "2026-01-01T00:00:00Z".to_owned(),
            hint: Some("freeze".to_owned()),
            session_included: true,
            summary_included: false,
            delivery: BugReportDelivery::Zip,
            path: Some("/tmp/dpi-bug-report-019abc.zip".to_owned()),
        };
        let json = data.to_json();
        assert_eq!(json.get("id").and_then(JsonValue::as_str), Some("019abc"));
        assert_eq!(
            json.get("delivery").and_then(JsonValue::as_str),
            Some("zip")
        );
        assert_eq!(
            json.get("sessionIncluded").and_then(JsonValue::as_bool),
            Some(true)
        );
    }
}

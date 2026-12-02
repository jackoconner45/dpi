// `core/export-html/index.ts` - a session exported as one self-contained HTML file.
//
// The export is a document, not a screen: the template, its CSS, its JavaScript and the vendored
// markdown/highlight bundles are read once and the session is embedded as base64 JSON, so the file
// opens anywhere with no network and no second request. What has to match the original is therefore
// the *generated text*: the CSS custom properties derived from the theme, the substituted template,
// and the base64 payload a reader parses. The template files themselves are the original's, shipped
// alongside the package; this port takes them from the caller rather than from a package directory it
// would have to find at run time (see the deviation at [`ExportTemplates::from_dir`]).
//
// ## Two entry points, because the original has two
//
// [`export_session_to_html`] exports a live session and can pre-render custom tools; it refuses an
// in-memory session, which has no file to name the output after. [`export_from_file`] opens a session
// file and exports it, which is what the CLI does for an arbitrary path.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use base64::Engine;
use dpi_agent::AgentState;
use dpi_ai_core::json_pretty::to_json_pretty_text;
use dpi_ai_core::{JsonObject, JsonValue};

use crate::config::PackageInfo;
use crate::core::export_html::tool_renderer::{RenderedResultHtml, ToolHtmlRenderer};
use crate::modes::interactive::theme::theme::{
    ThemeExportColors, get_resolved_theme_colors, get_resolved_theme_colors_in_order,
    get_theme_export_colors,
};
use crate::session_manager::{SessionEntry, SessionHeader, SessionManager};

/// The five files plus three vendor bundles a template directory holds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExportTemplates {
    /// `template.html`, with its `{{...}}` placeholders.
    pub template: String,
    /// `template.css`, with `{{THEME_VARS}}`, `{{BODY_BG}}`, `{{CONTAINER_BG}}`, `{{INFO_BG}}`.
    pub css: String,
    /// `template.js`.
    pub javascript: String,
    /// `vendor/marked.min.js`.
    pub marked: String,
    /// `vendor/marked-cjk-friendly.min.js`.
    pub marked_cjk_friendly: String,
    /// `vendor/highlight.min.js`.
    pub highlight: String,
}

impl ExportTemplates {
    /// Read the six files from a directory laid out like `src/core/export-html/`.
    ///
    /// The original resolves that directory from its own package location
    /// (`getExportTemplateDir()`); a library here is handed one instead, for the same reason
    /// `config.rs` takes the agent directory: a path derived from where the binary happens to live is
    /// the host's business, and a test can point at the checkout's copy without an install.
    pub fn from_dir(dir: impl AsRef<Path>) -> std::io::Result<Self> {
        let dir = dir.as_ref();
        let read = |relative: &str| std::fs::read_to_string(dir.join(relative));
        Ok(Self {
            template: read("template.html")?,
            css: read("template.css")?,
            javascript: read("template.js")?,
            marked: read("vendor/marked.min.js")?,
            marked_cjk_friendly: read("vendor/marked-cjk-friendly.min.js")?,
            highlight: read("vendor/highlight.min.js")?,
        })
    }
}

/// What an export may be given.
#[derive(Default)]
pub struct ExportOptions {
    /// The file to write; the original derives one from the session when absent.
    pub output_path: Option<String>,
    /// The theme whose colours the CSS carries.
    pub theme_name: Option<String>,
    /// Renders a custom tool's row. Without one, custom tools fall back to the template's own
    /// structured rendering.
    pub tool_renderer: Option<std::rc::Rc<dyn ToolHtmlRenderer>>,
}

/// Why an export did not produce a file.
#[derive(Debug)]
pub enum ExportError {
    /// The original's "Cannot export in-memory session to HTML".
    InMemorySession,
    /// The original's "Nothing to export yet - start a conversation first".
    NothingToExport,
    /// The original's `File not found: <path>`.
    FileNotFound(String),
    /// Reading the templates or writing the document failed.
    Io(std::io::Error),
    /// Opening the session file failed.
    Session(String),
}

impl std::fmt::Display for ExportError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InMemorySession => formatter.write_str("Cannot export in-memory session to HTML"),
            Self::NothingToExport => {
                formatter.write_str("Nothing to export yet - start a conversation first")
            }
            Self::FileNotFound(path) => write!(formatter, "File not found: {path}"),
            Self::Io(error) => write!(formatter, "{error}"),
            Self::Session(error) => formatter.write_str(error),
        }
    }
}

impl std::error::Error for ExportError {}

impl From<std::io::Error> for ExportError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error)
    }
}

/// One custom tool's pre-rendered HTML, keyed in the payload by tool call id.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RenderedToolHtml {
    /// The call row.
    pub call_html: Option<String>,
    /// The collapsed result, when it differs from the expanded one.
    pub result_html_collapsed: Option<String>,
    /// The expanded result.
    pub result_html_expanded: Option<String>,
}

impl From<RenderedResultHtml> for RenderedToolHtml {
    fn from(rendered: RenderedResultHtml) -> Self {
        Self {
            call_html: None,
            result_html_collapsed: rendered.collapsed,
            result_html_expanded: rendered.expanded,
        }
    }
}

/// The tools the HTML template itself draws; everything else is a custom tool's own row.
const TEMPLATE_RENDERED_TOOLS: [&str; 5] = ["bash", "read", "write", "edit", "ls"];

/// The session document the template embeds, as the original's `SessionData`.
pub struct SessionData {
    /// The session header, or `null`.
    pub header: Option<SessionHeader>,
    /// Every entry of the file.
    pub entries: Vec<SessionEntry>,
    /// The leaf the tree is focused on, or `null`.
    pub leaf_id: Option<String>,
    /// The replayed system prompt, when the export was given live state.
    pub system_prompt: Option<String>,
    /// The tools that were active, as the model saw them.
    pub tools: Vec<ExportedTool>,
    /// Custom tool rendering, by tool call id.
    pub rendered_tools: BTreeMap<String, RenderedToolHtml>,
}

/// The three members of a tool definition an export shows.
#[derive(Clone, Debug, PartialEq)]
pub struct ExportedTool {
    /// The tool's name.
    pub name: String,
    /// What the tool does.
    pub description: String,
    /// Its argument schema.
    pub parameters: JsonObject,
}

/// Export a live session, pre-rendering custom tools when a renderer was supplied.
pub fn export_session_to_html(
    session: &SessionManager,
    state: Option<&AgentState>,
    options: &ExportOptions,
    templates: &ExportTemplates,
    info: &PackageInfo,
) -> Result<String, ExportError> {
    let Some(session_file) = session.session_file() else {
        return Err(ExportError::InMemorySession);
    };
    if !Path::new(&session_file).exists() {
        return Err(ExportError::NothingToExport);
    }

    let entries = session.entries();
    let mut rendered_tools = BTreeMap::new();
    if let Some(renderer) = &options.tool_renderer {
        rendered_tools = pre_render_custom_tools(&entries, renderer.as_ref());
        // Only included when something was actually rendered, which is the original's check.
        if rendered_tools.is_empty() {
            rendered_tools = BTreeMap::new();
        }
    }

    let data = SessionData {
        header: session.header(),
        entries,
        leaf_id: session.leaf_id(),
        system_prompt: state.map(|state| state.system_prompt.clone()),
        tools: state.map(exported_tools).unwrap_or_default(),
        rendered_tools,
    };

    let html = generate_html(&data, templates, options.theme_name.as_deref());

    let output_path = options.output_path.clone().unwrap_or_else(|| {
        let base = file_stem(&session_file);
        format!("{}-session-{base}.html", info.app_name)
    });
    let output_path = normalize_output_path(&output_path);
    std::fs::write(&output_path, html)?;
    Ok(output_path)
}

/// Export a session file the caller names, without live state.
pub fn export_from_file(
    input_path: &str,
    options: &ExportOptions,
    templates: &ExportTemplates,
    info: &PackageInfo,
) -> Result<String, ExportError> {
    let resolved = crate::utils::paths::resolve_path(
        input_path,
        "",
        &crate::utils::paths::PathInputOptions::default(),
    );
    if !Path::new(&resolved).exists() {
        return Err(ExportError::FileNotFound(resolved));
    }
    let session = SessionManager::open(
        &resolved,
        None,
        None,
        std::sync::Arc::new(crate::session_manager::SystemSessionClock),
        crate::utils::paths::PathPlatform::Posix,
    );

    let data = SessionData {
        header: session.header(),
        entries: session.entries(),
        leaf_id: session.leaf_id(),
        system_prompt: None,
        tools: Vec::new(),
        rendered_tools: BTreeMap::new(),
    };
    let html = generate_html(&data, templates, options.theme_name.as_deref());

    let output_path = options
        .output_path
        .clone()
        .unwrap_or_else(|| format!("{}-session-{}.html", info.app_name, file_stem(&resolved)));
    let output_path = normalize_output_path(&output_path);
    std::fs::write(&output_path, html)?;
    Ok(output_path)
}

/// The document itself: the template with the CSS, the scripts and the base64 session substituted in.
#[must_use]
pub fn generate_html(
    data: &SessionData,
    templates: &ExportTemplates,
    theme_name: Option<&str>,
) -> String {
    let theme_vars = generate_theme_vars(theme_name);
    let colors = get_resolved_theme_colors(theme_name);
    let theme_export = get_theme_export_colors(theme_name);
    let user_message_bg = colors
        .get("userMessageBg")
        .cloned()
        .unwrap_or_else(|| "#343541".to_owned());
    let derived = derive_export_colors(&user_message_bg);
    let body_bg = theme_export.page_bg.clone().unwrap_or(derived.page_bg);
    let container_bg = theme_export.card_bg.clone().unwrap_or(derived.card_bg);
    let info_bg = theme_export.info_bg.clone().unwrap_or(derived.info_bg);

    // Base64 so the JSON needs no escaping inside an attribute or a script.
    let payload =
        base64::engine::general_purpose::STANDARD.encode(session_data_json(data).to_json_text());

    let css = js_replace_first(&templates.css, "{{THEME_VARS}}", &theme_vars);
    let css = js_replace_first(&css, "{{BODY_BG}}", &body_bg);
    let css = js_replace_first(&css, "{{CONTAINER_BG}}", &container_bg);
    let css = js_replace_first(&css, "{{INFO_BG}}", &info_bg);

    let html = js_replace_first(&templates.template, "{{CSS}}", &css);
    let html = js_replace_first(&html, "{{JS}}", &templates.javascript);
    let html = js_replace_first(&html, "{{SESSION_DATA}}", &payload);
    let html = js_replace_first(&html, "{{MARKED_JS}}", &templates.marked);
    let html = js_replace_first(
        &html,
        "{{MARKED_CJK_FRIENDLY_JS}}",
        &templates.marked_cjk_friendly,
    );
    js_replace_first(&html, "{{HIGHLIGHT_JS}}", &templates.highlight)
}

/// `String.prototype.replace(pattern, replacement)` for a string replacement.
///
/// This is not `str::replace`: JavaScript expands `$$`, `$&`, `` $` `` and `$'` inside the *replacement*
/// string, and the vendored `highlight.min.js` contains `$&` sequences. Inserting it literally would
/// change the document; expanding it the way JavaScript does reproduces the original byte for byte.
/// `$n` and `$<name>` stay literal here because every pattern in this template has no capture groups,
/// which is exactly what JavaScript does with an unmatched reference.
fn js_replace_first(haystack: &str, pattern: &str, replacement: &str) -> String {
    let Some(index) = haystack.find(pattern) else {
        return haystack.to_owned();
    };
    let before = &haystack[..index];
    let after = &haystack[index + pattern.len()..];
    let mut expanded = String::with_capacity(replacement.len());
    let mut chars = replacement.char_indices();
    while let Some((offset, character)) = chars.next() {
        if character != '$' {
            expanded.push(character);
            continue;
        }
        let rest = &replacement[offset + 1..];
        let mut rest_chars = rest.chars();
        match rest_chars.next() {
            Some('$') => {
                expanded.push('$');
                chars.next();
            }
            Some('&') => {
                expanded.push_str(pattern);
                chars.next();
            }
            Some('`') => {
                expanded.push_str(before);
                chars.next();
            }
            Some('\'') => {
                expanded.push_str(after);
                chars.next();
            }
            _ => expanded.push('$'),
        }
    }
    format!("{before}{expanded}{after}")
}

/// The `--token: value;` declarations the CSS carries, followed by the three export backgrounds.
///
/// The original walks the theme object in its own key order. This crate's theme colours are a sorted
/// map, so the declarations come out sorted; the set and every value match, and a consumer styles by
/// variable name. See `docs/PACKAGES.md` for the deviation.
#[must_use]
pub fn generate_theme_vars(theme_name: Option<&str>) -> String {
    // The original writes this block in the order its theme object was built, which for the system theme
    // is `system-theme.ts`'s literal key order. `--export` output is compared byte for byte, so the order
    // is carried rather than recomputed; a JSON theme falls back to name order (its colours come from the
    // file, and this port does not keep file order).
    let ordered = get_resolved_theme_colors_in_order(theme_name);
    let mut lines: Vec<String> = ordered
        .iter()
        .map(|(key, value)| format!("--{key}: {value};"))
        .collect();

    let theme_export = get_theme_export_colors(theme_name);
    let user_message_bg = ordered
        .iter()
        .find(|(key, _)| key == "userMessageBg")
        .map(|(_, value)| value.clone())
        .unwrap_or_else(|| "#343541".to_owned());
    let derived = derive_export_colors(&user_message_bg);

    lines.push(format!(
        "--exportPageBg: {};",
        theme_export.page_bg.unwrap_or(derived.page_bg)
    ));
    lines.push(format!(
        "--exportCardBg: {};",
        theme_export.card_bg.unwrap_or(derived.card_bg)
    ));
    lines.push(format!(
        "--exportInfoBg: {};",
        theme_export.info_bg.unwrap_or(derived.info_bg)
    ));

    lines.join("\n      ")
}

/// The three background colours an export derives from the user-message background.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DerivedExportColors {
    /// The page behind the transcript.
    pub page_bg: String,
    /// The transcript's card.
    pub card_bg: String,
    /// The information blocks.
    pub info_bg: String,
}

/// Derive the export backgrounds from a base colour, light or dark by its luminance.
#[must_use]
pub fn derive_export_colors(base_color: &str) -> DerivedExportColors {
    let Some(parsed) = parse_color(base_color) else {
        return DerivedExportColors {
            page_bg: "rgb(24, 24, 30)".to_owned(),
            card_bg: "rgb(30, 30, 36)".to_owned(),
            info_bg: "rgb(60, 55, 40)".to_owned(),
        };
    };
    let is_light = luminance(parsed) > 0.5;
    if is_light {
        return DerivedExportColors {
            page_bg: adjust_brightness(base_color, 0.96),
            card_bg: base_color.to_owned(),
            info_bg: format!(
                "rgb({}, {}, {})",
                parsed.0.saturating_add(10),
                parsed.1.saturating_add(5),
                parsed.2.saturating_sub(20)
            ),
        };
    }
    DerivedExportColors {
        page_bg: adjust_brightness(base_color, 0.7),
        card_bg: adjust_brightness(base_color, 0.85),
        info_bg: format!(
            "rgb({}, {}, {})",
            parsed.0.saturating_add(20),
            parsed.1.saturating_add(15),
            parsed.2
        ),
    }
}

/// `#RRGGBB` or `rgb(r, g, b)`, as the theme documents spell colours.
fn parse_color(color: &str) -> Option<(u8, u8, u8)> {
    if let Some(hex) = color.strip_prefix('#') {
        if hex.len() == 6 && hex.chars().all(|c| c.is_ascii_hexdigit()) {
            let channel = |index: usize| u8::from_str_radix(&hex[index..index + 2], 16).ok();
            return Some((channel(0)?, channel(2)?, channel(4)?));
        }
        return None;
    }
    let trimmed = color.trim();
    let inner = trimmed
        .strip_prefix("rgb")?
        .trim_start()
        .strip_prefix('(')?
        .strip_suffix(')')?;
    let parts: Vec<&str> = inner.split(',').map(str::trim).collect();
    if parts.len() != 3 {
        return None;
    }
    Some((
        parts[0].parse().ok()?,
        parts[1].parse().ok()?,
        parts[2].parse().ok()?,
    ))
}

/// Relative luminance, `0.0..=1.0`: the WCAG formula the original uses to decide light or dark.
fn luminance((r, g, b): (u8, u8, u8)) -> f64 {
    let to_linear = |channel: u8| {
        let s = f64::from(channel) / 255.0;
        if s <= 0.039_28 {
            s / 12.92
        } else {
            ((s + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * to_linear(r) + 0.7152 * to_linear(g) + 0.0722 * to_linear(b)
}

/// Scale a colour's channels; a factor above one lightens, below one darkens.
fn adjust_brightness(color: &str, factor: f64) -> String {
    let Some((r, g, b)) = parse_color(color) else {
        return color.to_owned();
    };
    let adjust = |channel: u8| (f64::from(channel) * factor).round().clamp(0.0, 255.0) as u8;
    format!("rgb({}, {}, {})", adjust(r), adjust(g), adjust(b))
}

/// Pre-render every custom tool the transcript touched.
///
/// Public because it is the part of the export that decides *which* tools are custom-rendered, and a
/// test can drive it without a live `AgentState`.
#[must_use]
pub fn pre_render_custom_tools(
    entries: &[SessionEntry],
    renderer: &dyn ToolHtmlRenderer,
) -> BTreeMap<String, RenderedToolHtml> {
    let mut rendered: BTreeMap<String, RenderedToolHtml> = BTreeMap::new();
    for entry in entries {
        let SessionEntry::Message { message, .. } = entry else {
            continue;
        };
        let role = message
            .get("role")
            .and_then(|role| role.as_str())
            .unwrap_or("");
        if role == "assistant" {
            let Some(blocks) = message
                .get("content")
                .and_then(|content| content.as_array())
            else {
                continue;
            };
            for block in blocks {
                if block.get("type").and_then(|kind| kind.as_str()) != Some("toolCall") {
                    continue;
                }
                let name = block
                    .get("name")
                    .and_then(|name| name.as_str())
                    .unwrap_or("");
                if TEMPLATE_RENDERED_TOOLS.contains(&name) {
                    continue;
                }
                let id = block.get("id").and_then(|id| id.as_str()).unwrap_or("");
                let arguments = block.get("arguments").cloned().unwrap_or(JsonValue::Null);
                if let Some(call_html) = renderer.render_call(id, name, &arguments) {
                    rendered.entry(id.to_owned()).or_default().call_html = Some(call_html);
                }
            }
        }
        if role == "toolResult" {
            let Some(id) = message.get("toolCallId").and_then(|id| id.as_str()) else {
                continue;
            };
            let tool_name = message
                .get("toolName")
                .and_then(|name| name.as_str())
                .unwrap_or("");
            let existing = rendered.contains_key(id);
            if !existing && TEMPLATE_RENDERED_TOOLS.contains(&tool_name) {
                continue;
            }
            let result = agent_tool_result(message);
            let is_error = message
                .get("isError")
                .and_then(|flag| flag.as_bool())
                .unwrap_or(false);
            if let Some(rendered_result) = renderer.render_result(id, tool_name, &result, is_error)
            {
                let slot = rendered.entry(id.to_owned()).or_default();
                slot.result_html_collapsed = rendered_result.collapsed;
                slot.result_html_expanded = rendered_result.expanded;
            }
        }
    }
    rendered
}

/// The `AgentToolResult` a stored tool result message describes.
fn agent_tool_result(message: &JsonValue) -> dpi_agent::AgentToolResult {
    let content = message
        .get("content")
        .and_then(|content| content.as_array())
        .map(|blocks| blocks.iter().filter_map(user_content_block).collect())
        .unwrap_or_default();
    dpi_agent::AgentToolResult {
        content,
        details: message.get("details").cloned(),
        structured_content: None,
        usage: None,
        is_error: message.get("isError").and_then(|flag| flag.as_bool()),
        terminate: None,
    }
}

/// One stored content block, as the tool-result content the renderer reads.
///
/// Parsed with the crate's own deserializer rather than rebuilt field by field: a stored block is the
/// wire shape, and a text block carries replay metadata (`textSignature`) a renderer does not read but
/// the type does.
fn user_content_block(block: &JsonValue) -> Option<dpi_ai_core::content::UserContentBlock> {
    serde_json::from_str(&block.to_json_text()).ok()
}

/// The tools of a live session, in the shape the payload carries.
fn exported_tools(state: &AgentState) -> Vec<ExportedTool> {
    state
        .tools
        .iter()
        .map(|tool| ExportedTool {
            name: tool.name().to_owned(),
            description: tool.description().to_owned(),
            parameters: tool.parameters().clone(),
        })
        .collect()
}

/// `SessionData` as the payload writes it: absent members are omitted, as `JSON.stringify` drops an
/// `undefined` property.
fn session_data_json(data: &SessionData) -> JsonValue {
    let mut object = JsonObject::new();
    object.insert(
        "header".to_owned(),
        data.header
            .as_ref()
            .map(SessionHeader::to_json)
            .unwrap_or(JsonValue::Null),
    );
    object.insert(
        "entries".to_owned(),
        JsonValue::Array(data.entries.iter().map(SessionEntry::to_json).collect()),
    );
    object.insert(
        "leafId".to_owned(),
        data.leaf_id
            .as_ref()
            .map(|id| JsonValue::from(id.as_str()))
            .unwrap_or(JsonValue::Null),
    );
    if let Some(system_prompt) = &data.system_prompt {
        object.insert(
            "systemPrompt".to_owned(),
            JsonValue::from(system_prompt.as_str()),
        );
    }
    if !data.tools.is_empty() {
        object.insert(
            "tools".to_owned(),
            JsonValue::Array(
                data.tools
                    .iter()
                    .map(|tool| {
                        let mut entry = JsonObject::new();
                        entry.insert("name".to_owned(), JsonValue::from(tool.name.as_str()));
                        entry.insert(
                            "description".to_owned(),
                            JsonValue::from(tool.description.as_str()),
                        );
                        entry.insert(
                            "parameters".to_owned(),
                            JsonValue::Object(tool.parameters.clone()),
                        );
                        JsonValue::Object(entry)
                    })
                    .collect(),
            ),
        );
    }
    if !data.rendered_tools.is_empty() {
        let mut tools = JsonObject::new();
        for (id, rendered) in &data.rendered_tools {
            let mut entry = JsonObject::new();
            if let Some(call) = &rendered.call_html {
                entry.insert("callHtml".to_owned(), JsonValue::from(call.as_str()));
            }
            if let Some(collapsed) = &rendered.result_html_collapsed {
                entry.insert(
                    "resultHtmlCollapsed".to_owned(),
                    JsonValue::from(collapsed.as_str()),
                );
            }
            if let Some(expanded) = &rendered.result_html_expanded {
                entry.insert(
                    "resultHtmlExpanded".to_owned(),
                    JsonValue::from(expanded.as_str()),
                );
            }
            tools.insert(id.clone(), JsonValue::Object(entry));
        }
        object.insert("renderedTools".to_owned(), JsonValue::Object(tools));
    }
    JsonValue::Object(object)
}

/// `basename(path, ".jsonl")`.
fn file_stem(path: &str) -> String {
    let name = path.rsplit(['/', '\\']).next().unwrap_or(path).to_owned();
    name.strip_suffix(".jsonl").unwrap_or(&name).to_owned()
}

/// `normalizePath(outputPath)`, which resolves what a caller typed relative to the working directory.
fn normalize_output_path(path: &str) -> String {
    crate::utils::paths::normalize_path(path, &crate::utils::paths::PathInputOptions::default())
}

/// The directory the original's `getExportTemplateDir()` resolves to for this checkout.
///
/// Kept for callers that want the checkout's own copy; an installed port passes its own directory to
/// [`ExportTemplates::from_dir`].
#[must_use]
pub fn export_template_dir(package_dir: &str) -> PathBuf {
    let package = Path::new(package_dir);
    let source_or_dist = if package.join("src").exists() {
        "src"
    } else {
        "dist"
    };
    package
        .join(source_or_dist)
        .join("core")
        .join("export-html")
}

/// The theme's own export overrides, for a caller that wants to render a preview.
#[must_use]
pub fn export_override_colors(theme_name: Option<&str>) -> ThemeExportColors {
    get_theme_export_colors(theme_name)
}

/// `to_json_pretty_text` over the payload, for a caller that wants the JSON an export embeds.
#[must_use]
pub fn session_payload_json(data: &SessionData) -> String {
    to_json_pretty_text(&session_data_json(data))
}

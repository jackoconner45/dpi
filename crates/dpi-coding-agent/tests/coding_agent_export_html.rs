// The oracle: the HTML session export against documents the original produced.
//
// Every expectation in `tests/fixtures/coding_agent_export_html.json` was recorded by
// `tools/suites/coding_agent_export_html.mjs`, which runs the real `exportFromFile` /
// `exportSessionToHtml` and records a SHA-256 of the document, its length, the theme declarations by
// name, and the decoded session payload. Nothing here is a hand-written expectation.
//
// What makes the comparison fair rather than convenient:
//
//   * **The hash covers the whole document.** The template, its CSS with the theme injected, the
//     three vendored bundles, and the base64 payload: one byte anywhere changes `sha256`. Recording
//     the 280 KB document inline would only make the fixture unreadable.
//   * **The theme declarations are compared by name as well as by hash.** `sha256SortedThemeVars`
//     hashes the document with the declaration block sorted, on both sides, because this port's theme
//     colours are a `BTreeMap` and therefore sorted where the original's follow the theme JSON's own
//     order. That is the one recorded deviation; every value and every other byte still has to match.
//   * **The payload is compared as text.** It is the session document a reader parses, so a renamed
//     member or a reordered `entries` array fails with the JSON visible rather than only as a hash.
//   * **The two refusal cases keep the original's sentences.** "Cannot export in-memory session to
//     HTML" and "File not found: <path>" are strings a user reads.
//
// The custom-tool case is driven through `pre_render_custom_tools` with a stub renderer that returns
// the same HTML the recorded TypeScript renderer did, so the decision "which tools are custom" and the
// payload the template embeds are both compared.

use std::path::{Path, PathBuf};

use dpi_agent::AgentToolResult;
use dpi_ai_core::{JsonObject, JsonValue};
use dpi_coding_agent::config::PackageInfo;
use dpi_coding_agent::core::export_html::index::{
    ExportError, ExportOptions, ExportTemplates, ExportedTool, RenderedToolHtml, SessionData,
    export_from_file, generate_html, pre_render_custom_tools,
};
use dpi_coding_agent::core::export_html::tool_renderer::{
    RenderedResultHtml, ToolHtmlRenderer, create_tool_html_renderer,
};
use dpi_coding_agent::session_manager::{SessionManager, SystemSessionClock};
use dpi_coding_agent::utils::paths::PathPlatform;
use serde_json::Value;
use sha2::{Digest, Sha256};

fn fixture() -> Value {
    let path =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/coding_agent_export_html.json");
    let text = std::fs::read_to_string(&path)
        .expect("regenerate with tools/suites/coding_agent_export_html.mjs");
    serde_json::from_str(&text).expect("the fixture is JSON")
}

/// The original's documents, which the suite and this test both read.
const TEMPLATE_DIR: &str = "/home/malachi/pi/packages/coding-agent/src/core/export-html";

struct TempRoot {
    path: PathBuf,
}

impl TempRoot {
    fn new() -> Self {
        let mut path = std::env::temp_dir();
        path.push(format!(
            "dpi-export-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or_default()
        ));
        std::fs::create_dir_all(&path).expect("temp root");
        Self { path }
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn sha256(text: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(text.as_bytes());
    hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// The document with the inlined theme declarations sorted by name, as the suite computes it.
///
/// The port's theme colours are a `BTreeMap`, so its declaration block is sorted where the original's
/// follows the theme JSON's order. Both sides apply the same rule: find the one contiguous run of lines
/// that are `--name: value;` declarations and sort that run, keeping the indentation of its first line.
fn sort_theme_vars(document: &str) -> String {
    let is_declaration = |line: &str| {
        let trimmed = line.trim();
        trimmed.starts_with("--") && trimmed.ends_with(';') && trimmed.contains(':')
    };
    let lines: Vec<&str> = document.split('\n').collect();
    let mut start: Option<usize> = None;
    let mut end: usize = 0;
    for (index, line) in lines.iter().enumerate() {
        if is_declaration(line) {
            start.get_or_insert(index);
            end = index;
        } else if start.is_some() {
            break;
        }
    }
    let Some(start) = start else {
        return document.to_owned();
    };
    let indent = &lines[start][..lines[start].len() - lines[start].trim_start().len()];
    let mut block: Vec<String> = lines[start..=end]
        .iter()
        .map(|line| line.trim().to_owned())
        .collect();
    block.sort();
    let mut out: Vec<String> = Vec::with_capacity(lines.len());
    out.extend(lines[..start].iter().map(|line| (*line).to_owned()));
    out.extend(block.into_iter().map(|line| format!("{indent}{line}")));
    out.extend(lines[end + 1..].iter().map(|line| (*line).to_owned()));
    out.join("\n")
}

fn theme_vars(document: &str) -> serde_json::Map<String, Value> {
    let mut out = serde_json::Map::new();
    let bytes = document.as_bytes();
    let mut cursor = 0;
    while let Some(found) = document[cursor..].find("--") {
        let name_start = cursor + found + 2;
        let Some(colon) = document[name_start..].find(':') else {
            break;
        };
        let name = &document[name_start..name_start + colon];
        if name.is_empty()
            || !name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        {
            cursor = name_start;
            continue;
        }
        let value_start = name_start + colon + 1;
        let Some(semicolon) = document[value_start..].find(';') else {
            break;
        };
        let value = document[value_start..value_start + semicolon].trim();
        out.insert(name.to_owned(), Value::String(value.to_owned()));
        cursor = value_start + semicolon + 1;
        let _ = bytes;
    }
    out
}

/// The `<script id="session-data">` payload, decoded.
fn payload(document: &str) -> String {
    use base64::Engine;
    let marker = "id=\"session-data\" type=\"application/json\">";
    let start = document
        .find(marker)
        .expect("the template keeps its payload element")
        + marker.len();
    let end = document[start..].find("</script>").expect("a closing tag") + start;
    let encoded = document[start..end].trim();
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .expect("the payload is base64");
    String::from_utf8(bytes).expect("the payload is UTF-8 JSON")
}

/// The session file the original was given, byte for byte.
///
/// The fixture records the exported file's text rather than the payload re-serialised: a stored message
/// keeps the member order the file had, and rebuilding it through a map would sort the keys and change
/// exactly the bytes under test.
fn write_session(root: &TempRoot, name: &str, text: &str) -> String {
    let dir = root.path.join(name);
    std::fs::create_dir_all(&dir).expect("session dir");
    let path = dir.join(format!("{name}.jsonl"));
    std::fs::write(&path, text).expect("session file");
    path.to_string_lossy().into_owned()
}

#[test]
fn the_export_is_the_document_the_original_writes() {
    let fixture = fixture();
    let templates = ExportTemplates::from_dir(TEMPLATE_DIR).expect("the original's templates");
    let info = PackageInfo::defaults();
    let root = TempRoot::new();
    let cases = fixture["cases"].as_array().expect("cases");
    assert!(cases.len() >= 6, "the fixture lost its cases");

    let exportable: Vec<&Value> = cases
        .iter()
        .filter(|case| case["sha256"].is_string())
        .collect();
    assert_eq!(exportable.len(), 4, "four cases produce a document");

    for case in exportable {
        let name = case["name"].as_str().expect("name");
        let expected_payload = case["payload"].as_str().expect("payload");
        let session_text = case["sessionText"].as_str().expect("session text");
        let session_path = write_session(&root, name, session_text);

        let options = ExportOptions {
            output_path: Some(
                root.path
                    .join(format!("{name}.html"))
                    .to_string_lossy()
                    .into_owned(),
            ),
            theme_name: Some(theme_of(name).to_owned()),
            tool_renderer: None,
        };

        let document = if name == "customTools_preRendered" {
            custom_tool_document(&session_path, expected_payload, &templates)
        } else {
            let written = export_from_file(&session_path, &options, &templates, &info)
                .unwrap_or_else(|error| panic!("{name}: {error}"));
            std::fs::read_to_string(&written).expect("the written document")
        };

        assert_eq!(
            payload(&document),
            expected_payload,
            "{name}: the embedded session payload differs"
        );
        assert_eq!(
            theme_vars(&document),
            serde_json::from_value::<serde_json::Map<String, Value>>(case["themeVars"].clone())
                .expect("recorded theme vars"),
            "{name}: a theme declaration differs"
        );
        assert_eq!(
            sha256(&sort_theme_vars(&document)),
            case["sha256SortedThemeVars"].as_str().expect("sorted hash"),
            "{name}: a byte outside the theme declaration block differs"
        );
    }
}

/// The theme each case was exported with.
fn theme_of(name: &str) -> &'static str {
    if name.contains("light") {
        "light"
    } else {
        "dark"
    }
}

/// The custom-tool document, built through the same pieces `export_session_to_html` uses.
fn custom_tool_document(
    session_path: &str,
    expected_payload: &str,
    templates: &ExportTemplates,
) -> String {
    let session = SessionManager::open(
        session_path,
        None,
        None,
        std::sync::Arc::new(SystemSessionClock),
        PathPlatform::Posix,
    );
    let entries = session.entries();

    // The suite's renderer, reproduced: the export's job is to call it, and this stub's output is the
    // recorded expectation of what it returned.
    struct StubRenderer;
    impl ToolHtmlRenderer for StubRenderer {
        fn render_call(&self, _id: &str, tool_name: &str, args: &JsonValue) -> Option<String> {
            Some(format!(
                "<div class=\"call\">{tool_name}:{}</div>",
                args.to_json_text()
            ))
        }

        fn render_result(
            &self,
            _id: &str,
            _tool_name: &str,
            result: &AgentToolResult,
            is_error: bool,
        ) -> Option<RenderedResultHtml> {
            let text: String = result
                .content
                .iter()
                .map(text_of_block)
                .collect::<Vec<_>>()
                .join("");
            let details = result
                .details
                .as_ref()
                .map(JsonValue::to_json_text)
                .unwrap_or_else(|| "null".to_owned());
            Some(RenderedResultHtml {
                collapsed: Some(format!("<div class=\"collapsed\">{text}</div>")),
                expanded: Some(format!(
                    "<div class=\"expanded\">{text}:{details}:{is_error}</div>"
                )),
            })
        }
    }

    let rendered = pre_render_custom_tools(&entries, &StubRenderer);

    // Parsed through the ordered value: the fixture's own `serde_json` copy has sorted the schema's
    // members, and member order is part of what the model reads.
    let recorded =
        dpi_ai_core::JsonValue::parse(expected_payload).expect("the recorded payload is JSON");
    let tools_json = recorded
        .get("tools")
        .and_then(|tools| tools.as_array())
        .map(<[JsonValue]>::to_vec)
        .unwrap_or_default();
    let expected_rendered: Value = serde_json::from_str(
        &recorded
            .get("renderedTools")
            .map(JsonValue::to_json_text)
            .unwrap_or_else(|| "null".to_owned()),
    )
    .expect("rendered tools");
    let actual_rendered = JsonValue::Object(
        rendered
            .iter()
            .map(|(id, html)| {
                let entry = rendered_tool_json(html);
                (id.clone(), JsonValue::Object(entry))
            })
            .collect::<JsonObject>(),
    );
    assert_eq!(
        serde_json::from_str::<Value>(&actual_rendered.to_json_text()).expect("json"),
        expected_rendered,
        "customTools_preRendered: the pre-rendered tools differ"
    );

    let data = SessionData {
        header: session.header(),
        entries,
        leaf_id: session.leaf_id(),
        system_prompt: recorded
            .get("systemPrompt")
            .and_then(|prompt| prompt.as_str())
            .map(str::to_owned),
        tools: tools_json
            .iter()
            .map(|tool| ExportedTool {
                name: tool
                    .get("name")
                    .and_then(|name| name.as_str())
                    .unwrap_or_default()
                    .to_owned(),
                description: tool
                    .get("description")
                    .and_then(|description| description.as_str())
                    .unwrap_or_default()
                    .to_owned(),
                // Parsed through the ordered value, not `serde_json`: a schema's member order is what
                // the model reads.
                parameters: tool
                    .get("parameters")
                    .and_then(|parameters| parameters.as_object().cloned())
                    .unwrap_or_default(),
            })
            .collect(),
        rendered_tools: rendered,
    };

    generate_html(&data, templates, Some("dark"))
}

fn rendered_tool_json(html: &RenderedToolHtml) -> JsonObject {
    let mut entry = JsonObject::new();
    if let Some(call) = &html.call_html {
        entry.insert("callHtml".to_owned(), JsonValue::from(call.as_str()));
    }
    if let Some(collapsed) = &html.result_html_collapsed {
        entry.insert(
            "resultHtmlCollapsed".to_owned(),
            JsonValue::from(collapsed.as_str()),
        );
    }
    if let Some(expanded) = &html.result_html_expanded {
        entry.insert(
            "resultHtmlExpanded".to_owned(),
            JsonValue::from(expanded.as_str()),
        );
    }
    entry
}

fn text_of_block(block: &dpi_ai_core::content::UserContentBlock) -> String {
    match block {
        dpi_ai_core::content::UserContentBlock::Text(text) => text.text.clone(),
        _ => String::new(),
    }
}

#[test]
fn a_refused_export_keeps_the_originals_sentences() {
    let templates = ExportTemplates::from_dir(TEMPLATE_DIR).expect("templates");
    let info = PackageInfo::defaults();
    let options = ExportOptions::default();

    let missing = export_from_file("/nonexistent/session.jsonl", &options, &templates, &info)
        .expect_err("a missing file is refused");
    assert!(matches!(missing, ExportError::FileNotFound(_)));
    assert!(missing.to_string().starts_with("File not found: "));

    let in_memory = SessionManager::in_memory(
        "/work",
        dpi_coding_agent::session_manager::NewSessionOptions::default(),
        None,
        std::sync::Arc::new(SystemSessionClock),
        PathPlatform::Posix,
    );
    let refused = dpi_coding_agent::core::export_html::index::export_session_to_html(
        &in_memory, None, &options, &templates, &info,
    )
    .expect_err("an in-memory session is refused");
    assert_eq!(
        refused.to_string(),
        "Cannot export in-memory session to HTML"
    );
}

#[test]
fn the_tool_renderer_answers_none_when_a_tool_has_no_custom_row() {
    let renderer = create_tool_html_renderer(
        dpi_coding_agent::core::export_html::tool_renderer::ToolHtmlRendererDeps {
            get_tool_renderers: std::sync::Arc::new(|_name: &str| None),
            cwd: "/work".to_owned(),
            width: 100,
        },
    );
    assert!(
        renderer
            .render_call("id", "bash", &JsonValue::Null)
            .is_none()
    );
}

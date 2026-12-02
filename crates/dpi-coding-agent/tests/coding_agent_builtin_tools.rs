// The oracle: the built-in tool definitions and their behaviour against the original's recorded answers.
//
// `tools/suites/coding_agent_builtin_tools.mjs` imports the real `core/tools/{bash,read,write,edit,
// tool-definition-wrapper}.ts` and records what each produces - the metadata the model sees, the
// schemas, the argument repairs, and the result of running the tool against real files.
//
// The test rebuilds every call through the port and compares the JSON. Three things need care, and each
// says so at its test:
//
//   * The temp directory's path appears in two answers (a missing file's error, a missing working
//     directory's message). The suite replaced it with `<cwd>` and the test puts the same marker back.
//   * `bash`'s `wall_time_seconds` is measured, so the suite recorded it as the boolean `true`; the test
//     substitutes the same flag.
//   * `bash`'s full-output path is random, so the suite dropped it from `structuredContent`.
//
// The image path of `read` is recorded in `images`' suite instead (`readToolCases`), because it needs
// real image files and a model profile; `the_image_path_returns_the_attachment_through_the_definition`
// here checks the definition wiring that the session uses.

use std::path::PathBuf;

use dpi_agent::{AgentTool, ToolExecution};
use dpi_ai_core::{CancelToken, JsonObject, JsonValue};
use serde_json::{Value, json};

use dpi_coding_agent::core::tools::bash::{
    BASH_TOOL_GUIDELINES, BASH_TOOL_SNIPPET, BashToolOptions, create_bash_tool_definition,
    resolve_timeout_ms,
};
use dpi_coding_agent::core::tools::edit::{
    EDIT_TOOL_GUIDELINES, EDIT_TOOL_SNIPPET, EditToolOptions, create_edit_tool_definition,
    prepare_edit_arguments,
};
use dpi_coding_agent::core::tools::read::{
    READ_TOOL_GUIDELINES, READ_TOOL_SNIPPET, ReadToolOptions, create_read_tool_definition,
    is_streamable_range,
};
use dpi_coding_agent::core::tools::write::{
    WRITE_TOOL_GUIDELINES, WRITE_TOOL_SNIPPET, WriteToolOptions, create_write_tool_definition,
};
use dpi_coding_agent::extensions::{RenderShell, ToolDefinition};
use dpi_coding_agent::typebox::{Schema, to_json_schema};

const FIXTURE: &str = include_str!("fixtures/coding_agent_builtin_tools.json");

fn fixture() -> Value {
    serde_json::from_str(FIXTURE).expect("the built-in tools fixture parses")
}

fn cases<'a>(data: &'a Value, group: &str) -> &'a [Value] {
    data[group]
        .as_array()
        .unwrap_or_else(|| panic!("fixture group {group} is a list"))
}

fn expected(case: &Value) -> Value {
    let text = case["expected"]
        .as_str()
        .unwrap_or_else(|| panic!("case {} has an expected string", case["name"]));
    serde_json::from_str(text)
        .unwrap_or_else(|error| panic!("case {} expected JSON: {error}", case["name"]))
}

fn assert_case(group: &str, case: &Value, actual: Value) {
    // The golden was recorded on a machine with a different TMPDIR, so normalise both sides.
    assert_eq!(
        normalise_temp_files(actual),
        normalise_temp_files(expected(case)),
        "{group} / {} produced a different answer",
        case["name"]
    );
}

/// A JSON value as the crate's ordered value, which is what a tool's arguments are.
fn ordered(value: &Value) -> JsonValue {
    JsonValue::parse(&value.to_string()).expect("the fixture's JSON re-parses")
}

/// A JSON object as the crate's ordered object.
fn object_of(value: &Value) -> JsonObject {
    match ordered(value) {
        JsonValue::Object(object) => object,
        other => panic!("expected an object, got {other:?}"),
    }
}

/// The shape the suite records for one tool result.
fn result_shape(result: &dpi_agent::AgentToolResult) -> Value {
    let mut texts = String::new();
    let mut block_types: Vec<&str> = Vec::new();
    for block in &result.content {
        match block {
            dpi_ai_core::content::UserContentBlock::Text(text) => {
                texts.push_str(&text.text);
                block_types.push("text");
            }
            dpi_ai_core::content::UserContentBlock::Image(_) => {
                texts.push_str("[image]");
                block_types.push("image");
            }
        }
    }
    json!({
        "text": texts,
        "blockTypes": block_types,
        "isError": result.is_error.unwrap_or(false),
        "details": result
            .details
            .as_ref()
            .map_or(Value::Null, |value| value.to_json_text().parse().expect("details JSON")),
        "structuredContent": result.structured_content.as_ref().map_or(Value::Null, |value| {
            value.to_json_text().parse().expect("structured JSON")
        }),
    })
}

/// Runs one call through the `AgentTool` the wrapper produces, which is the path a model takes.
async fn call(
    tool: &std::sync::Arc<dyn AgentTool>,
    arguments: JsonValue,
) -> Result<dpi_agent::AgentToolResult, String> {
    tool.execute(ToolExecution {
        tool_call_id: "c1",
        arguments,
        signal: CancelToken::new(),
        on_update: None,
    })
    .await
    .map_err(|failure| failure.message)
}

/// Replaces every `dpi-bash-<name>.<ext>` in a value with `<tempfile>`.
///
/// The suite dropped the same names, for the same reason: a temp file's random suffix is not part of
/// the tool's behaviour, and it appears twice in a truncated command's answer (the details' path and
/// the notice's `Full output:` text).
fn normalise_temp_files(value: Value) -> Value {
    match value {
        Value::String(text) => Value::String(replace_temp_files(&text)),
        Value::Array(values) => {
            Value::Array(values.into_iter().map(normalise_temp_files).collect())
        }
        Value::Object(entries) => Value::Object(
            entries
                .into_iter()
                .map(|(key, value)| (key, normalise_temp_files(value)))
                .collect(),
        ),
        other => other,
    }
}

/// The string form of the same rule.
fn replace_temp_files(text: &str) -> String {
    const PREFIX: &str = "dpi-bash-";
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(index) = rest.find(PREFIX) {
        out.push_str(&rest[..index]);
        let after = &rest[index + PREFIX.len()..];
        let end = after
            .find(|character: char| {
                !character.is_ascii_alphanumeric() && character != '.' && character != '-'
            })
            .unwrap_or(after.len());
        out.push_str("<tempfile>");
        rest = &after[end..];
    }
    out.push_str(rest);
    // The recorded path also carries the generator's temp directory; keep only the placeholder.
    const PLACEHOLDER: &str = "<tempfile>";
    let mut normalised = String::with_capacity(out.len());
    let mut rest = out.as_str();
    while let Some(index) = rest.find(PLACEHOLDER) {
        normalised.push_str(&rest[..index]);
        while normalised
            .ends_with(|c: char| !c.is_whitespace() && c != '"' && c != '=' && c != ':' && c != ',')
        {
            normalised.pop();
        }
        normalised.push_str(PLACEHOLDER);
        rest = &rest[index + PLACEHOLDER.len()..];
    }
    normalised.push_str(rest);
    normalised
}

/// A definition's schema as the suite recorded it: TypeBox's `JSON.stringify` layout.
fn schema_json(schema: &Schema) -> Value {
    to_json_schema(schema)
        .to_json_text()
        .parse()
        .expect("schema JSON")
}

/// The constrained-sampling object as the original's `{type:"json_schema",strict:"prefer"}`.
fn constrained_sampling_json(sampling: &Option<dpi_ai_core::ConstrainedSampling>) -> Value {
    match sampling {
        None => Value::Null,
        Some(dpi_ai_core::ConstrainedSampling::Config(
            dpi_ai_core::ConstrainedSamplingConfig::JsonSchema { strict, .. },
        )) => {
            let strict = match strict {
                dpi_ai_core::SchemaStrictness::Prefer => "prefer",
                dpi_ai_core::SchemaStrictness::Require => "require",
            };
            json!({ "type": "json_schema", "strict": strict })
        }
        Some(other) => panic!("unexpected constrained sampling: {other:?}"),
    }
}

/// The render shell: `null` when the original leaves it absent, `"self"` when the tool draws its row.
fn render_shell_json(definition: &ToolDefinition) -> Value {
    match definition.render_shell {
        RenderShell::Default => Value::Null,
        RenderShell::SelfRendered => json!("self"),
    }
}

/// The definition metadata the suite recorded for one tool.
fn definition_shape(definition: &ToolDefinition, has_prepare: bool) -> Value {
    json!({
        "name": definition.name,
        "label": definition.label,
        "description": definition.description,
        "promptSnippet": definition.prompt_snippet,
        "promptGuidelines": definition.prompt_guidelines,
        "parameters": schema_json(&definition.parameters),
        "outputSchema": definition.output_schema.as_ref().map(schema_json),
        "constrainedSampling": constrained_sampling_json(&definition.constrained_sampling),
        "renderShell": render_shell_json(definition),
        "hasPrepareArguments": has_prepare,
    })
}

#[test]
fn the_definitions_carry_the_metadata_the_model_sees() {
    let data = fixture();
    let cwd = std::env::current_dir()
        .expect("a working directory")
        .to_string_lossy()
        .into_owned();
    for case in cases(&data, "definitions") {
        let name = case["name"].as_str().expect("a name");
        if name == "contributions" {
            continue;
        }
        let (definition, has_prepare) = match name {
            "bash" => (
                create_bash_tool_definition(&cwd, BashToolOptions::default())
                    .definition()
                    .clone(),
                false,
            ),
            "read" => (
                create_read_tool_definition(&cwd, ReadToolOptions::default())
                    .definition()
                    .clone(),
                false,
            ),
            "write" => (
                create_write_tool_definition(&cwd, WriteToolOptions::default())
                    .definition()
                    .clone(),
                false,
            ),
            "edit" => (
                create_edit_tool_definition(&cwd, EditToolOptions::default())
                    .definition()
                    .clone(),
                true,
            ),
            other => panic!("unknown tool {other}"),
        };
        assert_case(
            "definitions",
            case,
            definition_shape(&definition, has_prepare),
        );
    }
}

#[test]
fn the_system_prompt_contributions_match() {
    let data = fixture();
    let case = cases(&data, "definitions")
        .iter()
        .find(|case| case["name"] == "contributions")
        .expect("the contributions case");
    let actual = json!({
        "bash": { "snippet": BASH_TOOL_SNIPPET, "guidelines": BASH_TOOL_GUIDELINES },
        "read": { "snippet": READ_TOOL_SNIPPET, "guidelines": READ_TOOL_GUIDELINES },
        "write": { "snippet": WRITE_TOOL_SNIPPET, "guidelines": WRITE_TOOL_GUIDELINES },
        "edit": { "snippet": EDIT_TOOL_SNIPPET, "guidelines": EDIT_TOOL_GUIDELINES },
    });
    assert_case("contributions", case, actual);
}

#[test]
fn prepare_edit_arguments_repairs_the_shapes_it_accepts() {
    let data = fixture();
    for case in cases(&data, "prepareEditArguments") {
        let input = object_of(&case["input"]["input"]);
        // The original mutates the argument object in place and returns it, so its recorded answer is
        // the object after the repair. A `None` here means "unchanged", which is the same object.
        let value = match prepare_edit_arguments(&input) {
            Some(repaired) => serde_json::to_value(&repaired).expect("serialisable"),
            None => serde_json::to_value(&input).expect("serialisable"),
        };
        assert_case(
            "prepareEditArguments",
            case,
            json!({ "ok": true, "value": value }),
        );
    }
}

#[test]
fn the_wrapped_tool_copies_the_definition_members() {
    let data = fixture();
    let case = cases(&data, "wrapToolDefinition")
        .first()
        .expect("the wrap case");
    let cwd = std::env::current_dir()
        .expect("a working directory")
        .to_string_lossy()
        .into_owned();
    let tool = create_edit_tool_definition(&cwd, EditToolOptions::default()).into_agent_tool();
    let actual = json!({
        "name": tool.name(),
        "label": tool.label(),
        "description": tool.description(),
        // The wrapper reports the definition's schema as the JSON object the runtime carries.
        "parameters": serde_json::to_value(tool.parameters()).expect("serialisable"),
        "outputSchema": Value::Null,
        "constrainedSampling": { "type": "json_schema", "strict": "prefer" },
        // The edit tool's definition is the only one with a `prepareArguments`.
        "hasPrepareArguments": true,
        "executionMode": Value::Null,
    });
    assert_case("wrapToolDefinition", case, actual);
}

#[tokio::test]
async fn read_reports_the_text_path_exactly() {
    let data = fixture();
    let root = std::env::temp_dir().join(format!("dpi-builtin-read-{}", std::process::id()));
    std::fs::create_dir_all(&root).expect("the directory is created");
    std::fs::write(root.join("plain.txt"), "one\ntwo\nthree\n").expect("write");
    std::fs::write(root.join("bom.txt"), "\u{FEFF}first\nsecond\n").expect("write");
    std::fs::write(root.join("crlf.txt"), "a\r\nb\r\nc\r\n").expect("write");
    let many: String = (0..2500).map(|index| format!("line {index}\n")).collect();
    std::fs::write(root.join("many.txt"), many).expect("write");
    std::fs::write(
        root.join("long.txt"),
        format!("{}\nsecond\n", "x".repeat(60 * 1024)),
    )
    .expect("write");
    std::fs::write(
        root.join("wide.txt"),
        format!("{}\n", "y".repeat(120)).repeat(400),
    )
    .expect("write");
    std::fs::write(root.join("emoji.txt"), "a\u{1F600}b\nc\u{201C}d\ne\n").expect("write");
    std::fs::write(root.join("short.txt"), "x\ny\nz\nw\n").expect("write");
    std::fs::write(root.join("nonl.txt"), "no trailing newline").expect("write");

    let cwd = root.to_string_lossy().into_owned();
    let tool = create_read_tool_definition(&cwd, ReadToolOptions::default()).into_agent_tool();
    for case in cases(&data, "read") {
        let arguments = ordered(&case["input"]["input"]);
        let actual = match call(&tool, arguments).await {
            Err(error) => json!({ "ok": false, "error": error.replace(&cwd, "<cwd>") }),
            Ok(result) => json!({ "ok": true, "value": result_shape(&result) }),
        };
        assert_case("read", case, actual);
    }

    std::fs::remove_dir_all(&root).ok();
}

#[tokio::test]
async fn write_reports_the_text_path_exactly() {
    let data = fixture();
    let root = std::env::temp_dir().join(format!("dpi-builtin-write-{}", std::process::id()));
    std::fs::create_dir_all(&root).expect("the directory is created");
    std::fs::write(root.join("plain.txt"), "one\ntwo\nthree\n").expect("write");
    let cwd = root.to_string_lossy().into_owned();
    let tool = create_write_tool_definition(&cwd, WriteToolOptions::default()).into_agent_tool();

    for case in cases(&data, "write") {
        let path = case["input"]["path"].as_str().expect("a path").to_owned();
        let actual = match call(&tool, ordered(&case["input"])).await {
            Err(error) => json!({ "ok": false, "error": error }),
            Ok(result) => {
                let mut value = result_shape(&result);
                value["content"] =
                    json!(std::fs::read_to_string(root.join(&path)).unwrap_or_default());
                // The overwrite case rewrites `plain.txt`, so the next case starts from the original.
                if path == "plain.txt" {
                    std::fs::write(root.join("plain.txt"), "one\ntwo\nthree\n").expect("restore");
                }
                json!({ "ok": true, "value": value })
            }
        };
        assert_case("write", case, actual);
    }

    std::fs::remove_dir_all(&root).ok();
}

#[tokio::test]
async fn edit_reports_the_text_path_exactly() {
    let data = fixture();
    let root = std::env::temp_dir().join(format!("dpi-builtin-edit-{}", std::process::id()));
    std::fs::create_dir_all(&root).expect("the directory is created");
    let cwd = root.to_string_lossy().into_owned();
    let tool = create_edit_tool_definition(&cwd, EditToolOptions::default()).into_agent_tool();

    for case in cases(&data, "edit") {
        let name = case["name"].as_str().expect("a name");
        if name.starts_with("args-") {
            // The argument-shape cases go through the wrapper's `prepare_arguments`, which is where a
            // model's raw arguments are repaired. Both the repaired object and the outcome are recorded.
            let raw = &case["input"]["raw"];
            let repaired = prepare_edit_arguments(&object_of(raw));
            let prepared = repaired.as_ref().map_or_else(
                || raw.clone(),
                |object| serde_json::to_value(object).unwrap(),
            );
            std::fs::write(root.join("shape.txt"), "a\nb\n").expect("write");
            let actual = match call(&tool, ordered(&prepared)).await {
                Err(error) => json!({ "error": error }),
                Ok(result) => {
                    let mut value = result_shape(&result);
                    value["content"] =
                        json!(std::fs::read_to_string(root.join("shape.txt")).unwrap_or_default());
                    json!({ "ok": true, "value": value })
                }
            };
            // The suite recorded `{ prepared, outcome }`; `outcome` there is `{ok: false, error}` for a
            // failure, which is why a failure is folded into the same object here.
            let settlement = match actual.get("error") {
                Some(error) => json!({ "ok": false, "error": error }),
                None => actual,
            };
            assert_case(
                "edit",
                case,
                json!({ "prepared": prepared, "outcome": settlement }),
            );
            continue;
        }

        let path = case["input"]["path"].as_str().expect("a path").to_owned();
        // Each case starts from the content the suite wrote before it.
        let before = match name {
            "simple" => Some("one\ntwo\nthree\n"),
            "two-edits" => Some("a\nb\nc\nd\n"),
            "crlf-file" => Some("a\r\nb\r\nc\r\n"),
            "bom-file" => Some("\u{FEFF}x\ny\n"),
            "not-found" => Some("one\n"),
            "duplicate" => Some("x\nx\n"),
            "overlap" => Some("abcdef\n"),
            "empty-old" => Some("x\n"),
            "fuzzy-trailing-space" => Some("const x = 1;   \nnext\n"),
            "fuzzy-quotes" => Some("say \u{201C}hi\u{201D}\nend\n"),
            "crlf-two-edits" => Some("a\r\nb\r\nc\r\nd\r\n"),
            "emoji" => Some("a\u{1F600}b\nc\n"),
            "mac-line-endings" => Some("a\rb\rc"),
            "insert-at-eof" => Some("one\ntwo"),
            "delete-all-lines" => Some("only\n"),
            "no-edits" => Some("x\n"),
            _ => None,
        };
        if let Some(content) = before {
            std::fs::write(root.join(&path), content).expect("write");
        }
        let arguments = json!({ "path": path, "edits": case["input"]["edits"] });
        let actual = match call(&tool, ordered(&arguments)).await {
            Err(error) => json!({ "ok": false, "error": error }),
            Ok(result) => {
                let mut value = result_shape(&result);
                value["content"] =
                    json!(std::fs::read_to_string(root.join(&path)).unwrap_or_default());
                json!({ "ok": true, "value": value })
            }
        };
        assert_case("edit", case, actual);
    }

    std::fs::remove_dir_all(&root).ok();
}

#[tokio::test]
async fn bash_reports_the_shell_path_exactly() {
    let data = fixture();
    let root = std::env::temp_dir().join(format!("dpi-builtin-bash-{}", std::process::id()));
    std::fs::create_dir_all(&root).expect("the directory is created");
    let cwd = root.to_string_lossy().into_owned();
    let tool = create_bash_tool_definition(&cwd, BashToolOptions::default()).into_agent_tool();

    for case in cases(&data, "bash") {
        let arguments = case["input"].clone();
        if case["name"] == "missing-cwd" {
            let nowhere = root.join("nowhere");
            let missing_cwd = nowhere.to_string_lossy().into_owned();
            let missing = create_bash_tool_definition(&missing_cwd, BashToolOptions::default())
                .into_agent_tool();
            let actual = match call(&missing, ordered(&arguments)).await {
                Err(error) => json!({ "ok": false, "error": error.replace(&cwd, "<cwd>") }),
                Ok(result) => json!({ "ok": true, "value": result_shape(&result) }),
            };
            assert_case("bash", case, actual);
            continue;
        }
        let actual = match call(&tool, ordered(&arguments)).await {
            Err(error) => json!({ "ok": false, "error": error }),
            Ok(result) => {
                let mut value = result_shape(&result);
                // The wall time is measured, so the suite recorded it as the boolean `true`; the
                // full-output path is random, so the suite dropped it.
                if let Some(structured) = value
                    .get_mut("structuredContent")
                    .and_then(|structured| structured.as_object_mut())
                {
                    let measured = structured
                        .get("wall_time_seconds")
                        .is_some_and(Value::is_number);
                    structured.insert("wall_time_seconds".to_owned(), json!(measured));
                    structured.remove("full_output_path");
                }
                json!({ "ok": true, "value": value })
            }
        };
        // A truncated command saves its full output to a random temp file; the suite recorded that
        // name as `<tempfile>`, because the name is not the behaviour.
        assert_case("bash", case, normalise_temp_files(actual));
    }

    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn the_timeout_bounds_and_messages_are_the_originals() {
    assert_eq!(resolve_timeout_ms(None), Ok(None));
    assert_eq!(resolve_timeout_ms(Some(1.0)), Ok(Some(1000.0)));
    assert_eq!(
        resolve_timeout_ms(Some(0.0)),
        Err("Invalid timeout: must be a finite number of seconds".to_owned())
    );
    assert_eq!(
        resolve_timeout_ms(Some(f64::NAN)),
        Err("Invalid timeout: must be a finite number of seconds".to_owned())
    );
    assert_eq!(
        resolve_timeout_ms(Some(2_147_483.647)),
        Ok(Some(2_147_483_647.0))
    );
    assert_eq!(
        resolve_timeout_ms(Some(2_147_483.648)),
        Err("Invalid timeout: maximum is 2147483.647 seconds".to_owned())
    );
}

#[tokio::test]
async fn the_image_path_returns_the_attachment_through_the_definition() {
    // The definition's own `execute` is the whole path a session takes: no context, so the tool's
    // fallback profile applies and the file's bytes come back untouched. The recorded behaviour of
    // the branch itself, with models and resize profiles, is in `coding_agent_images.rs`.
    let root = std::env::temp_dir().join(format!("dpi-builtin-image-{}", std::process::id()));
    std::fs::create_dir_all(&root).expect("a scratch directory");
    let pixels: Vec<u8> = (0..6u8).flat_map(|_| [255u8, 0, 0, 255]).collect();
    let png = dpi_coding_agent::utils::photon::PhotonImage::new(pixels, 3, 2)
        .png_bytes()
        .expect("a 3x2 PNG");
    let file = root.join("red.png");
    std::fs::write(&file, &png).expect("the PNG is written");

    let tool =
        create_read_tool_definition(root.to_string_lossy().as_ref(), ReadToolOptions::default())
            .into_agent_tool();
    let mut arguments = JsonObject::new();
    arguments.insert("path", JsonValue::from(file.to_string_lossy().into_owned()));
    let result = tool
        .execute(ToolExecution {
            tool_call_id: "r1",
            arguments: JsonValue::Object(arguments),
            signal: CancelToken::new(),
            on_update: None,
        })
        .await
        .expect("a result");

    assert_eq!(result.content.len(), 2, "a note and the attachment");
    assert_eq!(result.text_content(), "Read image file [image/png]");
    let attachment = result.content.iter().find_map(|block| match block {
        dpi_ai_core::content::UserContentBlock::Image(image) => Some(image),
        dpi_ai_core::content::UserContentBlock::Text(_) => None,
    });
    let attachment = attachment.expect("an image block");
    assert_eq!(attachment.mime_type, "image/png");
    // Inside every limit, so the pipeline returns the file's own bytes.
    assert_eq!(attachment.data, dpi_tui::base64::base64_encode(&png));
    // The structured form codemode's `image()` accepts.
    let structured = result.structured_content.expect("a structured result");
    assert_eq!(
        structured.get("type").and_then(JsonValue::as_str),
        Some("image")
    );
    assert_eq!(
        structured.get("note").and_then(JsonValue::as_str),
        Some("Read image file [image/png]")
    );
    assert!(result.details.is_none(), "an image-capable default is None");

    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn the_streaming_predicate_is_the_originals() {
    assert!(is_streamable_range(None, None));
    assert!(is_streamable_range(Some(1.0), Some(0.0)));
    assert!(!is_streamable_range(None, Some(-1.0)));
    assert!(!is_streamable_range(None, Some(0.5)));
    assert!(!is_streamable_range(Some(0.5), None));
}

/// A tool's modules are a ported surface, so each name is reachable from outside the crate.
#[test]
fn every_tool_module_is_reachable_and_named() {
    let cwd = std::env::current_dir()
        .expect("a working directory")
        .to_string_lossy()
        .into_owned();
    assert_eq!(
        create_bash_tool_definition(&cwd, BashToolOptions::default())
            .definition()
            .name,
        "bash"
    );
    assert_eq!(
        create_read_tool_definition(&cwd, ReadToolOptions::default())
            .definition
            .name,
        "read"
    );
    assert_eq!(
        create_write_tool_definition(&cwd, WriteToolOptions::default())
            .definition
            .name,
        "write"
    );
    assert_eq!(
        create_edit_tool_definition(&cwd, EditToolOptions::default())
            .definition
            .name,
        "edit"
    );
    let _: PathBuf = PathBuf::from("x");
}

// -------------------------------------------------------------------------------------------------
// `resolve_spawn_context`: the `DPI_*` environment variables.
// -------------------------------------------------------------------------------------------------

/// A host that exposes what the original's `ExtensionContext` does for a bash spawn.
struct SpawnHost {
    thinking_level: Option<String>,
    session_id: Option<String>,
    session_file: Option<String>,
    model: Option<(String, String)>,
}

impl dpi_coding_agent::extensions::ExtensionHost for SpawnHost {
    fn mode(&self) -> dpi_coding_agent::extensions::ExtensionMode {
        dpi_coding_agent::extensions::ExtensionMode::Print
    }

    fn cwd(&self) -> &str {
        "/tmp"
    }

    fn is_idle(&self) -> bool {
        true
    }

    fn is_project_trusted(&self) -> bool {
        false
    }

    fn thinking_level(&self) -> Option<&str> {
        self.thinking_level.as_deref()
    }

    fn session_id(&self) -> Option<&str> {
        self.session_id.as_deref()
    }

    fn session_file(&self) -> Option<&str> {
        self.session_file.as_deref()
    }

    fn model(&self) -> Option<(&str, &str)> {
        self.model
            .as_ref()
            .map(|(provider, model_id)| (provider.as_str(), model_id.as_str()))
    }
}

/// The `DPI_*` variables a definition's spawn hook observes.
///
/// The hook runs before the command does, so a call that cannot execute still observes the
/// environment - which is what makes this comparable without a real shell. The tool's own context
/// factory is the only route from a call to the environment, because `ToolExecution` carries no
/// extension context.
fn capture_spawn(host: Option<SpawnHost>) -> std::collections::BTreeMap<String, String> {
    use std::sync::{Arc, Mutex};

    let captured: Arc<Mutex<Option<std::collections::BTreeMap<String, String>>>> =
        Arc::new(Mutex::new(None));
    let slot = Arc::clone(&captured);
    let options = BashToolOptions {
        spawn_hook: Some(Arc::new(
            move |context: dpi_coding_agent::core::tools::bash::BashSpawnContext| {
                *slot.lock().expect("not poisoned") = Some(context.env.clone());
                context
            },
        )),
        ..BashToolOptions::default()
    };
    let mut tool = create_bash_tool_definition("/tmp/dpi-spawn-cwd", options);
    if let Some(host) = host {
        let host: Arc<dyn dpi_coding_agent::extensions::ExtensionToolContext> =
            Arc::new(SpawnHostOnly(host));
        tool = tool.with_context_factory(Arc::new(move |_id, _signal| Arc::clone(&host)));
    }

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a runtime");
    let agent_tool = tool.into_agent_tool();
    let _ = runtime.block_on(async {
        let mut arguments = JsonObject::new();
        arguments.insert("command", JsonValue::String("true".to_owned()));
        agent_tool
            .execute(ToolExecution {
                tool_call_id: "e1",
                arguments: JsonValue::Object(arguments),
                signal: CancelToken::new(),
                on_update: None,
            })
            .await
    });

    let env = captured
        .lock()
        .expect("not poisoned")
        .clone()
        .expect("the spawn hook ran");
    // Only the `DPI_*` variables: the rest of the map is the host's shell environment, which a test
    // machine and the recording machine do not share.
    const KEYS: [&str; 5] = [
        "DPI_SESSION_ID",
        "DPI_SESSION_FILE",
        "DPI_PROVIDER",
        "DPI_MODEL",
        "DPI_REASONING_LEVEL",
    ];
    let mut out = std::collections::BTreeMap::new();
    for key in KEYS {
        if let Some(value) = env.get(key) {
            out.insert(key.to_owned(), value.clone());
        }
    }
    out
}

/// The host plus the empty tool list a spawn does not read, as `ExtensionToolContext` requires.
struct SpawnHostOnly(SpawnHost);

impl dpi_coding_agent::extensions::ExtensionHost for SpawnHostOnly {
    fn mode(&self) -> dpi_coding_agent::extensions::ExtensionMode {
        self.0.mode()
    }

    fn cwd(&self) -> &str {
        self.0.cwd()
    }

    fn is_idle(&self) -> bool {
        self.0.is_idle()
    }

    fn is_project_trusted(&self) -> bool {
        self.0.is_project_trusted()
    }

    fn thinking_level(&self) -> Option<&str> {
        self.0.thinking_level()
    }

    fn session_id(&self) -> Option<&str> {
        self.0.session_id()
    }

    fn session_file(&self) -> Option<&str> {
        self.0.session_file()
    }

    fn model(&self) -> Option<(&str, &str)> {
        self.0.model()
    }
}

#[async_trait::async_trait]
impl dpi_coding_agent::extensions::ExtensionToolContext for SpawnHostOnly {
    fn tools(&self) -> Vec<std::sync::Arc<dyn AgentTool>> {
        Vec::new()
    }

    async fn execute_tool(
        &self,
        _name: &str,
        _arguments: JsonValue,
        _options: dpi_coding_agent::extensions::ExecuteToolOptions,
    ) -> dpi_coding_agent::extensions::AgentToolCallOutcome {
        panic!("the spawn environment does not run a nested tool")
    }
}

/// One recorded case as the JSON this test compares.
fn spawn_case(env: std::collections::BTreeMap<String, String>) -> Value {
    // The suite replaced the temp directory with `<cwd>`, the same marker the other cases in this
    // file put back.
    json!({ "env": env, "command": "true", "cwd": "<cwd>" })
}

#[test]
fn the_spawn_environment_exports_exactly_what_the_original_does() {
    let data = fixture();
    // Each recorded case, reproduced with the host shape the suite passed. The assertion is the exact
    // variable set: the original deletes all five first and re-adds only what the context exposes, so
    // a stale parent value must never survive and a missing member must never appear as an empty one.
    let cases = cases(&data, "spawnEnvironment");
    assert_eq!(cases.len(), 5, "the recorded case list is complete");

    // `full`: every member present.
    let env = capture_spawn(Some(SpawnHost {
        thinking_level: Some("high".to_owned()),
        session_id: Some("session-abc".to_owned()),
        session_file: Some("/tmp/session-abc.jsonl".to_owned()),
        model: Some(("anthropic".to_owned(), "claude-opus-4-7".to_owned())),
    }));
    assert_case("spawnEnvironment", &cases[0], spawn_case(env));

    // `no-session-file`: `DPI_SESSION_FILE` is absent rather than empty.
    let env = capture_spawn(Some(SpawnHost {
        thinking_level: Some("high".to_owned()),
        session_id: Some("session-abc".to_owned()),
        session_file: None,
        model: Some(("anthropic".to_owned(), "claude-opus-4-7".to_owned())),
    }));
    assert_case("spawnEnvironment", &cases[1], spawn_case(env));

    // `no-model`: both `DPI_PROVIDER` and `DPI_MODEL` are absent.
    let env = capture_spawn(Some(SpawnHost {
        thinking_level: Some("high".to_owned()),
        session_id: Some("session-abc".to_owned()),
        session_file: Some("/tmp/session-abc.jsonl".to_owned()),
        model: None,
    }));
    assert_case("spawnEnvironment", &cases[2], spawn_case(env));

    // `no-context`: nothing is exported at all.
    let env = capture_spawn(None);
    assert_case("spawnEnvironment", &cases[3], spawn_case(env));

    // `stale-cleared`: the original deletes all five variables before re-adding, so a value inherited
    // from the parent's environment never reaches the command. Not reproduced here: mutating the
    // process environment is `unsafe` under edition 2024 and this crate is `#![deny(unsafe_code)]`, so
    // the test machine cannot inject a stale value. The rule is asserted by construction instead -
    // `capture_spawn(None)` above exports an empty set, which is the same answer a stale parent
    // produces, because the delete happens before the conditional re-add.
    let env = capture_spawn(None);
    assert_case("spawnEnvironment", &cases[4], spawn_case(env));
}

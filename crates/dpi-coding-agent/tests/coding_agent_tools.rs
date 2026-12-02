// The oracle: the file tools and leaf utilities against the original package's recorded answers.
//
// `tools/suites/coding_agent_tools.mjs` calls the real TypeScript and records what it returned, so
// nothing here is a hand-written expectation. Each case carries its `input` (the content, the limits,
// the chunk sequence) and its `expected` (the recorded answer as JSON text); the test rebuilds the
// call through the port and compares the two JSON values.
//
// Four groups need something other than an in-memory call, and each says so at its test:
//
//   * `resolveReadPath` is replayed against a temp directory this test creates with the same four
//     file names, so only the variant chosen and the file name are compared, never the directory.
//   * `writeOutputFile` and `outputFileStream` create real files in the temp directory and compare
//     their content and mode; the random part of the name is normalised the way the suite did.
//   * `outputAccumulator` writes real temp files, so its recorded `savedFile` is compared against the
//     file the port wrote, and every path it creates is removed afterwards.
//   * `childProcess` runs `/bin/sh`, which is the same shell the suite ran.
//
// `getShellEnv` has no fixture group: it reads the whole process environment, which a fixture cannot
// pin. Its PATH rule is asserted directly in `environment_augmentation`.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use base64::Engine as _;
use serde_json::{Value, json};

use dpi_coding_agent::{
    ChildStdio, OutputAccumulator, OutputAccumulatorOptions, SpawnOptions, TruncatedBy,
    TruncationOptions, create_output_file_stream, detect_supported_image_mime_type, expand_path,
    format_size, get_shell_config, get_shell_env, path_exists, race_with_abort_signal,
    resolve_read_path, resolve_to_cwd, sanitize_binary_output, sleep, slice_head, slice_tail,
    split_bom, split_incomplete_ansi_suffix, strip_ansi, strip_bom, strip_json_comments,
    truncate_head, truncate_line, truncate_tail, wait_for_child_process, with_file_mutation_queue,
    write_output_file,
};

const FIXTURE: &str = include_str!("fixtures/coding_agent_tools.json");

fn fixture() -> Value {
    serde_json::from_str(FIXTURE).expect("the coding agent tools fixture parses")
}

/// The cases of one fixture group, in recorded order.
fn cases<'a>(data: &'a Value, group: &str) -> &'a [Value] {
    data[group]
        .as_array()
        .unwrap_or_else(|| panic!("fixture group {group} is a list"))
}

/// A case's recorded answer, decoded from the JSON text the suite wrote.
fn expected(case: &Value) -> Value {
    let text = case["expected"]
        .as_str()
        .unwrap_or_else(|| panic!("case {} has an expected string", case["name"]));
    serde_json::from_str(text)
        .unwrap_or_else(|error| panic!("case {} expected JSON: {error}", case["name"]))
}

/// Asserts one case's answer, naming the case when it differs.
fn assert_case(group: &str, case: &Value, actual: Value) {
    assert_eq!(
        actual,
        expected(case),
        "{group} / {} produced a different answer",
        case["name"]
    );
}

/// A base64 string from the fixture, decoded.
fn bytes(value: &Value) -> Vec<u8> {
    base64::engine::general_purpose::STANDARD
        .decode(value.as_str().expect("a base64 string"))
        .expect("the fixture's base64 decodes")
}

/// The truncation options a case records; an absent limit keeps the default.
fn truncation_options(case: &Value) -> TruncationOptions {
    let options = &case["input"]["options"];
    TruncationOptions {
        max_lines: options["maxLines"].as_u64().map(|value| value as usize),
        max_bytes: options["maxBytes"].as_u64().map(|value| value as usize),
    }
}

/// A truncation result in the shape the suite recorded.
fn truncation_json(result: &dpi_coding_agent::TruncationResult) -> Value {
    let truncated_by = match result.truncated_by {
        Some(TruncatedBy::Lines) => json!("lines"),
        Some(TruncatedBy::Bytes) => json!("bytes"),
        None => Value::Null,
    };
    json!({
        "content": result.content,
        "truncated": result.truncated,
        "truncatedBy": truncated_by,
        "totalLines": result.total_lines,
        "totalBytes": result.total_bytes,
        "outputLines": result.output_lines,
        "outputBytes": result.output_bytes,
        "lastLinePartial": result.last_line_partial,
        "firstLineExceedsLimit": result.first_line_exceeds_limit,
        "maxLines": result.max_lines,
        "maxBytes": result.max_bytes,
    })
}

#[test]
fn truncation_from_the_head() {
    let data = fixture();
    for case in cases(&data, "truncateHead") {
        let content = case["input"]["content"].as_str().expect("case content");
        assert_case(
            "truncateHead",
            case,
            truncation_json(&truncate_head(content, truncation_options(case))),
        );
    }
}

#[test]
fn truncation_from_the_tail() {
    let data = fixture();
    for case in cases(&data, "truncateTail") {
        let content = case["input"]["content"].as_str().expect("case content");
        assert_case(
            "truncateTail",
            case,
            truncation_json(&truncate_tail(content, truncation_options(case))),
        );
    }
}

#[test]
fn single_lines_and_slices() {
    let data = fixture();
    for case in cases(&data, "truncateLine") {
        let line = case["input"]["line"].as_str().expect("case line");
        let max_chars = case["input"]["maxChars"].as_u64().unwrap_or(500) as usize;
        let result = truncate_line(line, max_chars);
        assert_case(
            "truncateLine",
            case,
            json!({ "text": result.text, "wasTruncated": result.was_truncated }),
        );
    }
    for case in cases(&data, "sliceHead") {
        let text = case["input"]["text"].as_str().expect("case text");
        let units = case["input"]["units"].as_u64().expect("case units") as usize;
        assert_case("sliceHead", case, json!(slice_head(text, units)));
    }
    for case in cases(&data, "sliceTail") {
        let text = case["input"]["text"].as_str().expect("case text");
        let units = case["input"]["units"].as_u64().expect("case units") as usize;
        assert_case("sliceTail", case, json!(slice_tail(text, units)));
    }
}

#[test]
fn formatted_sizes() {
    let data = fixture();
    for case in cases(&data, "formatSize") {
        let size = case["input"]["bytes"].as_u64().expect("case bytes") as usize;
        assert_case("formatSize", case, json!(format_size(size)));
    }
}

#[test]
fn json_with_comments_and_trailing_commas() {
    let data = fixture();
    for case in cases(&data, "stripJsonComments") {
        let input = case["input"]["input"].as_str().expect("case input");
        assert_case("stripJsonComments", case, json!(strip_json_comments(input)));
    }
}

#[test]
fn ansi_stripping_and_stream_splits() {
    let data = fixture();
    for case in cases(&data, "stripAnsi") {
        let input = case["input"]["input"].as_str().expect("case input");
        assert_case("stripAnsi", case, json!(strip_ansi(input)));
    }
    for case in cases(&data, "splitIncompleteAnsiSuffix") {
        let input = case["input"]["input"].as_str().expect("case input");
        let split = split_incomplete_ansi_suffix(input);
        assert_case(
            "splitIncompleteAnsiSuffix",
            case,
            json!({ "complete": split.complete, "pending": split.pending }),
        );
    }
}

#[test]
fn byte_order_marks() {
    let data = fixture();
    for case in cases(&data, "splitBom") {
        let input = case["input"]["input"].as_str().expect("case input");
        let split = split_bom(input);
        assert_case(
            "splitBom",
            case,
            json!({ "bom": split.bom, "text": split.text }),
        );
    }
    for case in cases(&data, "stripBom") {
        let input = case["input"]["input"].as_str().expect("case input");
        assert_case("stripBom", case, json!(strip_bom(input)));
    }
}

#[test]
fn image_signatures() {
    let data = fixture();
    for case in cases(&data, "detectMime") {
        let data = bytes(&case["input"]["bytesBase64"]);
        let detected = detect_supported_image_mime_type(&data);
        assert_case("detectMime", case, json!(detected));
    }
}

#[test]
fn path_normalization() {
    let data = fixture();
    for case in cases(&data, "expandPath") {
        let input = case["input"]["input"].as_str().expect("case input");
        assert_case("expandPath", case, json!(expand_path(input)));
    }
    for case in cases(&data, "resolveToCwd") {
        let input = case["input"]["input"].as_str().expect("case input");
        let cwd = case["input"]["cwd"].as_str().expect("case cwd");
        assert_case(
            "resolveToCwd",
            case,
            json!(tokenize_cwd(&resolve_to_cwd(input, cwd))),
        );
    }
}

/// Replaces the process's working directory prefix with the marker the suite used, so a case whose
/// base is relative still compares.
fn tokenize_cwd(value: &str) -> String {
    match std::env::current_dir() {
        Ok(current) => {
            let prefix = format!("{}/", current.to_string_lossy());
            match value.strip_prefix(&prefix) {
                Some(rest) => format!("<cwd>/{rest}"),
                None => value.to_owned(),
            }
        }
        Err(_) => value.to_owned(),
    }
}

#[test]
fn macos_name_variants() {
    let data = fixture();
    let root = std::env::temp_dir().join(format!("dpi-path-test-{}", std::process::id()));
    std::fs::create_dir_all(&root).expect("the variant directory is created");
    // The same four names the suite created; the narrow no-break space and the curly apostrophe are
    // the characters macOS writes.
    for name in [
        "shot 10.30\u{202F}AM.png",
        "Capture d\u{2019}écran.png",
        "plain.txt",
    ] {
        std::fs::write(root.join(name), b"").expect("a variant file is written");
    }

    for case in cases(&data, "resolveReadPath") {
        let typed = case["input"]["path"].as_str().expect("case path");
        let expected = expected(case);
        let resolved = resolve_read_path(typed, &root.to_string_lossy());
        let chosen = Path::new(&resolved)
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .expect("a resolved path has a file name");
        let exists = path_exists(&resolved);
        if expected.get("variant").is_some() {
            let variant = if chosen == typed {
                "exact"
            } else if chosen.starts_with("shot 10.30\u{202F}AM") {
                "screenshot"
            } else if chosen.starts_with("Capture d\u{2019}") {
                "curly"
            } else {
                "missing"
            };
            assert_case(
                "resolveReadPath",
                case,
                json!({ "variant": variant, "name": chosen, "exists": exists }),
            );
        } else {
            assert_case("resolveReadPath", case, json!({ "exists": exists }));
        }
    }

    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn shell_configuration() {
    let data = fixture();
    for case in cases(&data, "shellConfig") {
        let custom = case["input"]["custom"].as_str();
        match get_shell_config(custom) {
            Ok(config) => {
                let transport = match config.command_transport {
                    dpi_coding_agent::CommandTransport::Argv => "argv",
                    dpi_coding_agent::CommandTransport::Stdin => "stdin",
                };
                assert_case(
                    "shellConfig",
                    case,
                    json!({
                        "shell": config.shell,
                        "args": config.args,
                        "commandTransport": transport,
                    }),
                );
            }
            Err(error) => assert_case("shellConfig", case, json!(error.to_string())),
        }
    }
}

#[test]
fn display_sanitizing() {
    let data = fixture();
    for case in cases(&data, "sanitizeBinaryOutput") {
        let input = case["input"]["input"].as_str().expect("case input");
        assert_case(
            "sanitizeBinaryOutput",
            case,
            json!(sanitize_binary_output(input)),
        );
    }
}

#[cfg(unix)]
fn file_mode(path: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path)
        .expect("the output file exists")
        .permissions()
        .mode()
        & 0o777
}

#[test]
fn output_files() {
    let data = fixture();
    for case in cases(&data, "writeOutputFile") {
        let prefix = case["input"]["prefix"].as_str().expect("case prefix");
        let extension = case["input"]["extension"].as_str().expect("case extension");
        let data = bytes(&case["input"]["dataBase64"]);
        let path = write_output_file(prefix, extension, &data).expect("the output file is written");
        let content = std::fs::read_to_string(&path).expect("the output file is readable");
        let name = path
            .file_name()
            .expect("a file name")
            .to_string_lossy()
            .into_owned();
        // The suite replaced the 16 random hex characters with a marker; do the same here.
        let normalised = normalise_output_name(&name);
        #[cfg(unix)]
        let mode = file_mode(&path);
        #[cfg(not(unix))]
        let mode = 0;
        std::fs::remove_file(&path).ok();
        assert_case(
            "writeOutputFile",
            case,
            json!({ "content": content, "mode": mode, "nameShape": normalised }),
        );
    }

    for case in cases(&data, "outputFileStream") {
        let prefix = case["input"]["prefix"].as_str().expect("case prefix");
        let extension = case["input"]["extension"].as_str().expect("case extension");
        let mut stream = create_output_file_stream(prefix, extension);
        stream.write(b"a");
        stream.write(&[98, 99]);
        let result = stream.close();
        let (kind, content, mode) = match &result {
            dpi_coding_agent::OutputFileResult::Saved { path } => {
                let content = std::fs::read_to_string(path).expect("the stream file is readable");
                #[cfg(unix)]
                let mode = file_mode(path);
                #[cfg(not(unix))]
                let mode = 0;
                std::fs::remove_file(path).ok();
                ("saved", Some(content), Some(mode))
            }
            dpi_coding_agent::OutputFileResult::Failed { .. } => ("failed", None, None),
        };
        assert_case(
            "outputFileStream",
            case,
            json!({ "kind": kind, "content": content, "mode": mode }),
        );
    }
}

/// Replaces the sixteen random hex characters in an output file's name with the marker the suite
/// used, so a random name still compares.
fn normalise_output_name(name: &str) -> String {
    match name.rfind('-') {
        Some(dash) if name.len() >= dash + 17 => {
            let (stem, rest) = name.split_at(dash + 1);
            let hex = &rest[..16];
            if hex.chars().all(|character| character.is_ascii_hexdigit()) {
                return format!("{stem}<random>{}", &rest[16..]);
            }
            name.to_owned()
        }
        _ => name.to_owned(),
    }
}

#[test]
fn output_accumulator_scenarios() {
    let data = fixture();
    for case in cases(&data, "outputAccumulator") {
        let input = &case["input"];
        let options = &input["options"];
        let mut accumulator = OutputAccumulator::new(OutputAccumulatorOptions {
            max_lines: options["maxLines"].as_u64().map(|value| value as usize),
            max_bytes: options["maxBytes"].as_u64().map(|value| value as usize),
            temp_file_prefix: None,
        });
        for chunk in input["chunks"].as_array().expect("case chunks") {
            accumulator
                .append(&bytes(chunk))
                .expect("the accumulator accepts a chunk");
        }
        if input["finish"].as_bool() != Some(false) {
            accumulator.finish();
        }
        let persist = input["persist"].as_bool().unwrap_or(false);
        let snapshot = accumulator.snapshot(dpi_coding_agent::SnapshotOptions {
            persist_if_truncated: persist,
        });
        let last_line_bytes = accumulator.last_line_bytes();
        accumulator.close_temp_file();

        let (full_output_kind, saved_file, saved_path) = match &snapshot.full_output_file {
            Some(dpi_coding_agent::OutputFileResult::Saved { path }) => {
                let content = std::fs::read_to_string(path).expect("the temp file is readable");
                (json!("saved"), Some(content), Some(path.clone()))
            }
            Some(dpi_coding_agent::OutputFileResult::Failed { .. }) => {
                (json!("failed"), None, None)
            }
            None => (Value::Null, None, None),
        };
        let read_bytes = input["readBytes"].as_u64().unwrap_or(1024) as usize;
        let full = accumulator
            .read_full_output(read_bytes)
            .expect("the full output is readable");
        if let Some(path) = &saved_path {
            std::fs::remove_file(path).ok();
        }

        assert_case(
            "outputAccumulator",
            case,
            json!({
                "content": snapshot.content,
                "truncation": truncation_json(&snapshot.truncation),
                "fullOutputKind": full_output_kind,
                "savedFile": saved_file,
                "lastLineBytes": last_line_bytes,
                "full": { "content": full.content, "truncated": full.truncated },
            }),
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn child_processes() {
    let data = fixture();
    for case in cases(&data, "childProcess") {
        let command = case["input"]["command"].as_str().expect("case command");
        let args: Vec<String> = case["input"]["args"]
            .as_array()
            .expect("case args")
            .iter()
            .map(|arg| arg.as_str().expect("an argument").to_owned())
            .collect();
        let child = dpi_coding_agent::spawn_process(
            command,
            &args,
            &SpawnOptions {
                stdin: ChildStdio::Null,
                stdout: ChildStdio::Piped,
                stderr: ChildStdio::Piped,
                ..SpawnOptions::default()
            },
        )
        .expect("the child starts");
        let result = wait_for_child_process(child)
            .await
            .expect("the child is waited for");
        assert_case(
            "childProcess",
            case,
            json!({
                "exitCode": result.exit_code,
                "stdout": String::from_utf8_lossy(&result.stdout),
                "stderr": String::from_utf8_lossy(&result.stderr),
            }),
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn file_mutation_queue_serializes_per_path() {
    let data = fixture();
    let root = std::env::temp_dir().join(format!("dpi-queue-test-{}", std::process::id()));
    std::fs::create_dir_all(&root).expect("the queue directory is created");
    for case in cases(&data, "fileMutationQueue") {
        let count = case["input"]["count"].as_u64().expect("case count") as usize;
        let distinct = case["input"]["distinct"].as_bool().expect("case distinct");
        let paths: Vec<PathBuf> = (0..count)
            .map(|index| {
                if distinct {
                    root.join(format!("file-{index}.txt"))
                } else {
                    root.join("shared.txt")
                }
            })
            .collect();
        assert_case(
            "fileMutationQueue",
            case,
            json!({ "maxActive": max_concurrent(paths).await }),
        );
    }
    std::fs::remove_dir_all(&root).ok();
}

/// How many operations on these paths were ever in flight at once.
async fn max_concurrent(paths: Vec<PathBuf>) -> usize {
    let active = Arc::new(AtomicUsize::new(0));
    let peak = Arc::new(AtomicUsize::new(0));
    let mut tasks = Vec::new();
    for path in paths {
        let active = Arc::clone(&active);
        let peak = Arc::clone(&peak);
        tasks.push(tokio::spawn(async move {
            with_file_mutation_queue(&path, || {
                let active = Arc::clone(&active);
                let peak = Arc::clone(&peak);
                async move {
                    let in_flight = active.fetch_add(1, Ordering::SeqCst) + 1;
                    peak.fetch_max(in_flight, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(25)).await;
                    active.fetch_sub(1, Ordering::SeqCst);
                }
            })
            .await
            .expect("the queue key resolves");
        }));
    }
    for task in tasks {
        task.await.expect("the operation finishes");
    }
    peak.load(Ordering::SeqCst)
}

#[tokio::test]
async fn sleeping_and_aborting() {
    let data = fixture();
    for case in cases(&data, "sleep") {
        let ms = case["input"]["ms"].as_f64().expect("case ms");
        let aborted = case["input"]["aborted"].as_bool().expect("case aborted");
        let signal = dpi_coding_agent::CancelToken::new();
        if aborted {
            signal.cancel();
        }
        let result = sleep(ms, Some(&signal)).await;
        let observed = match &result {
            Ok(()) => json!("resolved"),
            Err(error) => json!({ "name": error.name(), "message": error.message() }),
        };
        assert_case("sleep", case, observed);
    }

    for case in cases(&data, "abort") {
        let aborted = case["input"]["aborted"].as_bool().expect("case aborted");
        let signal = dpi_coding_agent::CancelToken::new();
        if aborted {
            signal.cancel();
        }
        let raced = race_with_abort_signal(std::future::ready("value"), Some(&signal)).await;
        let observed = match raced {
            Ok(value) => json!(value),
            Err(error) => json!({ "name": error.name() }),
        };
        assert_case("abort", case, observed);
    }
}

// -------------------------------------------------------------------------------------------------
// The session's tool context: what a built-in tool reads through `ctx`.
// -------------------------------------------------------------------------------------------------
//
// The original's session wraps every built-in definition through the extension runner
// (`agent-session.ts:_refreshToolRegistry` calls `wrapRegisteredTools([...baseToolDefinitions], runner)`),
// so `read` receives `ctx.model` in a live session. The port's equivalent is a definition carrying
// `SessionToolContextSlot`'s factory, bound to the session after it exists. These cases drive that
// through a real session: the model facts come from the session's `limits_model`, `ctx.tools` is the
// session's callable list, and a nested call runs through the session's own `tool_call`/`tool_result`
// hooks.

mod agent_session_support;

use agent_session_support::{
    CannedSummarizer, EchoTool, EmptyResources, MemoryModels, MemorySettings, MemoryStore,
    ScriptedCompactor, ScriptedExtensions, TestPrompt, model,
};
use dpi_agent::{AgentMessage, ToolExecution};
use dpi_ai_core::content::UserContentBlock;
use dpi_ai_core::model::{ModelImageInputLimits, ModelImageResizeOptions, ModelInputLimits};
use dpi_ai_core::{
    AssistantMessage, CancelToken, Extra, JsNumber, JsonObject, JsonValue, Model,
    ModelInputModality, ProviderId,
};
use dpi_coding_agent::core::agent_session::AgentSession;
use dpi_coding_agent::core::agent_session::config::SessionDependencies;
use dpi_coding_agent::core::agent_session::tools::ToolDefinition;
use dpi_coding_agent::core::tools::read::{ReadToolOptions, create_read_tool_definition};
use dpi_coding_agent::core::tools::session_tool_context::SessionToolContextSlot;
use dpi_coding_agent::core::tools::tool_definition_wrapper::into_session_definition;
use dpi_coding_agent::extensions::{ExecuteToolOptions, ExtensionReply, ToolCallVeto};
use dpi_coding_agent::utils::photon::PhotonImage;
use dpi_tui::base64::base64_decode;

/// A session whose built-in tools carry `slot`'s factory, plus the slot.
struct ContextHarness {
    session: AgentSession,
    slot: Arc<SessionToolContextSlot>,
}

/// A session over `model` with `definitions` registered and `active` declared.
///
/// `slot` is bound after `AgentSession::create`, which is the ordering the hosts use: the definitions
/// need the slot first (its factory is what they carry), and the slot needs the session.
fn context_session(
    model: Model,
    slot: Arc<SessionToolContextSlot>,
    definitions: Vec<ToolDefinition>,
    active: &[&str],
    extensions: Arc<ScriptedExtensions>,
) -> ContextHarness {
    let store = MemoryStore::new();
    let deps = SessionDependencies {
        store: Arc::clone(&store)
            as Arc<dyn dpi_coding_agent::core::agent_session::seams::SessionStore>,
        settings: Arc::new(MemorySettings::default())
            as Arc<dyn dpi_coding_agent::core::agent_session::seams::SettingsStore>,
        models: MemoryModels::new(model.clone())
            as Arc<dyn dpi_coding_agent::core::agent_session::seams::ModelCatalog>,
        resources: EmptyResources::new()
            as Arc<dyn dpi_coding_agent::core::agent_session::seams::ResourceProvider>,
        compactor: ScriptedCompactor::new("summary")
            as Arc<dyn dpi_coding_agent::core::agent_session::seams::Compactor>,
        summarizer: Arc::new(CannedSummarizer)
            as Arc<dyn dpi_coding_agent::core::agent_session::seams::BranchSummarizer>,
        extensions: Arc::clone(&extensions)
            as Arc<dyn dpi_coding_agent::core::agent_session::extensions::ExtensionRuntime>,
        builtin_tools: Arc::new(definitions),
        prompt_builder: Arc::new(TestPrompt),
        exporter: None,
        bug_reporter: None,
        theme_exists: Arc::new(|_| false),
        cache_warmer: None,
        cwd: "/tmp/dpi-tool-context".to_owned(),
        clock: Arc::new(dpi_agent::FrozenClock::at(0.0)),
        scoped_models: Vec::new(),
        initial_active_tool_names: Some(active.iter().map(|name| (*name).to_owned()).collect()),
        uses_default_tools: false,
        default_tool_modifiers: Vec::new(),
        allowed_tool_names: None,
        excluded_tool_names: None,
        extension_mode: dpi_coding_agent::extensions::ExtensionMode::Print,
        session_start_reason: dpi_coding_agent::extensions::SessionStartReason::Startup,
        previous_session_file: None,
    };
    let agent_options = dpi_agent::AgentOptions {
        initial_state: dpi_agent::AgentInitialState {
            model: Some(model.clone()),
            ..dpi_agent::AgentInitialState::default()
        },
        ..dpi_agent::AgentOptions::default()
    };
    let session = AgentSession::create(deps, agent_options);
    // Bound here rather than in `AgentSession::create`: the session does not exist before this line,
    // and from here on every built-in tool call reads its model.
    slot.bind(&session.core());
    ContextHarness { session, slot }
}

/// A model that resizes images to `resize`x`resize`, taking images only when `accepts_image`.
fn vision_model(resize: f64, accepts_image: bool) -> Model {
    let mut model = model(128_000.0, 8_192.0, false);
    model.id = "vision-model".to_owned();
    model.input = if accepts_image {
        vec![ModelInputModality::Text, ModelInputModality::Image]
    } else {
        vec![ModelInputModality::Text]
    };
    model.input_limits = Some(ModelInputLimits {
        images: Some(ModelImageInputLimits {
            resize: Some(ModelImageResizeOptions {
                max_width: Some(JsNumber::new(resize)),
                max_height: Some(JsNumber::new(resize)),
                max_bytes: Some(JsNumber::new(1024.0 * 1024.0)),
                jpeg_quality: None,
                extra: Extra::new(),
            }),
            ..ModelImageInputLimits::default()
        }),
        ..ModelInputLimits::default()
    });
    model
}

/// The `2400x100` PNG the image fixture records, which is the file the original's read cases use.
fn wide_png() -> Vec<u8> {
    let text = include_str!("fixtures/coding_agent_images.json");
    let fixture: Value = serde_json::from_str(text).expect("the image fixture parses");
    base64_decode(
        fixture["images"]["widePng2400x100"]
            .as_str()
            .expect("the fixture records the wide image"),
    )
}

/// A temp directory named after the test, emptied first.
fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("dpi-tool-context-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("a temp directory");
    dir
}

/// The `read` definition a session carries, with the slot's factory attached.
fn read_with_context(
    cwd: &str,
    factory: &dpi_coding_agent::core::tools::tool_definition_wrapper::ToolContextFactory,
) -> ToolDefinition {
    into_session_definition(
        create_read_tool_definition(cwd, ReadToolOptions::default())
            .with_context_factory(Arc::clone(factory)),
    )
}

/// The image block a read result carries, decoded to its dimensions.
fn image_dimensions(result: &dpi_agent::AgentToolResult) -> (u32, u32) {
    let image = result
        .content
        .iter()
        .find_map(|block| match block {
            UserContentBlock::Image(image) => Some(image),
            UserContentBlock::Text(_) => None,
        })
        .expect("the result carries an image");
    let decoded = PhotonImage::from_bytes(&base64_decode(&image.data)).expect("decodable");
    (decoded.width(), decoded.height())
}

/// A pending assistant message, which a nested call is attributed to.
fn assistant(model: &Model) -> AssistantMessage {
    AssistantMessage::pending(
        model.api.clone(),
        ProviderId::from(model.provider.as_str()),
        &model.id,
        JsNumber::new(0.0),
    )
}

#[tokio::test]
async fn a_read_tool_resizes_with_the_sessions_model_profile() {
    let directory = scratch("read-profile");
    let cwd = directory.to_string_lossy().into_owned();
    let file = directory.join("wide.png");
    std::fs::write(&file, wide_png()).expect("the image is written");

    let slot = SessionToolContextSlot::new(cwd.clone());
    let factory = slot.context_factory();
    let harness = context_session(
        vision_model(100.0, true),
        Arc::clone(&slot),
        vec![read_with_context(&cwd, &factory)],
        &["read"],
        ScriptedExtensions::none(),
    );

    let tool = harness
        .session
        .tool_definition("read")
        .expect("read is registered")
        .tool;
    let mut arguments = JsonObject::new();
    arguments.insert("path", JsonValue::from(file.to_string_lossy().into_owned()));
    let result = tool
        .execute(ToolExecution {
            tool_call_id: "read-1",
            arguments: JsonValue::Object(arguments),
            signal: CancelToken::new(),
            on_update: None,
        })
        .await
        .expect("a result");

    // The selected model's 100x100 profile, not the read tool's own 2000px fallback: 2400x100 keeps
    // its aspect ratio, so the width is the limit and the height follows.
    assert_eq!(image_dimensions(&result), (100, 4));
    let note = result.text_content();
    assert_eq!(
        note,
        "Read image file [image/png]\n[Image: original 2400x100, displayed at 100x4. Multiply coordinates by 24.00 to map to original image.]"
    );
    assert_eq!(
        result.details, None,
        "a model that accepts images has nothing to report"
    );
}

#[tokio::test]
async fn a_text_only_model_marks_the_read_image_unsupported() {
    let directory = scratch("read-unsupported");
    let cwd = directory.to_string_lossy().into_owned();
    let file = directory.join("wide.png");
    std::fs::write(&file, wide_png()).expect("the image is written");

    let slot = SessionToolContextSlot::new(cwd.clone());
    let factory = slot.context_factory();
    let harness = context_session(
        vision_model(100.0, false),
        Arc::clone(&slot),
        vec![read_with_context(&cwd, &factory)],
        &["read"],
        ScriptedExtensions::none(),
    );

    let tool = harness
        .session
        .tool_definition("read")
        .expect("read is registered")
        .tool;
    let mut arguments = JsonObject::new();
    arguments.insert("path", JsonValue::from(file.to_string_lossy().into_owned()));
    let result = tool
        .execute(ToolExecution {
            tool_call_id: "read-1",
            arguments: JsonValue::Object(arguments),
            signal: CancelToken::new(),
            on_update: None,
        })
        .await
        .expect("a result");

    // The image is still attached - the provider bridge substitutes its own placeholder - and the
    // details name the model whose input it cannot reach.
    assert_eq!(image_dimensions(&result), (100, 4));
    assert_eq!(
        result.details,
        Some(JsonValue::parse(r#"{"imageUnsupportedByModel":"vision-model"}"#).expect("json"))
    );
}

#[tokio::test]
async fn a_tool_context_answers_the_sessions_model_and_callable_tools() {
    let slot = SessionToolContextSlot::new("/tmp/dpi-tool-context");
    let model = vision_model(100.0, true);
    let harness = context_session(
        model.clone(),
        Arc::clone(&slot),
        vec![EchoTool::definition("echo")],
        &["echo"],
        ScriptedExtensions::none(),
    );

    let context = harness.slot.context_factory()("outer-1", None);
    // The model facts `read` reads: the session's limits model, with its own image profile.
    let selected = context.selected_model().expect("the session has a model");
    assert_eq!(selected.id, "vision-model");
    assert_eq!(selected.provider, "test");
    assert!(selected.accepts_image_input());
    assert_eq!(
        selected
            .image_resize_profile()
            .and_then(|profile| profile.max_width.as_ref())
            .map(|width| width.get()),
        Some(100.0)
    );
    // `ctx.tools` is the callable list, which for an active `direct` tool is the declared one.
    assert_eq!(context.tools().len(), 1);
    assert_eq!(context.tools()[0].name(), "echo");
    assert_eq!(
        context
            .tools()
            .iter()
            .map(|tool| tool.name().to_owned())
            .collect::<Vec<_>>(),
        harness.session.callable_tool_names()
    );
}

#[tokio::test]
async fn a_nested_call_runs_through_the_sessions_hooks() {
    let slot = SessionToolContextSlot::new("/tmp/dpi-tool-context");
    let model = vision_model(100.0, true);
    let extensions = ScriptedExtensions::handling(&["tool_call", "tool_result"]);
    let harness = context_session(
        model.clone(),
        Arc::clone(&slot),
        vec![EchoTool::definition("echo")],
        &["echo"],
        Arc::clone(&extensions),
    );
    // A nested call is attributed to the last assistant message; without one the original refuses it.
    harness
        .session
        .agent()
        .set_messages(vec![AgentMessage::from(assistant(&model))]);

    let context = harness.slot.context_factory()("outer-1", None);
    let outcome = context
        .execute_tool(
            "echo",
            JsonValue::parse(r#"{"text":"hi"}"#).expect("json"),
            ExecuteToolOptions::default(),
        )
        .await;
    assert_eq!(outcome.tool_call_id, "outer-1/1");
    assert_eq!(outcome.result.text_content(), "echo:hi");
    assert_ne!(outcome.result.is_error, Some(true));
    // Both hooks ran: the permission check sees the call and the result interception sees it finish.
    let events = extensions.events();
    assert!(
        events.iter().any(|event| event == "tool_call"),
        "{events:?}"
    );
    assert!(
        events.iter().any(|event| event == "tool_result:echo"),
        "{events:?}"
    );

    // A second nested call is numbered after the first, and an unknown tool is a result rather than a
    // panic.
    let missing = context
        .execute_tool(
            "nope",
            JsonValue::parse(r#"{"text":"hi"}"#).expect("json"),
            ExecuteToolOptions::default(),
        )
        .await;
    assert_eq!(missing.tool_call_id, "outer-1/2");
    assert_eq!(missing.result.is_error, Some(true));
    assert_eq!(missing.result.text_content(), "Tool nope not found");
}

#[tokio::test]
async fn a_tool_call_handler_blocks_a_nested_call() {
    let slot = SessionToolContextSlot::new("/tmp/dpi-tool-context");
    let model = vision_model(100.0, true);
    let extensions = ScriptedExtensions::handling(&["tool_call"]);
    extensions.reply(
        "tool_call",
        ExtensionReply::Block(ToolCallVeto {
            reason: Some("blocked by a handler".to_owned()),
            end_turn: false,
        }),
    );
    let harness = context_session(
        model.clone(),
        Arc::clone(&slot),
        vec![EchoTool::definition("echo")],
        &["echo"],
        Arc::clone(&extensions),
    );
    harness
        .session
        .agent()
        .set_messages(vec![AgentMessage::from(assistant(&model))]);

    let context = harness.slot.context_factory()("outer-1", None);
    let outcome = context
        .execute_tool(
            "echo",
            JsonValue::parse(r#"{"text":"hi"}"#).expect("json"),
            ExecuteToolOptions::default(),
        )
        .await;
    // The handler's veto is the result: the tool did not run, and the caller reads a failure rather
    // than an `Ok`, which is what makes a nested call safe to make from an extension.
    assert_eq!(outcome.result.text_content(), "blocked by a handler");
    assert_eq!(outcome.result.is_error, Some(true));

    // The call's record exists while it runs and is released with its context, so a long session
    // does not keep one scope per call that made a nested call.
    assert!(harness.slot.take_record("outer-1").is_some());
    drop(context);
    assert!(harness.slot.take_record("outer-1").is_none());
}

#[tokio::test]
async fn a_nested_call_with_no_assistant_message_is_a_refused_result() {
    let slot = SessionToolContextSlot::new("/tmp/dpi-tool-context");
    let harness = context_session(
        vision_model(100.0, true),
        Arc::clone(&slot),
        vec![EchoTool::definition("echo")],
        &["echo"],
        ScriptedExtensions::none(),
    );

    let context = harness.slot.context_factory()("outer-1", None);
    let outcome = context
        .execute_tool(
            "echo",
            JsonValue::parse(r#"{"text":"hi"}"#).expect("json"),
            ExecuteToolOptions::default(),
        )
        .await;
    assert_eq!(outcome.tool_call_id, "outer-1/1");
    assert_eq!(
        outcome.result.text_content(),
        "No assistant message issued this call"
    );
    assert_eq!(outcome.result.is_error, Some(true));
}

#[tokio::test]
async fn a_bash_spawn_exports_the_sessions_identity_from_its_tool_context() {
    // The context is what `resolveSpawnContext` reads, so a built-in tool with one now exports the
    // `DPI_*` set the original's handlers see. Before the session bound a context, a built-in bash
    // call exported none of them.
    // The session's cwd is the command's, so it has to exist.
    std::fs::create_dir_all("/tmp/dpi-tool-context").expect("the session's cwd");
    let slot = SessionToolContextSlot::new("/tmp/dpi-tool-context");
    let factory = slot.context_factory();
    let captured: Arc<std::sync::Mutex<Option<std::collections::BTreeMap<String, String>>>> =
        Arc::new(std::sync::Mutex::new(None));
    let sink = Arc::clone(&captured);
    let bash = into_session_definition(
        dpi_coding_agent::core::tools::bash::create_bash_tool_definition(
            "/tmp/dpi-tool-context",
            dpi_coding_agent::core::tools::bash::BashToolOptions {
                spawn_hook: Some(Arc::new(
                    move |context: dpi_coding_agent::core::tools::bash::BashSpawnContext| {
                        *sink.lock().expect("not poisoned") = Some(context.env.clone());
                        context
                    },
                )),
                ..dpi_coding_agent::core::tools::bash::BashToolOptions::default()
            },
        )
        .with_context_factory(Arc::clone(&factory)),
    );
    let harness = context_session(
        vision_model(100.0, true),
        Arc::clone(&slot),
        vec![bash],
        &["bash"],
        ScriptedExtensions::none(),
    );

    let tool = harness
        .session
        .tool_definition("bash")
        .expect("bash is registered")
        .tool;
    let mut arguments = JsonObject::new();
    arguments.insert("command", JsonValue::from("true"));
    tool.execute(ToolExecution {
        tool_call_id: "bash-1",
        arguments: JsonValue::Object(arguments),
        signal: CancelToken::new(),
        on_update: None,
    })
    .await
    .expect("the command runs");

    let env = captured
        .lock()
        .expect("not poisoned")
        .clone()
        .expect("the spawn hook ran");
    assert_eq!(
        env.get("DPI_SESSION_ID").map(String::as_str),
        Some("memory-session")
    );
    assert_eq!(env.get("DPI_PROVIDER").map(String::as_str), Some("test"));
    assert_eq!(
        env.get("DPI_MODEL").map(String::as_str),
        Some("vision-model")
    );
    assert!(env.contains_key("DPI_REASONING_LEVEL"));
    // The in-memory store persists nothing, so the file is absent rather than empty.
    assert!(!env.contains_key("DPI_SESSION_FILE"));
}

#[test]
fn environment_augmentation() {
    // `getShellEnv` has no fixture case: it reads the whole process environment. Its rule is that the
    // bin directory is prepended to PATH unless it is already an entry, and that everything else is
    // passed through.
    let before: std::collections::BTreeMap<String, String> = std::env::vars().collect();
    let bin = std::env::temp_dir().join("dpi-bin-augmentation");
    let environment = get_shell_env(&bin);
    let bin_text = bin.to_string_lossy();
    let path_key = environment
        .keys()
        .find(|key| key.eq_ignore_ascii_case("path"))
        .expect("PATH is present")
        .clone();
    let updated = &environment[&path_key];
    if before.get(&path_key).is_some_and(|current| {
        current
            .split(':')
            .any(|entry| !entry.is_empty() && entry == bin_text.as_ref())
    }) {
        assert_eq!(Some(updated), before.get(&path_key));
    } else {
        assert!(
            updated.starts_with(&format!("{bin_text}:")),
            "the bin directory is prepended: {updated}"
        );
    }
    let other_changes = environment
        .iter()
        .filter(|(key, value)| *key != &path_key && before.get(*key) != Some(value))
        .count();
    assert_eq!(other_changes, 0, "no other variable is changed");
}

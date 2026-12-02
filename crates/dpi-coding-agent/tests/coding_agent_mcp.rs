// The oracle: this crate's MCP config, trust store and session-cwd port against the original's.
//
// Every expectation in `tests/fixtures/coding_agent_mcp.json` was recorded by
// `tools/suites/coding_agent_mcp.mjs`, which imports the real TypeScript. Nothing here was written by
// hand.
//
// What makes the comparison fair rather than convenient:
//
//   * **Filesystem cases are replayed, not assumed.** A case records the tree it was given (relative
//     paths and their contents) and what the original produced for it. The test builds the same tree
//     under its own scratch directory, so `loadMcpConfig`, the three edit functions, the trust store
//     and `hasTrustRequiringProjectResources` run against real files.
//   * **Written files are compared byte for byte.** The recorded text of an edited `mcp.json` and of a
//     written `trust.json` is what catches a reordered key, a changed indent or a missing newline.
//   * **Paths are machine-independent.** The fixture holds `<root>` where a path contained the
//     scratch directory; the test substitutes its own and then substitutes back, so a difference is a
//     difference in the port, never in where the test ran.
//   * **Error messages are compared as text**, because a user reads them and the original's tests
//     assert them.
//
// The scratch directory is under `/tmp`, not `std::env::temp_dir()`: `hasTrustRequiringProjectResources`
// walks every ancestor of the working directory, and `TMPDIR` on this machine points inside the
// user's home, where `~/.agents/skills` would change every answer.

use std::path::{Path, PathBuf};

use dpi_ai_core::JsonValue;
use dpi_coding_agent::extensions::mcp::config::{
    McpConfigLoadOptions, McpConfigScope, add_mcp_server_config, load_mcp_config,
    remove_mcp_server_config, update_mcp_server_config,
};
use dpi_coding_agent::extensions::mcp::log::format_mcp_log_message;
use dpi_coding_agent::mcp_servers::{
    McpExposure, McpServerConfig, create_tool_name_matcher, get_mcp_tool_exposure,
    is_client_metadata_document_callback, is_mcp_tool_name, validate_mcp_server_config,
};
use dpi_coding_agent::radius_mcp::plan_radius_mcp_server;
use dpi_coding_agent::session_cwd::{
    SessionCwdSource, format_missing_session_cwd_error, format_missing_session_cwd_prompt,
    get_missing_session_cwd_issue, get_missing_session_cwd_options,
};
use dpi_coding_agent::trust_manager::{
    ProjectTrustDecision, ProjectTrustStore, ProjectTrustUpdate, get_project_trust_options,
    get_project_trust_parent_path, has_trust_requiring_project_resources,
};
use serde_json::{Map, Value, json};

/// The fixture, parsed as `serde_json` because the test compares text, not the crate's own types.
fn fixture() -> Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/coding_agent_mcp.json");
    let text = std::fs::read_to_string(&path)
        .expect("run tools/gen-golden.mjs coding_agent_mcp to create the fixture");
    serde_json::from_str(&text).expect("the fixture is JSON")
}

/// The scratch directory one test replays its cases in.
///
/// One per test, because Rust runs the tests in threads of one process: a shared directory would be
/// emptied by whichever test started last.
fn scratch(name: &str) -> PathBuf {
    let dir = Path::new("/tmp").join(format!(
        "dpi-coding-agent-mcp-rs-{}-{name}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch directory");
    std::fs::canonicalize(&dir).expect("a real scratch path")
}

/// Replaces every occurrence of `root` in a string with the fixture's `<root>` marker.
fn substitute(value: &Value, root: &str) -> Value {
    match value {
        Value::String(text) => Value::String(text.replace(root, "<root>")),
        Value::Array(items) => {
            Value::Array(items.iter().map(|item| substitute(item, root)).collect())
        }
        Value::Object(object) => Value::Object(
            object
                .iter()
                .map(|(key, inner)| (key.clone(), substitute(inner, root)))
                .collect(),
        ),
        other => other.clone(),
    }
}

/// Replaces every `<root>` in the fixture with this run's scratch directory.
fn restore(value: &Value, root: &str) -> Value {
    match value {
        Value::String(text) => Value::String(text.replace("<root>", root)),
        Value::Array(items) => Value::Array(items.iter().map(|item| restore(item, root)).collect()),
        Value::Object(object) => Value::Object(
            object
                .iter()
                .map(|(key, inner)| (key.clone(), restore(inner, root)))
                .collect(),
        ),
        other => other.clone(),
    }
}

/// A fixture string, restored for use as an input.
fn input_text(value: &Value, root: &str) -> String {
    restore(value, root).as_str().expect("a path").to_string()
}

/// The crate's JSON value as the text the original wrote.
fn as_json(value: &JsonValue) -> Value {
    serde_json::from_str(&value.to_json_text()).expect("a JsonValue writes valid JSON")
}

/// Fixture text as the crate's JSON value, which is what the functions take.
///
/// The text rather than the parsed value: object key order is part of some inputs (`toolExposure`'s
/// first-match rule), and `serde_json`'s maps are sorted.
fn parse_input(text: &str) -> JsonValue {
    JsonValue::parse(text).expect("fixture text is JSON")
}

/// Writes `{ relativePath: contents | null }` under `root`.
fn make_tree(root: &Path, files: &Value) {
    for (relative, text) in files.as_object().expect("a file map") {
        let path = root.join(relative);
        match text {
            Value::Null => std::fs::create_dir_all(&path).expect("directory"),
            Value::String(text) => {
                if let Some(parent) = path.parent() {
                    std::fs::create_dir_all(parent).expect("directory");
                }
                std::fs::write(&path, text).expect("file");
            }
            other => panic!("a case writes text or a directory, found {other}"),
        }
    }
}

/// Removes and recreates one case's directory.
fn clear_tree(path: &Path) {
    let _ = std::fs::remove_dir_all(path);
    std::fs::create_dir_all(path).expect("case directory");
}

/// The fixture section named `name`.
fn cases<'a>(fixture: &'a Value, name: &str) -> &'a Vec<Value> {
    fixture[name].as_array().expect("a case list")
}

#[test]
fn validated_entries_match_the_originals_verdicts() {
    let fixture = fixture();
    for case in cases(&fixture, "validation") {
        let label = case["label"].as_str().expect("a label");
        let name = case["name"].as_str().expect("a name");
        let entry_text = case["entryText"].as_str().expect("entry text");
        let actual = match validate_mcp_server_config(name, &parse_input(entry_text)) {
            Ok(config) => json!({
                "label": label,
                "name": name,
                "entryText": entry_text,
                "error": Value::Null,
                "kind": config.kind(),
                "config": as_json(&JsonValue::Object(config.as_object().clone())),
            }),
            Err(error) => json!({
                "label": label,
                "name": name,
                "entryText": entry_text,
                "error": error,
                "kind": Value::Null,
                "config": Value::Null,
            }),
        };
        assert_eq!(&actual, case, "case {label}");
    }
}

#[test]
fn per_tool_exposure_matches_the_originals_rule() {
    let fixture = fixture();
    for case in cases(&fixture, "toolExposure") {
        let config: McpServerConfig = validate_mcp_server_config(
            "s",
            &parse_input(case["entryText"].as_str().expect("entry text")),
        )
        .expect("a valid entry");
        let tool = case["tool"].as_str().expect("a tool");
        let exposure = get_mcp_tool_exposure(&config, tool);
        assert_eq!(
            exposure.as_str(),
            case["exposure"].as_str().expect("an exposure"),
            "case {tool}"
        );
    }
}

#[test]
fn the_tool_name_matcher_matches_the_originals() {
    let fixture = fixture();
    for case in cases(&fixture, "matcher") {
        let entries: Vec<String> = case["entries"]
            .as_array()
            .expect("entries")
            .iter()
            .map(|entry| entry.as_str().expect("a pattern").to_string())
            .collect();
        let matcher = create_tool_name_matcher(&entries);
        let mut results = Map::new();
        for (name, expected) in case["results"].as_object().expect("results") {
            assert_eq!(
                matcher(name),
                expected.as_bool().expect("a boolean"),
                "name {name:?} against {entries:?}"
            );
            results.insert(name.clone(), Value::Bool(matcher(name)));
        }
        assert_eq!(Value::Object(results), case["results"]);
    }
}

#[test]
fn mcp_tool_names_are_recognized_as_the_original_does() {
    let fixture = fixture();
    for case in cases(&fixture, "isMcpToolName") {
        let name = case["name"].as_str().expect("a name");
        assert_eq!(
            is_mcp_tool_name(name),
            case["isMcp"].as_bool().expect("a boolean"),
            "name {name:?}"
        );
    }
}

#[test]
fn the_metadata_document_callback_check_matches_the_original() {
    let fixture = fixture();
    for case in cases(&fixture, "cwdCallback") {
        let callback = case["callbackUrl"].as_str();
        assert_eq!(
            is_client_metadata_document_callback(callback),
            case["ok"].as_bool().expect("a boolean"),
            "callback {callback:?}"
        );
    }
}

#[test]
fn loading_both_config_files_matches_the_original() {
    let fixture = fixture();
    let root = scratch("load");
    let base = root.join("load");
    for case in cases(&fixture, "loadConfig") {
        let name = case["name"].as_str().expect("a name");
        clear_tree(&base);
        make_tree(&base, &case["files"]);
        let loaded = load_mcp_config(&McpConfigLoadOptions {
            agent_dir: base.join("agent"),
            cwd: base.join("project"),
            project_trusted: case["projectTrusted"].as_bool().expect("a flag"),
        });
        let servers: Vec<Value> = loaded
            .servers
            .iter()
            .map(|server| {
                let scope = server.scope.map(McpConfigScope::as_str);
                json!({
                    "name": server.name,
                    "kind": server.config.kind(),
                    "config": as_json(&JsonValue::Object(server.config.as_object().clone())),
                    "source": server.source,
                    "scope": scope,
                    "override": server.overridden_by,
                })
            })
            .collect();
        let actual = substitute(
            &json!({
                "name": name,
                "files": case["files"],
                "projectTrusted": case["projectTrusted"],
                "servers": servers,
                "autoEnableCodemode": loaded.auto_enable_codemode,
                "errors": loaded.errors,
                "projectConfig": loaded.project_config,
            }),
            &root.to_string_lossy(),
        );
        assert_eq!(&actual, case, "case {name}");
    }
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn config_edits_write_the_bytes_the_original_writes() {
    let fixture = fixture();
    let root = scratch("edit");
    let base = root.join("edit");
    let path = base.join("nested").join("mcp.json");
    for case in cases(&fixture, "edit") {
        let name = case["name"].as_str().expect("a name");
        clear_tree(&base);
        if let Some(text) = case["file"].as_str() {
            std::fs::create_dir_all(path.parent().expect("a parent")).expect("directory");
            std::fs::write(&path, text).expect("file");
        }
        let action = &case["action"];
        let server_name = action["name"].as_str().expect("a server name");
        let (result, error): (Option<bool>, Option<String>) =
            match action["kind"].as_str().expect("a kind") {
                "update" => {
                    let patch = &action["patch"];
                    let patch = dpi_coding_agent::extensions::mcp::config::McpServerConfigPatch {
                        enabled: patch["enabled"].as_bool(),
                        exposure: patch["exposure"]
                            .as_str()
                            .map(|value| McpExposure::parse(value).expect("a valid exposure")),
                    };
                    let as_override = action["override"].as_bool().unwrap_or(false);
                    match update_mcp_server_config(&path, server_name, &patch, as_override) {
                        Ok(()) => (Some(true), None),
                        Err(error) => (None, Some(error.to_string())),
                    }
                }
                "add" => {
                    let config = validate_mcp_server_config(
                        server_name,
                        &parse_input(action["configText"].as_str().expect("entry text")),
                    )
                    .expect("a valid entry");
                    match add_mcp_server_config(&path, server_name, &config) {
                        Ok(replaced) => (Some(replaced), None),
                        Err(error) => (None, Some(error.to_string())),
                    }
                }
                "remove" => match remove_mcp_server_config(&path, server_name) {
                    Ok(removed) => (Some(removed), None),
                    Err(error) => (None, Some(error.to_string())),
                },
                other => panic!("unknown action {other}"),
            };
        let text = std::fs::read_to_string(&path).ok();
        let actual = substitute(
            &json!({
                "name": name,
                "file": case["file"],
                "action": action,
                "result": result,
                "error": error,
                "text": text,
            }),
            &root.to_string_lossy(),
        );
        assert_eq!(&actual, case, "case {name}");
    }
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn log_lines_match_the_originals() {
    let fixture = fixture();
    for case in cases(&fixture, "log") {
        let server = case["server"].as_str().expect("a server");
        let params = parse_input(case["paramsText"].as_str().expect("params text"));
        let now_ms = case["nowMs"].as_i64().expect("an instant");
        assert_eq!(
            format_mcp_log_message(server, &params, now_ms),
            case["line"].as_str().expect("a line"),
            "case {server}"
        );
    }
}

#[test]
fn the_radius_plan_matches_the_originals() {
    let fixture = fixture();
    let root = scratch("radius");
    let base = root.join("radius");
    for case in cases(&fixture, "radius") {
        let name = case["name"].as_str().expect("a name");
        clear_tree(&base);
        make_tree(&base, &case["files"]);
        let plan = plan_radius_mcp_server(
            case["providerId"].as_str().expect("a provider"),
            &base.join("agent"),
            &base.join("project"),
        );
        let plan = plan.map(|plan| {
            json!({
                "mcpPath": plan.mcp_path.to_string_lossy(),
                "name": plan.name,
                "config": as_json(&JsonValue::Object(plan.config.as_object().clone())),
            })
        });
        let actual = substitute(
            &json!({
                "name": name,
                "files": case["files"],
                "providerId": case["providerId"],
                "plan": plan,
            }),
            &root.to_string_lossy(),
        );
        assert_eq!(&actual, case, "case {name}");
    }
    let _ = std::fs::remove_dir_all(&root);
}

/// One option as the original reports it: `savedPath` is absent, never `null`, when nothing is saved.
fn option_json(option: &dpi_coding_agent::trust_manager::ProjectTrustOption) -> Value {
    let mut object = Map::new();
    object.insert("label".into(), json!(option.label));
    object.insert("trusted".into(), json!(option.trusted));
    object.insert(
        "updates".into(),
        Value::Array(
            option
                .updates
                .iter()
                .map(|update| {
                    json!({
                        "path": update.path,
                        "decision": decision_json(update.decision),
                    })
                })
                .collect(),
        ),
    );
    if let Some(saved) = &option.saved_path {
        object.insert("savedPath".into(), json!(saved));
    }
    Value::Object(object)
}

/// A decision as the store holds it: `true`, `false` or `null`.
fn decision_json(decision: ProjectTrustDecision) -> Value {
    match decision.as_option() {
        Some(flag) => Value::Bool(flag),
        None => Value::Null,
    }
}

#[test]
fn trust_options_and_parent_paths_match_the_originals() {
    let fixture = fixture();
    let root = scratch("trust-options");
    for case in cases(&fixture, "trustOptions") {
        let cwd = input_text(&case["cwd"], &root.to_string_lossy());
        let include_session_only = case["includeSessionOnly"].as_bool().expect("a flag");
        let options: Vec<Value> = get_project_trust_options(&cwd, include_session_only)
            .iter()
            .map(option_json)
            .collect();
        let actual = substitute(
            &json!({
                "cwd": cwd,
                "includeSessionOnly": include_session_only,
                "options": options,
            }),
            &root.to_string_lossy(),
        );
        assert_eq!(&actual, case, "cwd {cwd}");
    }
    for case in cases(&fixture, "trustParent") {
        let cwd = input_text(&case["cwd"], &root.to_string_lossy());
        let parent = get_project_trust_parent_path(&cwd);
        let actual = substitute(
            &json!({"cwd": cwd, "parent": parent}),
            &root.to_string_lossy(),
        );
        assert_eq!(&actual, case, "cwd {cwd}");
    }
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn the_trust_store_reads_like_the_originals() {
    let fixture = fixture();
    let root = scratch("trust-lookup");
    let root_text = root.to_string_lossy().into_owned();
    let lookup = &fixture["trustLookup"];
    let agent_dir = root.join("tools").join("agent");
    std::fs::create_dir_all(&agent_dir).expect("agent directory");
    let text = input_text(&lookup["text"], &root_text);
    std::fs::write(agent_dir.join("trust.json"), text).expect("trust file");
    // The directories the queries name have to exist: the store canonicalizes a path that exists.
    for case in lookup["queries"].as_array().expect("queries") {
        let cwd = input_text(&case["cwd"], &root_text);
        std::fs::create_dir_all(&cwd).expect("query directory");
    }
    let store = ProjectTrustStore::new(&agent_dir);
    for case in lookup["queries"].as_array().expect("queries") {
        let cwd = input_text(&case["cwd"], &root_text);
        let entry = store.get_entry(Path::new(&cwd)).expect("a readable store");
        let actual = substitute(
            &json!({
                "cwd": cwd,
                "decision": decision_json(store.get(Path::new(&cwd)).expect("a readable store")),
                "path": entry.as_ref().map(|entry| entry.path.clone()),
                "entryDecision": entry.as_ref().map(|entry| Value::Bool(entry.decision)),
            }),
            &root_text,
        );
        assert_eq!(&actual, case, "cwd {cwd}");
    }
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn the_trust_store_writes_like_the_originals() {
    let fixture = fixture();
    let root = scratch("trust-write");
    let root_text = root.to_string_lossy().into_owned();
    let case = &fixture["trustWrite"];
    let agent_dir = root.join("tools").join("write").join("agent");
    std::fs::create_dir_all(&agent_dir).expect("agent directory");
    let store = ProjectTrustStore::new(&agent_dir);
    let updates: Vec<ProjectTrustUpdate> = case["updates"]
        .as_array()
        .expect("updates")
        .iter()
        .map(|update| ProjectTrustUpdate {
            path: input_text(&update["path"], &root_text),
            decision: match &update["decision"] {
                Value::Bool(true) => ProjectTrustDecision::Trusted,
                Value::Bool(false) => ProjectTrustDecision::Untrusted,
                _ => ProjectTrustDecision::Unset,
            },
        })
        .collect();
    store.set_many(&updates).expect("set many");
    let keep = input_text(&case["updates"][3]["path"], &root_text);
    store
        .set(Path::new(&keep), ProjectTrustDecision::Unset)
        .expect("clear one");
    let text = std::fs::read_to_string(agent_dir.join("trust.json")).expect("written");
    let after: Vec<Value> = case["updates"]
        .as_array()
        .expect("updates")
        .iter()
        .map(|update| {
            let path = input_text(&update["path"], &root_text);
            decision_json(store.get(Path::new(&path)).expect("a readable store"))
        })
        .collect();
    let actual = substitute(
        &json!({
            "updates": case["updates"],
            "text": text,
            "after": after,
        }),
        &root_text,
    );
    assert_eq!(&actual, case);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn gated_project_resources_match_the_originals() {
    let fixture = fixture();
    let root = scratch("trust-resources");
    let root_text = root.to_string_lossy().into_owned();
    let case = &fixture["trustResources"];
    let resources = root.join("tools").join("resources");
    clear_tree(&resources);
    make_tree(&resources, &case["files"]);
    let home = input_text(&case["home"], &root_text);
    for query in case["queries"].as_array().expect("queries") {
        let cwd = input_text(&query["cwd"], &root_text);
        assert_eq!(
            has_trust_requiring_project_resources(Path::new(&cwd), Path::new(&home)),
            query["gated"].as_bool().expect("a boolean"),
            "cwd {cwd}"
        );
    }
    let _ = std::fs::remove_dir_all(&root);
}

/// A session that answers the two questions the issue depends on.
struct Session {
    cwd: String,
    file: Option<String>,
}

impl SessionCwdSource for Session {
    fn cwd(&self) -> &str {
        &self.cwd
    }

    fn session_file(&self) -> Option<&str> {
        self.file.as_deref()
    }
}

#[test]
fn session_cwd_issues_match_the_originals() {
    let fixture = fixture();
    let root = scratch("session-cwd");
    let root_text = root.to_string_lossy().into_owned();
    let cwd_root = root.join("cwd");
    clear_tree(&cwd_root);
    std::fs::create_dir_all(cwd_root.join("present")).expect("present directory");
    for case in cases(&fixture, "sessionCwd") {
        let cwd = input_text(&case["cwd"], &root_text);
        let file = case["file"]
            .as_str()
            .map(|path| input_text(&Value::from(path), &root_text));
        let fallback = input_text(&Value::from("<root>/cwd/fallback"), &root_text);
        let session = Session { cwd, file };
        let issue = get_missing_session_cwd_issue(&session, &fallback);
        let (issue_json, error, prompt, options) = match &issue {
            Some(issue) => {
                let options: Vec<Value> = get_missing_session_cwd_options(issue)
                    .iter()
                    .map(|option| {
                        let mut object = Map::new();
                        object.insert("label".into(), json!(option.label));
                        if let Some(choice) = option.choice {
                            let value = match choice {
                                dpi_coding_agent::session_cwd::MissingSessionCwdChoice::Continue => {
                                    "continue"
                                }
                                dpi_coding_agent::session_cwd::MissingSessionCwdChoice::Fork => {
                                    "fork"
                                }
                            };
                            object.insert("value".into(), json!(value));
                        }
                        Value::Object(object)
                    })
                    .collect();
                (
                    json!({
                        "sessionFile": issue.session_file,
                        "sessionCwd": issue.session_cwd,
                        "fallbackCwd": issue.fallback_cwd,
                    }),
                    Some(format_missing_session_cwd_error(issue)),
                    Some(format_missing_session_cwd_prompt(issue)),
                    Some(Value::Array(options)),
                )
            }
            None => (Value::Null, None, None, None),
        };
        let actual = substitute(
            &json!({
                "cwd": session.cwd,
                "file": session.file,
                "issue": issue_json,
                "error": error,
                "prompt": prompt,
                "options": options,
            }),
            &root_text,
        );
        assert_eq!(&actual, case, "cwd {}", session.cwd);
    }
    let _ = std::fs::remove_dir_all(&root);
}

// The oracle: every observable result of this crate compared against the original TypeScript
// package's, recorded by `tools/suites/codemode.mjs`.
//
// Nothing here has a hand-written expectation. The fixture holds what `@earendil-works/pi-codemode`
// produced when the suite ran: the return value, output items, call records, store writes and the
// error (kind, name, message, stack) of each scripted script; the declarations rendered from schemas;
// and the source parser's output and messages. Durations are the one field dropped, because they vary
// per run, and `recordCalls` keeps only whether a duration was non-negative.
//
// Two cases record the error *kind* only (`{"ok": false, "errorKind": "timeout"}`): a script that
// spins without awaiting. The original reaches those through `InlineCodemodeSandbox`'s interrupt
// budget, whose message names the budget; this port stops them with the wall-clock deadline, whose
// message names the deadline. Both end as `timeout`, which is what the fixture records for them.

use std::collections::BTreeMap;
use std::time::Duration;

use dpi_codemode::{
    CallStatus, Canceller, Declaration, DeclarationSet, ErrorKind, ExecuteOptions, ExecutionResult,
    OutputItem, Sandbox, ToolError, render_declarations, render_tool_output_type,
    render_tool_sample, render_tool_signature, schema_to_type, to_identifier,
};
use serde_json::{Value, json};

const FIXTURE: &str = include_str!("fixtures/codemode.json");

fn fixture() -> Value {
    serde_json::from_str(FIXTURE).expect("the codemode fixture parses")
}

/// The prelude is a port artifact, not a rewrite: the fixture records the original's SHA-256 of it,
/// and this asserts the port ships exactly those bytes. If this fails, the prelude was edited - which
/// would invalidate every other comparison below, because the prelude is what produces the text.
#[test]
fn the_prelude_is_the_original_bytes() {
    let fixture = fixture();
    let expected = fixture["engine"]["preludeSha256"].as_str().expect("hash");
    let prelude = include_str!("../src/prelude.js");
    assert_eq!(
        prelude.len() as u64,
        fixture["engine"]["preludeLength"].as_u64().expect("length"),
        "the ported prelude must be the original text, byte for byte"
    );
    assert_eq!(sha256(prelude.as_bytes()), expected);
    assert_eq!(
        fixture["engine"]["maxOutputChars"].as_u64(),
        Some(dpi_codemode::MAX_OUTPUT_CHARS as u64)
    );
    assert_eq!(
        fixture["engine"]["maxOutputItems"].as_u64(),
        Some(dpi_codemode::MAX_OUTPUT_ITEMS as u64)
    );
}

/// A tiny SHA-256, so the test does not add a dependency for one comparison.
fn sha256(bytes: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut state: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let mut message = bytes.to_vec();
    message.push(0x80);
    while message.len() % 64 != 56 {
        message.push(0);
    }
    message.extend_from_slice(&((bytes.len() as u64) * 8).to_be_bytes());
    for chunk in message.chunks(64) {
        let mut words = [0u32; 64];
        for (index, word) in chunk.chunks(4).enumerate() {
            words[index] = u32::from_be_bytes([word[0], word[1], word[2], word[3]]);
        }
        for index in 16..64 {
            let s0 = words[index - 15].rotate_right(7)
                ^ words[index - 15].rotate_right(18)
                ^ (words[index - 15] >> 3);
            let s1 = words[index - 2].rotate_right(17)
                ^ words[index - 2].rotate_right(19)
                ^ (words[index - 2] >> 10);
            words[index] = words[index - 16]
                .wrapping_add(s0)
                .wrapping_add(words[index - 7])
                .wrapping_add(s1);
        }
        let mut working = state;
        for index in 0..64 {
            let s1 = working[4].rotate_right(6)
                ^ working[4].rotate_right(11)
                ^ working[4].rotate_right(25);
            let choice = (working[4] & working[5]) ^ (!working[4] & working[6]);
            let temp1 = working[7]
                .wrapping_add(s1)
                .wrapping_add(choice)
                .wrapping_add(K[index])
                .wrapping_add(words[index]);
            let s0 = working[0].rotate_right(2)
                ^ working[0].rotate_right(13)
                ^ working[0].rotate_right(22);
            let majority =
                (working[0] & working[1]) ^ (working[0] & working[2]) ^ (working[1] & working[2]);
            let temp2 = s0.wrapping_add(majority);
            working[7] = working[6];
            working[6] = working[5];
            working[5] = working[4];
            working[4] = working[3].wrapping_add(temp1);
            working[3] = working[2];
            working[2] = working[1];
            working[1] = working[0];
            working[0] = temp1.wrapping_add(temp2);
        }
        for index in 0..8 {
            state[index] = state[index].wrapping_add(working[index]);
        }
    }
    state.iter().map(|word| format!("{word:08x}")).collect()
}

// -----------------------------------------------------------------------------
// The tools the fixture's scripts call, ported from the suite's `TOOLS` and `GLOBALS`.

/// The tool table the recorded scripts were run against.
fn tools() -> Vec<dpi_codemode::FnTool> {
    vec![
        dpi_codemode::tool("echo", |args, _| async move { Ok(args) })
            .description("Return the argument"),
        dpi_codemode::tool("add", |args, _| async move {
            let args = args.unwrap_or(Value::Null);
            let a = args["a"].as_f64().unwrap_or(0.0);
            let b = args["b"].as_f64().unwrap_or(0.0);
            Ok(Some(json!(a + b)))
        })
        .description("Add two numbers")
        .input_schema(json!({
            "type": "object",
            "properties": { "a": { "type": "number" }, "b": { "type": "number" } },
            "required": ["a", "b"]
        }))
        .output_schema(json!({ "type": "number" })),
        dpi_codemode::tool("boom", |_, _| async { Err(ToolError::new("tool failed")) })
            .description("Always throws"),
        dpi_codemode::tool("later", |_, _| async {
            // Slow enough that a script which does not await it still has the call running when it
            // returns, which is what makes the `cancelled` record deterministic.
            tokio::time::sleep(Duration::from_millis(30)).await;
            Ok(Some(json!("later")))
        })
        .description("Resolves after a tick"),
        dpi_codemode::tool("my-tool", |_, _| async { Ok(Some(json!("dashed"))) })
            .description("Dashed"),
        dpi_codemode::tool("my_tool", |_, _| async { Ok(Some(json!("underscored"))) })
            .description("Underscored"),
        dpi_codemode::tool("noargs", |_, _| async { Ok(Some(json!("noargs"))) }),
        dpi_codemode::tool("hang", |_, _| async {
            std::future::pending::<()>().await;
            Ok(None)
        })
        .description("Never resolves"),
    ]
}

fn globals() -> Vec<dpi_codemode::FnTool> {
    vec![
        dpi_codemode::tool("models.list", |_, _| async { Ok(Some(json!(["a", "b"]))) })
            .description("List models"),
        dpi_codemode::tool("models.get", |args, _| async move {
            Ok(Some(json!({ "id": args })))
        })
        .description("Get a model"),
        dpi_codemode::tool("collect", |args, _| async move {
            let joined = match args {
                Some(Value::Array(items)) => items
                    .iter()
                    .map(|item| match item {
                        Value::String(text) => text.clone(),
                        other => other.to_string(),
                    })
                    .collect::<Vec<String>>()
                    .join("|"),
                _ => String::new(),
            };
            Ok(Some(json!(joined)))
        })
        .description("Join every argument")
        .spread(),
    ]
}

/// A sandbox with the fixture's tools and globals, and the optional heap limit.
fn sandbox(memory_limit: Option<u64>) -> Sandbox {
    let mut sandbox = Sandbox::new();
    for tool in tools() {
        sandbox.register_tool(tool).expect("unique tool");
    }
    for global in globals() {
        sandbox.register_global(global).expect("valid global");
    }
    if let Some(limit) = memory_limit {
        sandbox = sandbox.with_memory_limit(limit as usize);
    }
    sandbox
}

/// The `"<undefined>"` marker the fixture uses for a value JSON cannot hold.
fn undefined(value: Option<&Value>) -> Value {
    match value {
        None => json!("<undefined>"),
        Some(value) => value.clone(),
    }
}

fn calls(result: &ExecutionResult) -> Value {
    Value::Array(
        result
            .calls()
            .iter()
            .map(|call| {
                json!({
                    "name": call.name,
                    "status": match call.status {
                        CallStatus::Ok => "ok",
                        CallStatus::Error => "error",
                        CallStatus::Cancelled => "cancelled",
                    },
                    "hasDuration": call.duration_ms >= 0.0,
                })
            })
            .collect(),
    )
}

fn output(result: &ExecutionResult) -> Value {
    Value::Array(
        result
            .output()
            .iter()
            .map(|item| match item {
                OutputItem::Text { text, console } => {
                    if *console {
                        json!({ "type": "text", "text": text, "console": true })
                    } else {
                        json!({ "type": "text", "text": text })
                    }
                }
                OutputItem::Image { data, mime_type } => {
                    json!({ "type": "image", "data": data, "mimeType": mime_type })
                }
            })
            .collect(),
    )
}

/// Asserts one recorded result against a real execution.
fn compare(name: &str, actual: &ExecutionResult, expected: &Value) {
    if let Some(kind) = expected.get("errorKind") {
        let error = actual
            .error()
            .unwrap_or_else(|| panic!("{name}: expected a failure"));
        assert_eq!(
            kind.as_str(),
            Some(match error.kind {
                ErrorKind::Script => "script",
                ErrorKind::Timeout => "timeout",
                ErrorKind::Aborted => "aborted",
                ErrorKind::Sandbox => "sandbox",
            }),
            "{name}: kind"
        );
        return;
    }
    assert_eq!(
        expected["ok"].as_bool(),
        Some(actual.is_ok()),
        "{name}: ok ({actual:?})"
    );
    assert_eq!(expected["output"], output(actual), "{name}: output");
    assert_eq!(expected["calls"], calls(actual), "{name}: calls");
    if actual.is_ok() {
        assert_eq!(
            expected["value"],
            undefined(actual.value()),
            "{name}: value"
        );
        let writes = actual.store_writes().expect("writes");
        assert_eq!(
            expected["storeWrites"]["set"],
            Value::Object(
                writes
                    .set
                    .iter()
                    .map(|(key, value)| (key.clone(), value.clone()))
                    .collect()
            ),
            "{name}: store writes set"
        );
        assert_eq!(
            expected["storeWrites"]["delete"],
            serde_json::to_value(&writes.delete).expect("delete list"),
            "{name}: store writes delete"
        );
    } else {
        let error = actual.error().expect("error");
        let expected_error = &expected["error"];
        assert_eq!(
            expected_error["kind"].as_str(),
            Some(match error.kind {
                ErrorKind::Script => "script",
                ErrorKind::Timeout => "timeout",
                ErrorKind::Aborted => "aborted",
                ErrorKind::Sandbox => "sandbox",
            }),
            "{name}: kind"
        );
        assert_eq!(expected_error["message"], error.message, "{name}: message");
        if let Some(expected_name) = expected_error.get("name") {
            assert_eq!(
                expected_name,
                &serde_json::to_value(&error.name).expect("name"),
                "{name}: name"
            );
        } else {
            assert_eq!(None, error.name, "{name}: expected no name field");
        }
        if let Some(expected_stack) = expected_error.get("stack") {
            assert_eq!(
                expected_stack,
                &serde_json::to_value(&error.stack).expect("stack"),
                "{name}: stack"
            );
        }
    }
}

/// Every scripted script, run and compared.
#[tokio::test(flavor = "multi_thread")]
async fn scripts_match_the_original() {
    let fixture = fixture();
    let scripts = fixture["scripts"].as_array().expect("scripts");
    assert!(scripts.len() >= 70, "the suite records every script");
    for case in scripts {
        let name = case["name"].as_str().expect("name");
        let code = case["code"].as_str().unwrap_or_default();
        let record = &case["record"];
        let mut options = ExecuteOptions {
            timeout_ms: Some(case["timeoutMs"].as_u64().unwrap_or(10_000)),
            ..ExecuteOptions::default()
        };
        if let Some(store) = case.get("store") {
            options.store = object(store);
        }
        // A script that waits for an abort gets one from this side, the way a caller would: the
        // already-aborted case before it starts, the mid-call case while the tool is still running.
        let canceller = match case["name"].as_str() {
            Some("abort-before-start") => {
                let canceller = Canceller::new();
                canceller.cancel("user cancelled");
                options.signal = Some(canceller.token());
                None
            }
            Some("abort-mid-call") => {
                let canceller = Canceller::new();
                options.signal = Some(canceller.token());
                Some(canceller)
            }
            _ => None,
        };
        let memory_limit = case["memoryLimitBytes"].as_u64();
        let sandbox = sandbox(memory_limit);
        let execution = sandbox.execute(code.to_string(), options);
        let result = match canceller {
            None => execution.await.expect("a script run"),
            Some(canceller) => {
                // Let the call reach the tool, then abort from outside the execution.
                let abort = async {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    // The suite aborts without a reason, which makes `signal.reason` the DOMException
                    // whose message is this string; the port carries that message as the reason.
                    canceller.cancel("This operation was aborted");
                };
                let (result, ()) = tokio::join!(execution, abort);
                result.expect("a script run")
            }
        };
        compare(name, &result, record);
    }
}

/// Limit cases: the error and the shape of the truncated output.
#[tokio::test(flavor = "multi_thread")]
async fn output_limits_match_the_original() {
    let fixture = fixture();
    let limits = fixture["limits"].as_array().expect("limits");
    assert!(limits.len() >= 4, "every limit case is recorded");
    for case in limits {
        let name = case["name"].as_str().expect("name");
        let code = case["code"].as_str().expect("code");
        let record = &case["record"];
        let result = sandbox(None)
            .execute(
                code.to_string(),
                ExecuteOptions {
                    timeout_ms: Some(120_000),
                    ..ExecuteOptions::default()
                },
            )
            .await
            .expect("a script run");
        assert_eq!(Some(false), record["ok"].as_bool(), "{name}: ok");
        let error = result.error().expect("error");
        assert_eq!("script", error_kind(error.kind), "{name}: kind");
        assert_eq!(record["error"]["name"], json!(error.name), "{name}: name");
        assert_eq!(
            record["error"]["message"],
            json!(error.message),
            "{name}: message"
        );
        assert_eq!(
            record["outputItems"].as_u64(),
            Some(result.output().len() as u64),
            "{name}: output items"
        );
        let chars: usize = result.output().iter().map(OutputItem::char_len).sum();
        assert_eq!(
            record["outputChars"].as_u64(),
            Some(chars as u64),
            "{name}: output chars"
        );
    }
}

fn error_kind(kind: ErrorKind) -> &'static str {
    match kind {
        ErrorKind::Script => "script",
        ErrorKind::Timeout => "timeout",
        ErrorKind::Aborted => "aborted",
        ErrorKind::Sandbox => "sandbox",
    }
}

/// The prelude's limits are the ones the Rust constants promise.
#[test]
fn the_limit_constants_agree_with_the_prelude() {
    let prelude = include_str!("../src/prelude.js");
    assert!(prelude.contains(&format!("> {}", dpi_codemode::MAX_OUTPUT_CHARS)));
    assert!(prelude.contains(&format!("> {}", dpi_codemode::MAX_OUTPUT_ITEMS)));
    assert!(prelude.contains(&format!("> {}", dpi_codemode::MAX_STORE_VALUE_CHARS)));
    assert!(prelude.contains(&format!("> {}", dpi_codemode::MAX_STORE_TOTAL_CHARS)));
}

/// `schemaToType`, one recorded schema per case.
#[test]
fn schema_types_match_the_original() {
    let fixture = fixture();
    let schemas = fixture["schemas"].as_array().expect("schemas");
    assert!(schemas.len() >= 28, "every schema is recorded");
    for case in schemas {
        let name = case["name"].as_str().expect("name");
        let schema = &case["schema"];
        assert_eq!(
            case["type"],
            json!(schema_to_type(schema, None)),
            "{name}: {schema}"
        );
    }
}

/// `renderDeclarations`, `renderToolSignature`, `renderToolOutputType` and `renderToolSample`.
#[test]
fn declarations_match_the_original() {
    let fixture = fixture();
    for case in fixture["declarations"].as_array().expect("declarations") {
        let name = case["name"].as_str().expect("name");
        let rendered = case["rendered"].as_str().expect("rendered");
        // Rebuild the same declaration set the suite built, from the same inputs.
        let set = match name {
            "globals" => DeclarationSet {
                tools: Vec::new(),
                globals: vec![
                    declaration("models.list", Some("List models"), None, None, None),
                    declaration(
                        "models.get",
                        Some("Get a model"),
                        Some(json!({ "type": "string" })),
                        None,
                        None,
                    ),
                    declaration(
                        "collect",
                        Some("Join"),
                        Some(json!({ "type": "array", "items": { "type": "string" } })),
                        None,
                        None,
                    ),
                    declaration("plainGlobal", Some("No schemas"), None, None, None),
                    declaration("signed", None, None, None, Some("(): string")),
                ],
            },
            "plain" => DeclarationSet {
                tools: vec![declaration("echo", Some("Echo"), None, None, None)],
                globals: Vec::new(),
            },
            "with-schemas" => DeclarationSet {
                tools: vec![declaration(
                    "add",
                    Some("Add two numbers"),
                    Some(json!({
                        "type": "object",
                        "properties": { "a": { "type": "number" }, "b": { "type": "number" } },
                        "required": ["a", "b"]
                    })),
                    Some(json!({ "type": "number" })),
                    None,
                )],
                globals: Vec::new(),
            },
            "name-needs-identifier" => DeclarationSet {
                tools: vec![declaration("my.tool name", Some("Odd"), None, None, None)],
                globals: Vec::new(),
            },
            "description-with-terminator" => DeclarationSet {
                tools: vec![declaration("x", Some("a */ b"), None, None, None)],
                globals: Vec::new(),
            },
            other => panic!("unknown declaration case {other}"),
        };
        assert_eq!(rendered, render_declarations(&set), "{name}");
    }

    assert_eq!(
        fixture["signature"].as_str(),
        Some(
            render_tool_signature(
                &Declaration {
                    name: "add".to_string(),
                    description: None,
                    input_schema: Some(json!({ "type": "object", "properties": { "a": { "type": "number" } }, "required": ["a"] })),
                    output_schema: Some(json!({ "type": "array", "items": { "type": "string" } })),
                    signature: None,
                },
                None,
            )
            .as_str()
        )
    );
    let output_types = fixture["outputTypes"].as_array().expect("output types");
    assert_eq!(
        output_types[0]["type"].as_str(),
        Some(render_tool_output_type(None).as_str())
    );
    assert_eq!(
        output_types[1]["type"].as_str(),
        Some(render_tool_output_type(Some(&json!({ "type": "string" }))).as_str())
    );
    assert_eq!(
        fixture["sample"].as_str(),
        Some(
            render_tool_sample(
                &Declaration {
                    name: "echo".to_string(),
                    description: Some("  Echo the argument  ".to_string()),
                    input_schema: Some(json!({ "type": "string" })),
                    output_schema: None,
                    signature: None,
                },
                None,
            )
            .as_str()
        )
    );
}

fn declaration(
    name: &str,
    description: Option<&str>,
    input_schema: Option<Value>,
    output_schema: Option<Value>,
    signature: Option<&str>,
) -> Declaration {
    Declaration {
        name: name.to_string(),
        description: description.map(str::to_string),
        input_schema,
        output_schema,
        signature: signature.map(str::to_string),
    }
}

/// `toCodemodeIdentifier`.
#[test]
fn identifiers_match_the_original() {
    let fixture = fixture();
    for case in fixture["identifiers"].as_array().expect("identifiers") {
        let input = case["input"].as_str().expect("input");
        assert_eq!(case["output"], json!(to_identifier(input)), "{input:?}");
    }
}

/// `parseCodemodeSource`: the code, the options, and every rejection message.
#[test]
fn source_parsing_matches_the_original() {
    let fixture = fixture();
    let sources = fixture["sources"].as_array().expect("sources");
    assert!(sources.len() >= 25, "every source case is recorded");
    for case in sources {
        let name = case["name"].as_str().expect("name");
        let input = case["input"].as_str().expect("input");
        match dpi_codemode::parse_source(input) {
            Ok(parsed) => {
                let expected = case["code"]
                    .as_str()
                    .unwrap_or_else(|| panic!("{name}: the original rejected this input"));
                assert_eq!(expected, parsed.code, "{name}: code");
                let options = &case["options"];
                assert_eq!(
                    options.get("timeoutMs").and_then(Value::as_u64),
                    parsed.options.timeout_ms,
                    "{name}: timeout_ms"
                );
                assert_eq!(
                    options.get("maxOutputTokens").and_then(Value::as_u64),
                    parsed.options.max_output_tokens,
                    "{name}: max_output_tokens"
                );
            }
            Err(error) => {
                if let Some(prefix) = case.get("name_message_prefix").and_then(Value::as_str) {
                    // The JSON parser's own complaint differs (V8's text vs `serde_json`'s); the
                    // prefix, which is what tells a model what to fix, is identical, and a detail
                    // must still be there.
                    assert!(
                        error.message().starts_with(prefix),
                        "{name}: expected the message to start with {prefix:?}, got {:?}",
                        error.message()
                    );
                    assert!(
                        error.message().len() > prefix.len(),
                        "{name}: expected a parser detail after the prefix"
                    );
                    continue;
                }
                let expected = case
                    .get("name_message")
                    .and_then(Value::as_str)
                    .unwrap_or_else(|| panic!("{name}: the original accepted this input"));
                assert_eq!(expected, error.message(), "{name}: message");
            }
        }
    }
}

/// A `BTreeMap` from a JSON object, for the store cases the fixture carries.
fn object(value: &Value) -> BTreeMap<String, Value> {
    value
        .as_object()
        .map(|map| {
            map.iter()
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect()
        })
        .unwrap_or_default()
}

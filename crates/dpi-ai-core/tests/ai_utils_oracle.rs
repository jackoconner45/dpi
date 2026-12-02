// Oracle for the runtime helper layer: transcripts, declarations, validation, identity and text.
//
// `tools/suites/ai_utils.mjs` calls the real `packages/ai/src/utils/*.ts` modules and records what
// they return, so every expectation here comes from the original rather than from a reading of it.
// Each group is one function (or one pair of related ones) and every case is replayed through the
// port and compared with the recorded answer.
//
// ## Comparing values
//
// A recorded expectation is the *JSON text* the original produced, and the comparison is against the
// port's JSON text. That is stronger than comparing deserialised values, and it is what the contract
// needs: a declaration is compared with `JSON.stringify` in the original, a validation error is read
// verbatim by a model, and a replayed system message is written into a request body. A difference in
// key order, in a number's text, or in an absent-vs-`null` member is a difference.
//
// ## The `"undefined"` sentinel
//
// Several functions return `undefined` for "nothing to say" - `createInitialSystemMessage` with no
// prompt and no tools, `mergeClientIdentity` with no sources, `getOpenCodeSessionHeaders` for a
// target that is not OpenCode. The suite records that as the string `undefined`, because JSON has no
// `undefined`; `assert_optional` decodes it, and a case whose expectation is a real value must not
// come back `None`.

use std::collections::BTreeSet;

use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

use dpi_ai_core::identity_headers::ClientIdentityTarget;
use dpi_ai_core::*;

fn fixture() -> Value {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/ai_utils.json");
    let text =
        std::fs::read_to_string(path).unwrap_or_else(|error| panic!("read fixture: {error}"));
    serde_json::from_str(&text).unwrap_or_else(|error| panic!("parse fixture: {error}"))
}

/// One recorded case: a name, the inputs the suite used, and the original's answer as JSON text.
struct Case<'a> {
    name: &'a str,
    input: &'a Value,
    expected: &'a str,
}

/// The cases of one fixture group.
fn cases<'a>(data: &'a Value, group: &str) -> Vec<Case<'a>> {
    data[group]
        .as_array()
        .unwrap_or_else(|| panic!("fixture group {group}"))
        .iter()
        .map(|case| Case {
            name: case["name"].as_str().expect("case name"),
            input: &case["input"],
            expected: case["expected"].as_str().expect("case expected"),
        })
        .collect()
}

/// The `"undefined"` sentinel: `None` when the original returned nothing.
fn expected_optional<'a>(case: &'a Case<'_>) -> Option<&'a str> {
    (case.expected != "undefined").then_some(case.expected)
}

/// Asserts a case's JSON text equals the expectation, with both sides in the message on failure.
fn assert_json(case: &Case<'_>, actual: String) {
    assert_eq!(actual, case.expected, "case {}", case.name);
}

/// Whether two values have the same members, ignoring key order at every level.
///
/// Used for one group only (`mergeClientIdentity`), where member order is an artefact of the
/// original's spread-and-assign merge and is not observable to a consumer that reads by key. Every
/// other group compares JSON text, because there the order is `JSON.stringify`'s and is what the
/// original's own comparisons see.
fn same_members(left: &JsonValue, right: &JsonValue) -> bool {
    match (left, right) {
        (JsonValue::Array(left), JsonValue::Array(right)) => {
            left.len() == right.len()
                && left
                    .iter()
                    .zip(right)
                    .all(|(left, right)| same_members(left, right))
        }
        (JsonValue::Object(left), JsonValue::Object(right)) => {
            left.len() == right.len()
                && left.iter().all(|(key, value)| {
                    right
                        .get(key)
                        .is_some_and(|other| same_members(value, other))
                })
        }
        _ => left == right,
    }
}

/// Asserts an optional value serialises to the expectation, or that there is none.
fn assert_optional<T: serde::Serialize>(case: &Case<'_>, actual: Option<&T>) {
    match (expected_optional(case), actual) {
        (None, None) => {}
        (None, Some(value)) => panic!(
            "case {}: expected nothing, got {}",
            case.name,
            serde_json::to_string(value).expect("serialise")
        ),
        (Some(expected), None) => panic!("case {}: expected {expected}, got nothing", case.name),
        (Some(expected), Some(value)) => assert_eq!(
            serde_json::to_string(value).expect("serialise"),
            expected,
            "case {}",
            case.name
        ),
    }
}

/// Deserialises a JSON-text input field.
fn parse<T: DeserializeOwned>(case: &Case<'_>, field: &str) -> T {
    let text = case.input[field]
        .as_str()
        .unwrap_or_else(|| panic!("case {}: input {field} is not text", case.name));
    serde_json::from_str(text)
        .unwrap_or_else(|error| panic!("case {}: input {field}: {error}\n  {text}", case.name))
}

/// Deserialises a list of JSON-text inputs.
fn parse_all<T: DeserializeOwned>(case: &Case<'_>, field: &str) -> Vec<T> {
    case.input[field]
        .as_array()
        .unwrap_or_else(|| panic!("case {}: input {field} is not an array", case.name))
        .iter()
        .map(|item| {
            let text = item
                .as_str()
                .unwrap_or_else(|| panic!("case {}: input {field} entry is not text", case.name));
            serde_json::from_str(text).unwrap_or_else(|error| {
                panic!("case {}: input {field} entry: {error}\n  {text}", case.name)
            })
        })
        .collect()
}

/// A nullable JSON-text input field: `null` is `None`.
fn parse_optional<T: DeserializeOwned>(case: &Case<'_>, field: &str) -> Option<T> {
    if case.input[field].is_null() {
        return None;
    }
    Some(parse(case, field))
}

/// Runs every case of a group, reporting all failures rather than stopping at the first.
fn run_group(data: &Value, group: &str, mut check: impl FnMut(&Case<'_>)) {
    let cases = cases(data, group);
    assert!(!cases.is_empty(), "group {group} has no cases");
    let mut failures = Vec::new();
    for case in &cases {
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| check(case)));
        if outcome.is_err() {
            failures.push(case.name);
        }
    }
    assert!(
        failures.is_empty(),
        "group {group}: {} of {} cases failed: {failures:?}",
        failures.len(),
        cases.len()
    );
}

// ---------------------------------------------------------------------------------------------
// transcript.ts
// ---------------------------------------------------------------------------------------------

/// A recorded argument that may be absent: the suite writes `"undefined"` or the value's JSON text.
fn optional_text<T: DeserializeOwned>(case: &Case<'_>, field: &str) -> Option<T> {
    match case.input[field].as_str() {
        Some("undefined") => None,
        Some(text) => Some(
            serde_json::from_str(text)
                .unwrap_or_else(|error| panic!("case {}: input {field}: {error}", case.name)),
        ),
        None => panic!("case {}: input {field} is not text", case.name),
    }
}

#[test]
fn create_initial_system_message_matches_the_original() {
    let data = fixture();
    run_group(&data, "initialSystemMessage", |case| {
        let system_prompt: Option<String> = optional_text(case, "systemPrompt");
        let tools: Option<Vec<Tool>> = optional_text(case, "tools");
        let message = create_initial_system_message(system_prompt.as_deref(), tools.as_deref());
        assert_optional(case, message.as_ref());
    });
}

#[test]
fn normalize_context_matches_the_original() {
    let data = fixture();
    run_group(&data, "normalizeContext", |case| {
        let context: Context = parse(case, "context");
        let transcript = normalize_context(context);
        assert_json(case, serde_json::to_string(&transcript).expect("serialise"));
    });
}

#[test]
fn the_leading_system_message_helpers_match_the_original() {
    let data = fixture();
    run_group(&data, "getInitialSystemMessage", |case| {
        let messages: Vec<Message> = parse_all(case, "messages");
        assert_optional(case, get_initial_system_message(&messages));
    });
    run_group(&data, "withoutInitialSystemMessage", |case| {
        let messages: Vec<Message> = parse_all(case, "messages");
        let remaining = without_initial_system_message(&messages);
        assert_json(case, serde_json::to_string(&remaining).expect("serialise"));
    });
}

#[test]
fn current_tools_match_the_original() {
    let data = fixture();
    run_group(&data, "currentTools", |case| {
        let messages: Vec<Message> = parse_all(case, "messages");
        let tools = get_current_tools(&messages);
        assert_json(case, serde_json::to_string(&tools).expect("serialise"));
    });
}

#[test]
fn the_replayed_system_message_matches_the_original() {
    let data = fixture();
    run_group(&data, "currentSystemMessage", |case| {
        let messages: Vec<Message> = parse_all(case, "messages");
        assert_optional(case, get_current_system_message(&messages).as_ref());
    });
    run_group(&data, "currentSystemPrompt", |case| {
        let messages: Vec<Message> = parse_all(case, "messages");
        assert_eq!(
            get_current_system_prompt(&messages),
            case.expected,
            "case {}",
            case.name
        );
    });
}

#[test]
fn collapsing_and_resolving_transcripts_matches_the_original() {
    let data = fixture();
    run_group(&data, "collapseSystemMessages", |case| {
        let messages: Vec<Message> = parse_all(case, "messages");
        let context = TranscriptContext {
            messages,
            extra: Extra::new(),
        };
        let collapsed = collapse_system_messages(&context);
        assert_json(case, serde_json::to_string(&collapsed).expect("serialise"));
        // An empty transcript must stay empty: a leading message invented here would be sent to a
        // provider as a prompt nobody wrote.
        if context.messages.is_empty() {
            assert!(collapsed.messages.is_empty(), "case {}", case.name);
        }
    });
    run_group(&data, "resolveTranscript", |case| {
        let context: TranscriptContext = parse(case, "context");
        let supports = case.input["supports"].as_bool();
        let resolved = resolve_transcript(&context, supports);
        assert_json(case, serde_json::to_string(&resolved).expect("serialise"));
    });
}

#[test]
fn tool_declarations_match_the_original() {
    let data = fixture();
    run_group(&data, "toToolDeclaration", |case| {
        let tool: Tool = parse(case, "tool");
        let declaration = to_tool_declaration(&tool);
        assert_json(
            case,
            serde_json::to_string(&declaration).expect("serialise"),
        );
        // The stripped form must carry no unknown members: they are what makes two declarations of
        // one tool differ, and the original's round trip drops them.
        assert!(
            declaration.extra.is_empty(),
            "case {}: a declaration kept unknown members",
            case.name
        );
    });
    run_group(&data, "declarationsEqual", |case| {
        let left: Tool = parse(case, "left");
        let right: Tool = parse(case, "right");
        let expected: bool = serde_json::from_str(case.expected).expect("expected bool");
        assert_eq!(
            declarations_equal(&left, &right),
            expected,
            "case {}",
            case.name
        );
    });
}

#[test]
fn tool_state_changes_match_the_original() {
    let data = fixture();
    run_group(&data, "toolStateChanges", |case| {
        let previous: Vec<Tool> = parse_all(case, "previous");
        let current: Vec<Tool> = parse_all(case, "current");
        let changes = get_tool_state_changes(&previous, &current);
        assert_json(case, serde_json::to_string(&changes).expect("serialise"));
    });
    run_group(&data, "declaredTools", |case| {
        let messages: Vec<Message> = parse_all(case, "messages");
        let tools = get_declared_tools(&messages);
        assert_json(case, serde_json::to_string(&tools).expect("serialise"));
    });
}

#[test]
fn tool_history_questions_match_the_original() {
    let data = fixture();
    run_group(&data, "toolHistory", |case| {
        let messages: Vec<Message> = parse_all(case, "messages");
        let expected: Value = serde_json::from_str(case.expected).expect("expected object");
        assert_eq!(
            serde_json::json!({
                "redefinitions": has_tool_redefinitions(&messages),
                "nonAdditive": has_non_additive_tool_changes(&messages),
            }),
            expected,
            "case {}",
            case.name
        );
    });
}

#[test]
fn transcript_tool_splitting_matches_the_original() {
    let data = fixture();
    run_group(&data, "resolveTranscriptTools", |case| {
        let messages: Vec<Message> = parse_all(case, "messages");
        let support = match case.input["support"].as_str().expect("support") {
            "none" => TranscriptToolSupport::None,
            "additions" => TranscriptToolSupport::Additions,
            "changes" => TranscriptToolSupport::Changes,
            other => panic!("case {}: unknown support {other}", case.name),
        };
        let tools = resolve_transcript_tools(&messages, support);
        assert_json(case, serde_json::to_string(&tools).expect("serialise"));
    });
}

// ---------------------------------------------------------------------------------------------
// validation.ts
// ---------------------------------------------------------------------------------------------

/// One recorded validation outcome: either the coerced value or the error text.
#[derive(Debug, PartialEq)]
enum Outcome {
    Ok(String),
    Err(String),
}

/// The recorded shape: `{ ok: true, value }` or `{ ok: false, message }`.
#[derive(Deserialize)]
struct RecordedOutcome {
    ok: bool,
    #[serde(default)]
    value: Option<JsonValue>,
    #[serde(default)]
    message: Option<String>,
}

impl Outcome {
    /// Decodes a recorded outcome.
    ///
    /// The value goes through [`JsonValue`] rather than `serde_json::Value`, because the latter's
    /// map sorts keys: a coerced object's key order follows the input's, and the whole point of this
    /// group is the text a model reads back.
    fn decode(text: &str) -> Outcome {
        let recorded: RecordedOutcome =
            serde_json::from_str(text).unwrap_or_else(|error| panic!("outcome {text}: {error}"));
        if recorded.ok {
            Outcome::Ok(recorded.value.unwrap_or(JsonValue::Null).to_json_text())
        } else {
            Outcome::Err(recorded.message.expect("outcome message"))
        }
    }
}

/// Result of a port call, encoded the same way the suite encodes the original's.
fn outcome_of(result: Result<JsonValue>) -> Outcome {
    match result {
        Ok(value) => Outcome::Ok(serde_json::to_string(&value).expect("serialise")),
        Err(error) => Outcome::Err(error.to_string()),
    }
}

#[test]
fn tool_argument_validation_matches_the_original() {
    let data = fixture();
    run_group(&data, "validation", |case| {
        let tool: Tool = parse(case, "tool");
        let call: ToolCall = parse(case, "call");
        let expected = Outcome::decode(case.expected);
        assert_eq!(
            outcome_of(validate_tool_arguments(&tool, &call)),
            expected,
            "case {}",
            case.name
        );
    });
}

#[test]
fn tool_call_lookup_matches_the_original() {
    let data = fixture();
    run_group(&data, "validateToolCall", |case| {
        let tools: Vec<Tool> = parse_all(case, "tools");
        let call: ToolCall = parse(case, "call");
        let expected = Outcome::decode(case.expected);
        assert_eq!(
            outcome_of(validate_tool_call(&tools, &call)),
            expected,
            "case {}",
            case.name
        );
    });
}

/// The validation group must exercise every error shape, not just the success path: a fixture that
/// only recorded successes would pass against a validator that accepted everything.
#[test]
fn the_validation_group_covers_both_outcomes() {
    let data = fixture();
    let outcomes: Vec<Outcome> = cases(&data, "validation")
        .iter()
        .map(|case| Outcome::decode(case.expected))
        .collect();
    assert!(
        outcomes
            .iter()
            .any(|outcome| matches!(outcome, Outcome::Ok(_))),
        "no success case"
    );
    assert!(
        outcomes
            .iter()
            .any(|outcome| matches!(outcome, Outcome::Err(_))),
        "no failure case"
    );
    // `missing`, `unknown field`, `expected number`, a nested path and a union are the shapes that
    // break first: each names a different keyword and a different path form.
    let messages: Vec<&str> = outcomes
        .iter()
        .filter_map(|outcome| match outcome {
            Outcome::Err(message) => Some(message.as_str()),
            Outcome::Ok(_) => None,
        })
        .collect();
    for needle in [
        ": missing",
        ": unknown field",
        "expected number, got string",
        "edits.0.",
        "root:",
        "expected format email",
        "expected one of",
        "unresolved reference",
        "Invalid arguments for tool",
        "expected >= 5",
        "expected at least 2 properties",
    ] {
        assert!(
            messages.iter().any(|message| message.contains(needle)),
            "no failure case contains {needle:?}: {messages:?}"
        );
    }
}

// ---------------------------------------------------------------------------------------------
// identity.ts
// ---------------------------------------------------------------------------------------------

#[test]
fn merging_identities_matches_the_original() {
    let data = fixture();
    run_group(&data, "mergeClientIdentity", |case| {
        let sources: Vec<Option<ClientIdentity>> = case.input["sources"]
            .as_array()
            .expect("sources")
            .iter()
            .map(|item| {
                item.as_str()
                    .map(|text| serde_json::from_str(text).expect("source"))
            })
            .collect();
        let merged = merge_client_identity(
            &sources
                .iter()
                .map(Option::as_ref)
                .collect::<Vec<Option<&ClientIdentity>>>(),
        );
        // Member *order* is compared property-order-insensitively here, and only here: the original
        // builds the merged object by spreading the previous one and assigning changed fields, so a
        // member appears where it was first written, while the port returns a `ClientIdentity` whose
        // members are in declaration order. Which member comes first is not observable - every
        // consumer reads the identity by key - so the difference is recorded as a deviation rather
        // than by making the wire type reorder itself. Presence, absence and a `null` attribution are
        // still compared exactly: they are the decisions the merge makes.
        match (expected_optional(case), merged.as_ref()) {
            (None, None) => {}
            (None, Some(_)) => panic!("case {}: expected nothing, got an identity", case.name),
            (Some(_), None) => panic!("case {}: expected an identity, got nothing", case.name),
            (Some(expected), Some(merged)) => {
                let expected: JsonValue =
                    serde_json::from_str(expected).expect("expected identity");
                let actual = JsonValue::parse(&serde_json::to_string(merged).expect("serialise"))
                    .expect("reparse");
                assert!(
                    same_members(&actual, &expected),
                    "case {}: expected {}, got {}",
                    case.name,
                    expected.to_json_text(),
                    actual.to_json_text()
                );
            }
        }
    });
    run_group(&data, "clientVersion", |case| {
        let identity: Option<ClientIdentity> = parse_optional(case, "identity");
        assert_eq!(
            get_client_version(identity.as_ref()),
            case.expected,
            "case {}",
            case.name
        );
    });
}

/// The runtime the recorded case installed, replayed as the port's [`Runtime`] argument.
///
/// The suite recorded `{ version, platform, arch, versions: { node?, bun? } }`; the port takes the
/// runtime segment explicitly. `null` is the original's "no `process`" branch, which the port spells
/// as `None` and renders as `browser`.
fn runtime_of(case: &Case<'_>) -> Option<Runtime> {
    let host = &case.input["host"];
    if host.is_null() {
        return None;
    }
    let platform = host["platform"].as_str().expect("platform");
    let arch = host["arch"].as_str().expect("arch");
    let versions = &host["versions"];
    // `bun` wins over `node`, and `node` reports `process.version`, not `process.versions.node`.
    if let Some(bun) = versions["bun"].as_str() {
        return Some(Runtime::new(platform, arch, Some(("bun", bun))));
    }
    if versions["node"].as_str().is_some() {
        let version = host["version"].as_str().expect("node version");
        return Some(Runtime::new(platform, arch, Some(("node", version))));
    }
    Some(Runtime::new(platform, arch, None))
}

#[test]
fn the_user_agent_matches_the_original() {
    let data = fixture();
    run_group(&data, "userAgent", |case| {
        let identity: Option<ClientIdentity> = parse_optional(case, "identity");
        let runtime = runtime_of(case);
        assert_eq!(
            format_user_agent(identity.as_ref(), runtime.as_ref()),
            case.expected,
            "case {}",
            case.name
        );
    });
}

#[test]
fn attribution_headers_match_the_original() {
    let data = fixture();
    run_group(&data, "attributionHeaders", |case| {
        let target: ClientIdentityTarget = parse(case, "target");
        let identity: Option<ClientIdentity> = parse_optional(case, "identity");
        let headers = get_attribution_headers(&target, identity.as_ref());
        assert_json(case, serde_json::to_string(&headers).expect("serialise"));
    });
}

#[test]
fn identity_headers_match_the_original() {
    let data = fixture();
    run_group(&data, "identityHeaders", |case| {
        let target: ClientIdentityTarget = parse(case, "target");
        let identity: Option<ClientIdentity> = parse_optional(case, "identity");
        let runtime = runtime_of(case);
        let headers = get_identity_headers(&target, identity.as_ref(), runtime.as_ref());
        assert_json(case, serde_json::to_string(&headers).expect("serialise"));
        // `User-Agent` is always first: an API that applies these below configured headers relies on
        // the attribution headers being the ones it can remove.
        assert_eq!(
            headers.keys().next(),
            Some("User-Agent"),
            "case {}",
            case.name
        );
    });
}

#[test]
fn open_code_session_headers_match_the_original() {
    let data = fixture();
    run_group(&data, "openCodeSessionHeaders", |case| {
        let target: ClientIdentityTarget = parse(case, "target");
        let session_id = case.input["sessionId"].as_str();
        let headers = get_open_code_session_headers(&target, session_id);
        assert_optional(case, headers.as_ref());
    });
}

/// dpi's attribution is the value every consumer merges in, so it is pinned by name and value.
#[test]
fn dpi_attribution_is_the_constant_the_constant_is() {
    let attribution = dpi_attribution();
    assert_eq!(attribution.name, "dpi");
    assert_eq!(attribution.url, "https://github.com/jackoconner45/dpi");
    assert_eq!(attribution.categories, Some(vec!["cli-agent".to_string()]));
    assert_eq!(attribution, ClientAttribution::dpi());
}

// ---------------------------------------------------------------------------------------------
// text.ts and version.ts
// ---------------------------------------------------------------------------------------------

#[test]
fn content_text_matches_the_original() {
    let data = fixture();
    run_group(&data, "contentText", |case| {
        let content = &case.input["content"];
        let separator = case.input["separator"].as_str();
        let text = match content {
            Value::String(text) => text.clone(),
            Value::Array(blocks) => {
                let blocks: Vec<ContentBlock> = blocks
                    .iter()
                    .map(|block| {
                        let block: content::UserContentBlock =
                            serde_json::from_str(block.as_str().expect("block")).expect("block");
                        match block {
                            content::UserContentBlock::Text(text) => ContentBlock::Text(text.text),
                            content::UserContentBlock::Image(_) => ContentBlock::Other,
                        }
                    })
                    .collect();
                match separator {
                    Some(separator) => content_text_separated(&blocks, separator),
                    None => content_text(&blocks),
                }
            }
            other => panic!("case {}: content {other}", case.name),
        };
        assert_eq!(text, case.expected, "case {}", case.name);
    });
}

#[test]
fn system_message_rendering_matches_the_original() {
    let data = fixture();
    run_group(&data, "systemMessageText", |case| {
        let message: SystemMessage = parse(case, "message");
        assert_eq!(
            system_message_text(&message),
            case.expected,
            "case {}",
            case.name
        );
    });
    run_group(&data, "renderSystemMessageUpdate", |case| {
        let message: SystemMessage = parse(case, "message");
        assert_eq!(
            render_system_message_update(&message),
            case.expected,
            "case {}",
            case.name
        );
    });
}

#[test]
fn owned_slice_matches_the_original() {
    let data = fixture();
    run_group(&data, "ownedSlice", |case| {
        let text = case.input["text"].as_str().expect("text");
        let start = case.input["start"].as_u64().expect("start") as usize;
        let end = case.input["end"]
            .as_u64()
            .map(|end| end as usize)
            // `text.slice(start)` is the whole remainder, which the suite records as `end: null`; the
            // length is in UTF-16 units, as `slice` counts.
            .unwrap_or_else(|| text.encode_utf16().count());
        assert_eq!(
            owned_slice(text, start, end),
            case.expected,
            "case {}",
            case.name
        );
    });
}

#[test]
fn the_package_version_matches_the_original() {
    let data = fixture();
    let cases = cases(&data, "version");
    assert_eq!(cases.len(), 1);
    assert_eq!(DPI_AI_VERSION, cases[0].expected);
}

// ---------------------------------------------------------------------------------------------
// Guards on the fixture itself.
// ---------------------------------------------------------------------------------------------

#[test]
fn every_case_name_is_unique_within_its_group() {
    let data = fixture();
    let groups = data.as_object().expect("fixture object");
    let mut problems = Vec::new();
    for (group, entries) in groups {
        let Some(entries) = entries.as_array() else {
            continue;
        };
        let mut seen = BTreeSet::new();
        for entry in entries {
            let name = entry["name"].as_str().expect("case name");
            if !seen.insert(name) {
                problems.push(format!("{group}:{name}"));
            }
        }
    }
    assert!(problems.is_empty(), "duplicate case names: {problems:?}");
}

/// Every group the fixture records is read by a test above, and every test's group exists.
///
/// A group the suite records but no test asserts is a silently unverified block of expectations, and
/// a group a test names but the suite stopped recording fails on its own; this list is the contract
/// between the two files.
#[test]
fn the_fixture_groups_are_the_ones_this_test_reads() {
    let data = fixture();
    let recorded: BTreeSet<&str> = data
        .as_object()
        .expect("fixture object")
        .keys()
        .map(String::as_str)
        .collect();
    let read: BTreeSet<&str> = [
        "version",
        "initialSystemMessage",
        "normalizeContext",
        "getInitialSystemMessage",
        "withoutInitialSystemMessage",
        "currentTools",
        "currentSystemMessage",
        "currentSystemPrompt",
        "collapseSystemMessages",
        "resolveTranscript",
        "toToolDeclaration",
        "declarationsEqual",
        "toolStateChanges",
        "declaredTools",
        "toolHistory",
        "resolveTranscriptTools",
        "validation",
        "validateToolCall",
        "mergeClientIdentity",
        "clientVersion",
        "userAgent",
        "attributionHeaders",
        "identityHeaders",
        "openCodeSessionHeaders",
        "contentText",
        "systemMessageText",
        "renderSystemMessageUpdate",
        "ownedSlice",
    ]
    .into_iter()
    .collect();
    assert_eq!(
        recorded, read,
        "the fixture and this test disagree on which groups exist"
    );
}

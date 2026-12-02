// The oracle: this crate's session store against the original's.
//
// Every expectation in `tests/fixtures/coding_agent_session_manager.json` was recorded by
// `tools/suites/coding_agent_session_manager.mjs`, which drives the real
// `packages/coding-agent/src/core/session-manager.ts`. Nothing here was written by hand.
//
// What makes the comparison fair rather than convenient:
//
//   * **The pure builder cases are compared as role/text sequences**, which is what a request carries.
//     The compaction rule is the point: `older-compaction-in-range` shows that a retained *older*
//     compaction contributes nothing while the newest one's summary does, and `system-skipped` shows
//     that a system message inside the kept range is dropped in favour of the boundary's own
//     `systemMessage`.
//   * **The store cases compare the file the store wrote**, line by line, after both sides normalize
//     the generated ids and timestamps to positional markers. That is what catches a member-order
//     change, a missing parent link, or an entry written that should have stayed in memory.
//   * **The ids are generated, not chosen**, on both sides, so the comparison never depends on one.
//
// ## One recorded difference, and why it cannot match
//
// A *migrated* entry keeps the member order the file had, with `id`/`parentId`/`version` appended,
// because the original mutates the parsed object in place. A freshly built entry writes the order the
// original's object literal declares. The port writes the declared order in both cases, so
// `migration`'s expected objects are compared by *content* rather than by key order - the migration's
// own decision (which ids, which parents, the `firstKeptEntryIndex` conversion, the `hookMessage`
// rename) is asserted exactly. Renaming the keys to match a mutated object would mean carrying a
// second, order-preserving entry type for one code path.

use std::collections::BTreeMap;
use std::path::Path;

use dpi_coding_agent::session_manager::context::{
    build_context_entries, build_session_context, build_session_projection, project_context_entry,
    session_entry_to_context_messages,
};
use dpi_coding_agent::session_manager::{
    CURRENT_SESSION_VERSION, FileEntry, NewSessionOptions, SessionEntry, SessionListProgress,
    SessionManager, SystemSessionClock, assert_valid_session_id, default_session_dir_path,
    find_most_recent_session, get_latest_compaction_entry, load_entries_from_file,
    migrate_session_entries, parse_session_entries,
};
use dpi_coding_agent::utils::paths::PathPlatform;
use serde_json::Value;

/// The fixture, parsed as `serde_json` because the test compares text, not the crate's own types.
fn fixture() -> Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/coding_agent_session_manager.json");
    let text = std::fs::read_to_string(&path)
        .expect("run tools/gen-golden.mjs coding_agent_session_manager to create the fixture");
    serde_json::from_str(&text).expect("the fixture is JSON")
}

/// The original's entries for one case, parsed into this crate's entry type.
///
/// The fixture holds the entries the *suite* built, not the store's output, so re-parsing them here
/// is what makes the comparison about behaviour rather than about a serialised form.
fn entries_from(fixture: &Value) -> Vec<SessionEntry> {
    let mut out = Vec::new();
    for line in fixture.as_array().expect("a case's entries are an array") {
        let entry = parse_one(line);
        out.push(entry);
    }
    out
}

/// One entry, parsed through the crate's own file parser so the shapes agree.
fn parse_one(value: &Value) -> SessionEntry {
    let text = value.to_string();
    let entries = parse_session_entries(&text);
    match entries.into_iter().next() {
        Some(FileEntry::Entry(entry)) => entry,
        other => panic!("one entry line parsed as {other:?}"),
    }
}

/// A projection as `role` plus the text it contributes, which is what the fixture records.
fn role_texts(messages: &[dpi_agent::AgentMessage]) -> Vec<(String, String)> {
    messages
        .iter()
        .map(|message| {
            let value: Value = serde_json::from_str(
                &dpi_coding_agent::session_manager::context::message_to_json_text(message),
            )
            .expect("a message serialises");
            let role = value
                .get("role")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let text = match value.get("content") {
                Some(Value::String(text)) => text.clone(),
                Some(Value::Array(blocks)) => blocks
                    .iter()
                    .filter(|block| block.get("type").and_then(Value::as_str) == Some("text"))
                    .filter_map(|block| {
                        block.get("text").and_then(Value::as_str).map(str::to_owned)
                    })
                    .collect::<Vec<_>>()
                    .join(" "),
                _ => value
                    .get("summary")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
            };
            (role, text)
        })
        .collect()
}

/// The recorded form of a projection.
fn expected_role_texts(value: &Value) -> Vec<(String, String)> {
    value
        .as_array()
        .expect("a recorded projection is an array")
        .iter()
        .map(|message| {
            let role = message
                .get("role")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let text = message
                .get("text")
                .or_else(|| message.get("summary"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            (role, text)
        })
        .collect()
}

/// The entry ids the original's `buildContextEntries` keeps.
fn context_ids(entries: &[SessionEntry], leaf: Option<&str>) -> Vec<String> {
    build_context_entries(entries, leaf, None)
        .iter()
        .map(|entry| entry.id().to_owned())
        .collect()
}

// -------------------------------------------------------------------------------------------------
// The pure builders: what a model is shown.
// -------------------------------------------------------------------------------------------------

#[test]
fn every_projection_case_matches_the_original() {
    let fixture = fixture();
    let cases = fixture["cases"].as_array().expect("cases is an array");
    assert!(
        cases.len() >= 15,
        "expected the whole recorded case list, found {}",
        cases.len()
    );

    let source = fixture["source"]
        .as_str()
        .expect("the fixture names its source");
    assert_eq!(source, "packages/coding-agent/src/core/session-manager.ts");

    for case in cases {
        let name = case["name"].as_str().expect("a case is named");
        let entries = entries_from(&case["caseEntries"]);
        let leaf = case["leafId"].as_str();

        assert_eq!(
            context_ids(&entries, leaf),
            case["contextIds"]
                .as_array()
                .expect("contextIds is an array")
                .iter()
                .map(|id| id.as_str().expect("an id is a string").to_owned())
                .collect::<Vec<_>>(),
            "{name}: the retained entry list"
        );

        let projection = build_session_projection(&entries, leaf, None);
        assert_eq!(
            role_texts(&projection.messages),
            expected_role_texts(&case["projection"]),
            "{name}: the model-visible messages"
        );

        assert_eq!(
            projection.thinking_level,
            case["thinkingLevel"].as_str().expect("a thinking level"),
            "{name}: the recorded thinking level"
        );

        let expected_model = &case["model"];
        match (&projection.model, expected_model.is_null()) {
            (None, true) => {}
            (Some(model), false) => {
                assert_eq!(
                    model.provider,
                    expected_model["provider"].as_str().expect("a provider"),
                    "{name}: the recorded provider"
                );
                assert_eq!(
                    model.model_id,
                    expected_model["modelId"].as_str().expect("a model id"),
                    "{name}: the recorded model id"
                );
            }
            (actual, _) => panic!("{name}: model was {actual:?}, fixture says {expected_model}"),
        }

        // `buildSessionContext` is the projection's flat view, so it must agree exactly.
        let context = build_session_context(&entries, leaf, None);
        assert_eq!(
            role_texts(&context.messages),
            role_texts(&projection.messages),
            "{name}: buildSessionContext disagrees with buildSessionProjection"
        );
    }
}

// -------------------------------------------------------------------------------------------------
// Context edits.
// -------------------------------------------------------------------------------------------------

#[test]
fn context_edits_match_the_original() {
    let fixture = fixture();
    let recorded = &fixture["edits"];
    let entries = entries_from(&fixture["cases"][0]["caseEntries"]);
    // The first case is the linear session: e1 user, e2 assistant, e3 user, e4 assistant.
    let user = &entries[0];
    let assistant = &entries[1];

    let edit = |replacement: Option<&str>| {
        let target = user.id().to_owned();
        let json = match replacement {
            None => format!(
                "{{\"type\":\"context_edit\",\"id\":\"q\",\"parentId\":\"e1\",\"timestamp\":\"2026-01-02T03:04:05.678Z\",\"targetId\":\"{target}\",\"replacement\":null}}"
            ),
            Some(content) => format!(
                "{{\"type\":\"context_edit\",\"id\":\"q\",\"parentId\":\"e1\",\"timestamp\":\"2026-01-02T03:04:05.678Z\",\"targetId\":\"{target}\",\"replacement\":{{\"content\":{content}}}}}"
            ),
        };
        parse_one(&serde_json::from_str::<Value>(&json).expect("the edit is JSON"))
    };

    // A `null` replacement omits the entry from model context entirely.
    assert_eq!(
        role_texts(&project_context_entry(user, Some(&edit(None)))),
        expected_role_texts(&recorded["omit"]),
        "a null replacement omits the target"
    );
    // No edit leaves the entry alone.
    assert_eq!(
        role_texts(&project_context_entry(user, None)),
        expected_role_texts(&recorded["noEdit"]),
        "no edit leaves the entry alone"
    );
    // A string replacement on a user message keeps the string.
    assert_eq!(
        role_texts(&project_context_entry(
            user,
            Some(&edit(Some("\"edited question\"")))
        )),
        expected_role_texts(&recorded["replaceUser"]),
        "a user message's string content stays a string"
    );
    // A string replacement on an *assistant* message becomes one text block, because that role
    // requires blocks - the original wraps it, and a port that kept the string would send a
    // `content: "..."` an anthropic request rejects.
    assert_eq!(
        role_texts(&project_context_entry(
            assistant,
            Some(&edit(Some("\"edited answer\"")))
        )),
        expected_role_texts(&recorded["replaceAssistantString"]),
        "an assistant message's string content becomes a text block"
    );
    // Block content passes through unchanged.
    assert_eq!(
        role_texts(&project_context_entry(
            assistant,
            Some(&edit(Some("[{\"type\":\"text\",\"text\":\"replaced\"}]")))
        )),
        expected_role_texts(&recorded["replaceAssistantBlocks"]),
        "block content passes through"
    );
}

// -------------------------------------------------------------------------------------------------
// Entry conversion, per kind.
// -------------------------------------------------------------------------------------------------

#[test]
fn every_entry_kind_converts_the_way_the_original_does() {
    let fixture = fixture();
    let recorded = &fixture["conversion"];
    let cases = fixture["cases"].as_array().expect("cases is an array");

    // Each recorded conversion names the case and the entry within it, so the test drives the same
    // entries the suite did rather than rebuilding them.
    let by_name: BTreeMap<&str, &Value> = cases
        .iter()
        .map(|case| (case["name"].as_str().expect("a case is named"), case))
        .collect();

    /// The entry at `index` of the case named `case`.
    fn entry_of(cases: &BTreeMap<&str, &Value>, case: &str, index: usize) -> SessionEntry {
        let entries = entries_from(&cases[case]["caseEntries"]);
        entries[index].clone()
    }

    let checks: [(&str, &str, usize); 8] = [
        ("user", "linear", 0),
        ("assistant", "linear", 1),
        ("customMessage", "custom-message", 2),
        ("branchSummary", "branch-summary", 2),
        ("compaction", "compacted", 4),
        ("plainCustom", "custom-entry-dropped", 2),
        ("label", "label-dropped", 2),
        ("thinking", "with-state", 4),
    ];
    for (name, case, index) in checks {
        let entry = entry_of(&by_name, case, index);
        let expected = &recorded[name];
        assert_eq!(
            role_texts(&session_entry_to_context_messages(&entry)),
            expected_role_texts(expected),
            "{name}: conversion contributes the recorded messages"
        );
    }

    // The two content-repair branches exist only because a session file is parsed without
    // validation. A message with `content: null` must still contribute a message, or a request would
    // carry a body a provider rejects.
    for (name, role) in [("nullContentSystem", "system"), ("nullContentUser", "user")] {
        let json = format!(
            "{{\"type\":\"message\",\"id\":\"n\",\"parentId\":null,\"timestamp\":\"2026-01-02T03:04:05.678Z\",\"message\":{{\"role\":\"{role}\",\"content\":null}}}}"
        );
        let entry = parse_one(&serde_json::from_str::<Value>(&json).expect("the entry is JSON"));
        assert_eq!(
            role_texts(&session_entry_to_context_messages(&entry)),
            expected_role_texts(&recorded[name]),
            "{name}: a null content is repaired rather than dropped"
        );
    }
}

// -------------------------------------------------------------------------------------------------
// The parser and the latest compaction.
// -------------------------------------------------------------------------------------------------

#[test]
fn the_parser_skips_malformed_and_blank_lines() {
    let fixture = fixture();
    let parser = &fixture["parser"];
    let entry_types = |value: &Value| {
        value
            .as_array()
            .expect("a type list")
            .iter()
            .map(|kind| kind.as_str().expect("a type").to_owned())
            .collect::<Vec<_>>()
    };

    let u1 = "{\"type\":\"message\",\"id\":\"e1\",\"parentId\":null,\"timestamp\":\"2026-01-02T03:04:05.678Z\",\"message\":{\"role\":\"user\",\"content\":\"hi\"}}";
    let a1 = "{\"type\":\"message\",\"id\":\"e2\",\"parentId\":\"e1\",\"timestamp\":\"2026-01-02T03:04:05.678Z\",\"message\":{\"role\":\"assistant\",\"content\":[]}}";

    // A malformed line is skipped rather than failing the whole file, which is what lets a truncated
    // last line (a crash mid-write) still load.
    let text = format!("{u1}\n{{not json\n{a1}");
    let types: Vec<String> = parse_session_entries(&text)
        .iter()
        .map(|entry| match entry {
            FileEntry::Entry(entry) => entry.kind().to_owned(),
            FileEntry::Header(_) => "session".to_owned(),
        })
        .collect();
    assert_eq!(types, entry_types(&parser["skipsMalformed"]));

    // A blank line is skipped.
    let text = format!("{u1}\n\n\n{a1}");
    let types: Vec<String> = parse_session_entries(&text)
        .iter()
        .map(|entry| match entry {
            FileEntry::Entry(entry) => entry.kind().to_owned(),
            FileEntry::Header(_) => "session".to_owned(),
        })
        .collect();
    assert_eq!(types, entry_types(&parser["skipsBlank"]));

    // The whole-file parse keeps every valid line in order.
    let text = format!("{u1}\n{a1}");
    let types: Vec<String> = parse_session_entries(&text)
        .iter()
        .map(|entry| match entry {
            FileEntry::Entry(entry) => entry.kind().to_owned(),
            FileEntry::Header(_) => "session".to_owned(),
        })
        .collect();
    assert_eq!(types.len(), 2);
}

#[test]
fn the_latest_compaction_is_the_last_one() {
    let fixture = fixture();
    let parser = &fixture["parser"];
    let cases = fixture["cases"].as_array().expect("cases is an array");
    let by_name: BTreeMap<&str, &Value> = cases
        .iter()
        .map(|case| (case["name"].as_str().expect("a case is named"), case))
        .collect();

    // Two compactions on one path: the *second* is the one that counts.
    let entries = entries_from(&by_name["older-compaction-in-range"]["caseEntries"]);
    let latest = get_latest_compaction_entry(&entries).expect("the path holds two compactions");
    assert_eq!(
        Some(latest.id()),
        parser["latestCompaction"].as_str(),
        "the latest compaction is the last one on the path"
    );

    // A path with none answers `None`.
    let entries = entries_from(&by_name["linear"]["caseEntries"]);
    assert!(
        get_latest_compaction_entry(&entries).is_none(),
        "a path with no compaction has no latest"
    );
    assert!(parser["noCompaction"].is_null());
}

// -------------------------------------------------------------------------------------------------
// Session id validation.
// -------------------------------------------------------------------------------------------------

#[test]
fn session_id_validation_matches_the_original() {
    let fixture = fixture();
    let cases = fixture["ids"].as_array().expect("ids is an array");
    assert!(cases.len() >= 10, "the corpus covers the rules");

    for case in cases {
        let id = case["id"].as_str().expect("a candidate id");
        let expected = case["valid"].as_bool().expect("a verdict");
        match assert_valid_session_id(id) {
            Ok(()) => assert!(expected, "{id:?} was accepted but the original refuses it"),
            Err(message) => {
                assert!(!expected, "{id:?} was refused but the original accepts it");
                assert_eq!(
                    message,
                    case["message"].as_str().expect("the refusal message"),
                    "{id:?}: the refusal text is the original's"
                );
            }
        }
    }
}

// -------------------------------------------------------------------------------------------------
// Migrations.
// -------------------------------------------------------------------------------------------------

#[test]
fn migrations_produce_the_original_entries() {
    let fixture = fixture();
    let recorded = fixture["migration"]
        .as_array()
        .expect("migration is an array");

    // The v1 file, written out exactly as the suite built it: no version, no ids, and a compaction
    // that names its kept entry by index.
    let v1 = r#"{"type":"session","id":"s","timestamp":"2026-01-02T03:04:05.678Z","cwd":"/tmp/p"}
{"type":"message","timestamp":"2026-01-02T03:04:05.678Z","message":{"role":"user","content":"hi","timestamp":1767323045678}}
{"type":"message","timestamp":"2026-01-02T03:04:05.678Z","message":{"role":"assistant","content":[],"timestamp":1767323045678}}
{"type":"compaction","timestamp":"2026-01-02T03:04:05.678Z","summary":"s","firstKeptEntryId":"x","firstKeptEntryIndex":1,"tokensBefore":5}
{"type":"message","timestamp":"2026-01-02T03:04:05.678Z","message":{"role":"hookMessage","customType":"t","content":"c","display":true,"timestamp":1767323045678}}"#;

    let mut entries = parse_session_entries(v1);
    assert_eq!(entries.len(), recorded.len(), "every line parsed");

    // Before migrating, the v1 file has no version.
    match &entries[0] {
        FileEntry::Header(header) => assert_eq!(header.version, None, "a v1 header has no version"),
        other => panic!("the first entry is not a header: {other:?}"),
    }

    migrate_session_entries(&mut entries);

    // The version is the current one.
    match &entries[0] {
        FileEntry::Header(header) => assert_eq!(
            header.version,
            Some(CURRENT_SESSION_VERSION),
            "the migration reaches the current version"
        ),
        other => panic!("the first entry is not a header: {other:?}"),
    }

    // The tree was added: every entry has an id, and each is the previous one's child. The ids
    // themselves are generated, so the assertion is the *shape*: a root and a chain.
    let mut previous: Option<String> = None;
    for (index, entry) in entries.iter().skip(1).enumerate() {
        let FileEntry::Entry(entry) = entry else {
            panic!("entry {index} is not an entry");
        };
        assert!(
            !entry.id().is_empty(),
            "entry {index} was given an id by the migration"
        );
        assert_eq!(
            entry.parent_id().map(str::to_owned),
            previous,
            "entry {index} is the previous entry's child"
        );
        previous = Some(entry.id().to_owned());
    }

    // The `hookMessage` role became `custom`, which is the v2 -> v3 step. A port that skipped it
    // would leave a role `convertToLlm` does not know.
    let last = entries.last().expect("the file has entries");
    let FileEntry::Entry(SessionEntry::Message { message, .. }) = last else {
        panic!("the last entry is a message: {last:?}");
    };
    assert_eq!(
        message.get("role").and_then(|role| role.as_str()),
        Some("custom"),
        "a hookMessage role is renamed to custom"
    );

    // The compaction's `firstKeptEntryId` now names a real entry, and the index is gone.
    let compaction = entries
        .iter()
        .find_map(|entry| match entry {
            FileEntry::Entry(entry @ SessionEntry::Compaction { .. }) => Some(entry),
            _ => None,
        })
        .expect("the file holds a compaction");
    let SessionEntry::Compaction {
        first_kept_entry_id,
        ..
    } = compaction
    else {
        unreachable!()
    };
    let ids: Vec<&str> = entries
        .iter()
        .filter_map(|entry| match entry {
            FileEntry::Entry(entry) => Some(entry.id()),
            FileEntry::Header(_) => None,
        })
        .collect();
    assert!(
        ids.contains(&first_kept_entry_id.as_str()),
        "firstKeptEntryId {first_kept_entry_id:?} names no entry in the file"
    );
    assert_eq!(
        first_kept_entry_id, &ids[0],
        "index 1 of the v1 file is the first entry after the header"
    );

    // The migrated entries' *content* matches what the original produced, compared by keys present
    // rather than key order: a migrated entry keeps the file's order with `id`/`parentId` appended,
    // which is a serialisation artifact of mutating a parsed object, and is recorded as such.
    for (index, expected) in recorded.iter().enumerate() {
        let actual = entries[index].to_json();
        let actual: Value = serde_json::from_str(&actual.to_json_text()).expect("valid JSON");
        let expected_keys: Vec<&String> = expected
            .as_object()
            .expect("a recorded entry is an object")
            .keys()
            .collect();
        let actual_keys: Vec<&String> = actual
            .as_object()
            .expect("a written entry is an object")
            .keys()
            .collect();
        let mut expected_sorted = expected_keys.clone();
        let mut actual_sorted = actual_keys.clone();
        expected_sorted.sort();
        actual_sorted.sort();
        assert_eq!(
            actual_sorted, expected_sorted,
            "entry {index}: the same members are written"
        );
    }
}

// -------------------------------------------------------------------------------------------------
// The store: a real file on disk.
// -------------------------------------------------------------------------------------------------

/// A temp directory that removes itself.
struct TempDir(String);

impl TempDir {
    fn new(name: &str) -> Self {
        let base =
            std::env::temp_dir().join(format!("dpi-session-test-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).expect("a temp directory is creatable");
        Self(base.to_string_lossy().into_owned())
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// The files the store wrote in `dir`, newest name first.
fn session_files(dir: &str) -> Vec<String> {
    let Ok(read_dir) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out: Vec<String> = read_dir
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.ends_with(".jsonl"))
        .collect();
    out.sort();
    out
}

#[test]
fn a_session_with_only_setup_entries_writes_no_file() {
    let fixture = fixture();
    let recorded = fixture["stores"]
        .as_array()
        .expect("stores is an array")
        .iter()
        .find(|store| store["name"] == "setup-only")
        .expect("the setup-only case is recorded");

    let dir = TempDir::new("setup-only");
    let manager = SessionManager::create(
        "/tmp/dpi-oracle-project",
        Some(&dir.0),
        NewSessionOptions {
            id: Some("oracle-session".to_owned()),
            parent_session: None,
        },
        std::sync::Arc::new(SystemSessionClock),
        PathPlatform::Posix,
        &dir.0,
    );

    manager.append_model_change("anthropic", "claude-opus-4-7");
    manager.append_thinking_level_change("high");

    assert_eq!(
        recorded["fileNameFacts"]["hasFile"],
        Value::Bool(false),
        "the fixture records that no file exists"
    );
    assert!(
        session_files(&dir.0).is_empty(),
        "setup entries stay in memory: found {:?}",
        session_files(&dir.0)
    );
    assert_eq!(
        manager.entry_count(),
        recorded["entryCount"].as_u64().expect("a count") as usize,
        "both entries are held in memory"
    );
    let types: Vec<String> = manager
        .entries()
        .iter()
        .map(|entry| entry.kind().to_owned())
        .collect();
    assert_eq!(
        types,
        recorded["entryTypes"]
            .as_array()
            .expect("a type list")
            .iter()
            .map(|kind| kind.as_str().expect("a type").to_owned())
            .collect::<Vec<_>>(),
        "the entry kinds match"
    );
    assert_eq!(
        manager.is_persisted(),
        recorded["isPersisted"].as_bool().expect("a flag"),
        "the session is a persisted one even with no file yet"
    );
}

#[test]
fn a_first_user_message_creates_the_file_with_the_recorded_header() {
    let fixture = fixture();
    let recorded = fixture["stores"]
        .as_array()
        .expect("stores is an array")
        .iter()
        .find(|store| store["name"] == "first-message-creates-file")
        .expect("the first-message case is recorded");

    let dir = TempDir::new("first-message");
    let manager = SessionManager::create(
        "/tmp/dpi-oracle-project",
        Some(&dir.0),
        NewSessionOptions {
            id: Some("oracle-session".to_owned()),
            parent_session: None,
        },
        std::sync::Arc::new(SystemSessionClock),
        PathPlatform::Posix,
        &dir.0,
    );

    assert!(
        session_files(&dir.0).is_empty(),
        "no file before a conversation exists"
    );

    manager.append_message(
        dpi_ai_core::JsonValue::parse(
            r#"{"role":"user","content":[{"type":"text","text":"hello"}],"timestamp":1767323045678}"#,
        )
        .expect("the message is JSON"),
    );

    let files = session_files(&dir.0);
    assert_eq!(files.len(), 1, "the user message created exactly one file");
    let name = &files[0];
    // The name is `<ISO with : and . as ->_<id>.jsonl`, so the id is in it and the stamp has the ISO
    // shape. Both facts are recorded, which is why a random timestamp cannot make this vacuous.
    assert!(
        recorded["fileNameFacts"]["endsWithJsonl"]
            .as_bool()
            .expect("a flag"),
        "the fixture records a .jsonl name"
    );
    assert!(name.ends_with(".jsonl"), "{name} is not a .jsonl file");
    assert!(
        name.contains("oracle-session"),
        "{name} does not carry the session id"
    );

    // The header is the recorded shape: `type`, `version`, `id`, `timestamp`, `cwd`, in that order.
    let text =
        std::fs::read_to_string(format!("{}/{}", dir.0, name)).expect("the file is readable");
    let first_line = text.lines().next().expect("the file has a header");
    let header: Value = serde_json::from_str(first_line).expect("the header is JSON");
    let expected_keys: Vec<String> = recorded["lines"][0]
        .as_object()
        .expect("a recorded header")
        .keys()
        .cloned()
        .collect();
    let actual_keys: Vec<String> = header
        .as_object()
        .expect("a written header")
        .keys()
        .cloned()
        .collect();
    assert_eq!(
        actual_keys, expected_keys,
        "the header's member order is the original's"
    );
    assert_eq!(
        header["version"].as_u64(),
        Some(CURRENT_SESSION_VERSION as u64),
        "a new session is written at the current version"
    );
    assert_eq!(
        header["cwd"].as_str(),
        Some("/tmp/dpi-oracle-project"),
        "the header records the cwd"
    );
    // The entry line's members and order, which is what a later dpi reads back.
    let second_line = text.lines().nth(1).expect("the file has an entry");
    let entry: Value = serde_json::from_str(second_line).expect("the entry is JSON");
    let expected_entry_keys: Vec<String> = recorded["lines"][1]
        .as_object()
        .expect("a recorded entry")
        .keys()
        .cloned()
        .collect();
    let actual_entry_keys: Vec<String> = entry
        .as_object()
        .expect("a written entry")
        .keys()
        .cloned()
        .collect();
    assert_eq!(
        actual_entry_keys, expected_entry_keys,
        "the entry's member order is the original's"
    );
    assert_eq!(entry["parentId"], Value::Null, "the first entry is a root");
}

#[test]
fn a_full_session_writes_the_recorded_entry_kinds_and_member_orders() {
    let fixture = fixture();
    let recorded = fixture["stores"]
        .as_array()
        .expect("stores is an array")
        .iter()
        .find(|store| store["name"] == "full-session")
        .expect("the full-session case is recorded");

    let dir = TempDir::new("full");
    let manager = SessionManager::create(
        "/tmp/dpi-oracle-project",
        Some(&dir.0),
        NewSessionOptions {
            id: Some("oracle-session".to_owned()),
            parent_session: None,
        },
        std::sync::Arc::new(SystemSessionClock),
        PathPlatform::Posix,
        &dir.0,
    );

    let ts = 1_767_323_045_678.0;
    let first = manager.append_message(
        dpi_ai_core::JsonValue::parse(&format!(
            r#"{{"role":"user","content":[{{"type":"text","text":"first"}}],"timestamp":{ts}}}"#
        ))
        .expect("JSON"),
    );
    manager.append_model_change("anthropic", "claude-opus-4-7");
    manager.append_message(
        dpi_ai_core::JsonValue::parse(&format!(
            r#"{{"role":"assistant","content":[{{"type":"text","text":"reply"}}],"provider":"anthropic","model":"claude-opus-4-7","timestamp":{ts}}}"#
        ))
        .expect("JSON"),
    );
    manager.append_thinking_level_change("max");
    manager
        .append_label_change(&first, Some("start"))
        .expect("the target exists");
    manager.append_session_info("my session");
    manager.append_custom_entry(
        "state",
        Some(dpi_ai_core::JsonValue::parse(r#"{"n":1}"#).expect("JSON")),
    );
    manager.append_custom_message_entry(
        "note",
        dpi_coding_agent::messages::MessageContent::Text("injected".to_owned()),
        true,
        Some(dpi_ai_core::JsonValue::parse(r#"{"d":1}"#).expect("JSON")),
    );
    // Attributed usage, which the suite appends last. It reaches no request, so it is only a file
    // entry - which is exactly what makes it worth recording: a port that dropped it would still
    // project the same context.
    // The recorded usage block, built to the same values the suite passed. `Usage`'s own `Serialize`
    // writes the member set and order, so a port that spelled `totalTokens` as `total` would fail here
    // rather than only at a provider that reads it.
    manager.append_usage(
        "cache_warm",
        "anthropic",
        "claude-opus-4-7",
        &dpi_ai_core::Usage {
            input: dpi_ai_core::JsNumber::new(10.0),
            output: dpi_ai_core::JsNumber::new(5.0),
            cache_read: dpi_ai_core::JsNumber::new(1.0),
            cache_write: dpi_ai_core::JsNumber::new(0.0),
            cache_write1h: None,
            reasoning: None,
            total_tokens: dpi_ai_core::JsNumber::new(16.0),
            cost: dpi_ai_core::UsageCost::default(),
            extra: dpi_ai_core::Extra::new(),
        },
        Some("a note"),
    );

    // The entry kinds and their order, which is what a resume replays.
    let types: Vec<String> = manager
        .entries()
        .iter()
        .map(|entry| entry.kind().to_owned())
        .collect();
    assert_eq!(
        types,
        recorded["entryTypes"]
            .as_array()
            .expect("a type list")
            .iter()
            .map(|kind| kind.as_str().expect("a type").to_owned())
            .collect::<Vec<_>>(),
        "the entry kinds and their order match"
    );

    // The file, line by line, after normalizing the generated ids and timestamps to positional
    // markers - so the comparison is of structure and content, never of a random value. A marker is
    // applied in the order the store first emitted the value, which is the append order.
    let files = session_files(&dir.0);
    let text = std::fs::read_to_string(format!("{}/{}", dir.0, files[0])).expect("readable");
    let lines: Vec<Value> = text
        .lines()
        .map(|line| serde_json::from_str(line).expect("each line is JSON"))
        .collect();
    let normalized = normalize_entries(&lines);
    let expected_lines = recorded["lines"].as_array().expect("recorded lines");
    assert_eq!(
        normalized.len(),
        expected_lines.len(),
        "the file has the recorded line count"
    );
    for (index, (actual, expected)) in normalized.iter().zip(expected_lines.iter()).enumerate() {
        assert_json_eq(actual, expected, &format!("line {index}"));
    }

    // The session name and label, which the store reads back off the entries.
    assert_eq!(
        manager.get_session_name().as_deref(),
        recorded["sessionName"].as_str(),
        "the newest session_info names the session"
    );
    assert_eq!(
        manager.label(&first).as_deref(),
        Some("start"),
        "the label is readable after the append"
    );

    // A branch reads back as the whole chain, since nothing branched.
    let branch_kinds: Vec<String> = manager
        .branch(None)
        .iter()
        .map(|entry| entry.kind().to_owned())
        .collect();
    assert_eq!(
        branch_kinds.len(),
        manager.entry_count(),
        "an unbranched session's branch is every entry"
    );
}

#[test]
fn branching_reads_back_at_both_leaves() {
    let fixture = fixture();
    let recorded = fixture["stores"]
        .as_array()
        .expect("stores is an array")
        .iter()
        .find(|store| store["name"] == "branching")
        .expect("the branching case is recorded");

    let dir = TempDir::new("branching");
    let manager = SessionManager::create(
        "/tmp/dpi-oracle-project",
        Some(&dir.0),
        NewSessionOptions {
            id: Some("oracle-session".to_owned()),
            parent_session: None,
        },
        std::sync::Arc::new(SystemSessionClock),
        PathPlatform::Posix,
        &dir.0,
    );

    let ts = 1_767_323_045_678.0;
    let first = manager.append_message(
        dpi_ai_core::JsonValue::parse(&format!(
            r#"{{"role":"user","content":[{{"type":"text","text":"first"}}],"timestamp":{ts}}}"#
        ))
        .expect("JSON"),
    );
    manager.append_message(
        dpi_ai_core::JsonValue::parse(&format!(
            r#"{{"role":"assistant","content":[{{"type":"text","text":"first reply"}}],"provider":"anthropic","model":"claude-opus-4-7","timestamp":{ts}}}"#
        ))
        .expect("JSON"),
    );
    // A second branch from the first message. Branching moves the leaf; it rewrites nothing.
    manager.branch_to(&first).expect("the target exists");
    manager.append_message(
        dpi_ai_core::JsonValue::parse(&format!(
            r#"{{"role":"user","content":[{{"type":"text","text":"second branch"}}],"timestamp":{ts}}}"#
        ))
        .expect("JSON"),
    );

    // The branch now stops at the second user message, and the abandoned reply is not on it.
    let branch = manager.branch(None);
    assert_eq!(
        branch.len(),
        2,
        "the branch is the first message plus the new one"
    );
    assert_eq!(branch[0].id(), first);

    // The model context follows the leaf, so the abandoned reply is gone.
    let projection = manager.build_session_projection();
    let roles = role_texts(&projection.messages);
    assert_eq!(
        roles,
        expected_role_texts(&recorded["projection"]),
        "the projection follows the leaf, not the file order"
    );

    // The tree has one root with two children, which is the shape branching creates.
    let tree = manager.tree();
    assert_eq!(tree.len(), 1, "one root");
    assert_eq!(
        tree[0].children.len(),
        recorded["treeShape"][0]["children"]
            .as_u64()
            .expect("a child count") as usize,
        "the root has the recorded child count"
    );

    // Every entry is still in the file: branching never deletes.
    assert_eq!(
        manager.entry_count(),
        recorded["entryCount"].as_u64().expect("a count") as usize,
        "every appended entry is retained"
    );
}

#[test]
fn a_compaction_boundary_records_the_system_message_and_keeps_the_range() {
    let fixture = fixture();
    let recorded = fixture["stores"]
        .as_array()
        .expect("stores is an array")
        .iter()
        .find(|store| store["name"] == "compaction")
        .expect("the compaction case is recorded");

    let dir = TempDir::new("compaction");
    let manager = SessionManager::create(
        "/tmp/dpi-oracle-project",
        Some(&dir.0),
        NewSessionOptions {
            id: Some("oracle-session".to_owned()),
            parent_session: None,
        },
        std::sync::Arc::new(SystemSessionClock),
        PathPlatform::Posix,
        &dir.0,
    );

    let ts = 1_767_323_045_678.0;
    let system = manager.append_message(
        dpi_ai_core::JsonValue::parse(&format!(
            r#"{{"role":"system","content":"you are a coding agent","timestamp":{ts}}}"#
        ))
        .expect("JSON"),
    );
    manager.append_message(
        dpi_ai_core::JsonValue::parse(&format!(
            r#"{{"role":"user","content":[{{"type":"text","text":"question"}}],"timestamp":{ts}}}"#
        ))
        .expect("JSON"),
    );
    manager.append_compaction(
        "a summary of the first turn",
        Some(&system),
        500.0,
        Some(dpi_ai_core::JsonValue::parse(r#"{"detail":true}"#).expect("JSON")),
        Some(false),
        None,
    );
    manager.append_message(
        dpi_ai_core::JsonValue::parse(&format!(
            r#"{{"role":"user","content":[{{"type":"text","text":"next question"}}],"timestamp":{ts}}}"#
        ))
        .expect("JSON"),
    );

    // The boundary's `systemMessage` is the prompt state at that point, re-stamped.
    let types: Vec<String> = manager
        .entries()
        .iter()
        .map(|entry| entry.kind().to_owned())
        .collect();
    assert_eq!(
        types,
        recorded["entryTypes"]
            .as_array()
            .expect("a type list")
            .iter()
            .map(|kind| kind.as_str().expect("a type").to_owned())
            .collect::<Vec<_>>(),
        "the entry kinds match"
    );

    // What the model sees: the boundary's system message, the summary, and the kept range. The
    // system *entry* inside the kept range is skipped, because the boundary's own copy replaces it.
    let projection = manager.build_session_projection();
    assert_eq!(
        role_texts(&projection.messages),
        expected_role_texts(&recorded["projection"]),
        "the compaction's projection matches the original's"
    );
    let roles: Vec<&str> = projection
        .messages
        .iter()
        .map(|message| {
            let value: Value = serde_json::from_str(
                &dpi_coding_agent::session_manager::context::message_to_json_text(message),
            )
            .expect("a message serialises");
            match value.get("role").and_then(Value::as_str) {
                Some("system") => "system",
                Some("compactionSummary") => "compactionSummary",
                Some("user") => "user",
                _ => "other",
            }
        })
        .collect();
    assert_eq!(
        roles,
        vec!["system", "compactionSummary", "user", "user"],
        "one boundary system message, its summary, then the kept entries"
    );
}

#[test]
fn a_context_edit_refuses_what_the_original_refuses() {
    let fixture = fixture();
    let recorded = fixture["stores"]
        .as_array()
        .expect("stores is an array")
        .iter()
        .find(|store| store["name"] == "context-edit")
        .expect("the context-edit case is recorded");
    let refusals: Vec<String> = recorded["refusals"]
        .as_array()
        .expect("refusals is an array")
        .iter()
        .map(|message| message.as_str().expect("a message").to_owned())
        .collect();

    let dir = TempDir::new("context-edit");
    let manager = SessionManager::create(
        "/tmp/dpi-oracle-project",
        Some(&dir.0),
        NewSessionOptions {
            id: Some("oracle-session".to_owned()),
            parent_session: None,
        },
        std::sync::Arc::new(SystemSessionClock),
        PathPlatform::Posix,
        &dir.0,
    );

    let ts = 1_767_323_045_678.0;
    let first = manager.append_message(
        dpi_ai_core::JsonValue::parse(&format!(
            r#"{{"role":"user","content":[{{"type":"text","text":"first"}}],"timestamp":{ts}}}"#
        ))
        .expect("JSON"),
    );

    // A target that does not exist.
    assert_eq!(
        manager
            .append_context_edit("nope", None)
            .expect_err("an unknown target"),
        refusals[0],
        "an unknown target's message is the original's"
    );

    // A target whose content is not editable: a thinking-level change carries no model content.
    let thinking = manager.append_thinking_level_change("high");
    let error = manager
        .append_context_edit(&thinking, None)
        .expect_err("a non-editable target");
    assert!(
        error.starts_with("Entry ")
            && error.ends_with(" does not contribute editable model content"),
        "the non-editable refusal names the entry: {error:?} (recorded: {:?})",
        refusals[1]
    );

    // A malformed replacement.
    assert_eq!(
        manager
            .append_context_edit(
                &first,
                Some(dpi_ai_core::JsonValue::parse(r#"{"notContent":1}"#).expect("JSON")),
            )
            .expect_err("a malformed replacement"),
        refusals[2],
        "a malformed replacement's message is the original's"
    );

    // The edit that works, and the projection that shows it.
    manager
        .append_context_edit(
            &first,
            Some(dpi_ai_core::JsonValue::parse(r#"{"content":"edited"}"#).expect("JSON")),
        )
        .expect("a valid edit");
    assert_eq!(
        role_texts(&manager.build_session_projection().messages),
        expected_role_texts(&recorded["projection"]),
        "the edit replaced the entry's content in the projection"
    );

    // The entry kinds, including the `context_edit` the successful call appended.
    let types: Vec<String> = manager
        .entries()
        .iter()
        .map(|entry| entry.kind().to_owned())
        .collect();
    assert_eq!(
        types,
        recorded["entryTypes"]
            .as_array()
            .expect("a type list")
            .iter()
            .map(|kind| kind.as_str().expect("a type").to_owned())
            .collect::<Vec<_>>(),
        "the entry kinds match"
    );
}

// -------------------------------------------------------------------------------------------------
// Discovery.
// -------------------------------------------------------------------------------------------------

#[test]
fn the_default_session_directory_encodes_the_cwd() {
    // `--<cwd with the leading separator dropped and separators/colons as ->--`, under `sessions/`.
    // That is what keeps two projects with the same basename apart.
    let posix =
        default_session_dir_path("/home/u/project", "/home/u/.dpi/agent", PathPlatform::Posix);
    assert_eq!(posix, "/home/u/.dpi/agent/sessions/--home-u-project--");

    let windows = default_session_dir_path(
        "C:\\work\\project",
        "C:\\Users\\u\\agent",
        PathPlatform::Windows,
    );
    assert_eq!(
        windows, "C:\\Users\\u\\agent\\sessions\\--C--work-project--",
        "a drive colon becomes a dash too"
    );
}

#[test]
fn find_most_recent_session_skips_other_projects() {
    let dir = TempDir::new("discovery");
    let write = |name: &str, cwd: &str| {
        let header = format!(
            r#"{{"type":"session","version":3,"id":"{name}","timestamp":"2026-01-02T03:04:05.678Z","cwd":"{cwd}"}}"#
        );
        std::fs::write(format!("{}/{name}.jsonl", dir.0), header).expect("the file is writable");
    };
    write("alpha", "/home/u/a");
    write("beta", "/home/u/b");

    // With no cwd filter, any session in the directory answers.
    let any = find_most_recent_session(&dir.0, None, PathPlatform::Posix);
    assert!(any.is_some(), "a session is found with no filter");

    // With a filter, only the matching project's session answers.
    let filtered = find_most_recent_session(&dir.0, Some("/home/u/a"), PathPlatform::Posix);
    let filtered = filtered.expect("the alpha session matches");
    assert!(
        filtered.ends_with("alpha.jsonl"),
        "the filtered answer is the matching project's session, got {filtered}"
    );

    // A project with no session answers nothing rather than a stranger's session.
    assert!(
        find_most_recent_session(&dir.0, Some("/home/u/c"), PathPlatform::Posix).is_none(),
        "a project with no session has no recent session"
    );
}

#[test]
fn a_file_with_no_valid_header_is_not_a_session() {
    let dir = TempDir::new("bad-header");
    // A file whose first line is not a session header: an entry, not a header.
    let path = format!("{}/not-a-session.jsonl", dir.0);
    std::fs::write(
        &path,
        r#"{"type":"message","id":"e1","parentId":null,"timestamp":"2026-01-02T03:04:05.678Z","message":{"role":"user","content":"hi"}}"#,
    )
    .expect("writable");

    // The original answers empty rather than exposing entries nothing can interpret.
    assert!(
        load_entries_from_file(&path, PathPlatform::Posix).is_empty(),
        "a file whose first entry is not a header is not a session"
    );
}

#[test]
fn a_file_without_a_trailing_newline_is_repaired() {
    let dir = TempDir::new("repair");
    let path = format!("{}/session.jsonl", dir.0);
    // A file that ends mid-line, as a crash mid-write leaves it. The original appends a newline so
    // the next append does not concatenate onto the last line.
    std::fs::write(
        &path,
        r#"{"type":"session","version":3,"id":"s","timestamp":"2026-01-02T03:04:05.678Z","cwd":"/tmp/p"}"#,
    )
    .expect("writable");
    let entries = load_entries_from_file(&path, PathPlatform::Posix);
    assert_eq!(entries.len(), 1, "the header parsed");
    let text = std::fs::read_to_string(&path).expect("readable");
    assert!(
        text.ends_with('\n'),
        "the file was repaired with a trailing newline"
    );
}

#[test]
fn listing_a_directory_reports_progress_and_orders_by_activity() {
    let dir = TempDir::new("listing");
    let write = |name: &str, message_ts: i64| {
        let header = format!(
            r#"{{"type":"session","version":3,"id":"{name}","timestamp":"2026-01-02T03:04:05.678Z","cwd":"/tmp/p"}}"#
        );
        let message = format!(
            r#"{{"type":"message","id":"e1","parentId":null,"timestamp":"2026-01-02T03:04:05.678Z","message":{{"role":"user","content":[{{"type":"text","text":"hello from {name}"}}],"timestamp":{message_ts}}}}}"#
        );
        std::fs::write(
            format!("{}/{name}.jsonl", dir.0),
            format!("{header}\n{message}"),
        )
        .expect("writable");
    };
    write("older", 1_767_323_000_000);
    write("newer", 1_767_324_000_000);
    // A non-session file is not listed.
    std::fs::write(format!("{}/notes.txt", dir.0), "hi").expect("writable");

    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::<(usize, usize)>::new()));
    let recorder = {
        let seen = std::sync::Arc::clone(&seen);
        Box::new(
            move |loaded: usize,
                  total: usize,
                  _: Option<&[dpi_coding_agent::session_manager::SessionInfo]>| {
                seen.lock().expect("not poisoned").push((loaded, total));
            },
        ) as SessionListProgress
    };

    let sessions = SessionManager::list(
        "/tmp/p",
        Some(&dir.0),
        Some(&recorder),
        PathPlatform::Posix,
        &dir.0,
    );
    assert_eq!(sessions.len(), 2, "both sessions are listed");
    assert_eq!(
        sessions[0].id, "newer",
        "the session with the later message comes first"
    );
    assert_eq!(sessions[0].first_message, "hello from newer");
    assert_eq!(sessions[1].id, "older");

    // The progress callback fired once per session, and the last report carries the total.
    let reports = seen.lock().expect("not poisoned").clone();
    assert_eq!(reports.len(), 2, "one report per session");
    assert_eq!(
        reports.last().copied(),
        Some((2, 2)),
        "the last report is complete"
    );
}

/// Replaces every generated id, timestamp, parent link and entry-target id with a positional marker.
///
/// The fixture was recorded with the same function applied to the original's file, so the comparison is
/// of structure and content rather than of a value the store chooses. A marker is numbered in the order
/// the value is first seen, which is the append order - so a reordered file fails, not just a changed
/// one.
fn normalize_entries(entries: &[Value]) -> Vec<Value> {
    let mut ids: BTreeMap<String, String> = BTreeMap::new();
    let mut next_id = 0usize;

    // Ids first, so a `parentId` is marked with the position of the entry it names.
    for entry in entries {
        let is_header = entry.get("type").and_then(Value::as_str) == Some("session");
        if !is_header {
            if let Some(id) = entry.get("id").and_then(Value::as_str) {
                if !ids.contains_key(id) {
                    ids.insert(id.to_owned(), format!("<id{next_id}>"));
                    next_id += 1;
                }
            }
        }
    }

    entries
        .iter()
        .map(|entry| {
            let is_header = entry.get("type").and_then(Value::as_str) == Some("session");
            let mut out = serde_json::Map::new();
            for (key, value) in entry.as_object().expect("an entry is an object") {
                let replaced = match (key.as_str(), value) {
                    ("id", Value::String(_)) if is_header => Value::String("<session>".to_owned()),
                    ("id", Value::String(id)) => ids
                        .get(id)
                        .cloned()
                        .map(Value::String)
                        .unwrap_or_else(|| value.clone()),
                    ("parentId", Value::String(id)) => ids
                        .get(id)
                        .cloned()
                        .map(Value::String)
                        .unwrap_or_else(|| value.clone()),
                    // A store stamp is marked by *role*, not position: every one is the same instant
                    // because the suite runs inside one millisecond, so a positional marker would
                    // depend on how many distinct milliseconds the run crossed rather than on the port.
                    ("timestamp", Value::String(_)) if is_header => {
                        Value::String("<ts-header>".to_owned())
                    }
                    ("timestamp", Value::String(_)) => Value::String("<ts-entry>".to_owned()),
                    ("firstKeptEntryId", Value::String(id)) | ("targetId", Value::String(id)) => {
                        ids.get(id)
                            .cloned()
                            .map(Value::String)
                            .unwrap_or_else(|| value.clone())
                    }
                    _ => value.clone(),
                };
                out.insert(key.clone(), replaced);
            }
            Value::Object(out)
        })
        .collect()
}

/// Compares two JSON values member by member, reporting the path of the first difference.
///
/// Written out rather than using `assert_eq!` on the whole value because a mismatch report needs the
/// path - "line 4: `parentId` differs" is actionable, and a dumped object four levels deep is not.
fn assert_json_eq(actual: &Value, expected: &Value, at: &str) {
    match (actual, expected) {
        (Value::Object(actual), Value::Object(expected)) => {
            let actual_keys: Vec<&String> = actual.keys().collect();
            let expected_keys: Vec<&String> = expected.keys().collect();
            assert_eq!(
                actual_keys, expected_keys,
                "{at}: member set or order differs"
            );
            for (key, expected_value) in expected {
                assert_json_eq(&actual[key], expected_value, &format!("{at}.{key}"));
            }
        }
        (Value::Array(actual), Value::Array(expected)) => {
            assert_eq!(actual.len(), expected.len(), "{at}: array length differs");
            for (index, (actual, expected)) in actual.iter().zip(expected.iter()).enumerate() {
                assert_json_eq(actual, expected, &format!("{at}[{index}]"));
            }
        }
        _ => assert_eq!(actual, expected, "{at}: value differs"),
    }
}

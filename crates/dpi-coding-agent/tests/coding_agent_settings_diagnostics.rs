// The oracle: the settings diagnostics against the original's.
//
// Every expectation in `tests/fixtures/coding_agent_settings_diagnostics.json` was recorded by
// `tools/suites/coding_agent_settings_diagnostics.mjs`, running the real
// `packages/coding-agent/src/core/settings-diagnostics.ts`.
//
// These two functions look trivial and are not: both are only ever called where a user reads the result.
// The recorded cases pin the two things a plausible port gets wrong, and this port did get one of them
// wrong on the first pass:
//
//   * **An empty path is absent.** The original tests `path ?`, so `""` names the *scope* instead. A
//     `Some(path)` match reports `Invalid settings file : bad`.
//   * **The de-duplication key includes the level.** The same message at `warning` and `error` is two
//     diagnostics, so de-duplicating on the message alone would hide one.

use std::path::Path;

use dpi_coding_agent::core::agent_session_services::DiagnosticLevel;
use dpi_coding_agent::core::settings_diagnostics::{
    collect_settings_diagnostics, deduplicate_diagnostics,
};
use dpi_coding_agent::settings_manager::{SettingsError, SettingsManager, SettingsScope};
use serde_json::Value;

/// The fixture.
fn fixture() -> Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/coding_agent_settings_diagnostics.json");
    let text = std::fs::read_to_string(&path)
        .expect("run tools/gen-golden.mjs coding_agent_settings_diagnostics to create the fixture");
    serde_json::from_str(&text).expect("the fixture is JSON")
}

/// The level the original's `type` spells.
fn level(spelling: &str) -> DiagnosticLevel {
    match spelling {
        "info" => DiagnosticLevel::Info,
        "warning" => DiagnosticLevel::Warning,
        "error" => DiagnosticLevel::Error,
        other => panic!("the original has no diagnostic type {other:?}"),
    }
}

/// One recorded error as the crate's `SettingsError`.
fn settings_error(recorded: &Value) -> SettingsError {
    SettingsError {
        scope: match recorded["scope"].as_str().expect("a scope") {
            "global" => SettingsScope::Global,
            "project" => SettingsScope::Project,
            other => panic!("the original has no scope {other:?}"),
        },
        // A `null` path and an absent one are both "the storage did not know it". An empty string is a
        // path that is present and empty, which the recorded `empty-path` case exists to keep distinct.
        path: recorded["path"].as_str().map(str::to_owned),
        error: recorded["error"]["message"]
            .as_str()
            .expect("an error message")
            .to_owned(),
    }
}

/// Asserts a diagnostic list matches a recorded one.
fn assert_diagnostics(
    actual: &[dpi_coding_agent::core::agent_session_services::AgentSessionRuntimeDiagnostic],
    expected: &Value,
    at: &str,
) {
    let expected = expected.as_array().expect("a recorded list");
    assert_eq!(
        actual.len(),
        expected.len(),
        "{at}: a different number of diagnostics"
    );
    for (index, (actual, expected)) in actual.iter().zip(expected.iter()).enumerate() {
        assert_eq!(
            actual.level,
            level(expected["level"].as_str().expect("a level")),
            "{at}[{index}]: severity differs"
        );
        assert_eq!(
            actual.message,
            expected["message"].as_str().expect("a message"),
            "{at}[{index}]: message differs"
        );
    }
}

#[test]
fn every_collected_case_matches_the_original() {
    let fixture = fixture();
    let cases = fixture["collect"].as_array().expect("collect is an array");
    assert!(!cases.is_empty(), "the fixture records cases");

    for recorded in cases {
        let name = recorded["name"].as_str().expect("a case name");
        let errors: Vec<SettingsError> = recorded["errors"]
            .as_array()
            .expect("errors is an array")
            .iter()
            .map(settings_error)
            .collect();
        let mut manager = SettingsManager::with_errors(errors);

        let first = collect_settings_diagnostics(&mut manager);
        assert_diagnostics(&first, &recorded["diagnostics"], name);

        // The drain is the load-bearing part: a second collection reports nothing, which is what stops
        // one bad file from reading as two problems.
        let second = collect_settings_diagnostics(&mut manager);
        assert_diagnostics(
            &second,
            &recorded["secondCall"],
            &format!("{name} (second call)"),
        );
    }
}

#[test]
fn the_empty_path_case_is_not_the_absent_path_case() {
    // Stated on its own because it is the case this port got wrong first: `""` is truthy in Rust but
    // falsy in the original's `path ?`, so the two must produce different messages.
    let mut empty = SettingsManager::with_errors(vec![SettingsError {
        scope: SettingsScope::Global,
        path: Some(String::new()),
        error: "bad".to_owned(),
    }]);
    let diagnostics = collect_settings_diagnostics(&mut empty);
    assert_eq!(diagnostics[0].message, "Invalid global settings: bad");

    let mut absent = SettingsManager::with_errors(vec![SettingsError {
        scope: SettingsScope::Global,
        path: None,
        error: "bad".to_owned(),
    }]);
    let diagnostics = collect_settings_diagnostics(&mut absent);
    assert_eq!(diagnostics[0].message, "Invalid global settings: bad");

    let mut named = SettingsManager::with_errors(vec![SettingsError {
        scope: SettingsScope::Global,
        path: Some("/x/settings.json".to_owned()),
        error: "bad".to_owned(),
    }]);
    let diagnostics = collect_settings_diagnostics(&mut named);
    assert_eq!(
        diagnostics[0].message,
        "Invalid settings file /x/settings.json: bad"
    );
}

#[test]
fn every_deduplication_case_matches_the_original() {
    let fixture = fixture();
    let cases = fixture["deduplicate"]
        .as_array()
        .expect("deduplicate is an array");
    assert!(!cases.is_empty(), "the fixture records cases");

    for recorded in cases {
        let name = recorded["name"].as_str().expect("a case name");
        let input: Vec<
            dpi_coding_agent::core::agent_session_services::AgentSessionRuntimeDiagnostic,
        > = recorded["input"]
            .as_array()
            .expect("input is an array")
            .iter()
            .map(|diagnostic| {
                dpi_coding_agent::core::agent_session_services::AgentSessionRuntimeDiagnostic {
                    level: level(diagnostic["level"].as_str().expect("a level")),
                    message: diagnostic["message"]
                        .as_str()
                        .expect("a message")
                        .to_owned(),
                }
            })
            .collect();

        let output = deduplicate_diagnostics(&input);
        assert_diagnostics(&output, &recorded["output"], name);
    }
}

#[test]
fn the_same_message_at_two_levels_is_two_diagnostics() {
    // The original's key is `type\0message`. A port that keyed on the message alone would collapse
    // these, which is why the fixture records the case and this test states it in isolation.
    let input = vec![
        dpi_coding_agent::core::agent_session_services::AgentSessionRuntimeDiagnostic {
            level: DiagnosticLevel::Warning,
            message: "same".to_owned(),
        },
        dpi_coding_agent::core::agent_session_services::AgentSessionRuntimeDiagnostic {
            level: DiagnosticLevel::Error,
            message: "same".to_owned(),
        },
    ];
    assert_eq!(deduplicate_diagnostics(&input).len(), 2);
}

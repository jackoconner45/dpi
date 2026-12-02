// The oracle: `cli/args.ts` against the original's answers.
//
// Every expectation in `tests/fixtures/coding_agent_cli_args.json` was recorded by
// `tools/suites/coding_agent_cli_args.mjs`, which calls the real `parseArgs`, `normalizeSessionName`,
// `isValidThinkingLevel` and `printHelp`.
//
// What makes the comparison fair rather than convenient:
//
//   * Each recorded case carries the argv it was recorded with, so the test parses the same input
//     rather than a re-typed copy of it. A flag added to the case in one place cannot silently drift.
//   * Every member of `Args` is compared, including the ones the case did not set: a member that the
//     port sets when the original leaves it `undefined` would otherwise pass.
//   * The unknown-flag map is compared as an ordered list of pairs, because a `Map` preserves
//     insertion order and an extension that iterates it sees that order.
//   * The help page is compared whole, twice: once with colour off and once with `chalk` forced on.
//     The page is the longest recorded string in the crate, and a single changed column would
//     otherwise be invisible.

use dpi_coding_agent::cli::args::{
    ArgsConfig, ArgsDiagnosticKind, ExtensionFlag, ExtensionFlagKind, ListModels, Mode, TuiMode,
    UnknownFlagValue, is_valid_thinking_level, normalize_session_name, parse_args, render_help,
};
use dpi_coding_agent::modes::diagnostics_stderr::ColorSupport;
use serde_json::Value;

fn fixture() -> Value {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/coding_agent_cli_args.json");
    let text = std::fs::read_to_string(&path)
        .expect("run tools/gen-golden.mjs coding_agent_cli_args to create the fixture");
    serde_json::from_str(&text).expect("the fixture is JSON")
}

fn argv(case: &Value) -> Vec<String> {
    case["argv"]
        .as_array()
        .expect("argv is an array")
        .iter()
        .map(|value| value.as_str().expect("an argument is a string").to_owned())
        .collect()
}

fn text(value: &Value, key: &str) -> Option<String> {
    value.get(key).and_then(Value::as_str).map(str::to_owned)
}

fn strings(value: &Value, key: &str) -> Option<Vec<String>> {
    value.get(key).and_then(Value::as_array).map(|items| {
        items
            .iter()
            .map(|item| item.as_str().expect("a string").to_owned())
            .collect()
    })
}

fn flag(value: &Value, key: &str) -> Option<bool> {
    value.get(key).and_then(Value::as_bool)
}

/// One recorded `Args` member-by-member against the parsed one.
fn assert_args(actual: &dpi_coding_agent::cli::args::Args, expected: &Value, at: &str) {
    assert_eq!(
        actual.provider,
        text(expected, "provider"),
        "{at}: provider"
    );
    assert_eq!(actual.model, text(expected, "model"), "{at}: model");
    assert_eq!(actual.api_key, text(expected, "apiKey"), "{at}: apiKey");
    assert_eq!(
        actual.system_prompt,
        text(expected, "systemPrompt"),
        "{at}: systemPrompt"
    );
    assert_eq!(
        actual.append_system_prompt,
        strings(expected, "appendSystemPrompt"),
        "{at}: appendSystemPrompt"
    );
    assert_eq!(
        actual
            .thinking
            .map(dpi_coding_agent::cli::args::thinking_level_name)
            .map(str::to_owned),
        text(expected, "thinking"),
        "{at}: thinking"
    );
    assert_eq!(
        actual.continue_session,
        flag(expected, "continue"),
        "{at}: continue"
    );
    assert_eq!(actual.resume, flag(expected, "resume"), "{at}: resume");
    assert_eq!(actual.help, flag(expected, "help"), "{at}: help");
    assert_eq!(actual.version, flag(expected, "version"), "{at}: version");
    assert_eq!(
        actual.mode.map(Mode::as_str).map(str::to_owned),
        text(expected, "mode"),
        "{at}: mode"
    );
    assert_eq!(actual.name, text(expected, "name"), "{at}: name");
    assert_eq!(
        actual.no_session,
        flag(expected, "noSession"),
        "{at}: noSession"
    );
    assert_eq!(actual.session, text(expected, "session"), "{at}: session");
    assert_eq!(
        actual.session_id,
        text(expected, "sessionId"),
        "{at}: sessionId"
    );
    assert_eq!(actual.fork, text(expected, "fork"), "{at}: fork");
    assert_eq!(
        actual.session_dir,
        text(expected, "sessionDir"),
        "{at}: sessionDir"
    );
    assert_eq!(actual.models, strings(expected, "models"), "{at}: models");
    assert_eq!(actual.tools, strings(expected, "tools"), "{at}: tools");
    assert_eq!(
        actual.exclude_tools,
        strings(expected, "excludeTools"),
        "{at}: excludeTools"
    );
    assert_eq!(actual.no_tools, flag(expected, "noTools"), "{at}: noTools");
    assert_eq!(
        actual.no_builtin_tools,
        flag(expected, "noBuiltinTools"),
        "{at}: noBuiltinTools"
    );
    assert_eq!(
        actual.extensions,
        strings(expected, "extensions"),
        "{at}: extensions"
    );
    assert_eq!(
        actual.no_extensions,
        flag(expected, "noExtensions"),
        "{at}: noExtensions"
    );
    assert_eq!(actual.no_mcp, flag(expected, "noMcp"), "{at}: noMcp");
    assert_eq!(actual.print, flag(expected, "print"), "{at}: print");
    assert_eq!(actual.export, text(expected, "export"), "{at}: export");
    assert_eq!(
        actual.no_skills,
        flag(expected, "noSkills"),
        "{at}: noSkills"
    );
    assert_eq!(actual.skills, strings(expected, "skills"), "{at}: skills");
    assert_eq!(
        actual.prompt_templates,
        strings(expected, "promptTemplates"),
        "{at}: promptTemplates"
    );
    assert_eq!(
        actual.no_prompt_templates,
        flag(expected, "noPromptTemplates"),
        "{at}: noPromptTemplates"
    );
    assert_eq!(actual.themes, strings(expected, "themes"), "{at}: themes");
    assert_eq!(
        actual.use_theme,
        text(expected, "useTheme"),
        "{at}: useTheme"
    );
    assert_eq!(
        actual.no_themes,
        flag(expected, "noThemes"),
        "{at}: noThemes"
    );
    assert_eq!(
        actual.no_context_files,
        flag(expected, "noContextFiles"),
        "{at}: noContextFiles"
    );
    // `listModels` is `true` or a pattern, so the three shapes are told apart explicitly rather than
    // through a `bool` that would lose the pattern.
    match (&actual.list_models, expected.get("listModels")) {
        (None, Some(Value::Null)) | (None, None) => {}
        (Some(ListModels::All), Some(Value::Bool(true))) => {}
        (Some(ListModels::Search(pattern)), Some(Value::String(recorded))) => {
            assert_eq!(pattern, recorded, "{at}: listModels search");
        }
        (actual, recorded) => {
            panic!("{at}: listModels is {actual:?}, the fixture records {recorded:?}")
        }
    }
    assert_eq!(actual.offline, flag(expected, "offline"), "{at}: offline");
    assert_eq!(
        actual.tui_mode.map(TuiMode::as_str).map(str::to_owned),
        text(expected, "tuiMode"),
        "{at}: tuiMode"
    );
    assert_eq!(actual.verbose, flag(expected, "verbose"), "{at}: verbose");
    assert_eq!(
        actual.project_trust_override,
        flag(expected, "projectTrustOverride"),
        "{at}: projectTrustOverride"
    );
    assert_eq!(
        actual.messages,
        strings(expected, "messages").expect("messages is an array"),
        "{at}: messages"
    );
    assert_eq!(
        actual.file_args,
        strings(expected, "fileArgs").expect("fileArgs is an array"),
        "{at}: fileArgs"
    );

    let unknown: Vec<(String, UnknownFlagValue)> = expected["unknownFlags"]
        .as_array()
        .expect("unknownFlags is an array")
        .iter()
        .map(|pair| {
            let pair = pair.as_array().expect("a pair");
            let name = pair[0].as_str().expect("a flag name").to_owned();
            let value = match &pair[1] {
                Value::Bool(true) => UnknownFlagValue::Present,
                Value::String(value) => UnknownFlagValue::Value(value.clone()),
                other => panic!("{at}: unknown flag {name} has value {other:?}"),
            };
            (name, value)
        })
        .collect();
    assert_eq!(actual.unknown_flags, unknown, "{at}: unknownFlags");

    let diagnostics: Vec<(ArgsDiagnosticKind, String)> = expected["diagnostics"]
        .as_array()
        .expect("diagnostics is an array")
        .iter()
        .map(|entry| {
            let kind = match entry["type"].as_str().expect("a type") {
                "warning" => ArgsDiagnosticKind::Warning,
                "error" => ArgsDiagnosticKind::Error,
                other => panic!("{at}: unknown diagnostic type {other}"),
            };
            (
                kind,
                entry["message"].as_str().expect("a message").to_owned(),
            )
        })
        .collect();
    let actual_diagnostics: Vec<(ArgsDiagnosticKind, String)> = actual
        .diagnostics
        .iter()
        .map(|entry| (entry.kind, entry.message.clone()))
        .collect();
    assert_eq!(actual_diagnostics, diagnostics, "{at}: diagnostics");
}

#[test]
fn every_recorded_argv_parses_the_same() {
    let fixture = fixture();
    let cases = fixture["parse"].as_array().expect("parse is an array");
    assert!(cases.len() > 50, "the fixture records {}", cases.len());
    for case in cases {
        let label = case["label"].as_str().expect("a label");
        assert_args(&parse_args(&argv(case)), &case["result"], label);
    }
}

#[test]
fn the_session_name_is_trimmed_and_dropped_when_empty() {
    let fixture = fixture();
    for case in fixture["sessionNames"].as_array().expect("sessionNames") {
        let input = case["input"].as_str().expect("an input");
        assert_eq!(
            normalize_session_name(input),
            text(case, "normalized"),
            "normalizeSessionName({input:?})"
        );
    }
}

#[test]
fn the_thinking_level_names_are_the_originals() {
    let fixture = fixture();
    for case in fixture["thinkingLevels"].as_array().expect("levels") {
        let level = case["level"].as_str().expect("a level");
        assert_eq!(
            is_valid_thinking_level(level),
            case["valid"].as_bool().expect("a verdict"),
            "isValidThinkingLevel({level:?})"
        );
    }
}

/// The recorded extension flags, as the port's record.
fn extension_flags(fixture: &Value, key: &str) -> Option<Vec<ExtensionFlag>> {
    let flags = fixture["extensionFlags"].get(key)?.as_array()?;
    let recorded: Vec<ExtensionFlag> = flags
        .iter()
        .map(|flag| ExtensionFlag {
            name: flag["name"].as_str().expect("a name").to_owned(),
            description: text(flag, "description"),
            kind: match flag["type"].as_str().expect("a type") {
                "boolean" => ExtensionFlagKind::Boolean,
                "string" => ExtensionFlagKind::String,
                other => panic!("unknown flag type {other}"),
            },
            extension_path: flag["extensionPath"].as_str().expect("a path").to_owned(),
        })
        .collect();
    Some(recorded)
}

#[test]
fn the_help_page_is_the_recorded_text() {
    let fixture = fixture();
    let config = ArgsConfig::defaults();
    let cases = [
        ("none", "none", ColorSupport::None),
        ("three", "three", ColorSupport::None),
        ("colored", "none", ColorSupport::Ansi),
        ("coloredThree", "three", ColorSupport::Ansi),
    ];
    for (recorded_key, flags_key, color) in cases {
        let flags = extension_flags(&fixture, flags_key);
        let expected = fixture["help"][recorded_key]
            .as_str()
            .expect("the fixture records the page");
        let actual = render_help(flags.as_deref(), &config, color);
        assert_eq!(actual, expected, "help.{recorded_key}");
    }
}

#[test]
fn the_recorded_page_names_the_configured_app() {
    // A renamed app is the one input the page takes, so a second configuration proves the markers are
    // substituted rather than baked in: the recorded page is `dpi`'s.
    let fixture = fixture();
    let mut config = ArgsConfig::defaults();
    config.app_name = "tau".to_owned();
    config.config_dir_name = ".tau".to_owned();
    config.env_agent_dir = "TAU_CODING_AGENT_DIR".to_owned();
    config.env_session_dir = "TAU_CODING_AGENT_SESSION_DIR".to_owned();
    let page = render_help(None, &config, ColorSupport::None);
    assert!(page.starts_with("tau - AI coding assistant"));
    assert!(page.contains("  tau [options] [--] [@files...] [messages...]"));
    assert!(page.contains("  tau --export ~/.tau/agent/sessions/--path--/session.jsonl"));
    assert!(page.contains("  TAU_CODING_AGENT_DIR"));
    assert!(!page.contains("DPI_CODING_AGENT_DIR"));

    // And the `dpi` page it differs from is the recorded one.
    let recorded = fixture["help"]["none"].as_str().expect("the page");
    assert_eq!(
        render_help(None, &ArgsConfig::defaults(), ColorSupport::None),
        recorded
    );
}

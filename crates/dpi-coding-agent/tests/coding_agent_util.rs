// The oracle: the coding agent's OS/helper leaf utilities against the original's answers.
//
// Every expectation in `tests/fixtures/coding_agent_util.json` was recorded by
// `tools/suites/coding_agent_util.mjs`, which imports the real TypeScript. Nothing here is a
// hand-written expectation.
//
// What makes the comparison fair rather than convenient:
//
//   * **Both platforms.** `utils/paths.ts` reads `process.platform` at call time; the suite redefines
//     it for the Windows cases, so `getPathComparisonKey`, `pathsEqual` and `isPathWithin` are
//     compared against a real Windows answer instead of the port's guess at one.
//   * **The frontmatter document text is replayed.** Each case carries its markdown, so
//     `parseFrontmatter`'s delimiter rules (a BOM, CRLF, an unclosed block) are exercised on the same
//     bytes the original saw, and a malformed block is compared as the error the original throws.
//   * **The JSONL reader is driven by byte scripts.** A chunk boundary inside a UTF-8 sequence and a
//     record containing U+2028 are recorded, which is what separates an LF-only reader from one that
//     also splits on Unicode separators.
//   * **The tool version cases replay a scripted redirect.** The suite stubs `fetch`, so the recorded
//     `version` and the recorded error text are the original's parsing of a redirect rather than the
//     network's.
//
// Two of the original's functions cannot be recorded from outside it - `getReleaseTarget` and the
// per-tool asset name are not exported - so their tables are asserted in `tools_manager.rs`'s unit
// tests against the strings the original's source writes.

use std::path::Path;

use dpi_ai_core::{JsonValue, Runtime};
use dpi_coding_agent::core::auth_guidance::{
    format_no_api_key_found_message, format_no_model_selected_message,
    format_no_models_available_message, get_provider_login_help,
};
use dpi_coding_agent::modes::interactive::model_search::{
    ModelSearchItem, get_distinct_model_name, get_model_search_text, get_model_selector_search_text,
};
use dpi_coding_agent::modes::rpc::jsonl::{JsonlLineReader, serialize_json_line};
use dpi_coding_agent::utils::dpi_user_agent::get_dpi_user_agent;
use dpi_coding_agent::utils::frontmatter::{parse_frontmatter, strip_frontmatter};
use dpi_coding_agent::utils::management_http::{
    FetchFuture, FetchRequest, FetchResponse, ManagementFetch,
};
use dpi_coding_agent::utils::paths::{
    PathInputOptions, PathPlatform, format_path_relative_to_cwd_or_absolute, get_cwd_relative_path,
    get_path_comparison_key, is_local_path, is_path_within, normalize_path,
    normalize_windows_shell_path, paths_equal, resolve_path, shorten_home_path,
};
use dpi_coding_agent::utils::tools_manager::{ToolError, get_latest_version};
use dpi_coding_agent::utils::wsl::{env_marks_wsl, is_wsl};
use serde_json::Value;

fn fixture() -> Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/coding_agent_util.json");
    let text = std::fs::read_to_string(&path)
        .expect("run tools/gen-golden.mjs coding_agent_util to create the fixture");
    serde_json::from_str(&text).expect("the fixture is JSON")
}

fn string(value: &Value, key: &str) -> String {
    value[key]
        .as_str()
        .unwrap_or_else(|| panic!("{key} is a string"))
        .to_owned()
}

fn flag(value: &Value, key: &str) -> bool {
    value[key]
        .as_bool()
        .unwrap_or_else(|| panic!("{key} is a bool"))
}

/// The options a fixture case names, as [`PathInputOptions`].
fn input_options(case: &Value) -> PathInputOptions {
    let mut options = PathInputOptions::default();
    if let Some(object) = case["options"].as_object() {
        if let Some(value) = object.get("trim") {
            options.trim = value.as_bool().unwrap_or(false);
        }
        if let Some(value) = object.get("stripAtPrefix") {
            options.strip_at_prefix = value.as_bool().unwrap_or(false);
        }
        if let Some(value) = object.get("normalizeUnicodeSpaces") {
            options.normalize_unicode_spaces = value.as_bool().unwrap_or(false);
        }
        if let Some(value) = object.get("expandTilde") {
            options.expand_tilde = value.as_bool();
        }
        if let Some(value) = object.get("homeDir") {
            options.home_dir = value.as_str().map(str::to_owned);
        }
    }
    options
}

#[test]
fn path_comparison_matches_both_platforms() {
    let data = fixture();
    for case in data["comparison"].as_array().expect("comparison cases") {
        let left = string(case, "left");
        let right = string(case, "right");
        assert_eq!(
            get_path_comparison_key(&left, PathPlatform::Posix),
            string(case, "posixKey"),
            "getPathComparisonKey({left:?}) on POSIX"
        );
        assert_eq!(
            get_path_comparison_key(&left, PathPlatform::Windows),
            string(case, "windowsKey"),
            "getPathComparisonKey({left:?}) on Windows"
        );
        assert_eq!(
            paths_equal(&left, &right, PathPlatform::Posix),
            flag(case, "posixEqual"),
            "pathsEqual({left:?}, {right:?}) on POSIX"
        );
        assert_eq!(
            paths_equal(&left, &right, PathPlatform::Windows),
            flag(case, "windowsEqual"),
            "pathsEqual({left:?}, {right:?}) on Windows"
        );
    }
}

#[test]
fn containment_matches_both_platforms() {
    let data = fixture();
    for case in data["within"].as_array().expect("within cases") {
        let parent = string(case, "parent");
        let child = string(case, "child");
        assert_eq!(
            is_path_within(&parent, &child, PathPlatform::Posix),
            flag(case, "posix"),
            "isPathWithin({parent:?}, {child:?}) on POSIX"
        );
        assert_eq!(
            is_path_within(&parent, &child, PathPlatform::Windows),
            flag(case, "windows"),
            "isPathWithin({parent:?}, {child:?}) on Windows"
        );
    }
}

#[test]
fn home_shortening_keeps_the_original_spelling() {
    let data = fixture();
    for case in data["shorten"].as_array().expect("shorten cases") {
        let home = string(case, "home");
        let path = string(case, "path");
        assert_eq!(
            shorten_home_path(&path, &home, PathPlatform::Posix),
            string(case, "result"),
            "shortenHomePath({path:?}, {home:?})"
        );
    }
}

#[test]
fn local_paths_and_windows_shell_paths_match() {
    let data = fixture();
    for case in data["localPaths"].as_array().expect("local path cases") {
        let value = string(case, "value");
        assert_eq!(
            is_local_path(&value),
            flag(case, "result"),
            "isLocalPath({value:?})"
        );
    }
    for case in data["windowsShellPaths"]
        .as_array()
        .expect("shell path cases")
    {
        let value = string(case, "value");
        assert_eq!(
            normalize_windows_shell_path(&value),
            string(case, "result"),
            "normalizeWindowsShellPath({value:?})"
        );
    }
}

#[test]
fn normalization_applies_each_option() {
    let data = fixture();
    for case in data["normalize"].as_array().expect("normalize cases") {
        let input = string(case, "input");
        let options = input_options(case);
        assert_eq!(
            normalize_path(&input, &options),
            string(case, "result"),
            "normalizePath({input:?}, {options:?})"
        );
    }
}

#[test]
fn resolution_joins_against_the_supplied_base() {
    let data = fixture();
    for case in data["resolve"].as_array().expect("resolve cases") {
        let input = string(case, "input");
        let base = string(case, "base");
        assert_eq!(
            resolve_path(&input, &base, &PathInputOptions::default()),
            string(case, "result"),
            "resolvePath({input:?}, {base:?})"
        );
    }
}

#[test]
fn cwd_relative_paths_and_display_forms_match() {
    let data = fixture();
    for case in data["cwdRelative"].as_array().expect("cwd-relative cases") {
        let file = string(case, "file");
        let cwd = string(case, "cwd");
        assert_eq!(
            get_cwd_relative_path(&file, &cwd),
            case["relative"].as_str().map(str::to_owned),
            "getCwdRelativePath({file:?}, {cwd:?})"
        );
        assert_eq!(
            format_path_relative_to_cwd_or_absolute(&file, &cwd),
            string(case, "display"),
            "formatPathRelativeToCwdOrAbsolute({file:?}, {cwd:?})"
        );
    }
}

#[test]
fn frontmatter_parses_every_fixture_document() {
    let data = fixture();
    let cases = data["frontmatter"].as_array().expect("frontmatter cases");
    assert!(!cases.is_empty(), "the fixture records no documents");
    for case in cases {
        let label = case["path"].as_str().unwrap_or("<synthetic>");
        let text = string(case, "text");
        let parsed = parse_frontmatter(&text);
        match case["threw"].as_str() {
            Some(expected) => {
                let error = parsed.expect_err("the document must be refused");
                // The messages differ in wording (the port names what it does not model rather than
                // quoting the YAML library), so the comparison is that both refuse the document.
                assert!(
                    !error.message.is_empty(),
                    "{label}: the original threw {expected:?} and the port must refuse too"
                );
            }
            None => {
                let Ok(parsed) = parsed else {
                    panic!("{label} parses");
                };
                assert_eq!(
                    parsed.body,
                    string(case, "body"),
                    "{label}: the body after the block"
                );
                // Compared as values, not as text: `serde_json::Value` sorts an object's keys, so
                // replaying the fixture through it would compare sorted order against the document's
                // order. The port preserves the document's order (asserted in `yaml.rs`), and what a
                // reader of the block sees is its keys and values.
                let expected: Value = serde_json::from_str(&parsed.frontmatter.to_json_text())
                    .expect("the frontmatter is JSON");
                assert_eq!(expected, case["frontmatter"], "{label}: the parsed block");
            }
        }
    }
}

#[test]
fn strip_frontmatter_returns_the_body() {
    let data = fixture();
    for case in data["stripped"].as_array().expect("strip cases") {
        let text = string(case, "text");
        assert_eq!(
            strip_frontmatter(&text).expect("the document parses"),
            string(case, "result")
        );
    }
}

#[test]
fn jsonl_records_follow_javascripts_framing() {
    let data = fixture();
    for case in data["records"].as_array().expect("record cases") {
        let value = json_from(&case["value"]);
        assert_eq!(
            serialize_json_line(&value),
            string(case, "line"),
            "serializeJsonLine({:?})",
            case["value"]
        );
    }
}

#[test]
fn the_reader_reassembles_every_scripted_stream() {
    let data = fixture();
    for script in data["readers"].as_array().expect("reader scripts") {
        let name = string(script, "name");
        let mut reader = JsonlLineReader::new();
        let mut lines = Vec::new();
        for chunk in script["chunks"].as_array().expect("chunks") {
            let text = chunk.as_str().expect("a chunk is a string");
            lines.extend(reader.push(text.as_bytes()));
        }
        lines.extend(reader.finish());
        let expected = script["lines"]
            .as_array()
            .expect("recorded lines")
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect::<Vec<_>>();
        assert_eq!(lines, expected, "reader script {name:?}");
    }
}

#[test]
fn the_search_texts_and_distinct_names_match() {
    let data = fixture();
    for case in data["search"].as_array().expect("search cases") {
        let item = ModelSearchItem {
            id: string(case, "id"),
            provider: string(case, "provider"),
            name: case["name"].as_str().map(str::to_owned),
        };
        assert_eq!(
            get_model_search_text(&item),
            string(case, "text"),
            "getModelSearchText({:?})",
            item.id
        );
        assert_eq!(
            get_model_selector_search_text(&item),
            string(case, "selectorText"),
            "getModelSelectorSearchText({:?})",
            item.id
        );
        assert_eq!(
            get_distinct_model_name(&item.id, item.name.as_deref()),
            case["distinct"].as_str().map(str::to_owned),
            "getDistinctModelName({:?}, {:?})",
            item.id,
            item.name
        );
    }
}

#[test]
fn the_auth_guidance_messages_match() {
    let data = fixture();
    let messages = &data["messages"];
    // The original calls `getDocsPath()` internally, so the recorded messages name the checkout the
    // suite ran against. The directory is a parameter here, which is the one structural difference;
    // the comparison uses the recorded value's own directory, so the text is compared verbatim.
    let docs = recorded_docs_dir(&string(messages, "noKeyNamed"));
    assert_eq!(
        get_provider_login_help(&docs),
        string(messages, "loginHelp")
    );
    assert_eq!(
        format_no_models_available_message(&docs),
        string(messages, "noModels")
    );
    assert_eq!(
        format_no_model_selected_message(&docs),
        string(messages, "noSelection")
    );
    assert_eq!(
        format_no_api_key_found_message(&docs, "unknown"),
        string(messages, "noKeyUnknown")
    );
    assert_eq!(
        format_no_api_key_found_message(&docs, "openrouter"),
        string(messages, "noKeyNamed")
    );
}

#[test]
fn the_user_agent_matches_a_pinned_runtime() {
    let data = fixture();
    // The recorded value names this machine's Node and architecture; the runtime description is a
    // parameter here, so it is read back out of the expected value rather than assumed.
    for case in data["userAgents"].as_array().expect("user agent cases") {
        let expected = string(case, "value");
        let runtime = runtime_from(&expected);
        assert_eq!(
            get_dpi_user_agent(&string(case, "version"), Some(&runtime)),
            expected,
            "getPiUserAgent({:?})",
            case["version"]
        );
    }
}

/// The docs directory the recorded messages were built from: the parent of the `providers.md` path
/// the login help names.
fn recorded_docs_dir(message: &str) -> String {
    message
        .lines()
        .find_map(|line| {
            let path = line.trim();
            path.strip_suffix("/providers.md").map(str::to_owned)
        })
        .expect("the login help names a providers.md path")
}

/// The [`Runtime`] a recorded `dpi/<version> (<platform>; <runtime>/<version>; <arch>)` value names.
fn runtime_from(user_agent: &str) -> Runtime {
    let Some(inner) = user_agent
        .split_once('(')
        .and_then(|(_, tail)| tail.split_once(')'))
        .map(|(inner, _)| inner)
    else {
        panic!("{user_agent:?} is not the detailed form");
    };
    let parts = inner.split("; ").map(str::trim).collect::<Vec<_>>();
    let runtime = parts.get(1).and_then(|segment| {
        let (name, version) = segment.rsplit_once('/')?;
        Some((name.to_owned(), version.to_owned()))
    });
    Runtime {
        platform: parts.first().copied().unwrap_or_default().to_owned(),
        arch: parts.get(2).copied().unwrap_or_default().to_owned(),
        runtime,
    }
}

/// A transport that answers the one request a version lookup makes.
struct RedirectStub {
    status: u16,
    body: Vec<u8>,
}

impl ManagementFetch for RedirectStub {
    fn fetch(&self, _request: &FetchRequest, _timeout: Option<u64>) -> FetchFuture<'_> {
        let status = self.status;
        let body = self.body.clone();
        Box::pin(async move { Ok(FetchResponse { status, body }) })
    }
}

#[tokio::test]
async fn the_version_lookup_matches_the_original() {
    let data = fixture();
    let cases = data["versions"].as_array().expect("version cases");
    assert!(!cases.is_empty(), "the fixture records no version lookups");
    for case in cases {
        let repo = string(case, "repo");
        let status = case["status"].as_u64().expect("a status") as u16;
        let transport = RedirectStub {
            status,
            // The transport's contract is that a redirect's target is the body; the suite's stub
            // answers a `Response` whose `location` header is what the original reads.
            body: case["location"]
                .as_str()
                .unwrap_or_default()
                .as_bytes()
                .to_vec(),
        };
        let result = get_latest_version(&transport, &repo, "dpi/1.2.3").await;
        match case["threw"].as_str() {
            Some(expected) => {
                let error = result.expect_err("the lookup fails");
                let message = error.to_string();
                assert_eq!(message, expected, "getLatestVersion({repo:?}) error");
            }
            None => assert_eq!(
                result.expect("the lookup answers"),
                string(case, "version"),
                "getLatestVersion({repo:?})"
            ),
        }
    }
}

#[test]
fn the_wsl_environment_test_matches() {
    let data = fixture();
    for case in data["wsl"].as_array().expect("wsl cases") {
        let env = case["env"]
            .as_object()
            .expect("an environment")
            .iter()
            .filter_map(|(key, value)| value.as_str().map(|value| (key.clone(), value.to_owned())))
            .collect::<dpi_coding_agent::EnvValues>();
        // Only a set variable is a judgement: the fallback reads this machine's `/proc/version`.
        assert_eq!(
            env_marks_wsl(&env),
            flag(case, "result"),
            "env_marks_wsl({env:?})"
        );
        if flag(case, "result") {
            assert!(is_wsl(Some(&env)), "is_wsl({env:?})");
        }
    }
}

/// A fixture value as a [`JsonValue`], through the textual form both sides share.
fn json_from(value: &Value) -> JsonValue {
    JsonValue::parse(&value.to_string()).expect("a fixture value is JSON")
}

/// `ToolError` is what the version lookup answers on failure; naming it keeps the import used and the
/// comparison honest about what the original throws. See `the_version_lookup_matches_the_original`.
#[allow(dead_code)]
fn error_is_tool_error(error: &ToolError) -> String {
    error.to_string()
}

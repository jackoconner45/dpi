// The oracle: the coding agent's leaf utilities against the original's answers.
//
// Every expectation in `tests/fixtures/coding_agent_leaf.json` was recorded by
// `tools/suites/coding_agent_leaf.mjs`, which imports the real TypeScript. Nothing here is a
// hand-written expectation.
//
// What makes the comparison fair rather than convenient:
//
//   * The ANSI converter is compared on its whole output string, so a span boundary, an attribute
//     order or an escaped character that differs is a failure.
//   * The entity decoder is compared at every index of every input, which is what covers the
//     "how far does the reference extend" half of the contract.
//   * The changelog cases carry their file *text*; the test writes the same text to a temporary file,
//     so `parseChangelog`'s file reading is exercised rather than bypassed, and the absent-file case
//     is part of the fixture.
//   * `parseGitUrl` is compared field by field against the original's object (the original carries a
//     `type: "git"` tag that the port's `GitSource` type itself is).
//
// Two fixture members are deliberately not compared because they have no counterpart: the version
// check's network functions are not ported (see `version_check.rs`), and `decodeHtmlEntity`'s
// surrogate case would produce a lone surrogate, which Rust cannot represent - the suite records
// `null` there and the port returns `None` for the same input.

use std::path::{Path, PathBuf};

use dpi_coding_agent::core::bug_report::{
    BugReportBundle, bug_report_archive_file_name, bug_report_files, is_sensitive_key,
    redact_json_value, redact_url,
};
use dpi_coding_agent::core::export_html::ansi_to_html::{
    ansi_lines_to_html, ansi_to_html, strip_ansi_escapes,
};
use dpi_coding_agent::core::http_dispatcher::{
    format_http_idle_timeout_ms, parse_http_idle_timeout_ms,
};
use dpi_coding_agent::utils::changelog::{
    ChangelogEntry, compare_versions, get_new_entries, normalize_changelog_links, parse_changelog,
};
use dpi_coding_agent::utils::git::{GitSource, parse_git_url};
use dpi_coding_agent::utils::html::{decode_html_entity, decode_html_entity_at};
use dpi_coding_agent::utils::management_http::{
    FetchError, FetchFuture, FetchRequest, FetchResponse, FetchRetryOptions, ManagementFetch,
    fetch_with_retry,
};
use dpi_coding_agent::utils::syntax_highlight::{HighlightTheme, render_html};
use dpi_coding_agent::utils::version_check::{
    VersionCheckCause, VersionCheckError, compare_package_versions, format_version_check_error,
    is_newer_package_version,
};
use serde_json::Value;

/// The marker the suite uses for a string that is not well-formed UTF-16.
const LONE_SURROGATE: &str = "<lone-surrogate>";

fn fixture() -> Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/coding_agent_leaf.json");
    let text = std::fs::read_to_string(&path)
        .expect("run tools/gen-golden.mjs coding_agent_leaf to create the fixture");
    serde_json::from_str(&text).expect("the fixture is JSON")
}

/// A scratch directory for the changelog files this test writes.
fn scratch_dir() -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("coding-agent-leaf");
    std::fs::create_dir_all(&dir).expect("the target tmpdir is writable");
    dir
}

#[test]
fn ansi_text_converts_like_the_original() {
    let data = fixture();
    let cases = data["ansi"].as_array().expect("ansi cases");
    for case in cases {
        let input = case["input"].as_str().expect("input");
        assert_eq!(
            ansi_to_html(input),
            case["html"].as_str().expect("html"),
            "ansiToHtml({input:?})"
        );
        assert_eq!(
            strip_ansi_escapes(input),
            case["stripped"].as_str().expect("stripped"),
            "stripAnsiEscapes({input:?})"
        );
    }
}

#[test]
fn ansi_lines_wrap_each_line_and_mark_an_empty_one() {
    let data = fixture();
    let cases = data["ansiLines"].as_array().expect("ansi line cases");
    let inputs: [&[&str]; 2] = [&[], &["", "plain", "\u{1b}[31mred\u{1b}[0m"]];
    assert_eq!(cases.len(), inputs.len());
    for (case, input) in cases.iter().zip(inputs) {
        assert_eq!(
            ansi_lines_to_html(input),
            case.as_str().expect("rendered lines"),
            "ansiLinesToHtml({input:?})"
        );
    }
}

#[test]
fn entities_decode_like_the_original() {
    let data = fixture();
    for case in data["html"]["entities"].as_array().expect("entity cases") {
        let entity = case["entity"].as_str().expect("entity");
        // A lone surrogate is the one documented deviation: `String.fromCodePoint(0xD800)` produces
        // a UTF-16 string Rust cannot represent, so the port answers `None`. The suite records the
        // original's answer as this marker because the value cannot be written as JSON.
        let expected = match case["decoded"].as_str() {
            Some(LONE_SURROGATE) => None,
            other => other.map(str::to_owned),
        };
        assert_eq!(
            decode_html_entity(entity),
            expected,
            "decodeHtmlEntity({entity:?})"
        );
    }
}

#[test]
fn an_entity_at_an_index_decodes_like_the_original() {
    let data = fixture();
    for case in data["html"]["at"].as_array().expect("indexed cases") {
        let input = case["input"].as_str().expect("input");
        let results = case["results"].as_array().expect("results");
        assert_eq!(results.len(), input.len(), "one result per index");
        for (index, expected) in results.iter().enumerate() {
            let decoded = decode_html_entity_at(input, index);
            match expected {
                Value::Null => assert_eq!(decoded, None, "decodeHtmlEntityAt({input:?}, {index})"),
                value => {
                    let decoded = decoded.unwrap_or_else(|| {
                        panic!("decodeHtmlEntityAt({input:?}, {index}) should decode")
                    });
                    assert_eq!(decoded.text, value["text"].as_str().expect("text"));
                    assert_eq!(
                        decoded.length,
                        value["length"].as_u64().expect("length") as usize
                    );
                }
            }
        }
    }
}

#[test]
fn changelog_entries_parse_like_the_original() {
    let data = fixture();
    let dir = scratch_dir();
    for (index, case) in data["changelog"]["parse"]
        .as_array()
        .expect("parse cases")
        .iter()
        .enumerate()
    {
        let path = dir.join(format!("changelog-{index}.md"));
        match case["text"].as_str() {
            Some(text) => std::fs::write(&path, text).expect("the scratch file is writable"),
            None => {
                // The absent-file case: the path must not exist.
                let _ = std::fs::remove_file(&path);
            }
        }
        let entries: Vec<Value> = parse_changelog(&path)
            .iter()
            .map(|entry| {
                serde_json::json!({
                    "major": entry.major,
                    "minor": entry.minor,
                    "patch": entry.patch,
                    "content": entry.content,
                })
            })
            .collect();
        assert_eq!(
            Value::Array(entries),
            case["entries"],
            "parseChangelog for {:?}",
            case["text"]
        );
    }
}

#[test]
fn changelog_links_are_rewritten_like_the_original() {
    let data = fixture();
    for case in data["changelog"]["links"].as_array().expect("link cases") {
        let markdown = case["markdown"].as_str().expect("markdown");
        let version = case["version"].as_str().expect("version");
        assert_eq!(
            normalize_changelog_links(markdown, version),
            case["result"].as_str().expect("result"),
            "normalizeChangelogLinks({markdown:?}, {version:?})"
        );
    }
}

/// A changelog entry from the fixture's `{major, minor, patch}` shape.
fn entry_from(value: &Value) -> ChangelogEntry {
    ChangelogEntry {
        major: u32::try_from(value["major"].as_u64().expect("major")).expect("major fits"),
        minor: u32::try_from(value["minor"].as_u64().expect("minor")).expect("minor fits"),
        patch: u32::try_from(value["patch"].as_u64().expect("patch")).expect("patch fits"),
        content: String::new(),
    }
}

#[test]
fn changelog_versions_compare_like_the_original() {
    let data = fixture();
    for case in data["changelog"]["compare"]
        .as_array()
        .expect("compare cases")
    {
        assert_eq!(
            compare_versions(&entry_from(&case["left"]), &entry_from(&case["right"])),
            case["result"].as_i64().expect("result"),
            "compareVersions({}, {})",
            case["left"],
            case["right"]
        );
    }
}

#[test]
fn new_entries_are_filtered_like_the_original() {
    let data = fixture();
    let dir = scratch_dir();
    for (index, case) in data["changelog"]["newEntries"]
        .as_array()
        .expect("new entry cases")
        .iter()
        .enumerate()
    {
        let path = dir.join(format!("new-entries-{index}.md"));
        std::fs::write(&path, case["text"].as_str().expect("text"))
            .expect("the scratch file is writable");
        let entries = parse_changelog(&path);
        let last_version = case["lastVersion"].as_str().expect("lastVersion");
        let actual = get_new_entries(&entries, last_version).map(|newer| {
            Value::Array(
                newer
                    .iter()
                    .map(|entry| Value::String(entry.version()))
                    .collect(),
            )
        });
        let expected = match &case["result"] {
            Value::Null => None,
            value => Some(value.clone()),
        };
        assert_eq!(actual, expected, "getNewEntries(_, {last_version:?})");
    }
}

#[test]
fn package_versions_compare_like_the_original() {
    let data = fixture();
    for case in data["versions"]["compare"]
        .as_array()
        .expect("version compare cases")
    {
        let left = case["left"].as_str().expect("left");
        let right = case["right"].as_str().expect("right");
        assert_eq!(
            compare_package_versions(left, right),
            case["result"].as_i64().map(|value| value as i32),
            "comparePackageVersions({left:?}, {right:?})"
        );
    }
    for case in data["versions"]["newer"].as_array().expect("newer cases") {
        let candidate = case["candidate"].as_str().expect("candidate");
        let current = case["current"].as_str().expect("current");
        assert_eq!(
            is_newer_package_version(candidate, current),
            case["result"].as_bool().expect("result"),
            "isNewerPackageVersion({candidate:?}, {current:?})"
        );
    }
}

#[test]
fn version_check_error_text_matches_the_original() {
    let data = fixture();
    for case in data["versions"]["errorText"]
        .as_array()
        .expect("error cases")
    {
        let causes = case["causes"]
            .as_array()
            .map(|causes| {
                causes
                    .iter()
                    .map(|cause| VersionCheckCause {
                        code: cause["code"].as_str().map(str::to_owned),
                        message: cause["message"].as_str().map(str::to_owned),
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let error = VersionCheckError {
            message: case["message"].as_str().expect("message").to_owned(),
            causes,
        };
        assert_eq!(
            format_version_check_error(&error),
            case["result"].as_str().expect("result"),
            "formatVersionCheckError({error:?})"
        );
    }
}

#[test]
fn credentials_are_redacted_like_the_original() {
    let data = fixture();
    for case in data["bugReport"]["redactUrls"]
        .as_array()
        .expect("url cases")
    {
        let input = case["input"].as_str().expect("input");
        assert_eq!(
            redact_url(input),
            case["result"].as_str().expect("result"),
            "redactUrl({input:?})"
        );
    }
    for case in data["bugReport"]["redactJson"]
        .as_array()
        .expect("json cases")
    {
        let input = case["input"].as_str().expect("input");
        let value = dpi_ai_core::JsonValue::parse(input).expect("the fixture input is JSON");
        assert_eq!(
            redact_json_value(&value).to_json_text(),
            case["result"].as_str().expect("result"),
            "redactJsonValue({input})"
        );
    }
    // The fixture's own keys, spelled as a settings document spells them.
    for key in [
        "apiKey",
        "api_key",
        "api-key",
        "OPENAI_API_KEY",
        "x-api-key-header",
    ] {
        assert!(is_sensitive_key(key), "{key} is sensitive");
    }
    assert!(!is_sensitive_key("baseUrl"));
}

#[test]
fn a_report_bundles_the_files_the_original_bundles() {
    let data = fixture();
    for case in data["bugReport"]["files"].as_array().expect("bundle cases") {
        let optional = |key: &str| case[key].as_str().map(str::to_owned);
        let actual = BugReportBundle {
            metadata: dpi_ai_core::JsonValue::parse(
                case["metadataText"].as_str().expect("metadataText"),
            )
            .expect("metadata is JSON"),
            diagnostics: dpi_ai_core::JsonValue::parse(
                case["diagnosticsText"].as_str().expect("diagnosticsText"),
            )
            .expect("diagnostics is JSON"),
            session_jsonl: optional("sessionJsonl"),
            summary: optional("summary"),
        };
        let actual_files = bug_report_files(&actual);
        let expected = case["files"].as_array().expect("files");
        assert_eq!(
            actual_files.len(),
            expected.len(),
            "file count for {}",
            case["metadataText"]
        );
        for (actual, expected) in actual_files.iter().zip(expected) {
            assert_eq!(actual.name, expected["name"].as_str().expect("name"));
            assert_eq!(
                actual.content_type,
                expected["contentType"].as_str().expect("contentType")
            );
            assert_eq!(actual.data, expected["data"].as_str().expect("data"));
        }
    }
    for case in data["bugReport"]["archiveNames"]
        .as_array()
        .expect("archive name cases")
    {
        assert_eq!(
            bug_report_archive_file_name(case["id"].as_str().expect("id")),
            case["result"].as_str().expect("result")
        );
    }
}

#[test]
fn the_idle_timeout_setting_reads_and_renders_like_the_original() {
    let data = fixture();
    for case in data["httpDispatcher"]["parse"]
        .as_array()
        .expect("parse cases")
    {
        let input = dpi_ai_core::JsonValue::parse(&case["input"].to_string()).expect("JSON input");
        assert_eq!(
            parse_http_idle_timeout_ms(&input),
            case["result"].as_f64(),
            "parseHttpIdleTimeoutMs({})",
            case["input"]
        );
    }
    for case in data["httpDispatcher"]["format"]
        .as_array()
        .expect("format cases")
    {
        let input = case["input"].as_f64().expect("input");
        assert_eq!(
            format_http_idle_timeout_ms(input),
            case["result"].as_str().expect("result"),
            "formatHttpIdleTimeoutMs({input})"
        );
    }
}

/// The formatter one recorded theme label stands for: `[label]text[/label]`.
fn bracketed(label: &str) -> impl Fn(&str) -> String + Send + Sync + 'static {
    let label = label.to_owned();
    move |text| format!("[{label}]{text}[/{label}]")
}

#[test]
fn highlighted_html_is_themed_like_the_original() {
    let data = fixture();
    for case in data["syntaxHighlight"].as_array().expect("highlight cases") {
        let spec = &case["spec"];
        let mut theme = HighlightTheme::new();
        for (scope, label) in spec["scopes"].as_object().expect("scopes") {
            theme = theme.with(scope, bracketed(label.as_str().expect("label")));
        }
        if let Some(label) = spec["default"].as_str() {
            theme = theme.with_default(bracketed(label));
        }
        let html = case["html"].as_str().expect("html");
        assert_eq!(
            render_html(html, &theme),
            case["result"].as_str().expect("result"),
            "renderHighlightedHtml({html:?})"
        );
    }
}

/// A transport that always answers with `status`, counting how often it was asked.
struct StatusOnly {
    status: u16,
    calls: std::cell::Cell<u32>,
}

impl ManagementFetch for StatusOnly {
    fn fetch(&self, _request: &FetchRequest, _timeout: Option<u64>) -> FetchFuture<'_> {
        self.calls.set(self.calls.get() + 1);
        let status = self.status;
        Box::pin(async move {
            Ok(FetchResponse {
                status,
                body: Vec::new(),
            })
        })
    }
}

/// A transport whose every attempt fails.
struct AlwaysFailing {
    calls: std::cell::Cell<u32>,
}

impl ManagementFetch for AlwaysFailing {
    fn fetch(&self, _request: &FetchRequest, _timeout: Option<u64>) -> FetchFuture<'_> {
        self.calls.set(self.calls.get() + 1);
        Box::pin(async { Err(FetchError::Transport("connection reset".to_owned())) })
    }
}

fn retry_request() -> FetchRequest {
    FetchRequest {
        url: "https://example.com".to_owned(),
        headers: Vec::new(),
    }
}

/// The policy for one recorded `maxRetries` value, which the fixture stores as its decimal text.
fn options_for(retries: Option<&str>) -> FetchRetryOptions {
    FetchRetryOptions {
        max_retries: retries.map(|text| match text {
            "NaN" => f64::NAN,
            "Infinity" => f64::INFINITY,
            other => other
                .parse::<f64>()
                .expect("a recorded retry count is a number"),
        }),
        ..FetchRetryOptions::default()
    }
}

#[tokio::test]
async fn the_retry_policy_attempts_what_the_original_attempts() {
    let data = fixture();
    let cases = &data["managementHttp"];

    for case in cases["retryable"].as_array().expect("status cases") {
        let status = u16::try_from(case["status"].as_u64().expect("status")).expect("a status");
        let transport = StatusOnly {
            status,
            calls: std::cell::Cell::new(0),
        };
        let options = FetchRetryOptions {
            max_retries: Some(1.0),
            ..FetchRetryOptions::default()
        };
        fetch_with_retry(&transport, &retry_request(), &options, None)
            .await
            .expect("a status is an answer");
        assert_eq!(
            transport.calls.get(),
            u32::try_from(case["calls"].as_u64().expect("calls")).expect("a count"),
            "attempts for status {status}"
        );
    }

    for case in cases["retryCounts"].as_array().expect("retry count cases") {
        let transport = StatusOnly {
            status: 500,
            calls: std::cell::Cell::new(0),
        };
        let options = options_for(case["maxRetries"].as_str());
        fetch_with_retry(&transport, &retry_request(), &options, None)
            .await
            .expect("a status is an answer");
        assert_eq!(
            transport.calls.get(),
            u32::try_from(case["calls"].as_u64().expect("calls")).expect("a count"),
            "attempts for maxRetries {:?}",
            case["maxRetries"]
        );
    }

    for case in cases["transportFailureCounts"]
        .as_array()
        .expect("failure cases")
    {
        let transport = AlwaysFailing {
            calls: std::cell::Cell::new(0),
        };
        let options = options_for(case["maxRetries"].as_str());
        let error = fetch_with_retry(&transport, &retry_request(), &options, None)
            .await
            .expect_err("every attempt failed");
        assert_eq!(error, FetchError::Transport("connection reset".to_owned()));
        assert_eq!(
            transport.calls.get(),
            u32::try_from(case["calls"].as_u64().expect("calls")).expect("a count"),
            "attempts for maxRetries {:?}",
            case["maxRetries"]
        );
    }
}

#[test]
fn git_urls_parse_like_the_original() {
    let data = fixture();
    for case in data["git"].as_array().expect("git cases") {
        let input = case["input"].as_str().expect("input");
        let expected = &case["result"];
        let actual = parse_git_url(input);
        match expected {
            Value::Null => assert_eq!(actual, None, "parseGitUrl({input:?})"),
            value => {
                let actual =
                    actual.unwrap_or_else(|| panic!("parseGitUrl({input:?}) should parse"));
                let expected = GitSource {
                    repo: value["repo"].as_str().expect("repo").to_owned(),
                    host: value["host"].as_str().expect("host").to_owned(),
                    path: value["path"].as_str().expect("path").to_owned(),
                    spec_ref: value["ref"].as_str().map(str::to_owned),
                    pinned: value["pinned"].as_bool().expect("pinned"),
                };
                assert_eq!(actual, expected, "parseGitUrl({input:?})");
            }
        }
    }
}

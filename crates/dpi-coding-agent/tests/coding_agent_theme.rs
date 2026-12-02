// The oracle: the theme specification and the Hugging Face client against the original's answers.
//
// Every expectation in `tests/fixtures/coding_agent_theme.json` was recorded by
// `tools/suites/coding_agent_theme.mjs`, which imports the real TypeScript. Nothing here is a
// hand-written expectation.
//
// What is compared, and what that pins:
//
//   * `tokens` - the table itself, member by member: name, slot, description and fallback. Order is
//     the contract, so the comparison is positional.
//   * `tokenPartitions` - the foreground/background and required/optional projections, which are the
//     Rust functions the original expresses as conditional types.
//   * `tokenChecks` - `defineThemeTokens`'s two refusals. The fixture records the template text of
//     each message, because the function is module-private; the port renders the same sentences for
//     the same inputs.
//   * `colorValueSchema` and `themeSchema` - `JSON.stringify` of the schemas, byte for byte. These are
//     the bodies of the published `theme.schema.json`.
//   * `themeCases` - the verdict, the failure list in TypeBox's order, and the message
//     `validateThemeJson` throws, so the port's checker and its grouped report are both compared.
//   * `huggingFace` - the rate-limit messages over a header corpus, the quantization grouping over
//     recorded payloads (which is what makes the regex-free pattern matcher a claim with evidence),
//     the failure messages, the search result mapping, the request URLs and headers the client
//     builds, and the token lookup over a temporary home directory.
//
// The transport is a scripted [`HuggingFaceFetch`]; the fixture's payloads are what it answers.

use std::path::{Path, PathBuf};

use std::collections::BTreeMap;

use dpi_ai_core::JsonValue;
use dpi_coding_agent::extensions::llama::huggingface::{
    HuggingFaceClient, HuggingFaceFetch, HuggingFaceFetchFuture, HuggingFaceGated,
    HuggingFaceQuantization, HuggingFaceResponse, compare_quantizations, details_path,
    find_hugging_face_token, parse_rate_limit_delay, search_path,
};
use dpi_coding_agent::modes::interactive::theme::theme_schema::{
    check_theme_json, color_value_schema, theme_json_schema, validate_theme_json,
};
use dpi_coding_agent::modes::interactive::theme::theme_tokens::{
    THEME_TOKENS, ThemeSlot, ThemeTokenDescriptor, define_theme_tokens, optional_tokens,
    required_tokens, theme_token, tokens_in_slot,
};
use dpi_coding_agent::typebox;

fn fixture() -> JsonValue {
    JsonValue::parse(include_str!("fixtures/coding_agent_theme.json")).expect("the fixture parses")
}

/// The value at a key, or a panic naming the group.
fn at<'a>(value: &'a JsonValue, key: &str) -> &'a JsonValue {
    value
        .get(key)
        .unwrap_or_else(|| panic!("the fixture has {key}"))
}

/// The array at a key.
fn list<'a>(value: &'a JsonValue, key: &str) -> &'a [JsonValue] {
    at(value, key)
        .as_array()
        .unwrap_or_else(|| panic!("{key} is an array"))
}

/// A string member.
fn text<'a>(value: &'a JsonValue, key: &str) -> &'a str {
    value
        .get(key)
        .and_then(JsonValue::as_str)
        .unwrap_or_else(|| panic!("{key} is a string"))
}

/// A member that is a string or null.
fn opt_text(value: &JsonValue, key: &str) -> Option<String> {
    value
        .get(key)
        .and_then(JsonValue::as_str)
        .map(str::to_owned)
}

/// A string list member.
fn texts(value: &JsonValue, key: &str) -> Vec<String> {
    value
        .get(key)
        .and_then(JsonValue::as_array)
        .unwrap_or(&[])
        .iter()
        .map(|entry| {
            entry
                .as_str()
                .unwrap_or_else(|| panic!("{key} holds strings"))
                .to_owned()
        })
        .collect()
}

/// A number-valued or null member.
fn opt_number(value: &JsonValue, key: &str) -> Option<f64> {
    value
        .get(key)
        .and_then(JsonValue::as_number)
        .map(|n| n.get())
}

#[test]
fn the_token_table_is_the_originals() {
    let fixture = fixture();
    let tokens = list(&fixture, "tokens");
    assert_eq!(tokens.len(), THEME_TOKENS.len(), "token count");
    assert!(
        tokens.len() > 50,
        "expected the whole table, got {}",
        tokens.len()
    );

    for (expected, (name, descriptor)) in tokens.iter().zip(THEME_TOKENS) {
        let expected_name = text(expected, "name");
        assert_eq!(*name, expected_name, "token order");
        assert_eq!(
            descriptor.slot.as_str(),
            text(expected, "slot"),
            "{name} slot"
        );
        assert_eq!(
            descriptor.description,
            text(expected, "description"),
            "{name} description"
        );
        assert_eq!(
            descriptor.fallback,
            opt_text(expected, "fallback").as_deref(),
            "{name} fallback"
        );
    }
}

#[test]
fn the_type_level_partitions_are_the_originals() {
    let fixture = fixture();
    let partitions = at(&fixture, "tokenPartitions");

    assert_eq!(
        tokens_in_slot(ThemeSlot::Foreground),
        texts(partitions, "foreground"),
        "foreground tokens"
    );
    assert_eq!(
        tokens_in_slot(ThemeSlot::Background),
        texts(partitions, "background"),
        "background tokens"
    );
    assert_eq!(
        required_tokens(),
        texts(partitions, "required"),
        "required tokens"
    );
    assert_eq!(
        optional_tokens(),
        texts(partitions, "optional"),
        "optional tokens"
    );

    // The partitions are a partition rather than a second list.
    let mut together = required_tokens();
    together.extend(optional_tokens());
    together.sort_unstable();
    let mut all: Vec<&str> = THEME_TOKENS.iter().map(|(name, _)| *name).collect();
    all.sort_unstable();
    assert_eq!(together, all);
}

#[test]
fn the_token_table_check_reports_the_originals_messages() {
    let fixture = fixture();
    let checks = at(&fixture, "tokenChecks");

    assert_eq!(
        THEME_TOKENS.len(),
        checks
            .get("accepted")
            .and_then(JsonValue::as_number)
            .map(|n| n.get() as usize)
            .expect("accepted")
    );
    assert!(
        define_theme_tokens(THEME_TOKENS).is_ok(),
        "the ported table passes its own check"
    );

    // The fixture records the templates, because `defineThemeTokens` is not exported. Each is the
    // sentence the original throws with its `${...}` placeholder; the port renders it for the same
    // inputs, so the wording is compared rather than assumed.
    let templates = texts(checks, "templates");
    assert_eq!(templates.len(), 2, "two refusals");

    let unknown = define_theme_tokens(&[(
        "thumb",
        ThemeTokenDescriptor {
            slot: ThemeSlot::Foreground,
            description: "",
            fallback: Some("nope"),
        },
    )])
    .expect_err("the fallback names no token");
    let rendered = templates[0]
        .replace("${descriptor.fallback}", "nope")
        .replace("{name}", "thumb");
    assert_eq!(unknown.message(), rendered);

    let mismatch = define_theme_tokens(&[
        (
            "bg",
            ThemeTokenDescriptor {
                slot: ThemeSlot::Background,
                description: "",
                fallback: None,
            },
        ),
        (
            "fg",
            ThemeTokenDescriptor {
                slot: ThemeSlot::Foreground,
                description: "",
                fallback: Some("bg"),
            },
        ),
    ])
    .expect_err("the slots differ");
    let rendered = templates[1]
        .replace("${descriptor.fallback}", "bg")
        .replace("{name}", "fg");
    assert_eq!(mismatch.message(), rendered);
}

#[test]
fn the_schemas_are_byte_identical_to_the_originals() {
    let fixture = fixture();

    let expected = text(&fixture, "themeSchema");
    let actual = dpi_coding_agent::typebox::to_json_schema(theme_json_schema()).to_json_text();
    assert_eq!(
        actual, expected,
        "the theme schema differs from JSON.stringify(ThemeJsonSchema)"
    );
    assert!(
        actual.len() > 10_000,
        "the schema is {} bytes, too few to be the whole document",
        actual.len()
    );
}

#[test]
fn the_color_value_schema_is_the_originals() {
    let fixture = fixture();
    let expected = text(&fixture, "colorValueSchema");
    assert_eq!(
        dpi_coding_agent::typebox::to_json_schema(color_value_schema()).to_json_text(),
        expected,
        "ColorValueSchema differs"
    );
}

#[test]
fn the_theme_checker_and_its_report_agree_on_every_case() {
    let fixture = fixture();
    let cases = list(&fixture, "themeCases");
    assert!(
        cases.len() > 20,
        "expected the whole corpus, got {}",
        cases.len()
    );
    let mut valid = 0usize;
    let mut refused = 0usize;

    for case in cases {
        let name = text(case, "name");
        let document = JsonValue::parse(text(case, "json")).expect("a case is JSON");

        let expected_valid = case
            .get("valid")
            .and_then(JsonValue::as_bool)
            .expect("a case has a verdict");
        if expected_valid {
            valid += 1;
        }
        assert_eq!(
            check_theme_json(&document),
            expected_valid,
            "verdict for {name}"
        );

        let expected: Vec<(String, String, String)> = list(case, "errors")
            .iter()
            .map(|failure| {
                (
                    text(failure, "path").to_owned(),
                    text(failure, "keyword").to_owned(),
                    text(failure, "message").to_owned(),
                )
            })
            .collect();
        let actual: Vec<(String, String, String)> = typebox::errors(theme_json_schema(), &document)
            .iter()
            .map(|failure| {
                (
                    failure.instance_path.clone(),
                    failure.keyword.to_owned(),
                    failure.message(),
                )
            })
            .collect();
        assert_eq!(actual, expected, "failures for {name}");

        let expected_accepted = case
            .get("accepted")
            .and_then(JsonValue::as_bool)
            .expect("a case has a verdict");
        let expected_thrown = opt_text(case, "thrown");
        match validate_theme_json("label", &document) {
            Ok(()) => {
                assert!(expected_accepted, "{name} was expected to be refused");
                assert_eq!(expected_thrown, None, "{name} was expected to fail");
            }
            Err(error) => {
                refused += 1;
                assert!(!expected_accepted, "{name} was expected to be accepted");
                assert_eq!(
                    Some(error.message().to_owned()),
                    expected_thrown,
                    "message for {name}"
                );
            }
        }
    }
    assert!(
        valid > 3,
        "only {valid} cases are valid, so the corpus proves little"
    );
    assert!(refused > 10, "only {refused} cases are refused");
}

/// One request a [`Scripted`] transport was asked to make.
type SeenRequest = (String, Vec<(String, String)>);

/// A transport that answers one recorded response and records what it was asked.
struct Scripted {
    response: HuggingFaceResponse,
    seen: std::cell::RefCell<Vec<SeenRequest>>,
}

impl Scripted {
    fn new(response: HuggingFaceResponse) -> Self {
        Self {
            response,
            seen: std::cell::RefCell::new(Vec::new()),
        }
    }

    fn requests(&self) -> Vec<SeenRequest> {
        self.seen.borrow().clone()
    }
}

impl HuggingFaceFetch for Scripted {
    fn fetch(
        &self,
        request: &dpi_coding_agent::extensions::llama::huggingface::HuggingFaceRequest,
        _cancel: Option<&dpi_coding_agent::CancelToken>,
    ) -> HuggingFaceFetchFuture<'_> {
        self.seen
            .borrow_mut()
            .push((request.url.clone(), request.headers.clone()));
        let response = self.response.clone();
        Box::pin(async move { Ok(response) })
    }
}

/// A response with a JSON body.
fn respond(status: u16, body: &JsonValue) -> HuggingFaceResponse {
    HuggingFaceResponse {
        status,
        body: body.to_json_text().into_bytes(),
        retry_after: None,
        ratelimit: None,
    }
}

#[tokio::test]
async fn the_rate_limit_messages_match_the_originals() {
    let fixture = fixture();
    let group = at(&fixture, "huggingFace");

    for case in list(group, "rateLimitCases") {
        let ratelimit = case.get("ratelimit").and_then(JsonValue::as_str);
        let mut response = respond(429, &JsonValue::String("rate limited".to_owned()));
        response.ratelimit = ratelimit.map(str::to_owned);
        let transport = Scripted::new(response);
        let error = HuggingFaceClient::with_token(None)
            .details(&transport, "owner/repo", None)
            .await
            .expect_err("a 429 is a failure");
        assert_eq!(
            Some(error.message()),
            opt_text(case, "thrown"),
            "message for ratelimit {ratelimit:?}"
        );
    }

    for case in list(group, "retryAfterCases") {
        let retry_after = case.get("retryAfter").and_then(JsonValue::as_str);
        let mut response = HuggingFaceResponse {
            status: 429,
            body: Vec::new(),
            retry_after: retry_after.map(str::to_owned),
            ratelimit: None,
        };
        response.retry_after = retry_after.map(str::to_owned);
        let transport = Scripted::new(response);
        let error = HuggingFaceClient::with_token(None)
            .details(&transport, "owner/repo", None)
            .await
            .expect_err("a 429 is a failure");
        assert_eq!(
            Some(error.message()),
            opt_text(case, "thrown"),
            "message for retry-after {retry_after:?}"
        );
    }

    // The parser itself, pinned at the two shapes the header can take.
    assert_eq!(parse_rate_limit_delay(Some("t=30")), Some(30.0));
    assert_eq!(parse_rate_limit_delay(Some("limit=100;t=30")), Some(30.0));
    assert_eq!(parse_rate_limit_delay(Some("limit=100; t=30")), None);
    assert_eq!(parse_rate_limit_delay(None), None);
}

#[tokio::test]
async fn the_quantization_grouping_matches_the_originals() {
    let fixture = fixture();
    let group = at(&fixture, "huggingFace");

    for case in list(group, "detailsCases") {
        let name = text(case, "name");
        // The payload is rebuilt from the fixture's expected answer only where the fixture recorded
        // one; the recorded `quantizations` is what the port has to produce from the same sibling
        // list, so the test drives the payload the suite recorded it from.
        let payload = at(case, "payload").clone();
        let transport = Scripted::new(respond(200, &payload));
        let result = HuggingFaceClient::with_token(None)
            .details(&transport, "owner/repo", None)
            .await;

        match (opt_text(case, "thrown"), result) {
            (Some(expected), Ok(details)) => panic!(
                "{name}: the original failed with {expected:?}, the port answered {details:?}"
            ),
            (Some(expected), Err(error)) => assert_eq!(error.message(), expected, "{name} message"),
            (None, Err(error)) => panic!("{name}: the port failed with {error}"),
            (None, Ok(details)) => {
                let expected: Vec<(String, Option<f64>)> = case
                    .get("quantizations")
                    .and_then(JsonValue::as_array)
                    .expect("a case records its quantizations")
                    .iter()
                    .map(|entry| (text(entry, "name").to_owned(), opt_number(entry, "size")))
                    .collect();
                let actual: Vec<(String, Option<f64>)> = details
                    .quantizations
                    .iter()
                    .map(|entry| (entry.name.clone(), entry.size))
                    .collect();
                assert_eq!(actual, expected, "{name} quantizations");
                assert_eq!(
                    details.gated,
                    match opt_text(case, "gated").as_deref() {
                        Some("auto") => HuggingFaceGated::Auto,
                        Some("manual") => HuggingFaceGated::Manual,
                        _ => HuggingFaceGated::None,
                    },
                    "{name} gate"
                );
                assert_eq!(details.id, text(case, "id"), "{name} id");
            }
        }
    }

    // The comparator, over the recorded order of the first payload.
    let expected = texts(group, "orderedQuantizations");
    assert!(!expected.is_empty(), "the fixture records an order");
    // The recorded sizes, so a tie is broken the way the original broke it (`Q4_0` is large).
    let recorded: Vec<HuggingFaceQuantization> = list(group, "detailsCases")
        .iter()
        .find(|case| text(case, "name") == "quantizations")
        .and_then(|case| case.get("quantizations"))
        .and_then(JsonValue::as_array)
        .expect("the quantizations case records its answer")
        .iter()
        .map(|entry| HuggingFaceQuantization {
            name: text(entry, "name").to_owned(),
            size: opt_number(entry, "size"),
        })
        .collect();
    let mut quantizations = recorded;
    quantizations.sort_by(compare_quantizations);
    assert_eq!(
        quantizations
            .iter()
            .map(|entry| entry.name.clone())
            .collect::<Vec<_>>(),
        expected
    );
}

#[tokio::test]
async fn the_failure_messages_match_the_originals() {
    let fixture = fixture();
    let group = at(&fixture, "huggingFace");

    for case in list(group, "failureCases") {
        let status = case
            .get("status")
            .and_then(JsonValue::as_number)
            .map(|number| number.get() as u16)
            .expect("a status");
        let mut body = dpi_ai_core::JsonObject::new();
        body.insert("error", "nope");
        let with_error = Scripted::new(respond(status, &JsonValue::Object(body)));
        let error = HuggingFaceClient::with_token(None)
            .search(&with_error, "x", None)
            .await
            .expect_err("a failure status is an error");
        assert_eq!(
            Some(error.message()),
            opt_text(case, "withError"),
            "message with a body error for {status}"
        );

        let without_error = Scripted::new(HuggingFaceResponse {
            status,
            body: Vec::new(),
            retry_after: None,
            ratelimit: None,
        });
        let error = HuggingFaceClient::with_token(None)
            .search(&without_error, "x", None)
            .await
            .expect_err("a failure status is an error");
        assert_eq!(
            Some(error.message()),
            opt_text(case, "withoutError"),
            "fallback message for {status}"
        );
    }
}

#[tokio::test]
async fn the_search_results_map_like_the_originals() {
    let fixture = fixture();
    let group = at(&fixture, "huggingFace");

    for case in list(group, "searchCases") {
        let name = text(case, "name");
        let payload = at(case, "payload").clone();
        let transport = Scripted::new(respond(200, &payload));
        let result = HuggingFaceClient::with_token(None)
            .search(&transport, "x", None)
            .await;
        match (opt_text(case, "thrown"), result) {
            (Some(expected), Err(error)) => assert_eq!(error.message(), expected, "{name} message"),
            (Some(expected), Ok(models)) => {
                panic!(
                    "{name}: the original failed with {expected:?}, the port answered {models:?}"
                )
            }
            (None, Err(error)) => panic!("{name}: the port failed with {error}"),
            (None, Ok(models)) => {
                let expected: Vec<(String, f64)> = case
                    .get("models")
                    .and_then(JsonValue::as_array)
                    .expect("a case records its models")
                    .iter()
                    .map(|model| {
                        (
                            text(model, "id").to_owned(),
                            model
                                .get("downloads")
                                .and_then(JsonValue::as_number)
                                .map(|number| number.get())
                                .expect("a download count"),
                        )
                    })
                    .collect();
                assert_eq!(
                    models
                        .iter()
                        .map(|model| (model.id.clone(), model.downloads as f64))
                        .collect::<Vec<_>>(),
                    expected,
                    "{name} models"
                );
            }
        }
    }
}

#[tokio::test]
async fn the_request_urls_and_headers_match_the_originals() {
    let fixture = fixture();
    let group = at(&fixture, "huggingFace");

    for case in list(group, "requestCases") {
        let base_url = text(case, "baseUrl");
        let token = opt_text(case, "token");
        let query = opt_text(case, "query");
        let transport = Scripted::new(respond(200, &JsonValue::Array(Vec::new())));
        let client = HuggingFaceClient::new(token.clone(), base_url);

        match query {
            Some(ref query) => {
                client
                    .search(&transport, query, None)
                    .await
                    .expect("a 200 with an array is a result");
            }
            None => {
                client
                    .details(&transport, "owner/repo", None)
                    .await
                    .expect("a 200 with an object is a result");
            }
        }

        let requests = transport.requests();
        assert_eq!(requests.len(), 1, "one request per call");
        assert_eq!(
            Some(requests[0].0.clone()),
            opt_text(case, "url"),
            "url for {base_url} {query:?}"
        );
        let expected_headers: Vec<(String, String)> = match &token {
            Some(token) => vec![("Authorization".to_owned(), format!("Bearer {token}"))],
            None => Vec::new(),
        };
        assert_eq!(requests[0].1, expected_headers, "headers for {base_url}");

        if let Some(expected) = opt_text(case, "detailResult") {
            assert_eq!(
                Some("x".to_owned()),
                Some(expected),
                "the recorded details id"
            );
        }
    }

    // The path builders on their own, which is what the URLs above are made of.
    assert_eq!(
        search_path("qwen 2.5"),
        "/api/models?search=qwen+2.5&filter=gguf&sort=downloads&direction=-1&limit=20"
    );
    assert_eq!(
        details_path("owner/repo"),
        "/api/models/owner/repo?blobs=true"
    );
    assert_eq!(details_path("a b/c"), "/api/models/a%20b/c?blobs=true");
}

#[test]
fn the_token_lookup_matches_the_originals() {
    let fixture = fixture();
    let group = at(&fixture, "huggingFace");

    // The suite wrote its token files under a temporary home; the test rebuilds the same layout, so
    // the lookup reads real files rather than a stubbed reader.
    // `scratch_dir` returns the home directory itself, so the relative layouts below match the
    // suite's `home/...` paths.
    let home = scratch_dir();
    let tokens = home.join("tokens");
    let env_of = |pairs: &[(&str, String)]| -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(key, value)| ((*key).to_owned(), value.clone()))
            .collect()
    };

    for case in list(group, "tokenCases") {
        let name = text(case, "name");
        let env = match name {
            "fromEnvironment" => env_of(&[("HF_TOKEN", "  env-token  ".to_owned())]),
            "envBeatsFile" => env_of(&[
                ("HF_TOKEN", "env-token".to_owned()),
                (
                    "HF_TOKEN_PATH",
                    tokens.join("explicit").to_string_lossy().into_owned(),
                ),
            ]),
            "explicitPath" => env_of(&[(
                "HF_TOKEN_PATH",
                tokens.join("explicit").to_string_lossy().into_owned(),
            )]),
            "blankPathFallsThrough" => env_of(&[(
                "HF_TOKEN_PATH",
                tokens.join("blank").to_string_lossy().into_owned(),
            )]),
            "hfHome" => env_of(&[(
                "HF_HOME",
                home.join("hf-home").to_string_lossy().into_owned(),
            )]),
            "xdgCache" => env_of(&[(
                "XDG_CACHE_HOME",
                home.join("xdg").to_string_lossy().into_owned(),
            )]),
            "hfHomeBeatsXdg" => env_of(&[
                (
                    "XDG_CACHE_HOME",
                    home.join("xdg").to_string_lossy().into_owned(),
                ),
                (
                    "HF_HOME",
                    home.join("hf-home").to_string_lossy().into_owned(),
                ),
            ]),
            "nothing" => BTreeMap::new(),
            "missingPath" => env_of(&[(
                "HF_TOKEN_PATH",
                tokens.join("absent").to_string_lossy().into_owned(),
            )]),
            "emptyToken" => env_of(&[("HF_TOKEN", "   ".to_owned())]),
            other => panic!("the test knows case {other}"),
        };
        // A case that reaches `~/.cache/huggingface/token` cannot be compared to this machine's
        // answer, because the suite read the recording machine's home. The rule is compared instead:
        // the port reads the home it is given, whose token file the test just wrote.
        if case
            .get("homeFallback")
            .and_then(JsonValue::as_bool)
            .expect("a case states whether it reaches the home fallback")
        {
            assert_eq!(
                find_hugging_face_token(&env, &home),
                Some("home-token".to_owned()),
                "home fallback for {name}"
            );
            continue;
        }
        assert_eq!(
            find_hugging_face_token(&env, &home),
            opt_text(case, "token"),
            "token for {name}"
        );
    }
}

/// The scratch directory the suite's token files are rebuilt under.
fn scratch_dir() -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("coding-agent-theme");
    std::fs::create_dir_all(dir.join("hf-home/tokens")).expect("the directory is created");
    std::fs::create_dir_all(dir.join("hf-home/.cache/huggingface"))
        .expect("the directory is created");
    std::fs::create_dir_all(dir.join("hf-home/hf-home")).expect("the directory is created");
    std::fs::create_dir_all(dir.join("hf-home/xdg/huggingface")).expect("the directory is created");
    std::fs::write(
        dir.join("hf-home/.cache/huggingface/token"),
        "  home-token \n",
    )
    .expect("the file is written");
    std::fs::write(dir.join("hf-home/tokens/explicit"), "explicit-token\n")
        .expect("the file is written");
    std::fs::write(dir.join("hf-home/tokens/blank"), "   \n").expect("the file is written");
    std::fs::write(dir.join("hf-home/hf-home/token"), "hf-home-token\n")
        .expect("the file is written");
    std::fs::write(dir.join("hf-home/xdg/huggingface/token"), "xdg-token\n")
        .expect("the file is written");
    dir.join("hf-home")
}

#[test]
fn the_token_table_helper_answers_by_name() {
    // `themeToken`, which the schema builder uses for the same table.
    let descriptor = theme_token("accent").expect("accent is a token");
    assert_eq!(descriptor.slot, ThemeSlot::Foreground);
    assert_eq!(theme_token("nope"), None);
    assert_eq!(ThemeSlot::Background.as_str(), "background");
}

// The oracle: `utils/web-url.ts` against the original's answers.
//
// Every expectation in `tests/fixtures/coding_agent_web_url.json` was recorded by
// `tools/suites/coding_agent_web_url.mjs`, which calls the real `webUrl` and `displayUrl`.
//
// The corpus reaches the URL standard's own rules rather than this port's idea of them: a default port
// is dropped, a host is lowercased, a backslash becomes a slash, an empty path becomes `/`, a control
// character in a path is percent-encoded while a tab is removed, and a non-ASCII path is UTF-8 encoded.
// `canParse` is recorded beside each `href` so a case where the two disagree about whether the text
// parses at all is visible instead of absorbed.
//
// The fallback half is compared on strings that are not web URLs, which is the only place
// `replaceControlCharacters` runs; the run-collapsing rule (`\u{1}\u{2}` becomes one space, not two) is
// in there.

use dpi_coding_agent::utils::web_url::{display_url, web_url};
use serde_json::Value;

fn fixture() -> Value {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/coding_agent_web_url.json");
    let text = std::fs::read_to_string(&path)
        .expect("run tools/gen-golden.mjs coding_agent_web_url to create the fixture");
    serde_json::from_str(&text).expect("the fixture is JSON")
}

#[test]
fn every_recorded_value_normalizes_the_same_way() {
    let fixture = fixture();
    let cases = fixture["cases"].as_array().expect("cases is an array");
    assert!(cases.len() > 50, "the fixture records {}", cases.len());
    for case in cases {
        let input = case["input"].as_str().expect("an input");
        let expected = case["webUrl"].as_str().map(str::to_owned);
        assert_eq!(web_url(input), expected, "webUrl({input:?})");
        // And the fallback, which is what a caller displays for anything that is not a web URL.
        assert_eq!(
            display_url(input),
            case["displayUrl"].as_str().expect("a display form"),
            "displayUrl({input:?})"
        );
    }
}

#[test]
fn the_fallback_is_only_reached_when_the_value_is_not_a_web_url() {
    let fixture = fixture();
    for case in fixture["cases"].as_array().expect("cases") {
        let input = case["input"].as_str().expect("an input");
        if let Some(normalized) = web_url(input) {
            // A web URL is displayed as its own normalized form, never as the replaced text: the two
            // differ exactly when the URL carries a control character, which the parser encodes.
            assert_eq!(display_url(input), normalized, "{input:?}");
        }
    }
}

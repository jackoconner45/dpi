// Differential tests for fuzzy matching and word navigation against the original library.

use pi_tui::fuzzy::{fuzzy_filter, fuzzy_match};
use pi_tui::word_navigation::{WordNavigationOptions, find_word_backward, find_word_forward};
use serde_json::Value;

fn fixture(name: &str) -> Value {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/");
    let text = std::fs::read_to_string(format!("{path}{name}.json"))
        .unwrap_or_else(|error| panic!("read fixture {name}.json: {error}"));
    serde_json::from_str(&text).unwrap_or_else(|error| panic!("parse fixture {name}.json: {error}"))
}

#[test]
fn fuzzy_match_matches_oracle() {
    let data = fixture("fuzzy");
    let cases = data["matches"].as_array().expect("matches array");
    let mut mismatches = Vec::new();
    for case in cases {
        let query = case["query"].as_str().expect("query");
        let text = case["text"].as_str().expect("text");
        let expected_matches = case["result"]["matches"].as_bool().expect("matches");
        let expected_score = case["result"]["score"].as_f64().expect("score");

        let actual = fuzzy_match(query, text);
        if actual.matches != expected_matches {
            if mismatches.len() < 20 {
                mismatches.push(format!(
                    "query {query:?} text {text:?}: expected matches {expected_matches}, got {}",
                    actual.matches
                ));
            }
            continue;
        }
        // Scores are sums of halves and tenths, so an exact comparison is safe; the epsilon only
        // absorbs the last-bit differences between Rust and JS float arithmetic.
        if actual.matches && (actual.score - expected_score).abs() > 1e-9 {
            if mismatches.len() < 20 {
                mismatches.push(format!(
                    "query {query:?} text {text:?}: expected score {expected_score}, got {}",
                    actual.score
                ));
            }
        }
    }
    assert!(
        mismatches.is_empty(),
        "fuzzyMatch: {} of {} cases differ:\n{}",
        mismatches.len(),
        cases.len(),
        mismatches.join("\n")
    );
}

#[test]
fn fuzzy_filter_matches_oracle() {
    let data = fixture("fuzzy");
    let cases = data["filter"].as_array().expect("filter array");
    let mut mismatches = Vec::new();
    for case in cases {
        let query = case["query"].as_str().expect("query");
        let items: Vec<String> = case["items"]
            .as_array()
            .expect("items")
            .iter()
            .map(|item| item.as_str().expect("item").to_string())
            .collect();
        let expected: Vec<String> = case["result"]
            .as_array()
            .expect("result")
            .iter()
            .map(|item| item.as_str().expect("item").to_string())
            .collect();

        let actual = fuzzy_filter(items, query, |item: &String| item.clone());
        if actual != expected && mismatches.len() < 10 {
            mismatches.push(format!(
                "query {query:?}\n  expected {expected:?}\n  actual   {actual:?}"
            ));
        }
    }
    assert!(
        mismatches.is_empty(),
        "fuzzyFilter: {} of {} cases differ:\n{}",
        mismatches.len(),
        cases.len(),
        mismatches.join("\n")
    );
}

#[test]
fn word_navigation_matches_oracle() {
    let data = fixture("fuzzy");
    let cases = data["navigation"].as_array().expect("navigation array");
    let options = WordNavigationOptions::default();
    let mut mismatches = Vec::new();
    for case in cases {
        let text = case["text"].as_str().expect("text");
        let cursor = case["cursor"].as_u64().expect("cursor") as usize;
        let expected_backward = case["backward"].as_u64().expect("backward") as usize;
        let expected_forward = case["forward"].as_u64().expect("forward") as usize;

        let actual_backward = find_word_backward(text, cursor, &options);
        let actual_forward = find_word_forward(text, cursor, &options);

        if actual_backward != expected_backward && mismatches.len() < 20 {
            mismatches.push(format!(
                "backward text {text:?} cursor {cursor}: expected {expected_backward}, got {actual_backward}"
            ));
        }
        if actual_forward != expected_forward && mismatches.len() < 20 {
            mismatches.push(format!(
                "forward text {text:?} cursor {cursor}: expected {expected_forward}, got {actual_forward}"
            ));
        }
    }
    assert!(
        mismatches.is_empty(),
        "word navigation: {} of {} cases differ:\n{}",
        mismatches.len(),
        cases.len(),
        mismatches.join("\n")
    );
}

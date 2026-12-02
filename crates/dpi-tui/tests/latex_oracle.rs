// Differential tests for LaTeX rendering against the original library.

use dpi_tui::latex::render_latex;
use serde_json::Value;

fn fixture(name: &str) -> Value {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/");
    let text = std::fs::read_to_string(format!("{path}{name}.json"))
        .unwrap_or_else(|error| panic!("read fixture {name}.json: {error}"));
    serde_json::from_str(&text).unwrap_or_else(|error| panic!("parse fixture {name}.json: {error}"))
}

fn check_mode(section: &str, display: bool) {
    let data = fixture("latex");
    let cases = data[section]
        .as_array()
        .unwrap_or_else(|| panic!("{section} array"));
    let mut mismatches = Vec::new();
    for case in cases {
        let source = case["source"].as_str().expect("source");
        // A null result records an expression the original refuses to render.
        let expected = case["result"].as_str().map(str::to_owned);
        let actual = render_latex(source, display);
        if actual != expected && mismatches.len() < 20 {
            mismatches.push(format!("{source:?}: expected {expected:?}, got {actual:?}"));
        }
    }
    assert!(
        mismatches.is_empty(),
        "latex {section}: {} of {} cases differ:\n{}",
        mismatches.len(),
        cases.len(),
        mismatches.join("\n")
    );
}

#[test]
fn latex_inline_matches_oracle() {
    check_mode("inline", false);
}

#[test]
fn latex_display_matches_oracle() {
    check_mode("display", true);
}

// Differential tests for the transform layer against golden values from the original library.
//
// A failure here is a behavioural difference, not a stale hand-written expectation: every value in
// the fixture was produced by packages/tui/src/utils.ts.

use pi_tui::transform::{
    apply_background_to_line, extract_segments, get_grapheme_cell_range, normalize_terminal_output,
    replace_control_characters, slice_by_column, slice_with_width, truncate_to_width,
    wrap_text_with_ansi,
};
use serde_json::Value;

fn fixture(name: &str) -> Value {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/");
    let text = std::fs::read_to_string(format!("{path}{name}.json"))
        .unwrap_or_else(|error| panic!("read fixture {name}.json: {error}"));
    serde_json::from_str(&text).unwrap_or_else(|error| panic!("parse fixture {name}.json: {error}"))
}

/// Collect mismatches, showing the first few with enough context to reproduce them.
fn report(kind: &str, mismatches: &[String], total: usize) {
    assert!(
        mismatches.is_empty(),
        "{kind}: {} of {total} cases differ:\n{}",
        mismatches.len(),
        mismatches.join("\n\n")
    );
}

fn lines_json(lines: &[String]) -> Value {
    Value::Array(
        lines
            .iter()
            .map(|line| Value::String(line.clone()))
            .collect(),
    )
}

#[test]
fn wrap_matches_oracle() {
    let data = fixture("transform");
    let cases = data["wrap"].as_array().expect("wrap array");
    let mut mismatches = Vec::new();
    for case in cases {
        let text = case["text"].as_str().expect("text");
        let width = case["width"].as_u64().expect("width") as usize;
        let expected = &case["lines"];
        let actual = wrap_text_with_ansi(text, width);
        if &lines_json(&actual) != expected {
            if mismatches.len() < 20 {
                mismatches.push(format!(
                    "text {text:?} width {width}\n  expected {:?}\n  actual   {:?}",
                    expected, actual
                ));
            }
        }
    }
    report("wrapTextWithAnsi", &mismatches, cases.len());
}

#[test]
fn truncate_matches_oracle() {
    let data = fixture("transform");
    let cases = data["truncate"].as_array().expect("truncate array");
    let mut mismatches = Vec::new();
    for case in cases {
        let text = case["text"].as_str().expect("text");
        let width = case["width"].as_u64().expect("width") as usize;
        let ellipsis = case["ellipsis"].as_str().expect("ellipsis");
        let pad = case["pad"].as_bool().expect("pad");
        let expected = case["result"].as_str().expect("result");
        let actual = truncate_to_width(text, width, ellipsis, pad);
        if actual != expected {
            if mismatches.len() < 20 {
                mismatches.push(format!(
                    "text {text:?} width {width} ellipsis {ellipsis:?} pad {pad}\n  expected {expected:?}\n  actual   {actual:?}"
                ));
            }
        }
    }
    report("truncateToWidth", &mismatches, cases.len());
}

#[test]
fn slice_matches_oracle() {
    let data = fixture("transform");
    let cases = data["slice"].as_array().expect("slice array");
    let mut mismatches = Vec::new();
    for case in cases {
        let text = case["text"].as_str().expect("text");
        let start = case["start"].as_u64().expect("start") as usize;
        let length = case["length"].as_u64().expect("length") as usize;
        let strict = case["strict"].as_bool().expect("strict");

        let expected_by_column = case["byColumn"].as_str().expect("byColumn");
        let actual_by_column = slice_by_column(text, start, length, strict);
        if actual_by_column != expected_by_column && mismatches.len() < 20 {
            mismatches.push(format!(
                "sliceByColumn text {text:?} start {start} len {length} strict {strict}\n  expected {expected_by_column:?}\n  actual   {actual_by_column:?}"
            ));
        }

        let expected_width = case["withWidth"]["width"].as_u64().expect("width") as usize;
        let expected_text = case["withWidth"]["text"].as_str().expect("width text");
        let actual = slice_with_width(text, start, length, strict);
        if actual.text != expected_text || actual.width != expected_width {
            if mismatches.len() < 20 {
                mismatches.push(format!(
                    "sliceWithWidth text {text:?} start {start} len {length} strict {strict}\n  expected ({expected_text:?}, {expected_width})\n  actual   ({:?}, {})",
                    actual.text, actual.width
                ));
            }
        }
    }
    report("sliceByColumn/sliceWithWidth", &mismatches, cases.len());
}

#[test]
fn extract_segments_matches_oracle() {
    let data = fixture("transform");
    let cases = data["segments"].as_array().expect("segments array");
    let mut mismatches = Vec::new();
    for case in cases {
        let text = case["text"].as_str().expect("text");
        let before_end = case["beforeEnd"].as_u64().expect("beforeEnd") as usize;
        let after_start = case["afterStart"].as_u64().expect("afterStart") as usize;
        let after_len = case["afterLen"].as_u64().expect("afterLen") as usize;
        let strict_after = case["strictAfter"].as_bool().expect("strictAfter");
        let expected = &case["result"];
        let actual = extract_segments(text, before_end, after_start, after_len, strict_after);
        let ok = actual.before == expected["before"].as_str().unwrap()
            && actual.before_width == expected["beforeWidth"].as_u64().unwrap() as usize
            && actual.after == expected["after"].as_str().unwrap()
            && actual.after_width == expected["afterWidth"].as_u64().unwrap() as usize;
        if !ok && mismatches.len() < 20 {
            mismatches.push(format!(
                "extractSegments text {text:?} beforeEnd {before_end} afterStart {after_start} afterLen {after_len} strict {strict_after}\n  expected {expected}\n  actual before {:?} ({}), after {:?} ({})",
                actual.before, actual.before_width, actual.after, actual.after_width
            ));
        }
    }
    report("extractSegments", &mismatches, cases.len());
}

#[test]
fn background_painting_matches_oracle() {
    let data = fixture("transform");
    let cases = data["background"].as_array().expect("background array");
    let painters: Vec<(&str, Box<dyn Fn(&str) -> String>)> = vec![
        (
            "wrap-31",
            Box::new(|text: &str| format!("\x1b[41m{text}\x1b[0m")),
        ),
        (
            "prefix-only",
            Box::new(|text: &str| format!("\x1b[44m{text}")),
        ),
        ("identity", Box::new(|text: &str| text.to_string())),
        (
            "reverse",
            Box::new(|text: &str| format!("\x1b[7m{text}\x1b[27m")),
        ),
    ];
    let mut mismatches = Vec::new();
    for case in cases {
        let text = case["text"].as_str().expect("text");
        let width = case["width"].as_u64().expect("width") as usize;
        let painter_name = case["painter"].as_str().expect("painter");
        let expected = case["result"].as_str().expect("result");
        let painter = painters
            .iter()
            .find(|(name, _)| *name == painter_name)
            .map(|(_, painter)| painter)
            .expect("known painter");
        let actual = apply_background_to_line(text, width, painter);
        if actual != expected && mismatches.len() < 20 {
            mismatches.push(format!(
                "applyBackgroundToLine text {text:?} width {width} painter {painter_name}\n  expected {expected:?}\n  actual   {actual:?}"
            ));
        }
    }
    report("applyBackgroundToLine", &mismatches, cases.len());
}

#[test]
fn grapheme_cell_ranges_match_oracle() {
    let data = fixture("transform");
    let cases = data["ranges"].as_array().expect("ranges array");
    let mut mismatches = Vec::new();
    for case in cases {
        let text = case["text"].as_str().expect("text");
        let cols = case["cols"].as_array().expect("cols");
        for (column, expected) in cols.iter().enumerate() {
            let actual = get_grapheme_cell_range(text, column);
            let ok = match (expected.is_null(), actual) {
                (true, None) => true,
                (false, Some((start, end))) => {
                    expected["start"].as_u64() == Some(start as u64)
                        && expected["end"].as_u64() == Some(end as u64)
                }
                _ => false,
            };
            if !ok && mismatches.len() < 20 {
                mismatches.push(format!(
                    "getGraphemeCellRange text {text:?} col {column}\n  expected {expected}\n  actual   {actual:?}"
                ));
            }
        }
    }
    report("getGraphemeCellRange", &mismatches, cases.len());
}

#[test]
fn control_character_replacement_matches_oracle() {
    let data = fixture("transform");
    let cases = data["controlCharacters"].as_array().expect("array");
    let mut mismatches = Vec::new();
    for case in cases {
        let text = case["text"].as_str().expect("text");
        let expected = case["result"].as_str().expect("result");
        let actual = replace_control_characters(text);
        if actual != expected {
            mismatches.push(format!(
                "replaceControlCharacters {text:?}\n  expected {expected:?}\n  actual   {actual:?}"
            ));
        }
    }
    report("replaceControlCharacters", &mismatches, cases.len());
}

#[test]
fn terminal_output_normalization_matches_oracle() {
    let data = fixture("transform");
    let cases = data["normalized"].as_array().expect("array");
    let mut mismatches = Vec::new();
    for case in cases {
        let text = case["text"].as_str().expect("text");
        let expected = case["result"].as_str().expect("result");
        let actual = normalize_terminal_output(text);
        if actual != expected {
            mismatches.push(format!(
                "normalizeTerminalOutput {text:?}\n  expected {expected:?}\n  actual   {actual:?}"
            ));
        }
    }
    report("normalizeTerminalOutput", &mismatches, cases.len());
}

#[test]
fn fuzz_matches_oracle() {
    let data = fixture("transform");
    let cases = data["fuzz"].as_array().expect("fuzz array");
    let mut mismatches = Vec::new();
    for case in cases {
        let text = case["text"].as_str().expect("text");
        let width = case["width"].as_u64().expect("width") as usize;

        let wrap = wrap_text_with_ansi(text, width);
        if &lines_json(&wrap) != &case["wrap"] && mismatches.len() < 20 {
            mismatches.push(format!(
                "wrap {text:?} width {width}\n  expected {:?}\n  actual   {:?}",
                case["wrap"], wrap
            ));
        }
        for (key, pad) in [("truncate", false), ("truncatePad", true)] {
            let expected = case[key].as_str().expect(key);
            let actual = truncate_to_width(text, width, "...", pad);
            if actual != expected && mismatches.len() < 20 {
                mismatches.push(format!(
                    "{key} {text:?} width {width}\n  expected {expected:?}\n  actual   {actual:?}"
                ));
            }
        }
        let expected_slice = case["slice"].as_str().expect("slice");
        let actual_slice = slice_by_column(text, width / 3, width / 2, true);
        if actual_slice != expected_slice && mismatches.len() < 20 {
            mismatches.push(format!(
                "slice {text:?} width {width}\n  expected {expected_slice:?}\n  actual   {actual_slice:?}"
            ));
        }
    }
    report("fuzz", &mismatches, cases.len());
}

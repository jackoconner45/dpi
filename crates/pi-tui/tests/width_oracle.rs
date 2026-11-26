// Differential tests against golden values extracted from the original TypeScript library.
//
// Each fixture is produced by tools/gen-golden.mjs, which runs the real implementation. A failure
// here means the port disagrees with the original, not that a hand-written expectation is stale.

use pi_tui::visible_width;
use serde_json::Value;

fn fixture(name: &str) -> Value {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/");
    let text = std::fs::read_to_string(format!("{path}{name}.json")).unwrap_or_else(|error| {
        panic!("read fixture {name}.json: {error}; run tools/gen-golden.mjs")
    });
    serde_json::from_str(&text).unwrap_or_else(|error| panic!("parse fixture {name}.json: {error}"))
}

/// Every code point's width, compared as runs so one failure report names the exact range.
#[test]
fn visible_width_matches_oracle_for_every_code_point() {
    let data = fixture("width");
    let runs = data["widthRuns"].as_array().expect("widthRuns array");

    let mut mismatches: Vec<String> = Vec::new();
    for run in runs {
        let run = run.as_array().expect("run triple");
        let start = run[0].as_u64().expect("start") as u32;
        let end = run[1].as_u64().expect("end") as u32;
        let expected = run[2].as_u64().expect("width") as usize;

        for cp in start..=end {
            let Some(ch) = char::from_u32(cp) else {
                continue;
            };
            let actual = visible_width(ch.encode_utf8(&mut [0u8; 4]));
            if actual != expected {
                if mismatches.len() < 40 {
                    mismatches.push(format!("U+{cp:04X} expected {expected} got {actual}"));
                }
            }
        }
    }

    assert!(
        mismatches.is_empty(),
        "{} code point width mismatches:\n{}",
        mismatches.len(),
        mismatches.join("\n")
    );
}

/// Randomized mixes of complex clusters, ANSI sequences and tabs.
#[test]
fn visible_width_matches_oracle_for_mixed_text() {
    let data = fixture("width");
    let cases = data["cases"].as_array().expect("cases array");

    let mut mismatches: Vec<String> = Vec::new();
    for case in cases {
        let input = case["input"].as_str().expect("input");
        let expected = case["width"].as_u64().expect("width") as usize;
        let actual = visible_width(input);
        if actual != expected {
            if mismatches.len() < 40 {
                mismatches.push(format!("{input:?} expected {expected} got {actual}"));
            }
        }
    }

    assert!(
        mismatches.is_empty(),
        "{} width mismatches:\n{}",
        mismatches.len(),
        mismatches.join("\n")
    );
}

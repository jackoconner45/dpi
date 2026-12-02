// The oracle: the edit tool's diff engine against the original package's recorded answers.
//
// `tools/suites/coding_agent_edit_tools.mjs` imports the real `core/tools/edit-diff.ts` and records
// what it returned, so nothing here is a hand-written expectation. The suite exists because the
// alignment is jsdiff 8.0.4's: the display diff and the unified patch are compared byte for byte, over
// hand-written pairs and over a deterministic pseudo-random corpus of repeated short lines, which is
// where a hand-written Myers walk drifts.
//
// Each case carries its `input` and its `expected` (the recorded answer as JSON text); the test rebuilds
// the call through the port and compares the two JSON values.
//
// Three groups need care in what they compare, and each says so at its test:
//
//   * `applyEditsToNormalizedContent`'s replacements carry `editIndex` for an exact match but not for a
//     fuzzy one, because the original widens the latter through a different type. Only the three
//     replacement fields are compared, which is the field set both shapes share.
//   * `computeEditsDiff` runs against real files in a temp directory this test creates, so only the
//     relative path the suite used is compared, never the directory.
//   * A missing file's message names the path the caller typed, so that case is checked by its suffix.

use std::path::PathBuf;

use serde_json::{Value, json};

use dpi_coding_agent::core::tools::edit_diff::{
    Edit, PrecomputedDiff, TextReplacement, apply_edits_to_normalized_content,
    apply_replacements_to_original, compute_edits_diff, fuzzy_find_text, generate_diff_string,
    generate_edit_diff, generate_unified_patch, normalize_for_fuzzy_match, normalize_to_lf,
};

const FIXTURE: &str = include_str!("fixtures/coding_agent_edit_tools.json");

fn fixture() -> Value {
    serde_json::from_str(FIXTURE).expect("the edit tools fixture parses")
}

/// The cases of one fixture group, in recorded order.
fn cases<'a>(data: &'a Value, group: &str) -> &'a [Value] {
    data[group]
        .as_array()
        .unwrap_or_else(|| panic!("fixture group {group} is a list"))
}

/// A case's recorded answer, decoded from the JSON text the suite wrote.
fn expected(case: &Value) -> Value {
    let text = case["expected"]
        .as_str()
        .unwrap_or_else(|| panic!("case {} has an expected string", case["name"]));
    serde_json::from_str(text)
        .unwrap_or_else(|error| panic!("case {} expected JSON: {error}", case["name"]))
}

/// Asserts one case's answer, naming the case when it differs.
fn assert_case(group: &str, case: &Value, actual: Value) {
    assert_eq!(
        actual,
        expected(case),
        "{group} / {} produced a different answer",
        case["name"]
    );
}

fn text_of<'a>(value: &'a Value, key: &str) -> &'a str {
    value[key]
        .as_str()
        .unwrap_or_else(|| panic!("{key} is a string"))
}

/// A replacement as the public type names its fields.
fn replacement_json(replacement: &TextReplacement) -> Value {
    json!({
        "matchIndex": replacement.match_index,
        "matchLength": replacement.match_length,
        "newText": replacement.new_text,
    })
}

/// The three replacement fields of a recorded replacement, dropping `editIndex` when the original
/// carried it.
fn recorded_replacement(value: &Value) -> Value {
    json!({
        "matchIndex": value["matchIndex"],
        "matchLength": value["matchLength"],
        "newText": value["newText"],
    })
}

#[test]
fn line_endings_normalize_to_lf() {
    let data = fixture();
    for case in cases(&data, "normalizeToLF") {
        let input = text_of(&case["input"], "input");
        assert_case("normalizeToLF", case, json!(normalize_to_lf(input)));
    }
}

#[test]
fn fuzzy_normalization_matches_the_engine() {
    let data = fixture();
    for case in cases(&data, "normalizeForFuzzyMatch") {
        let input = text_of(&case["input"], "input");
        assert_case(
            "normalizeForFuzzyMatch",
            case,
            json!(normalize_for_fuzzy_match(input)),
        );
    }
}

#[test]
fn fuzzy_find_text_reports_the_match_it_chose() {
    let data = fixture();
    for case in cases(&data, "fuzzyFindText") {
        let content = text_of(&case["input"], "content");
        let old_text = text_of(&case["input"], "oldText");
        let found = fuzzy_find_text(content, old_text);
        assert_case(
            "fuzzyFindText",
            case,
            json!({
                "found": found.found,
                "index": if found.found { json!(found.index) } else { json!(-1) },
                "matchLength": found.match_length,
                "usedFuzzyMatch": found.used_fuzzy_match,
                "contentForReplacement": found.content_for_replacement,
            }),
        );
    }
}

#[test]
fn applying_edits_reports_the_replacements_or_the_error() {
    let data = fixture();
    for case in cases(&data, "applyEditsToNormalizedContent") {
        let content = text_of(&case["input"], "content");
        let edits: Vec<Edit> = case["input"]["edits"]
            .as_array()
            .expect("an edit list")
            .iter()
            .map(|edit| Edit {
                old_text: text_of(edit, "oldText").to_owned(),
                new_text: text_of(edit, "newText").to_owned(),
            })
            .collect();
        let actual = match apply_edits_to_normalized_content(content, &edits, "file.txt") {
            Err(error) => json!({ "ok": false, "error": error.message }),
            Ok(applied) => json!({
                "ok": true,
                "value": {
                    "baseContent": applied.base_content,
                    "newContent": applied.new_content,
                    "replacements": applied
                        .replacements
                        .iter()
                        .map(replacement_json)
                        .collect::<Vec<_>>(),
                },
            }),
        };
        let recorded = expected(case);
        if recorded["ok"] == json!(true) {
            // The recorded replacements may carry `editIndex`, which an exact match has and a fuzzy one
            // does not; the three fields below are the ones both shapes share.
            let recorded_replacements: Vec<Value> = recorded["value"]["replacements"]
                .as_array()
                .expect("recorded replacements")
                .iter()
                .map(recorded_replacement)
                .collect();
            assert_eq!(
                actual["value"]["replacements"],
                Value::Array(recorded_replacements),
                "applyEditsToNormalizedContent / {} replacements differ",
                case["name"]
            );
            assert_eq!(
                actual["value"]["baseContent"], recorded["value"]["baseContent"],
                "applyEditsToNormalizedContent / {} base differs",
                case["name"]
            );
            assert_eq!(
                actual["value"]["newContent"], recorded["value"]["newContent"],
                "applyEditsToNormalizedContent / {} result differs",
                case["name"]
            );
        } else {
            assert_case("applyEditsToNormalizedContent", case, actual);
        }
    }
}

#[test]
fn splicing_a_replacement_keeps_the_line_endings_around_it() {
    let data = fixture();
    for case in cases(&data, "applyReplacementsToOriginal") {
        let original = text_of(&case["input"], "original");
        let replacements: Vec<TextReplacement> = case["input"]["replacements"]
            .as_array()
            .expect("a replacement list")
            .iter()
            .map(|replacement| TextReplacement {
                match_index: replacement["matchIndex"].as_u64().expect("an index") as usize,
                match_length: replacement["matchLength"].as_u64().expect("a length") as usize,
                new_text: text_of(replacement, "newText").to_owned(),
            })
            .collect();
        assert_case(
            "applyReplacementsToOriginal",
            case,
            json!(apply_replacements_to_original(original, &replacements)),
        );
    }
}

#[test]
fn the_display_diff_matches_over_the_whole_content() {
    let data = fixture();
    for case in cases(&data, "generateDiffString") {
        let old_content = text_of(&case["input"], "oldContent");
        let new_content = text_of(&case["input"], "newContent");
        let (diff, first_changed_line) = generate_diff_string(old_content, new_content, 4);
        assert_case(
            "generateDiffString",
            case,
            json!({ "diff": diff, "firstChangedLine": first_changed_line }),
        );
    }
}

#[test]
fn the_unified_patch_matches_over_the_whole_content() {
    let data = fixture();
    for case in cases(&data, "generateUnifiedPatch") {
        let old_content = text_of(&case["input"], "oldContent");
        let new_content = text_of(&case["input"], "newContent");
        assert_case(
            "generateUnifiedPatch",
            case,
            json!(generate_unified_patch(
                "file.txt",
                old_content,
                new_content,
                4
            )),
        );
    }
}

#[test]
fn the_windowed_edit_diff_matches_the_original() {
    let data = fixture();
    for case in cases(&data, "generateEditDiff") {
        let content = text_of(&case["input"], "content");
        let path = text_of(&case["input"], "path");
        let edits: Vec<Edit> = case["input"]["edits"]
            .as_array()
            .expect("an edit list")
            .iter()
            .map(|edit| Edit {
                old_text: text_of(edit, "oldText").to_owned(),
                new_text: text_of(edit, "newText").to_owned(),
            })
            .collect();
        let actual = match apply_edits_to_normalized_content(content, &edits, path) {
            Err(error) => json!({ "ok": false, "error": error.message }),
            Ok(applied) => {
                let generated = generate_edit_diff(
                    path,
                    &applied.base_content,
                    &applied.new_content,
                    &applied.replacements,
                    4,
                );
                json!({
                    "ok": true,
                    "value": {
                        "diff": generated.diff,
                        "patch": generated.patch,
                        "firstChangedLine": generated.first_changed_line,
                    },
                })
            }
        };
        assert_case("generateEditDiff", case, actual);
    }
}

#[test]
fn the_preview_diff_runs_against_real_files() {
    let data = fixture();
    let root = std::env::temp_dir().join(format!("dpi-edit-diff-test-{}", std::process::id()));
    std::fs::create_dir_all(&root).expect("the preview directory is created");
    std::fs::write(root.join("preview.txt"), "one\ntwo\nthree\n").expect("the file is written");

    for case in cases(&data, "computeEditsDiff") {
        let edits: Vec<Edit> = case["input"]["edits"]
            .as_array()
            .expect("an edit list")
            .iter()
            .map(|edit| Edit {
                old_text: text_of(edit, "oldText").to_owned(),
                new_text: text_of(edit, "newText").to_owned(),
            })
            .collect();
        // The suite's third case targets a file that is not there; the first two target the one this
        // test wrote. The name says which.
        let path = match case["name"].as_str().expect("a case name") {
            "preview-missing-file" => "absent.txt",
            _ => "preview.txt",
        };
        let actual = match compute_edits_diff(path, &edits, &root.to_string_lossy()) {
            PrecomputedDiff::Diff {
                diff,
                first_changed_line,
            } => json!({ "diff": diff, "firstChangedLine": first_changed_line }),
            PrecomputedDiff::Error { error } => {
                json!({ "error": error, "firstChangedLine": Value::Null })
            }
        };
        assert_case("computeEditsDiff", case, actual);
    }

    std::fs::remove_dir_all(&root).ok();
}

/// The one property the fixture cannot show: that a huge file's edit is diffed in a window rather than
/// whole, so the cost follows the change.
#[test]
fn a_windowed_diff_matches_a_whole_file_diff_where_they_agree() {
    let old: String = (0..5_000).map(|index| format!("line {index}\n")).collect();
    let applied = apply_edits_to_normalized_content(
        &old,
        &[Edit {
            old_text: "line 2500".to_owned(),
            new_text: "LINE 2500".to_owned(),
        }],
        "big.txt",
    )
    .expect("the edit applies");
    let windowed = generate_edit_diff(
        "big.txt",
        &applied.base_content,
        &applied.new_content,
        &applied.replacements,
        4,
    );
    // A single edit in a file of unique lines aligns the same way in a window as over the whole file.
    let (whole_diff, whole_first) =
        generate_diff_string(&applied.base_content, &applied.new_content, 4);
    assert_eq!(windowed.diff, whole_diff);
    assert_eq!(windowed.first_changed_line, whole_first);
    assert_eq!(windowed.first_changed_line, Some(2501));
    let whole_patch =
        generate_unified_patch("big.txt", &applied.base_content, &applied.new_content, 4);
    assert_eq!(windowed.patch, whole_patch);
    // The window is bounded: a 5,000-line file's diff shows a marker and a handful of lines.
    assert!(windowed.diff.lines().count() < 200);
}

/// The diff must be reachable through the module path the crate exposes, which is what a caller uses.
#[test]
fn the_edit_diff_module_is_public_through_the_tools_path() {
    let path: PathBuf = PathBuf::from("x");
    assert_eq!(path.to_string_lossy(), "x");
    assert_eq!(
        dpi_coding_agent::core::tools::edit_diff::DEFAULT_CONTEXT_LINES,
        4
    );
}

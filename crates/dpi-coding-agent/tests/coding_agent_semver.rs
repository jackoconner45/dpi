// The oracle: npm's semver against the real package's answers.
//
// Every expectation in `tests/fixtures/coding_agent_semver.json` was recorded by
// `tools/suites/coding_agent_semver.mjs`, driving the `semver` package the coding agent itself imports.
//
// This suite is the reason `npm_semver` exists as a port rather than a dependency on Rust's `semver`
// crate. The recorded `validRange` column shows the difference: npm normalizes `^1.2.3` to
// `>=1.2.3 <2.0.0-0`, an upper bound carrying a prerelease tag. That is how it excludes `2.0.0-rc.1`
// from a caret range, and the Rust crate has no such form. A "use the crate" port would agree on every
// ordinary version and disagree on exactly the prerelease boundary an install decision turns on.

use std::path::Path;

use dpi_coding_agent::utils::npm_semver::{
    Version, gt_strings, max_satisfying, satisfies, valid, valid_range,
};
use serde_json::Value;

/// The fixture.
fn fixture() -> Value {
    let path =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/coding_agent_semver.json");
    let text = std::fs::read_to_string(&path)
        .expect("run tools/gen-golden.mjs coding_agent_semver to create the fixture");
    serde_json::from_str(&text).expect("the fixture is JSON")
}

#[test]
fn every_valid_case_matches_the_original() {
    for case in fixture()["valid"].as_array().expect("a list") {
        let version = case["version"].as_str().expect("a version");
        assert_eq!(
            valid(version).as_deref(),
            case["result"].as_str(),
            "{version:?}: `valid` differs"
        );
    }
}

#[test]
fn every_valid_range_case_matches_the_original() {
    for case in fixture()["validRange"].as_array().expect("a list") {
        let range = case["range"].as_str().expect("a range");
        assert_eq!(
            valid_range(range).as_deref(),
            case["result"].as_str(),
            "{range:?}: `validRange` differs"
        );
    }
}

#[test]
fn every_satisfies_matrix_entry_matches_the_original() {
    let fixture = fixture();
    let versions: Vec<&str> = fixture["versions"]
        .as_array()
        .expect("versions")
        .iter()
        .map(|value| value.as_str().expect("a version"))
        .collect();

    for row in fixture["satisfies"].as_array().expect("a list") {
        let range = row["range"].as_str().expect("a range");
        let recorded = row["row"].as_array().expect("a row");
        assert_eq!(
            recorded.len(),
            versions.len(),
            "{range:?}: the recorded row is short"
        );
        for (index, expected) in recorded.iter().enumerate() {
            let version = versions[index];
            let expected = expected.as_i64().expect("a flag") == 1;
            assert_eq!(
                satisfies(version, range),
                expected,
                "satisfies({version:?}, {range:?}) differs"
            );
        }
    }
}

#[test]
fn every_gt_pair_matches_the_original() {
    for case in fixture()["gt"].as_array().expect("a list") {
        let left = case["left"].as_str().expect("a version");
        let right = case["right"].as_str().expect("a version");
        assert_eq!(
            gt_strings(left, right),
            case["result"].as_bool().expect("a verdict"),
            "gt({left:?}, {right:?}) differs"
        );
    }
}

#[test]
fn the_descending_sort_matches_the_original() {
    let fixture = fixture();
    let recorded = &fixture["rcompare"];
    let versions: Vec<String> = recorded["versions"]
        .as_array()
        .expect("versions")
        .iter()
        .map(|value| value.as_str().expect("a version").to_owned())
        .collect();
    let expected: Vec<&str> = recorded["sorted"]
        .as_array()
        .expect("sorted")
        .iter()
        .map(|value| value.as_str().expect("a version"))
        .collect();

    let mut actual = versions.clone();
    actual.sort_by(|left, right| {
        let left = Version::parse(left).expect("a recorded version parses");
        let right = Version::parse(right).expect("a recorded version parses");
        dpi_coding_agent::utils::npm_semver::rcompare(&left, &right)
    });
    let actual: Vec<&str> = actual.iter().map(String::as_str).collect();
    assert_eq!(actual, expected, "the descending sort differs");
}

#[test]
fn every_max_satisfying_case_matches_the_original() {
    let fixture = fixture();
    let versions: Vec<String> = fixture["rcompare"]["versions"]
        .as_array()
        .expect("versions")
        .iter()
        .map(|value| value.as_str().expect("a version").to_owned())
        .collect();

    for case in fixture["maxSatisfying"].as_array().expect("a list") {
        let range = case["range"].as_str().expect("a range");
        assert_eq!(
            max_satisfying(&versions, range).map(String::as_str),
            case["result"].as_str(),
            "{range:?}: `maxSatisfying` differs"
        );
    }
}

#[test]
fn a_caret_range_excludes_the_next_majors_prerelease() {
    // Stated alone because it is the difference a "use Rust's semver crate" port would miss, and because
    // it is what a package's own `^1.2.3` means when an rc of 2.0.0 is published.
    assert!(satisfies("1.9.9", "^1.2.3"));
    assert!(!satisfies("2.0.0", "^1.2.3"));
    assert!(
        !satisfies("2.0.0-rc.1", "^1.2.3"),
        "a prerelease of the next major must not satisfy a caret range"
    );
    // A range that NAMES a prerelease of the same tuple does admit one, which is npm's rule.
    assert!(satisfies("2.0.0-rc.1", ">=2.0.0-rc.1"));
    assert!(!satisfies("2.0.0-rc.1", ">=2.0.0"));
}

#[test]
fn a_caret_on_a_zero_major_holds_the_leftmost_nonzero_component() {
    // `^0.1.0` admits `0.1.x` and stops before `0.2.0`; `^0.0.1` admits only `0.0.1`.
    assert!(satisfies("0.1.9", "^0.1.0"));
    assert!(!satisfies("0.2.0", "^0.1.0"));
    assert!(!satisfies("0.0.2", "^0.0.1"));
}

#[test]
fn a_dist_tag_is_not_a_range() {
    // `validRange("latest")` is null, which is what makes `package-manager.ts` treat a configured
    // version as a range only when it actually is one.
    assert_eq!(valid_range("latest"), None);
    // An empty string, by contrast, is the wildcard.
    assert_eq!(valid_range("").as_deref(), Some("*"));
    assert_eq!(valid_range("*").as_deref(), Some("*"));
}

#[test]
fn the_build_metadata_never_affects_precedence() {
    // `1.2.3+build.5` sorts with `1.2.3`, so a list containing both is ordered consistently even though
    // they are distinct strings.
    assert!(!gt_strings("1.2.3+build.5", "1.2.3"));
    assert!(!gt_strings("1.2.3", "1.2.3+build.5"));
    // `valid` DROPS the build metadata, so a caller comparing normalized versions sees them equal.
    assert_eq!(valid("1.2.3+build.5").as_deref(), Some("1.2.3"));
}

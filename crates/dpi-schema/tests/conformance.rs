// The official JSON-Schema-Test-Suite, drafts 2020-12 and 7: every test, including the optional and
// format files. A test in KNOWN_FAILURES must fail; when one starts passing this test fails and says so,
// because a stale known failure hides a real one.
//
// The suite is read from the copy `@earendil-works/pi-schema` vendors (see `tests/suite/mod.rs`), so this
// crate is held to exactly the cases the original is held to. The counts below were measured by running the
// original over the same files (`tools/gen-schema-conformance.mjs` writes that table), not taken from a
// README: 4,213 tests, 4,204 passing, 9 documented exceptions.

mod suite;

use std::rc::Rc;

use dpi_schema::{CompileOptions, Formats, compile};

/// Tests the original fails too, with why. Each must still fail.
const KNOWN_FAILURES: &[(&str, &str)] = &[
    (
        "draft2020-12/vocabulary",
        "schema that uses custom metaschema with with no validation vocabulary",
    ),
    (
        "draft2020-12/optional/format-assertion",
        "schema that uses custom metaschema with format-assertion: false",
    ),
    (
        "draft2020-12/optional/format-assertion",
        "schema that uses custom metaschema with format-assertion: true",
    ),
    (
        "draft2020-12/optional/cross-draft",
        "refs to historic drafts are processed as historic drafts",
    ),
    (
        "draft7/optional/cross-draft",
        "refs to future drafts are processed as future drafts",
    ),
    (
        "draft7/optional/content",
        "validation of string-encoded content based on media type",
    ),
    (
        "draft7/optional/content",
        "validation of binary string-encoding",
    ),
    (
        "draft7/optional/content",
        "validation of binary-encoded media type documents",
    ),
];

fn is_known_failure(file: &str, group: &str) -> bool {
    KNOWN_FAILURES
        .iter()
        .any(|(known_file, known_group)| *known_file == file && *known_group == group)
}

#[test]
fn conformance() {
    let schemas = suite::suite_schemas();
    let formats = Rc::new(Formats::all().clone());
    let mut total = 0usize;
    let mut passed = 0usize;
    let mut failures: Vec<String> = Vec::new();
    let mut stale: Vec<String> = Vec::new();

    for file in suite::suite_files() {
        for group in &file.groups {
            let known = is_known_failure(&file.name, &group.description);
            let mut options = CompileOptions::new()
                .draft(file.draft)
                .unresolved_refs(dpi_schema::UnresolvedRefs::Throw);
            for (uri, schema) in &schemas {
                options = options.schema(uri.clone(), schema.clone());
            }
            if file.asserts_format {
                options = options.formats(Rc::clone(&formats));
            }
            let validator = match compile(group.schema.clone(), &options) {
                Ok(validator) => validator,
                Err(error) => {
                    total += group.tests.len();
                    failures.push(format!(
                        "{} > {}: compile failed: {error}",
                        file.name, group.description
                    ));
                    continue;
                }
            };
            let mut group_passed = 0usize;
            let mut group_failed = 0usize;
            for test in &group.tests {
                total += 1;
                let actual = validator.check(&test.data);
                // `errors()` must agree with `check()`, which is the original's second assertion.
                let errors = validator.errors(&test.data);
                let agrees = errors.is_empty() == actual;
                if actual == test.valid && agrees {
                    passed += 1;
                    group_passed += 1;
                } else {
                    group_failed += 1;
                    failures.push(format!(
                        "{} > {} > {}: expected {}, got {} ({} errors)",
                        file.name,
                        group.description,
                        test.description,
                        test.valid,
                        actual,
                        errors.len()
                    ));
                }
            }
            if known && group_failed == 0 {
                stale.push(format!("{} > {}", file.name, group.description));
            }
            let _ = group_passed;
        }
    }

    println!(
        "conformance: {passed} of {total} cases pass, {} known-failure groups, {} files",
        KNOWN_FAILURES.len(),
        suite::suite_files().len()
    );

    if !stale.is_empty() {
        panic!(
            "these known failures now pass; remove them from KNOWN_FAILURES:\n  {}",
            stale.join("\n  ")
        );
    }
    let unexpected: Vec<&String> = failures
        .iter()
        .filter(|failure| {
            !KNOWN_FAILURES.iter().any(|(file, group)| {
                failure.starts_with(&format!("{file} > {group} >"))
                    || failure.starts_with(&format!("{file} > {group}:"))
            })
        })
        .collect();
    if !unexpected.is_empty() {
        panic!(
            "{} of {} tests failed, {} unexpected:\n  {}",
            total - passed,
            total,
            unexpected.len(),
            unexpected
                .iter()
                .take(40)
                .map(|failure| failure.as_str())
                .collect::<Vec<_>>()
                .join("\n  ")
        );
    }
    println!(
        "{passed} of {total} passed; {} known failures",
        failures.len()
    );
    assert_eq!(total, 4213, "the suite's test count changed");
    assert_eq!(passed, 4204, "the pass count changed");
}

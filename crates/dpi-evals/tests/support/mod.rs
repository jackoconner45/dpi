// Test support for the `evals_*` oracle tests: loading a fixture recorded from the original.
//
// `#![allow(dead_code)]` because each test binary uses a different subset.
#![allow(dead_code)]

/// `tests/fixtures/<name>`, recorded from the original TypeScript by a `tools/suites/evals_*.mjs`.
pub fn fixture(name: &str) -> serde_json::Value {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name);
    let text = std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("read {}: {error}", path.display()));
    serde_json::from_str(&text).unwrap_or_else(|error| panic!("parse {}: {error}", path.display()))
}

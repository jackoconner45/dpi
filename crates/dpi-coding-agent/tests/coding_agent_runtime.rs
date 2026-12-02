// The oracle: the coding agent's runtime entry shims against the original's answers.
//
// Every expectation in `tests/fixtures/coding_agent_runtime.json` was recorded by
// `tools/suites/coding_agent_runtime.mjs`, which imports the real TypeScript. Nothing here is a
// hand-written expectation.
//
// What makes the comparison fair rather than convenient:
//
//   * **The identity is compared as JSON**, so a member the original omits and the port writes, or
//     the reverse, is a failure. The suite records the version it read from the same `package.json`
//     the port reads, so the comparison is of the rule rather than of this checkout's version.
//   * **`StringEnum` is compared as JSON** for every combination of the optional members, including
//     the empty string the original's falsy spread drops.
//   * **The resolver is compared against the real `import.meta.resolve`**, specifier by specifier,
//     with the resolved path reduced to a repository-relative one. The alias table is replayed from
//     the fixture's copy of `tsconfig.json`'s `paths`, so a checkout whose tsconfig moved would
//     fail rather than silently resolve something else.
//   * **The sandbox environment is replayed from a controlled `/proc/self/environ`.** The suite runs
//     the module in a child with a fixed environment and records both the file text and the pairs it
//     recovered, so the port's parse is compared against a known input rather than this machine's.
//
// Two recorded cases have no Rust counterpart and are skipped with their reason: `typebox` is
// answered by Node's own resolver (the port's is `Ok(None)`, a handoff), and `node:fs` is a builtin
// the port never sees.

use std::path::{Path, PathBuf};

use dpi_coding_agent::bun::restore_sandbox_env::{parse_sandbox_environ, restored_sandbox_env};
use dpi_coding_agent::core::client_identity::get_client_identity;
use dpi_coding_agent::core::extensions::dpi_ai_extension_view::{StringEnumOptions, string_enum};
use dpi_coding_agent::experimental::source_resolver::{
    parse_source_aliases, resolve_source_specifier,
};
use serde_json::Value;

/// The checkout the TypeScript lives in, which is what a resolved path is relative to.
const SOURCE_ROOT: &str = "/home/malachi/pi";

fn fixture() -> Value {
    let path =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/coding_agent_runtime.json");
    let text = std::fs::read_to_string(&path)
        .expect("run tools/gen-golden.mjs coding_agent_runtime to create the fixture");
    serde_json::from_str(&text).expect("the fixture is JSON")
}

/// A JSON value as the text `JSON.stringify` would write.
fn json(value: &Value) -> String {
    serde_json::to_string(value).expect("a fixture value serialises")
}

#[test]
fn the_client_identity_is_the_originals() {
    let data = fixture();
    let expected = &data["clientIdentity"];
    let version = expected["version"].as_str().expect("the version");
    let identity = get_client_identity(version);
    assert_eq!(
        json(&serde_json::to_value(&identity).expect("an identity serialises")),
        json(&expected["identity"]),
        "getClientIdentity() for version {version}"
    );
}

#[test]
fn string_enum_builds_the_originals_schema() {
    let data = fixture();
    let cases = data["stringEnum"].as_array().expect("stringEnum cases");
    assert!(!cases.is_empty(), "the suite records no case");
    for case in cases {
        let values: Vec<&str> = case["values"]
            .as_array()
            .expect("values")
            .iter()
            .map(|value| value.as_str().expect("a value is a string"))
            .collect();
        let options = if case["options"].is_null() {
            StringEnumOptions::default()
        } else {
            StringEnumOptions {
                description: case["options"]["description"].as_str(),
                default: case["options"]["default"].as_str(),
            }
        };
        let schema = string_enum(&values, options);
        assert_eq!(
            json(&serde_json::to_value(&schema).expect("a schema serialises")),
            json(&case["schema"]),
            "StringEnum({values:?}, {})",
            json(&case["options"])
        );
    }
}

#[test]
fn the_source_resolver_resolves_like_the_original() {
    let data = fixture();
    let root = Path::new(SOURCE_ROOT);
    let paths: dpi_ai_core::JsonValue =
        serde_json::from_value(data["sourceResolver"]["paths"].clone())
            .expect("the fixture's tsconfig paths are JSON");
    let aliases = parse_source_aliases(&paths).expect("the tsconfig has one wildcard per pattern");
    let cases = data["sourceResolver"]["cases"]
        .as_array()
        .expect("resolver cases");
    assert!(!cases.is_empty(), "the suite records no case");

    let mut checked = 0;
    for case in cases {
        let specifier = case["specifier"].as_str().expect("a specifier");
        // `typebox` is an npm package Node resolves itself, and `node:fs` is a builtin: neither is
        // an alias, so the port hands the specifier back rather than answering for it.
        if specifier == "typebox" || specifier.starts_with("node:") {
            assert_eq!(
                resolve_source_specifier(&aliases, root, specifier),
                Ok(None),
                "resolveSourcePath({specifier:?}) is Node's to answer"
            );
            continue;
        }
        let resolved = resolve_source_specifier(&aliases, root, specifier);
        match case["error"].as_str() {
            Some(message) => {
                let error = match resolved {
                    Err(error) => error,
                    Ok(_) => panic!("{specifier} must be refused"),
                };
                assert_eq!(error.message(), message, "resolve({specifier:?})");
            }
            None => {
                let expected = PathBuf::from(SOURCE_ROOT)
                    .join(case["resolved"].as_str().expect("a resolved path"));
                let actual = match resolved {
                    Ok(Some(path)) => path,
                    Ok(None) => panic!("{specifier} must resolve, but is not an alias"),
                    Err(error) => panic!("{specifier} must resolve, but was refused: {error}"),
                };
                assert_eq!(actual, expected, "resolve({specifier:?})");
            }
        }
        checked += 1;
    }
    assert!(checked >= 8, "only {checked} resolver cases were compared");
}

#[test]
fn the_sandbox_environment_is_recovered_like_the_original() {
    let data = fixture();
    let environ = data["sandboxEnv"]["environ"]
        .as_str()
        .expect("the recorded /proc/self/environ text");
    let parsed = parse_sandbox_environ(environ.as_bytes());

    let cases = data["sandboxEnv"]["cases"]
        .as_array()
        .expect("sandbox cases");
    assert_eq!(cases.len(), 3, "the suite records three guards");
    for case in cases {
        let pairs: Vec<(String, String)> = case["pairs"]
            .as_array()
            .expect("pairs")
            .iter()
            .map(|pair| {
                let pair = pair.as_array().expect("a pair");
                (
                    pair[0].as_str().expect("a name").to_owned(),
                    pair[1].as_str().expect("a value").to_owned(),
                )
            })
            .collect();
        let name = case["name"].as_str().expect("a case name");
        let current: std::collections::BTreeMap<String, String> = match name {
            "bun-empty" => std::collections::BTreeMap::new(),
            "not-bun" => std::collections::BTreeMap::new(),
            "bun-already-set" => [("KEPT".to_owned(), "yes".to_owned())]
                .into_iter()
                .collect(),
            other => panic!("unknown sandbox case {other}"),
        };
        let is_bun = name != "not-bun";
        let restored = restored_sandbox_env(is_bun, &current, environ.as_bytes());
        let actual: Vec<(String, String)> = restored.unwrap_or(current).into_iter().collect();
        assert_eq!(actual, pairs, "restoreSandboxEnv() for {name}");
    }

    // The parse the original performs is the same one every guard reads, so it is compared once.
    let bun_empty = cases
        .iter()
        .find(|case| case["name"] == "bun-empty")
        .expect("the bun-empty case");
    let expected: Vec<(String, String)> = bun_empty["pairs"]
        .as_array()
        .expect("pairs")
        .iter()
        .map(|pair| {
            let pair = pair.as_array().expect("a pair");
            (
                pair[0].as_str().expect("a name").to_owned(),
                pair[1].as_str().expect("a value").to_owned(),
            )
        })
        .collect();
    assert_eq!(parsed.into_iter().collect::<Vec<_>>(), expected);
}

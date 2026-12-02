// The oracle: `core/source-info.ts` against the original's answers.
//
// Every expectation in `tests/fixtures/coding_agent_prompt.json`'s `sourceInfo` member was recorded
// by `tools/suites/coding_agent_prompt.mjs`, which imports the real TypeScript.
//
// What makes the comparison fair rather than convenient:
//
//   * `getResourcePathKey` is compared under both platform spellings. The Windows case is recorded
//     by redefining `process.platform` around the call, which is why a case whose path exists is
//     canonicalized on this machine but folded for Windows here as well.
//   * A `SourceInfo` is compared member by member *and* by member order, because an extension reads
//     the object and a reader that prints it sees `JSON.stringify`'s order; `changelogPath` and
//     `baseDir` must be absent, not empty, when the original omits them.
//   * The synthetic-path cases include the asymmetry the original has: `<unterminated` is a
//     synthetic path with no source, because the two checks test different things.
//
// One case is deliberately not in the fixture: a *relative* real path. `getResourcePathKey` resolves
// that against `process.cwd()`, so the recorded key would name the generator's directory rather than
// a property of the port. The suite records only absolute paths and synthetic ones, both of which are
// cwd-independent.

use dpi_ai_core::JsonValue;
use dpi_coding_agent::core::source_info::{
    PathMetadata, SourceInfo, SourceOrigin, SourceScope, SyntheticSourceInfoOptions,
    create_source_info, create_synthetic_source_info, get_resource_path_key,
    get_source_package_key, get_synthetic_path_source, is_synthetic_path,
};
use dpi_coding_agent::utils::paths::PathPlatform;
use serde_json::Value;

fn fixture() -> Value {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/coding_agent_prompt.json");
    let text = std::fs::read_to_string(&path)
        .expect("run tools/gen-golden.mjs coding_agent_prompt to create the fixture");
    serde_json::from_str(&text).expect("the fixture is JSON")
}

fn scope(name: &str) -> SourceScope {
    match name {
        "user" => SourceScope::User,
        "project" => SourceScope::Project,
        "temporary" => SourceScope::Temporary,
        other => panic!("unexpected scope {other}"),
    }
}

fn origin(name: &str) -> SourceOrigin {
    match name {
        "package" => SourceOrigin::Package,
        "top-level" => SourceOrigin::TopLevel,
        other => panic!("unexpected origin {other}"),
    }
}

fn optional(value: &Value, key: &str) -> Option<String> {
    value.get(key).and_then(Value::as_str).map(str::to_owned)
}

/// Compare a built [`SourceInfo`] to the recorded object, including which members are present.
fn assert_source_info(info: &SourceInfo, expected: &Value, label: &str) {
    let JsonValue::Object(object) = info.to_json() else {
        panic!("to_json must be an object");
    };
    let mut expected_keys: Vec<&str> = vec!["path", "source", "scope", "origin"];
    if expected.get("baseDir").is_some() {
        expected_keys.push("baseDir");
    }
    if expected.get("changelogPath").is_some() {
        expected_keys.push("changelogPath");
    }
    assert_eq!(
        object
            .iter_in_property_order()
            .map(|(name, _)| name)
            .collect::<Vec<_>>(),
        expected_keys,
        "{label}: member order and presence"
    );
    for key in &expected_keys {
        assert_eq!(
            object.get(key),
            Some(&JsonValue::from(expected[*key].clone())),
            "{label}: member {key}"
        );
    }
}

#[test]
fn synthetic_paths_name_their_source_like_the_original() {
    let data = fixture();
    for case in data["sourceInfo"]["syntheticSource"]
        .as_array()
        .expect("cases")
    {
        let path = case["path"].as_str().expect("path");
        assert_eq!(
            get_synthetic_path_source(path),
            optional(case, "source"),
            "getSyntheticPathSource({path:?})"
        );
        assert_eq!(
            is_synthetic_path(path),
            case["isSynthetic"].as_bool().expect("isSynthetic"),
            "isSyntheticPath({path:?})"
        );
    }
}

#[test]
fn resource_keys_follow_each_platform() {
    let data = fixture();
    for case in data["sourceInfo"]["resourceKeys"]
        .as_array()
        .expect("cases")
    {
        let path = case["path"].as_str().expect("path");
        assert_eq!(
            get_resource_path_key(path, PathPlatform::Posix),
            case["posix"].as_str().expect("posix"),
            "getResourcePathKey({path:?}) on posix"
        );
        assert_eq!(
            get_resource_path_key(path, PathPlatform::Windows),
            case["windows"].as_str().expect("windows"),
            "getResourcePathKey({path:?}) on win32"
        );
    }
}

#[test]
fn package_keys_are_the_original_json() {
    let data = fixture();
    for case in data["sourceInfo"]["packageKeys"].as_array().expect("cases") {
        let identity = dpi_coding_agent::core::source_info::SourcePackageIdentity {
            source: case["source"].as_str().expect("source").to_owned(),
            scope: scope(case["scope"].as_str().expect("scope")),
        };
        assert_eq!(
            get_source_package_key(&identity),
            case["key"].as_str().expect("key"),
            "getSourcePackageKey({})",
            identity.source
        );
    }
}

#[test]
fn synthetic_source_info_keeps_the_original_members() {
    let data = fixture();
    for case in data["sourceInfo"]["synthetic"].as_array().expect("cases") {
        let options = &case["options"];
        let mut built =
            SyntheticSourceInfoOptions::new(options["source"].as_str().expect("source"));
        if let Some(name) = options.get("scope") {
            built.scope = scope(name.as_str().expect("scope"));
        }
        if let Some(name) = options.get("origin") {
            built.origin = origin(name.as_str().expect("origin"));
        }
        built.base_dir = optional(options, "baseDir");
        built.changelog_path = optional(options, "changelogPath");
        let path = case["path"].as_str().expect("path");
        let info = create_synthetic_source_info(path, &built);
        assert_source_info(
            &info,
            &case["info"],
            &format!("createSyntheticSourceInfo({path:?})"),
        );
    }
}

#[test]
fn created_source_info_drops_an_empty_changelog() {
    let data = fixture();
    for case in data["sourceInfo"]["created"].as_array().expect("cases") {
        let metadata = &case["metadata"];
        let built = PathMetadata {
            source: metadata["source"].as_str().expect("source").to_owned(),
            scope: scope(metadata["scope"].as_str().expect("scope")),
            origin: origin(metadata["origin"].as_str().expect("origin")),
            base_dir: optional(metadata, "baseDir"),
            changelog_path: optional(metadata, "changelogPath"),
            package_root: None,
        };
        let path = case["path"].as_str().expect("path");
        let info = create_source_info(path, &built);
        assert_source_info(&info, &case["info"], &format!("createSourceInfo({path:?})"));
        assert_eq!(
            info.changelog_path,
            optional(metadata, "changelogPath").filter(|changelog| !changelog.is_empty()),
            "an empty changelogPath is dropped"
        );
    }
}

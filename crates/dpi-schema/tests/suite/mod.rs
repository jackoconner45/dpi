// The official JSON-Schema-Test-Suite, drafts 2020-12 and 7, read from the copy the TypeScript package
// already ships.
//
// The suite is not duplicated: `SUITE` points into the original package's `test/fixtures`, so the two
// ports of the same language are held to the same 1.6 MB of cases. `DPI_SCHEMA_SUITE` overrides the path,
// which is how the conformance test is run when the original package is somewhere else.

use std::path::PathBuf;

use dpi_schema::{JsonSchema, Value, json};

/// The vendored suite's root: `tests/`, `remotes/` and the meta-schemas.
pub fn suite_root() -> PathBuf {
    match std::env::var("DPI_SCHEMA_SUITE") {
        Ok(path) => PathBuf::from(path),
        Err(_) => PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../..")
            .join("dpi/packages/schema/test/fixtures/json-schema-test-suite"),
    }
}

/// The meta-schemas the suite's documents reference.
pub fn meta_root() -> PathBuf {
    suite_root().join("../meta-schemas")
}

/// One test file: its path below `tests/`, the draft it belongs to, and its groups.
pub struct SuiteFile {
    /// The file's path below `tests/`, without `.json`, such as `draft2020-12/ref`.
    pub name: String,
    /// The draft whose semantics apply.
    pub draft: dpi_schema::Draft,
    /// Whether this file is under `optional/format/`, which is where formats are asserted.
    pub asserts_format: bool,
    /// The groups in the file.
    pub groups: Vec<SuiteGroup>,
}

/// A schema with values and whether each is valid.
pub struct SuiteGroup {
    /// The group's description.
    pub description: String,
    /// The schema the values are checked against.
    pub schema: JsonSchema,
    /// The values and the suite's expected verdict.
    pub tests: Vec<SuiteTest>,
}

/// One test of a group.
pub struct SuiteTest {
    /// The test's description.
    pub description: String,
    /// The value to check.
    pub data: Value,
    /// What the suite says the verdict is. The conformance and errors tests both read it, but they
    /// are separate binaries, so each sees a "never read" warning for the other's use.
    #[allow(dead_code)]
    pub valid: bool,
}

/// Every test file of drafts 2020-12 and 7, in path order.
pub fn suite_files() -> Vec<SuiteFile> {
    let root = suite_root();
    assert!(
        root.is_dir(),
        "the JSON-Schema-Test-Suite is not at {}; set DPI_SCHEMA_SUITE",
        root.display()
    );
    let mut files = Vec::new();
    for (directory, draft) in [
        ("draft2020-12", dpi_schema::Draft::Draft2020_12),
        ("draft7", dpi_schema::Draft::Seven),
    ] {
        let mut paths = json_files(&root.join("tests").join(directory));
        paths.sort();
        for path in paths {
            let name = path
                .strip_prefix(root.join("tests"))
                .expect("under tests/")
                .with_extension("")
                .to_string_lossy()
                .replace('\\', "/");
            let text = std::fs::read_to_string(&path).expect("readable test file");
            let document = json::parse(&text).expect("the suite is valid JSON");
            let Some(groups) = document.as_array() else {
                panic!("{} is not an array of groups", path.display());
            };
            files.push(SuiteFile {
                asserts_format: name.contains("/optional/format/"),
                name,
                draft,
                groups: groups
                    .iter()
                    .map(|group| SuiteGroup {
                        description: string_of(group.get("description")),
                        schema: JsonSchema::from(
                            group.get("schema").expect("a group has a schema"),
                        ),
                        tests: group
                            .get("tests")
                            .and_then(Value::as_array)
                            .expect("a group has tests")
                            .iter()
                            .map(|test| SuiteTest {
                                description: string_of(test.get("description")),
                                data: test.get("data").expect("a test has data").clone(),
                                valid: matches!(test.get("valid"), Some(Value::Bool(true))),
                            })
                            .collect(),
                    })
                    .collect(),
            });
        }
    }
    files
}

/// The documents the tests reference, by URI.
///
/// The original registers every file under `remotes/` at `http://localhost:1234/<path>` and adds the
/// meta-schemas the suite's `$ref`s name. The same URIs are registered here, from the same files.
pub fn suite_schemas() -> Vec<(String, JsonSchema)> {
    let remotes = suite_root().join("remotes");
    let meta = meta_root();
    let mut schemas = Vec::new();
    let mut paths = json_files(&remotes);
    paths.sort();
    for path in paths {
        let uri = path
            .strip_prefix(&remotes)
            .expect("under remotes/")
            .to_string_lossy()
            .replace('\\', "/");
        let schema = read_schema(&path);
        schemas.push((format!("http://localhost:1234/{uri}"), schema));
    }
    schemas.push((
        "http://json-schema.org/draft-07/schema".to_string(),
        read_schema(&meta.join("draft-07-schema.json")),
    ));
    schemas.push((
        "https://json-schema.org/draft/2020-12/schema".to_string(),
        read_schema(&meta.join("draft2020-12-schema.json")),
    ));
    for vocabulary in [
        "core",
        "applicator",
        "unevaluated",
        "validation",
        "meta-data",
        "format-annotation",
        "content",
    ] {
        schemas.push((
            format!("https://json-schema.org/draft/2020-12/meta/{vocabulary}"),
            read_schema(&meta.join(format!("draft2020-12-meta-{vocabulary}.json"))),
        ));
    }
    schemas
}

fn read_schema(path: &std::path::Path) -> JsonSchema {
    let text =
        std::fs::read_to_string(path).unwrap_or_else(|error| panic!("{}: {error}", path.display()));
    JsonSchema::from(json::parse(&text).expect("valid JSON"))
}

fn string_of(value: Option<&Value>) -> String {
    value
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

fn json_files(directory: &std::path::Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(directory) else {
        return out;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            out.extend(json_files(&path));
        } else if path
            .extension()
            .is_some_and(|extension| extension == "json")
        {
            out.push(path);
        }
    }
    out
}

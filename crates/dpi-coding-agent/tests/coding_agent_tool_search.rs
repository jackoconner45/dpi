// The oracle: the search, listing and shell tools against the original's recorded answers.
//
// `tools/suites/coding_agent_tool_search.mjs` imports the real `core/tools/{grep,find,ls,powershell}.ts`
// and runs them over a temp tree, so nothing here is a hand-written expectation. The grep and ls groups
// are *end to end*: the test recreates the same tree, runs the port's tool through its `AgentTool`
// surface, and compares the model-visible text and `details` with what the original produced.
//
// That means the comparison covers the whole path - `ensureTool`'s resolution of `rg`, the argument
// vector, the JSON line protocol, the trailing context at the match limit, the long-line cut, the path
// relativisation and the notice wording - rather than a reimplementation of any one of them. `rg` must
// be installed, which it is on this machine and on any machine a coding agent runs on; a machine without
// it fails the grep groups rather than skipping them, because a silently skipped oracle is worse than a
// red one.
//
// What the fixture does not cover is stated at each test.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::Value;

use dpi_agent::ToolExecution;
use dpi_coding_agent::CancelToken;
use dpi_coding_agent::core::tools::find::{GlobPattern, relativize_find_result_path};
use dpi_coding_agent::core::tools::grep::create_grep_tool;
use dpi_coding_agent::core::tools::index::{
    ALL_TOOL_NAMES, ToolName, create_all_tools, create_coding_tools, create_read_only_tools,
};
use dpi_coding_agent::core::tools::ls::create_ls_tool;
use dpi_coding_agent::core::tools::powershell::create_power_shell_tool_definition;

const FIXTURE: &str = include_str!("fixtures/coding_agent_tool_search.json");

fn fixture() -> Value {
    serde_json::from_str(FIXTURE).expect("the tool search fixture parses")
}

fn cases<'a>(data: &'a Value, group: &str) -> &'a [Value] {
    data[group]
        .as_array()
        .unwrap_or_else(|| panic!("fixture group {group} is a list"))
}

fn expected(case: &Value) -> Value {
    let text = case["expected"]
        .as_str()
        .unwrap_or_else(|| panic!("case {} has an expected string", case["name"]));
    serde_json::from_str(text)
        .unwrap_or_else(|error| panic!("case {} expected JSON: {error}", case["name"]))
}

fn assert_case(group: &str, case: &Value, actual: Value) {
    assert_eq!(
        actual,
        expected(case),
        "{group} / {} produced a different answer:\nexpected {}\n     got {}",
        case["name"],
        expected(case),
        actual
    );
}

/// The temp tree the suite created, with the same files at the same relative paths.
///
/// A freshly created directory each run, so two test processes cannot see each other's files. The
/// recorded answers were produced in a directory of the same shape, and every absolute path in a
/// recorded answer was normalised to `<cwd>` by the suite.
struct Tree {
    root: PathBuf,
}

impl Tree {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!(
            "dpi-tool-search-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("src")).expect("the source directory is created");
        std::fs::write(root.join("src/a.ts"), "alpha\nfoo bar\nfoo baz\nfoo qux\n")
            .expect("a file");
        std::fs::write(root.join("b.ts"), "foo at the root\n").expect("a file");
        std::fs::write(root.join("src/long.txt"), format!("{}\n", "z".repeat(600)))
            .expect("a file");
        let many = (0..12)
            .map(|index| format!("needle {index}\n"))
            .collect::<String>();
        std::fs::write(root.join("many.txt"), many).expect("a file");
        std::fs::write(root.join("context.txt"), "one\ntwo\nneedle\nthree\nfour\n")
            .expect("a file");
        std::fs::write(root.join("Case.txt"), "FOO upper\n").expect("a file");

        std::fs::create_dir_all(root.join("listing")).expect("the listing directory is created");
        for name in ["b.txt", "A.txt", "c.txt", "B.txt", ".hidden"] {
            std::fs::write(root.join("listing").join(name), "").expect("a file");
        }
        std::fs::create_dir_all(root.join("listing/sub")).expect("the nested directory is created");
        Self { root }
    }

    /// The root as the tools see it: absolute, with no trailing separator.
    fn path(&self) -> String {
        self.root.to_string_lossy().into_owned()
    }
}

impl Drop for Tree {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// Replaces the temp root with `<cwd>`, as the suite did before recording.
fn normalize(value: &str, root: &str) -> String {
    value.replace(root, "<cwd>")
}

/// A tool result in the fixture's shape.
///
/// The text's lines are sorted, which is what the suite recorded for grep: ripgrep's walker is parallel,
/// so the order of matches across files is not stable between runs, and sorting makes the answer a
/// property of the search rather than of one run's scheduling. The order *within* a file is its line
/// order, and every limit case is single-file, so nothing the tool decides is hidden by the sort.
fn result_shape(result: &dpi_agent::AgentToolResult, root: &str) -> Value {
    let text = result
        .content
        .iter()
        .map(|block| match block {
            dpi_ai_core::content::UserContentBlock::Text(text) => text.text.clone(),
            dpi_ai_core::content::UserContentBlock::Image(_) => "[image]".to_owned(),
        })
        .collect::<String>();
    // The notice block is a suffix rather than a line, so it is split off before sorting.
    let (body, notice) = match text.rfind("\n\n[") {
        Some(marker) => (&text[..marker], &text[marker..]),
        None => (text.as_str(), ""),
    };
    let mut lines: Vec<&str> = body.split('\n').collect();
    lines.sort_unstable();
    let sorted = format!("{}{notice}", lines.join("\n"));
    serde_json::json!({
        "text": normalize(&sorted, root),
        "details": result.details.as_ref().and_then(|details| {
            let text = normalize(&details.to_json_text(), root);
            serde_json::from_str::<Value>(&text).ok()
        }),
    })
}

/// A call's outcome, as the suite's `attempt` recorded it.
fn outcome(
    result: Result<dpi_agent::AgentToolResult, dpi_agent::ToolFailure>,
    root: &str,
) -> Value {
    match result {
        Ok(result) => serde_json::json!({ "ok": true, "value": result_shape(&result, root) }),
        Err(failure) => {
            serde_json::json!({ "ok": false, "error": normalize(&failure.message, root) })
        }
    }
}

/// Runs one tool with the given arguments, as `execute` would.
async fn call(
    tool: &Arc<dyn dpi_agent::AgentTool>,
    arguments: Value,
) -> Result<dpi_agent::AgentToolResult, dpi_agent::ToolFailure> {
    let arguments = dpi_ai_core::JsonValue::from(arguments);
    tool.execute(ToolExecution {
        tool_call_id: "call",
        arguments,
        signal: CancelToken::new(),
        on_update: None,
    })
    .await
}

#[test]
fn grep_matches_the_original_end_to_end() {
    let data = fixture();
    let tree = Tree::new();
    let root = tree.path();
    let tool = create_grep_tool(&root, Default::default());
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a runtime");
    for case in cases(&data, "grepTool") {
        let params = case["input"]["params"].clone();
        let result = runtime.block_on(call(&tool, params));
        assert_case("grepTool", case, outcome(result, &root));
    }
}

#[test]
fn ls_matches_the_original_end_to_end() {
    let data = fixture();
    let tree = Tree::new();
    let root = tree.path();
    let tool = create_ls_tool(&root, Default::default());
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a runtime");
    for case in cases(&data, "lsTool") {
        let params = case["input"]["params"].clone();
        let result = runtime.block_on(call(&tool, params));
        assert_case("lsTool", case, outcome(result, &root));
    }
}

#[test]
fn a_find_result_is_relativised_like_the_original() {
    let data = fixture();
    for case in cases(&data, "relativize") {
        let input = &case["input"];
        let result_path = input["resultPath"].as_str().expect("a result path");
        let search_path = input["searchPath"].as_str().expect("a search path");
        // The suite's paths are absolute POSIX paths under /work, which is where the port must agree.
        assert_case(
            "relativize",
            case,
            Value::String(relativize_find_result_path(result_path, search_path)),
        );
    }
}

#[test]
fn the_glob_matcher_agrees_with_minimatch_on_the_patterns_the_tool_documents() {
    let data = fixture();
    for case in cases(&data, "glob") {
        let pattern = case["input"]["pattern"].as_str().expect("a pattern");
        let path = case["input"]["path"].as_str().expect("a path");
        // The suite applied the tool's own Windows option set: `dot: true, noext: true`, and `nocase`
        // only for the case-insensitive cases. It also applied the construction the tool performs
        // before matching - a trailing `/**` becomes `/**/*`, because minimatch's `src/**` matches
        // `src` itself and fd's does not - so the substituted pattern is what both sides compare.
        let nocase = case["name"].as_str().is_some_and(|name| name == "nocase");
        let anchored = match pattern.strip_suffix("/**") {
            Some(prefix) => format!("{prefix}/**/*"),
            None => pattern.to_owned(),
        };
        let matcher = GlobPattern::new(&anchored, nocase);
        assert_case("glob", case, Value::Bool(matcher.matches(path)));
    }
}

#[test]
fn the_powershell_definition_matches_the_original() {
    let data = fixture();
    for case in cases(&data, "powershell") {
        let definition = create_power_shell_tool_definition("/work", Default::default());
        let declaration = definition.definition;
        let parameters: Value = serde_json::from_str(
            &dpi_coding_agent::typebox::to_json_schema(&declaration.parameters).to_json_text(),
        )
        .expect("the schema is JSON");
        let mut contribution = serde_json::Map::new();
        contribution.insert(
            "snippet".to_owned(),
            Value::String(
                declaration
                    .prompt_snippet
                    .clone()
                    .expect("the tool declares a snippet"),
            ),
        );
        contribution.insert(
            "guidelines".to_owned(),
            Value::Array(
                declaration
                    .prompt_guidelines
                    .iter()
                    .map(|line| Value::String(line.clone()))
                    .collect(),
            ),
        );
        assert_case(
            "powershell",
            case,
            serde_json::json!({
                "name": declaration.name,
                "label": declaration.label,
                "description": declaration.description,
                "promptSnippet": declaration.prompt_snippet,
                "promptGuidelines": declaration.prompt_guidelines,
                "parameters": parameters,
                "contribution": contribution,
            }),
        );
    }
}

#[test]
fn the_tool_name_set_is_the_originals() {
    let names: Vec<&str> = ALL_TOOL_NAMES.iter().map(|name| name.as_str()).collect();
    assert_eq!(
        names,
        vec![
            "read",
            "bash",
            "powershell",
            "edit",
            "write",
            "grep",
            "find",
            "ls"
        ]
    );
    for name in ALL_TOOL_NAMES {
        assert_eq!(ToolName::parse(name.as_str()), Some(name));
    }
    assert_eq!(ToolName::parse("Read"), None, "the spelling is exact");
}

#[test]
fn the_read_only_and_coding_subsets_are_the_originals() {
    let coding: Vec<String> = create_coding_tools("/work", Default::default())
        .iter()
        .map(|tool| tool.name().to_owned())
        .collect();
    assert_eq!(coding, vec!["read", "bash", "edit", "write"]);

    let read_only: Vec<String> = create_read_only_tools("/work", Default::default())
        .iter()
        .map(|tool| tool.name().to_owned())
        .collect();
    assert_eq!(read_only, vec!["read", "grep", "find", "ls"]);
    for name in ["edit", "write", "bash", "powershell"] {
        assert!(
            !read_only.contains(&name.to_owned()),
            "{name} must not be in the read-only subset"
        );
    }

    let all: Vec<String> = create_all_tools("/work", Default::default())
        .into_iter()
        .map(|(_, tool)| tool.name().to_owned())
        .collect();
    assert_eq!(
        all,
        vec![
            "read",
            "bash",
            "powershell",
            "edit",
            "write",
            "grep",
            "find",
            "ls"
        ]
    );
}

/// The suite's temp root is embedded in nothing, which this asserts so a fixture that leaked one fails
/// rather than silently comparing two different directories.
#[test]
fn the_fixture_holds_no_absolute_temp_path() {
    let data = fixture();
    for group in ["grepTool", "lsTool", "powershell"] {
        for case in cases(&data, group) {
            let text = case["expected"].as_str().expect("an expected string");
            assert!(
                !text.contains("dpi-search-tools-"),
                "{group} / {} leaked a temp path",
                case["name"]
            );
            assert!(
                !text.contains("/tmp/"),
                "{group} / {} leaked a temp path",
                case["name"]
            );
        }
    }
    assert!(
        Path::new("/").is_absolute(),
        "the relativisation cases assume an absolute root"
    );
}

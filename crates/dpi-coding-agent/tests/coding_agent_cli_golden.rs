// The CLI's non-interactive surfaces against the original's own bytes.
//
// Every expectation in `tests/fixtures/coding_agent_cli_golden.json` was recorded by
// `tools/suites/coding_agent_cli_golden.mjs`, which spawns `packages/coding-agent/src/cli.ts` once per
// scenario and keeps stdout, stderr and the exit code unchanged. This test runs the ported binary
// (`CARGO_BIN_EXE_dpi`) with the same arguments, working directory and environment and compares all
// three byte for byte; the temporary root is written as `<root>` on both sides so paths match.
//
// What each scenario pins down:
//
//   * `--help` whole, and again with three extension-registered flags. The second is where the
//     `padEnd(30)` column and the ` <value>` suffix of a string flag live, and where a port that drops
//     a flag's `description` writes `Registered by <path>` instead.
//   * `--version`.
//   * `--list-models` (ordering by `localeCompare`, the UTF-16-padded columns, the token counts), its
//     fuzzy search, a search with no match, and an empty catalogue.
//   * `config --help`, the five package command help pages, and the package refusal paths that touch
//     neither npm nor the network.
//   * The auth refusal paths and the two credential prints a `models.json` API key answers.
//   * `--export` of a fixed session: the line printed, and the HTML written. The document is compared
//     whole except for the theme variable block, which this port emits in sorted order because its
//     theme colours are a `BTreeMap` where the original's follow the theme record's insertion order
//     (the same recorded deviation as `coding_agent_export_html.rs`). The recorded order is asserted
//     as a name set, so the deviation stays visible and cannot grow.
//
// `--mode json` is deliberately absent: its first line is the session header, whose `id` is a fresh
// UUIDv7 and whose `timestamp` is the wall clock, so two runs of the *original* differ there too. The
// header's presence is covered by `coding_agent_print_host.rs`.

use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::Value;

fn fixture() -> Value {
    let path =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/coding_agent_cli_golden.json");
    let text = std::fs::read_to_string(&path)
        .expect("regenerate with tools/suites/coding_agent_cli_golden.mjs");
    serde_json::from_str(&text).expect("the fixture is JSON")
}

/// A directory tree the scenarios run against, holding the same files the suite wrote.
struct Tree {
    root: PathBuf,
}

impl Tree {
    fn new(fixture: &Value) -> Self {
        let path = std::env::temp_dir().join(format!(
            "dpi-cli-golden-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|elapsed| elapsed.as_nanos())
                .unwrap_or_default()
        ));
        std::fs::create_dir_all(&path).expect("temporary root");
        let tree = Self { root: path };
        for directory in ["home", "project", "agent", "agent-empty", "ext", "export"] {
            std::fs::create_dir_all(tree.root.join(directory)).expect("a scenario directory");
        }
        tree.write("ext/flags.js", EXTENSION_FLAGS);
        tree.write("agent/models.json", MODELS_JSON);
        let session = fixture["export"]["session"]
            .as_str()
            .expect("the recorded session")
            .replace("<root>", &tree.root_text());
        tree.write("project/session.jsonl", &session);
        tree.write("export/session.jsonl", &session);
        tree
    }

    fn root_text(&self) -> String {
        self.root.to_string_lossy().into_owned()
    }

    fn write(&self, relative: &str, text: &str) {
        let path = self.root.join(relative);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("a parent directory");
        }
        std::fs::write(path, text).expect("a scenario file");
    }

    fn path(&self, relative: &str) -> PathBuf {
        self.root.join(relative)
    }

    /// The port's package root: the repository the crate was compiled in, which is what
    /// `config::get_package_dir` resolves the user-facing docs against.
    fn package_root(&self) -> String {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(Path::parent)
            .map(|root| root.to_string_lossy().into_owned())
            .unwrap_or_default()
    }

    /// Runs the ported binary the way the suite ran the original, in `relative_cwd`.
    fn run(&self, argv: &[String], agent: &str, relative_cwd: &str) -> Run {
        let output = Command::new(env!("CARGO_BIN_EXE_dpi"))
            .args(argv)
            .current_dir(self.path(relative_cwd))
            .env_clear()
            .env("PATH", std::env::var("PATH").unwrap_or_default())
            .env("HOME", self.path("home"))
            .env("DPI_OFFLINE", "1")
            .env("DPI_CODING_AGENT_DIR", self.path(agent))
            .output()
            .expect("the ported binary runs");
        Run {
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
            exit_code: output.status.code().unwrap_or(-1),
        }
    }
}

impl Drop for Tree {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

struct Run {
    stdout: String,
    stderr: String,
    exit_code: i32,
}

impl Run {
    /// The run with this tree's root written as `<root>` and the port's package root as `<package>`,
    /// which is how the fixture records paths.
    fn stripped(&self, tree: &Tree) -> (String, String) {
        let root = tree.root_text();
        let package = tree.package_root();
        (
            self.stdout
                .replace(&root, "<root>")
                .replace(&package, "<package>"),
            self.stderr
                .replace(&root, "<root>")
                .replace(&package, "<package>"),
        )
    }
}

fn agent_dir(tree: &Tree, name: &str) -> String {
    tree.path(if name == "models" {
        "agent"
    } else {
        "agent-empty"
    })
    .to_string_lossy()
    .into_owned()
}

/// The recorded arguments, with the root placeholder expanded.
fn argv(tree: &Tree, recorded: &Value) -> Vec<String> {
    recorded
        .as_array()
        .expect("argv is an array")
        .iter()
        .map(|argument| {
            argument
                .as_str()
                .expect("an argument is a string")
                .replace("<root>", &tree.root_text())
        })
        .collect()
}

/// Every scenario the suite recorded except the extension-flag help page, which has a known gap that
/// `the_extension_flag_help_section_is_named_as_a_gap` records.
#[test]
fn the_ported_cli_prints_what_the_original_prints() {
    let fixture = fixture();
    let tree = Tree::new(&fixture);
    let scenarios = fixture["scenarios"].as_array().expect("scenarios");
    assert_eq!(scenarios.len(), 26, "the fixture's scenario count");

    let mut failures: Vec<String> = Vec::new();
    let mut compared = 0;
    for scenario in scenarios {
        let name = scenario["name"].as_str().expect("a name");
        if name == EXTENSION_FLAGS_SCENARIO {
            continue;
        }
        compared += 1;
        let argv = argv(&tree, &scenario["argv"]);
        let agent = agent_dir(&tree, scenario["agent"].as_str().expect("an agent"));
        let run = tree.run(&argv, &agent, "project");
        let expected_stdout = scenario["stdout"].as_str().expect("recorded stdout");
        let expected_stderr = scenario["stderr"].as_str().expect("recorded stderr");
        let expected_code = scenario["exitCode"].as_i64().expect("a recorded exit code");

        if run.exit_code != i32::try_from(expected_code).unwrap_or(-1) {
            failures.push(format!(
                "{name}: exit code {} but the original exits {expected_code}",
                run.exit_code
            ));
        }
        let (stdout, stderr) = run.stripped(&tree);
        if stdout != expected_stdout {
            failures.push(format!(
                "{name}: stdout differs\n--- original ---\n{expected_stdout}\n--- port ---\n{stdout}"
            ));
        }
        if stderr != expected_stderr {
            failures.push(format!(
                "{name}: stderr differs\n--- original ---\n{expected_stderr}\n--- port ---\n{stderr}"
            ));
        }
    }

    assert_eq!(compared, 25, "every scenario but the named gap is compared");
    assert!(
        failures.is_empty(),
        "{} scenario(s) differ:\n\n{}",
        failures.len(),
        failures.join("\n\n")
    );
}

/// The `--help` extension-flag section: each flag's own description, and a ` <value>` suffix for a
/// string flag.
#[test]
fn the_extension_flag_help_section_shows_the_declared_description() {
    let fixture = fixture();
    let tree = Tree::new(&fixture);
    let scenario = fixture["scenarios"]
        .as_array()
        .expect("scenarios")
        .iter()
        .find(|scenario| scenario["name"].as_str() == Some(EXTENSION_FLAGS_SCENARIO))
        .expect("the recorded help_extension_flags scenario")
        .clone();
    let run = tree.run(
        &argv(&tree, &scenario["argv"]),
        &agent_dir(&tree, "models"),
        "project",
    );
    let (port, stderr) = run.stripped(&tree);
    assert_eq!(stderr, "");
    assert_eq!(run.exit_code, 0);

    let original = scenario["stdout"].as_str().expect("recorded stdout");
    // Everything outside the section is byte-identical.
    assert_eq!(
        without_flag_section(&port),
        without_flag_section(original),
        "the page outside the extension-flag section"
    );

    let original_flags = flag_lines(original);
    let port_flags = flag_lines(&port);
    assert_eq!(port_flags.len(), original_flags.len(), "{port_flags:?}");
    for (original_line, port_line) in original_flags.iter().zip(&port_flags) {
        assert_eq!(
            original_line.0, port_line.0,
            "the flag's name and value suffix"
        );
        // The flag's own description, not the `Registered by <path>` fallback the registration used
        // to carry when the bridge dropped the declared text.
        assert_eq!(
            port_line.1, original_line.1,
            "the flag's declared description: {port_line:?}"
        );
    }
}

/// The page with its `Extension CLI Flags:` section (through the blank line after it) removed.
fn without_flag_section(text: &str) -> String {
    let Some((before, after)) = text.split_once("Extension CLI Flags:") else {
        return text.to_owned();
    };
    let rest = after
        .find("\n\nExamples:")
        .map(|index| &after[index..])
        .unwrap_or_default();
    format!("{before}{rest}")
}

/// `(padded name column, description)` per section line, split at the original's `padEnd(30)`.
fn flag_lines(text: &str) -> Vec<(String, String)> {
    let Some(section) = text.split("Extension CLI Flags:").nth(1) else {
        return Vec::new();
    };
    let section = section.split("\n\nExamples:").next().unwrap_or(section);
    section
        .lines()
        .filter(|line| line.starts_with("  --"))
        .map(|line| {
            let body = &line["  ".len()..];
            let split = body.len().min(30);
            let (padded, description) = body.split_at(split);
            (
                padded.trim_end().to_owned(),
                description.trim_start().to_owned(),
            )
        })
        .collect()
}

const EXTENSION_FLAGS_SCENARIO: &str = "help_extension_flags";

/// The exported document, byte for byte apart from the one recorded deviation.
#[test]
fn the_exported_html_is_the_original_document() {
    let fixture = fixture();
    let tree = Tree::new(&fixture);
    let recorded = &fixture["export"];
    let expected_html = recorded["html"].as_str().expect("the recorded document");
    let agent = agent_dir(&tree, "models");

    let run = tree.run(&argv(&tree, &recorded["argv"]), &agent, "export");
    let (stdout, stderr) = run.stripped(&tree);
    assert_eq!(stdout, recorded["stdout"].as_str().expect("stdout"));
    assert_eq!(stderr, recorded["stderr"].as_str().expect("stderr"));
    assert_eq!(run.exit_code, 0);

    let output_name = recorded["outputName"].as_str().expect("the output name");
    let written = std::fs::read_to_string(tree.path(&format!("export/{output_name}")))
        .expect("the export writes its default file name");
    let written = written.replace(&tree.root_text(), "<root>");

    let recorded_order = theme_var_names(expected_html);
    assert_eq!(
        &recorded_order[..4],
        &["accent", "borderAccent", "customMessageLabel", "mdCode"],
        "the recorded order is the theme record's, reordered by nothing"
    );
    assert_eq!(
        theme_var_value_map(&written),
        theme_var_value_map(expected_html),
        "every theme variable and value matches"
    );
    let port_order = theme_var_names(&written);
    assert_eq!(
        port_order.len(),
        recorded_order.len(),
        "the port declares the theme's variables once each"
    );
    assert_eq!(
        {
            let mut sorted = port_order.clone();
            sorted.sort_unstable();
            sorted
        },
        {
            let mut sorted = recorded_order.clone();
            sorted.sort_unstable();
            sorted
        },
        "the same variable names, so the block differs only in order"
    );
    assert_eq!(
        sorted_theme_block(&written),
        sorted_theme_block(expected_html),
        "the document is identical with the theme block sorted"
    );
}

/// The explicit output path writes the same document.
#[test]
fn the_explicit_output_path_writes_the_same_document() {
    let fixture = fixture();
    let tree = Tree::new(&fixture);
    let recorded = &fixture["export"];
    let explicit = &recorded["explicit"];
    let agent = agent_dir(&tree, "models");

    // The default-name run first, so both files exist in this test's own tree.
    let default = tree.run(&argv(&tree, &recorded["argv"]), &agent, "export");
    assert_eq!(default.exit_code, 0);

    let run = tree.run(&argv(&tree, &explicit["argv"]), &agent, "export");
    let (stdout, stderr) = run.stripped(&tree);
    assert_eq!(stdout, explicit["stdout"].as_str().expect("stdout"));
    assert_eq!(stderr, explicit["stderr"].as_str().expect("stderr"));
    assert_eq!(run.exit_code, 0);

    let name = explicit["outputName"].as_str().expect("the output name");
    let written = std::fs::read_to_string(tree.path(&format!("export/{name}")))
        .expect("the export writes the named file");
    let default_name = recorded["outputName"].as_str().expect("the default name");
    let default = std::fs::read_to_string(tree.path(&format!("export/{default_name}")))
        .expect("the default-name run wrote its file first");
    assert_eq!(
        written, default,
        "an explicit path changes only where the document goes"
    );
    assert_eq!(
        explicit["sameAsDefault"].as_bool(),
        Some(true),
        "the recording says both names hold one document"
    );
}

/// The `--token: value;` declarations, in the order the document carries them.
fn theme_var_names(document: &str) -> Vec<&str> {
    let Some(block) = theme_block(document) else {
        return Vec::new();
    };
    block
        .split('\n')
        .filter_map(|line| {
            let line = line.trim();
            let rest = line.strip_prefix("--")?;
            Some(rest.split(':').next().unwrap_or(rest))
        })
        .collect()
}

/// `name -> declaration` for the theme block, so a reordering is not reported as a value change.
fn theme_var_value_map(document: &str) -> std::collections::BTreeMap<String, String> {
    theme_block(document)
        .unwrap_or("")
        .split('\n')
        .map(str::trim)
        .filter(|line| line.starts_with("--"))
        .map(|line| {
            let name = line
                .trim_start_matches("--")
                .split(':')
                .next()
                .unwrap_or_default()
                .to_owned();
            (name, line.to_owned())
        })
        .collect()
}

/// The document with the theme block's declarations sorted, both sides alike.
fn sorted_theme_block(document: &str) -> String {
    let Some(block) = theme_block(document) else {
        return document.to_owned();
    };
    let mut declarations: Vec<&str> = block
        .split('\n')
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    declarations.sort_unstable();
    let sorted = declarations.join("\n      ");
    document.replacen(block, &sorted, 1)
}

/// The inside of the CSS `:root { … }` block, without the braces.
fn theme_block(document: &str) -> Option<&str> {
    let start = document.find(":root {")? + ":root {".len();
    let end = start + document[start..].find('}')?;
    Some(&document[start..end])
}

const MODELS_JSON: &str = r#"{
  "providers": {
    "zzz": {
      "api": "openai-completions",
      "baseUrl": "http://127.0.0.1:18080/v1",
      "apiKey": "zzz-key",
      "models": [
        { "id": "Zeta-2", "contextWindow": 128000, "maxTokens": 8192 },
        { "id": "zeta-1", "contextWindow": 1000000, "maxTokens": 32000, "reasoning": true },
        { "id": "gpt-4.1", "contextWindow": 128000, "maxTokens": 16384 },
        { "id": "gpt-4o", "contextWindow": 128000, "maxTokens": 16384 }
      ]
    },
    "aaa": {
      "api": "openai-completions",
      "baseUrl": "http://127.0.0.1:18080/v1",
      "apiKey": "aaa-key",
      "models": [
        { "id": "b_1", "contextWindow": 200000, "maxTokens": 64000 },
        { "id": "b-1", "contextWindow": 72000, "maxTokens": 1234 },
        { "id": "Ünicode", "contextWindow": 512.5, "maxTokens": 100 },
        { "id": "A-model", "contextWindow": 2500000, "maxTokens": 128000, "input": ["text", "image"] }
      ]
    }
  }
}
"#;

const EXTENSION_FLAGS: &str = r#"export default function (api) {
	api.registerFlag("demo", { type: "boolean", description: "A demo boolean flag" });
	api.registerFlag("demo-value", { type: "string", description: "A demo string flag" });
	api.registerFlag("nodefault", { type: "boolean" });
}
"#;

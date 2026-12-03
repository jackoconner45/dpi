// The CLI's parser, its path helpers, and the protocol it writes, mirroring `packages/evals/src/cli.ts`.
//
// Expectations come from `tests/fixtures/evals_cli.json`, recorded from the real CLI run as a child
// process (the parser is module-private and `cli.ts` runs its `main` on import):
//
//   node tools/suites/evals_cli.mjs crates/dpi-evals/tests/fixtures/evals_cli.json
//
// The fixture's `parse` records what the CLI printed for an argument set, so an accepted parse is
// the case whose run reached the auth file; the end-to-end half records `protocol.json` (with its
// digest), `expected-runs.json`, `observations.jsonl` and `report.txt` from a run with a fake
// `docker`.

mod support;

use dpi_evals::cli::{
    CliEnvironment, build_protocol, container_path, normalize_discovered_file, parse_eval_cli,
};
use dpi_evals::docker::{BuiltImage, BuiltImages};
use dpi_evals::plan::parse_discovered_cases;
use dpi_evals::report::{
    errored_observation, format_eval_comparison_report, summarize_eval_observations,
};
use serde_json::Value;
use support::fixture;

/// The CLI's own messages for argument sets its parser accepted: the model check and the auth file,
/// which `cli.ts` runs after `parseEvalCli` (the shell of `main`).
const CLI_MODEL_MESSAGE: &str = "Set DPI_PROVIDER and DPI_MODEL, or pass --provider and --model.";
const CLI_AUTH_PREFIX: &str = "Eval authentication file does not exist: TMP/empty-agent/auth.json";

#[test]
fn parse_eval_cli_accepts_and_refuses_the_same_arguments() {
    let fixture = fixture("evals_cli.json");
    for case in fixture["parse"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let args: Vec<String> = case["args"]
            .as_array()
            .unwrap()
            .iter()
            .map(|arg| arg.as_str().unwrap().to_string())
            .collect();
        let environment = CliEnvironment {
            dpi_provider: case["environment"]["provider"].as_str().map(str::to_string),
            dpi_model: case["environment"]["model"].as_str().map(str::to_string),
            dpi_eval_runs_per_variant: None,
        };
        let printed = case["result"]["error"].as_str();
        match (parse_eval_cli(&args, &environment), printed) {
            // A refusal the parser makes itself: the original's message, verbatim.
            (Err(error), Some(message)) => {
                assert!(!message.starts_with("Eval authentication"), "{name}");
                assert!(!message.starts_with("Set DPI_PROVIDER"), "{name}");
                assert_eq!(error.0, message, "{name}");
            }
            // The parser accepted and the CLI went on: the auth file is the next thing it needs.
            (Ok(_), Some(message)) if message == CLI_AUTH_PREFIX => {
                assert_eq!(case["result"]["exitCode"], 1, "{name}");
            }
            // The parser accepted, then the CLI's own check refused: it needs a complete selection.
            (Ok(options), Some(message)) if message == CLI_MODEL_MESSAGE => {
                assert!(
                    options.provider.is_none() || options.model.is_none(),
                    "{name}: {:?}",
                    options
                );
            }
            (Ok(options), Some(message)) => {
                panic!(
                    "{name}: parsed {:?}, and the CLI refused with {message:?}",
                    options
                )
            }
            (Err(error), None) => panic!("{name}: refused {error}, expected an accepted parse"),
            (Ok(_), None) => panic!("{name}: the recorded run printed no error"),
        }
    }
}

#[test]
fn the_end_to_end_run_shows_the_parsed_selection_and_the_protocol_digest() {
    let fixture = fixture("evals_cli.json");
    let end_to_end = &fixture["end_to_end"];

    // The run selected its model and repetition count from the environment (with whitespace), and
    // those reach the protocol.
    let protocol = &end_to_end["protocol"];
    assert_eq!(protocol["model"], "openai-codex/gpt-5.6-sol");
    assert_eq!(protocol["runsPerVariant"], 2);
    assert_eq!(protocol["schemaVersion"], 1);

    // The digest is the SHA-256 of the protocol JSON, and the text is what the file holds.
    // `protocol.json` is the pretty-printed object with the digest added; the digest is over the
    // compact text of the object without it, which `buildProtocol` recomputes below.
    let text = end_to_end["protocolText"].as_str().unwrap();
    let parsed: Value = serde_json::from_str(text.trim_end()).expect("protocol.json is JSON");
    assert_eq!(parsed, *protocol);

    // `buildProtocol` rebuilds the same protocol from the discovered cases.
    let cases = parse_discovered_cases(&Value::Array(
        protocol["cases"]
            .as_array()
            .unwrap()
            .iter()
            .map(|case| {
                // The CLI normalizes the discovered file to the package-relative spelling before it
                // builds the protocol, so that is what `buildProtocol` receives.
                serde_json::json!({
                    "name": format!("{} > {}", case["evalSet"].as_str().unwrap(), case["caseId"].as_str().unwrap()),
                    "file": case["file"].as_str().unwrap(),
                })
            })
            .collect(),
    ))
    .expect("cases");
    let images = BuiltImages {
        without_docs: BuiltImage {
            name: protocol["images"]["without_docs"]["name"]
                .as_str()
                .unwrap()
                .to_string(),
            id: protocol["images"]["without_docs"]["id"]
                .as_str()
                .unwrap()
                .to_string(),
        },
        with_docs: BuiltImage {
            name: protocol["images"]["with_docs"]["name"]
                .as_str()
                .unwrap()
                .to_string(),
            id: protocol["images"]["with_docs"]["id"]
                .as_str()
                .unwrap()
                .to_string(),
        },
    };
    let files: Vec<String> = protocol["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|file| file.as_str().unwrap().to_string())
        .collect();
    let planned = build_protocol(
        protocol["model"].as_str().unwrap(),
        protocol["runsPerVariant"].as_u64().unwrap() as u32,
        images,
        files,
        cases,
    )
    .expect("protocol");
    // The digest is SHA-256 over the protocol text, and that text names the product (the image
    // names carry `dpi` where the recording carries `pi`). A hash of one string is not a hash of
    // another, so the recorded value cannot be reproduced by a renamed build; the shape is pinned
    // and the protocol itself is compared field by field below.
    let recorded_digest = protocol["protocolDigest"].as_str().unwrap();
    assert_eq!(
        recorded_digest.len(),
        64,
        "the recording carries a SHA-256 digest"
    );
    assert!(
        planned.protocol_digest.len() == 64
            && planned
                .protocol_digest
                .chars()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()),
        "the port computes a SHA-256 digest: {}",
        planned.protocol_digest
    );
    let mut built = serde_json::to_value(&planned.protocol).unwrap();
    let expected_without_digest = {
        let mut expected = protocol.clone();
        expected.as_object_mut().unwrap().remove("protocolDigest");
        expected
    };
    assert_eq!(built, expected_without_digest);
    built.as_object_mut().unwrap().remove("protocolDigest");
    assert_eq!(
        serde_json::to_value(&planned.tasks).unwrap(),
        end_to_end["expectedRuns"]
    );

    // A fake `docker` wrote an empty report for every task, so every observation is `errored` and
    // every pair is blocked: the digest, the observations, the report and its text follow.
    let tasks = planned.tasks.clone();
    let observations: Vec<dpi_evals::report::EvalObservation> =
        tasks.iter().map(errored_observation).collect();
    let expected_runs: Vec<dpi_evals::report::ExpectedEvalRun> = tasks
        .iter()
        .map(|task| dpi_evals::report::EvalRunIdentity {
            eval_set: task.eval_set.clone(),
            case_id: task.case_id.clone(),
            variant: task.variant,
            model: task.model.clone(),
            run_number: task.run_number,
        })
        .collect();
    let report =
        summarize_eval_observations(&planned.protocol_digest, &expected_runs, &observations);
    // The report carries the protocol digest, which is a hash over brand-bearing protocol text; the
    // shape is pinned above and the rest of the report is compared field by field.
    assert_eq!(
        report.protocol_digest, planned.protocol_digest,
        "the report names the protocol"
    );
    let mut actual = serde_json::to_value(&report).unwrap();
    let mut expected = end_to_end["report"].clone();
    for value in [&mut actual, &mut expected] {
        if let Some(digest) = value.get_mut("protocolDigest") {
            *digest = serde_json::json!("<digest>");
        }
    }
    assert_eq!(actual, expected, "report.json, digest masked");
    assert_eq!(
        format!("{}\n", format_eval_comparison_report(&report)),
        end_to_end["reportText"].as_str().unwrap(),
        "report.txt"
    );
    assert_eq!(
        end_to_end["observations"].as_str().unwrap(),
        format!(
            "{}\n",
            observations
                .iter()
                .map(|observation| serde_json::to_string(observation).unwrap())
                .collect::<Vec<String>>()
                .join("\n")
        ),
        "observations.jsonl"
    );

    // The images the CLI built are named after the repository root's hash.
    for variant in ["without_docs", "with_docs"] {
        let name = protocol["images"][variant]["name"].as_str().unwrap();
        assert!(name.starts_with("dpi-evals-"), "{name}");
        assert!(
            name.ends_with(&format!("-{}-{variant}:local", variant.replace('_', "-")))
                || name.ends_with(&format!("-{}:local", variant.replace('_', "-"))),
            "{name}"
        );
    }
    assert_eq!(end_to_end["exitCode"], 1, "blocked pairs set the exit code");
}

#[test]
fn discovered_paths_are_recorded_relative_to_the_container_package() {
    // The docker discovery reports `/repo/packages/evals/...`; the protocol holds the package-relative
    // spelling, which is what `normalizeDiscoveredFile` produced in the recorded run.
    let fixture = fixture("evals_cli.json");
    let protocol = &fixture["end_to_end"]["protocol"];
    for case in protocol["cases"].as_array().unwrap() {
        assert_eq!(
            case["file"], "evals/models.docs.eval.ts",
            "{}",
            case["caseId"]
        );
    }
    assert_eq!(
        protocol["files"],
        serde_json::json!(["evals/models.docs.eval.ts"])
    );
    // The port's helpers agree with that spelling and refuse a path outside the package.
    assert_eq!(
        normalize_discovered_file("/repo/packages/evals/evals/models.docs.eval.ts").unwrap(),
        "evals/models.docs.eval.ts"
    );
    assert!(normalize_discovered_file("/repo/packages/tui/src/index.ts").is_err());
    assert_eq!(
        container_path(
            std::path::Path::new("/home/malachi/pi/packages/evals"),
            "evals/models.docs.eval.ts"
        )
        .unwrap(),
        "evals/models.docs.eval.ts"
    );
    assert!(
        container_path(
            std::path::Path::new("/home/malachi/pi/packages/evals"),
            "../tui/src/index.ts"
        )
        .is_err()
    );
}

// `dockerArgs`, `taskDirectoryName`, the entry points that use them and `requireEvalAuthFile`,
// mirroring `packages/evals/src/docker.ts`.
//
// Expectations come from `tests/fixtures/evals_docker.json`, recorded from the original with a fake
// `docker` that records its argv:
//
//   node tools/suites/evals_docker.mjs crates/dpi-evals/tests/fixtures/evals_docker.json
//
// The uid/gid arguments are the machine's, so both sides mask them (the fixture's `uidMasked`).

mod support;

use std::path::PathBuf;

use dpi_evals::docker::{
    BuiltImage, BuiltImages, DockerContext, docker_args, escape_regexp, require_eval_auth_file,
    task_directory_name,
};
use dpi_evals::plan::DocumentationVariant;
use serde_json::Value;
use support::fixture;

const MASKED: &str = "MASKED";
const MASKED_PATH: &str = "PATH";

fn images(fixture: &Value) -> BuiltImages {
    BuiltImages {
        without_docs: BuiltImage {
            name: fixture["images"]["without_docs"]["name"]
                .as_str()
                .unwrap()
                .to_string(),
            id: fixture["images"]["without_docs"]["id"]
                .as_str()
                .unwrap()
                .to_string(),
        },
        with_docs: BuiltImage {
            name: fixture["images"]["with_docs"]["name"]
                .as_str()
                .unwrap()
                .to_string(),
            id: fixture["images"]["with_docs"]["id"]
                .as_str()
                .unwrap()
                .to_string(),
        },
    }
}

fn context(fixture: &Value) -> DockerContext {
    DockerContext {
        images: images(fixture),
        artifact_directory: PathBuf::from(
            fixture["context"]["artifactDirectory"].as_str().unwrap(),
        ),
        auth_path: PathBuf::from(fixture["context"]["authPath"].as_str().unwrap()),
        provider: fixture["context"]["provider"].as_str().unwrap().to_string(),
        model: fixture["context"]["model"].as_str().unwrap().to_string(),
        runs_per_variant: fixture["context"]["runsPerVariant"].as_u64().unwrap() as u32,
        package_root: PathBuf::from("/home/malachi/pi/packages/evals"),
    }
}

/// The temporary directory the suite recorded under: the artifact directory's parent.
fn temporary_root(fixture: &Value) -> String {
    PathBuf::from(fixture["artifactDirectory"].as_str().unwrap())
        .parent()
        .unwrap()
        .to_string_lossy()
        .to_string()
}

/// Replace the uid/gid and the fixture's temporary directory, as the suite does.
fn mask(args: &[String], fixture: &Value) -> Vec<Value> {
    let directory = temporary_root(fixture);
    args.iter()
        .map(|arg| {
            let masked: String = arg
                .split(',')
                .map(|part| match part.strip_prefix("source=") {
                    Some(source) => format!("source={}", source.replace(&directory, MASKED_PATH)),
                    None => part.to_string(),
                })
                .collect::<Vec<String>>()
                .join(",");
            if masked.starts_with("DPI_EVAL_ARTIFACT_UID=")
                || masked.starts_with("DPI_EVAL_ARTIFACT_GID=")
            {
                format!("{}={MASKED}", masked.split('=').next().unwrap())
            } else {
                masked
            }
        })
        .map(Value::from)
        .collect()
}

#[test]
fn docker_args_match_the_recorded_discovery_and_task_vectors() {
    let fixture = fixture("evals_docker.json");
    let fixture = &fixture;
    let context = context(fixture);
    for invocation in fixture["dockerInvocations"].as_array().unwrap() {
        let args: Vec<String> = invocation
            .as_array()
            .unwrap()
            .iter()
            .map(|arg| arg.as_str().unwrap().to_string())
            .collect();
        // `dockerArgs` is the tail of every invocation: options, mounts, environment, image, entry.
        let image = context.images.without_docs.name.clone();
        let start = args.iter().position(|arg| *arg == "run").unwrap();
        let image_index = args.iter().position(|arg| *arg == image).or_else(|| {
            args.iter()
                .position(|arg| *arg == context.images.with_docs.name)
        });
        let Some(image_index) = image_index else {
            // `docker build`/`image inspect`: not built by `dockerArgs`.
            continue;
        };
        let variant = if args[image_index] == image {
            DocumentationVariant::WithoutDocs
        } else {
            DocumentationVariant::WithDocs
        };
        let rebuild = rebuild_args(fixture, &context, &args[start..], variant);
        let rebuilt = mask(&rebuild, fixture);
        let recorded = mask(&args[start..], fixture);
        if rebuilt != recorded {
            for (index, (left, right)) in rebuilt.iter().zip(recorded.iter()).enumerate() {
                assert_eq!(left, right, "argument {index} of {args:?}");
            }
            assert_eq!(rebuilt.len(), recorded.len(), "argument count of {args:?}");
        }
    }
}

/// The `dockerArgs` call that produced `recorded`: its output directory is the bind mount's source
/// and its entrypoint arguments are what follows the image.
fn rebuild_args(
    fixture: &Value,
    context: &DockerContext,
    recorded: &[String],
    variant: DocumentationVariant,
) -> Vec<String> {
    let mount = recorded
        .iter()
        .find(|arg| arg.starts_with("type=bind,source=") && arg.ends_with("target=/artifacts"))
        .expect("an artifacts bind mount");
    let source = mount
        .trim_start_matches("type=bind,source=")
        .trim_end_matches(",target=/artifacts");
    let image_name = context.images.for_variant(variant).name.clone();
    let image_index = recorded
        .iter()
        .position(|arg| *arg == image_name)
        .expect("the image");
    let output_directory = PathBuf::from(source.replace(MASKED_PATH, &temporary_root(fixture)));
    let entrypoint_args: Vec<String> = recorded[image_index + 1..].to_vec();
    docker_args(context, variant, &output_directory, &entrypoint_args).expect("docker args")
}

#[test]
fn discovery_and_task_outputs_are_named_as_recorded() {
    let fixture = fixture("evals_docker.json");
    for discovery in fixture["discovery"].as_array().unwrap() {
        let variant = discovery["variant"].as_str().unwrap();
        let expected = discovery["output"]["value"].as_str().unwrap();
        let root = temporary_root(&fixture);
        let output = PathBuf::from(expected.replace(MASKED_PATH, &root));
        assert_eq!(
            output.file_name().unwrap().to_str().unwrap(),
            "discovered-tests.json",
            "{variant}"
        );
        assert_eq!(
            output
                .parent()
                .unwrap()
                .file_name()
                .unwrap()
                .to_str()
                .unwrap(),
            variant
        );
        assert_eq!(
            output
                .parent()
                .unwrap()
                .parent()
                .unwrap()
                .file_name()
                .unwrap()
                .to_str()
                .unwrap(),
            "discovery"
        );
    }
}

#[test]
fn task_directories_and_exact_test_names_match_the_recorded_invocations() {
    let fixture = fixture("evals_docker.json");
    let fixture = &fixture;
    let context = context(fixture);
    for entry in fixture["tasks"].as_array().unwrap() {
        let task: dpi_evals::plan::EvalTask =
            serde_json::from_value(entry["task"].clone()).expect("task");
        let directory = task_directory_name(&task);
        // The task's `docker run` argv names its output directory and its test-name pattern.
        let recorded = fixture["dockerInvocations"]
            .as_array()
            .unwrap()
            .iter()
            .map(|invocation| {
                invocation
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|arg| arg.as_str().unwrap().to_string())
                    .collect::<Vec<String>>()
            })
            .find(|args| {
                args.iter()
                    .any(|arg| arg.ends_with(&format!("tasks/{directory},target=/artifacts")))
            })
            .unwrap_or_else(|| panic!("no invocation for task {directory}"));
        let rebuild = rebuild_args(fixture, &context, &recorded, task.variant);
        assert_eq!(mask(&rebuild, fixture), mask(&recorded, fixture));
        let pattern = recorded
            .iter()
            .position(|arg| arg == "--testNamePattern")
            .map(|index| recorded[index + 1].clone())
            .expect("a test name pattern");
        assert_eq!(
            pattern,
            format!(
                "^{}$",
                escape_regexp(&format!("{} {}", task.eval_set, task.case_id))
            )
        );
    }
}

#[test]
fn escaping_a_test_name_matches_the_originals_replacements() {
    // `runTask` escapes `[.*+?^${}()|[\]\\]` before `--testNamePattern`; the port's table is matched
    // against the recorded patterns, which came from names with every metacharacter.
    let fixture = fixture("evals_docker.json");
    let mut saw_metacharacter = false;
    for entry in fixture["tasks"].as_array().unwrap() {
        let name = format!(
            "{} {}",
            entry["task"]["evalSet"].as_str().unwrap(),
            entry["task"]["caseId"].as_str().unwrap()
        );
        let escaped = escape_regexp(&name);
        // Escaping only adds backslashes.
        assert_eq!(escaped.replace('\\', ""), name);
        saw_metacharacter |= escaped.contains('\\');
        // And it is exactly the pattern the recorded `docker run` passed.
        let invocation = fixture["dockerInvocations"]
            .as_array()
            .unwrap()
            .iter()
            .map(|args| {
                args.as_array()
                    .unwrap()
                    .iter()
                    .map(|arg| arg.as_str().unwrap().to_string())
                    .collect::<Vec<String>>()
            })
            .find(|args| {
                args.iter()
                    .any(|arg| *arg == format!("^{escaped}$") || *arg == format!("^{name}$"))
            });
        assert!(invocation.is_some(), "no recorded pattern for {name:?}");
    }
    assert!(
        saw_metacharacter,
        "the fixture holds a name with a metacharacter"
    );
    assert_eq!(
        escape_regexp("a.b*c+d?e^f$g{h}i(j)k|l[m]n\\o"),
        "a\\.b\\*c\\+d\\?e\\^f\\$g\\{h\\}i\\(j\\)k\\|l\\[m\\]n\\\\o"
    );
}

#[test]
fn require_eval_auth_file_refuses_what_the_original_refuses() {
    let fixture = fixture("evals_docker.json");
    let cases = fixture["auth"].as_array().expect("auth cases");
    let root = std::env::temp_dir().join(format!("dpi-evals-docker-auth-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    // The same tree the suite recorded against.
    let dirs: Vec<(&str, PathBuf)> = cases
        .iter()
        .map(|case| {
            let name = case["name"].as_str().unwrap();
            // The suite's directories are `missing-agent`, `dir-agent`, `invalid-agent`, ...
            let directory = if name == "directory" {
                "dir".to_string()
            } else {
                name.to_string()
            };
            let path = root.join(format!("{directory}-agent"));
            std::fs::create_dir_all(&path).unwrap();
            (name, path)
        })
        .collect();
    for (name, path) in &dirs {
        match *name {
            "invalid" => std::fs::write(path.join("auth.json"), "{not json").unwrap(),
            "other_provider" => {
                std::fs::write(path.join("auth.json"), r#"{"anthropic":{}}"#).unwrap()
            }
            "valid" => std::fs::write(
                path.join("auth.json"),
                r#"{"openai-codex":{"type":"api_key"}}"#,
            )
            .unwrap(),
            "directory" => std::fs::create_dir_all(path.join("auth.json")).unwrap(),
            _ => {}
        }
    }
    for case in cases {
        let name = case["name"].as_str().unwrap();
        let path = &dirs.iter().find(|(dir, _)| *dir == name).unwrap().1;
        let environment: std::collections::BTreeMap<String, String> = [(
            "DPI_CODING_AGENT_DIR".to_string(),
            path.to_string_lossy().to_string(),
        )]
        .into_iter()
        .collect();
        let expected = &case["result"];
        match (
            require_eval_auth_file("openai-codex", &environment),
            expected["ok"].as_bool().unwrap(),
        ) {
            (Ok(found), true) => {
                assert_eq!(expected["value"], "found", "{name}");
                assert_eq!(found, path.join("auth.json"), "{name}");
            }
            (Err(error), false) => {
                let message = expected["error"]["message"]
                    .as_str()
                    .unwrap()
                    .replace(MASKED_PATH, &root.to_string_lossy());
                assert_eq!(error.0, message, "{name}");
            }
            (Ok(found), false) => panic!("{name}: found {}, expected a refusal", found.display()),
            (Err(error), true) => panic!("{name}: refused {error}, expected a file"),
        }
    }
    let _ = std::fs::remove_dir_all(&root);
}

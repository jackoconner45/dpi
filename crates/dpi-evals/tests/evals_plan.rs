mod support;

use dpi_evals::plan::{create_task_plan, parse_discovered_cases};
use serde_json::Value;
use support::fixture;

/// One task as the fixture holds it.
fn task_value(task: &dpi_evals::plan::EvalTask) -> Value {
    serde_json::to_value(task).expect("tasks serialize")
}

#[test]
fn discovered_cases_parse_or_are_refused_with_the_originals_message() {
    let fixture = fixture("evals_plan.json");
    for case in fixture["parse"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let expected = &case["parse"];
        match (
            parse_discovered_cases(&case["input"]),
            expected["ok"].as_bool().unwrap(),
        ) {
            (Ok(cases), true) => {
                assert_eq!(
                    Value::Array(
                        cases
                            .iter()
                            .map(|case| serde_json::to_value(case).unwrap())
                            .collect()
                    ),
                    expected["value"],
                    "{name}"
                );
            }
            (Err(error), false) => {
                assert_eq!(
                    error.0,
                    expected["error"]["message"].as_str().unwrap(),
                    "{name}"
                );
                assert_eq!(expected["error"]["name"], "TypeError", "{name}");
            }
            (Ok(cases), false) => {
                panic!("{name}: parsed {} cases, expected a refusal", cases.len())
            }
            (Err(error), true) => panic!("{name}: refused {error}, expected cases"),
        }
    }
}

#[test]
fn the_task_plan_matches_for_every_repetition_count() {
    let fixture = fixture("evals_plan.json");
    for case in fixture["parse"].as_array().unwrap() {
        let Some(plans) = case["plans"].as_array() else {
            continue;
        };
        let name = case["name"].as_str().unwrap();
        let cases = parse_discovered_cases(&case["input"]).expect(name);
        for plan in plans {
            let runs = plan["runsPerVariant"].as_u64().unwrap() as u32;
            let expected = &plan["plan"];
            match create_task_plan(&cases, "openai-codex/gpt-5.6-sol", runs) {
                Ok(tasks) => {
                    assert_eq!(
                        Value::Array(tasks.iter().map(task_value).collect()),
                        expected["value"],
                        "{name} with {runs} runs"
                    );
                }
                Err(error) => {
                    assert_eq!(
                        error.0,
                        expected["error"]["message"].as_str().unwrap(),
                        "{name} with {runs} runs"
                    );
                }
            }
        }
    }
}

#[test]
fn invalid_model_identities_and_repetition_counts_are_refused() {
    let fixture = fixture("evals_plan.json");
    for case in fixture["plan_errors"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let cases = parse_discovered_cases(&case["cases"]).expect(name);
        let model = case["model"].as_str().unwrap();
        let runs = case["runs"].as_f64().unwrap();
        let expected = &case["plan"];
        if runs.fract() != 0.0 || runs < 0.0 {
            // `runs: 1.5` cannot be expressed by `u32`; the refusal is enforced by the type.
            assert!(!expected["ok"].as_bool().unwrap(), "{name}");
            continue;
        }
        match create_task_plan(&cases, model, runs as u32) {
            Ok(tasks) => {
                assert_eq!(
                    Value::Array(tasks.iter().map(task_value).collect()),
                    expected["value"],
                    "{name}"
                );
            }
            Err(error) => {
                assert_eq!(
                    error.0,
                    expected["error"]["message"].as_str().unwrap(),
                    "{name}"
                );
            }
        }
    }
}

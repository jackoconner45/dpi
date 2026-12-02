// Task planning: turn discovered eval cases into one task per case, variant, and repetition.
//
// `packages/evals/src/plan.ts`. A discovered case is a Vitest name `"<eval set> > <case>"` plus its
// file; `parseDiscoveredCases` validates the name shape and rejects duplicate identities, and
// `createTaskPlan` expands each case into `runsPerVariant` pairs, alternating which documentation
// variant runs first per repetition (`without_docs` first on odd runs, `with_docs` first on even).

use std::collections::HashSet;

use serde::{Deserialize, Serialize};

/// The two documentation variants every case runs under, `DOCUMENTATION_VARIANTS`.
pub const DOCUMENTATION_VARIANTS: [DocumentationVariant; 2] = [
    DocumentationVariant::WithoutDocs,
    DocumentationVariant::WithDocs,
];

/// Which build of the dpi system prompt a task runs against, `DocumentationVariant`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DocumentationVariant {
    /// dpi system prompt with the `<docs>` section stripped.
    WithoutDocs,
    /// Stock dpi system prompt, including dpi documentation.
    WithDocs,
}

impl DocumentationVariant {
    /// The wire spelling, `"without_docs"` / `"with_docs"`.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::WithoutDocs => "without_docs",
            Self::WithDocs => "with_docs",
        }
    }
}

/// A discovered eval case, `DiscoveredEvalCase`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiscoveredEvalCase {
    /// Path to the eval file, as discovered (container-absolute inside Docker).
    pub file: String,
    /// The full Vitest name, `"<eval set> > <case>"`.
    pub full_name: String,
    /// The `<eval set>` part before `" > "`.
    pub eval_set: String,
    /// The `<case>` part after `" > "`.
    pub case_id: String,
}

/// One scheduled run, `EvalTask`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EvalTask {
    /// Path to the eval file.
    pub file: String,
    /// The full Vitest name.
    pub full_name: String,
    /// The `<eval set>` part.
    pub eval_set: String,
    /// The `<case>` part.
    pub case_id: String,
    /// Which documentation variant this run uses.
    pub variant: DocumentationVariant,
    /// `provider/model` identity.
    pub model: String,
    /// 1-based repetition number.
    pub run_number: u32,
}

/// Error from [`parse_discovered_cases`] or [`create_task_plan`], the original's `TypeError`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlanError(pub String);

impl std::fmt::Display for PlanError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for PlanError {}

/// Validate discovered cases from `vitest --list` JSON, `parseDiscoveredCases`.
///
/// The original takes `unknown`; in Rust the wire shape is `{"name", "file"}` records. A case must
/// have a name `"<eval set> > <case>"` with non-blank, exactly-one-separator parts, and no two
/// cases may share `(evalSet, caseId)`.
pub fn parse_discovered_cases(
    value: &serde_json::Value,
) -> Result<Vec<DiscoveredEvalCase>, PlanError> {
    let items = value
        .as_array()
        .ok_or_else(|| PlanError("Discovered eval cases must be an array.".to_string()))?;
    let mut identities: HashSet<(String, String)> = HashSet::new();
    let mut cases = Vec::with_capacity(items.len());
    for item in items {
        // Trust boundary: discovered cases come from a JSON file a container wrote.
        let name = item.get("name").and_then(serde_json::Value::as_str);
        let file = item.get("file").and_then(serde_json::Value::as_str);
        let (Some(name), Some(file)) = (name, file) else {
            return Err(PlanError("Discovered eval case is invalid.".to_string()));
        };
        let mut parts = name.split(" > ");
        let eval_set = parts.next().unwrap_or_default();
        let case_id = parts.next();
        let extra = parts.next();
        // `!evalSet?.trim() || !caseId?.trim() || extra.length > 0`.
        // `!evalSet?.trim() || !caseId?.trim() || extra.length > 0`.
        let invalid = eval_set.trim().is_empty()
            || case_id.is_none_or(|case| case.trim().is_empty())
            || extra.is_some();
        if invalid {
            return Err(PlanError(format!(
                "Documentation eval must use \"<eval set> > <case>\": {name}"
            )));
        }
        let case_id = case_id.unwrap_or_default();
        // TS deduplicates on `JSON.stringify([evalSet, caseId])`; string equality is the same test.
        let identity = (eval_set.to_string(), case_id.to_string());
        if !identities.insert(identity) {
            return Err(PlanError(format!("Duplicate eval case identity: {name}")));
        }
        cases.push(DiscoveredEvalCase {
            file: file.to_string(),
            full_name: name.to_string(),
            eval_set: eval_set.to_string(),
            case_id: case_id.to_string(),
        });
    }
    Ok(cases)
}

/// Expand cases into scheduled tasks, `createTaskPlan`.
///
/// `model` must be `provider/model` (non-empty parts); `runsPerVariant` must be a positive integer.
/// Per case, repetition `n` (1-based) schedules both variants, `without_docs` first when `n` is odd
/// and `with_docs` first when `n` is even, which counterbalances order effects.
pub fn create_task_plan(
    cases: &[DiscoveredEvalCase],
    model: &str,
    runs_per_variant: u32,
) -> Result<Vec<EvalTask>, PlanError> {
    if !model.contains('/') || model.starts_with('/') || model.ends_with('/') {
        return Err(PlanError(
            "Model identity must contain a provider and model.".to_string(),
        ));
    }
    // `Number.isSafeInteger(runsPerVariant) && runsPerVariant >= 1`; `u32` cannot express the rest.
    if runs_per_variant < 1 {
        return Err(PlanError(
            "Runs per variant must be a positive integer.".to_string(),
        ));
    }
    let mut tasks = Vec::new();
    for eval_case in cases {
        for run_number in 1..=runs_per_variant {
            let variants = if run_number % 2 == 1 {
                [
                    DocumentationVariant::WithoutDocs,
                    DocumentationVariant::WithDocs,
                ]
            } else {
                [
                    DocumentationVariant::WithDocs,
                    DocumentationVariant::WithoutDocs,
                ]
            };
            for variant in variants {
                tasks.push(EvalTask {
                    file: eval_case.file.clone(),
                    full_name: eval_case.full_name.clone(),
                    eval_set: eval_case.eval_set.clone(),
                    case_id: eval_case.case_id.clone(),
                    variant,
                    model: model.to_string(),
                    run_number,
                });
            }
        }
    }
    Ok(tasks)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn discovered() -> serde_json::Value {
        serde_json::json!([{ "name": "Add model > adds the model", "file": "evals/models.docs.eval.ts" }])
    }

    // Ported from packages/evals/test/plan.test.ts.
    #[test]
    fn derives_stable_case_identity_from_ordinary_vitest_names() {
        let cases = parse_discovered_cases(&discovered()).expect("valid cases");
        assert_eq!(
            cases,
            vec![DiscoveredEvalCase {
                full_name: "Add model > adds the model".to_string(),
                eval_set: "Add model".to_string(),
                case_id: "adds the model".to_string(),
                file: "evals/models.docs.eval.ts".to_string(),
            }]
        );
    }

    #[test]
    fn rejects_ambiguous_and_duplicate_identities() {
        let no_separator = serde_json::json!([{ "name": "adds the model", "file": "model.ts" }]);
        let error = parse_discovered_cases(&no_separator).expect_err("no separator");
        assert!(error.0.contains("<eval set> > <case>"), "{error}");

        let duplicated = serde_json::json!([
            { "name": "Add model > adds the model", "file": "evals/models.docs.eval.ts" },
            { "name": "Add model > adds the model", "file": "evals/models.docs.eval.ts" },
        ]);
        let error = parse_discovered_cases(&duplicated).expect_err("duplicate");
        assert!(error.0.contains("Duplicate eval case identity"), "{error}");
    }

    #[test]
    fn creates_one_isolated_task_per_case_variant_model_and_repetition() {
        let cases = parse_discovered_cases(&discovered()).expect("valid cases");
        let tasks = create_task_plan(&cases, "fixture/model", 2).expect("valid plan");
        assert_eq!(tasks.len(), 4);
        let order: Vec<(DocumentationVariant, u32)> = tasks
            .iter()
            .map(|task| (task.variant, task.run_number))
            .collect();
        assert_eq!(
            order,
            vec![
                (DocumentationVariant::WithoutDocs, 1),
                (DocumentationVariant::WithDocs, 1),
                (DocumentationVariant::WithDocs, 2),
                (DocumentationVariant::WithoutDocs, 2),
            ]
        );
    }

    #[test]
    fn rejects_invalid_model_identities_and_repetitions() {
        let cases = parse_discovered_cases(&discovered()).expect("valid cases");
        let error = create_task_plan(&cases, "model", 1).expect_err("no provider");
        assert!(error.0.contains("provider and model"), "{error}");
        let error = create_task_plan(&cases, "fixture/model", 0).expect_err("zero runs");
        assert!(error.0.contains("positive integer"), "{error}");
    }
}

// Reading Vitest JSON reports into an eval workspace: the `@vitest-evals/core` subset dpi-evals uses.
//
// `packages/evals/src/report.ts` reads each task's `vitest.json` twice: `readVitestJsonReportFile`
// for raw assertions, and `readReportWorkspace` for the same report re-shaped into `ReportCase`s
// with `eval`/`harness` metadata. There is no Rust equivalent of `@vitest-evals/core`, so the
// pieces `readTaskObservation` relies on are ported here with the original's zod schemas:
// `VitestJsonReport`, `readEvalTaskMeta`, `EvalMetaSchema`, `HarnessMetaSchema`, `HarnessRunSchema`,
// `NormalizedSessionSchema`, `UsageSummarySchema`, `TimingSummarySchema`, `TranscriptEventSchema`,
// `NormalizedTraceSchema`, `NormalizedSpanSchema`, `NormalizedSpanEventSchema`, `NormalizedErrorSchema`,
// `.strict()` unknown-key rejection included. Cases whose metadata does not validate are dropped
// from the workspace, as `readEvalTaskMeta` returning `undefined` drops them.

use dpi_ai_core::{JsonObject, JsonValue};

/// Vitest assertion status, `VitestJsonStatus`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VitestStatus {
    /// Test passed.
    Passed,
    /// Test failed.
    Failed,
    /// Test was skipped.
    Skipped,
    /// Test is pending.
    Pending,
    /// Test is todo.
    Todo,
    /// Test is disabled.
    Disabled,
}

impl VitestStatus {
    /// The wire spelling.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Passed => "passed",
            Self::Failed => "failed",
            Self::Skipped => "skipped",
            Self::Pending => "pending",
            Self::Todo => "todo",
            Self::Disabled => "disabled",
        }
    }

    fn parse(value: &str) -> Option<Self> {
        match value {
            "passed" => Some(Self::Passed),
            "failed" => Some(Self::Failed),
            "skipped" => Some(Self::Skipped),
            "pending" => Some(Self::Pending),
            "todo" => Some(Self::Todo),
            "disabled" => Some(Self::Disabled),
            _ => None,
        }
    }
}

/// `VitestJsonAssertion`; unknown fields are retained in `extra` but ignored, as `.passthrough()`.
#[derive(Clone, Debug, PartialEq)]
pub struct VitestAssertion {
    /// `ancestorTitles`, default `[]`.
    pub ancestor_titles: Vec<String>,
    /// `fullName`.
    pub full_name: String,
    /// `status`.
    pub status: VitestStatus,
    /// `title`.
    pub title: String,
    /// `meta`, unknown.
    pub meta: Option<JsonValue>,
    /// `duration`, finite nullable.
    pub duration: Option<f64>,
    /// `failureMessages`, nullable, default `[]`.
    pub failure_messages: Vec<String>,
    /// `location`, nullable; `line`/`column` required when present.
    pub location: Option<Location>,
    /// `tags`.
    pub tags: Option<Vec<String>>,
}

/// `VitestJsonLocation`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Location {
    /// 1-based line.
    pub line: f64,
    /// 1-based column.
    pub column: f64,
}

/// `VitestJsonFile`.
#[derive(Clone, Debug, PartialEq)]
pub struct VitestFile {
    /// `message`.
    pub message: String,
    /// `name`.
    pub name: String,
    /// `status`, `"failed"` or `"passed"`.
    pub status_failed: bool,
    /// `startTime`, finite nullable/optional (`null`/non-finite preprocessed away).
    pub start_time: Option<f64>,
    /// `endTime`.
    pub end_time: Option<f64>,
    /// `assertionResults`, default `[]`.
    pub assertion_results: Vec<VitestAssertion>,
}

/// `VitestJsonReport`.
#[derive(Clone, Debug, PartialEq)]
pub struct VitestReport {
    /// `numFailedTests`.
    pub num_failed_tests: f64,
    /// `numPassedTests`.
    pub num_passed_tests: f64,
    /// `numPendingTests`.
    pub num_pending_tests: f64,
    /// `numTodoTests`.
    pub num_todo_tests: f64,
    /// `numTotalTests`.
    pub num_total_tests: f64,
    /// `startTime`, finite.
    pub start_time: f64,
    /// `success`.
    pub success: bool,
    /// `testResults`, default `[]`.
    pub test_results: Vec<VitestFile>,
}

/// `EvalScore`.
#[derive(Clone, Debug, PartialEq)]
pub struct EvalScore {
    /// `name`.
    pub name: Option<String>,
    /// `score`, finite nullable (non-finite preprocessed to `null`).
    pub score: Option<f64>,
    /// `metadata`.
    pub metadata: Option<JsonObject>,
}

/// `EvalMeta`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct EvalMeta {
    /// `scores`.
    pub scores: Option<Vec<EvalScore>>,
    /// `avgScore`, finite nullable; absent and `null` both mean no score.
    pub avg_score: Option<f64>,
    /// `output`.
    pub output: Option<JsonValue>,
    /// `thresholdFailed`.
    pub threshold_failed: Option<bool>,
    /// `toolCalls`, validated against `ToolCallSchema` and retained.
    pub tool_calls: Option<Vec<JsonValue>>,
}

/// `HarnessMeta`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct HarnessMeta {
    /// `name`.
    pub name: Option<String>,
    /// `run`.
    pub run: Option<HarnessRun>,
}

/// `HarnessRun`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct HarnessRun {
    /// `output`.
    pub output: Option<JsonValue>,
    /// `session`, required.
    pub session: NormalizedSession,
    /// `usage`, required.
    pub usage: UsageSummary,
    /// `timings`.
    pub timings: Option<TimingSummary>,
    /// `artifacts`, a JSON object.
    pub artifacts: Option<JsonObject>,
    /// `traces`, validated against `NormalizedTraceSchema`.
    pub traces: Option<Vec<JsonValue>>,
    /// `errors`, required; each entry a JSON object.
    pub errors: Vec<JsonObject>,
}

/// `NormalizedSession`.
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NormalizedSession {
    /// `events`, required; each validated against `TranscriptEventSchema`.
    pub events: Vec<JsonValue>,
    /// `provider`; absent when unknown, as `JSON.stringify` drops `undefined`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    /// `model`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// `metadata`, a JSON object.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metadata: Option<JsonObject>,
}

/// `UsageSummary`.
///
/// Unmeasured fields are absent from the JSON, not `null`: `JSON.stringify` drops `undefined`, and a
/// whole number is written without a fraction.
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageSummary {
    /// `provider`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    /// `model`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// `inputTokens`, finite.
    #[serde(
        skip_serializing_if = "Option::is_none",
        serialize_with = "js_number_option"
    )]
    pub input_tokens: Option<f64>,
    /// `outputTokens`, finite.
    #[serde(
        skip_serializing_if = "Option::is_none",
        serialize_with = "js_number_option"
    )]
    pub output_tokens: Option<f64>,
    /// `reasoningTokens`, finite.
    #[serde(
        skip_serializing_if = "Option::is_none",
        serialize_with = "js_number_option"
    )]
    pub reasoning_tokens: Option<f64>,
    /// `totalTokens`, finite.
    #[serde(
        skip_serializing_if = "Option::is_none",
        serialize_with = "js_number_option"
    )]
    pub total_tokens: Option<f64>,
    /// `toolCalls`, finite.
    #[serde(
        skip_serializing_if = "Option::is_none",
        serialize_with = "js_number_option"
    )]
    pub tool_calls: Option<f64>,
    /// `retries`, finite.
    #[serde(
        skip_serializing_if = "Option::is_none",
        serialize_with = "js_number_option"
    )]
    pub retries: Option<f64>,
    /// `metadata`, a JSON object.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metadata: Option<JsonObject>,
}

/// `TimingSummary`.
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TimingSummary {
    /// `totalMs`, finite.
    #[serde(
        skip_serializing_if = "Option::is_none",
        serialize_with = "js_number_option"
    )]
    pub total_ms: Option<f64>,
    /// `metadata`, a JSON object.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metadata: Option<JsonObject>,
}

/// A JS number as JSON: an integral value is written without a fraction (`10`, not `10.0`).
fn js_number_option<S: serde::Serializer>(
    value: &Option<f64>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    match value {
        // `JSON.stringify(10)` is `10`; serde_json would print the float form.
        Some(number) if number.fract() == 0.0 && number.abs() <= 9_007_199_254_740_992.0 => {
            serializer.serialize_i64(*number as i64)
        }
        Some(number) => serializer.serialize_f64(*number),
        None => serializer.serialize_none(),
    }
}

/// `EvalTaskMeta`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct EvalTaskMeta {
    /// `eval`.
    pub eval: Option<EvalMeta>,
    /// `harness`.
    pub harness: Option<HarnessMeta>,
}

/// `ReportCase`, the subset produced for an eval workspace.
#[derive(Clone, Debug, PartialEq)]
pub struct ReportCase {
    /// `id`.
    pub id: String,
    /// `runId`.
    pub run_id: String,
    /// `file`.
    pub file: String,
    /// `title`.
    pub title: String,
    /// `fullName`.
    pub full_name: String,
    /// `ancestorTitles`.
    pub ancestor_titles: Vec<String>,
    /// `status`.
    pub status: VitestStatus,
    /// `eval`.
    pub eval: Option<EvalMeta>,
    /// `harness`.
    pub harness: Option<HarnessMeta>,
}

/// `readVitestJsonReportFile`: read + `parseVitestJsonReport`, wrapping any error.
pub fn read_vitest_json_report_file(path: &std::path::Path) -> Result<VitestReport, String> {
    let result = std::fs::read_to_string(path)
        .map_err(|error| error.to_string())
        .and_then(|text| {
            serde_json::from_str::<JsonValue>(&text).map_err(|error| error.to_string())
        })
        .and_then(|value| parse_vitest_json_report(&value));
    result.map_err(|message| {
        format!(
            "Failed to read eval result file {}: {message}",
            path.display()
        )
    })
}

/// `parseVitestJsonReport`.
pub fn parse_vitest_json_report(value: &JsonValue) -> Result<VitestReport, String> {
    let object = as_object(value).ok_or_else(|| invalid("Vitest JSON report", value))?;
    let num = |key: &str| finite_field(object, key, "Vitest JSON report");
    let num_failed_tests = num("numFailedTests")?;
    let num_passed_tests = num("numPassedTests")?;
    let num_pending_tests = num("numPendingTests")?;
    let num_todo_tests = num("numTodoTests")?;
    let num_total_tests = num("numTotalTests")?;
    let start_time = num("startTime")?;
    let success = bool_field(object, "success", "Vitest JSON report")?;
    let test_results = match object.get("testResults") {
        None => Vec::new(),
        Some(JsonValue::Array(files)) => files
            .iter()
            .map(parse_vitest_file)
            .collect::<Result<Vec<_>, _>>()?,
        Some(other) => return Err(invalid("testResults", other)),
    };
    Ok(VitestReport {
        num_failed_tests,
        num_passed_tests,
        num_pending_tests,
        num_todo_tests,
        num_total_tests,
        start_time,
        success,
        test_results,
    })
}

fn parse_vitest_file(value: &JsonValue) -> Result<VitestFile, String> {
    let object = as_object(value).ok_or_else(|| invalid("Vitest JSON file", value))?;
    let message = string_field(object, "message", "Vitest JSON file")?;
    let name = string_field(object, "name", "Vitest JSON file")?;
    let status_failed = match object.get("status").and_then(JsonValue::as_str) {
        Some("failed") => true,
        Some("passed") => false,
        _ => {
            return Err(invalid(
                "file status",
                object.get("status").unwrap_or(&JsonValue::Null),
            ));
        }
    };
    // `OptionalFiniteNumberSchema`: `null` and non-finite are preprocessed to `undefined`.
    let start_time = optional_finite(object.get("startTime"));
    let end_time = optional_finite(object.get("endTime"));
    let assertion_results = match object.get("assertionResults") {
        None => Vec::new(),
        Some(JsonValue::Array(items)) => items
            .iter()
            .map(parse_assertion)
            .collect::<Result<Vec<_>, _>>()?,
        Some(other) => return Err(invalid("assertionResults", other)),
    };
    Ok(VitestFile {
        message,
        name,
        status_failed,
        start_time,
        end_time,
        assertion_results,
    })
}

fn parse_assertion(value: &JsonValue) -> Result<VitestAssertion, String> {
    let object = as_object(value).ok_or_else(|| invalid("Vitest JSON assertion", value))?;
    let ancestor_titles = match object.get("ancestorTitles") {
        None => Vec::new(),
        Some(JsonValue::Array(titles)) => titles
            .iter()
            .map(|title| {
                title
                    .as_str()
                    .map(str::to_string)
                    .ok_or_else(|| invalid("ancestorTitles", title))
            })
            .collect::<Result<Vec<_>, _>>()?,
        Some(other) => return Err(invalid("ancestorTitles", other)),
    };
    let full_name = string_field(object, "fullName", "Vitest JSON assertion")?;
    let status = object
        .get("status")
        .and_then(JsonValue::as_str)
        .and_then(VitestStatus::parse)
        .ok_or_else(|| invalid("status", object.get("status").unwrap_or(&JsonValue::Null)))?;
    let title = string_field(object, "title", "Vitest JSON assertion")?;
    let meta = object.get("meta").cloned();
    // `duration: finite.nullable().optional()`.
    let duration = match object.get("duration") {
        None | Some(JsonValue::Null) => None,
        Some(value) => Some(finite_number(value, "duration")?),
    };
    let failure_messages = match object.get("failureMessages") {
        None | Some(JsonValue::Null) => Vec::new(),
        Some(JsonValue::Array(items)) => items
            .iter()
            .map(|item| {
                item.as_str()
                    .map(str::to_string)
                    .ok_or_else(|| invalid("failureMessages", item))
            })
            .collect::<Result<Vec<_>, _>>()?,
        Some(other) => return Err(invalid("failureMessages", other)),
    };
    let location = match object.get("location") {
        None | Some(JsonValue::Null) => None,
        Some(value) => {
            let location = as_object(value).ok_or_else(|| invalid("location", value))?;
            Some(Location {
                line: finite_field(location, "line", "location")?,
                column: finite_field(location, "column", "location")?,
            })
        }
    };
    let tags = match object.get("tags") {
        None => None,
        Some(JsonValue::Array(items)) => Some(
            items
                .iter()
                .map(|item| {
                    item.as_str()
                        .map(str::to_string)
                        .ok_or_else(|| invalid("tags", item))
                })
                .collect::<Result<Vec<_>, _>>()?,
        ),
        Some(other) => return Err(invalid("tags", other)),
    };
    Ok(VitestAssertion {
        ancestor_titles,
        full_name,
        status,
        title,
        meta,
        duration,
        failure_messages,
        location,
        tags,
    })
}

/// `readReportWorkspace` over already-read reports: `collectReportWorkspace`.
///
/// Every assertion with valid eval task metadata becomes a [`ReportCase`]; one without valid `eval`
/// or `harness` metadata is dropped (`readEvalTaskMeta` returning `undefined`).
#[must_use]
pub fn collect_report_workspace(reports: &[(VitestReport, Option<String>)]) -> Vec<ReportCase> {
    let mut cases = Vec::new();
    for (index, (report, source)) in reports.iter().enumerate() {
        let run_id = source
            .clone()
            .unwrap_or_else(|| format!("run-{}", index + 1));
        for file in &report.test_results {
            for assertion in &file.assertion_results {
                let Some(meta) = read_eval_task_meta(assertion.meta.as_ref()) else {
                    continue;
                };
                let eval = meta.eval.or_else(|| {
                    // `meta.eval ?? (meta.harness ? { avgScore: status===passed?1:failed?0:null, scores: [], thresholdFailed: false } : undefined)`.
                    meta.harness.is_some().then(|| EvalMeta {
                        avg_score: match assertion.status {
                            VitestStatus::Passed => Some(1.0),
                            VitestStatus::Failed => Some(0.0),
                            _ => None,
                        },
                        scores: Some(Vec::new()),
                        threshold_failed: Some(false),
                        ..EvalMeta::default()
                    })
                });
                let line = assertion.location.map_or(0.0, |location| location.line);
                // `createCaseId`: `[runId, file, line ?? 0, fullName].join(":")`, `location.line` a raw number.
                let case_id = format!(
                    "{}:{}:{}:{}",
                    run_id,
                    file.name,
                    number_key(line),
                    assertion.full_name
                );
                cases.push(ReportCase {
                    id: case_id,
                    run_id: run_id.clone(),
                    file: file.name.clone(),
                    title: assertion.title.clone(),
                    full_name: assertion.full_name.clone(),
                    ancestor_titles: assertion.ancestor_titles.clone(),
                    status: assertion.status,
                    eval,
                    harness: meta.harness,
                });
            }
        }
    }
    cases
}

/// `readReportWorkspace` for exact file paths (no glob expansion; see docs/GAPS.md).
pub fn read_report_workspace_file(path: &std::path::Path) -> Result<Vec<ReportCase>, String> {
    let report = read_vitest_json_report_file(path)?;
    let source = path.to_string_lossy().into_owned();
    Ok(collect_report_workspace(&[(report, Some(source))]))
}

/// `readEvalTaskMeta`: extract + validate `eval`/`harness`, `undefined` on any invalid shape.
#[must_use]
pub fn read_eval_task_meta(input: Option<&JsonValue>) -> Option<EvalTaskMeta> {
    let object = input.and_then(as_object)?;
    // `...input.eval !== undefined ? { eval: input.eval } : {}`; `null` is included then rejected.
    let eval_present = object.contains_key("eval");
    let harness_present = object.contains_key("harness");
    if !eval_present && !harness_present {
        return None;
    }
    let eval = match object.get("eval") {
        None => None,
        Some(value) => Some(parse_eval_meta(value)?),
    };
    let harness = match object.get("harness") {
        None => None,
        Some(value) => Some(parse_harness_meta(value)?),
    };
    // `EvalTaskMetaSchema` strict + optional: `eval: undefined` keys are removed first.
    Some(EvalTaskMeta { eval, harness })
}

fn parse_eval_meta(value: &JsonValue) -> Option<EvalMeta> {
    let object = as_object(value)?;
    allowed_keys(
        object,
        &[
            "scores",
            "avgScore",
            "output",
            "thresholdFailed",
            "toolCalls",
        ],
    )?;
    let scores = match object.get("scores") {
        None => None,
        Some(JsonValue::Array(items)) => Some(
            items
                .iter()
                .map(parse_eval_score)
                .collect::<Option<Vec<_>>>()?,
        ),
        Some(_) => return None,
    };
    // `NullableFiniteNumberSchema`: non-finite numbers preprocess to `null`.
    let avg_score = match object.get("avgScore") {
        None | Some(JsonValue::Null) => None,
        Some(JsonValue::Number(number)) if number.get().is_finite() => Some(number.get()),
        Some(JsonValue::Number(_)) => None,
        Some(_) => return None,
    };
    let output = object.get("output").cloned();
    let threshold_failed = match object.get("thresholdFailed") {
        None => None,
        Some(JsonValue::Bool(value)) => Some(*value),
        Some(_) => return None,
    };
    let tool_calls = match object.get("toolCalls") {
        None => None,
        Some(JsonValue::Array(items)) => {
            if !items.iter().all(valid_tool_call) {
                return None;
            }
            Some(items.clone())
        }
        Some(_) => return None,
    };
    Some(EvalMeta {
        scores,
        avg_score,
        output,
        threshold_failed,
        tool_calls,
    })
}

fn parse_eval_score(value: &JsonValue) -> Option<EvalScore> {
    let object = as_object(value)?;
    allowed_keys(object, &["name", "score", "metadata"])?;
    let name = match object.get("name") {
        None => None,
        Some(JsonValue::String(name)) => Some(name.clone()),
        Some(_) => return None,
    };
    let score = match object.get("score") {
        None | Some(JsonValue::Null) => None,
        Some(JsonValue::Number(number)) if number.get().is_finite() => Some(number.get()),
        Some(JsonValue::Number(_)) => None,
        Some(_) => return None,
    };
    let metadata = match object.get("metadata") {
        None => None,
        Some(JsonValue::Object(metadata)) => Some(metadata.clone()),
        Some(_) => return None,
    };
    Some(EvalScore {
        name,
        score,
        metadata,
    })
}

/// `ToolCallSchema` (discriminated on `status`).
fn valid_tool_call(value: &JsonValue) -> bool {
    let Some(object) = as_object(value) else {
        return false;
    };
    if !object
        .get("name")
        .is_some_and(|name| matches!(name, JsonValue::String(_)))
    {
        return false;
    }
    if let Some(arguments) = object.get("arguments") {
        if !matches!(arguments, JsonValue::Object(_)) {
            return false;
        }
    }
    match object.get("status").and_then(JsonValue::as_str) {
        Some("pending") => only_extra(object, &["name", "arguments", "status"]),
        Some("ok") => only_extra(object, &["name", "arguments", "status", "result"]),
        Some("error") => {
            only_extra(object, &["name", "arguments", "status", "error"])
                && object.get("error").is_some_and(valid_normalized_error)
        }
        _ => false,
    }
}

fn only_extra(object: &JsonObject, allowed: &[&str]) -> bool {
    object.keys().all(|key| allowed.contains(&key))
}

fn parse_harness_meta(value: &JsonValue) -> Option<HarnessMeta> {
    let object = as_object(value)?;
    allowed_keys(object, &["name", "run"])?;
    let name = match object.get("name") {
        None => None,
        Some(JsonValue::String(name)) => Some(name.clone()),
        Some(_) => return None,
    };
    let run = match object.get("run") {
        None => None,
        Some(run) => Some(parse_harness_run(run)?),
    };
    Some(HarnessMeta { name, run })
}

fn parse_harness_run(value: &JsonValue) -> Option<HarnessRun> {
    let object = as_object(value)?;
    allowed_keys(
        object,
        &[
            "output",
            "session",
            "usage",
            "timings",
            "artifacts",
            "traces",
            "errors",
        ],
    )?;
    let session = parse_session(object.get("session")?)?;
    let usage = parse_usage(object.get("usage")?)?;
    let output = object.get("output").cloned();
    let timings = match object.get("timings") {
        None => None,
        Some(timings) => Some(parse_timing(timings)?),
    };
    let artifacts = match object.get("artifacts") {
        None => None,
        Some(JsonValue::Object(artifacts)) => Some(artifacts.clone()),
        Some(_) => return None,
    };
    let traces = match object.get("traces") {
        None => None,
        Some(JsonValue::Array(items)) => {
            if !items.iter().all(valid_trace) {
                return None;
            }
            Some(items.clone())
        }
        Some(_) => return None,
    };
    let errors = match object.get("errors")? {
        JsonValue::Array(items) => items
            .iter()
            .map(|item| match item {
                JsonValue::Object(error) => Some(error.clone()),
                _ => None,
            })
            .collect::<Option<Vec<_>>>()?,
        _ => return None,
    };
    Some(HarnessRun {
        output,
        session,
        usage,
        timings,
        artifacts,
        traces,
        errors,
    })
}

fn parse_session(value: &JsonValue) -> Option<NormalizedSession> {
    let object = as_object(value)?;
    allowed_keys(object, &["events", "provider", "model", "metadata"])?;
    let events = match object.get("events")? {
        JsonValue::Array(items) => {
            if !items.iter().all(valid_transcript_event) {
                return None;
            }
            items.clone()
        }
        _ => return None,
    };
    let provider = optional_string(object.get("provider"))?;
    let model = optional_string(object.get("model"))?;
    let metadata = match object.get("metadata") {
        None => None,
        Some(JsonValue::Object(metadata)) => Some(metadata.clone()),
        Some(_) => return None,
    };
    Some(NormalizedSession {
        events,
        provider,
        model,
        metadata,
    })
}

fn parse_usage(value: &JsonValue) -> Option<UsageSummary> {
    let object = as_object(value)?;
    allowed_keys(
        object,
        &[
            "provider",
            "model",
            "inputTokens",
            "outputTokens",
            "reasoningTokens",
            "totalTokens",
            "toolCalls",
            "retries",
            "metadata",
        ],
    )?;
    let provider = optional_string(object.get("provider"))?;
    let model = optional_string(object.get("model"))?;
    let metadata = match object.get("metadata") {
        None => None,
        Some(JsonValue::Object(metadata)) => Some(metadata.clone()),
        Some(_) => return None,
    };
    Some(UsageSummary {
        provider,
        model,
        input_tokens: optional_finite_field(object, "inputTokens")?,
        output_tokens: optional_finite_field(object, "outputTokens")?,
        reasoning_tokens: optional_finite_field(object, "reasoningTokens")?,
        total_tokens: optional_finite_field(object, "totalTokens")?,
        tool_calls: optional_finite_field(object, "toolCalls")?,
        retries: optional_finite_field(object, "retries")?,
        metadata,
    })
}

fn optional_finite_field(object: &JsonObject, key: &str) -> Option<Option<f64>> {
    match object.get(key) {
        None => Some(None),
        Some(JsonValue::Number(number)) if number.get().is_finite() => Some(Some(number.get())),
        Some(_) => None,
    }
}

fn parse_timing(value: &JsonValue) -> Option<TimingSummary> {
    let object = as_object(value)?;
    allowed_keys(object, &["totalMs", "metadata"])?;
    let total_ms = optional_finite_field(object, "totalMs")?;
    let metadata = match object.get("metadata") {
        None => None,
        Some(JsonValue::Object(metadata)) => Some(metadata.clone()),
        Some(_) => return None,
    };
    Some(TimingSummary { total_ms, metadata })
}

/// `TranscriptEventSchema` (discriminated on `type`, `.strict()`).
fn valid_transcript_event(value: &JsonValue) -> bool {
    let Some(object) = as_object(value) else {
        return false;
    };
    let kind = object.get("type").and_then(JsonValue::as_str);
    let shared = |allowed: &[&str]| only_extra(object, allowed);
    let opt_object = |key: &str| match object.get(key) {
        None => true,
        Some(JsonValue::Object(_)) => true,
        Some(_) => false,
    };
    let opt_string = |key: &str| match object.get(key) {
        None => true,
        Some(JsonValue::String(_)) => true,
        Some(_) => false,
    };
    let opt_finite = |key: &str| match object.get(key) {
        None => true,
        Some(JsonValue::Number(number)) => number.get().is_finite(),
        Some(_) => false,
    };
    match kind {
        Some("message") => {
            let role_ok = matches!(
                object.get("role").and_then(JsonValue::as_str),
                Some("system" | "user" | "assistant")
            );
            role_ok && shared(&["type", "role", "content", "metadata"]) && opt_object("metadata")
        }
        Some("tool_call") => {
            object
                .get("id")
                .is_some_and(|id| matches!(id, JsonValue::String(_)))
                && object
                    .get("name")
                    .is_some_and(|name| matches!(name, JsonValue::String(_)))
                && shared(&[
                    "type",
                    "id",
                    "name",
                    "arguments",
                    "startedAt",
                    "finishedAt",
                    "durationMs",
                    "metadata",
                ])
                && opt_object("arguments")
                && opt_string("startedAt")
                && opt_string("finishedAt")
                && opt_finite("durationMs")
                && opt_object("metadata")
        }
        Some("tool_result") => {
            object
                .get("toolCallId")
                .is_some_and(|id| matches!(id, JsonValue::String(_)))
                && shared(&[
                    "type",
                    "toolCallId",
                    "name",
                    "content",
                    "error",
                    "startedAt",
                    "finishedAt",
                    "durationMs",
                    "metadata",
                ])
                && opt_string("name")
                && opt_string("startedAt")
                && opt_string("finishedAt")
                && opt_finite("durationMs")
                && opt_object("metadata")
                && match object.get("error") {
                    None => true,
                    Some(error) => valid_normalized_error(error),
                }
        }
        _ => false,
    }
}

/// `NormalizedErrorSchema`: `message` string, `type` optional, catchall JSON.
fn valid_normalized_error(value: &JsonValue) -> bool {
    match as_object(value) {
        Some(object) => {
            object
                .get("message")
                .is_some_and(|message| matches!(message, JsonValue::String(_)))
                && match object.get("type") {
                    None => true,
                    Some(JsonValue::String(_)) => true,
                    Some(_) => false,
                }
        }
        None => false,
    }
}

/// `NormalizedTraceSchema`. Strictness on every field; `spans` validated by [`valid_span`].
fn valid_trace(value: &JsonValue) -> bool {
    let Some(object) = as_object(value) else {
        return false;
    };
    let allowed = [
        "id",
        "name",
        "startedAt",
        "finishedAt",
        "durationMs",
        "metadata",
        "spans",
    ];
    if !only_extra(object, &allowed) {
        return false;
    }
    let opt_string = |key: &str| match object.get(key) {
        None => true,
        Some(JsonValue::String(_)) => true,
        Some(_) => false,
    };
    opt_string("id")
        && opt_string("name")
        && opt_string("startedAt")
        && opt_string("finishedAt")
        && match object.get("durationMs") {
            None => true,
            Some(JsonValue::Number(number)) => number.get().is_finite(),
            Some(_) => false,
        }
        && match object.get("metadata") {
            None => true,
            Some(JsonValue::Object(_)) => true,
            Some(_) => false,
        }
        && match object.get("spans") {
            Some(JsonValue::Array(spans)) => spans.iter().all(valid_span),
            _ => false,
        }
}

fn valid_span(value: &JsonValue) -> bool {
    let Some(object) = as_object(value) else {
        return false;
    };
    let allowed = [
        "id",
        "traceId",
        "parentId",
        "name",
        "kind",
        "startedAt",
        "finishedAt",
        "durationMs",
        "status",
        "error",
        "attributes",
        "events",
    ];
    if !only_extra(object, &allowed) {
        return false;
    }
    let opt_string = |key: &str| match object.get(key) {
        None => true,
        Some(JsonValue::String(_)) => true,
        Some(_) => false,
    };
    object
        .get("name")
        .is_some_and(|name| matches!(name, JsonValue::String(_)))
        && opt_string("id")
        && opt_string("traceId")
        && opt_string("parentId")
        && opt_string("startedAt")
        && opt_string("finishedAt")
        && match object.get("kind").and_then(JsonValue::as_str) {
            None => object.get("kind").is_none(),
            Some(kind) => {
                matches!(
                    kind,
                    "run" | "agent" | "model" | "tool" | "guardrail" | "handoff" | "custom"
                )
            }
        }
        && match object.get("durationMs") {
            None => true,
            Some(JsonValue::Number(number)) => number.get().is_finite(),
            Some(_) => false,
        }
        && match object.get("status").and_then(JsonValue::as_str) {
            None => object.get("status").is_none(),
            Some(status) => matches!(status, "ok" | "error"),
        }
        && match object.get("error") {
            None => true,
            Some(error) => valid_normalized_error(error),
        }
        && match object.get("attributes") {
            None => true,
            Some(JsonValue::Object(_)) => true,
            Some(_) => false,
        }
        && match object.get("events") {
            None => true,
            Some(JsonValue::Array(events)) => events.iter().all(valid_span_event),
            Some(_) => false,
        }
}

fn valid_span_event(value: &JsonValue) -> bool {
    let Some(object) = as_object(value) else {
        return false;
    };
    if !only_extra(object, &["name", "timestamp", "attributes"]) {
        return false;
    }
    object
        .get("name")
        .is_some_and(|name| matches!(name, JsonValue::String(_)))
        && match object.get("timestamp") {
            None => true,
            Some(JsonValue::String(_)) => true,
            Some(_) => false,
        }
        && match object.get("attributes") {
            None => true,
            Some(JsonValue::Object(_)) => true,
            Some(_) => false,
        }
}

fn allowed_keys(object: &JsonObject, allowed: &[&str]) -> Option<()> {
    if object.keys().all(|key| allowed.contains(&key)) {
        Some(())
    } else {
        None
    }
}

fn optional_string(value: Option<&JsonValue>) -> Option<Option<String>> {
    match value {
        None => Some(None),
        Some(JsonValue::String(text)) => Some(Some(text.clone())),
        Some(_) => None,
    }
}

fn optional_finite(value: Option<&JsonValue>) -> Option<f64> {
    // `OptionalFiniteNumberSchema` preprocesses `null` and non-finite numbers to `undefined`.
    match value {
        Some(JsonValue::Number(number)) if number.get().is_finite() => Some(number.get()),
        _ => None,
    }
}

fn finite_field(object: &JsonObject, key: &str, label: &str) -> Result<f64, String> {
    match object.get(key) {
        Some(JsonValue::Number(number)) if number.get().is_finite() => Ok(number.get()),
        other => Err(invalid(label, other.cloned().unwrap_or(JsonValue::Null))),
    }
}

fn finite_number(value: &JsonValue, label: &str) -> Result<f64, String> {
    match value {
        JsonValue::Number(number) if number.get().is_finite() => Ok(number.get()),
        other => Err(invalid(label, other.clone())),
    }
}

fn string_field(object: &JsonObject, key: &str, label: &str) -> Result<String, String> {
    match object.get(key).and_then(JsonValue::as_str) {
        Some(text) => Ok(text.to_string()),
        _ => Err(invalid(
            label,
            object.get(key).cloned().unwrap_or(JsonValue::Null),
        )),
    }
}

fn bool_field(object: &JsonObject, key: &str, label: &str) -> Result<bool, String> {
    match object.get(key).and_then(JsonValue::as_bool) {
        Some(value) => Ok(value),
        _ => Err(invalid(
            label,
            object.get(key).cloned().unwrap_or(JsonValue::Null),
        )),
    }
}

fn as_object(value: &JsonValue) -> Option<&JsonObject> {
    value.as_object()
}

fn invalid(label: &str, value: impl std::fmt::Debug) -> String {
    format!("Invalid {label}: {value:?}")
}

/// JS number-to-string for a map key (`line` in `createCaseId`); integers print without `.0`.
fn number_key(value: f64) -> String {
    dpi_ai_core::JsNumber::new(value).to_json_text()
}

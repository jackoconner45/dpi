// Paired documentation-variant comparison reports, `packages/evals/src/report.ts`.
//
// A [`EvalObservation`] is one scheduled run's outcome; `summarizeEvalObservations` pairs control
// (`without_docs`) against treatment (`with_docs`) runs per `(evalSet, caseId, model, runNumber)`,
// blocks a pair unless both variants were expected once and observed once scored, and reports
// paired metric means, lift, flags, and per-variant operational totals; `formatEvalComparisonReport`
// renders the text form. `readTaskObservation` reads one task's `vitest.json` into an observation
// (see `crate::vitest_report` for the report parsing it uses).

use std::collections::HashMap;

use dpi_ai_core::{JsNumber, JsonValue};
use serde::{Serialize, Serializer};

use crate::locale_compare::locale_compare;
use crate::plan::{DocumentationVariant, EvalTask};
use crate::vitest_report::{VitestStatus, read_vitest_json_report_file};

/// The artifact key holding a `dpi` session JSONL snapshot, `DPI_SESSION_SNAPSHOT_ARTIFACT`.
pub const DPI_SESSION_SNAPSHOT_ARTIFACT: &str = "piSessionJsonl";

const CONTROL: DocumentationVariant = DocumentationVariant::WithoutDocs;
const TREATMENT: DocumentationVariant = DocumentationVariant::WithDocs;
const VARIANTS: [DocumentationVariant; 2] = [CONTROL, TREATMENT];

/// Identity of one scheduled run, `EvalRunIdentity`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EvalRunIdentity {
    /// `<eval set>`.
    pub eval_set: String,
    /// `<case>`.
    pub case_id: String,
    /// Which documentation variant.
    pub variant: DocumentationVariant,
    /// `provider/model`.
    pub model: String,
    /// 1-based repetition.
    pub run_number: u32,
}

/// A run the protocol says should have produced an observation, `ExpectedEvalRun`.
pub type ExpectedEvalRun = EvalRunIdentity;

/// Optional token/timing/cost metrics, `EvalMetrics`; `None` means not measured.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct EvalMetrics {
    /// `inputTokens`.
    pub input_tokens: Option<f64>,
    /// `outputTokens`.
    pub output_tokens: Option<f64>,
    /// `cacheReadTokens`.
    pub cache_read_tokens: Option<f64>,
    /// `cacheWriteTokens`.
    pub cache_write_tokens: Option<f64>,
    /// `totalTokens`.
    pub total_tokens: Option<f64>,
    /// `toolCalls`.
    pub tool_calls: Option<f64>,
    /// `totalMs`.
    pub total_ms: Option<f64>,
    /// `estimatedCostUsd`.
    pub estimated_cost_usd: Option<f64>,
}

/// Terminal outcome of a run, `EvalObservation`'s union member.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum EvalOutcome {
    /// Completed eval with a numeric score in `[0, 1]`.
    Scored {
        /// `score`.
        score: f64,
    },
    /// Completed eval with no score.
    Unscored,
    /// Case was skipped.
    Skipped,
    /// Case was pending.
    Pending,
    /// Case failed, was missing, or its harness run was invalid.
    Errored,
}

impl EvalOutcome {
    fn as_str(self) -> &'static str {
        match self {
            Self::Scored { .. } => "scored",
            Self::Unscored => "unscored",
            Self::Skipped => "skipped",
            Self::Pending => "pending",
            Self::Errored => "errored",
        }
    }
}

/// One observed run, `EvalObservation`.
#[derive(Clone, Debug, PartialEq)]
pub struct EvalObservation {
    /// Run identity.
    pub identity: EvalRunIdentity,
    /// Measured metrics.
    pub metrics: EvalMetrics,
    /// Terminal outcome.
    pub outcome: EvalOutcome,
}

impl Serialize for EvalObservation {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        // TS spreads `{...identity, ...metrics, outcome, score?}`, omitting `undefined` metrics.
        let metrics = [
            ("inputTokens", self.metrics.input_tokens),
            ("outputTokens", self.metrics.output_tokens),
            ("cacheReadTokens", self.metrics.cache_read_tokens),
            ("cacheWriteTokens", self.metrics.cache_write_tokens),
            ("totalTokens", self.metrics.total_tokens),
            ("toolCalls", self.metrics.tool_calls),
            ("totalMs", self.metrics.total_ms),
            ("estimatedCostUsd", self.metrics.estimated_cost_usd),
        ];
        let metric_count = metrics.iter().filter(|(_, value)| value.is_some()).count();
        let score_count = usize::from(matches!(self.outcome, EvalOutcome::Scored { .. }));
        let mut map = serializer.serialize_map(Some(5 + metric_count + score_count))?;
        map.serialize_entry("evalSet", &self.identity.eval_set)?;
        map.serialize_entry("caseId", &self.identity.case_id)?;
        map.serialize_entry("variant", &self.identity.variant)?;
        map.serialize_entry("model", &self.identity.model)?;
        map.serialize_entry("runNumber", &self.identity.run_number)?;
        for (key, value) in metrics {
            if let Some(value) = value {
                map.serialize_entry(key, &JsNumber::new(value))?;
            }
        }
        map.serialize_entry("outcome", self.outcome.as_str())?;
        if let EvalOutcome::Scored { score } = self.outcome {
            map.serialize_entry("score", &JsNumber::new(score))?;
        }
        map.end()
    }
}

/// `erroredObservation`: identity with `outcome: "errored"`, no metrics.
#[must_use]
pub fn errored_observation(task: &EvalTask) -> EvalObservation {
    EvalObservation {
        identity: task_identity(task),
        metrics: EvalMetrics::default(),
        outcome: EvalOutcome::Errored,
    }
}

fn task_identity(task: &EvalTask) -> EvalRunIdentity {
    EvalRunIdentity {
        eval_set: task.eval_set.clone(),
        case_id: task.case_id.clone(),
        variant: task.variant,
        model: task.model.clone(),
        run_number: task.run_number,
    }
}

/// Paired-metric summary, `PairedMetricSummary`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PairedMetricSummary {
    /// Number of pairs where both variants report the metric.
    pub eligible_pairs: usize,
    /// Mean over `without_docs`, `null` when no eligible pairs.
    pub control_mean: Option<JsNumber>,
    /// Mean over `with_docs`.
    pub treatment_mean: Option<JsNumber>,
    /// `treatmentMean - controlMean` to 15 significant digits.
    pub mean_delta: Option<JsNumber>,
}

/// One eval set's comparison, `EvalSetComparison`.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EvalSetComparison {
    /// `<eval set>`.
    pub eval_set: String,
    /// Total pairs in the design.
    pub total_pairs: usize,
    /// Pairs where both variants were scored.
    pub eligible_pairs: usize,
    /// `totalPairs - eligiblePairs`.
    pub blocked_pairs: usize,
    /// Pass rate without docs; `null` unless no blocked pairs and at least one pair.
    pub control_pass_rate: Option<JsNumber>,
    /// Pass rate with docs.
    pub treatment_pass_rate: Option<JsNumber>,
    /// `treatmentPassRate - controlPassRate`, 15 significant digits.
    pub lift: Option<JsNumber>,
    /// Comparison flags.
    pub flags: Vec<ComparisonFlag>,
    /// Paired `totalTokens`.
    pub total_tokens: PairedMetricSummary,
    /// Paired `toolCalls`.
    pub tool_calls: PairedMetricSummary,
    /// Paired `totalMs`.
    pub total_ms: PairedMetricSummary,
    /// Paired `estimatedCostUsd`.
    pub estimated_cost_usd: PairedMetricSummary,
}

/// `EvalSetComparison.flags` member.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum ComparisonFlag {
    /// Same pass rate both variants.
    NoLift,
    /// Treatment worse than control.
    NegativeDelta,
    /// Control pass rate is 1.
    ControlSaturated,
    /// Treatment pass rate is 1.
    TreatmentSaturated,
    /// A case outcome varies across repetitions within a variant.
    Flaky,
}

/// A pair that could not be compared, `BlockedPair`.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BlockedPair {
    /// `<eval set>`.
    pub eval_set: String,
    /// `<case>`.
    pub case_id: String,
    /// `provider/model`.
    pub model: String,
    /// Repetition.
    pub run_number: u32,
    /// Why the pair is blocked.
    pub reasons: Vec<String>,
}

/// A metric's operational total, `OperationalMetricTotal`.
#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OperationalMetricTotal {
    /// Runs that measured the metric.
    pub available_runs: usize,
    /// Sum, `null` when nothing measured.
    pub total: Option<JsNumber>,
}

/// Per-variant operational totals, `VariantTotals`.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VariantTotals {
    /// Which variant.
    pub variant: DocumentationVariant,
    /// Number of runs.
    pub runs: usize,
    /// `inputTokens`.
    pub input_tokens: OperationalMetricTotal,
    /// `outputTokens`.
    pub output_tokens: OperationalMetricTotal,
    /// `cacheReadTokens`.
    pub cache_read_tokens: OperationalMetricTotal,
    /// `cacheWriteTokens`.
    pub cache_write_tokens: OperationalMetricTotal,
    /// `totalTokens`.
    pub total_tokens: OperationalMetricTotal,
    /// `toolCalls`.
    pub tool_calls: OperationalMetricTotal,
    /// `totalMs`.
    pub total_ms: OperationalMetricTotal,
    /// `estimatedCostUsd`.
    pub estimated_cost_usd: OperationalMetricTotal,
}

/// `EvalComparisonReport`, `schemaVersion: 3`.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EvalComparisonReport {
    /// Schema version, always 3.
    pub schema_version: u32,
    /// SHA-256 of the protocol JSON.
    pub protocol_digest: String,
    /// Control variant, `"without_docs"`.
    pub control: DocumentationVariant,
    /// Treatment variant, `"with_docs"`.
    pub treatment: DocumentationVariant,
    /// Per eval-set comparisons, sorted by eval set.
    pub comparisons: Vec<EvalSetComparison>,
    /// Blocked pairs.
    pub blocked_pairs: Vec<BlockedPair>,
    /// Operational totals per variant `[without_docs, with_docs]`.
    pub operational_totals: Vec<VariantTotals>,
}

struct ScoredPair<'a> {
    control: &'a EvalObservation,
    treatment: &'a EvalObservation,
}

struct PairGroup {
    eval_set: String,
    case_id: String,
    model: String,
    run_number: u32,
    expected: HashMap<DocumentationVariant, usize>,
    observations: HashMap<DocumentationVariant, Vec<EvalObservation>>,
}

fn pair_key(identity: &EvalRunIdentity) -> String {
    // TS `JSON.stringify([evalSet, caseId, model, runNumber])`; built once per group.
    serde_json::to_string(&(
        identity.eval_set.as_str(),
        identity.case_id.as_str(),
        identity.model.as_str(),
        identity.run_number,
    ))
    .expect("string/number tuple serializes")
}

/// `summarizeEvalObservations`.
#[must_use]
pub fn summarize_eval_observations(
    protocol_digest: &str,
    expected_runs: &[ExpectedEvalRun],
    observations: &[EvalObservation],
) -> EvalComparisonReport {
    let groups = group_pairs(expected_runs, observations);
    let mut blocked_pairs: Vec<BlockedPair> = Vec::new();
    let mut pairs_by_eval_set: HashMap<String, Vec<ScoredPair>> = HashMap::new();
    let mut totals_by_eval_set: HashMap<String, usize> = HashMap::new();
    for group in &groups {
        *totals_by_eval_set
            .entry(group.eval_set.clone())
            .or_default() += 1;
        match resolve_pair(group) {
            PairResolution::Pair { control, treatment } => {
                pairs_by_eval_set
                    .entry(group.eval_set.clone())
                    .or_default()
                    .push(ScoredPair { control, treatment });
            }
            PairResolution::Blocked(blocked) => blocked_pairs.push(blocked),
        }
    }
    let mut eval_sets: Vec<&String> = totals_by_eval_set.keys().collect();
    eval_sets.sort_by(|left, right| locale_compare(left, right));
    let comparisons = eval_sets
        .into_iter()
        .map(|eval_set| {
            let total_pairs = totals_by_eval_set[eval_set];
            let pairs: &[ScoredPair] = pairs_by_eval_set.get(eval_set).map_or(&[], Vec::as_slice);
            let blocked_pair_count = total_pairs - pairs.len();
            let publish_headline = blocked_pair_count == 0 && !pairs.is_empty();
            let control_pass_rate = publish_headline.then(|| {
                pairs
                    .iter()
                    .filter(|pair| pair.control_score() >= 1.0)
                    .count() as f64
                    / pairs.len() as f64
            });
            let treatment_pass_rate = publish_headline.then(|| {
                pairs
                    .iter()
                    .filter(|pair| pair.treatment_score() >= 1.0)
                    .count() as f64
                    / pairs.len() as f64
            });
            EvalSetComparison {
                eval_set: eval_set.clone(),
                total_pairs,
                eligible_pairs: pairs.len(),
                blocked_pairs: blocked_pair_count,
                control_pass_rate: control_pass_rate.map(JsNumber::new),
                treatment_pass_rate: treatment_pass_rate.map(JsNumber::new),
                lift: match (control_pass_rate, treatment_pass_rate) {
                    (Some(control), Some(treatment)) => {
                        Some(JsNumber::new(difference(treatment, control)))
                    }
                    _ => None,
                },
                flags: comparison_flags(pairs, control_pass_rate, treatment_pass_rate),
                total_tokens: summarize_metric(pairs, |observation| {
                    observation.metrics.total_tokens
                }),
                tool_calls: summarize_metric(pairs, |observation| observation.metrics.tool_calls),
                total_ms: summarize_metric(pairs, |observation| observation.metrics.total_ms),
                estimated_cost_usd: summarize_metric(pairs, |observation| {
                    observation.metrics.estimated_cost_usd
                }),
            }
        })
        .collect();
    EvalComparisonReport {
        schema_version: 3,
        protocol_digest: protocol_digest.to_string(),
        control: CONTROL,
        treatment: TREATMENT,
        comparisons,
        blocked_pairs,
        operational_totals: vec![
            variant_totals(observations, CONTROL),
            variant_totals(observations, TREATMENT),
        ],
    }
}

impl<'a> ScoredPair<'a> {
    fn control_score(&self) -> f64 {
        score(self.control)
    }

    fn treatment_score(&self) -> f64 {
        score(self.treatment)
    }
}

fn score(observation: &EvalObservation) -> f64 {
    match observation.outcome {
        EvalOutcome::Scored { score } => score,
        _ => unreachable!("only scored observations form pairs"),
    }
}

/// `Number((treatment - control).toPrecision(15))`.
fn difference(treatment: f64, control: f64) -> f64 {
    crate::js_number::to_precision(treatment - control, 15)
}

fn group_pairs(
    expected_runs: &[ExpectedEvalRun],
    observations: &[EvalObservation],
) -> Vec<PairGroup> {
    let mut groups: HashMap<String, PairGroup> = HashMap::new();
    let get_group =
        |identity: &EvalRunIdentity, groups: &mut HashMap<String, PairGroup>| -> String {
            let key = pair_key(identity);
            if !groups.contains_key(&key) {
                groups.insert(
                    key.clone(),
                    PairGroup {
                        eval_set: identity.eval_set.clone(),
                        case_id: identity.case_id.clone(),
                        model: identity.model.clone(),
                        run_number: identity.run_number,
                        expected: HashMap::new(),
                        observations: HashMap::new(),
                    },
                );
            }
            key
        };
    for expected in expected_runs {
        let key = get_group(expected, &mut groups);
        let group = groups.get_mut(&key).expect("just inserted");
        *group.expected.entry(expected.variant).or_default() += 1;
    }
    for observation in observations {
        let key = get_group(&observation.identity, &mut groups);
        let group = groups.get_mut(&key).expect("just inserted");
        group
            .observations
            .entry(observation.identity.variant)
            .or_default()
            .push(observation.clone());
    }
    let mut groups: Vec<PairGroup> = groups.into_values().collect();
    groups.sort_by(|left, right| {
        locale_compare(&left.eval_set, &right.eval_set)
            .then_with(|| locale_compare(&left.case_id, &right.case_id))
            .then_with(|| locale_compare(&left.model, &right.model))
            .then_with(|| left.run_number.cmp(&right.run_number))
    });
    groups
}

enum PairResolution<'a> {
    Pair {
        control: &'a EvalObservation,
        treatment: &'a EvalObservation,
    },
    Blocked(BlockedPair),
}

fn resolve_pair(group: &PairGroup) -> PairResolution<'_> {
    let mut reasons: Vec<String> = Vec::new();
    for variant in VARIANTS {
        let expected = group.expected.get(&variant).copied().unwrap_or(0);
        let observed = group.observations.get(&variant).map_or(0, Vec::len);
        let empty: Vec<EvalObservation> = Vec::new();
        let observed_runs = group.observations.get(&variant).unwrap_or(&empty);
        if expected != 1 {
            reasons.push(format!(
                "{}: design expected 1 run, found {expected}",
                variant.as_str()
            ));
        }
        if observed != expected {
            let s = if expected == 1 { "" } else { "s" };
            reasons.push(format!(
                "{}: expected {expected} observation{s}, found {observed}",
                variant.as_str()
            ));
        }
        if expected == 1
            && observed == 1
            && !matches!(observed_runs[0].outcome, EvalOutcome::Scored { .. })
        {
            reasons.push(format!(
                "{}: {}",
                variant.as_str(),
                observed_runs[0].outcome.as_str()
            ));
        }
    }
    if !reasons.is_empty() {
        return PairResolution::Blocked(BlockedPair {
            eval_set: group.eval_set.clone(),
            case_id: group.case_id.clone(),
            model: group.model.clone(),
            run_number: group.run_number,
            reasons,
        });
    }
    let control = &group
        .observations
        .get(&CONTROL)
        .expect("checked observed == 1")[0];
    let treatment = &group
        .observations
        .get(&TREATMENT)
        .expect("checked observed == 1")[0];
    PairResolution::Pair { control, treatment }
}

fn mean(values: &[f64]) -> Option<f64> {
    (!values.is_empty()).then(|| values.iter().sum::<f64>() / values.len() as f64)
}

fn summarize_metric(
    pairs: &[ScoredPair],
    select: impl Fn(&EvalObservation) -> Option<f64>,
) -> PairedMetricSummary {
    let mut control: Vec<f64> = Vec::new();
    let mut treatment: Vec<f64> = Vec::new();
    for pair in pairs {
        let control_value = select(pair.control);
        let treatment_value = select(pair.treatment);
        if let (Some(control_value), Some(treatment_value)) = (control_value, treatment_value) {
            control.push(control_value);
            treatment.push(treatment_value);
        }
    }
    let control_mean = mean(&control);
    let treatment_mean = mean(&treatment);
    PairedMetricSummary {
        eligible_pairs: control.len(),
        control_mean: control_mean.map(JsNumber::new),
        treatment_mean: treatment_mean.map(JsNumber::new),
        mean_delta: match (control_mean, treatment_mean) {
            (Some(control), Some(treatment)) => Some(JsNumber::new(difference(treatment, control))),
            _ => None,
        },
    }
}

fn operational_total(
    runs: &[&EvalObservation],
    select: impl Fn(&EvalObservation) -> Option<f64>,
) -> OperationalMetricTotal {
    let values: Vec<f64> = runs.iter().filter_map(|run| select(run)).collect();
    OperationalMetricTotal {
        available_runs: values.len(),
        total: (!values.is_empty()).then(|| JsNumber::new(values.iter().sum::<f64>())),
    }
}

fn variant_totals(
    observations: &[EvalObservation],
    variant: DocumentationVariant,
) -> VariantTotals {
    let runs: Vec<&EvalObservation> = observations
        .iter()
        .filter(|observation| observation.identity.variant == variant)
        .collect();
    VariantTotals {
        variant,
        runs: runs.len(),
        input_tokens: operational_total(&runs, |observation| observation.metrics.input_tokens),
        output_tokens: operational_total(&runs, |observation| observation.metrics.output_tokens),
        cache_read_tokens: operational_total(&runs, |observation| {
            observation.metrics.cache_read_tokens
        }),
        cache_write_tokens: operational_total(&runs, |observation| {
            observation.metrics.cache_write_tokens
        }),
        total_tokens: operational_total(&runs, |observation| observation.metrics.total_tokens),
        tool_calls: operational_total(&runs, |observation| observation.metrics.tool_calls),
        total_ms: operational_total(&runs, |observation| observation.metrics.total_ms),
        estimated_cost_usd: operational_total(&runs, |observation| {
            observation.metrics.estimated_cost_usd
        }),
    }
}

fn comparison_flags(
    pairs: &[ScoredPair],
    control_pass_rate: Option<f64>,
    treatment_pass_rate: Option<f64>,
) -> Vec<ComparisonFlag> {
    let mut flags: Vec<ComparisonFlag> = Vec::new();
    if let (Some(control_pass_rate), Some(treatment_pass_rate)) =
        (control_pass_rate, treatment_pass_rate)
    {
        if control_pass_rate == treatment_pass_rate {
            flags.push(ComparisonFlag::NoLift);
        }
        if treatment_pass_rate < control_pass_rate {
            flags.push(ComparisonFlag::NegativeDelta);
        }
        if control_pass_rate == 1.0 {
            flags.push(ComparisonFlag::ControlSaturated);
        }
        if treatment_pass_rate == 1.0 {
            flags.push(ComparisonFlag::TreatmentSaturated);
        }
    }
    // `flaky`: any (caseId, variant) key whose passing set has more than one value.
    let mut outcomes: HashMap<(String, DocumentationVariant), (bool, bool)> = HashMap::new();
    for pair in pairs {
        record_outcome(&mut outcomes, pair.control);
        record_outcome(&mut outcomes, pair.treatment);
    }
    if outcomes
        .values()
        .any(|(seen_false, seen_true)| *seen_false && *seen_true)
    {
        flags.push(ComparisonFlag::Flaky);
    }
    flags
}

fn record_outcome(
    outcomes: &mut HashMap<(String, DocumentationVariant), (bool, bool)>,
    observation: &EvalObservation,
) {
    let key = (
        observation.identity.case_id.clone(),
        observation.identity.variant,
    );
    let entry = outcomes.entry(key).or_default();
    if score(observation) >= 1.0 {
        entry.1 = true;
    } else {
        entry.0 = true;
    }
}

/// `formatEvalComparisonReport`. Bold `Documentation Eval Comparisons`, ANSI-styled (`styleText`).
#[must_use]
pub fn format_eval_comparison_report(report: &EvalComparisonReport) -> String {
    if report.comparisons.is_empty() {
        return String::new();
    }
    let mut lines: Vec<String> = vec![style_bold("Documentation Eval Comparisons")];
    for comparison in &report.comparisons {
        lines.push(format!("  {}", comparison.eval_set));
        lines.push(format!(
            "         Pairs  {}/{} eligible",
            comparison.eligible_pairs, comparison.total_pairs
        ));
        match comparison.lift {
            None => {
                if comparison.blocked_pairs > 0 {
                    lines.push("     Pass rate  withheld because pairs are blocked".to_string());
                } else {
                    lines.push("     Pass rate  unavailable".to_string());
                }
            }
            Some(lift) => {
                let control = percentage(comparison.control_pass_rate.map(|value| value.get()));
                let treatment = percentage(comparison.treatment_pass_rate.map(|value| value.get()));
                lines.push(format!(
                    "     Pass rate  {} pp (with {treatment}, without {control})",
                    signed(lift.get() * 100.0, 1)
                ));
            }
        }
        if !comparison.flags.is_empty() {
            let flags: Vec<&str> = comparison.flags.iter().map(flag_name).collect();
            lines.push(format!("         Flags  {}", flags.join(", ")));
        }
        lines.push(paired_metric("Tokens", comparison.total_tokens, ""));
        lines.push(paired_metric("Tools", comparison.tool_calls, ""));
        lines.push(paired_metric("Latency", comparison.total_ms, "ms"));
        let cost = comparison.estimated_cost_usd;
        match (cost.mean_delta, cost.control_mean, cost.treatment_mean) {
            (Some(mean_delta), Some(control_mean), Some(treatment_mean)) => {
                let sign = if mean_delta.get() >= 0.0 { "+" } else { "-" };
                lines.push(format!(
                    "     Est. cost  {sign}${} (with ${}, without ${}, {} pairs)",
                    to_fixed(mean_delta.get().abs(), 4),
                    to_fixed(treatment_mean.get(), 4),
                    to_fixed(control_mean.get(), 4),
                    cost.eligible_pairs
                ));
            }
            _ => lines.push("     Est. cost  unavailable".to_string()),
        }
    }
    lines.push("  Operational totals".to_string());
    for totals in &report.operational_totals {
        let tokens = operational_metric(totals.total_tokens, totals.runs, |total| {
            format!("{} tokens", trim_num(total))
        });
        let tools = operational_metric(totals.tool_calls, totals.runs, |total| {
            format!("{} tools", trim_num(total))
        });
        let latency = operational_metric(totals.total_ms, totals.runs, |total| {
            format!("{}s", to_fixed(total / 1000.0, 2))
        });
        let cost = operational_metric(totals.estimated_cost_usd, totals.runs, |total| {
            format!("${} cost", to_fixed(total, 4))
        });
        lines.push(format!(
            "    {}: {} runs, {tokens}, {tools}, {latency}, {cost}",
            totals.variant.as_str(),
            totals.runs
        ));
    }
    if !report.blocked_pairs.is_empty() {
        lines.push("  Blocked pairs".to_string());
        for blocked in &report.blocked_pairs {
            lines.push(format!(
                "    {}/{}/{}/run-{}: {}",
                blocked.eval_set,
                blocked.case_id,
                blocked.model,
                blocked.run_number,
                blocked.reasons.join("; ")
            ));
        }
    }
    lines.join("\n")
}

fn flag_name(flag: &ComparisonFlag) -> &'static str {
    match flag {
        ComparisonFlag::NoLift => "no-lift",
        ComparisonFlag::NegativeDelta => "negative-delta",
        ComparisonFlag::ControlSaturated => "control-saturated",
        ComparisonFlag::TreatmentSaturated => "treatment-saturated",
        ComparisonFlag::Flaky => "flaky",
    }
}

fn percentage(value: Option<f64>) -> String {
    match value {
        None => "unavailable".to_string(),
        Some(value) => format!("{}%", to_fixed(value * 100.0, 1)),
    }
}

/// `${value >= 0 ? "+" : ""}${value.toFixed(digits)}`.
fn signed(value: f64, digits: usize) -> String {
    let sign = if value >= 0.0 { "+" } else { "" };
    format!("{sign}{}", to_fixed(value, digits))
}

fn paired_metric(label: &str, metric: PairedMetricSummary, unit: &str) -> String {
    match (
        metric.mean_delta,
        metric.control_mean,
        metric.treatment_mean,
    ) {
        (Some(mean_delta), Some(control_mean), Some(treatment_mean)) => format!(
            "    {}  {}{unit} (with {}{unit}, without {}{unit}, {} pairs)",
            crate::js_number::pad_start(label, 10),
            signed(mean_delta.get(), 1),
            to_fixed(treatment_mean.get(), 1),
            to_fixed(control_mean.get(), 1),
            metric.eligible_pairs
        ),
        _ => format!(
            "    {}  unavailable",
            crate::js_number::pad_start(label, 10)
        ),
    }
}

fn operational_metric(
    metric: OperationalMetricTotal,
    runs: usize,
    format: impl Fn(f64) -> String,
) -> String {
    match metric.total {
        None => format!("unavailable (0/{runs} measured)"),
        Some(total) => {
            let coverage = if metric.available_runs == runs {
                String::new()
            } else {
                format!(" ({}/{runs} measured)", metric.available_runs)
            };
            format!("{}{coverage}", format(total.get()))
        }
    }
}

/// JS `${number}` rendering for the operational-total formats (`${total} tokens` etc.).
fn trim_num(total: f64) -> String {
    JsNumber::new(total).to_json_text()
}

fn to_fixed(value: f64, digits: usize) -> String {
    crate::js_number::to_fixed(value, digits)
}

/// `styleText("bold", text)`.
fn style_bold(text: &str) -> String {
    format!("\u{1b}[1m{text}\u{1b}[22m")
}

/// `readTaskObservation`: read one task's `vitest.json`, classify it, persist its session snapshot.
///
/// Report reading is total (any parse error becomes `errored`), but a failed session-snapshot write
/// propagates, as it does in the original (`persistSession` is not wrapped in `try`).
pub async fn read_task_observation(
    task: &EvalTask,
    report_path: &std::path::Path,
    artifact_directory: &std::path::Path,
) -> Result<EvalObservation, std::io::Error> {
    read_task_observation_sync(task, report_path, artifact_directory)
}

/// Blocking form of [`read_task_observation`]; the original is async only for filesystem I/O.
pub fn read_task_observation_sync(
    task: &EvalTask,
    report_path: &std::path::Path,
    artifact_directory: &std::path::Path,
) -> Result<EvalObservation, std::io::Error> {
    let identity = task_identity(task);
    let errored = |identity: &EvalRunIdentity| EvalObservation {
        identity: identity.clone(),
        metrics: EvalMetrics::default(),
        outcome: EvalOutcome::Errored,
    };
    // `Promise.all([readReportWorkspace, readVitestJsonReportFile]).catch(() => undefined)`.
    let raw_report = read_vitest_json_report_file(report_path);
    let workspace = crate::vitest_report::read_report_workspace_file(report_path);
    let (Ok(raw_report), Ok(workspace)) = (raw_report, workspace) else {
        return Ok(errored(&identity));
    };
    let reported_full_name = format!("{} {}", task.eval_set, task.case_id);
    let assertions: Vec<_> = raw_report
        .test_results
        .iter()
        .flat_map(|file| file.assertion_results.iter())
        .filter(|assertion| assertion.full_name == reported_full_name)
        .collect();
    if assertions.len() != 1 {
        return Ok(errored(&identity));
    }
    let assertion = assertions[0];
    let status_outcome = classify_case_status(assertion.status);
    if matches!(
        status_outcome,
        StatusOutcome::Skipped | StatusOutcome::Pending
    ) {
        return Ok(EvalObservation {
            identity,
            metrics: EvalMetrics::default(),
            outcome: match status_outcome {
                StatusOutcome::Skipped => EvalOutcome::Skipped,
                _ => EvalOutcome::Pending,
            },
        });
    }
    let case_results: Vec<_> = workspace
        .iter()
        .filter(|case| case.full_name == reported_full_name)
        .collect();
    if case_results.len() != 1 {
        return Ok(errored(&identity));
    }
    let case_result = case_results[0];
    if case_result.status != assertion.status {
        return Ok(errored(&identity));
    }
    let Some(run) = case_result
        .harness
        .as_ref()
        .and_then(|harness| harness.run.as_ref())
    else {
        return Ok(errored(&identity));
    };
    persist_session(artifact_directory, task, case_result)?;
    // `run.usage.provider && run.usage.model ? `${provider}/${model}` : undefined`.
    let actual_model = match (&run.usage.provider, &run.usage.model) {
        (Some(provider), Some(model)) if !provider.is_empty() && !model.is_empty() => {
            Some(format!("{provider}/{model}"))
        }
        _ => None,
    };
    if actual_model.as_deref() != Some(task.model.as_str()) {
        return Ok(errored(&identity));
    }
    let usage = &run.usage;
    let metrics_result = (|| {
        Ok::<EvalMetrics, String>(EvalMetrics {
            input_tokens: optional_metric(usage.input_tokens, "inputTokens")?,
            output_tokens: optional_metric(usage.output_tokens, "outputTokens")?,
            cache_read_tokens: optional_metric_raw(
                usage
                    .metadata
                    .as_ref()
                    .and_then(|m| m.get("cacheReadTokens")),
                "cacheReadTokens",
            )?,
            cache_write_tokens: optional_metric_raw(
                usage
                    .metadata
                    .as_ref()
                    .and_then(|m| m.get("cacheWriteTokens")),
                "cacheWriteTokens",
            )?,
            total_tokens: optional_metric(usage.total_tokens, "totalTokens")?,
            tool_calls: optional_metric(usage.tool_calls, "toolCalls")?,
            total_ms: optional_metric(run.timings.as_ref().and_then(|t| t.total_ms), "totalMs")?,
            estimated_cost_usd: optional_metric_raw(
                usage
                    .metadata
                    .as_ref()
                    .and_then(|m| m.get("estimatedCostUsd")),
                "estimatedCostUsd",
            )?,
        })
    })();
    let Ok(metrics) = metrics_result else {
        return Ok(errored(&identity));
    };
    if matches!(status_outcome, StatusOutcome::Errored) || !run.errors.is_empty() {
        return Ok(EvalObservation {
            identity,
            metrics,
            outcome: EvalOutcome::Errored,
        });
    }
    // `validateScore(caseResult.eval?.avgScore)`.
    let score = match case_result.eval.as_ref().and_then(|eval| eval.avg_score) {
        None => None,
        Some(score) => match validate_score(score) {
            Ok(score) => Some(score),
            Err(()) => {
                return Ok(EvalObservation {
                    identity,
                    metrics,
                    outcome: EvalOutcome::Errored,
                });
            }
        },
    };
    Ok(match score {
        None => EvalObservation {
            identity,
            metrics,
            outcome: EvalOutcome::Unscored,
        },
        Some(score) => EvalObservation {
            identity,
            metrics,
            outcome: EvalOutcome::Scored { score },
        },
    })
}

/// The async `persistSession`: write `session.jsonl` under `<artifactDir>/<variant>/sessions/<sha256(identity)>`.
///
/// The session artifact is `harness.run.artifacts.piSessionJsonl`, a string; nothing happens when
/// it is absent. Write failures propagate, as in the original.
fn persist_session(
    artifact_directory: &std::path::Path,
    task: &EvalTask,
    case_result: &crate::vitest_report::ReportCase,
) -> Result<(), std::io::Error> {
    let session = case_result
        .harness
        .as_ref()
        .and_then(|harness| harness.run.as_ref())
        .and_then(|run| run.artifacts.as_ref())
        .and_then(|artifacts| artifacts.get(DPI_SESSION_SNAPSHOT_ARTIFACT))
        .and_then(JsonValue::as_str);
    let Some(session) = session else {
        return Ok(());
    };
    // TS `JSON.stringify([evalSet, caseId, variant, model, runNumber])` sha256.
    let identity = serde_json::to_string(&(
        task.eval_set.as_str(),
        task.case_id.as_str(),
        task.variant.as_str(),
        task.model.as_str(),
        task.run_number,
    ))
    .expect("string tuple serializes");
    let directory = artifact_directory
        .join(task.variant.as_str())
        .join("sessions")
        .join(crate::sha::sha256_hex(identity.as_bytes()));
    std::fs::create_dir_all(&directory)?;
    #[cfg(unix)]
    {
        // `mkdir { recursive: true, mode: 0o700 }`.
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700))?;
    }
    let file = directory.join("session.jsonl");
    std::fs::write(&file, session)?;
    #[cfg(unix)]
    {
        // `mode: 0o600`.
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

/// `classifyCaseStatus`.
fn classify_case_status(status: VitestStatus) -> StatusOutcome {
    match status {
        VitestStatus::Failed => StatusOutcome::Errored,
        VitestStatus::Skipped | VitestStatus::Todo | VitestStatus::Disabled => {
            StatusOutcome::Skipped
        }
        VitestStatus::Pending => StatusOutcome::Pending,
        VitestStatus::Passed => StatusOutcome::Passed,
    }
}

enum StatusOutcome {
    Errored,
    Skipped,
    Pending,
    Passed,
}

/// `optionalMetric`: `undefined` -> `undefined`, else a finite non-negative number or `TypeError`.
fn optional_metric(value: Option<f64>, name: &str) -> Result<Option<f64>, String> {
    match value {
        None => Ok(None),
        Some(value) if value.is_finite() && value >= 0.0 => Ok(Some(value)),
        Some(_) => Err(format!("{name} must be a finite non-negative number.")),
    }
}

/// `optionalMetric` over an untyped JSON value: `undefined` -> `undefined`, anything but a finite
/// non-negative number -> `TypeError`.
fn optional_metric_raw(value: Option<&JsonValue>, name: &str) -> Result<Option<f64>, String> {
    match value {
        None => Ok(None),
        // `value === undefined` -> `undefined`; a `null` JSON value is not `undefined`, so it throws.
        Some(JsonValue::Number(number)) => optional_metric(Some(number.get()), name),
        Some(_) => Err(format!("{name} must be a finite non-negative number.")),
    }
}

/// `validateScore`: `null`/`undefined` -> `undefined`, else a finite `[0, 1]` number or `TypeError`.
fn validate_score(score: f64) -> Result<f64, ()> {
    if score.is_finite() && (0.0..=1.0).contains(&score) {
        Ok(score)
    } else {
        Err(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plan::DocumentationVariant;

    fn identity(variant: DocumentationVariant, run_number: u32) -> EvalRunIdentity {
        EvalRunIdentity {
            eval_set: "tool access".to_string(),
            case_id: "create".to_string(),
            variant,
            model: "fixture/model".to_string(),
            run_number,
        }
    }

    fn scored(
        variant: DocumentationVariant,
        run_number: u32,
        score: f64,
        metrics: EvalMetrics,
    ) -> EvalObservation {
        EvalObservation {
            identity: identity(variant, run_number),
            metrics,
            outcome: EvalOutcome::Scored { score },
        }
    }

    fn metrics(
        total_tokens: Option<f64>,
        tool_calls: Option<f64>,
        total_ms: Option<f64>,
        cost: Option<f64>,
    ) -> EvalMetrics {
        EvalMetrics {
            total_tokens,
            tool_calls,
            total_ms,
            estimated_cost_usd: cost,
            ..EvalMetrics::default()
        }
    }

    fn errored(
        variant: DocumentationVariant,
        run_number: u32,
        total_tokens: Option<f64>,
    ) -> EvalObservation {
        EvalObservation {
            identity: identity(variant, run_number),
            metrics: EvalMetrics {
                total_tokens,
                ..EvalMetrics::default()
            },
            outcome: EvalOutcome::Errored,
        }
    }

    fn expected_for(run_numbers: &[u32]) -> Vec<ExpectedEvalRun> {
        let mut expected = Vec::new();
        for run_number in run_numbers {
            expected.push(identity(DocumentationVariant::WithoutDocs, *run_number));
            expected.push(identity(DocumentationVariant::WithDocs, *run_number));
        }
        expected
    }

    // Ported from packages/evals/test/comparison.test.ts.
    #[test]
    fn computes_paired_lift_and_efficiency_deltas() {
        let observations = vec![
            scored(
                DocumentationVariant::WithoutDocs,
                1,
                0.0,
                metrics(Some(100.0), Some(3.0), Some(1000.0), Some(0.01)),
            ),
            scored(
                DocumentationVariant::WithDocs,
                1,
                1.0,
                metrics(Some(120.0), Some(2.0), Some(800.0), Some(0.01)),
            ),
            scored(
                DocumentationVariant::WithoutDocs,
                2,
                1.0,
                metrics(Some(200.0), Some(2.0), Some(1000.0), Some(0.01)),
            ),
            scored(
                DocumentationVariant::WithDocs,
                2,
                1.0,
                metrics(Some(180.0), Some(2.0), Some(1000.0), Some(0.01)),
            ),
        ];
        let report = summarize_eval_observations("digest", &expected_for(&[1, 2]), &observations);
        let comparison = &report.comparisons[0];
        assert_eq!(comparison.eval_set, "tool access");
        assert_eq!(comparison.total_pairs, 2);
        assert_eq!(comparison.eligible_pairs, 2);
        assert_eq!(comparison.blocked_pairs, 0);
        assert_eq!(
            comparison.control_pass_rate.map(|value| value.get()),
            Some(0.5)
        );
        assert_eq!(
            comparison.treatment_pass_rate.map(|value| value.get()),
            Some(1.0)
        );
        assert_eq!(comparison.lift.map(|value| value.get()), Some(0.5));
        assert_eq!(comparison.total_tokens.eligible_pairs, 2);
        assert_eq!(
            comparison
                .total_tokens
                .control_mean
                .map(|value| value.get()),
            Some(150.0)
        );
        assert_eq!(
            comparison
                .total_tokens
                .treatment_mean
                .map(|value| value.get()),
            Some(150.0)
        );
        assert_eq!(
            comparison.total_tokens.mean_delta.map(|value| value.get()),
            Some(0.0)
        );
        assert_eq!(
            comparison.tool_calls.control_mean.map(|value| value.get()),
            Some(2.5)
        );
        assert_eq!(
            comparison
                .tool_calls
                .treatment_mean
                .map(|value| value.get()),
            Some(2.0)
        );
        assert_eq!(
            comparison.tool_calls.mean_delta.map(|value| value.get()),
            Some(-0.5)
        );
        assert_eq!(
            comparison.total_ms.control_mean.map(|value| value.get()),
            Some(1000.0)
        );
        assert_eq!(
            comparison.total_ms.treatment_mean.map(|value| value.get()),
            Some(900.0)
        );
        assert_eq!(
            comparison.total_ms.mean_delta.map(|value| value.get()),
            Some(-100.0)
        );
        assert_eq!(
            comparison
                .estimated_cost_usd
                .mean_delta
                .map(|value| value.get()),
            Some(0.0)
        );
    }

    #[test]
    fn fails_closed_for_incomplete_and_errored_pairs_while_retaining_totals() {
        let observations = vec![
            scored(
                DocumentationVariant::WithoutDocs,
                1,
                0.0,
                metrics(Some(100.0), Some(2.0), Some(1000.0), Some(0.01)),
            ),
            errored(DocumentationVariant::WithDocs, 1, Some(120.0)),
            scored(
                DocumentationVariant::WithoutDocs,
                2,
                1.0,
                metrics(Some(200.0), Some(2.0), Some(1000.0), Some(0.01)),
            ),
        ];
        let report = summarize_eval_observations("digest", &expected_for(&[1, 2]), &observations);
        let comparison = &report.comparisons[0];
        assert_eq!(comparison.total_pairs, 2);
        assert_eq!(comparison.eligible_pairs, 0);
        assert_eq!(comparison.blocked_pairs, 2);
        assert_eq!(comparison.lift, None);
        assert_eq!(report.blocked_pairs.len(), 2);
        assert_eq!(report.blocked_pairs[0].run_number, 1);
        assert_eq!(
            report.blocked_pairs[0].reasons,
            vec!["with_docs: errored".to_string()]
        );
        assert_eq!(report.blocked_pairs[1].run_number, 2);
        assert_eq!(
            report.blocked_pairs[1].reasons,
            vec!["with_docs: expected 1 observation, found 0".to_string()]
        );
        assert_eq!(report.operational_totals[0].total_tokens.available_runs, 2);
        assert_eq!(
            report.operational_totals[0]
                .total_tokens
                .total
                .map(|value| value.get()),
            Some(300.0)
        );
    }

    #[test]
    fn blocks_duplicate_observations_and_keeps_missing_metrics_distinct_from_zero() {
        let without_tokens = EvalObservation {
            identity: identity(DocumentationVariant::WithoutDocs, 1),
            metrics: EvalMetrics::default(),
            outcome: EvalOutcome::Scored { score: 1.0 },
        };
        let report = summarize_eval_observations(
            "digest",
            &expected_for(&[1]),
            &[
                without_tokens.clone(),
                without_tokens,
                scored(
                    DocumentationVariant::WithDocs,
                    1,
                    1.0,
                    metrics(Some(0.0), Some(2.0), Some(1000.0), Some(0.01)),
                ),
            ],
        );
        assert_eq!(
            report.blocked_pairs[0].reasons,
            vec!["without_docs: expected 1 observation, found 2".to_string()]
        );
        assert_eq!(report.operational_totals[0].total_tokens.available_runs, 0);
        assert_eq!(report.operational_totals[0].total_tokens.total, None);
        assert_eq!(report.operational_totals[1].total_tokens.available_runs, 1);
        assert_eq!(
            report.operational_totals[1]
                .total_tokens
                .total
                .map(|value| value.get()),
            Some(0.0)
        );
    }

    #[test]
    fn formats_blocked_comparisons_and_operational_totals() {
        let observations = vec![
            scored(
                DocumentationVariant::WithoutDocs,
                1,
                1.0,
                metrics(Some(100.0), Some(2.0), Some(1000.0), Some(0.01)),
            ),
            scored(
                DocumentationVariant::WithDocs,
                1,
                1.0,
                metrics(Some(100.0), Some(2.0), Some(1000.0), Some(0.01)),
            ),
        ];
        let report = summarize_eval_observations("digest", &expected_for(&[1, 2]), &observations);
        let formatted = strip_ansi(&format_eval_comparison_report(&report));
        assert!(formatted.contains("Documentation Eval Comparisons"));
        assert!(formatted.contains("Pass rate  withheld because pairs are blocked"));
        assert!(formatted.contains("without_docs: 1 runs"));
    }

    fn strip_ansi(text: &str) -> String {
        // `stripVTControlCharacters`; only bold is emitted here.
        text.replace("\u{1b}[1m", "").replace("\u{1b}[22m", "")
    }

    fn unique() -> u128 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    }

    fn task() -> EvalTask {
        EvalTask {
            file: "evals/example.docs.eval.ts".to_string(),
            full_name: "Example workflow > handles the case".to_string(),
            eval_set: "Example workflow".to_string(),
            case_id: "handles the case".to_string(),
            variant: DocumentationVariant::WithoutDocs,
            model: "fixture/model".to_string(),
            run_number: 1,
        }
    }

    const SESSION: &str = "{\"type\":\"session\"}\n";

    fn vitest_report(assertions: serde_json::Value) -> serde_json::Value {
        let results = assertions.as_array().cloned().unwrap_or_default();
        let count = |status: &str| {
            results
                .iter()
                .filter(|result| result["status"] == status)
                .count()
        };
        serde_json::json!({
            "numFailedTests": count("failed"),
            "numPassedTests": count("passed"),
            "numPendingTests": count("pending") + count("skipped") + count("disabled"),
            "numTodoTests": count("todo"),
            "numTotalTests": results.len(),
            "startTime": 0,
            "success": count("failed") == 0,
            "testResults": [{
                "message": "",
                "name": "/repo/packages/evals/evals/example.docs.eval.ts",
                "status": if count("failed") == 0 { "passed" } else { "failed" },
                "assertionResults": results,
            }],
        })
    }

    fn assertion(status: &str, case_id: &str, meta: serde_json::Value) -> serde_json::Value {
        serde_json::json!({
            "ancestorTitles": ["Example workflow"],
            "fullName": format!("Example workflow {case_id}"),
            "status": status,
            "title": case_id,
            "failureMessages": [],
            "meta": meta,
        })
    }

    fn scored_meta() -> serde_json::Value {
        serde_json::json!({
            "eval": { "avgScore": 0.5, "scores": [{ "name": "StructuredOutputJudge", "score": 0.5 }], "thresholdFailed": false },
            "harness": {
                "name": "without_docs",
                "run": {
                    "output": { "ok": true },
                    "session": { "events": [{ "type": "message", "role": "user", "content": "prompt" }] },
                    "usage": {
                        "provider": "fixture",
                        "model": "model",
                        "inputTokens": 10,
                        "outputTokens": 5,
                        "totalTokens": 15,
                        "toolCalls": 1,
                        "metadata": { "cacheReadTokens": 2, "cacheWriteTokens": 3, "estimatedCostUsd": 0.01 }
                    },
                    "timings": { "totalMs": 1234 },
                    "artifacts": { "runId": "run-1", DPI_SESSION_SNAPSHOT_ARTIFACT: SESSION },
                    "errors": []
                }
            }
        })
    }

    #[test]
    fn preserves_skipped_and_pending_outcomes_without_harness_runs() {
        for status in ["skipped", "todo", "disabled"] {
            let directory = std::env::temp_dir().join(format!("dpi-eval-report-test-{}", unique()));
            std::fs::create_dir_all(&directory).unwrap();
            let report_path = directory.join("vitest.json");
            std::fs::write(
                &report_path,
                vitest_report(serde_json::json!([assertion(
                    status,
                    "handles the case",
                    serde_json::json!({})
                )]))
                .to_string(),
            )
            .unwrap();
            let observation =
                read_task_observation_sync(&task(), &report_path, &directory).unwrap();
            assert_eq!(observation.outcome, EvalOutcome::Skipped, "{status}");
            let _ = std::fs::remove_dir_all(&directory);
        }
        let directory = std::env::temp_dir().join(format!("dpi-eval-report-test-{}", unique()));
        std::fs::create_dir_all(&directory).unwrap();
        let report_path = directory.join("vitest.json");
        std::fs::write(
            &report_path,
            vitest_report(serde_json::json!([assertion(
                "pending",
                "handles the case",
                serde_json::json!({})
            )]))
            .to_string(),
        )
        .unwrap();
        let observation = read_task_observation_sync(&task(), &report_path, &directory).unwrap();
        assert_eq!(observation.outcome, EvalOutcome::Pending);
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn preserves_metrics_from_a_failed_eval_with_a_partial_harness_run() {
        let directory = std::env::temp_dir().join(format!("dpi-eval-report-test-{}", unique()));
        std::fs::create_dir_all(&directory).unwrap();
        let report_path = directory.join("vitest.json");
        std::fs::write(
            &report_path,
            vitest_report(serde_json::json!([assertion(
                "failed",
                "handles the case",
                scored_meta()
            )]))
            .to_string(),
        )
        .unwrap();
        let observation = read_task_observation_sync(&task(), &report_path, &directory).unwrap();
        assert_eq!(observation.outcome, EvalOutcome::Errored);
        assert_eq!(observation.metrics.input_tokens, Some(10.0));
        assert_eq!(observation.metrics.output_tokens, Some(5.0));
        assert_eq!(observation.metrics.cache_read_tokens, Some(2.0));
        assert_eq!(observation.metrics.cache_write_tokens, Some(3.0));
        assert_eq!(observation.metrics.total_tokens, Some(15.0));
        assert_eq!(observation.metrics.tool_calls, Some(1.0));
        assert_eq!(observation.metrics.total_ms, Some(1234.0));
        assert_eq!(observation.metrics.estimated_cost_usd, Some(0.01));
        // session persisted
        let sessions = directory.join("without_docs").join("sessions");
        let entries: Vec<_> = std::fs::read_dir(&sessions).unwrap().collect();
        assert_eq!(entries.len(), 1);
        let session_file = entries[0].as_ref().unwrap().path().join("session.jsonl");
        assert_eq!(std::fs::read_to_string(session_file).unwrap(), SESSION);
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn records_errored_when_a_passed_eval_has_no_harness_run() {
        let directory = std::env::temp_dir().join(format!("dpi-eval-report-test-{}", unique()));
        std::fs::create_dir_all(&directory).unwrap();
        let report_path = directory.join("vitest.json");
        std::fs::write(
            &report_path,
            vitest_report(serde_json::json!([assertion(
                "passed",
                "handles the case",
                serde_json::json!({})
            )]))
            .to_string(),
        )
        .unwrap();
        let observation = read_task_observation_sync(&task(), &report_path, &directory).unwrap();
        assert_eq!(observation.outcome, EvalOutcome::Errored);
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn reads_a_scored_harness_run_and_persists_the_session_artifact() {
        let directory = std::env::temp_dir().join(format!("dpi-eval-report-test-{}", unique()));
        std::fs::create_dir_all(&directory).unwrap();
        let report_path = directory.join("vitest.json");
        std::fs::write(
            &report_path,
            vitest_report(serde_json::json!([assertion(
                "passed",
                "handles the case",
                scored_meta()
            )]))
            .to_string(),
        )
        .unwrap();
        let observation = read_task_observation_sync(&task(), &report_path, &directory).unwrap();
        assert_eq!(observation.outcome, EvalOutcome::Scored { score: 0.5 });
        assert_eq!(observation.metrics.total_tokens, Some(15.0));
        let sessions = directory.join("without_docs").join("sessions");
        assert_eq!(std::fs::read_dir(&sessions).unwrap().count(), 1);
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn selects_the_requested_case_when_a_sibling_case_is_skipped() {
        let directory = std::env::temp_dir().join(format!("dpi-eval-report-test-{}", unique()));
        std::fs::create_dir_all(&directory).unwrap();
        let report_path = directory.join("vitest.json");
        let assertions = serde_json::json!([
            assertion("skipped", "sibling case", serde_json::json!({})),
            assertion("passed", "handles the case", scored_meta()),
        ]);
        std::fs::write(&report_path, vitest_report(assertions).to_string()).unwrap();
        let observation = read_task_observation_sync(&task(), &report_path, &directory).unwrap();
        assert_eq!(observation.outcome, EvalOutcome::Scored { score: 0.5 });
        assert_eq!(observation.metrics.total_tokens, Some(15.0));
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn treats_zero_score_as_scored_and_missing_score_as_unscored() {
        let directory = std::env::temp_dir().join(format!("dpi-eval-report-test-{}", unique()));
        std::fs::create_dir_all(&directory).unwrap();
        let report_path = directory.join("vitest.json");
        // avgScore 0
        let mut meta = scored_meta();
        meta["eval"]["avgScore"] = serde_json::json!(0);
        std::fs::write(
            &report_path,
            vitest_report(serde_json::json!([assertion(
                "passed",
                "handles the case",
                meta
            )]))
            .to_string(),
        )
        .unwrap();
        let observation = read_task_observation_sync(&task(), &report_path, &directory).unwrap();
        assert_eq!(observation.outcome, EvalOutcome::Scored { score: 0.0 });
        // avgScore null
        let mut meta = scored_meta();
        meta["eval"]["avgScore"] = serde_json::json!(null);
        std::fs::write(
            &report_path,
            vitest_report(serde_json::json!([assertion(
                "passed",
                "handles the case",
                meta
            )]))
            .to_string(),
        )
        .unwrap();
        let observation = read_task_observation_sync(&task(), &report_path, &directory).unwrap();
        assert_eq!(observation.outcome, EvalOutcome::Unscored);
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn records_errored_when_reported_model_does_not_match_or_harness_has_errors() {
        let directory = std::env::temp_dir().join(format!("dpi-eval-report-test-{}", unique()));
        std::fs::create_dir_all(&directory).unwrap();
        let report_path = directory.join("vitest.json");
        let mut meta = scored_meta();
        meta["harness"]["run"]["usage"]["model"] = serde_json::json!("other");
        std::fs::write(
            &report_path,
            vitest_report(serde_json::json!([assertion(
                "passed",
                "handles the case",
                meta
            )]))
            .to_string(),
        )
        .unwrap();
        assert_eq!(
            read_task_observation_sync(&task(), &report_path, &directory)
                .unwrap()
                .outcome,
            EvalOutcome::Errored
        );
        let mut meta = scored_meta();
        meta["harness"]["run"]["errors"] = serde_json::json!([{ "message": "boom" }]);
        std::fs::write(
            &report_path,
            vitest_report(serde_json::json!([assertion(
                "passed",
                "handles the case",
                meta
            )]))
            .to_string(),
        )
        .unwrap();
        assert_eq!(
            read_task_observation_sync(&task(), &report_path, &directory)
                .unwrap()
                .outcome,
            EvalOutcome::Errored
        );
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn still_scores_when_session_artifact_is_missing() {
        let directory = std::env::temp_dir().join(format!("dpi-eval-report-test-{}", unique()));
        std::fs::create_dir_all(&directory).unwrap();
        let report_path = directory.join("vitest.json");
        let mut meta = scored_meta();
        meta["harness"]["run"]["artifacts"] = serde_json::json!({ "runId": "run-1" });
        std::fs::write(
            &report_path,
            vitest_report(serde_json::json!([assertion(
                "passed",
                "handles the case",
                meta
            )]))
            .to_string(),
        )
        .unwrap();
        let observation = read_task_observation_sync(&task(), &report_path, &directory).unwrap();
        assert_eq!(observation.outcome, EvalOutcome::Scored { score: 0.5 });
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn errored_observation_has_no_metrics() {
        let observation = errored_observation(&task());
        assert_eq!(observation.outcome, EvalOutcome::Errored);
        assert_eq!(observation.metrics, EvalMetrics::default());
        let json = serde_json::to_string(&observation).unwrap();
        assert!(json.contains("\"outcome\":\"errored\""));
        assert!(json.contains("\"evalSet\":\"Example workflow\""));
    }
}

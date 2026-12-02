// Golden values for `packages/evals/src/report.ts`: the schema v3 comparison report and its text.
//
// Every scenario is a set of expected runs (what the protocol scheduled) plus recorded observations;
// `summarizeEvalObservations` turns them into the report object and `formatEvalComparisonReport`
// into the text a run prints. Both are recorded byte for byte, including the numbers, which follow
// JS `Number` formatting (`toFixed`, `toPrecision(15)`).
//
// Run: node tools/suites/evals_report.mjs crates/dpi-evals/tests/fixtures/evals_report.json

import { pathToFileURL } from "node:url";

// `styleText` honours a stream that reports colour support; the fixture records the styled text the
// original prints to a terminal.
process.env.FORCE_COLOR = "3";

const DIGEST = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
const MODEL = "openai-codex/gpt-5.6-sol";
const CONTROL = "without_docs";
const TREATMENT = "with_docs";

function identity(evalSet, caseId, variant, runNumber = 1) {
	return { evalSet, caseId, variant, model: MODEL, runNumber };
}

function scored(evalSet, caseId, variant, score, metrics = {}, runNumber = 1) {
	return { ...identity(evalSet, caseId, variant, runNumber), ...metrics, outcome: "scored", score };
}

async function generate() {
	const { summarizeEvalObservations, formatEvalComparisonReport } = await import(
		"/home/malachi/pi/packages/evals/src/report.ts"
	);

	const scenarios = [];

	// Two cases, one repetition each, every pair scored: pass rates, lift and the paired means.
	{
		const expectedRuns = [
			identity("Add model", "adds the model", CONTROL),
			identity("Add model", "adds the model", TREATMENT),
			identity("Add model", "removes the model", CONTROL),
			identity("Add model", "removes the model", TREATMENT),
		];
		const observations = [
			scored("Add model", "adds the model", CONTROL, 1, { totalTokens: 1200, toolCalls: 4, totalMs: 2100.5, estimatedCostUsd: 0.0123 }),
			scored("Add model", "adds the model", TREATMENT, 1, { totalTokens: 900, toolCalls: 3, totalMs: 1800.25, estimatedCostUsd: 0.0091 }),
			scored("Add model", "removes the model", CONTROL, 0, { totalTokens: 1500, toolCalls: 6, totalMs: 3200, estimatedCostUsd: 0.02 }),
			scored("Add model", "removes the model", TREATMENT, 1, { totalTokens: 1100, toolCalls: 5, totalMs: 2600, estimatedCostUsd: 0.014 }),
		];
		scenarios.push({ name: "all_scored_pairs", expectedRuns, observations });
	}

	// Flags: the same pass rate is `no-lift`, a worse treatment is `negative-delta`, a pass rate of 1
	// saturates, and a case whose score varies between repetitions is `flaky`.
	{
		const expectedRuns = [];
		const observations = [];
		for (const evalSet of ["Audit", "Models", "Tools"]) {
			for (const runNumber of [1, 2]) {
				for (const variant of [CONTROL, TREATMENT]) {
					expectedRuns.push(identity(evalSet, "case", variant, runNumber));
				}
			}
		}
		const controlScores = [1, 1];
		const treatmentScores = [1, 1];
		for (const [index, runNumber] of [1, 2].entries()) {
			observations.push(scored("Audit", "case", CONTROL, controlScores[index], {}, runNumber));
			observations.push(scored("Audit", "case", TREATMENT, controlScores[index], {}, runNumber));
			observations.push(scored("Models", "case", CONTROL, 1, {}, runNumber));
			observations.push(scored("Models", "case", TREATMENT, 0, {}, runNumber));
			observations.push(scored("Tools", "case", CONTROL, 1, {}, runNumber));
			observations.push(scored("Tools", "case", TREATMENT, treatmentScores[index], {}, runNumber));
		}
		// One flaky case in a fourth set: the same case and variant pass once and fail once.
		for (const runNumber of [1, 2]) {
			for (const variant of [CONTROL, TREATMENT]) {
				expectedRuns.push(identity("Flaky", "unstable", variant, runNumber));
			}
			observations.push(scored("Flaky", "unstable", CONTROL, runNumber === 1 ? 1 : 0, {}, runNumber));
			observations.push(scored("Flaky", "unstable", TREATMENT, 1, {}, runNumber));
		}
		scenarios.push({ name: "flags", expectedRuns, observations });
	}

	// Blocked pairs: a missing observation, an errored one, a duplicate, and a design that expected
	// only one run of a variant. The headline is withheld while any pair in the set is blocked.
	{
		const expectedRuns = [
			identity("Blocked", "missing", CONTROL),
			identity("Blocked", "missing", TREATMENT),
			identity("Blocked", "errored", CONTROL),
			identity("Blocked", "errored", TREATMENT),
			identity("Blocked", "duplicate", CONTROL),
			identity("Blocked", "duplicate", TREATMENT),
			identity("Blocked", "answers", CONTROL),
			identity("Blocked", "answers", TREATMENT),
			identity("Fine", "ok", CONTROL),
			identity("Fine", "ok", TREATMENT),
		];
		const observations = [
			scored("Blocked", "missing", CONTROL, 1),
			scored("Blocked", "errored", CONTROL, 1),
			{ ...identity("Blocked", "errored", TREATMENT), outcome: "errored", totalTokens: 10 },
			scored("Blocked", "duplicate", CONTROL, 1),
			scored("Blocked", "duplicate", CONTROL, 1),
			scored("Blocked", "duplicate", TREATMENT, 1),
			scored("Blocked", "answers", CONTROL, 0),
			scored("Blocked", "answers", TREATMENT, 1),
			scored("Fine", "ok", CONTROL, 1),
			scored("Fine", "ok", TREATMENT, 0),
			// An observation nobody scheduled still forms a group, and it is blocked too.
			scored("Fine", "unscheduled", CONTROL, 1),
		];
		scenarios.push({ name: "blocked_pairs", expectedRuns, observations });
	}

	// Metrics that only one side reports are not paired, but they still count in the operational
	// totals, whose coverage shows how many runs measured each metric.
	{
		const expectedRuns = [
			identity("Metrics", "partial", CONTROL),
			identity("Metrics", "partial", TREATMENT),
			identity("Metrics", "full", CONTROL),
			identity("Metrics", "full", TREATMENT),
		];
		const observations = [
			scored("Metrics", "partial", CONTROL, 1, { totalTokens: 100, toolCalls: 2, estimatedCostUsd: 0.001 }),
			scored("Metrics", "partial", TREATMENT, 1, { totalMs: 900 }),
			scored("Metrics", "full", CONTROL, 1, { totalTokens: 300, toolCalls: 5, totalMs: 1200.5, estimatedCostUsd: 0.003 }),
			scored("Metrics", "full", TREATMENT, 1, { totalTokens: 200, toolCalls: 4, totalMs: 1000, estimatedCostUsd: 0.002 }),
		];
		scenarios.push({ name: "metrics_partial", expectedRuns, observations });
	}

	// An eval set whose only pair is blocked shows "withheld", and unscored outcomes name themselves.
	{
		const expectedRuns = [identity("Withheld", "case", CONTROL), identity("Withheld", "case", TREATMENT)];
		const observations = [
			scored("Withheld", "case", CONTROL, 1),
			{ ...identity("Withheld", "case", TREATMENT), outcome: "unscored" },
		];
		scenarios.push({ name: "withheld", expectedRuns, observations });
	}

	scenarios.push({ name: "no_observations", expectedRuns: [], observations: [] });

	const fixture = {};
	for (const { name, expectedRuns, observations } of scenarios) {
		const report = summarizeEvalObservations(DIGEST, expectedRuns, observations);
		fixture[name] = {
			expectedRuns,
			observations,
			report,
			text: formatEvalComparisonReport(report),
		};
	}
	// A report with no comparisons formats as an empty string.
	fixture.empty_text = formatEvalComparisonReport(summarizeEvalObservations(DIGEST, [], []));
	return fixture;
}

async function main() {
	const { writeFileSync } = await import("node:fs");
	const result = await generate();
	writeFileSync(process.argv[2] ?? "/dev/stdout", `${JSON.stringify(result, null, "\t")}\n`);
	console.error(`evals_report: ${JSON.stringify(result).length} bytes`);
}

if (process.argv[1] !== undefined && import.meta.url === pathToFileURL(process.argv[1]).href) await main();

export { generate };

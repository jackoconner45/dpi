// Golden values for `packages/evals/src/plan.ts`: discovered cases and the task plan.
//
// `parseDiscoveredCases` validates the Vitest names a discovery run reports and `createTaskPlan`
// expands them into one task per case, variant and repetition, alternating the variant order per
// repetition. Both are pure, so the fixture is their exact answer and their exact `TypeError`
// messages.
//
// Run: node tools/suites/evals_plan.mjs crates/dpi-evals/tests/fixtures/evals_plan.json

import { pathToFileURL } from "node:url";

async function generate() {
	const { parseDiscoveredCases, createTaskPlan, DOCUMENTATION_VARIANTS } = await import(
		"/home/malachi/pi/packages/evals/src/plan.ts"
	);

	function attempt(body) {
		try {
			return { ok: true, value: body() };
		} catch (error) {
			return { ok: false, error: { name: error.name, message: error.message } };
		}
	}

	const fixture = { variants: DOCUMENTATION_VARIANTS };

	fixture.parse = [
		{
			name: "ordinary_names",
			input: [
				{ name: "Add model > adds the model", file: "/repo/packages/evals/evals/models.docs.eval.ts" },
				{ name: "Add model > removes the model", file: "/repo/packages/evals/evals/models.docs.eval.ts" },
				{ name: "Docs audit > lists stale docs", file: "/repo/packages/evals/evals/audit.docs.eval.ts" },
			],
		},
		{ name: "empty", input: [] },
		{ name: "not_an_array", input: { name: "x" } },
		{ name: "missing_name", input: [{ file: "x.docs.eval.ts" }] },
		{ name: "missing_file", input: [{ name: "A > b" }] },
		{ name: "no_separator", input: [{ name: "adds the model", file: "x.docs.eval.ts" }] },
		{ name: "blank_eval_set", input: [{ name: " > case", file: "x.docs.eval.ts" }] },
		{ name: "blank_case", input: [{ name: "Set >  ", file: "x.docs.eval.ts" }] },
		{ name: "two_separators", input: [{ name: "A > b > c", file: "x.docs.eval.ts" }] },
		{
			name: "duplicate_identity",
			input: [
				{ name: "A > b", file: "x.docs.eval.ts" },
				{ name: "A > b", file: "y.docs.eval.ts" },
			],
		},
		// The identity is `(evalSet, caseId)`, so the same pair in different files is still a duplicate.
		{
			name: "same_case_different_set",
			input: [
				{ name: "A > b", file: "x.docs.eval.ts" },
				{ name: "A > c", file: "x.docs.eval.ts" },
			],
		},
	].map(({ name, input }) => {
		const parsed = attempt(() => parseDiscoveredCases(input));
		const out = { name, input, parse: parsed };
		if (parsed.ok) {
			out.plans = [1, 2, 3].map((runs) => ({
				runsPerVariant: runs,
				plan: attempt(() => createTaskPlan(parsed.value, "openai-codex/gpt-5.6-sol", runs)),
			}));
		}
		return out;
	});

	fixture.plan_errors = [
		{ name: "no_provider", cases: [{ name: "A > b", file: "x" }], model: "model", runs: 1 },
		{ name: "leading_slash", cases: [{ name: "A > b", file: "x" }], model: "/model", runs: 1 },
		{ name: "trailing_slash", cases: [{ name: "A > b", file: "x" }], model: "provider/", runs: 1 },
		{ name: "zero_runs", cases: [{ name: "A > b", file: "x" }], model: "provider/model", runs: 0 },
		{ name: "fractional_runs", cases: [{ name: "A > b", file: "x" }], model: "provider/model", runs: 1.5 },
		{ name: "no_cases", cases: [], model: "provider/model", runs: 2 },
	].map(({ name, cases, model, runs }) => {
		const parsed = parseDiscoveredCases(cases);
		return { name, cases, model, runs, plan: attempt(() => createTaskPlan(parsed, model, runs)) };
	});

	return fixture;
}

async function main() {
	const { writeFileSync } = await import("node:fs");
	const result = await generate();
	writeFileSync(process.argv[2] ?? "/dev/stdout", `${JSON.stringify(result, null, "\t")}\n`);
	console.error(`evals_plan: ${JSON.stringify(result).length} bytes`);
}

if (process.argv[1] !== undefined && import.meta.url === pathToFileURL(process.argv[1]).href) await main();

export { generate };

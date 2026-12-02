// Golden values for the coding agent's transcript entries and `convertToLlm` (core/messages.ts).
//
// The contract recorded here is the whole point of the module: a bash execution, an injected custom
// message, a branch summary and a compaction summary all live in the transcript, and only
// `convertToLlm` decides what a model is shown. So the suite records, per case:
//
//   1. The entry object the original builds, as `JSON.stringify` writes it, including `undefined`
//      members, which JSON cannot hold and the original still distinguishes from `null`.
//   2. The converted `Message[]`, which is what a request would carry.
//   3. The cases the conversion drops: a bash execution marked `excludeFromContext` (the `!!`
//      prefix), and an entry whose role the switch does not know.
//
// Timestamps are pinned, because the original's helpers take a string and call `new Date(...)`.
//
// Usage: node tools/gen-golden.mjs coding_agent_messages \
//   crates/dpi-coding-agent/tests/fixtures/coding_agent_messages.json

/** Marks `undefined`, which JSON cannot hold and the entry shape distinguishes from `null`. */
const UNDEFINED = "<undefined>";

/** Replaces every `undefined` with its marker, recursively, so the fixture keeps the distinction. */
function markUndefined(value) {
	if (value === undefined) return UNDEFINED;
	if (Array.isArray(value)) return value.map(markUndefined);
	if (value && typeof value === "object") {
		const out = {};
		for (const key of Object.keys(value)) out[key] = markUndefined(value[key]);
		return out;
	}
	return value;
}

const {
	bashExecutionToText,
	bashTruncationNote,
	convertToLlm,
	createBranchSummaryMessage,
	createCompactionSummaryMessage,
	createCustomMessage,
	COMPACTION_SUMMARY_PREFIX,
	COMPACTION_SUMMARY_SUFFIX,
	BRANCH_SUMMARY_PREFIX,
	BRANCH_SUMMARY_SUFFIX,
} = await import("/home/malachi/pi/packages/coding-agent/src/core/messages.ts");

/** A fixed instant, so `new Date(timestamp).getTime()` is reproducible. */
const AT = "2026-01-02T03:04:05.678Z";
const AT_MS = new Date(AT).getTime();

/** One bash execution, as the `!` command builds it. */
function bashExecution(overrides = {}) {
	return {
		role: "bashExecution",
		command: "echo hello",
		output: "hello\n",
		exitCode: 0,
		cancelled: false,
		truncated: false,
		timestamp: AT_MS,
		...overrides,
	};
}

/** The bash executions worth recording: each member the text depends on, one case each. */
const BASH_CASES = [
	{ name: "output", message: bashExecution() },
	{ name: "no_output", message: bashExecution({ command: "true", output: "" }) },
	{ name: "cancelled", message: bashExecution({ cancelled: true, exitCode: undefined }) },
	{ name: "nonzero_exit", message: bashExecution({ command: "false", output: "", exitCode: 1 }) },
	{ name: "no_exit_code_is_not_an_error", message: bashExecution({ exitCode: undefined }) },
	{
		name: "truncated_with_path",
		message: bashExecution({ truncated: true, fullOutputPath: "/tmp/out.txt" }),
	},
	{
		name: "truncated_with_error",
		message: bashExecution({ truncated: true, fullOutputError: "disk full" }),
	},
	{ name: "truncated_bare", message: bashExecution({ truncated: true }) },
	{ name: "cancelled_wins_over_exit", message: bashExecution({ cancelled: true, exitCode: 7 }) },
	// An explicit `null` is a value the original's type does not allow (`number | undefined`), so it
	// is recorded separately: it must not crash the renderer, and the entry keeps it as written.
	{ name: "explicit_null_exit", message: bashExecution({ exitCode: null }) },
];

/** The custom messages worth recording. */
const CUSTOM_CASES = [
	{
		name: "text",
		args: ["my-ext", "plain text", true, undefined, AT],
	},
	{
		name: "blocks",
		args: [
			"my-ext",
			[
				{ type: "text", text: "look" },
				{ type: "image", data: "aGVsbG8=", mimeType: "image/png" },
			],
			true,
			{ nested: [1, 2] },
			AT,
		],
	},
	{ name: "hidden", args: ["my-ext", "quiet", false, undefined, AT] },
];

/** A transcript holding one of every kind, in the order a session produces them. */
function fullTranscript() {
	return [
		{ role: "system", content: [{ type: "text", text: "system prompt" }], timestamp: AT_MS },
		{ role: "user", content: [{ type: "text", text: "hi" }], timestamp: AT_MS },
		createBranchSummaryMessage("branch was about X", "entry-7", AT),
		createCompactionSummaryMessage("history was about Y", 1234, AT),
		createCustomMessage("ext", "injected", false, undefined, AT),
		bashExecution(),
	];
}

export async function generate() {
	const bash = [];
	for (const { name, message } of BASH_CASES) {
		bash.push({
			name,
			message: markUndefined(message),
			// The two text renderings, which are what the model reads.
			text: bashExecutionToText(message),
			truncationNote: bashTruncationNote(message),
		});
	}

	const custom = CUSTOM_CASES.map(({ name, args }) => {
		const message = createCustomMessage(...args);
		return { name, args: markUndefined(args), message: markUndefined(message) };
	});

	const branch = createBranchSummaryMessage("a branch summary", "entry-3", AT);
	const compaction = createCompactionSummaryMessage("a compaction summary", 4242, AT);

	// The conversion, including the entries it must drop. `convertToLlm` is given the whole
	// transcript, so a dropped entry shows up as a shorter output rather than a missing case.
	const transcript = fullTranscript();
	const excluded = bashExecution({ excludeFromContext: true });
	const unknownRole = { role: "somethingElse", payload: 1, timestamp: AT_MS };
	const withDrops = [...transcript, excluded, unknownRole];

	return {
		at: AT,
		atMs: AT_MS,
		prefixes: {
			compaction: [COMPACTION_SUMMARY_PREFIX, COMPACTION_SUMMARY_SUFFIX],
			branch: [BRANCH_SUMMARY_PREFIX, BRANCH_SUMMARY_SUFFIX],
		},
		bash,
		custom,
		branch: markUndefined(branch),
		compaction: markUndefined(compaction),
		convert: {
			transcript: markUndefined(transcript),
			converted: markUndefined(convertToLlm(transcript)),
			withDrops: markUndefined(withDrops),
			convertedWithDrops: markUndefined(convertToLlm(withDrops)),
			excludedEntry: markUndefined(excluded),
			unknownRoleEntry: markUndefined(unknownRole),
		},
	};
}

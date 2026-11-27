// Golden values for the incremental JSON layer of `@earendil-works/pi-ai`:
// `utils/streaming-json.ts` and `utils/json-parse.ts`.
//
// Every expectation comes from calling the real modules with Node 26, which runs the TypeScript
// sources directly. Nothing is written from a reading of the code.
//
// Two things make this suite different from the others:
//
//   * The parser is *incremental*, so a case is a list of pieces, not one document. Splitting the
//     same document differently must give the same snapshot, and a piece boundary inside a string,
//     an escape or a number is where a port goes wrong. The cases therefore split at every awkward
//     point rather than at token boundaries.
//   * `snapshot()` is called between pieces too, and the snapshots are recorded as the pieces
//     arrive, because the cost model means a snapshot may return the *previous* value. Recording
//     only the final snapshot would hide a whole class of difference.
//
// Each case carries one `expected`: the final snapshot's JSON text, or `null` when no value exists.

import {
	StreamingJsonParser,
	ToolCallArgumentsStream,
} from "../../../pi/packages/ai/src/utils/streaming-json.ts";
import {
	parseToolCallArguments,
	parseJsonWithRepair,
	repairJson,
} from "../../../pi/packages/ai/src/utils/json-parse.ts";

/** JSON text of a value, or null. */
const text = (value) => (value === undefined ? null : JSON.stringify(value));

/** A run of pieces through one parser: the final snapshot, and the snapshot seen after each piece. */
function run(pieces) {
	const parser = new StreamingJsonParser();
	const steps = [];
	for (const piece of pieces) {
		parser.append(piece);
		steps.push(text(parser.snapshot()));
	}
	return { final: text(parser.snapshot()), steps };
}

/** Snapshots through a stream of pieces. */
function snapshotCases() {
	const cases = [];
	const add = (name, pieces) => {
		cases.push({ name, pieces, ...run(pieces) });
	};

	// Whole documents of every shape.
	add("object", ['{"a": 1, "b": [true, null]}']);
	add("nested", ['{"a": {"b": {"c": [1, 2, {"d": "e"}]}}}']);
	add("array-root", ["[1, 2, 3]"]);
	add("scalar-root", ["42"]);
	add("string-root", ['"hello"']);
	add("empty-object", ["{}"]);
	add("empty-array", ["[]"]);

	// The same document split at every point that matters.
	add("split-key", ['{"ke', 'y": "value"}']);
	add("split-value", ['{"key": "val', 'ue"}']);
	add("split-escape", ['{"key": "a\\', 'nb"}']);
	add("split-unicode-escape", ['{"key": "a\\u00', 'e9"}']);
	add("split-number", ['{"key": 1', '2}']);
	add("split-exponent", ['{"key": 1e', '5}']);
	add("split-literal", ['{"key": tru', 'e}']);
	add("split-container", ['{"a": [1, ', '2], "b": {', '}}']);
	add("one-char-at-a-time", [...'{"a":"bc","d":[1,2]}']);

	// Incomplete text: what each kind shows.
	add("unterminated-string", ['{"a": "hel']);
	add("unterminated-escape", ['{"a": "hel\\']);
	add("unterminated-unicode-escape", ['{"a": "hel\\u00']);
	add("unterminated-number", ['{"a": 12']);
	add("unterminated-exponent", ['{"a": 1e']);
	add("unterminated-literal", ['{"a": tru']);
	add("unterminated-object", ['{"a": 1, "b": ']);
	add("unterminated-array", ['{"a": [1, 2']);
	add("key-without-value", ['{"a": 1, "b"']);
	add("key-without-colon", ['{"a": ']);

	// Malformed text the parser reads leniently.
	add("missing-comma", ['{"a": 1 "b": 2}']);
	add("missing-colon", ['{"a" 1}']);
	add("invalid-escape", ['{"a": "x\\dy"}']);
	add("raw-newline-in-string", ['{"a": "x\ny"}']);
	add("stray-closer", ['{"a": 1}]}']);
	add("unknown-word", ['{"a": tx, "b": 1}']);
	add("text-after-root", ['{"a": 1} {"b": 2}']);
	add("comma-then-close", ['{"a": 1,}']);
	add("nested-stray", ['{"a": [1,,2]}']);

	// The credit model: a large open container must still converge, and a fresh parser shows nothing.
	add("no-pieces", []);
	add("whitespace-only", ["   \n\t "]);
	add("large-open-array", ["[", ...Array.from({ length: 200 }, (_, i) => `${i},`), "1]"]);
	add("deep-nesting", ["[".repeat(40) + "]".repeat(40)]);
	add("number-past-the-pending-limit", [`{"a": ${"1".repeat(70)}}`]);
	add("number-at-the-pending-limit", [`{"a": ${"1".repeat(64)}}`]);
	return cases;
}

/** The changes each piece reports. */
function changeCases() {
	const cases = [];
	const add = (name, pieces) => {
		const parser = new StreamingJsonParser();
		const steps = pieces.map((piece) => parser.append(piece));
		cases.push({ name, pieces, steps });
	};
	add("whole-object", ['{"a": 1, "b": "x"}']);
	add("string-in-two-pieces", ['{"a": "x', 'y"}']);
	add("array-elements", ["[1, 2, 3]"]);
	add("nested", ['{"a": {"b": 1}}']);
	add("deep-past-the-report-limit", ["[".repeat(40) + "1" + "]".repeat(40)]);
	add("empty-containers", ['{"a": {}, "b": []}']);
	add("unterminated-number", ['{"a": 12']);
	return cases;
}

/** A tool call's argument stream. */
function streamCases() {
	const cases = [];
	const add = (name, steps) => {
		const stream = new ToolCallArgumentsStream();
		const results = [];
		for (const step of steps) {
			if (step.replace !== undefined) {
				const outcome = stream.replace(step.replace);
				results.push({ delta: outcome.delta ?? null, arguments: outcome.arguments });
			} else {
				results.push({ delta: null, arguments: stream.append(step.append) });
			}
		}
		cases.push({ name, steps, results, text: stream.text, finish: stream.finish() });
	};
	add("one-piece", [{ append: '{"path": "/tmp/a"}' }]);
	add("two-pieces", [{ append: '{"path": "/tmp/' }, { append: 'a"}' }]);
	add("continuing-replace", [
		{ append: '{"path": "/tmp/' },
		{ replace: '{"path": "/tmp/a.txt", "mode": "read"}' },
	]);
	add("restarting-replace", [{ append: '{"a": 1}' }, { replace: '{"b": 2}' }]);
	add("replace-with-the-same-text", [{ append: '{"a": 1}' }, { replace: '{"a": 1}' }]);
	add("non-object-partial", [{ append: "[1, 2]" }]);
	add("unterminated-object", [{ append: '{"path": "/tm' }]);
	return cases;
}

/** `repairJson`, `parseJsonWithRepair` and `parseToolCallArguments`. */
function jsonParseCases() {
	const inputs = [
		'{"a": "b"}',
		'{"a": "x\\dy"}',
		'{"a": "x\ny"}',
		'{"a": "x\\u00e9y"}',
		'{"a": "x\\u00"}',
		'{"a": "x\\',
		"01",
		"[1, 2]",
		"not json",
		"",
		"  ",
		'{"a": 1} trailing',
		'{"a": "x\u0001y"}',
		'{"a": "x\ty"}',
	];
	const repaired = inputs.map((input) => ({ input, repaired: repairJson(input) }));
	const parsed = inputs.map((input) => {
		try {
			return { input, ok: true, value: parseJsonWithRepair(input) };
		} catch (error) {
			return { input, ok: false, message: String(error instanceof Error ? error.message : error) };
		}
	});
	const arguments_ = [
		undefined,
		"",
		"  ",
		'{"a": 1}',
		"[1, 2]",
		"not json",
		'{"a": "x\\dy"}',
		"null",
		"42",
	].map((input) => ({ input: input ?? null, parsed: parseToolCallArguments(input) }));
	return { repaired, parsed, arguments: arguments_ };
}

export async function generate() {
	return {
		snapshots: snapshotCases(),
		changes: changeCases(),
		streams: streamCases(),
		jsonParse: jsonParseCases(),
	};
}

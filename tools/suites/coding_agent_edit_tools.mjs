// Golden values for the edit tool's diff engine.
//
// `core/tools/edit-diff.ts` is the whole of the edit tool's decision making on strings: normalizing
// line endings, fuzzy matching, applying replacements, and the two diffs it returns (a display diff
// with line numbers, and a unified patch). The original hands all of that to `diff` 8.0.4 (jsdiff),
// whose line diff is a Myers walk with its own tie-breaking and its own patch formatting, so
// "looks equivalent" is not good enough: the display diff and the patch are compared byte for byte.
//
// Groups:
//
//   1. `normalizeToLF`, `normalizeForFuzzyMatch` - the two normalizers, over the characters the
//      fuzzy matcher exists for.
//   2. `fuzzyFindText` - exact, fuzzy and missing matches.
//   3. `applyEditsToNormalizedContent` - a result with replacements, and every error message the
//      function can throw.
//   4. `applyReplacementsToOriginal` - splicing a replacement into text that keeps its line endings,
//      including the CR-before-a-seam rule.
//   5. `generateDiffString` and `generateUnifiedPatch` - the whole-content diff, over hand-written
//      pairs and over a deterministic pseudo-random corpus that stresses alignment.
//   6. `generateEditDiff` - the windowed diff the edit tool actually returns, on files large enough
//      that more than one window exists and on adjacent replacements that merge into one.
//   7. `computeEditsDiff` - the preview path, against real files.

import { mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

const SRC = "/home/malachi/pi/packages/coding-agent/src";

/** The recorded form of an expectation: JSON text, as the Rust side compares JSON text. */
function record(value) {
	return JSON.stringify(value);
}

function caseOf(name, input, expected) {
	return { name, input, expected: record(expected) };
}

/** The outcome of a call that may throw: the value, or the error's message. */
function attempt(run) {
	try {
		return { ok: true, value: run() };
	} catch (error) {
		return { ok: false, error: error instanceof Error ? error.message : String(error) };
	}
}

/** A deterministic generator, so the corpus is the same on every machine. */
function lcg(seed) {
	let state = seed >>> 0;
	return () => {
		state = (state * 1664525 + 1013904223) >>> 0;
		return state / 0x100000000;
	};
}

/**
 * Content built from a small alphabet of lines, which is what makes alignment interesting: repeated
 * lines force the diff to choose between equally short edits, and the choice is what has to match.
 */
function randomContent(random, lines) {
	const alphabet = ["a", "b", "c", "", "}", "// x", "  return 1;", "const x = 2;"];
	const out = [];
	for (let index = 0; index < lines; index++) {
		out.push(alphabet[Math.floor(random() * alphabet.length)]);
	}
	return out.join("\n") + (random() < 0.5 ? "\n" : "");
}

/** Mutate content by deleting, inserting and duplicating lines. */
function mutate(random, content) {
	const lines = content.split("\n");
	if (lines.length > 1 && lines[lines.length - 1] === "") lines.pop();
	const out = [];
	for (const line of lines) {
		const roll = random();
		if (roll < 0.12) continue;
		if (roll < 0.24) {
			out.push(line);
			out.push(line);
			continue;
		}
		out.push(line);
		if (roll > 0.9) out.push(`inserted ${Math.floor(random() * 5)}`);
	}
	return out.join("\n") + (random() < 0.5 ? "\n" : "");
}

export async function generate() {
	const editDiff = await import(`${SRC}/core/tools/edit-diff.ts`);

	const normalizeToLF = [];
	for (const input of [
		"a\nb\n",
		"a\r\nb\r\n",
		"a\rb\rc",
		"mixed\r\nlf\ncr\rend\r\n",
		"\r\n\r\n",
		"",
		"no newline",
		"trailing\r\n",
	]) {
		normalizeToLF.push(caseOf(input, { input }, editDiff.normalizeToLF(input)));
	}

	const normalizeForFuzzyMatch = [];
	for (const input of [
		"plain",
		"trailing   \nspaces\t\t\nend  ",
		"\u2018single\u2019 \u201Cdouble\u201D \u201A \u201E",
		"dash \u2010 \u2011 \u2012 \u2013 \u2014 \u2015 \u2212",
		"spaces\u00A0 \u2002 \u2003 \u200A \u202F \u205F \u3000 end",
		"fullwidth \uFF21\uFF22\uFF23 ligature \uFB01 circled \u24B6",
		"combining e\u0301 vs \u00E9",
		"CRLF\r\nline\r\n",
	]) {
		normalizeForFuzzyMatch.push(caseOf(input, { input }, editDiff.normalizeForFuzzyMatch(input)));
	}

	const fuzzyFindText = [];
	for (const [content, oldText] of [
		["a\nb\n", "b"],
		["a\nb\n", "missing"],
		["const x = 1;  \nnext\n", "const x = 1;\nnext"],
		["say \u201Chi\u201D\n", 'say "hi"'],
		["\uFF41\uFF42\n", "ab"],
		["", ""],
	]) {
		fuzzyFindText.push(
			caseOf(`${JSON.stringify(content)} / ${JSON.stringify(oldText)}`, { content, oldText }, editDiff.fuzzyFindText(content, oldText)),
		);
	}

	const applyEdits = [];
	const applyEditCases = [
		{ name: "one", content: "one\ntwo\nthree\n", edits: [{ oldText: "two", newText: "TWO" }] },
		{ name: "two-disjoint", content: "a\nb\nc\nd\n", edits: [{ oldText: "a", newText: "A" }, { oldText: "d", newText: "D" }] },
		{ name: "crlf-old-and-new", content: "a\r\nb\r\n", edits: [{ oldText: "a\r\nb", newText: "a\r\nB" }] },
		{ name: "fuzzy-trailing-space", content: "const x = 1;   \nnext\n", edits: [{ oldText: "const x = 1;\nnext", newText: "const y = 1;\nnext" }] },
		{ name: "fuzzy-quotes", content: "say \u201Chi\u201D\n", edits: [{ oldText: 'say "hi"', newText: "say hello" }] },
		{ name: "not-found", content: "a\n", edits: [{ oldText: "zzz", newText: "y" }] },
		{ name: "not-found-many", content: "a\n", edits: [{ oldText: "a", newText: "b" }, { oldText: "zzz", newText: "y" }] },
		{ name: "duplicate", content: "x\nx\n", edits: [{ oldText: "x", newText: "y" }] },
		{ name: "duplicate-many", content: "x\nx\n", edits: [{ oldText: "x", newText: "y" }, { oldText: "q", newText: "r" }] },
		{ name: "empty-old", content: "x\n", edits: [{ oldText: "", newText: "y" }] },
		{ name: "empty-old-many", content: "x\n", edits: [{ oldText: "x", newText: "y" }, { oldText: "", newText: "z" }] },
		{ name: "no-change", content: "x\n", edits: [{ oldText: "x", newText: "x" }] },
		{ name: "no-change-many", content: "x\n", edits: [{ oldText: "x", newText: "x" }, { oldText: "y", newText: "z" }] },
		{ name: "overlap", content: "abcdef\n", edits: [{ oldText: "abc", newText: "x" }, { oldText: "cde", newText: "y" }] },
		{ name: "nested", content: "abcdef\n", edits: [{ oldText: "abcd", newText: "x" }, { oldText: "bc", newText: "y" }] },
	];
	for (const { name, content, edits } of applyEditCases) {
		applyEdits.push(caseOf(name, { content, edits }, attempt(() => editDiff.applyEditsToNormalizedContent(content, edits, "file.txt"))));
	}

	const applyReplacementsToOriginal = [];
	const spliceCases = [
		{ name: "crlf-keep", original: "a\r\nb\r\nc\r\n", replacements: [{ matchIndex: 3, matchLength: 1, newText: "B\nB2" }] },
		{ name: "crlf-seam", original: "a\r\nb\r\nc\r\n", replacements: [{ matchIndex: 0, matchLength: 1, newText: "X\nY" }] },
		{ name: "lone-cr-before-lf", original: "a\rb", replacements: [{ matchIndex: 2, matchLength: 1, newText: "\nc" }] },
		{ name: "mac-line-endings", original: "a\rb\rc", replacements: [{ matchIndex: 2, matchLength: 1, newText: "B\nC" }] },
	];
	for (const { name, original, replacements } of spliceCases) {
		applyReplacementsToOriginal.push(
			caseOf(name, { original, replacements }, editDiff.applyReplacementsToOriginal(original, replacements)),
		);
	}

	// The whole-content display diff and patch: hand-written shapes first.
	const diffString = [];
	const unifiedPatch = [];
	const pairs = [
		["one\ntwo\nthree\n", "one\nTWO\nthree\n"],
		["a\nb\nc\nd\ne\nf\ng\nh\ni\nj\nk\n", "a\nb\nc\nd\ne\nF\ng\nh\ni\nj\nk\n"],
		["a\nb\nc\nd\ne\nf\ng\nh\ni\nj\nk\nl\nm\n", "a\nB\nc\nd\ne\nf\ng\nh\ni\nj\nK\nl\nm\n"],
		["x\n", "x"],
		["no trailing\n", "no trailing"],
		["", "new\n"],
		["", ""],
		["a\n\n\n\n\n\n\n\n\n\nb\n", "a\n\n\n\n\nX\n\n\n\n\n\nb\n"],
		["dupe\ndupe\ndupe\n", "dupe\ndupe\n"],
	];
	let pairIndex = 0;
	for (const [oldContent, newContent] of pairs) {
		const name = `pair-${pairIndex++}`;
		const shown = editDiff.generateDiffString(oldContent, newContent);
		diffString.push(caseOf(name, { oldContent, newContent }, { diff: shown.diff, firstChangedLine: shown.firstChangedLine ?? null }));
		unifiedPatch.push(caseOf(name, { oldContent, newContent }, editDiff.generateUnifiedPatch("file.txt", oldContent, newContent)));
	}

	// Then a deterministic corpus: repeated short lines make the alignment ambiguous, which is where
	// a hand-written Myers implementation drifts from jsdiff.
	const random = lcg(0x5eed);
	for (let index = 0; index < 40; index++) {
		const oldContent = randomContent(random, 1 + Math.floor(random() * 24));
		const newContent = mutate(random, oldContent);
		const name = `random-${index}`;
		const shown = editDiff.generateDiffString(oldContent, newContent);
		diffString.push(caseOf(name, { oldContent, newContent }, { diff: shown.diff, firstChangedLine: shown.firstChangedLine ?? null }));
		unifiedPatch.push(caseOf(name, { oldContent, newContent }, editDiff.generateUnifiedPatch("file.txt", oldContent, newContent)));
	}

	// The windowed diff the tool returns, including a file long enough that the windows do not touch.
	const editDiffCases = [];
	const windowed = [
		{ name: "small", path: "a.txt", content: "one\ntwo\nthree\n", oldText: "two", newText: "TWO" },
		{ name: "near-start", path: "a.txt", content: "one\ntwo\nthree\n", oldText: "one", newText: "ONE" },
		{ name: "near-end", path: "a.txt", content: "one\ntwo\nthree\n", oldText: "three", newText: "THREE" },
		{ name: "two-edits-one-window", path: "a.txt", content: "a\nb\nc\nd\ne\n", oldText: "b", newText: "B" },
		{ name: "long-file-middle", path: "long.txt", content: Array.from({ length: 200 }, (_, index) => `line ${index}`).join("\n") + "\n", oldText: "line 100", newText: "LINE 100" },
		{
			name: "long-file-two-windows",
			path: "long.txt",
			content: Array.from({ length: 300 }, (_, index) => `line ${index}`).join("\n") + "\n",
			oldText: "line 10",
			newText: "LINE 10",
			second: { oldText: "line 250", newText: "LINE 250" },
		},
		{ name: "insert-lines", path: "a.txt", content: "a\nb\n", oldText: "b", newText: "b1\nb2\nb3" },
		{ name: "delete-lines", path: "a.txt", content: "a\nb\nc\nd\n", oldText: "b\nc", newText: "" },
	];
	for (const entry of windowed) {
		const edits = [entry, ...(entry.second ? [entry.second] : [])].map(({ oldText, newText }) => ({ oldText, newText }));
		const applied = attempt(() => editDiff.applyEditsToNormalizedContent(entry.content, edits, entry.path));
		const expected =
			applied.ok === true
				? (() => {
						const shown = editDiff.generateEditDiff(entry.path, applied.value.baseContent, applied.value.newContent, applied.value.replacements);
						return { ok: true, value: { diff: shown.diff, patch: shown.patch, firstChangedLine: shown.firstChangedLine ?? null } };
					})()
				: applied;
		editDiffCases.push(caseOf(entry.name, { content: entry.content, edits, path: entry.path }, expected));
	}

	// The preview path against real files.
	const root = mkdtempSync(join(tmpdir(), "pi-edit-diff-"));
	const computeCases = [];
	try {
		const file = join(root, "preview.txt");
		writeFileSync(file, "one\ntwo\nthree\n");
		for (const [name, edits] of [
			["preview-ok", [{ oldText: "two", newText: "TWO" }]],
			["preview-missing-file", [{ oldText: "two", newText: "TWO" }]],
			["preview-bad-edit", [{ oldText: "zzz", newText: "y" }]],
		]) {
			const target = name === "preview-missing-file" ? join(root, "absent.txt") : file;
			const relative = target.slice(root.length + 1);
			const result = await editDiff.computeEditsDiff(relative, edits, root);
			computeCases.push(caseOf(name, { edits }, { ...result, firstChangedLine: result.firstChangedLine ?? null }));
		}
	} finally {
		rmSync(root, { recursive: true, force: true });
	}

	return {
		normalizeToLF,
		normalizeForFuzzyMatch,
		fuzzyFindText,
		applyEditsToNormalizedContent: applyEdits,
		applyReplacementsToOriginal,
		generateDiffString: diffString,
		generateUnifiedPatch: unifiedPatch,
		generateEditDiff: editDiffCases,
		computeEditsDiff: computeCases,
	};
}

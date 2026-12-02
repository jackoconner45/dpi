// Generates pi-tui's Unicode tables from the JS engine that the original library runs on.
//
// Every regex and width function in packages/tui/src/utils.ts is evaluated here over the full
// code point range, so the Rust tables encode exactly what V8's ICU does. Deriving them from a
// Rust crate instead would follow that crate's Unicode version and silently drift.
//
// Usage: node tools/gen-unicode-tables.mjs > crates/dpi-tui/src/unicode/tables.rs

import { readFileSync } from "node:fs";
import { eastAsianWidth } from "/home/malachi/pi/node_modules/get-east-asian-width/index.js";

const MAX_CP = 0x10ffff;

// Verbatim from packages/tui/src/utils.ts. Keep in sync with that file.
const zeroWidthRegex = /^(?:\p{Default_Ignorable_Code_Point}|\p{Control}|\p{Mark}|\p{Surrogate})+$/v;
const leadingNonPrintingRegex = /^[\p{Default_Ignorable_Code_Point}\p{Control}\p{Format}\p{Mark}\p{Surrogate}]+/v;
const nonPrintingCharRegex = /^(?:\p{Default_Ignorable_Code_Point}|\p{Control}|\p{Format}|\p{Mark}|\p{Surrogate})$/v;
const markCharRegex = /^\p{Mark}$/v;
const terminalSpacingMarkRegex =
	/^(?:[\p{Spacing_Mark}--[\u1734\u302E\u302F]]|[\u065F\u0F7F\u102B\u102C\u1031\u1033-\u1035\u1038\u103A-\u103E])+$/v;
const rgiEmojiRegex = /^\p{RGI_Emoji}$/v;
// The CJK script classes, which `wrapTextWithAnsi` breaks tokens on.
const cjkBreakRegex =
	/[\p{Script_Extensions=Han}\p{Script_Extensions=Hiragana}\p{Script_Extensions=Katakana}\p{Script_Extensions=Hangul}\p{Script_Extensions=Bopomofo}]/u;

/** Merged, sorted, inclusive code point ranges for a per-code-point predicate. */
function ranges(predicate) {
	const out = [];
	let start = -1;
	for (let cp = 0; cp <= MAX_CP; cp++) {
		const hit = predicate(cp);
		if (hit && start < 0) start = cp;
		else if (!hit && start >= 0) {
			out.push([start, cp - 1]);
			start = -1;
		}
	}
	if (start >= 0) out.push([start, MAX_CP]);
	return out;
}

/** Evaluate a regex that is not anchored to the whole BMP, keeping lone surrogates out of the table. */
function testCodePoint(regex, cp) {
	// Surrogates cannot appear in a Rust string, so they are unreachable there and skipped.
	if (cp >= 0xd800 && cp <= 0xdfff) return false;
	return regex.test(String.fromCodePoint(cp));
}

function emitRanges(name, docs, table) {
	const lines = [];
	lines.push(`/// ${docs}`);
	lines.push(`pub(crate) static ${name}: &[(u32, u32)] = &[`);
	for (const [lo, hi] of table) lines.push(`\t(0x${lo.toString(16)}, 0x${hi.toString(16)}),`);
	lines.push("];");
	return lines.join("\n");
}

/** The vendored Unicode 16 emoji data, so a regeneration never needs the network. */
const EMOJI_DATA = new URL("./data/emoji-16/", import.meta.url);

/** Reads one data file, naming the path when it is missing. */
function emojiData(file) {
	const path = new URL(file, EMOJI_DATA);
	try {
		return readFileSync(path, "utf8");
	} catch (error) {
		throw new Error(`cannot read ${path.pathname}: ${error.message} (see tools/data/emoji-16/)`);
	}
}

function* emojiCandidates() {
	// emoji-test.txt lists every fully-qualified RGI emoji (status field "fully-qualified").
	const test = emojiData("emoji-test-16.txt");
	for (const line of test.split("\n")) {
		const match = /^([0-9A-F ]+)\s*;\s*([a-z-]+)\s*#/.exec(line);
		if (!match) continue;
		if (match[2] !== "fully-qualified") continue;
		yield String.fromCodePoint(...match[1].trim().split(/\s+/).map((hex) => Number.parseInt(hex, 16)));
	}

	// Sequence files add the RGI sequences that emoji-test.txt also covers; the RGI filter below
	// keeps only what this engine treats as RGI_Emoji, so duplicates and version drift are handled.
	for (const file of ["emoji-sequences-16.txt", "emoji-zwj-sequences-16.txt"]) {
		const text = emojiData(file);
		for (const line of text.split("\n")) {
			const match = /^([0-9A-F ]+)\s*;\s*(RGI_[A-Za-z_]+)\s*;/.exec(line);
			if (!match) continue;
			yield String.fromCodePoint(...match[1].trim().split(/\s+/).map((hex) => Number.parseInt(hex, 16)));
		}
	}
}

const tables = {
	ZERO_WIDTH: ranges((cp) => testCodePoint(zeroWidthRegex, cp)),
	LEADING_NON_PRINTING: ranges((cp) => testCodePoint(leadingNonPrintingRegex, cp)),
	NON_PRINTING_CHAR: ranges((cp) => testCodePoint(nonPrintingCharRegex, cp)),
	MARK_CHAR: ranges((cp) => testCodePoint(markCharRegex, cp)),
	TERMINAL_SPACING_MARK: ranges((cp) => testCodePoint(terminalSpacingMarkRegex, cp)),
	EAST_ASIAN_WIDE: ranges((cp) => cp < 0xd800 || cp > 0xdfff ? eastAsianWidth(cp) === 2 : false),
	CJK_SCRIPT: ranges((cp) => testCodePoint(cjkBreakRegex, cp)),
};

const emojiSet = new Set();
for (const candidate of emojiCandidates()) {
	if (rgiEmojiRegex.test(candidate)) emojiSet.add(candidate);
}
const emoji = [...emojiSet].sort();

// Single-code-point emoji are separated out: they are the only ones reachable when a grapheme
// cluster is one character, and a 32-bit range check answers those without a table lookup.
const singleEmoji = emoji.filter((value) => [...value].length === 1);
const multiEmoji = emoji.filter((value) => [...value].length !== 1);

const out = [];
out.push("// @generated by tools/gen-unicode-tables.mjs. Do not edit by hand.");
out.push("//");
out.push("// Tables are derived from the Unicode property escapes that packages/tui/src/utils.ts uses,");
out.push("// evaluated over every code point by the engine the original library runs on, so the port");
out.push("// classifies text exactly as the original does.");
out.push("");
out.push("#![allow(clippy::unreadable_literal)]");
out.push("");
out.push(emitRanges("ZERO_WIDTH", "Clusters that occupy no cells: `/^(?:DICP|Control|Mark|Surrogate)+$/v`.", tables.ZERO_WIDTH));
out.push("");
out.push(emitRanges("LEADING_NON_PRINTING", "Prefix stripped before reading a cluster's base: `/^[DICP Control Format Mark Surrogate]+/v`.", tables.LEADING_NON_PRINTING));
out.push("");
out.push(emitRanges("NON_PRINTING_CHAR", "Single characters that never take a cell: `/^(?:DICP|Control|Format|Mark|Surrogate)$/v`.", tables.NON_PRINTING_CHAR));
out.push("");
out.push(emitRanges("MARK_CHAR", "Combining marks: `/^\\p{Mark}$/v`.", tables.MARK_CHAR));
out.push("");
out.push(
	emitRanges(
		"TERMINAL_SPACING_MARK",
		"Marks terminals allocate a cell for: `[\\\\p{Spacing_Mark}--[\\\\u1734\\\\u302E\\\\u302F]]` plus the legacy exceptions.",
		tables.TERMINAL_SPACING_MARK,
	),
);
out.push("");
out.push(emitRanges("EAST_ASIAN_WIDE", "Code points of East Asian width W or F, so `eastAsianWidth` returns 2.", tables.EAST_ASIAN_WIDE));
out.push("");
out.push(
	emitRanges(
		"CJK_SCRIPT",
		"Code points of the CJK scripts `wrapTextWithAnsi` treats as one-word units: `\\\\p{Script_Extensions=Han|Hiragana|Katakana|Hangul|Bopomofo}`.",
		tables.CJK_SCRIPT,
	),
);
out.push("");
out.push("/// RGI emoji of more than one code point, sorted, for exact-membership tests.");
out.push(`pub(crate) static MULTI_CODE_POINT_EMOJI: &[&str] = &[`);
for (const value of multiEmoji) {
	out.push(`\t${JSON.stringify(value)},`);
}
out.push("];");
out.push("");
out.push("/// RGI emoji of exactly one code point, sorted.");
out.push("pub(crate) static SINGLE_CODE_POINT_EMOJI: &[char] = &[");
for (const value of singleEmoji) {
	const cp = value.codePointAt(0);
	out.push(`\t'\\u{${cp.toString(16)}}',`);
}
out.push("];");

// Emit through rustfmt so a fresh generation can be compared byte for byte with the checked-in
// file; that comparison is how table drift is detected.
const { execFileSync } = await import("node:child_process");
process.stdout.write(
	execFileSync("rustfmt", ["--edition", "2024", "--emit", "stdout"], {
		input: out.join("\n"),
		encoding: "utf8",
	}),
);
console.error(`zero-width ranges: ${tables.ZERO_WIDTH.length}`);
console.error(`emoji: ${emoji.length} total, ${singleEmoji.length} single, ${multiEmoji.length} multi`);

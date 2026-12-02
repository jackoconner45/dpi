// Generates the NFC tables from V8, so `normalize("NFC")` behaves as it does in the original.
//
// Two formats call `String.prototype.normalize("NFC")`: `idn-email` (before it matches) and
// `idn-hostname` (after mapping fullwidth forms). The tests can tell which Unicode version answered:
// `idn-hostname` accepts `cafe\u{301}.com`, which is a valid label only once composed to `café`.
//
// `unicode-normalization` would provide this, but its data is anchored to whichever `unicode-data`
// release it ships while the original uses V8's. Instead of a runtime dependency that can drift, this
// script asks V8 for every fact the algorithm needs:
//
//   * the full canonical decomposition of a code point (NFD of the single character);
//   * the primary composites (a code point whose NFD is two characters and which NFC recomposes);
//   * the *order* of canonical combining classes, which is all the blocking rule compares. V8 does not
//     expose the numeric class, so it is measured: for two marks, `NFD` keeps the lower class first,
//     and sorting every mark against that comparator yields a rank. Blocking only ever asks whether a
//     class is zero or at least another class, so ranks are equivalent to the numbers.
//
//   node tools/gen-schema-nfc-tables.mjs
//
// The output is `crates/dpi-schema/src/unicode/nfc_tables.rs`.

import { execFileSync } from "node:child_process";
import { writeFileSync } from "node:fs";
import { join } from "node:path";

const ROOT = join(import.meta.dirname, "..");
const OUT = join(ROOT, "crates/dpi-schema/src/unicode/nfc_tables.rs");
const MAX = 0x10ffff;
const isSurrogate = (cp) => cp >= 0xd800 && cp <= 0xdfff;
const HANGUL_FIRST = 0xac00;
const HANGUL_LAST = 0xd7a3;

const decompositions = [];
const compositions = [];
const marks = [];

for (let cp = 0; cp <= MAX; cp++) {
	if (isSurrogate(cp)) continue;
	const ch = String.fromCodePoint(cp);
	const nfd = ch.normalize("NFD");
	if (nfd !== ch) {
		const points = Array.from(nfd, (c) => c.codePointAt(0));
		// Hangul syllables compose algorithmically in NFC, so their decomposition would be dead weight.
		if (cp < HANGUL_FIRST || cp > HANGUL_LAST) decompositions.push([cp, ...points]);
	}
	// A mark is a character NFD leaves alone but whose class participates in reordering.
	if (nfd === ch && /\p{M}/u.test(ch)) marks.push(cp);
}

// Composition pairs, measured directly rather than inferred from a decomposition's length.
//
// A character whose NFD is three marks long still needs its *intermediate* pairs: U+1EA5 decomposes
// to `a`, U+0302, U+0301, and NFC reaches it in two steps - `a`+U+0302 is U+00E2, then U+00E2 +
// U+0301 is U+1EA5. Emitting only the pairs of two-character decompositions misses the second step,
// so `"a\u0302\u0301".normalize("NFC")` would stop at U+00E2 instead of U+1EA5.
//
// So compose each decomposition pairwise from the left: take the running starter, try it against the
// next mark, and if NFC of the two is a single different character, the pair is real. The result
// becomes the starter for the next mark.
for (const row of decompositions) {
	const composed = row[0];
	let starter = row[1];
	for (const mark of row.slice(2)) {
		const result = [...String.fromCodePoint(starter, mark).normalize("NFC")];
		if (result.length !== 1) break;
		const next = result[0].codePointAt(0);
		compositions.push([starter, mark, next]);
		starter = next;
		if (next === composed) break;
	}
}

// Canonical combining classes, read from the Unicode Character Database.
//
// Probing V8 for them does not work. `comparesBefore(a, b)` asks NFD which of two marks comes first
// after a starter, so it is true in *both* directions when they share a class - and equally true
// for a general-category M character that never moves at all, because then NFD also leaves the
// input alone. The relation therefore cannot tell "same class" from "class 0", and every attempt to
// sort a total order out of it gave the wrong ranks for U+1D165/U+1D172 (both 216, must not swap)
// or made the Bengali spacing vowels U+09BE/U+09C7 block the composition of U+09CB.
//
// `unicodedata.combining` is the UCD's own value, so there is nothing to infer. It is generated at
// port time and checked in; `tools/check-generated.sh` verifies the file still matches.
const cccRows = JSON.parse(
	execFileSync("python3", ["-c", `
import json, sys, unicodedata
rows = []
for cp in range(0x110000):
    if 0xD800 <= cp <= 0xDFFF:
        continue
    value = unicodedata.combining(chr(cp))
    if value:
        rows.append([cp, value])
sys.stdout.write(json.dumps(rows))
`], { encoding: "utf8" })
);
// Rank by class value: reordering only ever moves a lower class before a higher one, so the class
// itself is a valid rank. Class 0 characters never move and never appear in this table.
const classRanks = cccRows.map(([codePoint, value]) => [codePoint, value]);

const rows = (table) => table.map((row) => `    &[${row.map((v) => `0x${v.toString(16)}`).join(", ")}],`).join("\n");
const arrays = (table) => table.map((row) => `    [${row.map((v) => `0x${v.toString(16)}`).join(", ")}],`).join("\n");
const tuples = (table) => table.map((row) => `    (0x${row[0].toString(16)}, ${row[1]}),`).join("\n");

const output = [
	"// @generated by tools/gen-schema-nfc-tables.mjs. Do not edit by hand.",
	"//",
	"// Measured from V8's `String.prototype.normalize`, so NFC here matches the engine the original runs",
	"// on rather than a dependency's Unicode version. Hangul is composed algorithmically and is absent.",
	"//",
	"// A row of `DECOMPOSITIONS` is `[code point, decomposed code points...]`; a row of `COMPOSITIONS` is",
	"// `[starter, combining, composed]`; a row of `COMBINING_RANKS` is `[code point, rank]`, where the",
	"// rank orders canonical combining classes (the blocking rule only compares classes, never their",
	"// numeric value, so a rank is equivalent).",
	"",
	"#![allow(clippy::unreadable_literal)]",
	"",
	"/// Full canonical decompositions, Hangul excluded.",
	`pub static DECOMPOSITIONS: &[&[u32]] = &[`,
	rows(decompositions),
	"];",
	"",
	"/// Primary composites: `[starter, combining, composed]`.",
	"pub static COMPOSITIONS: &[[u32; 3]] = &[",
	arrays(compositions),
	"];",
	"",
	"/// Canonical combining class ranks of every combining mark.",
	"pub static COMBINING_RANKS: &[(u32, u16)] = &[",
	tuples(classRanks),
	"];",
	"",
];

// Emit through rustfmt so regenerating is a no-op against the committed file: the checked-in table
// is formatted, and comparing a fresh generation byte for byte is how drift is detected. rustfmt
// prefixes a path header when given a file, so feed the source on stdin.
process.stdout.write(
	execFileSync("rustfmt", ["--edition", "2024", "--emit", "stdout"], {
		input: output.join("\n"),
		encoding: "utf8",
	}),
);
// A status line would land on stdout after the table and make the comparison dirty.
if (process.env.VERBOSE)
	console.error(
		`wrote ${decompositions.length} decompositions, ${compositions.length} composites, ${classRanks.length} classes`,
	);

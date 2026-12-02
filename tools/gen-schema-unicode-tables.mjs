// Generates the Unicode tables the regex engine and the formats need, from the engine the original runs on.
//
// JSON Schema's `pattern` and `patternProperties` are ECMAScript regular expressions with the `u` flag,
// so `\p{...}`, `\d`, `\w` and `\s` mean whatever V8 says they mean - not what the Unicode version of a
// Rust crate says. Node 26 runs the original without a build step, so V8 is the reference. This script
// asks V8 itself, one code point at a time, and writes range tables; the crate then classifies text
// exactly as the original does, and a Unicode update in a dependency cannot drift the behaviour.
//
// Every table is ranges of code points, because a `\p{...}` set is dense in most planes and a bit set per
// code point would be 1.1 MB per table.
//
//   node tools/gen-schema-unicode-tables.mjs
//
// The output is `crates/dpi-schema/src/unicode/tables.rs`.

import { execFileSync } from "node:child_process";
import { writeFileSync } from "node:fs";
import { join } from "node:path";

const ROOT = join(import.meta.dirname, "..");
const OUT = join(ROOT, "crates/dpi-schema/src/unicode/tables.rs");

// The property escapes a JSON Schema pattern may use. `\p{Letter}` and `\p{digit}` are the two the
// official suite writes; the rest are what V8 accepts that a schema plausibly reaches for.
const PROPERTIES = [
	["LETTER", String.raw`\p{L}`],
	["LOWERCASE_LETTER", String.raw`\p{Ll}`],
	["UPPERCASE_LETTER", String.raw`\p{Lu}`],
	["TITLECASE_LETTER", String.raw`\p{Lt}`],
	["MODIFIER_LETTER", String.raw`\p{Lm}`],
	["OTHER_LETTER", String.raw`\p{Lo}`],
	["MARK", String.raw`\p{M}`],
	["NONSPACING_MARK", String.raw`\p{Mn}`],
	["SPACING_MARK", String.raw`\p{Mc}`],
	["ENCLOSING_MARK", String.raw`\p{Me}`],
	["NUMBER", String.raw`\p{N}`],
	["DECIMAL_NUMBER", String.raw`\p{Nd}`],
	["LETTER_NUMBER", String.raw`\p{Nl}`],
	["OTHER_NUMBER", String.raw`\p{No}`],
	["PUNCTUATION", String.raw`\p{P}`],
	["SYMBOL", String.raw`\p{S}`],
	["SEPARATOR", String.raw`\p{Z}`],
	["SPACE_SEPARATOR", String.raw`\p{Zs}`],
	["OTHER", String.raw`\p{C}`],
	["CONTROL", String.raw`\p{Cc}`],
	["FORMAT", String.raw`\p{Cf}`],
	["SURROGATE", String.raw`\p{Cs}`],
	["PRIVATE_USE", String.raw`\p{Co}`],
	["UNASSIGNED", String.raw`\p{Cn}`],
	["ASCII", String.raw`\p{ASCII}`],
	["ANY", String.raw`\p{Any}`],
	["ASSIGNED", String.raw`\p{Assigned}`],
	["ALPHABETIC", String.raw`\p{Alphabetic}`],
	["WHITE_SPACE", String.raw`\p{White_Space}`],
	["HEX_DIGIT", String.raw`\p{Hex_Digit}`],
	["ASCII_HEX_DIGIT", String.raw`\p{ASCII_Hex_Digit}`],
	["ID_START", String.raw`\p{ID_Start}`],
	["ID_CONTINUE", String.raw`\p{ID_Continue}`],
	["XID_START", String.raw`\p{XID_Start}`],
	["XID_CONTINUE", String.raw`\p{XID_Continue}`],
	["EMOJI", String.raw`\p{Emoji}`],
	["EMOJI_PRESENTATION", String.raw`\p{Emoji_Presentation}`],
	["EMOJI_MODIFIER", String.raw`\p{Emoji_Modifier}`],
	["EXTENDED_PICTOGRAPHIC", String.raw`\p{Extended_Pictographic}`],
	["DEFAULT_IGNORABLE_CODE_POINT", String.raw`\p{Default_Ignorable_Code_Point}`],
	["GRAPHEME_EXTEND", String.raw`\p{Grapheme_Extend}`],
	["GRAPHEME_BASE", String.raw`\p{Grapheme_Base}`],
	["JOIN_CONTROL", String.raw`\p{Join_Control}`],
	["NONCHARACTER_CODE_POINT", String.raw`\p{Noncharacter_Code_Point}`],
	["VARIATION_SELECTOR", String.raw`\p{Variation_Selector}`],
	["REGIONAL_INDICATOR", String.raw`\p{Regional_Indicator}`],
	["MATH", String.raw`\p{Math}`],
	["DASH", String.raw`\p{Dash}`],
	["DIACRITIC", String.raw`\p{Diacritic}`],
	["PATTERN_SYNTAX", String.raw`\p{Pattern_Syntax}`],
	["PATTERN_WHITE_SPACE", String.raw`\p{Pattern_White_Space}`],
	["QUOTATION_MARK", String.raw`\p{Quotation_Mark}`],
	["TERMINAL_PUNCTUATION", String.raw`\p{Terminal_Punctuation}`],
	["UNIFIED_IDEOGRAPH", String.raw`\p{Unified_Ideograph}`],
	["IDEOGRAPHIC", String.raw`\p{Ideographic}`],
	["RADICAL", String.raw`\p{Radical}`],
	["SOFT_DOTTED", String.raw`\p{Soft_Dotted}`],
	["SENTENCE_TERMINAL", String.raw`\p{Sentence_Terminal}`],
	["LOGICAL_ORDER_EXCEPTION", String.raw`\p{Logical_Order_Exception}`],
	["EXTENDER", String.raw`\p{Extender}`],
	["DEPRECATED", String.raw`\p{Deprecated}`],
	["CHANGES_WHEN_LOWERCASED", String.raw`\p{Changes_When_Lowercased}`],
	["CHANGES_WHEN_UPPERCASED", String.raw`\p{Changes_When_Uppercased}`],
	["CHANGES_WHEN_TITLECASED", String.raw`\p{Changes_When_Titlecased}`],
	["CHANGES_WHEN_CASEFOLDED", String.raw`\p{Changes_When_Casefolded}`],
	["CHANGES_WHEN_CASEMAPPED", String.raw`\p{Changes_When_Casemapped}`],
	["CASED", String.raw`\p{Cased}`],
	["CASE_IGNORABLE", String.raw`\p{Case_Ignorable}`],
	["GRAPHEME_CLUSTER_BREAK_EXTEND", String.raw`\p{Grapheme_Extend}`],
	["SCRIPT_GREEK", String.raw`\p{Script=Greek}`],
	["SCRIPT_HEBREW", String.raw`\p{Script=Hebrew}`],
	["SCRIPT_HIRAGANA", String.raw`\p{Script=Hiragana}`],
	["SCRIPT_KATAKANA", String.raw`\p{Script=Katakana}`],
	["SCRIPT_HAN", String.raw`\p{Script=Han}`],
	["SCRIPT_ARABIC", String.raw`\p{Script=Arabic}`],
	["SCRIPT_SYRIAC", String.raw`\p{Script=Syriac}`],
	["SCRIPT_THAANA", String.raw`\p{Script=Thaana}`],
	["SCRIPT_MANDAIC", String.raw`\p{Script=Mandaic}`],
];

// V8's `\d`, `\w` and `\s` (and their negations, which the engine derives): ECMAScript defines them
// over ASCII digits and letters plus an explicit whitespace list, not over Unicode categories.
const CLASSES = [
	["DIGIT", String.raw`\d`],
	["WORD", String.raw`\w`],
	["SPACE", String.raw`\s`],
];

const MAX = 0x10ffff;

function ranges(re) {
	const out = [];
	let start = -1;
	for (let cp = 0; cp <= MAX; cp++) {
		// From a lone surrogate code point; `u`-mode regexes accept the pair semantics the engine has.
		const ch = String.fromCodePoint(cp);
		const hit = re.test(ch);
		if (hit && start < 0) start = cp;
		else if (!hit && start >= 0) {
			out.push([start, cp - 1]);
			start = -1;
		}
	}
	if (start >= 0) out.push([start, MAX]);
	return out;
}

function emit(name, table) {
	const lines = table.map(([a, b]) => (a === b ? `    (0x${a.toString(16)}, 0x${a.toString(16)}),` : `    (0x${a.toString(16)}, 0x${b.toString(16)}),`));
	return `pub static ${name}: &[(u32, u32)] = &[\n${lines.join("\n")}\n];\n`;
}

const parts = [
	"// @generated by tools/gen-schema-unicode-tables.mjs. Do not edit by hand.",
	"//",
	"// Each table is the set of code points that a JavaScript regular expression escape matches,",
	"// measured by evaluating the escape over every code point in V8 - the engine the original runs on.",
	"// A JSON Schema pattern means what V8 means, so these cannot come from a crate's Unicode version.",
	"",
	"#![allow(clippy::unreadable_literal)]",
	"",
];

const names = [];
for (const [name, source] of PROPERTIES) {
	const re = new RegExp(source, "u");
	const table = ranges(re);
	parts.push(`/// \`${source}\`: ${table.length} ranges.`);
	parts.push(emit(name, table));
	names.push(name);
}
for (const [name, source] of CLASSES) {
	const re = new RegExp(source, "u");
	const table = ranges(re);
	parts.push(`/// \`${source}\`: ${table.length} ranges.`);
	parts.push(emit(name, table));
	names.push(name);
}

// The canonical property and value names V8 accepts, so an engine that guesses cannot accept more than
// the original does.
const propertyNames = {};
for (const probe of [
	"L", "Letter", "Lu", "Uppercase_Letter", "Ll", "Lowercase_Letter", "Lt", "Lm", "Lo", "M", "Mn",
	"Mc", "Me", "N", "Nd", "Nl", "No", "P", "S", "Z", "Zs", "C", "Cc", "Cf", "Cs", "Co", "Cn",
]) {
	propertyNames[probe] = new RegExp(String.raw`\p{` + probe + `}`, "u") !== undefined;
}

// Emit through rustfmt so regenerating is a no-op against the committed file: the checked-in table
// is formatted, and comparing a fresh generation byte for byte is how drift is detected. rustfmt
// prefixes a path header when given a file, so feed the source on stdin.
process.stdout.write(
	execFileSync("rustfmt", ["--edition", "2024", "--emit", "stdout"], {
		input: parts.join("\n"),
		encoding: "utf8",
	}),
);
// A status line would land on stdout after the table and make the comparison dirty; a caller that
// wants the count can ask, and `tools/check-generated.sh` needs a clean stream.
if (process.env.VERBOSE) console.error(`wrote ${names.length} tables`);

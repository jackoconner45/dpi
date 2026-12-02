// Generates the per-script tables word navigation needs to reproduce ICU's word segmentation.
//
// `Intl.Segmenter` groups a run of same-script CJK characters into one word. Rust's
// `unicode-segmentation` applies UAX #29's rule that gives every ideograph its own word, so
// 「日本語」 arrives as three words instead of one. Regrouping by script recovers ICU's behaviour
// for the script-run cases.
//
// Usage: node tools/gen-script-tables.mjs >> crates/dpi-tui/src/unicode/tables.rs

const MAX_CP = 0x10ffff;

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

function emit(name, docs, table) {
	const lines = [`/// ${docs}`, `pub(crate) static ${name}: &[(u32, u32)] = &[`];
	for (const [lo, hi] of table) lines.push(`\t(0x${lo.toString(16)}, 0x${hi.toString(16)}),`);
	lines.push("];");
	return lines.join("\n");
}

// One predicate per script, matching the Script property rather than Script_Extensions: ICU's word
// rules treat the scripts themselves as the grouping unit.
const scripts = {
	HAN: (cp) => /\p{Script=Han}/u.test(String.fromCodePoint(cp)),
	HIRAGANA: (cp) => /\p{Script=Hiragana}/u.test(String.fromCodePoint(cp)),
	KATAKANA: (cp) => /\p{Script=Katakana}/u.test(String.fromCodePoint(cp)),
	HANGUL: (cp) => /\p{Script=Hangul}/u.test(String.fromCodePoint(cp)),
	BOPOMOFO: (cp) => /\p{Script=Bopomofo}/u.test(String.fromCodePoint(cp)),
};

const out = [];
for (const [name, predicate] of Object.entries(scripts)) {
	out.push(
		emit(
			`SCRIPT_${name}`,
			`Code points of the ${name} script, for regrouping into ICU-style word runs.`,
			ranges((cp) => (cp >= 0xd800 && cp <= 0xdfff ? false : predicate(cp))),
		),
	);
	out.push("");
}
// Emit through rustfmt so a fresh generation can be compared byte for byte with the checked-in
// file; that comparison is how table drift is detected.
const { execFileSync } = await import("node:child_process");
process.stdout.write(
	execFileSync("rustfmt", ["--edition", "2024", "--emit", "stdout"], {
		input: out.join("\n"),
		encoding: "utf8",
	}),
);

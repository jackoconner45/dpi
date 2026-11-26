// Golden values for the width kernel: visibleWidth over a corpus that stresses every branch.

import { visibleWidth, getGraphemeCellRange } from "/home/malachi/pi/packages/tui/src/utils.ts";

/** Deterministic PRNG so regenerating the fixture cannot silently change the corpus. */
function mulberry32(seed) {
	return () => {
		seed = (seed + 0x6d2b79f5) | 0;
		let t = seed;
		t = Math.imul(t ^ (t >>> 15), t | 1);
		t ^= t + Math.imul(t ^ (t >>> 7), t | 61);
		return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
	};
}

/** Code points that exercise a specific branch of the width algorithm. */
const INTERESTING = [
	// Control and zero width
	0x00, 0x07, 0x1b, 0x7f, 0x80, 0x9f, 0xad, 0x200b, 0x200c, 0x200d, 0x2060, 0xfeff,
	// Marks
	0x0300, 0x0301, 0x20d0, 0x065f, 0x0f7f, 0x102b, 0x1031, 0x1033, 0x1038, 0x103a,
	0x1734, 0x302e, 0x302f, 0x0e33, 0x0eb3, 0xe31, 0xe34,
	// East Asian
	0x3040, 0x3041, 0x3096, 0x3099, 0x30a0, 0x30ff, 0x4e00, 0x9fff, 0xff01, 0xff60,
	0xff61, 0xff9f, 0xffa0, 0x1100, 0x11ff, 0xac00, 0xd7a3,
	// Emoji
	0x1f000, 0x1f1e6, 0x1f1ff, 0x1f300, 0x1f600, 0x1fbff, 0x2600, 0x27bf, 0x2b50, 0x2b55,
	0x2300, 0x23ff, 0xfe0f, 0xfe0e,
	// Ambiguous width
	0xa1, 0xa4, 0xa7, 0xb0, 0xb1, 0xc6, 0x3b1, 0x3c0, 0x2018, 0x2019, 0x201c, 0x201d,
	// Thai/Lao AM vowels (decomposed during output)
	0x0e33, 0x0eb3,
	// Hangul jamo (can join into clusters)
	0x1100, 0x1161, 0x11a8,
	// Joiners and selectors that make clusters complex
	0x200d, 0xfe0f, 0xe0067,
];

function randomText(random, maxChars) {
	const length = 1 + Math.floor(random() * maxChars);
	let out = "";
	for (let i = 0; i < length; i++) {
		out += String.fromCodePoint(INTERESTING[Math.floor(random() * INTERESTING.length)]);
	}
	return out;
}

const ANSI_FRAGMENTS = [
	"\x1b[31m",
	"\x1b[0m",
	"\x1b[1;4m",
	"\x1b[38;5;240m",
	"\x1b[48;2;1;2;3m",
	"\x1b[24m",
	"\x1b]8;;https://example.test\x07",
	"\x1b]8;;\x07",
	"\x1b]8;;https://example.test\x1b\\",
	"\x1b_pi:c\x07",
	"\x1b_pi:fc\x07",
	"\x1b_pi:/fc\x07",
	"\t",
	"\x1b[?25h",
	"\x1b[2K",
];

function withAnsi(random, text) {
	let out = "";
	for (const ch of text) {
		out += ch;
		if (random() < 0.2) out += ANSI_FRAGMENTS[Math.floor(random() * ANSI_FRAGMENTS.length)];
	}
	if (random() < 0.3) out += ANSI_FRAGMENTS[Math.floor(random() * ANSI_FRAGMENTS.length)];
	return out;
}

export async function generate() {
	const random = mulberry32(0x5eed);

	// Every code point's width, as runs of equal width so the fixture stays small. Lone surrogates
	// are excluded: they cannot appear in a Rust string.
	const widthRuns = [];
	{
		let runStart = 0;
		let runWidth = visibleWidth(String.fromCodePoint(0));
		for (let cp = 1; cp <= 0x10ffff; cp++) {
			if (cp >= 0xd800 && cp <= 0xdfff) continue;
			const width = visibleWidth(String.fromCodePoint(cp));
			if (width !== runWidth) {
				widthRuns.push([runStart, cp - 1, runWidth]);
				runStart = cp;
				runWidth = width;
			}
		}
		widthRuns.push([runStart, 0x10ffff, runWidth]);
	}

	/** @type {{input: string, width: number}[]} */
	const cases = [];

	// Random mixes: complex clusters, ANSI interleaved, tabs.
	for (let i = 0; i < 4000; i++) {
		const text = withAnsi(random, randomText(random, 6));
		cases.push({ input: text, width: visibleWidth(text) });
	}

	// Grapheme cell ranges at every column of a few representative lines.
	const rangeLines = [
		"hello world",
		"日本語のテキスト",
		"a\u0301bc",
		"\x1b[31mred\x1b[0m blue",
		"😀x😀",
		"tab	here",
		"ｆｕｌｌｗｉｄｔｈ",
	];
	const ranges = [];
	for (const line of rangeLines) {
		const width = visibleWidth(line);
		const cols = [];
		for (let col = 0; col < width + 1; col++) {
			const range = getGraphemeCellRange(line, col);
			cols.push(range ?? null);
		}
		ranges.push({ line, cols });
	}

	return { widthRuns, cases, ranges };
}

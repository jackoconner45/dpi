// Golden values for the transform layer: wrapping, truncation, slicing, and segment extraction.
//
// Every expectation comes from packages/tui/src/utils.ts run under Node, so a Rust failure means a
// real behavioural difference. The corpus is deliberately adversarial about the cases that make
// this layer hard: styling that must survive a wrap, hyperlinks that must close and reopen, wide
// characters at a cut, and whitespace that carries ANSI codes.

import {
	applyBackgroundToLine,
	extractSegments,
	getGraphemeCellRange,
	normalizeTerminalOutput,
	replaceControlCharacters,
	sliceByColumn,
	sliceWithWidth,
	truncateToWidth,
	visibleWidth,
	wrapTextWithAnsi,
} from "/home/malachi/pi/packages/tui/src/utils.ts";

function mulberry32(seed) {
	return () => {
		seed = (seed + 0x6d2b79f5) | 0;
		let t = seed;
		t = Math.imul(t ^ (t >>> 15), t | 1);
		t ^= t + Math.imul(t ^ (t >>> 7), t | 61);
		return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
	};
}

const RED = "\x1b[31m";
const RESET = "\x1b[0m";
const BOLD = "\x1b[1m";
const UNDERLINE = "\x1b[4m";
const LINK = "\x1b]8;;https://example.test\x07";
const LINK_CLOSE = "\x1b]8;;\x07";

/** Texts chosen so each stresses a specific branch of the wrapper. */
const TEXTS = [
	"",
	"a",
	"abc",
	"hello world",
	"hello world this is a longer sentence that must wrap several times",
	"supercalifragilisticexpialidocious",
	"one two three four five six seven eight nine ten",
	`${RED}red text${RESET} and plain text after it`,
	`${RED}${BOLD}bold red${RESET} normal`,
	`${UNDERLINE}underlined words here${RESET} trailing`,
	`${LINK}linked text here${LINK_CLOSE} after link`,
	`a${RED} b${RESET} c`,
	`${RED}trailing space styled ${RESET}next`,
	"日本語のテキストがここにあります",
	"これは日本語の長い文章で、折り返しが必要です",
	"한국어 텍스트입니다",
	"😀😁😂🤣😃😄😅😆",
	"👨\u{200d}👩\u{200d}👧 family",
	"e\u0301\u0301 combining marks",
	"a\tb\tc tabs here",
	"line one\nline two\nline three",
	"crlf one\r\ncrlf two",
	"cr one\rcr two",
	`${RED}styled\nacross lines${RESET}`,
	`${LINK}link\nacross lines${LINK_CLOSE}`,
	"", // repeated empty entry keeps the generator deterministic
	"   ",
	"\t",
	"x".repeat(100),
	"word ".repeat(30).trimEnd(),
	`${RED}${"x".repeat(50)}${RESET}`,
	"text with  multiple   spaces",
	`${LINK}https://example.test/a/very/long/path/that/wraps${LINK_CLOSE}`,
	"ＡｂｃＤｅｆ ｆｕｌｌｗｉｄｔｈ",
	"\x1b[38;2;1;2;3mtruecolor\x1b[0m",
	"\x1b[38;5;240m256color\x1b[0m",
];

const WIDTHS = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 15, 20, 25, 30, 40, 60, 80];

const ELLIPSES = ["...", "", "..", "…", "😀", "日本", "->"];
const PADS = [false, true];
const STRICT = [false, true];

export async function generate() {
	const random = mulberry32(0xc0ffee);

	/** wrapTextWithAnsi over every text x width. */
	const wrap = [];
	for (const text of TEXTS) {
		for (const width of WIDTHS) {
			wrap.push({ text, width, lines: wrapTextWithAnsi(text, width) });
		}
	}

	/** truncateToWidth over text x width x ellipsis x pad. */
	const truncate = [];
	for (const text of TEXTS) {
		for (const width of [0, 1, 2, 3, 5, 8, 12, 20, 40]) {
			for (const ellipsis of ELLIPSES) {
				for (const pad of PADS) {
					truncate.push({
						text,
						width,
						ellipsis,
						pad,
						result: truncateToWidth(text, width, ellipsis, pad),
					});
				}
			}
		}
	}

	/** Slicing over text x start x length x strict. */
	const slice = [];
	for (const text of TEXTS) {
		const total = visibleWidth(text);
		for (const start of [0, 1, 2, 3, 5, 10, 20]) {
			for (const length of [0, 1, 2, 3, 5, 10, 30]) {
				for (const strict of STRICT) {
					const byColumn = sliceByColumn(text, start, length, strict);
					const withWidth = sliceWithWidth(text, start, length, strict);
					slice.push({ text, start, length, strict, byColumn, withWidth });
				}
			}
		}
		// A full-range slice is the identity, which catches an off-by-one in the fast path.
		slice.push({
			text,
			start: 0,
			length: total,
			strict: true,
			byColumn: sliceByColumn(text, 0, total, true),
			withWidth: sliceWithWidth(text, 0, total, true),
		});
	}

	/** extractSegments: before/after ranges across the interesting texts. */
	const segments = [];
	for (const text of TEXTS) {
		const total = visibleWidth(text);
		for (const beforeEnd of [0, 1, 3, 5, 10, 20]) {
			for (const afterStart of [0, 1, 3, 5, 10, 20]) {
				if (afterStart < beforeEnd) continue;
				for (const strictAfter of STRICT) {
					segments.push({
						text,
						beforeEnd,
						afterStart,
						afterLen: Math.max(0, total - afterStart),
						strictAfter,
						result: extractSegments(
							text,
							beforeEnd,
							afterStart,
							Math.max(0, total - afterStart),
							strictAfter,
						),
					});
				}
			}
		}
	}

	/** Background painting with several painters, including ones that add their own codes. */
	const painters = [
		{ name: "wrap-31", fn: (text) => `\x1b[41m${text}\x1b[0m` },
		{ name: "prefix-only", fn: (text) => `\x1b[44m${text}` },
		{ name: "identity", fn: (text) => text },
		{ name: "reverse", fn: (text) => `\x1b[7m${text}\x1b[27m` },
	];
	const background = [];
	for (const text of TEXTS) {
		for (const width of [10, 20, 40]) {
			for (const painter of painters) {
				background.push({
					text,
					width,
					painter: painter.name,
					result: applyBackgroundToLine(text, width, painter.fn),
				});
			}
		}
	}

	/** Grapheme cell ranges at every column of the interesting texts. */
	const ranges = [];
	for (const text of TEXTS) {
		const total = visibleWidth(text);
		const cols = [];
		for (let col = 0; col < total + 2; col++) {
			cols.push(getGraphemeCellRange(text, col) ?? null);
		}
		ranges.push({ text, cols });
	}

	/** Control-character replacement and terminal normalization. */
	const controlCharacters = TEXTS.map((text) => ({
		text,
		result: replaceControlCharacters(text),
	}));
	const normalized = TEXTS.map((text) => ({
		text,
		result: normalizeTerminalOutput(text),
	}));

	/** A random fuzz pass so combinations the lists miss are still covered. */
	const ALPHABET = ["a", "b", " ", "日", "😀", "e\u0301", "\t", "\n", RED, RESET, LINK, LINK_CLOSE, BOLD, "Ａ"];
	const fuzz = [];
	for (let i = 0; i < 1500; i++) {
		let text = "";
		const length = 1 + Math.floor(random() * 12);
		for (let j = 0; j < length; j++) {
			text += ALPHABET[Math.floor(random() * ALPHABET.length)];
		}
		const width = 1 + Math.floor(random() * 30);
		fuzz.push({
			text,
			width,
			wrap: wrapTextWithAnsi(text, width),
			truncate: truncateToWidth(text, width, "...", false),
			truncatePad: truncateToWidth(text, width, "...", true),
			slice: sliceByColumn(text, Math.floor(width / 3), Math.floor(width / 2), true),
		});
	}

	return {
		wrap,
		truncate,
		slice,
		segments,
		background,
		ranges,
		controlCharacters,
		normalized,
		fuzz,
	};
}

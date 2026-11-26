// Golden values for fuzzy matching and word navigation.

import { fuzzyFilter, fuzzyMatch } from "/home/malachi/pi/packages/tui/src/fuzzy.ts";
import { findWordBackward, findWordForward } from "/home/malachi/pi/packages/tui/src/word-navigation.ts";

function mulberry32(seed) {
	return () => {
		seed = (seed + 0x6d2b79f5) | 0;
		let t = seed;
		t = Math.imul(t ^ (t >>> 15), t | 1);
		t ^= t + Math.imul(t ^ (t >>> 7), t | 61);
		return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
	};
}

const TEXTS = [
	"",
	"a",
	"abc",
	"editor.ts",
	"terminal.ts",
	"editor-test.ts",
	"packages/tui/src/components/editor.ts",
	"openrouter openrouter/anthropic/claude-opus",
	"snake_case_name",
	"don't stop",
	"hello, world!",
	"foo_bar.baz",
	"日本語のテキスト",
	"e\u0301tude",
	"hello world this is a longer sentence",
	"  leading and trailing  ",
	"one\ttwo\tthree",
	"a1b2c3",
	"Model: claude-3-5-sonnet",
	"UPPERCASE Text MiXeD",
];

const QUERIES = [
	"",
	"a",
	"ab",
	"abc",
	"editor",
	"edts",
	"opus",
	"tui editor",
	"s1",
	"1s",
	"c3",
	"3c",
	"snake case",
	"don't",
	"日本",
	"xyz",
	"claude35",
	"35claude",
	" ",
	"/",
	"a/b",
];

export async function generate() {
	const random = mulberry32(0xf0227);

	/** fuzzyMatch over the cross product. */
	const matches = [];
	for (const query of QUERIES) {
		for (const text of TEXTS) {
			matches.push({ query, text, result: fuzzyMatch(query, text) });
		}
	}
	// Random query/text pairs drawn from the same alphabet.
	const ALPHABET = "abcde/-_.0123456789 iset";
	for (let i = 0; i < 600; i++) {
		const queryLength = Math.floor(random() * 6);
		const textLength = Math.floor(random() * 20);
		let query = "";
		let text = "";
		for (let j = 0; j < queryLength; j++) query += ALPHABET[Math.floor(random() * ALPHABET.length)];
		for (let j = 0; j < textLength; j++) text += ALPHABET[Math.floor(random() * ALPHABET.length)];
		matches.push({ query, text, result: fuzzyMatch(query, text) });
	}

	/** fuzzyFilter over the corpus with several queries. */
	const filter = [];
	for (const query of ["", "editor", "editor ts", "tui", "t", "abc xyz"]) {
		filter.push({
			query,
			items: TEXTS,
			result: fuzzyFilter([...TEXTS], query, (item) => item),
		});
	}

	/** Word navigation: backward and forward from every cursor position. */
	const navigation = [];
	for (const text of TEXTS) {
		for (let cursor = 0; cursor <= text.length; cursor++) {
			// Only cursor positions on character boundaries are reachable from the editor.
			if (cursor > 0 && cursor < text.length) {
				const code = text.charCodeAt(cursor);
				const previous = text.charCodeAt(cursor - 1);
				const splitPair =
					previous >= 0xd800 &&
					previous <= 0xdbff &&
					code >= 0xdc00 &&
					code <= 0xdfff;
				if (splitPair) continue;
			}
			navigation.push({
				text,
				cursor,
				backward: findWordBackward(text, cursor),
				forward: findWordForward(text, cursor),
			});
		}
	}

	return { matches, filter, navigation };
}

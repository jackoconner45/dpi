// Golden values for the editor: keystroke scripts, rendering, and mouse clicks.
//
// The editor is constructed with a stub TUI (requestRender and terminal.rows are all it reads) and
// its public state plus render(width) are recorded after every input step. Cursor columns are
// recorded as UTF-8 byte offsets inside the line, because that is what the Rust port indexes by;
// the conversion happens here so the fixture is the only place the two units meet.

import { Editor, wordWrapLine } from "/home/malachi/pi/packages/tui/src/components/editor.ts";

const identity = (text) => text;

const theme = {
	borderColor: identity,
	selectList: {
		selectedPrefix: identity,
		selectedText: identity,
		description: identity,
		scrollInfo: identity,
		noMatch: identity,
	},
};

function makeTui(rows = 24) {
	return { requestRender() {}, terminal: { rows } };
}

/** UTF-8 byte offset of a JS (UTF-16) column. */
function byteCol(line, col) {
	return Buffer.byteLength(line.slice(0, col), "utf8");
}

function state(editor, width) {
	const render = editor.render(width);
	const lines = editor.getLines();
	const cursor = editor.getCursor();
	const line = lines[cursor.line] ?? "";
	return {
		text: editor.getText(),
		lines,
		cursor: { line: cursor.line, col: byteCol(line, cursor.col) },
		showingAutocomplete: editor.isShowingAutocomplete(),
		render,
	};
}

function commandProvider() {
	const items = [
		{ value: "help", label: "help", description: "Show help" },
		{ value: "hello", label: "hello" },
		{ value: "model", label: "model", description: "Select model" },
		{ value: "@alpha", label: "alpha" },
		{ value: "@beta", label: "beta" },
	];
	return {
		triggerCharacters: ["@"],
		async getSuggestions(lines, cursorLine, cursorCol, options) {
			const line = lines[cursorLine] ?? "";
			const before = line.slice(0, cursorCol);
			const at = /(?:^|[\s，。])(@[^\s，。]*)$/u.exec(before);
			if (at) {
				const prefix = at[1];
				const filtered = items.filter((item) => item.value.startsWith(prefix));
				return filtered.length ? { items: filtered, prefix } : null;
			}
			const trimmed = before.trimStart();
			if (!options.force && trimmed.startsWith("/") && !trimmed.includes(" ")) {
				const filtered = items.filter((item) => item.value.startsWith(trimmed.slice(1)));
				return filtered.length ? { items: filtered, prefix: trimmed } : null;
			}
			if (options.force && trimmed.startsWith("/") && !trimmed.includes(" ")) {
				const filtered = items.filter((item) => item.value.startsWith(trimmed.slice(1)));
				return filtered.length ? { items: filtered, prefix: trimmed } : null;
			}
			if (options.force && at) return null;
			return null;
		},
		applyCompletion(lines, cursorLine, cursorCol, item, prefix) {
			const line = lines[cursorLine] ?? "";
			const beforePrefix = line.slice(0, cursorCol - prefix.length);
			const after = line.slice(cursorCol);
			const newLines = [...lines];
			if (prefix.startsWith("/")) {
				newLines[cursorLine] = `${beforePrefix}${item.value} ${after}`;
				return { lines: newLines, cursorLine, cursorCol: beforePrefix.length + item.value.length + 1 };
			}
			newLines[cursorLine] = `${beforePrefix}${item.value}${after}`;
			return { lines: newLines, cursorLine, cursorCol: beforePrefix.length + item.value.length };
		},
		shouldTriggerFileCompletion(lines, cursorLine, cursorCol) {
			const line = lines[cursorLine] ?? "";
			const before = line.slice(0, cursorCol);
			const trimmed = before.trimStart();
			return !(trimmed.startsWith("/") && !trimmed.trim().includes(" "));
		},
	};
}

// Each script is one editor session. `keys` are fed one handleInput call at a time.
const SCRIPTS = [
	{ name: "typing-basic", sweep: true, width: 20, keys: [..."hello world"] },
	{ name: "typing-digits-symbols", width: 24, keys: [..."a1 b2.c-d_e /x"] },
	{
		name: "typing-long-narrow", sweep: true,
		width: 10,
		keys: [..."abcdefghijklmno"],
	},
	{
		name: "typing-long-word-backspace",
		width: 12,
		keys: [..."supercalifragilistic", "\x7f", "\x7f", "\x7f"],
	},
	{
		name: "arrows-horizontal-multiline",
		width: 40,
		initialText: "one two\nthree four",
		keys: ["\x1b[D", "\x1b[D", "\x1b[D", "\x1b[C", "\x1b[A", "\x1b[C", "\x1b[B", "\x1b[C", "\x1b[C", "\x1b[C"],
	},
	{
		name: "arrows-vertical-sticky-column",
		width: 20,
		initialText: "alpha beta gamma delta\nx\nyy",
		keys: ["\x1b[B", "\x1b[B", "\x1b[B", "\x1b[A", "\x1b[A", "\x1b[A"],
	},
	{
		name: "arrows-through-wrapped-lines", sweep: true,
		width: 10,
		initialText: "aaa bbb ccc ddd eee",
		keys: ["\x1b[B", "\x1b[B", "\x1b[B", "\x1b[A", "\x1b[B", "\x1b[A", "\x1b[A", "\x1b[A"],
	},
	{
		name: "home-end-multiline",
		width: 30,
		initialText: "first line\nsecond line here",
		keys: ["\x1b[F", "\x1b[H", "\x1b[B", "\x1b[F", "\x1b[H", "\x1b[A", "\x1b[F"],
	},
	{
		name: "ctrl-a-e",
		width: 30,
		initialText: "abc def\nghi",
		keys: ["\x01", "\x05", "\x1b[B", "\x01", "\x05"],
	},
	{
		name: "word-ascii",
		width: 40,
		initialText: "one two three four",
		keys: ["\x1bb", "\x1bb", "\x1bb", "\x1bb", "\x1bf", "\x1bf", "\x1bf", "\x1bf", "\x1bf"],
	},
	{
		name: "word-underscore-punctuation",
		width: 40,
		initialText: "foo_bar.baz don't stop",
		keys: ["\x1bf", "\x1bf", "\x1bf", "\x1bb", "\x1bb", "\x1bb"],
	},
	{
		name: "word-cjk",
		width: 40,
		initialText: "日本語のテキストです",
		keys: ["\x1bb", "\x1bb", "\x1bb", "\x1bb", "\x1bf", "\x1bf", "\x1bf"],
	},
	{
		name: "word-emoji",
		width: 40,
		initialText: "🙂🙂 hi there",
		keys: ["\x1bf", "\x1bf", "\x1bf", "\x1bb", "\x1bb", "\x1bb"],
	},
	{
		name: "word-ctl-w-delete",
		width: 40,
		initialText: "one two three",
		keys: ["\x17", "\x17", "\x17"],
	},
	{
		name: "backspace-boundaries",
		width: 30,
		initialText: "ab\ncd",
		keys: ["\x1b[H", "\x7f", "\x7f", "\x1b[F", "\x7f", "\x1b[H"],
	},
	{
		name: "forward-delete-boundaries",
		width: 30,
		initialText: "ab\ncd",
		keys: ["\x1b[3~", "\x1b[3~", "\x1b[C", "\x1b[F", "\x1b[3~", "\x1b[3~"],
	},
	{
		name: "backspace-emoji-graphemes",
		width: 30,
		initialText: "a🙂e\u0301b",
		keys: ["\x1b[F", "\x7f", "\x7f", "\x7f", "\x7f"],
	},
	{
		name: "ctrl-k-kill-to-end",
		width: 30,
		initialText: "abc def\nghi jkl",
		keys: ["\x1b[C", "\x1b[C", "\x0b", "\x0b", "\x0b"],
	},
	{
		name: "ctrl-u-kill-to-start",
		width: 30,
		initialText: "abc def\nghi",
		keys: ["\x1b[F", "\x15", "\x15", "\x15"],
	},
	{
		name: "kill-accumulate",
		width: 40,
		initialText: "one two three four",
		keys: ["\x1b[F", "\x17", "\x17", "\x19"],
	},
	{
		name: "yank",
		width: 30,
		initialText: "keep me",
		keys: ["\x1b[F", "\x0b", "\x1b[H", "\x19"],
	},
	{
		name: "yank-pop",
		width: 30,
		initialText: "aaa bbb ccc",
		keys: ["\x1b[F", "\x17", "\x17", "\x1b[H", "\x19", "\x1by", "\x1by", "\x1by"],
	},
	{
		name: "undo-typing",
		width: 30,
		keys: [..."abc", "\x1f", "\x1f", "\x1f", "\x1f"],
	},
	{
		name: "undo-coalescing-words", sweep: true,
		width: 30,
		keys: [..."foo bar baz", "\x1f", "\x1f", "\x1f", "\x1f"],
	},
	{
		name: "undo-after-delete",
		width: 30,
		initialText: "hello world",
		keys: ["\x17", "\x1f", "\x1b[3~", "\x1f"],
	},
	{
		name: "undo-multiline",
		width: 30,
		keys: [..."one", "\r", ..."two", "\x1f", "\x1f", "\x1f"],
	},
	{
		name: "undo-yank",
		width: 30,
		initialText: "abc",
		keys: ["\x1b[F", "\x0b", "\x19", "\x1f"],
	},
	{
		name: "enter-newline",
		width: 30,
		initialText: "abcdef",
		keys: ["\x1b[D", "\x1b[D", "\r", ..."XY"],
	},
	{
		name: "enter-newline-ctrl-j",
		width: 30,
		initialText: "abc",
		keys: ["\n", "\n"],
	},
	{ name: "submit-enter", width: 30, keys: [..."hello", "\r", ..."next", "\r"] },
	{
		name: "submit-multiline",
		width: 30,
		keys: [..."a", "\r", ..."b", "\r"],
	},
	{
		name: "tab-autocomplete",
		width: 40,
		provider: true,
		keys: ["/", "h", "e"],
	},
	{
		name: "autocomplete-navigate",
		width: 40,
		provider: true,
		keys: ["/", "\x1b[B", "\x1b[B", "\x1b[A", "\x1b[A"],
	},
	{
		name: "autocomplete-tab-apply",
		width: 40,
		provider: true,
		keys: ["/", "h", "\t", ..."x"],
	},
	{
		name: "autocomplete-enter-submits",
		width: 40,
		provider: true,
		keys: ["/", "h", "e", "\r"],
	},
	{
		name: "autocomplete-escape",
		width: 40,
		provider: true,
		keys: ["/", "h", "\x1b", "x"],
	},
	{
		name: "autocomplete-symbol-trigger",
		width: 40,
		provider: true,
		keys: ["@", "a", "\t"],
	},
	{
		name: "autocomplete-tab-single-item",
		width: 40,
		provider: true,
		keys: ["@b", "\x1b", "	"],
	},
	{
		name: "autocomplete-description",
		width: 80,
		provider: true,
		keys: ["/", "h", "\x1b[B"],
	},
	{
		name: "autocomplete-no-match",
		width: 40,
		provider: true,
		keys: ["/", "z", "z"],
	},
	{
		name: "history-navigation",
		width: 30,
		history: ["first prompt", "second prompt", "third prompt"],
		keys: ["\x1b[A", "\x1b[A", "\x1b[A", "\x1b[A", "\x1b[B", "\x1b[B", "\x1b[B", "\x1b[B"],
	},
	{
		name: "history-draft-restore",
		width: 30,
		history: ["older"],
		keys: [..."draft text", "\x1b[A", "\x1b[B"],
	},
	{
		name: "history-dedup",
		width: 30,
		history: ["dup", "dup", "other"],
		keys: ["\x1b[A", "\x1b[A", "\x1b[A"],
	},
	{
		name: "wrap-cjk", sweep: true,
		width: 10,
		keys: [..."日本語のテキストです"],
	},
	{
		name: "wrap-cjk-mixed",
		width: 12,
		keys: [..."ab日本語cd"],
	},
	{
		name: "wrap-cursor-boundary", sweep: true,
		width: 10,
		initialText: "aaa bbb ccc ddd",
		keys: ["\x1b[F", "\x1b[D", "\x1b[D", "\x1b[D", "\x1b[D", "\x1b[D", "\x1b[D"],
	},
	{
		name: "wrap-wide-emoji",
		width: 8,
		initialText: "ab🙂cd🙂ef",
		keys: ["\x1b[D", "\x1b[D", "\x1b[C", "\x1b[C"],
	},
	{
		name: "paste-single-line",
		width: 30,
		keys: ["\x1b[200~pasted text\x1b[201~"],
	},
	{
		name: "paste-multiline",
		width: 30,
		keys: ["\x1b[200~line one\nline two\nline three\x1b[201~"],
	},
	{
		name: "paste-tabs-normalized",
		width: 30,
		keys: ["\x1b[200~a\tb\r\nc\x1b[201~"],
	},
	{
		name: "paste-large-marker",
		width: 30,
		keys: ["\x1b[200~" + Array.from({ length: 12 }, (_, i) => `line ${i}`).join("\n") + "\x1b[201~", ..."hi"],
	},
	{
		name: "paste-large-chars-marker",
		width: 30,
		keys: ["\x1b[200~" + "x".repeat(1001) + "\x1b[201~"],
	},
	{
		name: "paste-marker-atomic-move", sweep: true,
		width: 40,
		initialText: "",
		keys: [
			"\x1b[200~" + Array.from({ length: 12 }, (_, i) => `line ${i}`).join("\n") + "\x1b[201~",
			... "tail",
			"\x1bb",
			"\x1bb",
			"\x1bf",
			"\x1bf",
			"\x7f",
		],
	},
	{
		name: "paste-marker-renumber",
		width: 40,
		keys: [
			"\x1b[200~" + Array.from({ length: 12 }, (_, i) => `a${i}`).join("\n") + "\x1b[201~",
			... " ",
			"\x1b[200~" + Array.from({ length: 12 }, (_, i) => `b${i}`).join("\n") + "\x1b[201~",
			"\x1b[H",
			"\x1b[C",
			"\x7f",
			"\x1b[F",
			"\r",
		],
	},
	{
		name: "paste-marker-expand-submit",
		width: 30,
		keys: ["\x1b[200~" + Array.from({ length: 12 }, (_, i) => `l${i}`).join("\n") + "\x1b[201~", "\r"],
	},
	{
		name: "page-up-down",
		width: 20,
		initialText: Array.from({ length: 12 }, (_, i) => `row ${i}`).join("\n"),
		keys: ["\x1b[6~", "\x1b[6~", "\x1b[5~", "\x1b[5~"],
	},
	{
		name: "jump-forward",
		width: 30,
		initialText: "abcdefabcdef",
		keys: ["\x1d", "c", "\x1d", "c", "\x1d", "z"],
	},
	{
		name: "jump-backward",
		width: 30,
		initialText: "abcdefabcdef",
		keys: ["\x1b[F", "\x1b[93;7u", "c", "\x1b[93;7u", "c"],
	},
	{
		name: "shift-space",
		width: 20,
		keys: [..."ab", "\x1b[32;2u", ..."cd"],
	},
	{
		name: "ctrl-c-noop",
		width: 20,
		initialText: "abc",
		keys: ["\x03", "\x03"],
	},
	{
		name: "initial-text-normalized",
		width: 30,
		initialText: "a\r\nb\tc",
		keys: ["\x1b[F"],
	},
	{
		name: "padding-render",
		width: 20,
		paddingX: 2,
		initialText: "hello world padded",
		keys: ["\x1b[F", "\x1b[D"],
	},
	{
		name: "delete-word-forward",
		width: 40,
		initialText: "one two three",
		keys: ["\x1bd", "\x1bd", "\x1bd"],
	},
	{
		name: "delete-word-backward-line-start",
		width: 30,
		initialText: "ab\ncd",
		keys: ["\x1b[H", "\x17", "\x17"],
	},
	{
		name: "undo-initial-text",
		width: 30,
		initialText: "hello",
		keys: ["\x1f"],
	},
	{
		name: "tab-without-provider",
		width: 30,
		keys: [..."ab", "\t", ..."c"],
	},
	{
		name: "yank-empty-kill-ring",
		width: 30,
		keys: ["\x19", "\x1by"],
	},
	{
		name: "typing-undo-interleaved",
		width: 30,
		keys: [..."abc", "\x1f", ..."de", "\x1f", "\x1f"],
	},
];

const WRAP_CASES = [
	{ line: "aaa bbb ccc ddd", width: 10 },
	{ line: "aaa bbb ccc ddd", width: 4 },
	{ line: "abcdefghij", width: 3 },
	{ line: "日本語のテキスト", width: 7 },
	{ line: "a  b   c", width: 4 },
	{ line: "trailing spaces   ", width: 8 },
	{ line: "word longer than width", width: 5 },
	{ line: "🙂🙂🙂🙂", width: 3 },
	{ line: "", width: 10 },
	{ line: "abc", width: 0 },
];

const MOUSE_CASES = [
	{ name: "click-start", width: 30, initialText: "hello world", click: { x: 0, y: 1 } },
	{ name: "click-middle", width: 30, initialText: "hello world", click: { x: 5, y: 1 } },
	{ name: "click-end", width: 30, initialText: "hello world", click: { x: 11, y: 1 } },
	{ name: "click-second-line", width: 30, initialText: "first\nsecond line", click: { x: 3, y: 2 } },
	{ name: "click-wrapped-line", width: 10, initialText: "aaa bbb ccc ddd", click: { x: 4, y: 2 } },
	{ name: "click-outside", width: 30, initialText: "hi", click: { x: 2, y: 5 } },
	{ name: "click-autocomplete-first", width: 40, provider: true, keys: ["/"], click: { x: 4, y: 3 } },
	{ name: "click-autocomplete-second", width: 40, provider: true, keys: ["/"], click: { x: 4, y: 4 } },
];

function wrapCase(testCase) {
	const chunks = wordWrapLine(testCase.line, testCase.width);
	return {
		line: testCase.line,
		width: testCase.width,
		chunks: chunks.map((chunk) => ({
			text: chunk.text,
			start: Buffer.byteLength(testCase.line.slice(0, chunk.startIndex), "utf8"),
			end: Buffer.byteLength(testCase.line.slice(0, chunk.endIndex), "utf8"),
		})),
	};
}

/** Scripts rerun at several widths to exercise wrapping and the viewport. */
const SWEEP_WIDTHS = [8, 10, 12, 16, 20, 24, 30, 40, 80];

export async function generate() {
	const expanded = [];
	for (const script of SCRIPTS) {
		if (!script.sweep) {
			expanded.push(script);
			continue;
		}
		for (const width of SWEEP_WIDTHS) {
			expanded.push({ ...script, name: `${script.name}@${width}`, width });
		}
	}

	const scripts = [];
	for (const script of expanded) {
		const editor = new Editor(makeTui(), theme, {
			paddingX: script.paddingX ?? 0,
			autocompleteMaxVisible: 5,
		});
		editor.focused = !script.unfocused;
		const submitted = [];
		const changes = [];
		editor.onSubmit = (value) => submitted.push(value);
		editor.onChange = (value) => changes.push(value);
		if (script.provider) editor.setAutocompleteProvider(commandProvider());
		if (script.history) for (const entry of script.history) editor.addToHistory(entry);
		if (script.initialText !== undefined) editor.setText(script.initialText);
		// Programmatic setup is not part of the script; start recording from a clean baseline.
		submitted.length = 0;
		changes.length = 0;

		const steps = [{ keys: "", ...state(editor, script.width) }];
		for (const keys of script.keys) {
			editor.handleInput(keys);
			// Autocomplete requests settle on microtasks; symbol triggers are additionally debounced
			// by 20 ms, so provider scripts wait past that. Only the settled state is recorded.
			await new Promise((resolve) => setTimeout(resolve, script.provider ? 30 : 0));
			steps.push({ keys, ...state(editor, script.width) });
		}
		scripts.push({
			name: script.name,
			width: script.width,
			paddingX: script.paddingX ?? 0,
			provider: Boolean(script.provider),
			focused: !script.unfocused,
			initialText: script.initialText ?? null,
			history: script.history ?? [],
			steps,
			submitted,
			changes,
		});
	}

	const mouse = [];
	for (const testCase of MOUSE_CASES) {
		const editor = new Editor(makeTui(), theme);
		editor.focused = true;
		if (testCase.provider) editor.setAutocompleteProvider(commandProvider());
		if (testCase.initialText !== undefined) editor.setText(testCase.initialText);
		for (const keys of testCase.keys ?? []) {
			editor.handleInput(keys);
			await new Promise((resolve) => setTimeout(resolve, 30));
		}
		const before = state(editor, testCase.width);
		const result = editor.handleMouse({
			type: "click",
			button: "left",
			x: testCase.click.x,
			y: testCase.click.y,
			screenX: testCase.click.x,
			screenY: testCase.click.y,
			width: testCase.width,
			height: 24,
		});
		mouse.push({
			name: testCase.name,
			width: testCase.width,
			initialText: testCase.initialText ?? null,
			provider: Boolean(testCase.provider),
			keys: testCase.keys ?? [],
			click: testCase.click,
			handled: Boolean(result?.handled),
			// A click that lands on the editor's own rows, or in its dropdown, focuses it. Recording
			// this is what keeps the port's `MouseResult.focus` honest: `handled` alone cannot tell
			// `{handled: true}` from `{handled: true, focus: true}`.
			focus: result?.focus === true,
			before,
			after: state(editor, testCase.width),
		});
	}

	return {
		scripts,
		mouse,
		wrap: WRAP_CASES.map(wrapCase),
	};
}

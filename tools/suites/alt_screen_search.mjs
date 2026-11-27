// Golden values for the alt-screen transcript search matcher.
//
// The match finder and its index are pure: they take rendered rows as strings and a query, and
// return row/column segments. That is exactly what the Rust port exposes, so the whole matcher can
// be driven here without a renderer or a layout frame.
//
// The index's cache decisions are recorded as a script of searches, so the port's "changed" answer
// is compared against the original's rather than inferred.

import {
	AltScreenSearchComponent,
	AltScreenSearchIndex,
	findAltScreenSearchMatches,
	getAltScreenSearchMatchKey,
} from "/home/malachi/pi/packages/tui/src/alt-screen-search.ts";
import { TuiAltScreen } from "/home/malachi/pi/packages/tui/src/tui-alt-screen.ts";

/** A terminal that records nothing: `refreshSearch` only reads the scroll view's state. */
class RecordingTerminal {
	columns = 80;
	rows = 24;
	kittyProtocolActive = false;
	write() {}
	start() {}
	stop() {}
	moveBy() {}
	hideCursor() {}
	showCursor() {}
	clearLine() {}
	clearFromCursor() {}
	clearScreen() {}
	setTitle() {}
	setProgress() {}
	setProgramStatus() {}
}

/** Rows as a renderer would produce them: plain, styled, hyperlinked, wide, tabbed. */
const ROWS = [
	"hello world",
	"",
	"   leading spaces",
	"trailing spaces   ",
	"one\ttab",
	"\x1b[31mred\x1b[39m and \x1b[1mbold\x1b[22m",
	"\x1b]8;;https://example.com\x07link text\x1b]8;;\x07 and more",
	"日本語 テスト",
	"日本語のテキスト と English",
	"Straße STRAẞE",
	"Kelvin \u212a long-s \u017f dotless \u0131",
	"ΣΑΣ σας Σ",
	"a.b*c?d [x] (y) + z",
	"aaaa ababab abcabc",
	"\u00a0non-breaking\u3000space",
	"e\u0301tude combining",
	"emoji 👨‍👩‍👧 family",
	"\x1b[2mdim\x1b[22m \x1b[3mitalic\x1b[23m",
	"foo   bar    baz",
	"UPPER lower MiXeD",
];

const QUERIES = [
	"",
	" ",
	"  ",
	"hello",
	"HELLO",
	"hello world",
	"hello  world",
	"world",
	"xyz",
	"a",
	"aa",
	"aaa",
	"ab",
	"aba",
	"abc",
	"red",
	"bold",
	"and bold",
	"link",
	"link text and",
	"more",
	"日本",
	"語",
	"テスト",
	"スト",
	"日本語",
	"English",
	"straße",
	"STRAẞE",
	"strasse",
	"\u212a",
	"k",
	"\u017f",
	"s",
	"\u0131",
	"i",
	"σα",
	"ΣΑ",
	"a.b",
	"a.b*c",
	"[x]",
	"(y)",
	"+",
	"e\u0301",
	"\u00a0",
	"foo bar",
	"foo   bar",
	"leading",
	"spaces",
	"trailing spaces",
	"one tab",
	"one\ttab",
	"dim",
	"italic",
	"dim italic",
	"family",
	"👨‍👩‍👧",
];

export async function generate() {
	/** Every query against every row set: all rows, and each row on its own. */
	const cases = [];
	const corpora = [ROWS, ...ROWS.map((row) => [row])];
	for (const lines of corpora) {
		for (const query of QUERIES) {
			const matches = findAltScreenSearchMatches(lines, query);
			cases.push({
				lines,
				query,
				matches,
				keys: matches.map(getAltScreenSearchMatchKey),
			});
		}
	}

	/** Multi-row windows: a match has to map across the row join. */
	const windows = [
		["alpha", "beta"],
		["alpha", "", "beta"],
		["one two", "three four"],
		["\x1b[32mfirst\x1b[39m", "\x1b[33msecond\x1b[39m"],
		["日本語", "テスト"],
	];
	const windowCases = [];
	for (const lines of windows) {
		for (const query of ["alpha beta", "alpha  beta", "one two three", "first second", "語 テスト"]) {
			const matches = findAltScreenSearchMatches(lines, query);
			windowCases.push({ lines, query, matches, keys: matches.map(getAltScreenSearchMatchKey) });
		}
	}

	/**
	 * Index caching: replay a script and record what each search reported.
	 *
	 * `changed` is the original's decision, so the port's cache has to agree exactly rather than
	 * merely produce the same matches.
	 */
	const index = new AltScreenSearchIndex();
	const script = [
		{ lines: ["hello world"], query: "world" },
		{ lines: ["hello world"], query: "world" },
		{ lines: ["hello world"], query: "hello" },
		{ lines: ["hello world"], query: "hello" },
		{ lines: ["hello there"], query: "hello" },
		{ lines: ["hello there", "more"], query: "hello" },
		{ lines: ["hello there", "more"], query: "hello" },
		{ lines: ["hello there", "more"], query: "" },
		{ lines: ["hello there", "more"], query: "   " },
		{ lines: [], query: "x" },
		{ lines: [], query: "x" },
	];
	const cached = script.map(({ lines, query }) => {
		const result = index.search(lines, query);
		return {
			lines,
			query,
			changed: result.changed,
			matches: result.matches,
		};
	});

	/**
	 * The search box's own render: the query line, the result count and the navigation buttons at
	 * every width where the buttons change shape, plus the button hit boxes the mouse handler uses.
	 */
	const component = [];
	const widths = [1, 2, 3, 6, 8, 10, 12, 16, 20, 24, 30, 40, 60, 80];
	for (const width of widths) {
		const empty = new AltScreenSearchComponent(() => {});
		component.push({ width, query: "", resultIndex: -1, resultCount: 0, focused: false, lines: empty.render(width) });

		const typing = new AltScreenSearchComponent(() => {});
		typing.handleInput("fox");
		typing.setResult(-1, 0);
		component.push({ width, query: "fox", resultIndex: -1, resultCount: 0, focused: false, lines: typing.render(width) });

		const matches = new AltScreenSearchComponent(() => {});
		matches.handleInput("e");
		matches.setResult(1, 4);
		component.push({ width, query: "e", resultIndex: 1, resultCount: 4, focused: false, lines: matches.render(width) });

		const hovered = new AltScreenSearchComponent(() => {}, (text, hover) => (hover ? `{${text}}` : text));
		hovered.render(width);
		hovered.setHoveredNavigationDirection(-1);
		component.push({ width, query: "", resultIndex: -1, resultCount: 0, focused: false, hovered: -1, lines: hovered.render(width) });

		const hoveredNext = new AltScreenSearchComponent(() => {}, (text, hover) => (hover ? `{${text}}` : text));
		hoveredNext.render(width);
		hoveredNext.setHoveredNavigationDirection(1);
		component.push({ width, query: "", resultIndex: -1, resultCount: 0, focused: false, hovered: 1, lines: hoveredNext.render(width) });

		const focused = new AltScreenSearchComponent(() => {});
		focused.focused = true;
		component.push({ width, query: "", resultIndex: -1, resultCount: 0, focused: true, lines: focused.render(width) });
	}

	/** The hit boxes the render records, so the mouse handler's answer is compared too. */
	const hitBoxes = [];
	for (const width of widths) {
		const rendered = new AltScreenSearchComponent(() => {});
		rendered.render(width);
		hitBoxes.push({
			width,
			directions: [0, 1, 2, 3].map((row) =>
				[-1, 0, 1, 2, 3, 5, 8, 11, 16, 20, 24, 30, 40].map((col) => rendered.getNavigationDirectionAt(row, col) ?? null),
			),
		});
	}

/**
	 * Navigation and scroll-to-match, driven through the real renderer.
	 *
	 * `refreshSearch` is where selection, reveal and the wrap-around live, and it reads a layout
	 * frame. A minimal frame with the implicit scroll view as the only box is enough to drive it:
	 * the port keeps the same arithmetic in `select_alt_screen_search_match` and
	 * `reveal_alt_screen_search_match`, so recording the selection, the match key and the resulting
	 * scroll offset here compares both halves against the original.
	 */
	const navigation = [];
	const farLines = ["alpha", ...Array(50).fill("x"), "alpha tail", ...Array(50).fill("y"), "alpha end"];
	const shortLines = ["alpha", "beta", "gamma alpha", "delta", "alpha again"];
	const scenarios = [
		{ lines: shortLines, query: "alpha", mode: "query", selectedIndex: -1, anchorRow: 0 },
		{ lines: shortLines, query: "alpha", mode: "query", selectedIndex: -1, anchorRow: 2 },
		{ lines: shortLines, query: "alpha", mode: "query", selectedIndex: -1, anchorRow: 99 },
		{ lines: shortLines, query: "alpha", mode: "next", selectedIndex: -1, anchorRow: 0 },
		{ lines: shortLines, query: "alpha", mode: "next", selectedIndex: 0, anchorRow: 0 },
		{ lines: shortLines, query: "alpha", mode: "previous", selectedIndex: 0, anchorRow: 0 },
		{ lines: shortLines, query: "alpha", mode: "previous", selectedIndex: -1, anchorRow: 0 },
		{ lines: shortLines, query: "alpha", mode: "retain", selectedIndex: 1, anchorRow: 0 },
		{ lines: shortLines, query: "zzz", mode: "query", selectedIndex: -1, anchorRow: 0 },
		{ lines: farLines, query: "alpha", mode: "query", selectedIndex: -1, anchorRow: 0, viewportHeight: 10 },
		{ lines: farLines, query: "alpha", mode: "next", selectedIndex: 0, anchorRow: 0, viewportHeight: 10 },
		{ lines: farLines, query: "alpha", mode: "next", selectedIndex: 1, anchorRow: 0, viewportHeight: 10 },
		{ lines: farLines, query: "alpha", mode: "previous", selectedIndex: 0, anchorRow: 0, viewportHeight: 10 },
		{ lines: farLines, query: "alpha", mode: "query", selectedIndex: -1, anchorRow: 60, viewportHeight: 10 },
		{ lines: farLines, query: "alpha", mode: "query", selectedIndex: -1, anchorRow: 40, viewportHeight: 30 },
		{ lines: farLines, query: "alpha", mode: "next", selectedIndex: -1, anchorRow: 0, viewportHeight: 1 },
		{ lines: farLines, query: "alpha", mode: "next", selectedIndex: 1, anchorRow: 0, viewportHeight: 10, scrollTop: 51 },
		// A corpus change recovers the selection by key.
		{ lines: farLines, query: "alpha", mode: "retain", selectedIndex: 9, anchorRow: 0, selectedKey: "51:0:51:5", viewportHeight: 10 },
		{ lines: farLines, query: "alpha", mode: "retain", selectedIndex: 9, anchorRow: 0, selectedKey: "nope", viewportHeight: 10 },
	];
	for (const scenario of scenarios) {
		const viewportHeight = scenario.viewportHeight ?? 20;
		const tui = new TuiAltScreen(new RecordingTerminal());
		const scrollView = tui.implicitScrollView;
		scrollView.updateLayout(scenario.lines.length, viewportHeight);
		if (scenario.scrollTop !== undefined) scrollView.scrollTo(scenario.scrollTop, { disableFollow: true });
		tui.activeSearch = {
			component: new AltScreenSearchComponent(() => {}),
			index: new AltScreenSearchIndex(),
			query: scenario.query,
			matches: [],
			selectedIndex: scenario.selectedIndex,
			selectedKey: scenario.selectedKey,
			anchorRow: scenario.anchorRow,
			selectionMode: scenario.mode,
		};
		const scrollTopBefore = scrollView.scrollTop;
		const box = {
			scrollView,
			scrollContentLines: scenario.lines,
			rect: { x: 0, y: 0, width: 80, height: viewportHeight },
			clip: { x: 0, y: 0, width: 80, height: viewportHeight },
			children: [],
		};
		const frame = { root: box, primaryScrollView: scrollView, width: 80, height: viewportHeight, lines: [], renderCache: new Map() };
		const revealed = tui.refreshSearch(frame);
		const search = tui.activeSearch;
		navigation.push({
			lines: scenario.lines,
			query: scenario.query,
			mode: scenario.mode,
			selectedIndex: scenario.selectedIndex,
			anchorRow: scenario.anchorRow,
			selectedKey: scenario.selectedKey ?? null,
			viewportHeight,
			scrollTopBefore,
			index: search.selectedIndex,
			key: search.selectedKey ?? null,
			count: search.matches.length,
			revealed,
			scrollTopAfter: scrollView.scrollTop,
		});
	}

	return { cases, windows: windowCases, cached, component, hitBoxes, navigation };
}

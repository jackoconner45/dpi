// Golden values for the interactive components: Input, SelectList, SettingsList, Loader,
// CancellableLoader, ScrollView and AltScreenFlash.
//
// Every line here is produced by the real components in packages/tui/src. Theme callbacks are plain
// deterministic SGR painters and match the Rust test's painters byte for byte, so a difference in
// styling shows up as a difference in the fixture.
//
// Note on private state: Node runs the TypeScript sources directly, so a component's `private`
// fields exist at runtime. Loader frames are advanced by assigning `currentFrame` and calling
// `updateDisplay` rather than by waiting on a real interval, which keeps the fixture deterministic
// and also stops the constructor's interval from holding the process open.

const ROOT = "/home/malachi/pi/packages/tui/src/components";
const { Input } = await import(`${ROOT}/input.ts`);
const { SelectList } = await import(`${ROOT}/select-list.ts`);
const { SettingsList } = await import(`${ROOT}/settings-list.ts`);
const { Loader } = await import(`${ROOT}/loader.ts`);
const { CancellableLoader } = await import(`${ROOT}/cancellable-loader.ts`);
const { ScrollView } = await import(`${ROOT}/scroll-view.ts`);
const { AltScreenFlashContainer } = await import(`${ROOT}/alt-screen-flash.ts`);
const { Text } = await import(`${ROOT}/text.ts`);
const { Box } = await import(`${ROOT}/box.ts`);

/** `\x1b[<open>m<text>\x1b[<close>m`; the Rust test builds the same painter. */
const paint = (open, close) => (text) => `\x1b[${open}m${text}\x1b[${close}m`;

const red = paint(31, 39);
const green = paint(32, 39);
const yellow = paint(33, 39);
const magenta = paint(35, 39);
const cyan = paint(36, 39);
const grey = paint(90, 39);
const bold = paint(1, 22);

const identity = (text) => text;

const selectTheme = {
	selectedPrefix: cyan,
	selectedText: cyan,
	description: grey,
	scrollInfo: yellow,
	noMatch: red,
};

const settingsTheme = {
	label: (text, selected) => (selected ? bold(red(text)) : red(text)),
	value: (text, selected) => (selected ? bold(green(text)) : green(text)),
	description: grey,
	cursor: "› ",
	hint: magenta,
};

const noop = () => {};

/** Render a component at each width in a case. */
const renderAt = (component, widths) => widths.map((width) => component.render(width));

function inputCases() {
	const cases = [];

	const simple = (options, inputs, widths, focused = true) => {
		const input = new Input(options);
		input.focused = focused;
		for (const data of inputs) input.handleInput(data);
		cases.push({
			prompt: options.prompt ?? "> ",
			placeholder: options.placeholder ?? "",
			focused,
			inputs,
			widths,
			renders: renderAt(input, widths),
		});
	};

	simple({}, [], [4, 8, 20]);
	simple({ placeholder: "Type here" }, [], [4, 10, 20]);
	simple({ placeholder: "Type here" }, [], [6, 20], false);
	simple({ prompt: "› " }, ["hello world"], [8, 12, 20]);
	simple({}, ["hello world", "\x1b[D", "\x1b[D", "\x1b[D"], [8, 20]);
	simple({}, ["the quick brown fox jumps over"], [8, 12, 20]);
	simple({}, ["the quick brown fox jumps over", "\x1b[D".repeat(12)], [8, 20]);
	simple({}, ["日本語テキスト"], [6, 10, 20]);
	simple({}, ["a😀b", "\x1b[D"], [4, 8, 20]);
	simple({}, ["hello world", "\x17", "there", "\x19"], [12, 30]);
	simple({}, ["hello world", "\x0b", "\x19"], [12, 30]);
	simple({}, ["hello", " world", "\x1f", "\x1f"], [12, 30]);
	simple({}, ["\x1b[200~line1\r\nline2\tx\x1b[201~"], [10, 30]);
	simple({}, ["café", "\x7f"], [10, 20]);
	simple({}, ["abcdef", "\x1b[H", "\x1b[F"], [10]);
	simple({}, ["one two three", "\x1bb", "\x1bf"], [10, 20]);
	simple({}, ["x", "\x1b[3~"], [10]);
	simple({}, ["abc def", "\x1b[1;5D"], [10]); // ctrl+left, a word movement
	return cases;
}

function selectCases() {
	const cases = [];

	const run = (items, maxVisible, layout, filter, selectedIndex, inputs, widths) => {
		// A function-valued option is dropped by JSON, so record only that it was used.
		const fixtureLayout = { ...(layout ?? {}) };
		if (fixtureLayout.truncatePrimary) {
			delete fixtureLayout.truncatePrimary;
			fixtureLayout.customTruncate = true;
		}
		// Each case gets its own objects: the component keeps the array it is given, and later cases
		// must not observe earlier ones' state.
		const initialItems = structuredClone(items);
		items = structuredClone(items);
		const list = new SelectList(items, maxVisible, selectTheme, layout ?? {});
		if (filter !== null) list.setFilter(filter);
		if (selectedIndex !== null) list.setSelectedIndex(selectedIndex);
		for (const data of inputs) list.handleInput(data);
		cases.push({
			items: initialItems,
			maxVisible,
			layout: fixtureLayout,
			filter,
			selectedIndex,
			inputs,
			widths,
			renders: renderAt(list, widths),
		});
	};

	const items = [
		{ value: "alpha", label: "Alpha", description: "First letter" },
		{ value: "beta", label: "Beta", description: "Second letter" },
		{ value: "gamma", label: "Gamma", description: "Third letter" },
		{ value: "delta", label: "Delta", description: "Fourth letter" },
		{ value: "epsilon", label: "Epsilon", description: "Fifth letter" },
	];

	run(items, 3, null, null, null, [], [20, 45, 80]);
	run(items, 3, null, null, 1, ["\x1b[B"], [20, 45, 80]);
	run(items, 5, null, null, 4, ["\x1b[A"], [45]);
	run(items, 2, null, null, 3, [], [45, 80]);
	run(items, 2, null, null, 3, ["\x1b[6~", "\x1b[5~"], [45]);
	run(items, 3, null, "be", null, [], [45, 80]);
	run(items, 3, null, "zzz", null, [], [45]);
	run(items, 3, null, null, 0, [], [40, 41, 60]);

	const long = [
		{
			value: "a-very-long-value-that-exceeds-the-default-column",
			label: "A very long label that will be truncated somewhere",
			description: "A description that is fairly long and will also be truncated at narrow widths",
		},
		{ value: "short", label: "Short", description: "Brief" },
		{ value: "no-desc", label: "No description here" },
	];
	run(long, 3, null, null, 0, [], [30, 60, 100]);
	run(long, 3, { minPrimaryColumnWidth: 20, maxPrimaryColumnWidth: 24 }, null, 1, [], [60]);
	run(
		long,
		3,
		{ truncatePrimary: (context) => `${context.text.toUpperCase()}${context.isSelected ? "!" : ""}` },
		null,
		0,
		[],
		[60],
	);

	return cases;
}

function settingsCases() {
	const cases = [];

	const run = (items, maxVisible, options, inputs, widths) => {
		// The component mutates its items while cycling values, so each case needs its own copy and
		// the fixture records the state the case started from.
		const initialItems = structuredClone(items);
		items = structuredClone(items);
		const list = new SettingsList(items, maxVisible, settingsTheme, noop, noop, options ?? {});
		for (const data of inputs) list.handleInput(data);
		cases.push({
			items: initialItems,
			maxVisible,
			enableSearch: Boolean(options?.enableSearch),
			inputs,
			widths,
			renders: renderAt(list, widths),
		});
	};

	const items = [
		{
			id: "theme",
			label: "Theme",
			currentValue: "dark",
			values: ["dark", "light", "auto"],
			description: "Colour theme used by the interface.",
		},
		{
			id: "model",
			label: "Model",
			currentValue: "sonnet",
			values: ["sonnet", "opus"],
			description: "Model used for new conversations.",
		},
		{ id: "verbose", label: "Verbose output", currentValue: "off", values: ["off", "on"] },
		{
			id: "a-very-long-setting-label-that-needs-alignment",
			label: "A very long setting label that needs alignment",
			currentValue: "a long current value that will be truncated",
			values: ["a long current value that will be truncated", "x"],
		},
	];

	run(items, 3, null, [], [20, 50, 80]);
	run(items, 3, null, ["\x1b[B"], [50]);
	run(items, 3, null, ["\x1b[B", " "], [50]);
	run(items, 3, null, ["\x1b[B", "\r", "\r"], [50]);
	run(items, 4, null, ["\x1b[B"], [8]);
	run([], 3, null, [], [30]);
	run(items, 3, { enableSearch: true }, [], [30, 60]);
	run(items, 3, { enableSearch: true }, ["\x1b[B", "mo"], [60]);
	run(items, 3, { enableSearch: true }, ["zz", " "], [60]);
	run(items, 2, null, ["\x1b[B", "\x1b[6~"], [50]);
	return cases;
}

function loaderCases() {
	const cases = [];
	const ui = { requestRender: noop };

	const run = (message, frames, intervalMs, frameIndex, widths) => {
		// Passing no indicator at all keeps the default frames coloured; passing an indicator makes
		// the frames verbatim, so the distinction is part of the fixture.
		const indicator =
			frames === null && intervalMs === null
				? undefined
				: { frames: frames ?? undefined, intervalMs: intervalMs ?? undefined };
		const loader = new Loader(ui, cyan, grey, message, indicator);
		// The constructor starts an interval; stop it and set the frame directly so the output does
		// not depend on wall-clock time.
		loader.stop();
		loader.currentFrame = frameIndex;
		loader.updateDisplay();
		const interval = intervalMs && intervalMs > 0 ? intervalMs : 80;
		cases.push({
			message,
			frames: frames ?? null,
			intervalMs: interval ?? null,
			verbatim: indicator !== undefined,
			frameIndex,
			widths,
			renders: renderAt(loader, widths),
		});
		loader.stop();
		const cancellable = new CancellableLoader(ui, cyan, grey, message);
		cancellable.stop();
		cancellable.currentFrame = frameIndex;
		cancellable.updateDisplay();
		cases.push({
			message,
			frames: null,
			intervalMs: null,
			verbatim: false,
			frameIndex: frameIndex % 10,
			widths,
			renders: renderAt(cancellable, widths),
			cancellable: true,
		});
		cancellable.dispose();
	};

	run("Loading...", null, null, 0, [10, 30]);
	run("Loading...", null, null, 3, [10, 30]);
	run("Working on it", null, 40, 7, [20]);
	run("Custom", ["a", "b", "c"], 100, 2, [10, 20]);
	run("No frames", [], null, 0, [20]);
	run("Loading...", ["only"], null, 0, [20]);
	return cases;
}

function scrollCases() {
	const renders = [];
	const childOf = (lines) => new Text(lines.join("\n"), 0, 0);

	for (const scrollbar of ["hidden", "always"]) {
		const lines = ["alpha", "bravo", "charlie", "delta"];
		const view = new ScrollView(childOf(lines), { scrollbar });
		view.updateLayout(4, 4, noop);
		renders.push({
			childLines: lines,
			fill: false,
			scrollbar,
			widths: [8, 20],
			renders: renderAt(view, [8, 20]),
		});

		// A child that fills exactly the width it is given makes the scrollbar column visible in the
		// output, which a padding `Text` would hide.
		const fill = { render: (width) => ["x".repeat(width)], invalidate: noop };
		const filled = new ScrollView(fill, { scrollbar });
		filled.updateLayout(1, 1, noop);
		renders.push({
			childLines: [],
			fill: true,
			scrollbar,
			widths: [8, 20],
			renders: renderAt(filled, [8, 20]),
		});
	}

	const traces = [];
	const runTrace = (options, ops) => {
		const view = new ScrollView(childOf(["a", "b", "c"]), options);
		view.updateLayout(0, 10, noop);
		const states = [];
		for (const op of ops) {
			let returned = null;
			switch (op.op) {
				case "layout":
					view.updateLayout(op.content, op.viewport, noop);
					break;
				case "scrollTo":
					view.scrollTo(op.value, { disableFollow: Boolean(op.disableFollow) });
					break;
				case "scrollBy":
					returned = view.scrollBy(op.value);
					break;
				case "scrollToStart":
					view.scrollToStart();
					break;
				case "scrollToEnd":
					view.scrollToEnd();
					break;
				case "setScrollbar":
					view.setScrollbar(op.value);
					break;
				case "setScrollbarActive":
					view.setScrollbarActive(op.active);
					break;
			}
			states.push({
				scrollTop: view.scrollTop,
				followingEnd: view.isFollowingEnd,
				viewportHeight: view.viewportHeight,
				scrollbarVisible: view.isScrollbarVisible,
				scrollbarActive: view.isScrollbarActive,
				returned,
			});
		}
		traces.push({ options, ops, states });
	};

	runTrace({}, [
		{ op: "layout", content: 100, viewport: 10 },
		{ op: "scrollTo", value: 25 },
		{ op: "scrollBy", value: 10 },
		{ op: "scrollBy", value: -100 },
		{ op: "scrollTo", value: 500 },
		{ op: "scrollToStart" },
		{ op: "scrollToEnd" },
	]);
	runTrace({ follow: "end" }, [
		{ op: "layout", content: 50, viewport: 10 },
		{ op: "scrollBy", value: -5 },
		{ op: "layout", content: 60, viewport: 10 },
		{ op: "scrollToEnd" },
		{ op: "scrollTo", value: 0, disableFollow: true },
		{ op: "scrollTo", value: 50, disableFollow: true },
	]);
	runTrace({ scrollbar: "auto", scrollbarHideDelayMs: 500 }, [
		{ op: "layout", content: 100, viewport: 10 },
		{ op: "scrollBy", value: 3 },
		{ op: "setScrollbarActive", active: true },
		{ op: "setScrollbar", value: "hidden" },
		{ op: "setScrollbar", value: "auto" },
		{ op: "layout", content: 5, viewport: 10 },
	]);
	runTrace({ overscroll: "contain", primary: true }, [
		{ op: "layout", content: 3, viewport: 10 },
		{ op: "scrollTo", value: 5 },
		{ op: "scrollTo", value: -5 },
	]);

	return { renders, traces };
}

function flashCases() {
	const cases = [];
	const run = (messages, width) => {
		const flash = new AltScreenFlashContainer(noop);
		for (const message of messages) flash.flash(message, 1000);
		cases.push({ messages, widths: [width], renders: [flash.render(width)] });
		flash.dispose();
	};

	run([], 20);
	run(["Saved"], 20);
	run(["Saved", "Copied to clipboard"], 20);
	run(["A message longer than the width"], 12);
	run(["one", "two"], 4);
	return cases;
}

function boxCases() {
	const cases = [];
	const record = (label, build) => {
		const box = build();
		cases.push({ label, width: box.width, renders: box.renders });
	};

	// A childless box paints nothing: no padding rows, no background.
	record("empty with padding", () => {
		const box = new Box(1, 2);
		return { width: 10, renders: [box.render(10)] };
	});

	// A child that changes between frames must repaint: the cache is keyed on the child lines.
	record("child text change repaints", () => {
		const box = new Box(1, 1);
		const text = new Text("hello");
		box.addChild(text);
		const first = box.render(10);
		text.setText("bye");
		return { width: 10, renders: [first, box.render(10)] };
	});

	// Swapping the painter after construction must repaint: `setBgFn` does not invalidate, so the
	// sample comparison is the only thing that catches it.
	record("background painter swap repaints", () => {
		const box = new Box(0, 0, red);
		box.addChild(new Text("x"));
		const first = box.render(4);
		box.setBgFn(green);
		return { width: 4, renders: [first, box.render(4)] };
	});

	// Same painter, same content: the second frame must be byte-identical.
	record("stable frame with background", () => {
		const box = new Box(1, 1, cyan);
		box.addChild(new Text("stable"));
		const first = box.render(12);
		return { width: 12, renders: [first, box.render(12)] };
	});

	// Padding at 0, 1 and 2 columns, and a width narrower than the padding.
	for (const padding of [0, 1, 2]) {
		record(`padding ${padding}`, () => {
			const box = new Box(padding, padding);
			box.addChild(new Text("ab"));
			return { width: 8, renders: [box.render(8)] };
		});
	}

	// A width smaller than the horizontal padding: `Math.max(1, ...)` keeps at least one column.
	record("width below padding", () => {
		const box = new Box(3, 0);
		box.addChild(new Text("abcdef"));
		return { width: 4, renders: [box.render(4)] };
	});

	// Two children stack in order, and a removed child disappears.
	record("two children then a removal", () => {
		const box = new Box(1, 0);
		const first = new Text("one");
		const second = new Text("two");
		box.addChild(first);
		box.addChild(second);
		const withBoth = box.render(8);
		box.removeChild(first);
		return { width: 8, renders: [withBoth, box.render(8)] };
	});

	return cases;
}

export async function generate() {
	return {
		styles: { red: 31, green: 32, cyan: 36, grey: 90, bold: 1 },
		input: inputCases(),
		selectList: selectCases(),
		settingsList: settingsCases(),
		loader: loaderCases(),
		scrollView: scrollCases(),
		altScreenFlash: flashCases(),
		box: boxCases(),
	};
}

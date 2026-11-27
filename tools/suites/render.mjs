// Golden values for the render loop: the exact byte stream each renderer writes.
//
// This is the end-to-end oracle. A scenario builds a component tree, drives a scripted sequence of
// frames, resizes and input, and records every byte the renderer writes. The Rust test replays the
// same scenario and compares the streams.
//
// The renderer is driven deterministically: `renderNow()` forces a frame synchronously, so no timer
// or microtask ordering is involved. That is what makes this comparison meaningful rather than
// flaky.

import { Text } from "/home/malachi/pi/packages/tui/src/components/text.ts";
import { Spacer } from "/home/malachi/pi/packages/tui/src/components/spacer.ts";
import { TruncatedText } from "/home/malachi/pi/packages/tui/src/components/truncated-text.ts";
import { ScrollView } from "/home/malachi/pi/packages/tui/src/components/scroll-view.ts";
import { VStack } from "/home/malachi/pi/packages/tui/src/components/v-stack.ts";
import {
	registerKittyImageMetadata,
	resetCapabilitiesCache,
	setCapabilities,
} from "/home/malachi/pi/packages/tui/src/terminal-image.ts";
import { TuiMainScreen } from "/home/malachi/pi/packages/tui/src/tui-main-screen.ts";
import { TuiAltScreen } from "/home/malachi/pi/packages/tui/src/tui-alt-screen.ts";
import { Container, CURSOR_MARKER, renderFakeCursor } from "/home/malachi/pi/packages/tui/src/tui.ts";

/** A terminal that records everything written and never touches a real tty. */
class RecordingTerminal {
	writes = [];
	columns = 40;
	rows = 12;
	kittyProtocolActive = false;
	modifyOtherKeysActive = false;
	onInput = undefined;
	onResize = undefined;

	start(onInput, onResize) {
		this.onInput = onInput;
		this.onResize = onResize;
	}
	stop() {}
	async drainInput() {}
	write(data) {
		this.writes.push(data);
	}
	moveBy(lines) {
		if (lines > 0) this.write(`\x1b[${lines}B`);
		else if (lines < 0) this.write(`\x1b[${-lines}A`);
	}
	hideCursor() {
		this.write("\x1b[?25l");
	}
	showCursor() {
		this.write("\x1b[?25h");
	}
	clearLine() {
		this.write("\x1b[2K");
	}
	clearFromCursor() {
		this.write("\x1b[J");
	}
	clearScreen() {
		this.write("\x1b[2J\x1b[H");
	}
	setTitle(title) {
		this.write(`\x1b]0;${title}\x07`);
	}
	setProgress(active) {
		this.write(active ? "\x1b]9;4;3\x07" : "\x1b]9;4;0\x07");
	}
	setProgramStatus() {}
	restoreOnExit() {}
	resize(columns, rows) {
		this.columns = columns;
		this.rows = rows;
		this.onResize?.();
	}
	sendInput(data) {
		this.onInput?.(data);
	}
	buffer() {
		return this.writes.join("");
	}
}

/** A component that renders whatever lines it is told to. */
class Static {
	lines;
	focused = false;

	constructor(lines) {
		this.lines = lines;
	}
	render() {
		return this.lines;
	}
	invalidate() {}
}

/**
 * A component whose text changes each frame, so a scenario can exercise differential repaint,
 * growth, shrinking, and single-line updates.
 */
class Changing extends Static {
	handleInput(data) {
		this.lines = [`typed: ${data}`];
	}
}

function env() {
	return {
		colorFgBg: {
			text: "\x1b[38;5;240m",
			reset: "\x1b[0m",
		},
	};
}

/** Build the fixed component tree used by the first-frame scenarios. */
function buildSimpleTree() {
	const root = new Container();
	root.addChild(new Text("Welcome to the test", 1, 1));
	root.addChild(new Text("A second paragraph that is long enough to wrap at narrow widths", 1, 0));
	root.addChild(new Spacer(1));
	root.addChild(new TruncatedText("this line is definitely much too long for a narrow terminal", 1, 0));
	return root;
}

function buildStyledTree() {
	const root = new Container();
	root.addChild(new Text("\x1b[1;31mbold red heading\x1b[0m", 1, 1));
	root.addChild(new Text("plain \x1b[4munderlined\x1b[0m and \x1b]8;;https://example.test\x07linked\x1b]8;;\x07 text", 1, 0));
	root.addChild(new Text("日本語のテキスト and 😀 emoji", 1, 0));
	return root;
}

/**
 * Drive a renderer through a scripted sequence and record what it wrote.
 *
 * Each step is a frame; the growing/shrinking scenarios change the component between frames so the
 * differential path is what gets compared, not just a first paint.
 */
function recordScenario({ renderer: RendererName, steps, tree: treeName }) {
	const terminal = new RecordingTerminal();
	const Renderer = RendererName === "alt" ? TuiAltScreen : TuiMainScreen;
	const tui = new Renderer(terminal);
	const root =
		treeName === "styled" ? buildStyledTree() : treeName === "changing" ? new Changing(["first"]) : buildSimpleTree();
	tui.addChild(root);
	if (treeName === "changing") tui.setFocus(root);

	// Both renderers only paint while started: the fullscreen one because it owns the alternate
	// screen between start and stop, and the main one because it treats the first paint of a
	// started session as a full redraw. Recording without this would compare a stream of empty
	// frames, which proves nothing.
	tui.start();

	const frames = [];
	for (const step of steps) {
		if (step.width !== undefined || step.height !== undefined) {
			terminal.resize(step.width ?? terminal.columns, step.height ?? terminal.rows);
		}
		if (step.input !== undefined) {
			terminal.sendInput(step.input);
		}
		if (step.setLines !== undefined) {
			root.lines = step.setLines;
		}
		tui.invalidate();
		terminal.writes = [];
		// `renderNow(false)` keeps the previous frame, so the differential path is what gets
		// compared. The very first frame is a full paint because the renderer starts empty.
		tui.renderNow(false);
		frames.push(terminal.buffer());
	}
	return frames;
}

/**
 * A component with fixed output, the document a scroll view scrolls.
 */
class LayoutDocument {
	lines;
	focused = false;

	constructor(lines) {
		this.lines = lines;
	}
	render() {
		return this.lines;
	}
	invalidate() {}
}

/**
 * A component whose output embeds how many times it has rendered.
 *
 * A frame that reuses the previous layout cache must paint the *same* text as the frame before; a
 * frame that re-renders shows a higher count. That is how the oracle observes the reuse path at all.
 */
class CountingDocument {
	calls = 0;
	focused = false;

	render() {
		this.calls += 1;
		return Array.from({ length: 8 }, (_, index) => `render ${this.calls} line ${index}`);
	}
	invalidate() {}
}

/** Build the layout tree a fullscreen scenario describes. */
function buildLayoutTree(options = {}) {
	if (options.nested) {
		const { header = [], inner = [], footer = [], innerBasis = 4 } = options.nested;
		// The inner view is primary: that is what makes `contain` observable. A wheel that the inner
		// cannot consume breaks the chain instead of reaching the outer view, and the primary fallback
		// is skipped because the primary is already in the loop.
		const innerView = new ScrollView(new LayoutDocument(inner), {
			overscroll: options.overscroll ?? "chain",
			primary: true,
		});
		const stack = new VStack(
			[
				{ component: new LayoutDocument(header), basis: header.length },
				{ component: innerView, basis: innerBasis },
				{ component: new LayoutDocument(footer), basis: footer.length },
			],
			{ gap: 0 },
		);
		return new ScrollView(stack, { overscroll: options.overscroll ?? "chain" });
	}
	if (options.kitty) registerKittyImageMetadata(options.kitty);
	const document = options.counting ? new CountingDocument() : new LayoutDocument(options.lines ?? []);
	return new ScrollView(document, {
		follow: options.follow ?? "none",
		primary: true,
		overscroll: options.overscroll ?? "chain",
		scrollbar: options.scrollbar ?? "hidden",
	});
}

/**
 * Drive a fullscreen layout scenario and record the frames it paints.
 *
 * A step's `kind` says what it does: `"frame"` (the default) paints a forced frame, `"input-only"`
 * delivers input and records nothing, and `"scheduled-frame"` waits for the renderer's own frame so
 * the view-only cache-reuse path is what gets recorded. `renderNow` cannot produce that path,
 * because it always re-renders.
 */
async function recordLayoutScenario({ width, height, treeOptions = {}, options = {}, steps }) {
	const terminal = new RecordingTerminal();
	setCapabilities(
		treeOptions.capabilities === "kitty"
			? { images: "kitty", trueColor: true, hyperlinks: true }
			: { images: null, trueColor: false, hyperlinks: false },
	);
	const tuiOptions = {};
	if (options.copyOnSelect === false) tuiOptions.copyOnSelect = false;
	if (options.scrollToEndIndicatorLabel !== undefined) {
		tuiOptions.scrollToEndIndicator = () => options.scrollToEndIndicatorLabel;
	}
	const tui = new TuiAltScreen(terminal, undefined, undefined, tuiOptions);
	const root = buildLayoutTree(treeOptions);
	tui.setLayoutRoot(root);
	tui.start();
	terminal.resize(width, height);

	const frames = [];
	for (const step of steps) {
		terminal.writes = [];
		if (step.width !== undefined || step.height !== undefined) {
			terminal.resize(step.width ?? terminal.columns, step.height ?? terminal.rows);
		}
		if (step.input !== undefined) terminal.sendInput(step.input);
		if (step.flash !== undefined) tui.flash(step.flash, step.flashDurationMs);
		const kind = step.kind ?? "frame";
		if (kind === "scheduled-frame") {
			// Long enough for both the renderer's 16 ms throttle and any transient-scrollbar deadline.
			await new Promise((resolve) => setTimeout(resolve, step.wait ?? 1200));
			frames.push(terminal.buffer());
			continue;
		}
		if (kind === "input-only") continue;
		tui.invalidate();
		tui.renderNow(false);
		frames.push(terminal.buffer());
	}
	return frames;
}

export async function generate() {
	const scenarios = [];

	// Pin capability detection so a fixture regenerated on another machine is byte-identical: the
	// renderer consults `getCapabilities().images` for its image path, and detection reads the host
	// environment. Recording under one fixed answer is what makes the fixture reproducible.
	setCapabilities({ images: null, trueColor: false, hyperlinks: false });

	/** First frame at several sizes: the layout and padding path. */
	for (const width of [10, 20, 40, 80]) {
		for (const height of [6, 12, 24]) {
			scenarios.push({
				name: `main-simple-${width}x${height}`,
				renderer: "main",
				tree: "simple",
				width,
				height,
				frames: recordScenario({
					renderer: "main",
					tree: "simple",
					steps: [{ width, height }],
				}),
			});
			scenarios.push({
				name: `alt-simple-${width}x${height}`,
				renderer: "alt",
				tree: "simple",
				width,
				height,
				frames: recordScenario({
					renderer: "alt",
					tree: "simple",
					steps: [{ width, height }],
				}),
			});
		}
	}

	/** Styled content: SGR and hyperlink handling through the line-reset path. */
	scenarios.push({
		name: "main-styled",
		renderer: "main",
		tree: "styled",
		width: 40,
		height: 12,
		frames: recordScenario({ renderer: "main", tree: "styled", steps: [{ width: 40, height: 12 }] }),
	});
	scenarios.push({
		name: "alt-styled",
		renderer: "alt",
		tree: "styled",
		width: 40,
		height: 12,
		frames: recordScenario({ renderer: "alt", tree: "styled", steps: [{ width: 40, height: 12 }] }),
	});

	/** Differential repaint: identical frame, then changed content, then growth and shrink. */
	for (const renderer of ["main", "alt"]) {
		scenarios.push({
			name: `${renderer}-differential`,
			renderer,
			tree: "changing",
			width: 30,
			height: 10,
			frames: recordScenario({
				renderer,
				tree: "changing",
				steps: [
					{ width: 30, height: 10 },
					{}, // identical content: nothing should be repainted
					{ setLines: ["first", "second"] },
					{ setLines: ["first", "second", "third", "fourth"] },
					{ setLines: ["only"] },
					{ setLines: [] },
				],
			}),
		});
	}

	/** Resize handling: width change forces a full redraw, height change its own path. */
	for (const renderer of ["main", "alt"]) {
		scenarios.push({
			name: `${renderer}-resize`,
			renderer,
			tree: "simple",
			width: 40,
			height: 12,
			frames: recordScenario({
				renderer,
				tree: "simple",
				steps: [
					{ width: 40, height: 12 },
					{ width: 20 },
					{ width: 60, height: 20 },
					{ height: 8 },
				],
			}),
		});
	}

	/** Typed input reaching a focused component. */
	for (const renderer of ["main", "alt"]) {
		scenarios.push({
			name: `${renderer}-input`,
			renderer,
			tree: "changing",
			width: 30,
			height: 10,
			frames: recordScenario({
				renderer,
				tree: "changing",
				steps: [{ width: 30, height: 10 }, { input: "x" }, { input: "hello" }],
			}),
		});
	}

	// ---------------------------------------------------------------------------------------------
	// Layout pipeline: the fullscreen renderer over `renderLayoutFrame`, not the implicit document.
	//
	// These are appended, never replacing the scenarios above: those pin the plain tail-clipped
	// arrangement the renderer reproduced before the pipeline was wired, and stay byte-identical.
	// ---------------------------------------------------------------------------------------------

	/** `n` lines of a document longer than every viewport used here. */
	const document = Array.from({ length: 12 }, (_, index) => `line ${index + 1} of the document`);
	/** A document whose words the selection and search scenarios can find. */
	const words = [
		"alpha beta gamma",
		"delta epsilon zeta",
		"eta theta iota",
		"kappa lambda mu",
		"nu xi omicron",
		"pi rho sigma",
		"tau upsilon phi",
		"chi psi omega",
		"alpha again here",
		"second alpha row",
		"third alpha row",
		"last line of text",
	];

	/** Push a layout scenario, recording its frames from the same recipe the fixture carries. */
	const layoutScenario = async (name, { width, height, treeOptions = {}, options = {}, steps }) => {
		scenarios.push({
			name,
			renderer: "alt",
			tree: "layout",
			width,
			height,
			treeOptions,
			options,
			steps,
			frames: await recordLayoutScenario({ width, height, treeOptions, options, steps }),
		});
	};

	/** Scrolling keys over a document taller than the viewport, at three sizes. */
	for (const [width, height] of [
		[20, 6],
		[40, 8],
		[10, 4],
	]) {
		await layoutScenario(`alt-layout-scroll-${width}x${height}`, {
			width,
			height,
			treeOptions: { lines: document },
			steps: [
				{ width, height },
				{ input: "\x1b[6~" }, // page down
				{ input: "\x1b[6~" },
				{ input: "\x1b[5~" }, // page up
				{ input: "\x1b[1;5F" }, // ctrl+end
				{ input: "\x1b[1;5H" }, // ctrl+home
			],
		});
	}

	/** The mouse wheel, one frame per notch, both directions. */
	await layoutScenario("alt-layout-wheel", {
		width: 20,
		height: 6,
		treeOptions: { lines: document },
		steps: [
			{ width: 20, height: 6 },
			{ input: "\x1b[<65;5;3M" }, // wheel down at column 5, row 3
			{ input: "\x1b[<65;5;3M" },
			{ input: "\x1b[<65;5;3M" },
			{ input: "\x1b[<64;5;3M" }, // wheel up
		],
	});

	/** Follow-end: page up leaves it, ctrl+end returns to it. */
	await layoutScenario("alt-layout-follow", {
		width: 24,
		height: 6,
		treeOptions: { lines: document, follow: "end" },
		steps: [
			{ width: 24, height: 6 },
			{ input: "\x1b[5~" },
			{ input: "\x1b[5~" },
			{ input: "\x1b[1;5F" },
		],
	});

	/** Scrollbars: always drawn, and drawn transiently then hidden by the host clock. */
	await layoutScenario("alt-layout-scrollbar-always", {
		width: 24,
		height: 6,
		treeOptions: { lines: document, scrollbar: "always" },
		steps: [
			{ width: 24, height: 6 },
			{ input: "\x1b[6~" },
			{ input: "\x1b[6~" },
			{ input: "\x1b[6~" },
		],
	});
	await layoutScenario("alt-layout-scrollbar-auto", {
		width: 24,
		height: 6,
		treeOptions: { lines: document, scrollbar: "auto" },
		steps: [
			{ width: 24, height: 6 },
			{ input: "\x1b[6~" },
			// Past the one-second hide delay: the renderer's own frame paints the hidden scrollbar.
			{ kind: "scheduled-frame", wait: 1200 },
		],
	});

	/** Overscroll: a wheel at the end of a nested view chains to its parent, or is contained. */
	for (const overscroll of ["chain", "contain"]) {
		await layoutScenario(`alt-layout-overscroll-${overscroll}`, {
			width: 24,
			height: 8,
			treeOptions: {
				overscroll,
				nested: {
					header: ["header one", "header two"],
					inner: ["inner 1", "inner 2", "inner 3", "inner 4", "inner 5", "inner 6"],
					innerBasis: 4,
					footer: Array.from({ length: 6 }, (_, index) => `footer ${index + 1}`),
				},
			},
			steps: [
				{ width: 24, height: 8 },
				{ input: "\x1b[<65;4;4M" },
				{ input: "\x1b[<65;4;4M" },
				{ input: "\x1b[<65;4;4M" },
				{ input: "\x1b[<65;4;4M" },
			],
		});
	}

	/** Text selection: a drag across rows, then the double- and triple-click expansions. */
	await layoutScenario("alt-layout-selection-drag", {
		width: 24,
		height: 6,
		treeOptions: { lines: words },
		options: { copyOnSelect: false },
		steps: [
			{ width: 24, height: 6 },
			{ input: "\x1b[<0;3;2M" }, // press at column 2, row 1
			{ input: "\x1b[<32;10;4M" }, // drag to column 9, row 3
			{ input: "\x1b[<0;10;4m" }, // release
		],
	});
	await layoutScenario("alt-layout-selection-word", {
		width: 24,
		height: 6,
		treeOptions: { lines: words },
		options: { copyOnSelect: false },
		steps: [
			{ width: 24, height: 6 },
			{ input: "\x1b[<0;4;1M" },
			{ input: "\x1b[<0;4;1m" },
			{ input: "\x1b[<0;4;1M" },
			{ input: "\x1b[<0;4;1m" },
			{ input: "\x1b[<0;4;1M" },
			{ input: "\x1b[<0;4;1m" },
		],
	});

	/** Transcript search: the overlay mounted empty, with matches, then closed. */
	await layoutScenario("alt-layout-search-matches", {
		width: 40,
		height: 8,
		treeOptions: { lines: words },
		steps: [
			{ width: 40, height: 8 },
			{ input: "\x1b[102;6u" }, // ctrl+shift+f
			{ input: "alpha" },
			{ input: "\r" }, // next match
			{ input: "\x1b" }, // escape closes
		],
	});
	/** A query with no matches: the box reports "No matches" and the transcript is untouched. */
	await layoutScenario("alt-layout-search-none", {
		width: 40,
		height: 8,
		treeOptions: { lines: words },
		steps: [
			{ width: 40, height: 8 },
			{ input: "\x1b[102;6u" },
			{ input: "zzz" },
			{ input: "\r" },
			{ input: "\x1b" },
		],
	});

	/** The jump-to-end label: only while a follow-end view is scrolled away from its end. */
	await layoutScenario("alt-layout-jump-to-end", {
		width: 30,
		height: 6,
		treeOptions: { lines: document, follow: "end" },
		options: { scrollToEndIndicatorLabel: "jump to end" },
		steps: [
			{ width: 30, height: 6 },
			{ input: "\x1b[5~" },
			{ input: "\x1b[1;5F" },
		],
	});

	/** A transient flash: painted right-aligned, then expired by the host clock. */
	await layoutScenario("alt-layout-flash", {
		width: 24,
		height: 6,
		treeOptions: { lines: document },
		steps: [
			{ width: 24, height: 6 },
			{ flash: "saved" },
			{ input: "\x1b[6~" },
			// Past the one-second default: the flash timer's own frame clears the label.
			{ kind: "scheduled-frame", wait: 1200 },
		],
	});

	/**
	 * Copy on release: with no host clipboard the selection goes out as an OSC 52 write and a
	 * "Copied!" flash, both of which land in the recorded frame.
	 */
	await layoutScenario("alt-layout-copy", {
		width: 24,
		height: 6,
		treeOptions: { lines: words },
		steps: [
			{ width: 24, height: 6 },
			{ input: "\x1b[<0;1;1M" },
			{ input: "\x1b[<32;6;1M" },
			{ input: "\x1b[<0;6;1m" },
		],
	});

	/** A Kitty image cropped by the viewport edge as the document scrolls past it. */
	await layoutScenario("alt-layout-kitty-crop", {
		width: 24,
		height: 5,
		treeOptions: {
			capabilities: "kitty",
			kitty: { imageId: 42, columns: 20, rows: 6, widthPx: 180, heightPx: 108 },
			lines: [
				"\x1b_Ga=T,f=100,q=2,i=42;AAAA\x1b\\",
				"text one",
				"text two",
				"text three",
				"text four",
				"text five",
				"text six",
				"text seven",
			],
		},
		steps: [
			{ width: 24, height: 5 },
			{ input: "\x1b[<65;5;3M" },
			{ input: "\x1b[<65;5;3M" },
			{ input: "\x1b[<65;5;3M" },
		],
	});

	/**
	 * A scroll-only frame: the input scrolls, the renderer schedules its own view frame, and that
	 * frame must paint the previous frame's output rather than render the document again. The
	 * counting component makes the difference visible in the bytes.
	 */
	await layoutScenario("alt-layout-reuse", {
		width: 20,
		height: 4,
		treeOptions: { counting: true },
		steps: [
			{ width: 20, height: 4 },
			{ input: "\x1b[6~", kind: "input-only" },
			{ kind: "scheduled-frame", wait: 60 },
		],
	});

	setCapabilities({ images: null, trueColor: false, hyperlinks: false });
	resetCapabilitiesCache();

	return { scenarios };
}

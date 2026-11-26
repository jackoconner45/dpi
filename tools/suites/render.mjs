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

export async function generate() {
	const scenarios = [];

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

	return { scenarios };
}

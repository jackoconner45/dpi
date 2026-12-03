// `@earendil-works/pi-tui` as an extension sees it: the text kernel, the components an extension
// renderer builds, and the theme it styles with.
//
// ## The text kernel delegates
//
// `visibleWidth`, `truncateToWidth` and `wrapTextWithAnsi` are answered by the renderer's own
// implementation through `__host.tui`. That is deliberate: a component that measured a string with a
// second width table would paint the wrong number of columns, and the port's `dpi-tui` is already
// verified byte-for-byte against the original's. Everything else here - the component classes, the
// key table, the fuzzy matcher - is plain JavaScript over those three answers.
//
// ## Components are records, not a layout engine
//
// A component is `{ render(width) -> string[], invalidate() }`, which is the contract the original
// uses, and it keeps `render` because a *foreign* component - one an extension wrote itself, such as
// pi-subagents' supervisor card - calls its children's `render(width)` while it draws. So `Text`,
// `Box`, `Container` and `Spacer` render here exactly as `packages/tui/src/components/*.ts` does.
//
// But a renderer's *top-level* component is not drawn here: it is described. Every built-in component
// answers `toRenderNode(width)`, which records what it is - text with its padding, a box with its
// padding/background/border, a container, a spacer - into a plain object. `__host.uiRender` hands that
// object to the host, and the host turns it into the port's own `pi_tui` components, which is where
// the real layout happens. A component the host has no node for (a hand-written class) is rendered at
// the requested width and recorded as its literal lines, which is the one lossy case and is named in
// `extension_render_tree.rs`.
//
// ## The theme asks the host for escapes
//
// `theme.fg(name, text)` is exactly `pi_tui`'s own `Theme::fg`: the host answers a token's open and
// close sequences (measured on the live theme, dim included), this file caches them per name and
// concatenates. A second colour table here would drift from the theme the transcript is drawn with.

"use strict";

(function () {
	const R = globalThis.__dpiRuntime;
	if (!R) throw new Error("virtual/dpi_tui.js requires modules.js");

	/** One host call into the renderer's text kernel. */
	function tui(op, args) {
		const answer = JSON.parse(R.host.tui(op, JSON.stringify(args)));
		if (typeof answer === "string" && answer.startsWith("unknown tui operation")) {
			throw new Error(answer);
		}
		return answer;
	}

	// --- colors ---------------------------------------------------------------------------

	/** SGR names, which is what `styleText` builds a sequence from. */
	const SGR = {
		reset: 0,
		bold: 1,
		dim: 2,
		italic: 3,
		underline: 4,
		blink: 5,
		inverse: 7,
		hidden: 8,
		strikethrough: 9,
	};

	/** `styleText(text, style)` for the attributes an extension passes. */
	function styleText(text, style) {
		const codes = [];
		for (const [name, value] of Object.entries(style || {})) {
			if (value === undefined || value === false) continue;
			if (name === "color") codes.push(...colorCodes(value, false));
			else if (name === "backgroundColor") codes.push(...colorCodes(value, true));
			else if (SGR[name] !== undefined && value) codes.push(String(SGR[name]));
		}
		if (codes.length === 0) return String(text);
		return `\u001b[${codes.join(";")}m${text}\u001b[0m`;
	}

	/** A color value's SGR parameters: `#rrggbb` is 24-bit, a number is an indexed color. */
	function colorCodes(value, background) {
		const base = background ? 48 : 38;
		if (typeof value === "number") return [`${base};5;${value}`];
		const text = String(value);
		const match = /^#([0-9a-fA-F]{6})$/.exec(text);
		if (!match) return [];
		const rgb = Number.parseInt(match[1], 16);
		return [`${base};2;${(rgb >> 16) & 0xff};${(rgb >> 8) & 0xff};${rgb & 0xff}`];
	}

	const namedColors = {
		black: 0,
		red: 1,
		green: 2,
		yellow: 3,
		blue: 4,
		magenta: 5,
		cyan: 6,
		white: 7,
		gray: 8,
		grey: 8,
	};

	function indexedColor(name) {
		return namedColors[name] === undefined ? 7 : namedColors[name];
	}

	// --- the text kernel --------------------------------------------------------------------

	function visibleWidth(text) {
		return Number(tui("visibleWidth", { text: String(text) }));
	}

	function truncateToWidth(text, maxWidth, ellipsis, pad) {
		return String(
			tui("truncateToWidth", {
				text: String(text),
				maxWidth: Number(maxWidth) || 0,
				ellipsis: ellipsis === undefined ? "..." : String(ellipsis),
				pad: pad === true,
			}),
		);
	}

	function wrapTextWithAnsi(text, width) {
		const answer = tui("wrapTextWithAnsi", { text: String(text), width: Number(width) || 80 });
		return Array.isArray(answer) ? answer.map(String) : [String(answer)];
	}

	/** `padToWidth`: right-pad with spaces to `width` visible columns. */
	function padToWidth(text, width, alignment) {
		const output = String(text);
		const missing = Math.max(0, Number(width) - visibleWidth(output));
		if (missing === 0) return output;
		if (alignment === "right") return `${" ".repeat(missing)}${output}`;
		if (alignment === "center") {
			const left = Math.floor(missing / 2);
			return `${" ".repeat(left)}${output}${" ".repeat(missing - left)}`;
		}
		return `${output}${" ".repeat(missing)}`;
	}

	/** `applyBackgroundToLine`: pad to `width`, then hand the whole line to the painter. */
	function applyBackgroundToLine(line, width, bgFn) {
		const padding = Math.max(0, Number(width) - visibleWidth(line));
		return bgFn(line + " ".repeat(padding));
	}

	// --- the theme --------------------------------------------------------------------------

	/**
	 * A colour token's escape sequences, asked of the host once per name.
	 *
	 * The host composes them with the live theme's own `fg`/`bg` - dim included - so a token styled
	 * here is the same bytes the transcript's own components paint with.
	 */
	const colorCache = new Map();

	/** The four sequences for a colour token, cached by name. */
	function colorOf(name) {
		const key = String(name === undefined ? "" : name);
		const cached = colorCache.get(key);
		if (cached !== undefined) return cached;
		let entry;
		try {
			const answer = tui("themeColor", { name: key });
			entry =
				answer && typeof answer === "object"
					? {
							fgOpen: String(answer.fgOpen || ""),
							fgClose: String(answer.fgClose || ""),
							bgOpen: String(answer.bgOpen || ""),
							bgClose: String(answer.bgClose || ""),
						}
					: { fgOpen: "", fgClose: "", bgOpen: "", bgClose: "" };
		} catch {
			entry = { fgOpen: "", fgClose: "", bgOpen: "", bgClose: "" };
		}
		colorCache.set(key, entry);
		return entry;
	}

	/**
	 * Drops every cached escape sequence.
	 *
	 * A theme switch changes what every token resolves to. A host that switches the theme calls this
	 * (through `__dpiTuiResetThemeCache`) so the next render asks again; everything else reads the
	 * cache, which is what keeps `theme.fg` off the host bridge on the render path.
	 */
	function resetThemeCache() {
		colorCache.clear();
	}

	/** The thinking-level token `getThinkingBorderColor` colours with, as the original maps it. */
	const THINKING_TOKENS = {
		off: "thinkingOff",
		minimal: "thinkingMinimal",
		low: "thinkingLow",
		medium: "thinkingMedium",
		high: "thinkingHigh",
		xhigh: "thinkingXhigh",
		max: "thinkingMax",
	};

	/**
	 * The `theme` object a renderer receives.
	 *
	 * `fg`/`bg` are the host's sequences concatenated, which is `Theme::fg`/`Theme::bg` exactly; the
	 * attributes are the same SGR pairs `chalk.bold` and friends produce, which is what the port's
	 * `Theme` methods emit. `getThinkingBorderColor` is the one member an installed renderer reads
	 * beyond those, and it answers a styler rather than a string, as the original does.
	 */
	const theme = {
		/** The active theme's name, asked of the host so it is never a guess. */
		get name() {
			try {
				return String(tui("themeName", {}) || "");
			} catch {
				return "";
			}
		},
		fg(name, text) {
			const color = colorOf(name);
			return `${color.fgOpen}${String(text)}${color.fgClose}`;
		},
		bg(name, text) {
			const color = colorOf(name);
			return `${color.bgOpen}${String(text)}${color.bgClose}`;
		},
		bold(text) {
			return `\u001b[1m${String(text)}\u001b[22m`;
		},
		dim(text) {
			return `\u001b[2m${String(text)}\u001b[22m`;
		},
		italic(text) {
			return `\u001b[3m${String(text)}\u001b[23m`;
		},
		underline(text) {
			return `\u001b[4m${String(text)}\u001b[24m`;
		},
		inverse(text) {
			return `\u001b[7m${String(text)}\u001b[27m`;
		},
		strikethrough(text) {
			return `\u001b[9m${String(text)}\u001b[29m`;
		},
		getThinkingBorderColor(level) {
			const token = THINKING_TOKENS[String(level)] || "thinkingMedium";
			return (text) => theme.fg(token, text);
		},
	};

	// --- the render tree --------------------------------------------------------------------

	/**
	 * A background painter's wrapping pair, as `{ open, close }`.
	 *
	 * A `Box`'s background is a *function* (`(text) => theme.bg("toolSuccessBg", text)`), which cannot
	 * cross to the host. Painting a sentinel through it and splitting the result around the sentinel
	 * recovers the exact sequences, so the host can rebuild the same painter. A painter that adds no
	 * sequences, or throws, records nothing - which is the same as no background.
	 */
	const STYLER_PROBE = "\u0000";

	function stylerPair(fn) {
		if (typeof fn !== "function") return undefined;
		let painted;
		try {
			painted = fn(STYLER_PROBE);
		} catch {
			return undefined;
		}
		if (typeof painted !== "string") return undefined;
		const at = painted.indexOf(STYLER_PROBE);
		if (at < 0) return undefined;
		const open = painted.slice(0, at);
		const close = painted.slice(at + STYLER_PROBE.length);
		if (open === "" && close === "") return undefined;
		return { open, close };
	}

	/**
	 * The tree node for one component, drawn at `width` if it has no node of its own.
	 *
	 * A component from this module records itself; anything else (a class an extension wrote) is
	 * rendered here, at the width its parent would have given it, and recorded as its lines.
	 */
	function nodeFor(component, width) {
		if (component === undefined || component === null) return null;
		if (typeof component.toRenderNode === "function") return component.toRenderNode(width);
		if (typeof component.render === "function") {
			let lines;
			try {
				lines = component.render(width) || [];
			} catch {
				lines = [];
			}
			return { kind: "lines", width, lines: Array.from(lines, (line) => String(line)) };
		}
		if (typeof component === "string") return { kind: "text", text: component, paddingX: 0, paddingY: 0 };
		return null;
	}

	/** The children of a node, each recorded at `width`. */
	function childNodes(children, width) {
		const out = [];
		for (const child of children || []) {
			const node = nodeFor(child, width);
			if (node) out.push(node);
		}
		return out;
	}

	/**
	 * The serialized tree for a renderer's answer.
	 *
	 * `options.width` is the width the row will be drawn at, which is only needed for a component that
	 * has to be rendered here (one with no node of its own); everything else records its own shape.
	 */
	function serialize(component, options) {
		const width = Math.max(1, Math.floor(Number(options && options.width) || 80));
		return nodeFor(component, width) || { kind: "lines", width, lines: [] };
	}

	// --- components -------------------------------------------------------------------------

	/** A component that draws nothing: the base every other one extends. */
	class Component {
		render() {
			return [];
		}

		invalidate() {}
	}

	/**
	 * `Text`: a block of lines, wrapped to the width it is drawn at, with padding and an optional
	 * background painter. Constructed as the original is: `(text, paddingX, paddingY, customBgFn)`.
	 */
	class Text extends Component {
		constructor(text = "", paddingX = 1, paddingY = 1, customBgFn) {
			super();
			this.text = String(text === undefined || text === null ? "" : text);
			this.paddingX = Number(paddingX) || 0;
			this.paddingY = Number(paddingY) || 0;
			this.customBgFn = typeof customBgFn === "function" ? customBgFn : undefined;
		}

		setText(text) {
			this.text = String(text === undefined || text === null ? "" : text);
		}

		setCustomBgFn(customBgFn) {
			this.customBgFn = typeof customBgFn === "function" ? customBgFn : undefined;
		}

		setPaddingX(paddingX) {
			this.paddingX = Number(paddingX) || 0;
		}

		render(width) {
			const outer = Math.max(1, Math.floor(Number(width) || 0));
			// The original renders nothing for text that is empty or only whitespace.
			if (!this.text || this.text.trim() === "") return [];
			const normalized = this.text.replace(/\t/g, "   ");
			// Reduce the margin when the viewport cannot hold it, so content always fits.
			const paddingX = Math.min(this.paddingX, Math.max(0, Math.floor((outer - 1) / 2)));
			const contentWidth = Math.max(1, outer - paddingX * 2);
			const wrapped = wrapTextWithAnsi(normalized, contentWidth);
			const margin = " ".repeat(paddingX);
			const contentLines = wrapped.map((line) => {
				const withMargins = margin + line + margin;
				if (this.customBgFn) return applyBackgroundToLine(withMargins, outer, this.customBgFn);
				return withMargins + " ".repeat(Math.max(0, outer - visibleWidth(withMargins)));
			});
			const emptyLine = " ".repeat(outer);
			const paddingLines = [];
			for (let index = 0; index < this.paddingY; index += 1) {
				paddingLines.push(
					this.customBgFn ? applyBackgroundToLine(emptyLine, outer, this.customBgFn) : emptyLine,
				);
			}
			const result = [...paddingLines, ...contentLines, ...paddingLines];
			return result.length > 0 ? result : [""];
		}

		toRenderNode() {
			return {
				kind: "text",
				text: this.text,
				paddingX: this.paddingX,
				paddingY: this.paddingY,
				bg: stylerPair(this.customBgFn),
			};
		}
	}

	/** `Container`: a list of children drawn in order. */
	class Container extends Component {
		constructor() {
			super();
			this.children = [];
		}

		addChild(child) {
			this.children.push(child);
			return this;
		}

		removeChild(child) {
			const index = this.children.indexOf(child);
			if (index !== -1) this.children.splice(index, 1);
		}

		clear() {
			this.children = [];
		}

		render(width) {
			const lines = [];
			for (const child of this.children) {
				if (child && typeof child.render === "function") lines.push(...child.render(width));
			}
			return lines;
		}

		invalidate() {
			for (const child of this.children) if (child && child.invalidate) child.invalidate();
		}

		toRenderNode(width) {
			return { kind: "container", children: childNodes(this.children, width) };
		}
	}

	/**
	 * `Box`: horizontal/vertical padding and an optional background around its children.
	 *
	 * Constructed as the original is: `(paddingX, paddingY, bgFn)`. `setBorder` is the one member the
	 * original lacks; it is not used by any installed renderer, and exists so a host-side frame can be
	 * described by the tree rather than drawn as text.
	 */
	class Box extends Component {
		constructor(paddingX = 1, paddingY = 1, bgFn) {
			super();
			this.children = [];
			this.paddingX = Number(paddingX) || 0;
			this.paddingY = Number(paddingY) || 0;
			this.bgFn = typeof bgFn === "function" ? bgFn : undefined;
			this.borderStyle = undefined;
			this.title = undefined;
		}

		addChild(child) {
			this.children.push(child);
			return this;
		}

		removeChild(child) {
			const index = this.children.indexOf(child);
			if (index !== -1) this.children.splice(index, 1);
		}

		clear() {
			this.children = [];
		}

		setBgFn(bgFn) {
			this.bgFn = typeof bgFn === "function" ? bgFn : undefined;
		}

		setPaddingX(paddingX) {
			this.paddingX = Number(paddingX) || 0;
		}

		setBorder(style) {
			this.borderStyle = style === false || style === null ? undefined : String(style || "rounded");
		}

		/** Pad a line to the box's width, then paint it. */
		applyBg(line, width) {
			const padded = line + " ".repeat(Math.max(0, width - visibleWidth(line)));
			return this.bgFn ? this.bgFn(padded) : padded;
		}

		render(width) {
			if (this.children.length === 0) return [];
			const outer = Math.max(1, Math.floor(Number(width) || 0));
			const contentWidth = Math.max(1, outer - this.paddingX * 2);
			const leftPad = " ".repeat(this.paddingX);
			const childLines = [];
			for (const child of this.children) {
				if (child && typeof child.render === "function") childLines.push(...child.render(contentWidth));
			}
			if (childLines.length === 0) return [];
			const result = [];
			for (let index = 0; index < this.paddingY; index += 1) result.push(this.applyBg("", outer));
			for (const line of childLines) result.push(this.applyBg(leftPad + line, outer));
			for (let index = 0; index < this.paddingY; index += 1) result.push(this.applyBg("", outer));
			return result;
		}

		toRenderNode(width) {
			const outer = Math.max(1, Math.floor(Number(width) || 0));
			const contentWidth = Math.max(1, outer - this.paddingX * 2);
			return {
				kind: "box",
				paddingX: this.paddingX,
				paddingY: this.paddingY,
				bg: stylerPair(this.bgFn),
				border: this.borderStyle ? { style: this.borderStyle, title: this.title } : undefined,
				children: childNodes(this.children, contentWidth),
			};
		}

		invalidate() {
			for (const child of this.children) if (child && child.invalidate) child.invalidate();
		}
	}

	/** `Spacer`: a fixed number of blank lines. */
	class Spacer extends Component {
		constructor(lines = 1) {
			super();
			this.lines = Number(lines) || 0;
		}

		setLines(lines) {
			this.lines = Number(lines) || 0;
		}

		render() {
			return Array.from({ length: Math.max(0, Math.floor(this.lines)) }, () => "");
		}

		toRenderNode() {
			return { kind: "spacer", lines: Math.max(0, Math.floor(this.lines)) };
		}
	}

	/** `VStack`: children one under another, with a gap. */
	class VStack extends Component {
		constructor(children, options) {
			super();
			this.children = Array.isArray(children) ? children.slice() : [];
			const settings = options || {};
			this.gap = Number(settings.gap) || 0;
			this.align = settings.align || "stretch";
		}

		addChild(child) {
			this.children.push(child);
			return this;
		}

		render(width) {
			const out = [];
			this.children.forEach((child, index) => {
				if (index > 0) for (let gap = 0; gap < this.gap; gap += 1) out.push("");
				if (child && typeof child.render === "function") out.push(...child.render(width));
			});
			return out;
		}

		toRenderNode(width) {
			return { kind: "vstack", gap: this.gap, children: childNodes(this.children, width) };
		}
	}

	/** `HStack`: children side by side. */
	class HStack extends Component {
		constructor(children, options) {
			super();
			this.children = Array.isArray(children) ? children.slice() : [];
			const settings = options || {};
			this.gap = Number(settings.gap) || 0;
			this.align = settings.align || "stretch";
		}

		addChild(child) {
			this.children.push(child);
			return this;
		}

		render(width) {
			const count = this.children.length || 1;
			const each = Math.max(1, Math.floor((width - this.gap * (count - 1)) / count));
			const columns = this.children.map((child) =>
				child && typeof child.render === "function" ? child.render(each) : [],
			);
			const height = Math.max(0, ...columns.map((lines) => lines.length));
			const out = [];
			for (let row = 0; row < height; row += 1) {
				const cells = columns.map((lines) =>
					padToWidth(lines[row] === undefined ? "" : lines[row], each),
				);
				out.push(cells.join(" ".repeat(this.gap)));
			}
			return out;
		}

		toRenderNode(width) {
			return {
				kind: "hstack",
				gap: this.gap,
				align: this.align,
				children: childNodes(this.children, width),
			};
		}
	}

	/** `Markdown`: recorded as its source, so the host's own markdown renderer draws it. */
	class Markdown extends Component {
		constructor(text, paddingX = 0, paddingY = 0, themeOrOptions, textStyle, options) {
			super();
			this.text = String(text === undefined || text === null ? "" : text);
			this.paddingX = Number(paddingX) || 0;
			this.paddingY = Number(paddingY) || 0;
			this.theme = themeOrOptions;
			this.textStyle = textStyle;
			this.options = options || {};
		}

		setText(text) {
			this.text = String(text === undefined || text === null ? "" : text);
		}

		render(width) {
			return wrapTextWithAnsi(this.text, width);
		}

		toRenderNode() {
			return {
				kind: "markdown",
				text: this.text,
				paddingX: this.paddingX,
				paddingY: this.paddingY,
			};
		}
	}

	// --- keys -------------------------------------------------------------------------------

	// The identifiers and the matching are `virtual/dpi_tui_keys.js`'s: `keys.ts` is a table and a
	// parser, and `Key` here is the same object it exports. `CURSOR_MARKER` is `tui.ts`'s zero-width
	// APC sequence a focused component emits at the cursor position, with the pair that brackets a
	// cursor the component draws itself.
	const keys = globalThis.__dpiTuiKeys || {};
	const Key = keys.Key;
	const parseKey = keys.parseKey;
	const isKeyRelease = keys.isKeyRelease;
	const CURSOR_MARKER = "\x1b_pi:c\x07";
	const FAKE_CURSOR_START = "\x1b_pi:fc\x07";
	const FAKE_CURSOR_END = "\x1b_pi:/fc\x07";

	/** `renderFakeCursor`: the text the component drew as its cursor, bracketed by the pair. */
	function renderFakeCursor(text) {
		return `${FAKE_CURSOR_START}${text}${FAKE_CURSOR_END}`;
	}

	/**
	 * `matchesKey`, for a raw input chunk or for a host key event.
	 *
	 * The original's argument is the terminal's chunk. A component here is also driven by the host,
	 * which hands it `{ name, ctrl, alt, shift }`; that shape is the same key spelled differently, so
	 * it is turned back into an identifier rather than matched a second way.
	 */
	function matchesKey(key, name) {
		if (key === undefined || key === null) return false;
		if (typeof key === "object") {
			const modifiers = ["ctrl", "alt", "shift", "super"].filter((modifier) => key[modifier] === true);
			const identifier = [...modifiers, String(key.name || key.id || "")].join("+");
			return keys.matchesKey(identifier, name);
		}
		return keys.matchesKey(String(key), name);
	}

	// --- fuzzy ------------------------------------------------------------------------------

	/** `fuzzyFilter`: subsequence match, ranked by where the matched run starts. */
	function fuzzyFilter(items, query, getText) {
		const text = String(query || "").toLowerCase();
		if (text === "") return items.slice();
		const scored = [];
		for (const item of items) {
			const haystack = String(getText(item)).toLowerCase();
			let index = 0;
			let score = 0;
			let lastMatch = -1;
			for (const character of text) {
				const found = haystack.indexOf(character, index);
				if (found < 0) {
					score = -1;
					break;
				}
				if (lastMatch >= 0 && found === lastMatch + 1) score += 1;
				lastMatch = found;
				index = found + 1;
			}
			if (score >= 0) scored.push({ item, score });
		}
		scored.sort((left, right) => right.score - left.score);
		return scored.map((entry) => entry.item);
	}

	// --- the rest of the surface ------------------------------------------------------------

	/** `Input`: one editable line, which the host drives (`handleKey`) while it has focus. */
	class Input extends Component {
		constructor(options) {
			super();
			const settings = options || {};
			this.value = settings.value || "";
			this.placeholder = settings.placeholder || "";
			this.cursor = this.value.length;
			this.focused = false;
			this.onChange = settings.onChange;
		}

		setValue(value) {
			this.value = String(value === undefined ? "" : value);
			this.cursor = this.value.length;
			if (this.onChange) this.onChange(this.value);
		}

		getValue() {
			return this.value;
		}

		handleKey(key) {
			if (matchesKey(key, "backspace")) this.value = this.value.slice(0, -1);
			else if (matchesKey(key, "space")) this.value += " ";
			else if (key && typeof key.text === "string") this.value += key.text;
			else return false;
			this.cursor = this.value.length;
			if (this.onChange) this.onChange(this.value);
			return true;
		}

		render(width) {
			const shown = this.value === "" && !this.focused ? this.placeholder : this.value;
			return [truncateToWidth(shown, width, "", true)];
		}
	}

	/** `Editor`: the multi-line editor, which the interactive host owns rather than an extension. */
	class Editor extends Text {
		constructor(options) {
			const settings = options || {};
			super(settings.value || "", 0, 0);
			this.value = settings.value || "";
		}

		getText() {
			return this.value;
		}

		setText(text) {
			this.value = String(text === undefined ? "" : text);
			this.text = this.value;
		}
	}

	/** `Loader`: an animated spinner whose frame the host advances. */
	class Loader extends Component {
		constructor(options) {
			super();
			const settings = options || {};
			this.message = settings.message || "";
			this.frames = settings.frames || ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
			this.frame = 0;
		}

		advance() {
			this.frame = (this.frame + 1) % this.frames.length;
		}

		render(width) {
			return [truncateToWidth(`${this.frames[this.frame]} ${this.message}`, width, "", true)];
		}
	}

	/** `ScrollView`: a viewport over a taller child. */
	class ScrollView extends Component {
		constructor(options) {
			super();
			const settings = options || {};
			this.child = settings.child || settings.content || null;
			this.offset = 0;
			this.height = settings.height;
		}

		scrollTo(offset) {
			this.offset = Math.max(0, Number(offset) || 0);
		}

		render(width) {
			const lines = this.child && this.child.render ? this.child.render(width) : [];
			if (this.height === undefined) return lines;
			return lines.slice(this.offset, this.offset + this.height);
		}
	}

	/** `KeybindingsManager`: the binding table the interactive mode reads. */
	class KeybindingsManager {
		constructor(bindings) {
			this.bindings = bindings || {};
		}

		get(action) {
			return this.bindings[action] || [];
		}

		/** `matches(data, keybinding)`: whether the input chunk is bound to the action. */
		matches(data, keybinding) {
			const bound = this.get(keybinding);
			return (Array.isArray(bound) ? bound : [bound]).some((name) => matchesKey(data, name));
		}

		set(action, keys) {
			this.bindings[action] = keys;
		}
	}

	/**
	 * The action table a manager starts from, `TUI_KEYBINDINGS`.
	 *
	 * An extension that asks for a binding gets the default keys the original would answer with, so
	 * the only thing this table is for is that read: the interactive mode binds the real keys itself.
	 */
	const TUI_KEYBINDINGS = {
		"tui.editor.cursorUp": "up",
		"tui.editor.cursorDown": "down",
		"tui.editor.historyPrevious": [],
		"tui.editor.historyNext": [],
		"tui.editor.cursorLeft": ["left", "ctrl+b"],
		"tui.editor.cursorRight": ["right", "ctrl+f"],
		"tui.editor.cursorWordLeft": ["alt+left", "ctrl+left", "alt+b"],
		"tui.editor.cursorWordRight": ["alt+right", "ctrl+right", "alt+f"],
		"tui.editor.cursorLineStart": ["home", "ctrl+a"],
		"tui.editor.cursorLineEnd": ["end", "ctrl+e"],
		"tui.editor.jumpForward": "ctrl+]",
		"tui.editor.jumpBackward": "ctrl+alt+]",
		"tui.editor.pageUp": ["pageUp", "ctrl+pageUp"],
		"tui.editor.pageDown": ["pageDown", "ctrl+pageDown"],
		"tui.editor.deleteCharBackward": "backspace",
		"tui.editor.deleteCharForward": ["delete", "ctrl+d"],
		"tui.editor.deleteWordBackward": ["ctrl+w", "alt+backspace"],
		"tui.editor.deleteWordForward": ["alt+d", "alt+delete"],
		"tui.editor.deleteToLineStart": "ctrl+u",
		"tui.editor.deleteToLineEnd": "ctrl+k",
		"tui.editor.yank": "ctrl+y",
		"tui.editor.yankPop": "alt+y",
		"tui.editor.undo": "ctrl+-",
		"tui.input.newLine": ["shift+enter", "ctrl+j"],
		"tui.input.submit": "enter",
		"tui.input.tab": "tab",
		"tui.input.copy": "ctrl+c",
		"tui.select.up": "up",
		"tui.select.down": "down",
		"tui.select.pageUp": "pageUp",
		"tui.select.pageDown": "pageDown",
		"tui.select.confirm": "enter",
		"tui.select.cancel": ["escape", "ctrl+c"],
		"tui.altScreen.pageUp": "pageUp",
		"tui.altScreen.pageDown": "pageDown",
		"tui.altScreen.halfPageUp": [],
		"tui.altScreen.halfPageDown": [],
		"tui.altScreen.lineUp": [],
		"tui.altScreen.lineDown": [],
		"tui.altScreen.previousPrompt": ["ctrl+shift+up", "ctrl+up"],
		"tui.altScreen.nextPrompt": ["ctrl+shift+down", "ctrl+down"],
		"tui.altScreen.search": "ctrl+shift+f",
		"tui.altScreen.searchNext": ["enter", "ctrl+g"],
		"tui.altScreen.searchPrevious": ["shift+enter", "ctrl+shift+g"],
		"tui.altScreen.searchClose": "escape",
		"tui.altScreen.top": "ctrl+home",
		"tui.altScreen.bottom": "ctrl+end",
	};

	/** The one manager an extension gets, built on first use, `getKeybindings`'s global. */
	let globalKeybindings;
	function getKeybindings() {
		if (!globalKeybindings) globalKeybindings = new KeybindingsManager(TUI_KEYBINDINGS);
		return globalKeybindings;
	}

	/**
	 * `hyperlink(text, url)`: `text` as a terminal hyperlink, `terminal-image.ts`'s rule.
	 *
	 * Note the order: the original takes the text first and the URL second. A URL longer than 8192
	 * characters is returned as plain text, because wrapping would re-open the link on every line.
	 */
	const MAX_HYPERLINK_URL_LENGTH = 8192;
	function hyperlink(text, url) {
		const target = String(url);
		if (target.length > MAX_HYPERLINK_URL_LENGTH) return String(text);
		return `\x1b]8;;${target}\x1b\\${text}\x1b]8;;\x1b\\`;
	}

	/** `SettingsList`: a list of `SettingItem`s, which the interactive host draws. */
	class SettingsList extends Component {
		constructor(items, options) {
			super();
			this.items = Array.isArray(items) ? items : [];
			this.selected = 0;
			this.options = options || {};
		}

		render() {
			return this.items.map((item, index) => {
				const marker = index === this.selected ? "❯" : " ";
				const label = typeof item === "string" ? item : item.label || item.name || "";
				return `${marker} ${label}`;
			});
		}
	}

	/**
	 * `SelectList`: the scrollable list a dialog picks from, `components/select-list.ts`.
	 *
	 * A value and its description share a line, the value in a column whose width follows the widest
	 * one in the list, and the visible window follows the selection. The bindings are the `tui.select.*`
	 * defaults (`packages/tui/src/keybindings.ts`), which is what an extension that never loaded a
	 * keybindings file gets.
	 */
	class SelectList extends Component {
		constructor(items, maxVisible, theme, layout) {
			super();
			this.capturesViewportInput = true;
			this.items = Array.isArray(items) ? items : [];
			this.filteredItems = this.items;
			this.selectedIndex = 0;
			this.maxVisible = Number(maxVisible) || 5;
			this.theme = theme || {};
			this.layout = layout || {};
			this.onSelect = undefined;
			this.onCancel = undefined;
			this.onSelectionChange = undefined;
		}

		/** The original's default column width, `DEFAULT_PRIMARY_COLUMN_WIDTH`. */
		static get DEFAULT_PRIMARY_COLUMN_WIDTH() {
			return 32;
		}

		setFilter(filter) {
			const text = String(filter || "").toLowerCase();
			this.filteredItems = this.items.filter((item) => String(item.value).toLowerCase().startsWith(text));
			this.selectedIndex = 0;
		}

		setSelectedIndex(index) {
			this.selectedIndex = Math.max(0, Math.min(index, this.filteredItems.length - 1));
		}

		invalidate() {}

		getSelectedItem() {
			return this.filteredItems[this.selectedIndex] || null;
		}

		render(width) {
			const lines = [];
			const style = (name, text) => (typeof this.theme[name] === "function" ? this.theme[name](text) : text);
			if (this.filteredItems.length === 0) {
				lines.push(style("noMatch", "  No matching commands"));
				return lines;
			}
			const primaryColumnWidth = this.getPrimaryColumnWidth();
			const { startIndex, endIndex } = this.getVisibleRange();
			for (let index = startIndex; index < endIndex; index += 1) {
				const item = this.filteredItems[index];
				if (!item) continue;
				const description = item.description ? String(item.description).replace(/[\r\n]+/g, " ").trim() : undefined;
				lines.push(this.renderItem(item, index === this.selectedIndex, width, description, primaryColumnWidth, style));
			}
			if (startIndex > 0 || endIndex < this.filteredItems.length) {
				const scrollText = `  (${this.selectedIndex + 1}/${this.filteredItems.length})`;
				lines.push(style("scrollInfo", truncateToWidth(scrollText, width - 2, "")));
			}
			return lines;
		}

		handleInput(keyData) {
			if (this.filteredItems.length === 0) return;
			const count = this.filteredItems.length;
			if (matchesKey(keyData, "up")) {
				this.selectedIndex = this.selectedIndex === 0 ? count - 1 : this.selectedIndex - 1;
				this.notifySelectionChange();
				return;
			}
			if (matchesKey(keyData, "down")) {
				this.selectedIndex = this.selectedIndex === count - 1 ? 0 : this.selectedIndex + 1;
				this.notifySelectionChange();
				return;
			}
			let direction;
			if (matchesKey(keyData, "pageUp")) direction = -1;
			else if (matchesKey(keyData, "pageDown")) direction = 1;
			if (direction !== undefined) {
				const pageIndex = Math.max(0, Math.min(count - 1, this.selectedIndex + direction * this.maxVisible));
				if (pageIndex !== this.selectedIndex) {
					this.selectedIndex = pageIndex;
					this.notifySelectionChange();
				}
				return;
			}
			if (matchesKey(keyData, "enter")) {
				const item = this.filteredItems[this.selectedIndex];
				if (item && typeof this.onSelect === "function") this.onSelect(item);
				return;
			}
			if (matchesKey(keyData, "escape") || matchesKey(keyData, "ctrl+c")) {
				if (typeof this.onCancel === "function") this.onCancel();
			}
		}

		notifySelectionChange() {
			const item = this.filteredItems[this.selectedIndex];
			if (item && typeof this.onSelectionChange === "function") this.onSelectionChange(item);
		}

		getVisibleRange() {
			const startIndex = Math.max(
				0,
				Math.min(this.selectedIndex - Math.floor(this.maxVisible / 2), this.filteredItems.length - this.maxVisible),
			);
			return {
				startIndex,
				endIndex: Math.min(startIndex + this.maxVisible, this.filteredItems.length),
			};
		}

		getPrimaryColumnWidth() {
			const rawMin =
				this.layout.minPrimaryColumnWidth ?? this.layout.maxPrimaryColumnWidth ?? SelectList.DEFAULT_PRIMARY_COLUMN_WIDTH;
			const rawMax =
				this.layout.maxPrimaryColumnWidth ?? this.layout.minPrimaryColumnWidth ?? SelectList.DEFAULT_PRIMARY_COLUMN_WIDTH;
			const min = Math.max(1, Math.min(rawMin, rawMax));
			const max = Math.max(1, Math.max(rawMin, rawMax));
			const widest = this.filteredItems.reduce(
				(widest, item) => Math.max(widest, visibleWidth(this.displayValue(item)) + 2),
				0,
			);
			return Math.max(min, Math.min(widest, max));
		}

		displayValue(item) {
			return item.label || item.value;
		}

		truncatePrimary(item, isSelected, maxWidth, columnWidth) {
			const displayValue = this.displayValue(item);
			const truncated =
				typeof this.layout.truncatePrimary === "function"
					? this.layout.truncatePrimary({ text: displayValue, maxWidth, columnWidth, item, isSelected })
					: truncateToWidth(displayValue, maxWidth, "");
			return truncateToWidth(truncated, maxWidth, "");
		}

		renderItem(item, isSelected, width, description, primaryColumnWidth, style) {
			const prefix = isSelected ? "→ " : "  ";
			const prefixWidth = visibleWidth(prefix);
			if (description && width > 40) {
				const effectivePrimaryColumnWidth = Math.max(1, Math.min(primaryColumnWidth, width - prefixWidth - 4));
				const maxPrimaryWidth = Math.max(1, effectivePrimaryColumnWidth - 2);
				const truncatedValue = this.truncatePrimary(item, isSelected, maxPrimaryWidth, effectivePrimaryColumnWidth);
				const truncatedValueWidth = visibleWidth(truncatedValue);
				const spacing = " ".repeat(Math.max(1, effectivePrimaryColumnWidth - truncatedValueWidth));
				const remainingWidth = width - (prefixWidth + truncatedValueWidth + spacing.length) - 2;
				if (remainingWidth > 10) {
					const truncatedDescription = truncateToWidth(description, remainingWidth, "");
					if (isSelected) return style("selectedText", `${prefix}${truncatedValue}${spacing}${truncatedDescription}`);
					return prefix + truncatedValue + style("description", spacing + truncatedDescription);
				}
			}
			const maxWidth = width - prefixWidth - 2;
			const truncatedValue = this.truncatePrimary(item, isSelected, maxWidth, maxWidth);
			if (isSelected) return style("selectedText", `${prefix}${truncatedValue}`);
			return prefix + truncatedValue;
		}
	}

	/** The module's exports. */
	const piTuiModule = {
		visibleWidth,
		truncateToWidth,
		wrapTextWithAnsi,
		padToWidth,
		applyBackgroundToLine,
		styleText,
		indexedColor,
		fuzzyFilter,
		hyperlink,
		matchesKey,
		parseKey,
		isKeyRelease,
		isKeyRepeat: keys.isKeyRepeat,
		Key,
		CURSOR_MARKER,
		FAKE_CURSOR_START,
		FAKE_CURSOR_END,
		renderFakeCursor,
		Component,
		Text,
		Container,
		Box,
		Spacer,
		HStack,
		VStack,
		Input,
		Markdown,
		Editor,
		Loader,
		ScrollView,
		KeybindingsManager,
		SettingsList,
		SelectList,
		getKeybindings,
		// The terminal shapes: an extension constructs one to render, and the host draws it.
		TUI: class TUI extends Container {},
		Terminal: class Terminal extends Container {},
		// The theme a renderer receives, and the tree serializer the host calls. Exported so a
		// renderer written against these classes can be exercised without the host.
		theme,
		serializeExtensionComponent: serialize,
		resetThemeCache,
		// Deliberately not a second renderer: these belong to the mode that owns the screen.
		renderTerminalImage: R.unavailable(
			"dpi-tui.renderTerminalImage",
			"drawing an image needs the host's terminal image backend",
		),
	};
	piTuiModule.default = piTuiModule;
	R.install("dpi-tui", piTuiModule);
	globalThis.__dpiTui = piTuiModule;
	// The two globals the renderer bridge reads: the theme it hands a renderer, and the serializer
	// that turns what the renderer answered into the JSON tree `__host.uiRender` returns.
	globalThis.__dpiTuiTheme = theme;
	globalThis.__dpiTuiSerialize = serialize;
	globalThis.__dpiTuiResetThemeCache = resetThemeCache;
})();

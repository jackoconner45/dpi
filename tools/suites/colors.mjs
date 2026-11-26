// Golden values for the colour model: conversions, parsing, styling, mixing, and the two OSC colour
// protocols.
//
// Every conversion direction is covered (indexed/rgb/oklch/okhsl -> rgb, hex, oklch, okhsl, ANSI),
// the parse accept/reject boundary is recorded as ok/error rather than as a message, and colors are
// stored as the TypeScript value itself (`{kind, ...}`) so the Rust port can rebuild the same tagged
// union. Ordinal floats are only ever compared with an epsilon on the Rust side; every string the
// original emits is recorded verbatim.

import {
	backgroundAnsi,
	colorToHex,
	colorToOkhsl,
	colorToOklch,
	colorToRgb,
	foregroundAnsi,
	indexedColor,
	mixColors,
	okhslColor,
	oklchColor,
	parseColor,
	rgbColor,
	styleText,
	styleTextWithAnsi,
} from "/home/malachi/pi/packages/tui/src/colors.ts";
import {
	parseOscColorResponse,
	parseTerminalColorSchemeReport,
} from "/home/malachi/pi/packages/tui/src/terminal-colors.ts";
import {
	formatProgramStatus,
	isProgramStatusReply,
} from "/home/malachi/pi/packages/tui/src/program-status.ts";
import {
	formatProgramResume,
	formatProgramResumeClear,
	takeProgramResumeToken,
} from "/home/malachi/pi/packages/tui/src/program-resume.ts";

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

/** Run `fn` and record either its value or the fact that it threw. */
function attempt(fn) {
	try {
		return { ok: true, value: fn() };
	} catch {
		return { ok: false };
	}
}

/** Every conversion result for one color. */
function conversions(color) {
	return {
		rgb: colorToRgb(color),
		hex: colorToHex(color),
		oklch: colorToOklch(color),
		okhsl: colorToOkhsl(color),
		fg256: foregroundAnsi(color, "256color"),
		fgTrue: foregroundAnsi(color, "truecolor"),
		bg256: backgroundAnsi(color, "256color"),
		bgTrue: backgroundAnsi(color, "truecolor"),
	};
}

const ATTRIBUTE_KEYS = ["bold", "dim", "italic", "underline", "inverse", "strikethrough"];

/** The attribute set of a 6-bit mask, in the shape `styleText` accepts. */
function attributes(mask) {
	const options = {};
	for (let index = 0; index < ATTRIBUTE_KEYS.length; index++) {
		if ((mask >> index) & 1) options[ATTRIBUTE_KEYS[index]] = true;
	}
	return options;
}

export async function generate() {
	const random = mulberry32(0xc0105);

	// Exhaustive: all 256 indexed colours through every conversion.
	const indexed = [];
	for (let index = 0; index < 256; index++) {
		indexed.push({ index, ...conversions(indexedColor(index)) });
	}

	// Every triple of a coarse grid plus random triples.
	const gridValues = [0, 1, 17, 64, 128, 192, 254, 255];
	const rgbCases = [];
	for (const r of gridValues) {
		for (const g of gridValues) {
			for (const b of gridValues) rgbCases.push({ r, g, b });
		}
	}
	for (let index = 0; index < 2000; index++) {
		rgbCases.push({
			r: Math.floor(random() * 256),
			g: Math.floor(random() * 256),
			b: Math.floor(random() * 256),
		});
	}
	const rgb = rgbCases.map((channels) => ({
		rgb: channels,
		...conversions(rgbColor(channels.r, channels.g, channels.b)),
	}));

	// OKLCH: a grid that includes out-of-gamut chroma, plus random values.
	const oklch = [];
	for (let l = 0; l <= 10; l++) {
		for (const c of [0, 0.02, 0.05, 0.1, 0.2, 0.3, 0.4]) {
			for (let h = 0; h < 360; h += 30) {
				oklch.push({ l: l / 10, c, h, ...conversions(oklchColor(l / 10, c, h)) });
			}
		}
	}
	for (let index = 0; index < 500; index++) {
		const l = random();
		const c = random() * 0.45;
		const h = random() * 360;
		oklch.push({ l, c, h, ...conversions(oklchColor(l, c, h)) });
	}

	// OKHSL: hue, saturation and lightness, converted straight to sRGB.
	const okhsl = [];
	for (let h = 0; h < 360; h += 30) {
		for (const s of [0, 0.25, 0.5, 0.8, 1]) {
			for (const l of [0, 0.25, 0.5, 0.75, 1]) {
				const color = okhslColor(h, s, l);
				okhsl.push({ h, s, l, rgb: color, hex: colorToHex(color) });
			}
		}
	}
	for (let index = 0; index < 300; index++) {
		const h = random() * 360;
		const s = random();
		const l = random();
		const color = okhslColor(h, s, l);
		okhsl.push({ h, s, l, rgb: color, hex: colorToHex(color) });
	}

	// Constructor validation: same accept/reject boundary as the original's throws.
	const constructors = [];
	const constructorCases = [
		{ name: "indexed", args: [0] },
		{ name: "indexed", args: [255] },
		{ name: "indexed", args: [256] },
		{ name: "indexed", args: [-1] },
		{ name: "indexed", args: [1.5] },
		{ name: "indexed", args: [Number.NaN] },
		{ name: "indexed", args: [Number.POSITIVE_INFINITY] },
		{ name: "rgb", args: [0, 0, 0] },
		{ name: "rgb", args: [255, 255, 255] },
		{ name: "rgb", args: [1.5, 2.25, 3] },
		{ name: "rgb", args: [-1, 0, 0] },
		{ name: "rgb", args: [256, 0, 0] },
		{ name: "rgb", args: [Number.NaN, 0, 0] },
		{ name: "rgb", args: [0, Number.POSITIVE_INFINITY, 0] },
		{ name: "oklch", args: [0, 0, 0] },
		{ name: "oklch", args: [1, 0.4, 0] },
		{ name: "oklch", args: [0.5, 0.2, 360] },
		{ name: "oklch", args: [0.5, 0.2, 720] },
		{ name: "oklch", args: [0.5, 0.2, -30] },
		{ name: "oklch", args: [0.5, 0.2, -750] },
		{ name: "oklch", args: [1.1, 0.2, 0] },
		{ name: "oklch", args: [-0.1, 0.2, 0] },
		{ name: "oklch", args: [0.5, -0.2, 0] },
		{ name: "oklch", args: [0.5, 0.2, Number.NaN] },
		{ name: "okhsl", args: [0, 0, 0] },
		{ name: "okhsl", args: [360, 1, 1] },
		{ name: "okhsl", args: [-390, 0.5, 0.5] },
		{ name: "okhsl", args: [30, 1.1, 0.5] },
		{ name: "okhsl", args: [30, -0.1, 0.5] },
		{ name: "okhsl", args: [30, 0.5, 1.1] },
		{ name: "okhsl", args: [30, 0.5, -0.1] },
		{ name: "okhsl", args: [Number.NaN, 0.5, 0.5] },
	];
	// JSON has no NaN or Infinity, so non-finite arguments are recorded by name.
	const encodedArgs = (args) => args.map((value) => (Number.isFinite(value) ? value : String(value)));
	for (const { name, args } of constructorCases) {
		const [a, b, c] = args;
		const construct =
			name === "indexed"
				? () => indexedColor(a)
				: name === "rgb"
					? () => rgbColor(a, b, c)
					: name === "oklch"
						? () => oklchColor(a, b, c)
						: () => okhslColor(a, b, c);
		constructors.push({ name, args: encodedArgs(args), ...attempt(construct) });
	}

	// parseColor: hex, oklch and okhsl syntax, plus everything the patterns must reject.
	const parse = [];
	const parseInputs = [
		"#000",
		"#fff",
		"#FFF",
		"#f00",
		"#0f0",
		"#00f",
		"#abc",
		"#ABC",
		"#123456",
		"#ffffff",
		"#aBcDeF",
		"#000000",
		"#0000",
		"#12345",
		"#1234567",
		"#ggg",
		"#12",
		"#",
		"",
		"fff",
		" #fff",
		"#fff ",
		"#ff00",
		"#12345z",
		"oklch(0.5 0.2 120)",
		"OKLCH(0.5 0.2 120)",
		"oklch( 0.5 0.2 120 )",
		"oklch(50% 0.2 120)",
		"oklch(50% 0.2 120deg)",
		"oklch(50% 0.2 120DEG)",
		"oklch(100% 0 0)",
		"oklch(0% 0.3 150)",
		"oklch(100% 0.3 150)",
		"oklch(0 0 0)",
		"oklch(1 0.4 360)",
		"oklch(0.5 0.2 -30)",
		"oklch(0.5 0.2 -750)",
		"oklch(0.5 0.2 720)",
		"oklch(.5 .2 120)",
		"oklch(5. .2 120)",
		"oklch(-0.5 0.2 120)",
		"oklch(+0.5 0.2 120)",
		"oklch(5e-1 2e-1 1.2e2)",
		"oklch(5E-1 2E-1 1.2E2)",
		"oklch(0.5 0.2 120",
		"oklch 0.5 0.2 120)",
		"oklch()",
		"oklch(0.5)",
		"oklch(0.5 0.2)",
		"oklch(0.5 0.2 120 0.5)",
		"oklch(0.5,0.2,120)",
		"oklch(0.5 0.2 120) ",
		" oklch(0.5 0.2 120)",
		"oklch(\t0.5\t0.2\t120\t)",
		"oklch(\u00a00.5 0.2 120\u3000)",
		"oklch(0.5% 0.2 120)",
		"oklch(0.5 0.2 120%% )",
		"oklch(0.5de g 0.2 120)",
		"oklch(0.5 0.2 120deg deg)",
		"oklch(0.5 0.2 deg 120)",
		"oklch(0.5 0.2 120deg)",
		"oklch(--0.5 0.2 120)",
		"oklch(0.5 0.2 12e)",
		"oklch(0.5 0.2 1e+2)",
		"oklch(0.5 0.2 1e-2)",
		"oklch(0.5 0.2 e2)",
		"okhsl(120 0.5 0.5)",
		"OKHSL(120 0.5 0.5)",
		"okhsl(120deg 0.5 0.5)",
		"okhsl(120DEG 50% 50%)",
		"okhsl(120 50% 50%)",
		"okhsl(120 0.5 50%)",
		"okhsl( 120 0.5 0.5 )",
		"okhsl(-390 0.5 0.5)",
		"okhsl(750 1 1)",
		"okhsl(120 1.5 0.5)",
		"okhsl(120 0.5 1.5)",
		"okhsl(120 0.5)",
		"okhsl(120 0.5 0.5 0.5)",
		"okhsl(120, 0.5, 0.5)",
		"okhsl(120 0.5 0.5) ",
		"okhsl(120% 0.5 0.5)",
		"okhsl(120 0.5 0.5deg)",
		"okhsl(1.2e2 5e-1 5e-1)",
		"hsl(120 0.5 0.5)",
		"rgb(1 2 3)",
		"oklch(0.5 0.2 120)\u0000",
		"navy",
		"transparent",
	];
	for (const input of parseInputs) {
		parse.push({ input, ...attempt(() => parseColor(input)) });
	}

	// The numeric branch of parseColor (`string | number`): only integers 0-255 pass.
	const parseNumbers = [];
	for (const input of [0, 1, 15, 128, 255, 256, -1, 1.5, Number.NaN, Number.POSITIVE_INFINITY]) {
		parseNumbers.push({ input: String(input), ...attempt(() => parseColor(input)) });
	}

	// styleText: every attribute combination, then a colour sweep, across both terminal modes.
	const styles = [];
	const texts = ["", "hello", "multi word", "日本語"];
	for (let mask = 0; mask < 64; mask++) {
		for (const mode of ["256color", "truecolor"]) {
			const options = { ...attributes(mask), fg: indexedColor(1), bg: indexedColor(4) };
			styles.push({ text: texts[mask % texts.length], mode, options: describe(options), out: styleText(texts[mask % texts.length], options, mode) });
		}
	}
	const sweepColors = [
		indexedColor(0),
		indexedColor(9),
		indexedColor(196),
		rgbColor(10, 200, 30),
		oklchColor(0.7, 0.25, 200),
	];
	for (const fg of sweepColors) {
		for (const bg of sweepColors) {
			for (const mode of ["256color", "truecolor"]) {
				for (const mask of [0, 1, 2, 3, 4, 8, 16, 32, 63]) {
					const options = { ...attributes(mask), fg, bg };
					styles.push({ text: "text", mode, options: describe(options), out: styleText("text", options, mode) });
				}
			}
		}
	}
	// Missing colors are skipped rather than defaulted.
	for (const mode of ["256color", "truecolor"]) {
		for (const options of [{}, { fg: indexedColor(9) }, { bg: indexedColor(9) }, { bold: true, underline: true }]) {
			styles.push({ text: "x", mode, options: describe(options), out: styleText("x", options, mode) });
		}
	}

	// styleTextWithAnsi: precomputed escapes, including sequences that are not colour codes.
	const styleWithAnsi = [];
	const ansiCases = [
		[undefined, undefined, {}],
		["\x1b[31m", undefined, {}],
		[undefined, "\x1b[41m", {}],
		["\x1b[31m", "\x1b[41m", {}],
		["\x1b[38;5;9m", "\x1b[48;5;9m", { bold: true }],
		["\x1b[38;2;1;2;3m", "\x1b[48;2;4;5;6m", { dim: true }],
		["\x1b[91m", "\x1b[101m", { bold: true, dim: true, italic: true, underline: true, inverse: true, strikethrough: true }],
		["", "", {}],
		["", "\x1b[41m", { italic: true }],
		["\x1b[31m", "", { inverse: true }],
		["\x1b[31m", undefined, { strikethrough: true }],
		["\x1b[1m\x1b[31m", undefined, { dim: true }],
	];
	for (const [fgAnsi, bgAnsi, options] of ansiCases) {
		styleWithAnsi.push({
			fg: fgAnsi ?? null,
			bg: bgAnsi ?? null,
			options,
			out: styleTextWithAnsi("styled", fgAnsi, bgAnsi, options),
		});
	}

	// mixColors across both spaces and every interesting amount.
	const mixes = [];
	const mixColorsSet = [
		indexedColor(0),
		indexedColor(9),
		indexedColor(15),
		indexedColor(196),
		rgbColor(10, 200, 30),
		oklchColor(0.5, 0.2, 30),
		oklchColor(0.8, 0.05, 300),
		oklchColor(0.5, 0, 0),
		oklchColor(0.2, 0.15, 200),
	];
	for (const first of mixColorsSet) {
		for (const second of mixColorsSet) {
			for (const space of ["oklch", "srgb"]) {
				for (const amount of [0, 0.25, 0.5, 0.75, 1]) {
					const color = mixColors(first, second, amount, space);
					mixes.push({
						first,
						second,
						amount,
						space,
						out: color,
						hex: colorToHex(color),
						rgb: colorToRgb(color),
					});
				}
			}
		}
	}
	for (let index = 0; index < 200; index++) {
		const first = rgbColor(Math.floor(random() * 256), Math.floor(random() * 256), Math.floor(random() * 256));
		const second = oklchColor(random(), random() * 0.4, random() * 360);
		const amount = random();
		for (const space of ["oklch", "srgb"]) {
			const color = mixColors(first, second, amount, space);
			mixes.push({ first, second, amount, space, out: color, hex: colorToHex(color), rgb: colorToRgb(color) });
		}
	}
	// Mixing with a gray: the achromatic side must borrow the chromatic side's hue, so the two
	// orders differ only by the rotation they do not perform.
	for (const gray of [rgbColor(0, 0, 0), rgbColor(128, 128, 128), rgbColor(255, 255, 255), oklchColor(0.5, 0, 0)]) {
		for (const hue of [30, 120, 200, 300]) {
			const chromatic = oklchColor(0.6, 0.15, hue);
			for (const amount of [0, 0.5, 1]) {
				for (const [first, second] of [[gray, chromatic], [chromatic, gray]]) {
					const color = mixColors(first, second, amount, "oklch");
					mixes.push({
						first,
						second,
						amount,
						space: "oklch",
						out: color,
						hex: colorToHex(color),
						rgb: colorToRgb(color),
					});
				}
			}
		}
	}

	// The default space, and the amount validation.
	const defaultMix = mixColors(indexedColor(1), indexedColor(2), 0.5);
	mixes.push({
		first: indexedColor(1),
		second: indexedColor(2),
		amount: 0.5,
		space: "oklch",
		out: defaultMix,
		hex: colorToHex(defaultMix),
		rgb: colorToRgb(defaultMix),
		note: "default space",
	});
	for (const amount of [-0.1, 1.1, Number.NaN, Number.POSITIVE_INFINITY]) {
		mixes.push({
			first: indexedColor(1),
			second: indexedColor(2),
			amount: String(amount),
			space: "oklch",
			...attempt(() => mixColors(indexedColor(1), indexedColor(2), amount)),
		});
	}

	// parseTerminalColorSchemeReport: OSC 997 replies, repeated and malformed.
	const schemes = [];
	const schemeInputs = [
		"\x1b[?997;1n",
		"\x1b[?997;2n",
		"\x1b[?997;1n\x1b[?997;1n",
		"\x1b[?997;2n\x1b[?997;2n",
		"\x1b[?997;1n\x1b[?997;2n",
		"\x1b[?997;0n",
		"\x1b[?997;3n",
		"\x1b[?997;n",
		"\x1b[?997n",
		"\x1b[997;1n",
		"\x1b[?997;1N",
		"\x1b[?997;1n ",
		" \x1b[?997;1n",
		"997;1",
		"",
		"\x1b[?997;12n",
		"\x1b[?997;1nx",
		"\x1b[?997;1n\x1b[?997;0n",
		"\x1b[?1000;1n",
	];
	for (const input of schemeInputs) {
		schemes.push({ input, scheme: parseTerminalColorSchemeReport(input) ?? null });
	}

	// parseOscColorResponse: OSC 10/11/4 replies in every format terminals emit.
	const oscReplies = [];
	const oscInputs = [
		"\x1b]10;rgb:ffff/ffff/ffff\x07",
		"\x1b]11;rgb:0000/0000/0000\x1b\\",
		"\x1b]10;#ffffff\x07",
		"\x1b]11;#123456\x1b\\",
		"\x1b]4;1;rgb:cdcd/0000/0000\x07",
		"\x1b]4;255;#abcdef\x1b\\",
		"\x1b]4;999;rgb:0001/0002/0003\x07",
		"\x1b]10;rgb:cdcd/0000/0000\x07",
		"\x1b]10;rgb:cd/00/00\x07",
		"\x1b]10;rgba:cdcd/0000/0000\x07",
		"\x1b]11;rgb: cdcd / 0000 / 0000 \x07",
		"\x1b]10;#CDCDEF\x07",
		"\x1b]10;#abcdef123456\x07",
		"\x1b]10;#abc\x07",
		"\x1b]10;notacolor\x07",
		"\x1b]10;rgb:gggg/0000/0000\x07",
		"\x1b]10;rgb:cdcd/0000\x07",
		"\x1b]12;rgb:cdcd/0000/0000\x07",
		"\x1b]10;rgb:cdcd/0000/0000\x1b\\",
		"\x1b]10;rgb:cdcd/0000/0000",
		"\x1b]10;rgb:cdcd/0000/0000\x07extra",
		"\x1b[?997;1n",
		"",
		"\x1b]10;rgb:ffff/ffff/ffff\x1b\\",
		"\x1b]10;rgb:/0000/0000\x07",
		"\x1b]10;#\x07",
		"\x1b]4;0;#000000\x07",
	];
	for (const input of oscInputs) {
		const parsed = parseOscColorResponse(input);
		oscReplies.push({
			input,
			target: parsed === undefined ? null : typeof parsed.target === "number" ? parsed.target : parsed.target,
			rgb: parsed?.rgb ?? null,
		});
	}

	// formatProgramStatus: every state, an app name, a blocked kind, and message handling.
	const programStatus = [];
	const statuses = [
		{ state: "idle" },
		{ state: "working" },
		{ state: "blocked" },
		{ state: "done" },
		{ state: "error" },
		{ state: "clear" },
		{ state: "working", app: "pi" },
		{ state: "working", app: "pi-coding-agent" },
		{ state: "working", app: "not an app" },
		{ state: "working", app: "" },
		{ state: "working", app: "x".repeat(32) },
		{ state: "working", app: "x".repeat(33) },
		{ state: "working", app: "PI_2.0+build-1" },
		{ state: "working", app: "café" },
		{ state: "blocked", kind: "permission" },
		{ state: "blocked", kind: "question" },
		{ state: "blocked", kind: "auth" },
		{ state: "blocked", kind: "auth", app: "pi", message: "Allow access to ~/.ssh" },
		{ state: "blocked", message: "waiting" },
		{ state: "idle", kind: "auth" },
		{ state: "working", message: "compiling" },
		{ state: "working", message: "  padded  " },
		{ state: "working", message: "" },
		{ state: "working", message: "   " },
		{ state: "working", message: "line\nbreak" },
		{ state: "working", message: "bell\u0007esc\u001b" },
		{ state: "working", message: "tab\there" },
		{ state: "working", message: "\u0000\u0001\u001f\u007f\u009f" },
		{ state: "working", message: "日本語のテキスト" },
		{ state: "working", message: "x".repeat(2047) },
		{ state: "working", message: "x".repeat(2048) },
		{ state: "working", message: "x".repeat(2049) },
		{ state: "working", message: "あ".repeat(682) },
		{ state: "working", message: "あ".repeat(683) },
		{ state: "error", app: "pi", message: "failed: exit 1" },
	];
	for (const status of statuses) {
		programStatus.push({ status, out: formatProgramStatus(status) });
	}

	// isProgramStatusReply: the query's answer format.
	const statusReplies = [];
	const replyInputs = [
		"\x1b]7501;?\x1b\\",
		"\x1b]7501;?\x07",
		"\x1b]7501;?\x1b\\",
		"\x1b]7501;?x\x1b\\",
		"\x1b]7501;?x=1;y=2\x07",
		"\x1b]7501;\x1b\\",
		"\x1b]7501;?\x1b\\x",
		"\x1b]7501;?\x1b",
		"\x1b]7500;?\x1b\\",
		"\x1b]7501;?1\x1b\\",
		"\x1b]7501;?state=working\x1b\\",
		"",
		"\x1b]7501;?\u0007\x1b\\",
	];
	for (const input of replyInputs) {
		statusReplies.push({ input, reply: isProgramStatusReply(input) });
	}

	// formatProgramResume: reportable and non-reportable commands.
	const sender = { token: "token-1", pid: 4242, time: 1700000000 };
	const resumeCommands = [];
	const commands = [
		{ argv: ["pi"] },
		{ argv: ["pi", "chat"] },
		{ argv: ["/usr/local/bin/pi", "--resume", "abc"] },
		{ argv: ["pi", "a b", "c,d"] },
		{ argv: ["pi"], cwd: "/home/user/project" },
		{ argv: ["pi"], cwd: "relative/path" },
		{ argv: ["pi"], cwd: "" },
		{ argv: ["pi"], cwd: "/" },
		{ argv: ["pi"], cwd: "/home/user/project" },
		{ argv: [] },
		{ argv: [""] },
		{ argv: ["--flag"] },
		{ argv: ["./pi"] },
		{ argv: ["bin/pi"] },
		{ argv: ["pi\nchat"] },
		{ argv: ["pi", "bell\u0007"] },
		{ argv: ["pi", "del\u007f\u009f"] },
		{ argv: ["pi", "日本語"] },
		{ argv: ["pi", "\u{1f600}"] },
		{ argv: Array.from({ length: 64 }, (_unused, index) => `arg${index}`) },
		{ argv: Array.from({ length: 65 }, (_unused, index) => `arg${index}`) },
		{ argv: ["pi", "x".repeat(2048)] },
		{ argv: ["pi", "x".repeat(1500)] },
		{ argv: ["/", ""] },
		{ argv: ["pi"], cwd: "/tmp/\u0000" },
	];
	for (const command of commands) {
		const out = formatProgramResume(command, sender);
		resumeCommands.push({
			argv: command.argv,
			cwd: command.cwd ?? null,
			out: out ?? null,
		});
	}

	// formatProgramResumeClear, and the sender omits nothing.
	const resumeClear = [];
	for (const senderCase of [
		{ token: "token-1", pid: 4242, time: 1700000000 },
		{ token: "", pid: 1, time: 0 },
		{ token: "t", pid: 0, time: 1.5 },
		{ token: "t", pid: 999999, time: 1700000000.75 },
	]) {
		resumeClear.push({ sender: senderCase, out: formatProgramResumeClear(senderCase) });
	}

	// takeProgramResumeToken: removes the variable and treats an empty value as absent.
	const resumeTokens = [];
	for (const env of [
		{ OSC7577_TOKEN: "abc" },
		{ OSC7577_TOKEN: "" },
		{},
		{ OSC7577_TOKEN: "abc", OTHER: "keep" },
		{ OSC7577_TOKEN: "abc", OSC7577_TOKEN_2: "other" },
	]) {
		const copy = { ...env };
		const token = takeProgramResumeToken(copy);
		resumeTokens.push({ env, token: token ?? null, remaining: copy });
	}

	return {
		indexed,
		rgb,
		oklch,
		okhsl,
		constructors,
		parse,
		parseNumbers,
		styles,
		styleWithAnsi,
		mixes,
		schemes,
		oscReplies,
		programStatus,
		statusReplies,
		resumeCommands,
		resumeClear,
		resumeTokens,
	};
}

/** A `TextStyle` in JSON shape: colors as their tagged value, attributes inline. */
function describe(options) {
	return {
		...options,
		fg: options.fg ?? null,
		bg: options.bg ?? null,
	};
}

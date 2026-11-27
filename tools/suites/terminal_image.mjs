// Golden values for the terminal-image module: capability detection, cell sizing, both encoders,
// the four format header parsers, and the image-line helpers.
//
// Everything is either pure (`encodeKitty`, `calculateImageCellSize`, the parsers) or driven through a
// parameter the port can also supply: `detectCapabilities` reads `process.env`, so each matrix case
// sets the variables, calls it, and restores the environment before the next case; the tmux probe is
// replaced by a function recording the answer the original would have gotten from tmux.
//
// The Kitty registry is process state, so the suite registers a fixed set of images and records
// lines referring to them; the Rust test registers the same set in the same order before asserting.

import {
	calculateImageCellSize,
	calculateImageRows,
	cropKittyImageLine,
	detectCapabilities,
	encodeITerm2,
	encodeKitty,
	getGifDimensions,
	getImageLineExtent,
	getJpegDimensions,
	getKittyImagePlacement,
	getPngDimensions,
	getWebpDimensions,
	hyperlink,
	imageFallback,
	isImageLine,
	registerKittyImageMetadata,
	renderImage,
	resetCapabilitiesCache,
	setCapabilities,
	setCellDimensions,
	stripImageSequences,
} from "/home/malachi/pi/packages/tui/src/terminal-image.ts";

/** Deterministic payload of `size` bytes, so regenerating the fixture cannot change the corpus. */
function payload(size) {
	const bytes = Buffer.alloc(size);
	for (let index = 0; index < size; index++) bytes[index] = (index * 7 + size) & 0xff;
	return bytes.toString("base64");
}

/** Base64 of a byte array, as Node's `Buffer#toString("base64")` produces. */
function base64(bytes) {
	return Buffer.from(bytes).toString("base64");
}

/** A minimal PNG: signature then an IHDR carrying `width` and `height`. */
function png(width, height) {
	const header = Buffer.alloc(24);
	header.writeUInt32BE(0x89504e47, 0);
	header.writeUInt32BE(13, 4); // IHDR length
	header.write("IHDR", 8, "latin1");
	header.writeUInt32BE(width, 16);
	header.writeUInt32BE(height, 20);
	return header;
}

/** A minimal GIF89a header. */
function gif(width, height) {
	const header = Buffer.alloc(10);
	header.write("GIF89a", 0, "latin1");
	header.writeUInt16LE(width, 6);
	header.writeUInt16LE(height, 8);
	return header;
}

/** A JPEG: SOI, an APP0 segment the walker must skip, then SOF0 with `width` and `height`. */
function jpeg(width, height) {
	const parts = [
		Buffer.from([0xff, 0xd8]),
		Buffer.from([0xff, 0xe0, 0x00, 0x10]),
		Buffer.from("JFIF\0", "latin1"),
		Buffer.from([0x01, 0x01, 0x00, 0x00, 0x01, 0x00, 0x01, 0x00, 0x00]),
		Buffer.from([0xff, 0xc0, 0x00, 0x11, 0x08]),
		Buffer.from([height >> 8, height & 0xff, width >> 8, width & 0xff]),
		Buffer.from([0x03, 1, 0x22, 0, 2, 0x11, 1, 3, 0x11, 1]),
	];
	return Buffer.concat(parts);
}

/** A RIFF/WEBP container holding `chunk` with `body`. */
function webp(chunk, body) {
	const header = Buffer.alloc(20);
	header.write("RIFF", 0, "latin1");
	header.writeUInt32LE(4 + 8 + body.length, 4);
	header.write("WEBP", 8, "latin1");
	header.write(chunk, 12, "latin1");
	header.writeUInt32LE(body.length, 16);
	return Buffer.concat([header, body]);
}

/** A lossy (`VP8 `) WebP body: frame tag, start code, then 14-bit width and height. */
function webpLossy(width, height) {
	const body = Buffer.alloc(10);
	body.writeUInt8(0x9d, 3);
	body.writeUInt8(0x01, 4);
	body.writeUInt8(0x2a, 5);
	body.writeUInt16LE(width, 6);
	body.writeUInt16LE(height, 8);
	return body;
}

/** A lossless (`VP8L`) WebP body: signature, then width-1 and height-1 in 14 bits each. */
function webpLossless(width, height) {
	const body = Buffer.alloc(20);
	body.writeUInt8(0x2f, 0);
	body.writeUInt32LE(((width - 1) & 0x3fff) | (((height - 1) & 0x3fff) << 14), 1);
	return body;
}

/** An extended (`VP8X`) WebP body: flags, then 24-bit width-1 and height-1. */
function webpExtended(width, height) {
	const body = Buffer.alloc(10);
	body.writeUIntLE(width - 1, 4, 3);
	body.writeUIntLE(height - 1, 7, 3);
	return body;
}

/** Run `fn` and record either its value or the fact that it threw. */
function attempt(fn) {
	try {
		return { ok: true, value: fn() };
	} catch {
		return { ok: false };
	}
}

/** Every variable `detectCapabilities` reads, so each case starts from a clean slate. */
const DETECTED_VARIABLES = [
	"TERM_PROGRAM",
	"TERMINAL_EMULATOR",
	"TERM",
	"COLORTERM",
	"TMUX",
	"ORCA_IMAGE_PROTOCOL",
	"KITTY_WINDOW_ID",
	"GHOSTTY_RESOURCES_DIR",
	"WEZTERM_PANE",
	"WARP_SESSION_ID",
	"WARP_TERMINAL_SESSION_UUID",
	"ITERM_SESSION_ID",
	"WT_SESSION",
	"ALACRITTY_WINDOW_ID",
	"PI_IMAGE_PROTOCOL",
	"PI_TRUE_COLOR",
	"PI_HYPERLINKS",
];

/** Detect capabilities with `env` as the whole detected environment, then restore it. */
function detectWith(environment, tmuxForwards) {
	const saved = new Map();
	for (const name of DETECTED_VARIABLES) saved.set(name, process.env[name]);
	for (const name of DETECTED_VARIABLES) {
		const value = environment[name];
		if (value === undefined) delete process.env[name];
		else process.env[name] = value;
	}
	const capabilities = detectCapabilities(tmuxForwards);
	for (const [name, value] of saved) {
		if (value === undefined) delete process.env[name];
		else process.env[name] = value;
	}
	return capabilities;
}

export async function generate() {
	// --- calculateImageCellSize ------------------------------------------------------------------
	// The grid mixes the shapes real images take (portrait, landscape, square, extreme, degenerate)
	// with the width and height limits the renderers pass, and both cell sizes a terminal replies
	// with. Both optimize modes are recorded because Kitty uses one and iTerm2 the other.
	const imageSizes = [
		[800, 600],
		[600, 800],
		[1000, 1000],
		[4000, 3000],
		[1, 1],
		[0, 0],
		[100, 5000],
		[5000, 100],
		[16, 16],
		[1920, 1080],
	];
	const maxWidths = [1, 10, 40, 80];
	const maxHeights = [undefined, 1, 5, 30];
	const cellSizes = [
		{ widthPx: 9, heightPx: 18 },
		{ widthPx: 8, heightPx: 16 },
		{ widthPx: 10, heightPx: 20 },
	];
	const cellSizes_cases = [];
	for (const [widthPx, heightPx] of imageSizes) {
		for (const maxWidthCells of maxWidths) {
			for (const maxHeightCells of maxHeights) {
				for (const cell of cellSizes) {
					for (const optimizeAspectRatio of [false, true]) {
						cellSizes_cases.push({
							image: { widthPx, heightPx },
							maxWidthCells,
							maxHeightCells: maxHeightCells ?? null,
							cell,
							optimizeAspectRatio,
							size: calculateImageCellSize(
								{ widthPx, heightPx },
								maxWidthCells,
								maxHeightCells,
								cell,
								optimizeAspectRatio,
							),
							rows: calculateImageRows({ widthPx, heightPx }, maxWidthCells, cell),
						});
					}
				}
			}
		}
	}

	// --- encodeKitty / encodeITerm2 --------------------------------------------------------------
	// Payload lengths around every interesting boundary: empty, the decoded-length arithmetic of
	// `size=`, and the 4096-character chunk limit on both sides.
	const payloads = [];
	for (const decodedBytes of [0, 1, 2, 3, 4, 5, 6, 63, 64, 100, 1000, 3071, 3072, 3073, 6144]) {
		payloads.push(payload(decodedBytes));
	}
	const kittyOptionSets = [
		{},
		{ columns: 80 },
		{ columns: 12, rows: 6 },
		{ imageId: 4294967295 },
		{ moveCursor: false },
		{ columns: 40, rows: 20, imageId: 17, moveCursor: false },
		{ columns: 40, rows: 20, imageId: 0, moveCursor: true },
		{ columns: 0, rows: 0, imageId: 0 },
	];
	const kitty = [];
	for (const data of payloads) {
		for (const options of kittyOptionSets) {
			kitty.push({
				decodedBytes: Buffer.from(data, "base64").length,
				length: data.length,
				options,
				sequence: encodeKitty(data, options),
			});
		}
	}

	const iterm2OptionSets = [
		{},
		{ width: 80 },
		{ width: "auto", height: "auto" },
		{ width: 12, height: 6, preserveAspectRatio: false },
		{ name: "photo.png" },
		{ name: "a b/é.png", inline: false },
		{ width: 40, height: "auto", name: "x", preserveAspectRatio: true, inline: true },
	];
	const iterm2 = [];
	for (const data of payloads) {
		for (const options of iterm2OptionSets) {
			iterm2.push({
				decodedBytes: Buffer.from(data, "base64").length,
				length: data.length,
				options,
				sequence: encodeITerm2(data, options),
			});
		}
	}

	// --- format headers --------------------------------------------------------------------------
	// Real headers for each format, plus the truncations and corruptions that make a parser give up.
	const headers = {
		png: [
			png(640, 480),
			png(1, 1),
			png(1920, 1080),
			png(0xffffffff, 0xffffffff),
			png(640, 480).subarray(0, 20),
			png(640, 480).subarray(0, 24),
			Buffer.from("not a png at all, but long enough"),
		],
		gif: [gif(300, 200), gif(1, 1), gif(65535, 65535), gif(300, 200).subarray(0, 9), Buffer.from("GIF88a\0\0\0\0\0\0")],
		jpeg: [
			jpeg(1920, 1080),
			jpeg(1, 1),
			jpeg(65535, 65535),
			jpeg(1920, 1080).subarray(0, 12),
			Buffer.from([0xff, 0xd8]),
			Buffer.from("\xff\xd9\0\0\0\0\0\0\0\0\0\0", "latin1"),
		],
		webp: [
			webp("VP8 ", webpLossy(640, 480)),
			webp("VP8L", webpLossless(640, 480)),
			webp("VP8X", webpExtended(640, 480)),
			webp("VP8 ", webpLossy(16383, 1)),
			webp("VP8X", webpExtended(16777216, 16777216)),
			webp("VP8L", webpLossless(1, 1)),
			webp("VP8 ", webpLossy(640, 480)).subarray(0, 20),
			webp("XXXX", Buffer.alloc(18)),
			Buffer.from("RIFF____WEBP", "latin1"),
		],
	};
	const dimensions = [];
	for (const [format, buffers] of Object.entries(headers)) {
		const parse = {
			png: getPngDimensions,
			gif: getGifDimensions,
			jpeg: getJpegDimensions,
			webp: getWebpDimensions,
		}[format];
		for (const buffer of buffers) {
			const data = base64(buffer);
			dimensions.push({ format, length: buffer.length, data, dimensions: attempt(() => parse(data)) });
		}
	}
	// Non-base64 text: the decoders must not be stricter than Node's.
	for (const data of ["", "not base64 at all", "AAAA", "😀AAAA", "YQ=="]) {
		dimensions.push({ format: "png", length: null, data, dimensions: attempt(() => getPngDimensions(data)) });
	}

	// --- image-line helpers ----------------------------------------------------------------------
	// Registered images: the lines below carry only `i=<id>` and rely on this registry for rows and
	// columns, exactly as the renderer's output does.
	const registry = [
		{ imageId: 1, columns: 40, rows: 15, widthPx: 360, heightPx: 270 },
		{ imageId: 2, columns: 3, rows: 2, widthPx: 27, heightPx: 36 },
		{ imageId: 900, columns: 80, rows: 40, widthPx: 720, heightPx: 720 },
	];
	for (const metadata of registry) registerKittyImageMetadata(metadata);

	const lines = [
		"",
		"plain text",
		"\x1b_Ga=T,f=100,q=2,i=1;AAAA\x1b\\",
		"prefix\x1b_Ga=T,f=100,q=2,i=1;AAAA\x1b\\suffix",
		"\x1b_Ga=T,f=100,q=2,c=7,r=4;AAAA\x1b\\",
		"\x1b_Ga=T,f=100,q=2,i=2;AAAA\x1b\\",
		"\x1b_Ga=T,f=100,q=2,i=900,m=1;AAAA\x1b\\\x1b_Gm=1;BBBB\x1b\\\x1b_Gm=0;CCCC\x1b\\",
		"x\x1b_Ga=T,f=100,q=2,i=1;AAAA\x1b\\y\x1b_Ga=T,f=100,q=2,i=1;BBBB\x1b\\z",
		"\x1b_Ga=T,f=100,q=2,i=404;AAAA\x1b\\",
		"\x1b_Ga=T,f=100,q=2;AAAA\x1b\\",
		"\x1b_Ga=T,f=100,q=2,i=1;unterminated",
		"\x1b[2A\x1b]1337;File=inline=1;size=4;width=10:AAAA\x07",
		"\x1b]1337;File=inline=1;size=4:AAAA\x07",
		"text\x1b]1337;File=inline=1;size=4;width=auto:AAAA\x07more",
		"\x1b[10A\x1b]1337;File=inline=1;size=4;width=20;height=auto:AAAA\x07",
		"\x1b]1337;File=inline=1;size=4;width=20;preserveAspectRatio=0:AAAA\x07",
		"\x1b[3A\x1b]1337;File=inline=1;size=4;width=5:AAAA\x07\x1b[2A\x1b]1337;File=inline=1;size=4;width=6:BBBB\x07",
		"\x1b]1337;File=inline=1;size=4;width=5:AAAA\x07unterminated",
		"\x1b]1337;File=inline=1;size=4:AAAA",
		"text\x1b[2A\x1b]1337;File=inline=1;size=4:AAAA",
		"\x1b]1337;File=width=10;inline=1:AAAA\x07",
		"\x1b]1337;File=inline=1;width=50%:AAAA\x07",
		"\x1b]1337;File=inline=1;nowidth=5;width=6:AAAA\x07",
		"\x1b]1337;File=inline=1;width=5:AAAA\x07",
		"\x1b]1337;File=inline=1;width=:AAAA\x07",
		"\x1b]1337;File=inline=1;width=10x20:AAAA\x07",
		"\x1b_Ga=T,f=100,q=2,i=1,c=0,r=0;AAAA\x1b\\",
		"\x1b_Ga=T,f=100,q=2,i=1,c=;AAAA\x1b\\",
		"\x1b_Ga=T,f=100,q=2,i=1,x=5;AAAA\x1b\\",
		"a\x1b_Gx\x1b_Gy\x1b\\b",
		"\x1b_Ga=1;AAA\x1b_GB=2;BBB\x1b" + "\\" + "tail",
		"\x1b_Ga=T;data\x1b\\ and \x1b]1337;File=inline=1:x\x07",
	];
	const lines_cases = lines.map((line) => ({
		line,
		isImageLine: isImageLine(line),
		stripped: stripImageSequences(line),
		extent: attempt(() => {
			const extent = getImageLineExtent(line);
			if (extent === undefined) return null;
			return {
				firstRow: extent.firstRow,
				lastRow: extent.lastRow,
				startCol: extent.startCol,
				// The original reports Infinity for an unreadable width, which JSON cannot carry.
				endCol: Number.isFinite(extent.endCol) ? extent.endCol : null,
			};
		}),
	}));

	// --- placements and crops --------------------------------------------------------------------
	// The lines are the ones `renderImage` emits for this registry: the transmission carries
	// `i=<id>`, and a placement must re-emit every control the terminal needs to draw it again.
	const imageLines = [
		"\x1b_Ga=T,f=100,q=2,i=1,c=40,r=15;AAAA\x1b\\",
		"text\x1b_Ga=T,f=100,q=2,i=1,c=40,r=15;AAAA\x1b\\trailing",
		"\x1b_Ga=T,f=100,q=2,i=900,m=1;AAAA\x1b\\\x1b_Gm=1;BBBB\x1b\\\x1b_Gm=0;CCCC\x1b\\",
		"\x1b_Ga=T,f=100,q=2,i=900,m=1;AAAA\x1b\\",
		"\x1b_Ga=T,f=100,q=2,i=404;AAAA\x1b\\",
		"\x1b_Ga=T,f=100,q=2;AAAA\x1b\\",
	];
	const placements = imageLines.map((line) => ({
		line,
		placement: attempt(() => {
			const placement = getKittyImagePlacement(line);
			if (placement === undefined) return null;
			return {
				imageId: placement.imageId,
				transmissionBytes: placement.transmissionBytes,
				estimatedDecodedBytes: placement.estimatedDecodedBytes,
				rows: placement.rows,
				sequence: placement.sequence,
				replacementLine: placement.replacementLine,
			};
		}),
		// Every image line is also cropped at each row request a viewport can make.
		crops: [
			[0, 1],
			[0, 15],
			[7, 4],
			[14, 1],
			[15, 1],
			[-1, 1],
			[0, 0],
		].map(([hiddenRows, visibleRows]) => ({
			hiddenRows,
			visibleRows,
			line: cropKittyImageLine(line, hiddenRows, visibleRows),
		})),
	}));

	// --- hyperlink / imageFallback ------------------------------------------------------------
	// `shortenImagePath` reads the real home directory, so the paths below are absolute and outside
	// it; a `~`-prefixed case is recorded with whatever this machine's home is.
	const hyperlinks = [
		{ text: "readme", url: "https://example.test/readme" },
		{ text: "with spaces", url: "file:///tmp/a%20b.png" },
		{ text: "empty url", url: "" },
		{ text: "long", url: "x".repeat(8192) },
		{ text: "too long", url: "x".repeat(8193) },
	].map(({ text, url }) => ({ text, url, out: hyperlink(text, url) }));

	const size = { widthPx: 640, heightPx: 480 };
	const fallbackCases = [
		{ mimeType: "image/png", filename: "/tmp/a b.png", dimensions: size },
		{ mimeType: "image/png", filename: "/tmp/%41#b.png", dimensions: null },
		{ mimeType: "image/jpeg", filename: "relative.png", dimensions: size },
		{ mimeType: "image/gif", filename: null, dimensions: null },
		{ mimeType: "image/webp", filename: "/", dimensions: size },
		// The escaping boundary: every byte `pathToFileURL` treats differently from the raw path.
		{ mimeType: "image/png", filename: "/tmp/a?b=c&d+e.png", dimensions: null },
		{ mimeType: "image/png", filename: "/tmp/a~b|c^d`e{f}g[h]i<b>j\"k\\l	m.png", dimensions: null },
		{ mimeType: "image/png", filename: "/tmp/日本é.png", dimensions: null },
		{ mimeType: "image/png", filename: "/tmp//a/./b/../c.png", dimensions: null },
		{ mimeType: "image/png", filename: "/", dimensions: null },
		{ mimeType: "image/png", filename: "/tmp/", dimensions: null },
	];
	const fallbacks = [];
	for (const hyperlinksEnabled of [false, true]) {
		setCapabilities({ images: null, trueColor: false, hyperlinks: hyperlinksEnabled });
		for (const fallback of fallbackCases) {
			fallbacks.push({
				hyperlinks: hyperlinksEnabled,
				...fallback,
				out: imageFallback(
					fallback.mimeType,
					fallback.dimensions ?? undefined,
					fallback.filename ?? undefined,
				),
			});
		}
	}

	// --- renderImage ---------------------------------------------------------------------------
	// Composition of the sizing and the encoders, for both protocols, at the cell size the renderer
	// uses. The option matrix covers the defaults and each override.
	const renderCases = [];
	for (const protocol of ["kitty", "iterm2"]) {
		setCapabilities({ images: protocol, trueColor: true, hyperlinks: true });
		setCellDimensions({ widthPx: 9, heightPx: 18 });
		for (const image of [
			{ widthPx: 800, heightPx: 600 },
			{ widthPx: 64, heightPx: 64 },
			{ widthPx: 3000, heightPx: 1000 },
		]) {
			for (const options of [
				{},
				{ maxWidthCells: 20 },
				{ maxWidthCells: 40, maxHeightCells: 10 },
				{ maxWidthCells: 80, imageId: 7, moveCursor: false },
				{ maxWidthCells: 80, preserveAspectRatio: false },
			]) {
				renderCases.push({
					protocol,
					image,
					options,
					rendered: attempt(() => renderImage("AAAA", image, options)),
				});
			}
		}
	}
	setCellDimensions({ widthPx: 9, heightPx: 18 });
	resetCapabilitiesCache();

	// --- detectCapabilities ----------------------------------------------------------------------
	// Each set is a whole environment: unset variables are deleted, so the cases cannot leak into one
	// another. `tmux` records what the tmux probe answers, since the suite cannot run a multiplexer.
	const environmentCases = [
		{ tmux: false },
		{ TMUX: "/tmp/tmux-1000/default,4242,0", tmux: false },
		{ TMUX: "/tmp/tmux-1000/default,4242,0", tmux: true },
		{ TMUX: "/tmp/tmux-1000/default,4242,0", KITTY_WINDOW_ID: "1", COLORTERM: "truecolor", tmux: false },
		{ TERM: "tmux-256color", COLORTERM: "24bit", tmux: true },
		{ TERM: "screen-256color", COLORTERM: "truecolor", tmux: true },
		{ TERM: "screen.xterm-256color", TMUX: "1", tmux: true },
		{ TERM_PROGRAM: "Herdr", KITTY_WINDOW_ID: "1" },
		{ TERM_PROGRAM: "herdr", COLORTERM: "truecolor", tmux: true },
		{ TERM_PROGRAM: "Rex" },
		{ TERM_PROGRAM: "orca" },
		{ TERM_PROGRAM: "Orca", ORCA_IMAGE_PROTOCOL: "kitty" },
		{ TERM_PROGRAM: "orca", ORCA_IMAGE_PROTOCOL: "none" },
		{ KITTY_WINDOW_ID: "1" },
		{ TERM_PROGRAM: "kitty" },
		{ TERM_PROGRAM: "ghostty" },
		{ TERM: "xterm-ghostty" },
		{ GHOSTTY_RESOURCES_DIR: "/usr/share/ghostty" },
		{ TERM_PROGRAM: "WezTerm" },
		{ WEZTERM_PANE: "2" },
		{ TERM_PROGRAM: "WarpTerminal" },
		{ WARP_SESSION_ID: "abc" },
		{ WARP_TERMINAL_SESSION_UUID: "abc" },
		{ TERM_PROGRAM: "iTerm.app" },
		{ ITERM_SESSION_ID: "w0t0p0:0" },
		{ ITERM_SESSION_ID: "w0t0p0:0", TERM_PROGRAM: "ghostty" },
		{ WT_SESSION: "abc" },
		{ TERM: "alacritty" },
		{ ALACRITTY_WINDOW_ID: "1" },
		{ TERM_PROGRAM: "vscode", COLORTERM: "truecolor" },
		{ TERM_PROGRAM: "zed" },
		{ TERMINAL_EMULATOR: "JetBrains-JediTerm" },
		{ TERMINAL_EMULATOR: "jetbrains-jediterm", TERM_PROGRAM: "vscode" },
		{ TERM: "xterm-direct" },
		{ TERM: "xterm-256color", COLORTERM: "truecolor" },
		{ TERM: "xterm-256color" },
		{ PI_IMAGE_PROTOCOL: "kitty" },
		{ PI_IMAGE_PROTOCOL: "ITerm2" },
		{ PI_IMAGE_PROTOCOL: "none" },
		{ PI_IMAGE_PROTOCOL: "0" },
		{ PI_IMAGE_PROTOCOL: "yes" },
		{ KITTY_WINDOW_ID: "1", PI_IMAGE_PROTOCOL: "none" },
		{ KITTY_WINDOW_ID: "1", PI_TRUE_COLOR: "0" },
		{ KITTY_WINDOW_ID: "1", PI_TRUE_COLOR: "1" },
		{ TERM: "xterm-256color", PI_TRUE_COLOR: "1" },
		{ TERM: "xterm-256color", PI_TRUE_COLOR: "yes" },
		{ TERM: "xterm-256color", PI_HYPERLINKS: "1" },
		{ TERM: "xterm-256color", PI_HYPERLINKS: "0" },
		{ TERM: "xterm-256color", PI_HYPERLINKS: "" },
		{ TMUX: "1", PI_HYPERLINKS: "1", tmux: false },
		{ TMUX: "1", PI_HYPERLINKS: "0", tmux: true },
		{ KITTY_WINDOW_ID: "1", PI_IMAGE_PROTOCOL: "iterm2", PI_TRUE_COLOR: "0", PI_HYPERLINKS: "0" },
		{ TERM_PROGRAM: "herdr", PI_HYPERLINKS: "0" },
	];

	// Every case is also recorded with `process.platform` answering win32 and linux, because the
	// original branches on it (`isWindowsConsole`) and the port takes it as a parameter.
	const capabilities = [];
	for (const { tmux = false, ...env } of environmentCases) {
		const record = {};
		for (const platform of ["linux", "win32"]) {
			const savedPlatform = process.platform;
			Object.defineProperty(process, "platform", { value: platform, configurable: true });
			record[platform] = detectWith(env, () => tmux);
			Object.defineProperty(process, "platform", { value: savedPlatform, configurable: true });
		}
		capabilities.push({ env, tmux, linux: record.linux, win32: record.win32 });
	}

	return {
		cellSizes: cellSizes_cases,
		kitty,
		iterm2,
		dimensions,
		lines: lines_cases,
		placements,
		hyperlinks,
		fallbacks,
		render: renderCases,
		registry,
		capabilities,
	};
}
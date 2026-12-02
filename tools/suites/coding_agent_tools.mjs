// Golden values for the coding agent's file tools and shared leaf utilities.
//
// The suite imports the real TypeScript modules from `packages/coding-agent/src` (Node 26 strips the
// types) and records what they return. Every expectation in `crates/dpi-coding-agent/tests/
// coding_agent_tools.rs` comes from here, so the Rust assertions are about the original's behaviour
// rather than about a reading of it.
//
// What it covers, and why each group is here:
//
//   1. `truncate` - the two independent limits, the partial tail line, and the UTF-16 rules
//      `sliceHead`/`sliceTail`/`truncateLine` use.
//   2. `json` - comments and trailing commas, including the two quirks of the expressions: an
//      unterminated string is not a string, and a backslash before a newline ends a literal.
//   3. `ansi` - stripping and the split of a streamed chunk at an unfinished sequence, over OSC,
//      CSI, private prefixes, keypad modes and every shape the expressions treat differently.
//   4. `text` - the byte order mark split.
//   5. `mime` - signature sniffing for each supported format and each way a file can fail it.
//   6. `pathUtils` - the input normalization and the lexical fold, with a fixed cwd, plus the macOS
//      name variants probed against real files in a temp directory (only the variant chosen and the
//      file name are recorded, so the fixture does not embed a random directory).
//   7. `shell` - the resolved shell configuration, the error for a missing custom shell, and the
//      display sanitizer.
//   8. `outputFiles` - a written file's content, its mode and its name's shape, and the streaming
//      writer's result.
//   9. `outputAccumulator` - scripted chunk sequences: the snapshot, the truncation totals, the temp
//      file's content and `readFullOutput` at a small limit.
//  10. `childProcess` - a real child that writes to both streams and exits non-zero.
//  11. `fileMutationQueue` - how many same-file and different-file operations are in flight at once.
//  12. `sleep` and `abort` - what each reports when the signal is already cancelled, and what a
//      resolved sleep returns.
//
// `getShellEnv` is deliberately absent: it reads the whole process environment, which a fixture
// cannot pin without controlling the test process. The Rust test asserts its PATH rule directly.

import { mkdtempSync, readFileSync, rmSync, statSync, writeFileSync, mkdirSync } from "node:fs";
import { tmpdir } from "node:os";
import { basename, join } from "node:path";

const SRC = "/home/malachi/pi/packages/coding-agent/src";

/** The recorded form of an expectation: JSON text, as the Rust side compares JSON text. */
function record(value) {
	return JSON.stringify(value);
}

/** One fixture case. */
function caseOf(name, input, expected) {
	return { name, input, expected: record(expected) };
}

/** A snapshot of a truncation result, with every member the port models. */
function truncation(result) {
	return {
		content: result.content,
		truncated: result.truncated,
		truncatedBy: result.truncatedBy,
		totalLines: result.totalLines,
		totalBytes: result.totalBytes,
		outputLines: result.outputLines,
		outputBytes: result.outputBytes,
		lastLinePartial: result.lastLinePartial,
		firstLineExceedsLimit: result.firstLineExceedsLimit,
		maxLines: result.maxLines,
		maxBytes: result.maxBytes,
	};
}

export async function generate() {
	const truncate = await import(`${SRC}/core/tools/truncate.ts`);
	const json = await import(`${SRC}/utils/json.ts`);
	const ansi = await import(`${SRC}/utils/ansi.ts`);
	const text = await import(`${SRC}/utils/text.ts`);
	const mime = await import(`${SRC}/utils/mime.ts`);
	const pathUtils = await import(`${SRC}/core/tools/path-utils.ts`);
	const shell = await import(`${SRC}/utils/shell.ts`);
	const outputFiles = await import(`${SRC}/utils/output-files.ts`);
	const accumulator = await import(`${SRC}/core/tools/output-accumulator.ts`);
	const childProcess = await import(`${SRC}/utils/child-process.ts`);
	const queue = await import(`${SRC}/core/tools/file-mutation-queue.ts`);
	const abort = await import(`${SRC}/utils/abort.ts`);
	const sleep = await import(`${SRC}/utils/sleep.ts`);

	// --- truncate ---------------------------------------------------------

	const truncateHead = [];
	const truncateTail = [];
	const truncateLine = [];
	const sliceHead = [];
	const sliceTail = [];
	const formatSize = [];

	const truncateCases = [
		{ name: "empty", content: "", options: {} },
		{ name: "single_line", content: "hello", options: {} },
		{ name: "trailing_newline", content: "a\nb\n", options: {} },
		{ name: "blank_lines", content: "a\n\n\nb", options: {} },
		{ name: "crlf_kept", content: "a\r\nb\r\n", options: {} },
		{ name: "line_limit", content: "a\nb\nc\nd", options: { maxLines: 2 } },
		{ name: "line_limit_zero", content: "a\nb", options: { maxLines: 0 } },
		{ name: "byte_limit_whole_lines", content: "aaa\nbbb\nccc", options: { maxBytes: 7 } },
		{ name: "first_line_over_limit", content: "abcdefghij\nb", options: { maxBytes: 5 } },
		{ name: "first_line_exactly_over", content: "abcdef\nb", options: { maxBytes: 5 } },
		{ name: "multibyte", content: "héllo\nwörld", options: { maxBytes: 8 } },
		{ name: "emoji", content: "😀😀\nb", options: { maxBytes: 9 } },
		{ name: "both_limits_lines_wins", content: "a\nb\nc", options: { maxLines: 2, maxBytes: 100 } },
		{ name: "both_limits_bytes_wins", content: "aaaa\nbbbb\ncccc", options: { maxLines: 3, maxBytes: 9 } },
		{ name: "tail_partial_line", content: "aa\nbbbbbbbbbb", options: { maxBytes: 6 } },
		{
			name: "tail_partial_after_blank_lines",
			content: "head\n0123456789\n\n\n",
			options: { maxBytes: 5 },
		},
		{ name: "tail_only_blank_lines", content: "0123456789\n\n", options: { maxBytes: 1 } },
		{ name: "tail_line_limit", content: "a\nb\nc\nd", options: { maxLines: 2 } },
		{ name: "tail_multibyte", content: "héllo\nwörld", options: { maxBytes: 7 } },
		{ name: "tail_single_long_line", content: "abcdefghij", options: { maxBytes: 4 } },
	];

	for (const entry of truncateCases) {
		truncateHead.push(caseOf(entry.name, entry, truncation(truncate.truncateHead(entry.content, entry.options))));
		truncateTail.push(caseOf(entry.name, entry, truncation(truncate.truncateTail(entry.content, entry.options))));
	}

	for (const [name, line, maxChars] of [
		["short", "abc", 500],
		["exact", "abcde", 5],
		["long", "abcdef", 3],
		["default_500", "x".repeat(501), undefined],
		["emoji_boundary", "a😀b", 2],
		["emoji_inside", "a😀b", 3],
		["zero", "abc", 0],
	]) {
		truncateLine.push(
			caseOf(name, { line, maxChars: maxChars ?? null }, truncate.truncateLine(line, maxChars)),
		);
	}

	for (const [name, value, units] of [
		["ascii", "abcdef", 3],
		["whole", "abc", 10],
		["zero", "abc", 0],
		["pair_split", "a😀bc", 2],
		["pair_whole", "a😀bc", 3],
		["tail_pair_split", "abc😀", 2],
		["tail_pair_whole", "abc😀", 3],
		["multibyte", "héllo", 2],
	]) {
		sliceHead.push(caseOf(name, { text: value, units }, truncate.sliceHead(value, units)));
		sliceTail.push(caseOf(name, { text: value, units }, truncate.sliceTail(value, units)));
	}

	for (const bytes of [
		0, 1, 512, 1023, 1024, 1025, 1280, 1536, 2048, 10240, 51200, 1048575, 1048576, 1572864,
		10485760,
	]) {
		formatSize.push(caseOf(String(bytes), { bytes }, truncate.formatSize(bytes)));
	}

	// --- json -------------------------------------------------------------

	const comments = [
		["plain", '{"a":1}'],
		["line_comment", '// lead\n{"a":1}'],
		["comment_after_value", '{"a":1 // one\n}'],
		["comment_between_entries", '{\n  "a": 1, // one\n  "b": 2\n}'],
		["slashes_in_string", '{"url":"https://example.com/a//b"}'],
		["escaped_quote", '{"a":"say \\"hi\\" // not a comment"}'],
		["trailing_comma_object", '{"a":1,}'],
		["trailing_comma_array", "[1, 2, ]"],
		["trailing_comma_whitespace", '{\n  "a": 1,\n  \n}'],
		["trailing_comma_then_comment", '{"a":1,// done\n}'],
		["double_comma", "[1,,]"],
		["unterminated_string", '{"a": "x // y'],
		["backslash_before_newline", '{"a":"x\\\ny"}'],
		["comment_at_eof", "{}// end"],
		["crlf_comment", '// a\r\n{"b":2}'],
		["nested", '{"a":[1,2,{"b":"c",},],}'],
	];
	const stripJsonComments = comments.map(([name, input]) =>
		caseOf(name, { input }, json.stripJsonComments(input)),
	);

	// --- ansi -------------------------------------------------------------

	const ansiCases = [
		["sgr", "a\u001b[31mred\u001b[0m"],
		["sgr_truecolor", "\u001b[38;2;1;2;3mx\u001b[m"],
		["osc_bel", "\u001b]0;title\u0007x"],
		["osc_st", "\u001b]8;;https://x\u001b\\link\u001b]8;;\u001b\\"],
		["osc_unterminated", "a\u001b]0;title"],
		["mouse", "\u001b[<35;59;1M"],
		["private_prefix_question", "\u001b[?25lhide\u001b[?25h"],
		["keypad_equal", "\u001b=5"],
		["keypad_greater", "\u001b>7"],
		["csi_no_final", "a\u001b[1"],
		["csi_digits_long", "\u001b[12345m"],
		["csi_intermediates", "\u001b[1;2H"],
		["c8_introducer", "\u009b2Jx"],
		["c8_st", "\u001b]0;t\u009cx"],
		["plain", "plain text"],
		["bel_without_introducer", "a\u0007b"],
		["backslash_escape_not_st", "a\u001b\\b"],
		["truncated_osc_c8", "\u001b]0;t"],
		["charset", "\u001b(0x"],
		["empty", ""],
	];
	const stripAnsi = ansiCases.map(([name, input]) => caseOf(name, { input }, ansi.stripAnsi(input)));
	const splitIncomplete = ansiCases.map(([name, input]) =>
		caseOf(name, { input }, ansi.splitIncompleteAnsiSuffix(input)),
	);
	splitIncomplete.push(
		caseOf("long_tail", { input: `${"x".repeat(300)}\u001b[1;2` }, ansi.splitIncompleteAnsiSuffix(`${"x".repeat(300)}\u001b[1;2`)),
		caseOf("just_esc", { input: "abc\u001b" }, ansi.splitIncompleteAnsiSuffix("abc\u001b")),
		caseOf("osc_at_end_of_window", { input: `${"y".repeat(300)}\u001b]0;t` }, ansi.splitIncompleteAnsiSuffix(`${"y".repeat(300)}\u001b]0;t`)),
	);

	// --- text -------------------------------------------------------------

	const splitBom = [];
	const stripBom = [];
	for (const [name, value] of [
		["none", "plain"],
		["bom", "\uFEFF{}"],
		["bom_only", "\uFEFF"],
		["empty", ""],
		["bom_inside", "a\uFEFFb"],
	]) {
		splitBom.push(caseOf(name, { input: value }, text.splitBom(value)));
		stripBom.push(caseOf(name, { input: value }, text.stripBom(value)));
	}

	// --- mime -------------------------------------------------------------

	const pngSignature = [0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a];
	const pngHeader = (chunks) => {
		const bytes = [...pngSignature, 0, 0, 0, 13, 0x49, 0x48, 0x44, 0x52, ...new Array(13).fill(0), 0, 0, 0, 0];
		for (const chunk of chunks) bytes.push(...chunk);
		return Buffer.from(bytes);
	};
	const chunk = (type, length = 0) => [0, 0, 0, length, ...Buffer.from(type), ...new Array(length + 4).fill(0)];

	const bmp = (overrides = {}) => {
		const bytes = Buffer.alloc(64);
		bytes.write("BM", 0);
		bytes.writeUInt32LE(overrides.fileSize ?? 64, 2);
		bytes.writeUInt32LE(overrides.dataOffset ?? 54, 10);
		bytes.writeUInt32LE(overrides.headerSize ?? 40, 14);
		bytes.writeUInt16LE(overrides.planes ?? 1, 26);
		bytes.writeUInt16LE(overrides.bpp ?? 24, 28);
		return bytes;
	};

	const mimeCases = [
		["jpeg", Buffer.from([0xff, 0xd8, 0xff, 0xe0, 0x00, 0x10])],
		["jpeg_lossless", Buffer.from([0xff, 0xd8, 0xff, 0xf7, 0x00])],
		["png", pngHeader([])],
		["png_with_idat", pngHeader([chunk("IDAT", 4)])],
		["apng", pngHeader([chunk("acTL", 4), chunk("IDAT", 4)])],
		["apng_after_idat", pngHeader([chunk("IDAT", 4), chunk("acTL", 4)])],
		["png_bad_ihdr_length", Buffer.concat([Buffer.from(pngSignature), Buffer.from([0, 0, 0, 12]), Buffer.from("IHDR"), Buffer.alloc(24)])],
		["png_truncated", Buffer.from(pngSignature)],
		["gif87", Buffer.from("GIF87aconfusing")],
		["gif89", Buffer.from("GIF89a")],
		["webp", Buffer.concat([Buffer.from("RIFF"), Buffer.alloc(4), Buffer.from("WEBPVP8 "), Buffer.alloc(4)])],
		["riff_not_webp", Buffer.concat([Buffer.from("RIFF"), Buffer.alloc(4), Buffer.from("WAVE")])],
		["bmp", bmp()],
		["bmp_palette", bmp({ headerSize: 12, bpp: 8, dataOffset: 30 })],
		["bmp_wrong_planes", bmp({ planes: 2 })],
		["bmp_wrong_bpp", bmp({ bpp: 7 })],
		["bmp_offset_inside_header", bmp({ dataOffset: 20 })],
		["bmp_offset_past_size", bmp({ fileSize: 40, dataOffset: 54 })],
		["bmp_short", Buffer.from("BMxxxx")],
		["empty", Buffer.alloc(0)],
		["text", Buffer.from("hello world")],
	];
	const detectMime = mimeCases.map(([name, bytes]) =>
		caseOf(name, { bytesBase64: bytes.toString("base64") }, mime.detectSupportedImageMimeType(bytes)),
	);

	// --- path utilities ---------------------------------------------------

	const expandPath = [];
	const resolveToCwd = [];
	for (const [name, input] of [
		["plain", "file.txt"],
		["absolute", "/tmp/file.txt"],
		["at_prefix", "@src/index.ts"],
		["tilde", "~/notes.md"],
		["tilde_only", "~"],
		["unicode_space", "a\u00A0b\u202Fc.txt"],
		["dot_segments", "./a/./b/../c.txt"],
		["file_url", "file:///tmp/a%20b.txt"],
	]) {
		expandPath.push(caseOf(name, { input }, pathUtils.expandPath(input)));
		resolveToCwd.push(caseOf(name, { input, cwd: "/work/project" }, pathUtils.resolveToCwd(input, "/work/project")));
	}
	resolveToCwd.push(
		caseOf("cwd_with_at", { input: "b.txt", cwd: "@/work" }, pathUtils.resolveToCwd("b.txt", "@/work")),
		caseOf("cwd_relative_input_absolute", { input: "/abs/x", cwd: "/work" }, pathUtils.resolveToCwd("/abs/x", "/work")),
		caseOf("cwd_with_dotdot", { input: "../x", cwd: "/work/a/b" }, pathUtils.resolveToCwd("../x", "/work/a/b")),
	);

	// A relative base resolves against the process's working directory, which differs between the
	// suite and the Rust test, so that prefix is replaced by a marker on both sides.
	const cwdToken = (value) => {
		const prefix = `${process.cwd()}/`;
		return value.startsWith(prefix) ? `<cwd>${value.slice(prefix.length - 1)}` : value;
	};
	const tokenizedResolveToCwd = resolveToCwd.map((entry) => ({
		...entry,
		expected: record(cwdToken(JSON.parse(entry.expected))),
	}));

	// The variants are probed against real files; only the variant and the file name are recorded.
	const root = mkdtempSync(join(tmpdir(), "pi-path-oracle-"));
	const variantDir = join(root, "variants");
	mkdirSync(variantDir);
	const narrow = "shot 10.30\u202FAM.png";
	const curly = "Capture d\u2019écran.png";
	writeFileSync(join(variantDir, narrow), "");
	writeFileSync(join(variantDir, curly), "");
	writeFileSync(join(variantDir, "plain.txt"), "");
	const resolveReadPath = [];
	for (const [name, typed] of [
		["exact", "plain.txt"],
		["screenshot", "shot 10.30 AM.png"],
		["curly", "Capture d'écran.png"],
		["missing", "not-there.txt"],
	]) {
		const resolved = pathUtils.resolveReadPath(typed, variantDir);
		const chosen = basename(resolved);
		const exists = await pathUtils.pathExists(resolved);
		const variant = chosen === typed ? "exact" : chosen === narrow ? "screenshot" : chosen === curly ? "curly" : "missing";
		resolveReadPath.push(caseOf(name, { path: typed }, { variant, name: chosen, exists }));
	}
	for (const [name, relative] of [
		["absent", "absent.txt"],
		["present", "plain.txt"],
	]) {
		resolveReadPath.push(
			caseOf(`pathExists_${name}`, { path: relative }, { exists: await pathUtils.pathExists(join(variantDir, relative)) }),
		);
	}
	rmSync(root, { recursive: true, force: true });

	// --- shell ------------------------------------------------------------

	const resolvedShell = shell.getShellConfig();
	const shellConfig = [
		caseOf(
			"default",
			{ custom: null },
			{
				shell: resolvedShell.shell,
				args: resolvedShell.args,
				commandTransport: resolvedShell.commandTransport ?? "argv",
			},
		),
	];
	let missingShell = null;
	try {
		shell.getShellConfig("/definitely/not/a/shell");
	} catch (error) {
		missingShell = error.message;
	}
	shellConfig.push(caseOf("missing_custom", { custom: "/definitely/not/a/shell" }, missingShell));
	shellConfig.push(
		caseOf("custom_present", { custom: "/bin/bash" }, {
			shell: "/bin/bash",
			args: ["-c"],
			commandTransport: shell.getShellConfig("/bin/bash").commandTransport ?? "argv",
		}),
	);

	const sanitizeBinaryOutput = [];
	for (const [name, input] of [
		["controls", "a\u0000b\u0007c\u001bd"],
		["keeps_tab_newline_cr", "a\tb\nc\rd"],
		["interlinear", "a\uFFFBb\uFFFC"],
		["delete_kept", "a\u007fb"],
		["plain", "plain"],
	]) {
		sanitizeBinaryOutput.push(caseOf(name, { input }, shell.sanitizeBinaryOutput(input)));
	}

	// --- output files -----------------------------------------------------

	const writePrefix = "pi-oracle";
	const writeData = Buffer.from("hello");
	const writtenPath = await outputFiles.writeOutputFile(writePrefix, ".txt", writeData);
	const writtenMode = statSync(writtenPath).mode & 0o777;
	const nameShape = basename(writtenPath).replace(/[0-9a-f]{16}\.txt$/, "<random>.txt");
	const writeOutputFile = [
		caseOf("text", { prefix: writePrefix, extension: ".txt", dataBase64: writeData.toString("base64") }, {
			content: readFileSync(writtenPath, "utf8"),
			mode: writtenMode,
			nameShape,
		}),
	];
	rmSync(writtenPath, { force: true });

	const streamed = outputFiles.createOutputFileStream(writePrefix, ".log");
	streamed.write("a");
	streamed.write(new Uint8Array([98, 99]));
	const streamedResult = await streamed.close();
	const streamedPath = streamedResult.kind === "saved" ? streamedResult.path : null;
	const outputFileStream = [
		caseOf("two_writes", { prefix: writePrefix, extension: ".log" }, {
			kind: streamedResult.kind,
			content: streamedPath ? readFileSync(streamedPath, "utf8") : null,
			mode: streamedPath ? statSync(streamedPath).mode & 0o777 : null,
		}),
	];
	if (streamedPath) rmSync(streamedPath, { force: true });

	// --- output accumulator ----------------------------------------------

	const accumulatorScenario = async (name, spec) => {
		const acc = new accumulator.OutputAccumulator(spec.options ?? {});
		for (const chunk of spec.chunks) acc.append(Buffer.from(chunk, "base64"));
		if (spec.finish !== false) acc.finish();
		const snapshot = acc.snapshot({ persistIfTruncated: spec.persist ?? false });
		const fullOutputKind = snapshot.fullOutputFile?.kind ?? null;
		const lastLineBytes = acc.getLastLineBytes();
		await acc.closeTempFile();
		const savedFile = snapshot.fullOutputFile?.kind === "saved" ? readFileSync(snapshot.fullOutputFile.path, "utf8") : null;
		const full = await acc.readFullOutput(spec.readBytes ?? 1024);
		if (snapshot.fullOutputFile?.kind === "saved") rmSync(snapshot.fullOutputFile.path, { force: true });
		return caseOf(name, spec, {
			content: snapshot.content,
			truncation: truncation(snapshot.truncation),
			fullOutputKind,
			savedFile,
			lastLineBytes,
			full,
		});
	};

	const chunkOf = (value) => Buffer.from(value, "utf8").toString("base64");
	const outputAccumulator = [];
	outputAccumulator.push(
		await accumulatorScenario("small", { chunks: [chunkOf("hello\nworld\n")] }),
	);
	outputAccumulator.push(
		await accumulatorScenario("line_limit", {
			chunks: [chunkOf("a\nb\nc")],
			options: { maxLines: 2 },
		}),
	);
	outputAccumulator.push(
		await accumulatorScenario("byte_limit_partial", {
			chunks: [chunkOf("aa\nbbbbbbbbbb")],
			options: { maxBytes: 6 },
		}),
	);
	outputAccumulator.push(
		await accumulatorScenario("split_multibyte", {
			chunks: (() => {
				const bytes = Buffer.from("héllo\nwörld\n", "utf8");
				return [bytes.subarray(0, 2).toString("base64"), bytes.subarray(2, 7).toString("base64"), bytes.subarray(7).toString("base64")];
			})(),
		}),
	);
	outputAccumulator.push(
		await accumulatorScenario("incomplete_at_finish", {
			chunks: [Buffer.from([0x41, 0xe2, 0x82]).toString("base64")],
		}),
	);
	outputAccumulator.push(
		await accumulatorScenario("invalid_bytes", {
			chunks: [Buffer.from([0x41, 0xff, 0x42, 0x80]).toString("base64")],
		}),
	);
	outputAccumulator.push(
		await accumulatorScenario("rolling_tail", {
			chunks: Array.from({ length: 12 }, () => chunkOf("0123456789\n")),
			options: { maxBytes: 10 },
		}),
	);
	outputAccumulator.push(
		await accumulatorScenario("rolling_tail_read", {
			chunks: Array.from({ length: 12 }, () => chunkOf("0123456789\n")),
			options: { maxBytes: 10 },
			readBytes: 12,
		}),
	);
	outputAccumulator.push(
		await accumulatorScenario("persist_small", {
			chunks: [chunkOf("a\nb\nc")],
			options: { maxLines: 1 },
			persist: true,
		}),
	);
	outputAccumulator.push(
		await accumulatorScenario("large_file_split", {
			chunks: Array.from({ length: 40 }, (_, index) => chunkOf(`${index}:${"x".repeat(20)}\n`)),
			options: { maxBytes: 40 },
			readBytes: 30,
		}),
	);
	outputAccumulator.push(
		await accumulatorScenario("no_finish_flush", {
			chunks: [chunkOf("abc")],
			finish: false,
		}),
	);

	// --- child process ----------------------------------------------------

	const childScenario = async (name, command, args) => {
		const child = childProcess.spawnProcess(command, args, {
			stdio: ["ignore", "pipe", "pipe"],
		});
		const stdout = [];
		const stderr = [];
		child.stdout.on("data", (chunk) => stdout.push(chunk));
		child.stderr.on("data", (chunk) => stderr.push(chunk));
		const exitCode = await childProcess.waitForChildProcess(child);
		return caseOf(name, { command, args }, {
			exitCode,
			stdout: Buffer.concat(stdout).toString("utf8"),
			stderr: Buffer.concat(stderr).toString("utf8"),
		});
	};
	const childProcessCases = [
		await childScenario("both_streams", "/bin/sh", ["-c", "printf hello; printf err >&2; exit 3"]),
		await childScenario("quiet_success", "/bin/sh", ["-c", "true"]),
		await childScenario("no_newline", "/bin/sh", ["-c", "printf 'tail'"]),
	];

	// --- file mutation queue ---------------------------------------------

	const queueDir = mkdtempSync(join(tmpdir(), "pi-queue-oracle-"));
	const queueScenario = async (paths) => {
		let active = 0;
		let maxActive = 0;
		const runs = paths.map(
			(path) => () =>
				queue.withFileMutationQueue(path, async () => {
					active += 1;
					maxActive = Math.max(maxActive, active);
					await new Promise((resolve) => setTimeout(resolve, 25));
					active -= 1;
				}),
		);
		await Promise.all(runs.map((run) => run()));
		return maxActive;
	};
	const fileMutationQueue = [];
	for (const [name, count, distinct] of [
		["same_file", 3, false],
		["different_files", 3, true],
		["missing_file", 2, false],
	]) {
		const paths = Array.from({ length: count }, (_, index) =>
			distinct ? join(queueDir, `file-${index}.txt`) : join(queueDir, "shared.txt"),
		);
		if (!distinct) writeFileSync(join(queueDir, "shared.txt"), "");
		fileMutationQueue.push(caseOf(name, { count, distinct }, { maxActive: await queueScenario(paths) }));
	}
	rmSync(queueDir, { recursive: true, force: true });

	// --- sleep and abort --------------------------------------------------

	const sleepCases = [];
	const abortedController = new AbortController();
	abortedController.abort();
	let abortedSleep = null;
	try {
		await sleep.sleep(5, abortedController.signal);
	} catch (error) {
		abortedSleep = { name: error.name, message: error.message };
	}
	sleepCases.push(caseOf("already_aborted", { ms: 5, aborted: true }, abortedSleep));
	await sleep.sleep(1);
	sleepCases.push(caseOf("resolves", { ms: 1, aborted: false }, "resolved"));

	const abortCases = [];
	let abortedRace = null;
	try {
		await abort.raceWithAbortSignal(new Promise(() => {}), abortedController.signal);
	} catch (error) {
		abortedRace = { name: error.name };
	}
	abortCases.push(caseOf("already_aborted", { aborted: true }, abortedRace));
	const raced = await abort.raceWithAbortSignal(Promise.resolve("value"), undefined);
	abortCases.push(caseOf("no_signal", { aborted: false }, raced));

	return {
		truncateHead,
		truncateTail,
		truncateLine,
		sliceHead,
		sliceTail,
		formatSize,
		stripJsonComments,
		stripAnsi,
		splitIncompleteAnsiSuffix: splitIncomplete,
		splitBom,
		stripBom,
		detectMime,
		expandPath,
		resolveToCwd: tokenizedResolveToCwd,
		resolveReadPath,
		shellConfig,
		sanitizeBinaryOutput,
		writeOutputFile,
		outputFileStream,
		outputAccumulator,
		childProcess: childProcessCases,
		fileMutationQueue,
		sleep: sleepCases,
		abort: abortCases,
	};
}

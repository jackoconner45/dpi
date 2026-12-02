// Golden values for `packages/env/src/remote-env.ts`: `RemoteExecutionEnv` over a pi-env daemon.
//
// Every `ExecutionEnv` operation runs against `tools/suites/env_daemon.mjs` (the scripted daemon the
// `env_connection` suite uses), and the fixture records two things per call: the frames the client
// wrote (op, request JSON, payload sizes, order) and the result it produced - the `ExecutionEnv`
// value, or the `FileError`/`ExecutionError` code, message and path. That is the contract the Rust
// `RemoteExecutionEnv` must reproduce: which wire requests each operation makes, in which order, and
// what it returns.
//
// Payloads larger than a request's first chunk are recorded by length, not by bytes, so the fixture
// stays readable; a payload under 32 bytes is recorded verbatim.
//
// Run: node tools/suites/env_remote_env.mjs crates/dpi-env/tests/fixtures/env_remote_env.json

import { mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { pathToFileURL } from "node:url";

const DAEMON = resolve(import.meta.dirname, "env_daemon.mjs");

const INFO = {
	protocol: 1,
	version: "0.0.0-oracle",
	os: "linux",
	arch: "x86_64",
	home: "/home/oracle",
	tmpdir: "/tmp",
	separator: "/",
	cwd: "/work",
	driveCwds: {},
	pid: 4242,
	features: ["process", "pty", "listFiles"],
};

const b64 = (bytes) => Buffer.from(bytes).toString("base64");

/// A file record the daemon reports, `{name, kind, size, mtimeSec, mtimeNsec}`.
function fileInfo(name, kind, size, mtimeSec = 1700000000, mtimeNsec = 500000000) {
	return { name, kind, size, mtimeSec, mtimeNsec };
}

/// An `open` reply.
const opened = (handle, stat) => ({ kind: "result", json: { handle, stat } });

/// A `pread` reply carrying bytes.
const presto = (bytes) => ({ kind: "result", json: {}, payloadBase64: b64(bytes) });

/// The client's frames, without the bytes of a large payload.
function inbound(frames) {
	return frames.map((frame) => ({
		type: frame.type,
		id: frame.id,
		json: frame.json,
		length: frame.length,
		payloadLength: frame.payloadHex.length / 2,
		...(frame.payloadHex.length <= 64 ? { payloadHex: frame.payloadHex } : {}),
	}));
}

/// A reader handle the fixture must not try to serialize.
function isReader(value) {
	return value !== null && typeof value === "object" && typeof value.readLine === "function";
}

function shape(value) {
	if (isReader(value)) return { reader: true };
	if (value instanceof Uint8Array) return { bytesBase64: Buffer.from(value).toString("base64") };
	if (Array.isArray(value)) return value.map(shape);
	if (value !== null && typeof value === "object" && "ok" in value) {
		if (value.ok) return { ok: true, value: shape(value.value) };
		return {
			ok: false,
			error: {
				name: value.error?.name,
				code: value.error?.code,
				message: value.error?.message,
				...(value.error?.path === undefined ? {} : { path: value.error.path }),
				...(value.error?.spillPath === undefined ? {} : { spillPath: value.error.spillPath }),
			},
		};
	}
	if (value !== null && typeof value === "object") {
		return Object.fromEntries(Object.entries(value).map(([key, inner]) => [key, shape(inner)]));
	}
	return value;
}

async function generate() {
	const { Connection } = await import("/home/malachi/pi/packages/env/src/index.ts");
	const { RemoteExecutionEnv } = await import("/home/malachi/pi/packages/env/src/remote-env.ts");
	const { toFileError } = await import("/home/malachi/pi/packages/env/src/errors.ts");
	const { BACKGROUND_CONTEXT } = await import("/home/malachi/pi/packages/chord/src/context/index.ts");
	const directory = mkdtempSync(join(tmpdir(), "pi-env-oracle-"));
	const fixture = {};
	let scenarioIndex = 0;

	/// Run `body(env)` against a fresh scripted daemon and record its result and the frames it caused.
	async function scenario(name, ops, body, options = {}) {
		scenarioIndex += 1;
		const recordPath = join(directory, `record-${scenarioIndex}.jsonl`);
		const scenarioPath = join(directory, `scenario-${scenarioIndex}.json`);
		writeFileSync(
			scenarioPath,
			JSON.stringify({ hello: { kind: "result", json: options.hello ?? INFO }, ops }),
		);
		process.env.PI_ENV_SCENARIO_FILE = scenarioPath;
		process.env.PI_ENV_RECORD = recordPath;
		const connection = new Connection({ command: [process.execPath, DAEMON] });
		const env = new RemoteExecutionEnv({
			connection,
			id: "pi-env:oracle",
			cwd: "/work",
			...(options.env ?? {}),
		});
		let observed;
		try {
			observed = await body(env, connection);
		} finally {
			connection.close();
		}
		await new Promise((done) => setTimeout(done, 200));
		let frames = [];
		try {
			frames = readFileSync(recordPath, "utf8")
				.split("\n")
				.filter((line) => line !== "")
				.map((line) => JSON.parse(line));
		} catch {
			frames = [];
		}
		fixture[name] = { result: shape(observed), clientFrames: inbound(frames) };
		delete process.env.PI_ENV_SCENARIO_FILE;
		delete process.env.PI_ENV_RECORD;
	}

	const context = BACKGROUND_CONTEXT;

	// `readTextFile` of a known-size file: one `open`, one `pread` of the whole size, one `close`.
	await scenario(
		"read_text_file",
		{
			open: opened(1, fileInfo("/work/file.txt", "file", 11)),
			pread: presto(Buffer.from("hello world")),
			close: { kind: "result", json: {} },
		},
		(env) => env.readTextFile("file.txt", context),
	);

	// A file whose stat reports size 0 is read sequentially until the daemon answers with no bytes.
	await scenario(
		"read_text_file_unknown_size",
		{
			open: opened(1, fileInfo("/work/fifo", "file", 0)),
			pread: [presto(Buffer.from("streamed")), presto(Buffer.alloc(0))],
			close: { kind: "result", json: {} },
		},
		(env) => env.readTextFile("fifo", context),
	);

	// `readBinaryFile` returns the bytes, not a decoded string.
	await scenario(
		"read_binary_file",
		{
			open: opened(1, fileInfo("/work/blob", "file", 4)),
			pread: presto(Buffer.from([0, 1, 254, 255])),
			close: { kind: "result", json: {} },
		},
		(env) => env.readBinaryFile("blob", context),
	);

	// `openBinaryReader`: `fstat`, a read of 600 KiB as three `pread`s, a scan and a close.
	await scenario(
		"open_binary_reader",
		{
			open: opened(7, fileInfo("/work/data", "file", 700_000)),
			fstat: { kind: "result", json: fileInfo("/work/data", "file", 700_000) },
			pread: [
				presto(Buffer.alloc(256 * 1024, 0x61)),
				presto(Buffer.alloc(256 * 1024, 0x62)),
				presto(Buffer.alloc(600_000 - 512 * 1024, 0x63)),
			],
			scanLines: {
				kind: "result",
				json: {
					newlines: 9,
					start: 0,
					end: 11,
					firstLineEnd: 5,
					lastLineStart: 6,
					selectedBytes: 11,
					firstLineBytes: 5,
				},
			},
			close: { kind: "result", json: {} },
		},
		async (env) => {
			const range = await env.openBinaryReader("data", undefined, context);
			if (!range.ok) return range;
			const info = await range.value.info(context);
			const bytes = await range.value.read(0, 600_000, context);
			const scan = await range.value.scanLines({ startLine: 1, endLine: 2 }, context);
			await range.value.close(context);
			return {
				info,
				read: bytes.ok ? bytes.value.length : bytes,
				scan,
			};
		},
	);

	// `readTextLines`: line reads over `pread`s, including an unterminated last line.
	await scenario(
		"read_text_lines",
		{
			open: opened(1, fileInfo("/work/lines", "file", 12)),
			pread: [
				presto(Buffer.from("one\ntwo\n")),
				presto(Buffer.from("three")),
				presto(Buffer.alloc(0)),
			],
			close: { kind: "result", json: {} },
		},
		(env) => env.readTextLines("lines", undefined, context),
	);

	// A small `writeFile`: one `write` request carrying the bytes, parents created, no handle.
	await scenario(
		"write_file_small",
		{ write: { kind: "result", json: {} } },
		(env) => env.writeFile("out.txt", "hello\n", context),
	);

	// A `writeFile` larger than 512 KiB opens a handle and appends the rest in `writeChunk`s.
	await scenario(
		"write_file_chunked",
		{
			write: { kind: "result", json: { handle: 3 } },
			writeChunk: { kind: "result", json: {} },
			close: { kind: "result", json: {} },
		},
		(env) => env.writeFile("big.bin", new Uint8Array(2 * 512 * 1024 + 10).fill(7), context),
	);

	// `appendFile` sends `append: true` and starts writing without checking for an abort first.
	await scenario(
		"append_file",
		{ write: { kind: "result", json: {} } },
		(env) => env.appendFile("log.txt", "more\n", context),
	);

	await scenario(
		"truncate_and_flush",
		{
			truncate: { kind: "result", json: {} },
			fsync: { kind: "result", json: {} },
		},
		async (env) => {
			const truncated = await env.truncateFile("out.txt", 4, context);
			const flushed = await env.flushFile("out.txt", context);
			return { truncated, flushed };
		},
	);

	await scenario(
		"rename_file",
		{ rename: { kind: "result", json: {} } },
		(env) => env.renameFile("a.txt", "b.txt", context),
	);

	// `fileInfo` reports a symlink; a `kind: "other"` record is `invalid`.
	await scenario(
		"file_info",
		{
			lstat: [
				{ kind: "result", json: fileInfo("/work/link", "symlink", 3, 1600000000, 250000000) },
				{ kind: "result", json: fileInfo("/work/socket", "other", 0) },
			],
		},
		async (env) => ({
			symlink: await env.fileInfo("link", context),
			other: await env.fileInfo("socket", context),
		}),
	);

	// `listDir` sorts POSIX entries by their raw bytes and leaves out entries that vanished.
	await scenario(
		"list_dir",
		{
			opendir: { kind: "result", json: { handle: 2 } },
			readdir: {
				kind: "result",
				json: {
					done: true,
					entries: [
						{ name: "b.txt", raw: [98, 46, 116, 120, 116], info: fileInfo("b.txt", "file", 1) },
						{ name: "a.txt", raw: [97, 46, 116, 120, 116], info: fileInfo("a.txt", "file", 2) },
						{ name: "gone", info: fileInfo("gone", "file", 0), error: { code: "ENOENT", message: "gone" } },
						{ name: "dir", raw: [100, 105, 114], info: fileInfo("dir", "directory", 4096) },
					],
				},
			},
			close: { kind: "result", json: {} },
		},
		(env) => env.listDir("sub", context),
	);

	// An `openDirReader` page stops at `maxEntries` even when the daemon returned more.
	await scenario(
		"open_dir_reader",
		{
			opendir: { kind: "result", json: { handle: 4 } },
			readdir: {
				kind: "result",
				json: {
					done: false,
					entries: [
						{ name: "a", info: fileInfo("a", "file", 1) },
						{ name: "b", info: fileInfo("b", "file", 2) },
						{ name: "c", info: fileInfo("c", "file", 3) },
					],
				},
			},
			close: { kind: "result", json: {} },
		},
		async (env) => {
			const reader = await env.openDirReader("sub", context);
			if (!reader.ok) return reader;
			const page = await reader.value.next(2, context);
			await reader.value.close(context);
			return page;
		},
	);

	await scenario(
		"canonical_path",
		{ realpath: { kind: "result", json: { path: "/work/real" } } },
		(env) => env.canonicalPath("link", context),
	);

	// `exists` turns `not_found` into `false` and keeps every other error.
	await scenario(
		"exists",
		{
			lstat: [
				{ kind: "result", json: fileInfo("/work/there", "file", 1) },
				{ kind: "error", json: { code: "ENOENT", message: "no such file" } },
				{ kind: "error", json: { code: "EACCES", message: "denied" } },
			],
		},
		async (env) => ({
			present: await env.exists("there", context),
			missing: await env.exists("missing", context),
			denied: await env.exists("denied", context),
		}),
	);

	await scenario(
		"create_and_remove",
		{
			mkdir: { kind: "result", json: {} },
			rm: { kind: "result", json: {} },
		},
		async (env) => {
			const created = await env.createDir("new", undefined, context);
			const removed = await env.remove("new", { recursive: true, force: true }, context);
			return { created, removed };
		},
	);

	// `createTempDir` names its directory after `tmpdir` and the prefix; `createTempFile` adds a UUID.
	// The UUID is random, so only the request shape and the path's directory are recorded.
	await scenario(
		"temp_dir",
		{ mkdtemp: { kind: "result", json: { path: "/tmp/tmp-x1y2" } } },
		async (env) => {
			const dir = await env.createTempDir("oracle-", context);
			return dir.ok ? { ok: true, value: dir.value } : dir;
		},
	);

	await scenario(
		"temp_file",
		{
			mkdtemp: { kind: "result", json: { path: "/tmp/tmp-x1y2" } },
			write: { kind: "result", json: {} },
		},
		async (env) => {
			const file = await env.createTempFile(undefined, context);
			if (!file.ok) return file;
			return {
				succeeded: true,
				dir: file.value.slice(0, file.value.lastIndexOf("/")),
				nameLength: file.value.length - file.value.lastIndexOf("/") - 1,
			};
		},
	);

	// `exec` over the daemon: the request carries the shell command, cwd, merged environment and the
	// timeout in milliseconds; output events reach `onOutput`; the result carries the exit code.
	await scenario(
		"exec_shell",
		{
			exec: {
				kind: "reply",
				frames: [
					{ type: 4, json: { kind: "output", stream: "stdout" }, payloadBase64: b64("out\n") },
					{
						type: 4,
						json: {
							kind: "output",
							stream: "stderr",
							skipped: { bytes: 5, newlines: 1, endsWithNewline: true },
						},
						payloadBase64: b64("err\n"),
					},
				],
				then: { kind: "result", json: { exitCode: 0, spillPath: "/tmp/spill.txt" } },
			},
		},
		async (env) => {
			const output = [];
			const result = await env.exec(
				"echo out",
				{
					cwd: "sub",
					env: { B: "two" },
					shellPath: "/bin/bash",
					timeout: 5,
					onOutput: (text, _context, info) => output.push({ text, info }),
				},
				context,
			);
			return { result, output };
		},
	);

	// A constructor `shellPath` is sent with every command; `spill` and `window` are passed through.
	await scenario(
		"exec_shell_path_spill_window",
		{ exec: { kind: "result", json: { exitCode: 2, spillPath: "/tmp/s.1" } } },
		(env) =>
			env.exec(
				"big",
				{
					env: { D: "4" },
					shellEnv: undefined,
					spill: { afterBytes: 10, afterLines: 2 },
					window: { maxBytes: 100, maxLines: 20, minIntervalMs: 10, bytesPerSecond: 1000 },
				},
				context,
			),
		{ env: { shellPath: "/bin/bash", shellEnv: { P: "q" } } },
	);

	// An argv command is sent as `argv`, and `inheritEnv: false` sends only the given environment.
	await scenario(
		"exec_argv",
		{ exec: { kind: "result", json: { exitCode: 1 } } },
		(env) =>
			env.exec(["sh", "-c", "exit 1"], { inheritEnv: false, env: { C: "3" }, cwd: "/work" }, context),
	);

	// The daemon's error codes map onto `ExecutionError` codes, keeping the spill path.
	await scenario(
		"exec_errors",
		{
			exec: [
				{ kind: "error", json: { code: "timeout", message: "timeout", spillPath: "/tmp/s" } },
				{ kind: "error", json: { code: "aborted", message: "aborted" } },
				{ kind: "error", json: { code: "shell_unavailable", message: "no shell" } },
				{ kind: "error", json: { code: "spawn_error", message: "cannot spawn" } },
				{ kind: "error", json: { code: "ENOENT", message: "no such file" } },
			],
		},
		async (env) => {
			const out = [];
			for (const command of ["a", "b", "c", "d", "e"]) {
				out.push(await env.exec(command, { timeout: 5 }, context));
			}
			return out;
		},
	);

	// An invalid timeout fails before any request is sent.
	await scenario("exec_invalid_timeout", {}, async (env) => {
		const out = [];
		for (const timeout of [0, -1, 3_000_000]) {
			out.push(await env.exec("a", { timeout }, context));
		}
		return out;
	});

	// `listFiles` checks the daemon's features first and parses the `kind byte + path + NUL` records.
	await scenario(
		"list_files",
		{
			listFiles: {
				kind: "result",
				json: { truncated: true },
				payloadBase64: b64(Buffer.concat([
					Buffer.from("f", "utf8"),
					Buffer.from("src/a.ts"),
					Buffer.from([0]),
					Buffer.from("d", "utf8"),
					Buffer.from("src/lib"),
					Buffer.from([0]),
					Buffer.from("l", "utf8"),
					Buffer.from("link"),
					Buffer.from([0]),
					Buffer.from("x", "utf8"),
					Buffer.from("ignored"),
					Buffer.from([0]),
					Buffer.from("f", "utf8"),
					Buffer.from("unterminated"),
				])),
			},
		},
		(env) => env.listFiles("src", { hidden: true, maxEntries: 5, exclude: ["x"] }, context),
	);

	// A daemon released before `listFiles` reports it, so the caller can walk the tree itself.
	await scenario(
		"list_files_unsupported",
		{},
		(env) => env.listFiles("src", undefined, context),
		{ hello: { ...INFO, features: ["process", "pty"] } },
	);

	// `listFiles` validates its numeric options before connecting.
	await scenario("list_files_invalid_options", {}, (env) =>
		env.listFiles("src", { maxBytes: -1 }, context),
	);

	// Node's path rules of the remote system: `~`, `file://`, and a relative path against `cwd`.
	await scenario("paths", {}, async (env) => ({
		tilde: await env.absolutePath("~", context),
		homeFile: await env.absolutePath("~/notes.txt", context),
		fileUrl: await env.absolutePath("file:///work/a%20b.txt", context),
		relative: await env.absolutePath("sub/./x/../y", context),
		joined: await env.joinPath(["a", "b", "..", "c"], context),
	}));

	// An aborted context fails the operation with `aborted` before anything is sent.
	await scenario("abort_before_request", {}, (env) => {
		const controller = new AbortController();
		controller.abort();
		const { withAbortSignal } = emptyContextModule;
		return env.readTextFile("file.txt", withAbortSignal(controller.signal, context));
	});

	// `toFileError` maps the daemon's Node codes onto `FileError` codes.
	fixture.to_file_error = [
		{ code: "aborted" },
		{ code: "ENOENT" },
		{ code: "EACCES" },
		{ code: "EPERM" },
		{ code: "ENOTDIR" },
		{ code: "EISDIR" },
		{ code: "EINVAL" },
		{ code: "SYMLINK" },
		{ code: "NOT_REGULAR" },
		{ code: "ENOSPC" },
	].map(({ code }) => {
		const { RemoteError } = connectionModule;
		const mapped = toFileError(new RemoteError({ code, message: `${code} failed`, path: "/x" }));
		return { input: code, output: { code: mapped.code, message: mapped.message, path: mapped.path } };
	});
	// A `RemoteError` without a path takes the caller's fallback path; a non-`RemoteError` is `unknown`.
	{
		const { RemoteError } = connectionModule;
		const noPath = toFileError(new RemoteError({ code: "ENOENT", message: "gone" }), "/fallback");
		const thrown = toFileError(new Error("boom"));
		fixture.to_file_error.push({
			input: "no-path",
			output: { code: noPath.code, message: noPath.message, path: noPath.path },
		});
		fixture.to_file_error.push({
			input: "plain-error",
			output: { code: thrown.code, message: thrown.message, path: thrown.path },
		});
	}

	rmSync(directory, { recursive: true, force: true });
	return fixture;
}

const connectionModule = await import("/home/malachi/pi/packages/env/src/connection.ts");
const emptyContextModule = await import("/home/malachi/pi/packages/chord/src/context/index.ts");

async function main() {
	if (!process.execArgv.some((argument) => argument.includes("source"))) {
		const { spawnSync } = await import("node:child_process");
		const result = spawnSync(
			process.execPath,
			["--conditions=source", ...process.execArgv, process.argv[1], ...process.argv.slice(2)],
			{ stdio: "inherit" },
		);
		process.exit(result.status ?? 1);
	}
	const { writeFileSync } = await import("node:fs");
	const output = process.argv[2] ?? "/dev/stdout";
	const result = await generate();
	writeFileSync(output, `${JSON.stringify(result, null, "\t")}\n`);
	console.error(`env_remote_env: ${JSON.stringify(result).length} bytes`);
}

if (process.argv[1] !== undefined && import.meta.url === pathToFileURL(process.argv[1]).href) await main();

export { generate };

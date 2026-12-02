// Golden values for `packages/env/src/connection.ts`: one connection to a pi-env daemon.
//
// The real `Connection` is driven against `tools/suites/env_daemon.mjs`, a scripted daemon that
// records every frame the client writes and answers from the scenario it was given. What is
// recorded is therefore the client's own wire output (frame length/type/id/json/payload), the ids
// it allocates, the frames it reassembles from split reads, its teardown decisions (keepalive,
// silence, corrupt frame, daemon exit), its error mapping and its cancellation behaviour - never a
// hand-written value.
//
// Two scenarios need real time: `PING_INTERVAL_MS` is 5000 and `SILENCE_LIMIT_MS` is 30000 in the
// original, so `keepalive` observes two pings and `silence_timeout` waits the limit out.
//
// Run: node tools/suites/env_connection.mjs crates/dpi-env/tests/fixtures/env_connection.json

import { mkdtempSync, readFileSync, rmSync } from "node:fs";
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

/// A frame as the daemon recorded it, without the arrival time (kept only where a scenario asks).
function inbound(frames, keepTimes) {
	return frames.map((frame) => ({
		type: frame.type,
		id: frame.id,
		json: frame.json,
		payloadHex: frame.payloadHex,
		length: frame.length,
		...(keepTimes ? { t: frame.t } : {}),
	}));
}

function errorShape(error) {
	if (!(error instanceof Error)) return { thrown: String(error) };
	const fields = "fields" in error ? error.fields : undefined;
	return {
		name: error.name,
		message: error.message,
		...("code" in error ? { code: error.code } : {}),
		...("path" in error && error.path !== undefined ? { path: error.path } : {}),
		...(fields === undefined ? {} : { fields }),
	};
}

function replyShape(reply) {
	return {
		json: reply.json,
		payloadBase64: b64(reply.payload),
		session: reply.session,
	};
}

// Four frames the client must reject, written out byte by byte:
//   length 3            `00000003 ff`                 - shorter than the 9-byte frame header
//   length 16 MiB + 1   `01000001 ff`                 - over MAX_FRAME
//   body `[]`           `0000000b 02 00000001 00000002 5b5d`  - JSON is not an object
//   jsonLen past frame  `0000000d 02 00000001 0000000a deadbeef` - 9 + jsonLen > length
const CORRUPT_LENGTH = "00000003ff";
const CORRUPT_OVERSIZED = "01000001ff";
const CORRUPT_JSON_ARRAY = "0000000b0200000001000000025b5d";
const CORRUPT_JSON_LENGTH = "0000000d02000000010000000adeadbeef";

async function generate() {
	const { Connection } = await import("/home/malachi/pi/packages/env/src/index.ts");
	const directory = mkdtempSync(join(tmpdir(), "pi-env-oracle-"));
	const fixture = {};
	let scenarioIndex = 0;

	/// Run `body` against a fresh scripted daemon and return what both sides observed.
	async function scenario(name, script, body, options = {}) {
		scenarioIndex += 1;
		const recordPath = join(directory, `record-${scenarioIndex}.jsonl`);
		process.env.PI_ENV_SCENARIO = JSON.stringify(script);
		process.env.PI_ENV_RECORD = recordPath;
		const logs = [];
		const connection = new Connection({
			command: [process.execPath, DAEMON],
			onLog: (text) => logs.push(text),
		});
		let observed;
		try {
			observed = await body(connection);
		} finally {
			connection.close();
		}
		// The daemon appends its record synchronously; give its last write a moment before tearing down.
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
		fixture[name] = {
			...(options.skipBody ? {} : observed),
			logs,
			clientFrames: options.skipBody ? [] : inbound(frames, options.keepTimes === true),
		};
		delete process.env.PI_ENV_SCENARIO;
		delete process.env.PI_ENV_RECORD;
	}

	await scenario("handshake", { syncNoise: "login banner\nbash: no job control\n" }, async (connection) => {
		const info = await connection.info();
		const session = await connection.session();
		const reply = await connection.request("exec", {
			command: "echo hi",
			cwd: "/work",
			env: { A: "b" },
			inheritEnv: true,
		});
		return { info, session, reply: replyShape(reply) };
	});

	// Only the daemon's own output passes the sync line; startup noise is logged as diagnostics.
	await scenario("sync_noise", { syncNoise: "motd line\n" }, async (connection) => {
		await connection.info();
		const reply = await connection.request("noop", {});
		return { reply: replyShape(reply) };
	});

	await scenario(
		"split_reads",
		{
			chunk: 1,
			chunkDelayMs: 1,
			hello: { kind: "result", json: INFO },
			ops: {
				exec: {
					kind: "reply",
					frames: [
						{ type: 4, json: { kind: "output", stream: "stdout" }, payloadBase64: b64("one\n") },
						{ type: 4, json: { kind: "output", stream: "stderr" }, payloadBase64: b64("two\n") },
					],
					then: { kind: "result", json: { exitCode: 0 } },
				},
			},
		},
		async (connection) => {
			const events = [];
			const reply = await connection.request(
				"exec",
				{ command: "x", cwd: "/work", env: {}, inheritEnv: true },
				{
					onEvent: (json, payload) =>
						events.push({ json, payloadBase64: Buffer.from(payload).toString("base64") }),
				},
			);
			return { events, reply: replyShape(reply) };
		},
	);

	// Events are matched to their request by id; an unanswered request stays pending.
	await scenario(
		"out_of_order_replies",
		{
			hello: { kind: "result", json: INFO },
			ops: {
				slow: { kind: "none" },
				fast: { kind: "result", json: { which: "fast" } },
				eventOnly: {
					kind: "reply",
					frames: [{ type: 4, json: { kind: "output", stream: "stdout" }, payloadBase64: b64("e") }],
					then: { kind: "result", json: { exitCode: 0 } },
				},
			},
		},
		async (connection) => {
			await connection.info();
			const slow = connection.request("slow", {}).then(replyShape, errorShape);
			const events = [];
			await connection.request("eventOnly", {}, { onEvent: (json) => events.push(json) });
			const fast = await connection.request("fast", {});
			return {
				fast: replyShape(fast),
				events,
				slowSettled: await Promise.race([
					slow,
					new Promise((done) => setTimeout(() => done("pending"), 300)),
				]),
			};
		},
	);

	await scenario(
		"error_mapping",
		{
			hello: { kind: "result", json: INFO },
			ops: {
				withPath: { kind: "error", json: { code: "ENOENT", message: "no such file", path: "/x" } },
				noCode: { kind: "error", json: { message: "plain failure" } },
				noMessage: { kind: "error", json: { code: "EACCES" } },
				withExtras: { kind: "error", json: { code: "aborted", message: "aborted", spillPath: "/s" } },
			},
		},
		async (connection) => {
			await connection.info();
			const out = {};
			for (const op of ["withPath", "noCode", "noMessage", "withExtras"]) {
				out[op] = await connection.request(op, {}).then(
					() => "resolved",
					(error) => errorShape(error),
				);
			}
			return out;
		},
	);

	// A daemon that dies before `hello` fails the start with its exit status.
	await scenario(
		"exit_before_ready",
		{ hello: { kind: "exit", code: 3, stderr: "boom\n" } },
		async (connection) =>
			connection.info().then(
				() => "resolved",
				(error) => errorShape(error),
			),
	);

	// stderr is stripped of terminal escapes and control characters; only its last lines are kept.
	await scenario(
		"exit_with_terminal_escapes",
		{ hello: { kind: "exit", code: 2, stderr: "\u001b[31mred\u001b[0m\r\nsecond\tline\r\n\u0007\n\n" } },
		async (connection) =>
			connection.info().then(
				() => "resolved",
				(error) => errorShape(error),
			),
	);

	await scenario(
		"protocol_mismatch",
		{ hello: { kind: "result", json: { ...INFO, protocol: 2 } } },
		async (connection) =>
			connection.info().then(
				() => "resolved",
				(error) => errorShape(error),
			),
	);

	// A frame shorter than the 9-byte header, and one over the 16 MiB cap, both end the connection.
	await scenario(
		"corrupt_length",
		{ hello: { kind: "raw", hex: CORRUPT_LENGTH } },
		async (connection) =>
			connection.info().then(
				() => "resolved",
				(error) => errorShape(error),
			),
	);
	await scenario(
		"corrupt_oversized",
		{ hello: { kind: "raw", hex: CORRUPT_OVERSIZED } },
		async (connection) =>
			connection.info().then(
				() => "resolved",
				(error) => errorShape(error),
			),
	);

	// A JSON body that is not an object, and a JSON length past the frame, are both corrupt.
	await scenario(
		"corrupt_json_array",
		{ hello: { kind: "raw", hex: CORRUPT_JSON_ARRAY } },
		async (connection) =>
			connection.info().then(
				() => "resolved",
				(error) => errorShape(error),
			),
	);
	await scenario(
		"corrupt_json_length",
		{ hello: { kind: "raw", hex: CORRUPT_JSON_LENGTH } },
		async (connection) =>
			connection.info().then(
				() => "resolved",
				(error) => errorShape(error),
			),
	);

	// `kill` writes a CANCEL frame for the exec; abort writes a plain CANCEL and settles the request.
	await scenario(
		"kill_and_abort",
		{ hello: { kind: "result", json: INFO }, ops: { exec: { kind: "none" } } },
		async (connection) => {
			await connection.info();
			const controller = new AbortController();
			let started;
			const running = connection
				.request(
					"exec",
					{ command: "sleep 5", cwd: "/work", env: {} },
					{
						signal: controller.signal,
						onStart: (id, session) => {
							started = { id, session };
						},
					},
				)
				.then(replyShape, errorShape);
			await new Promise((done) => setTimeout(done, 100));
			connection.kill(99, 999);
			connection.kill(started.id, started.session);
			controller.abort();
			return { started, settled: await running };
		},
	);

	// An abort of a request the daemon never answers settles as `aborted` after the 1 s grace.
	await scenario(
		"abort_without_answer",
		{ hello: { kind: "result", json: INFO }, ops: { exec: { kind: "none" } } },
		async (connection) => {
			await connection.info();
			const controller = new AbortController();
			const startedAt = Date.now();
			const running = connection
				.request("exec", { command: "sleep 5", cwd: "/work", env: {} }, { signal: controller.signal })
				.then(replyShape, errorShape);
			setTimeout(() => controller.abort(), 50);
			return { settled: await running, elapsedMs: Date.now() - startedAt };
		},
	);

	// An abort after the answer arrived changes nothing: the result stands and no CANCEL is written.
	await scenario(
		"abort_after_answer",
		{ hello: { kind: "result", json: INFO }, ops: { exec: { kind: "result", json: { exitCode: 0 } } } },
		async (connection) => {
			await connection.info();
			const controller = new AbortController();
			const settled = await connection
				.request("exec", { command: "true" }, { signal: controller.signal })
				.then(replyShape, errorShape);
			controller.abort();
			await new Promise((done) => setTimeout(done, 100));
			return { settled };
		},
	);

	// A request pinned to a session fails once the connection was lost, instead of reaching a new daemon.
	await scenario(
		"pinned_session_lost",
		{
			hello: { kind: "result", json: INFO },
			ops: { exec: [{ kind: "result", json: { exitCode: 0 } }, { kind: "exit", code: 1 }] },
		},
		async (connection) => {
			const session = await connection.session();
			const first = await connection.request("exec", {}, { session }).then(replyShape, errorShape);
			const duringLoss = await connection.request("exec", {}, { session }).then(replyShape, errorShape);
			await new Promise((done) => setTimeout(done, 250));
			const afterLoss = await connection.request("exec", {}, { session }).then(replyShape, errorShape);
			return { session, first, duringLoss, afterLoss };
		},
	);

	// `close()` settles pending requests as `Connection closed` and writes nothing more.
	await scenario(
		"close_settles_pending",
		{ hello: { kind: "result", json: INFO }, ops: { exec: { kind: "none" } } },
		async (connection) => {
			await connection.info();
			const running = connection.request("exec", { command: "sleep 5" }).then(replyShape, errorShape);
			await new Promise((done) => setTimeout(done, 100));
			connection.close();
			const settled = await running;
			const afterClose = await connection.request("exec", {}).then(replyShape, errorShape);
			return { settled, afterClose };
		},
	);

	// An error frame's fields survive as the RemoteError's `fields`, `code` and `path`.
	await scenario(
		"exec_error_with_spill",
		{
			hello: { kind: "result", json: INFO },
			ops: {
				exec: { kind: "error", json: { code: "timeout", message: "timeout:5", spillPath: "/tmp/spill.1" } },
			},
		},
		async (connection) => {
			await connection.info();
			return {
				settled: await connection.request("exec", { command: "sleep 5" }).then(
					() => "resolved",
					(error) => errorShape(error),
				),
			};
		},
	);

	// `PING_INTERVAL_MS`: every five seconds the client writes a type 6 frame with id 0 and `{}`.
	await scenario(
		"keepalive",
		{ hello: { kind: "result", json: INFO }, pong: true, ops: { noop: { kind: "result", json: {} } } },
		async (connection) => {
			await connection.info();
			await new Promise((done) => setTimeout(done, 10_500));
			const reply = await connection.request("noop", {});
			return { reply: replyShape(reply) };
		},
		{ keepTimes: true },
	);

	// `SILENCE_LIMIT_MS`: after a daemon that stopped answering for 30 s, the request fails as lost.
	await scenario(
		"silence_timeout",
		{ hello: { kind: "result", json: INFO }, ops: { exec: { kind: "none" } } },
		async (connection) => {
			await connection.info();
			const startedAt = Date.now();
			const settled = await connection.request("exec", { command: "sleep 60" }).then(
				() => "resolved",
				(error) => errorShape(error),
			);
			return { settled, elapsedMs: Date.now() - startedAt };
		},
	);

	// A command that cannot be produced, cannot be spawned, or is empty fails the start as `spawn_error` (not
	// `lost`), and the next request tries again.
	fixture.no_daemon_command = await new Connection({ command: [] }).info().then(
		() => "resolved",
		errorShape,
	);
	fixture.async_command_failure = await new Connection({
		command: async () => {
			throw new Error("no pi-env daemon for this host");
		},
	})
		.info()
		.then(
			() => "resolved",
			errorShape,
		);
	fixture.spawn_failure = await new Connection({ command: ["/nonexistent/pi-env-oracle"] })
		.info()
		.then(
			() => "resolved",
			errorShape,
		);

	rmSync(directory, { recursive: true, force: true });
	return fixture;
}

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
	console.error(`env_connection: ${JSON.stringify(result).length} bytes`);
}

if (process.argv[1] !== undefined && import.meta.url === pathToFileURL(process.argv[1]).href) await main();

export { generate };

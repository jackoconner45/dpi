// Golden values for `packages/env/src/process.ts` and `packages/env/src/terminal.ts`:
// `RemoteProcess`/`openProcess` and `RemoteTerminal`/`openTerminal`.
//
// Both open one request whose reply is a stream of events (`started`, `output`) and a final result
// carrying the exit code. The fixture records the request JSON, the events the client turned into
// callbacks, the writes it sends afterwards (with their chunking) and how `close()` ends them.
//
// Run: node tools/suites/env_process_terminal.mjs crates/dpi-env/tests/fixtures/env_process_terminal.json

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

function errorShape(error) {
	return { name: error?.name, code: error?.code, message: error?.message };
}

async function generate() {
	const { Connection } = await import("/home/malachi/pi/packages/env/src/connection.ts");
	const { openProcess } = await import("/home/malachi/pi/packages/env/src/process.ts");
	const { openTerminal } = await import("/home/malachi/pi/packages/env/src/terminal.ts");
	const directory = mkdtempSync(join(tmpdir(), "pi-env-oracle-"));
	const fixture = {};
	let scenarioIndex = 0;

	async function scenario(name, script, body) {
		scenarioIndex += 1;
		const recordPath = join(directory, `record-${scenarioIndex}.jsonl`);
		const scenarioPath = join(directory, `scenario-${scenarioIndex}.json`);
		writeFileSync(scenarioPath, JSON.stringify({ hello: { kind: "result", json: INFO }, ...script }));
		process.env.PI_ENV_SCENARIO_FILE = scenarioPath;
		process.env.PI_ENV_RECORD = recordPath;
		const connection = new Connection({ command: [process.execPath, DAEMON] });
		let observed;
		try {
			observed = await body(connection);
		} finally {
			connection.close();
		}
		await new Promise((done) => setTimeout(done, 250));
		let frames = [];
		try {
			frames = readFileSync(recordPath, "utf8")
				.split("\n")
				.filter((line) => line !== "")
				.map((line) => JSON.parse(line));
		} catch {
			frames = [];
		}
		fixture[name] = { ...observed, clientFrames: inbound(frames) };
		delete process.env.PI_ENV_SCENARIO_FILE;
		delete process.env.PI_ENV_RECORD;
	}

	// A process: `started` gives its pid, `output` events reach `onStdout`/`onStderr` as raw bytes,
	// and the result's `exitCode` is what `exited` resolves to.
	await scenario(
		"process_roundtrip",
		{
			ops: {
				process: {
					kind: "reply",
					frames: [
						{ type: 4, json: { kind: "started", pid: 5150 } },
						{ type: 4, json: { kind: "output", stream: "stdout" }, payloadBase64: b64("one") },
						{ type: 4, json: { kind: "output", stream: "stderr" }, payloadBase64: b64("two") },
						{ type: 4, json: { kind: "output" }, payloadBase64: b64("three") },
					],
					then: { kind: "result", json: { exitCode: 7 } },
				},
				processWrite: { kind: "result", json: {} },
				processCloseStdin: { kind: "result", json: {} },
			},
		},
		async (connection) => {
			const stdout = [];
			const stderr = [];
			const process_ = await openProcess(connection, {
				cwd: "/work",
				argv: ["cat"],
				env: { A: "b" },
				inheritEnv: false,
				onStdout: (bytes) => stdout.push(b64(bytes)),
				onStderr: (bytes) => stderr.push(b64(bytes)),
			});
			const pid = process_.pid;
			process_.write("hi");
			// 1 MiB + 3 bytes is two `processWrite` requests: `WRITE_CHUNK` is 1 MiB.
			process_.write(new Uint8Array(1024 * 1024 + 3).fill(9));
			process_.closeStdin();
			const exitCode = await process_.exited;
			await new Promise((done) => setTimeout(done, 100));
			return { pid, stdout, stderr, exitCode };
		},
	);

	// Without the `process` feature the open fails as `not_supported` and nothing is sent.
	await scenario(
		"process_unsupported",
		{ hello: { kind: "result", json: { ...INFO, features: ["pty"] } } },
		async (connection) => {
			const error = await openProcess(connection, {
				cwd: "/work",
				argv: ["true"],
				onStdout: () => {},
			}).then(
				() => "resolved",
				(error) => errorShape(error),
			);
			return { error };
		},
	);

	// A process whose start fails rejects the open with the daemon's error.
	await scenario(
		"process_start_failure",
		{ ops: { process: { kind: "error", json: { code: "ENOENT", message: "no such program" } } } },
		async (connection) => {
			const error = await openProcess(connection, {
				cwd: "/work",
				argv: ["missing"],
				onStdout: () => {},
			}).then(
				() => "resolved",
				(error) => errorShape(error),
			);
			return { error };
		},
	);

	// `close()` aborts the request and `exited` rejects with `aborted`.
	await scenario(
		"process_close",
		{
			ops: {
				process: {
					kind: "reply",
					frames: [{ type: 4, json: { kind: "started", pid: 42 } }],
					then: { kind: "none" },
				},
			},
		},
		async (connection) => {
			const process_ = await openProcess(connection, {
				cwd: "/work",
				argv: ["sleep", "5"],
				onStdout: () => {},
			});
			process_.close();
			const exited = await process_.exited.then(
				(code) => ({ code }),
				(error) => errorShape(error),
			);
			return { exited };
		},
	);

	// A terminal: `started` gives the pid, `output` reaches `onData`, `resize` sends `ptyResize`, and
	// `foreground` reports the job in front of the shell.
	await scenario(
		"terminal_roundtrip",
		{
			ops: {
				pty: {
					kind: "reply",
					frames: [
						{ type: 4, json: { kind: "started", pid: 6001 } },
						{ type: 4, json: { kind: "output" }, payloadBase64: b64("\u001b[2J") },
					],
					then: { kind: "result", json: { exitCode: 0 } },
				},
				ptyWrite: { kind: "result", json: {} },
				ptyResize: { kind: "result", json: {} },
				ptyForeground: [
					{ kind: "result", json: { foreground: { pid: 6002, name: "vim" } } },
					{ kind: "result", json: { foreground: { pid: 6003, name: null } } },
					{ kind: "result", json: { foreground: null } },
				],
			},
		},
		async (connection) => {
			const data = [];
			const terminal = await openTerminal(connection, {
				cwd: "/work",
				argv: ["bash"],
				env: { TERM: "xterm-256color" },
				inheritEnv: true,
				cols: 80,
				rows: 24,
				onData: (bytes) => data.push(b64(bytes)),
			});
			const pid = terminal.pid;
			terminal.write("ls\r");
			terminal.write(new Uint8Array(1024 * 1024 + 2).fill(1));
			terminal.resize(120, 40);
			const named = await terminal.foreground();
			const unnamed = await terminal.foreground();
			const none = await terminal.foreground();
			const exitCode = await terminal.exited;
			await new Promise((done) => setTimeout(done, 100));
			return { pid, data, named, unnamed, none, exitCode };
		},
	);

	// A terminal's default argv is the daemon's shell, so `argv` is left out of the request.
	await scenario(
		"terminal_default_shell",
		{
			ops: {
				pty: {
					kind: "reply",
					frames: [{ type: 4, json: { kind: "started", pid: 7001 } }],
					then: { kind: "result", json: { exitCode: 0 } },
				},
			},
		},
		async (connection) => {
			const terminal = await openTerminal(connection, {
				cwd: "/work",
				cols: 100,
				rows: 30,
				onData: () => {},
			});
			const pid = terminal.pid;
			const exitCode = await terminal.exited;
			return { pid, exitCode };
		},
	);

	// `close()` on a terminal aborts the request and `exited` rejects with `aborted`.
	await scenario(
		"terminal_close",
		{
			ops: {
				pty: {
					kind: "reply",
					frames: [{ type: 4, json: { kind: "started", pid: 8001 } }],
					then: { kind: "none" },
				},
			},
		},
		async (connection) => {
			const terminal = await openTerminal(connection, {
				cwd: "/work",
				argv: ["bash"],
				cols: 80,
				rows: 24,
				onData: () => {},
			});
			terminal.close();
			const exited = await terminal.exited.then(
				(code) => ({ code }),
				(error) => errorShape(error),
			);
			return { exited };
		},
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
	console.error(`env_process_terminal: ${JSON.stringify(result).length} bytes`);
}

if (process.argv[1] !== undefined && import.meta.url === pathToFileURL(process.argv[1]).href) await main();

export { generate };

// Golden values for `packages/env/src/watch.ts`: `RemoteWatcher` over a pi-env daemon.
//
// The watcher opens one `watch` request and receives the daemon's events. The fixture records the
// request it writes (targets as the wire takes them, options), the `FileChange` values it delivers
// and in which order, the mode it reports, and what it does when the connection is lost (it starts
// the daemon again and reports `overflow` for the changes it could not see).
//
// Run: node tools/suites/env_watch.mjs crates/dpi-env/tests/fixtures/env_watch.json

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
	features: ["process", "pty", "listFiles", "watch"],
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

function changeShape(change) {
	switch (change.kind) {
		case "paths":
			return { kind: "paths", paths: change.paths };
		case "overflow":
			return { kind: "overflow" };
		case "failed":
			return {
				kind: "failed",
				error: { name: change.error?.name, code: change.error?.code, message: change.error?.message },
			};
		default:
			return { kind: change.kind };
	}
}

async function generate() {
	const { Connection } = await import("/home/malachi/pi/packages/env/src/connection.ts");
	const { RemoteWatcher } = await import("/home/malachi/pi/packages/env/src/watch.ts");
	const { BACKGROUND_CONTEXT } = await import("/home/malachi/pi/packages/chord/src/context/index.ts");
	const context = BACKGROUND_CONTEXT;
	const directory = mkdtempSync(join(tmpdir(), "pi-env-oracle-"));
	const fixture = {};
	let scenarioIndex = 0;

	async function scenario(name, script, body) {
		scenarioIndex += 1;
		const recordPath = join(directory, `record-${scenarioIndex}.jsonl`);
		const scenarioPath = join(directory, `scenario-${scenarioIndex}.json`);
		writeFileSync(
			scenarioPath,
			JSON.stringify({ hello: { kind: "result", json: INFO }, ...script }),
		);
		process.env.PI_ENV_SCENARIO_FILE = scenarioPath;
		process.env.PI_ENV_RECORD = recordPath;
		const connection = new Connection({ command: [process.execPath, DAEMON] });
		let observed;
		try {
			observed = await body(connection);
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
		fixture[name] = { ...observed, clientFrames: inbound(frames) };
		delete process.env.PI_ENV_SCENARIO_FILE;
		delete process.env.PI_ENV_RECORD;
	}

	const targets = [
		{ path: "/w", recursive: true, exclude: { hidden: true, names: ["node_modules"] } },
		{ path: "/w/file.txt" },
	];

	const watch = (frames, then) => ({ kind: "reply", frames, then: then ?? { kind: "result", json: {} } });
	const ready = (mode) => ({ type: 4, json: { kind: "ready", mode } });
	const change = (json) => ({ type: 4, json: { kind: "change", ...json } });

	// `ready` first, then path changes and an overflow; `mode` follows the daemon's events.
	await scenario(
		"ready_and_changes",
		{
			ops: {
				watch: watch([
					ready("polling"),
					change({ mode: "polling", paths: ["/w/a.txt"] }),
					change({ paths: ["/w/b.txt", "/w/c.txt"] }),
					change({ overflow: true }),
				]),
			},
		},
		async (connection) => {
			const changes = [];
			const watcher = await RemoteWatcher.open(
				connection,
				targets,
				(change) => changes.push(changeShape(change)),
				{ mode: "polling", pollIntervalMs: 1000, maxDirectories: 5 },
			);
			const modeAfterOpen = watcher.mode;
			await new Promise((done) => setTimeout(done, 250));
			await watcher.stop(context);
			return { changes, modeAfterOpen, modeAfterStop: watcher.mode };
		},
	);

	// `mode: "native"` in a change switches the watcher to polling.
	await scenario(
		"change_switches_to_polling",
		{
			ops: {
				watch: watch([ready("native"), change({ mode: "polling", paths: ["/w/a"] })]),
			},
		},
		async (connection) => {
			const watcher = await RemoteWatcher.open(connection, targets, () => {}, {});
			// The daemon's events arrive together, so the reported mode is read once they settled.
			await new Promise((done) => setTimeout(done, 250));
			const modeAfterEvents = watcher.mode;
			await watcher.stop(context);
			return { modeAfterEvents };
		},
	);

	// An `error` event becomes a `failed` change and ends the watch; later events are ignored.
	await scenario(
		"error_event",
		{
			ops: {
				watch: watch(
					[
						ready("native"),
						{ type: 4, json: { kind: "error", code: "permission_denied", message: "denied" } },
						change({ paths: ["/w/after"] }),
					],
					{ kind: "none" },
				),
			},
		},
		async (connection) => {
			const changes = [];
			const watcher = await RemoteWatcher.open(connection, targets, (change) => changes.push(changeShape(change)));
			await new Promise((done) => setTimeout(done, 250));
			await watcher.stop(context);
			return { changes };
		},
	);

	// A second, non-permission error is `invalid`.
	await scenario(
		"error_event_invalid",
		{
			ops: {
				watch: watch(
					[
						ready("native"),
						{ type: 4, json: { kind: "error", code: "EIO", message: "i/o" } },
					],
					{ kind: "none" },
				),
			},
		},
		async (connection) => {
			const changes = [];
			const watcher = await RemoteWatcher.open(connection, targets, (change) => changes.push(changeShape(change)));
			await new Promise((done) => setTimeout(done, 200));
			await watcher.stop(context);
			return { changes };
		},
	);

	// `stop` cancels the watch request and drops every later change.
	await scenario(
		"stop_cancels",
		{
			ops: {
				watch: watch([ready("native"), change({ paths: ["/w/1"] })], { kind: "none" }),
			},
		},
		async (connection) => {
			const changes = [];
			const watcher = await RemoteWatcher.open(connection, targets, (change) => changes.push(changeShape(change)));
			await new Promise((done) => setTimeout(done, 150));
			await watcher.stop(context);
			await watcher.stop(context);
			return { changes };
		},
	);

	// A lost connection is retried after a second: the daemon starts again, reports ready, and the
	// watcher delivers `overflow` because changes in between were not seen.
	await scenario(
		"reconnect_reports_overflow",
		{
			ops: {
				watch: [
					watch([ready("native")], { kind: "exit", code: 1 }),
					watch([ready("native")], { kind: "none" }),
				],
			},
		},
		async (connection) => {
			const changes = [];
			const startedAt = Date.now();
			const watcher = await RemoteWatcher.open(connection, targets, (change) => changes.push(changeShape(change)));
			await new Promise((done) => setTimeout(done, 1800));
			await watcher.stop(context);
			return { changes, elapsedMs: Date.now() - startedAt };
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
	console.error(`env_watch: ${JSON.stringify(result).length} bytes`);
}

if (process.argv[1] !== undefined && import.meta.url === pathToFileURL(process.argv[1]).href) await main();

export { generate };

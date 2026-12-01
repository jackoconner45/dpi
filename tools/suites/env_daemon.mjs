// A scripted pi-env daemon, for the `env_*` oracle suites.
//
// `packages/env/src/connection.ts` starts its daemon as a child process and speaks the framed
// protocol in `packages/env/docs/protocol.md` over its stdin/stdout. To record what the original
// client puts on that wire without a real daemon binary, this script *is* the daemon: the suites
// spawn it as `[process.execPath, env_daemon.mjs]` and describe its behaviour in
// `PI_ENV_SCENARIO` (JSON); every frame it receives is appended to `PI_ENV_RECORD` as one JSON line.
//
// Scenario shape (all fields optional):
//
//   syncNoise   text written to stdout before the `PI-ENV <token>` sync line, like a login banner
//   delaySyncMs wait before the sync line
//   chunk       write every outbound byte range in pieces of this many bytes
//   chunkDelayMs delay between those pieces (default 2)
//   hello       reply script for the `hello` request (default: a fixed RemoteInfo)
//   ops         op -> reply script, or an array of scripts consumed in order (the last repeats)
//   pong        answer each client PING with its own PING, as the real daemon does
//
// A reply script is one of:
//   { kind: "result", json, payloadBase64 }         RESULT frame for the request id
//   { kind: "error",  json, payloadBase64 }         ERROR frame for the request id
//   { kind: "reply",  frames: [frame, ...] }        frames first, in order, then `then` (a script)
//   { kind: "frames", frames: [frame, ...] }        frames only, no answer (events, corrupt data)
//   { kind: "none" }                                no answer at all (silence)
//   { kind: "raw",    hex }                         these bytes verbatim
//   { kind: "exit",   code, stderr }                write stderr, then exit
// A frame is `{ type, json, payloadBase64, id? }`; `id` defaults to the request's id.

import { appendFileSync, readFileSync, writeSync } from "node:fs";

// A large scenario (payload bytes for `pread` replies) would exceed the environment size limit, so
// a suite may hand over a file path instead of the JSON itself.
const scenario = JSON.parse(
	process.env.PI_ENV_SCENARIO_FILE
		? readFileSync(process.env.PI_ENV_SCENARIO_FILE, "utf8")
		: (process.env.PI_ENV_SCENARIO ?? "{}"),
);
const recordPath = process.env.PI_ENV_RECORD;
const startedAt = process.hrtime.bigint();
const elapsedMs = () => Number((process.hrtime.bigint() - startedAt) / 1_000_000n);

const argv = process.argv.slice(2);
const token = argv[argv.indexOf("--token") + 1] ?? "";

function record(entry) {
	if (recordPath) appendFileSync(recordPath, `${JSON.stringify(entry)}\n`);
}

function writeAll(bytes) {
	let offset = 0;
	while (offset < bytes.length) offset += writeSync(1, bytes, offset, bytes.length - offset);
}

const delay = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

async function emit(bytes) {
	const chunk = scenario.chunk ?? 0;
	if (!chunk) {
		writeAll(bytes);
		return;
	}
	for (let offset = 0; offset < bytes.length; offset += chunk) {
		writeAll(bytes.subarray(offset, offset + chunk));
		await delay(scenario.chunkDelayMs ?? 2);
	}
}

function encodeFrame(type, id, json, payload) {
	const body = Buffer.from(JSON.stringify(json), "utf8");
	const header = Buffer.alloc(13);
	header.writeUInt32BE(9 + body.length + payload.length, 0);
	header.writeUInt8(type, 4);
	header.writeUInt32BE(id, 5);
	header.writeUInt32BE(body.length, 9);
	return Buffer.concat([header, body, payload]);
}

/// The frames of a script, with the request id filled in where the script left it out.
function framesOf(script, id) {
	return (script.frames ?? []).map((frame) =>
		encodeFrame(
			frame.type,
			frame.id ?? id,
			frame.json ?? {},
			frame.payloadBase64 ? Buffer.from(frame.payloadBase64, "base64") : Buffer.alloc(0),
		),
	);
}

const DEFAULT_HELLO = {
	kind: "result",
	json: {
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
	},
};

const used = new Map();
function nextScript(op) {
	const scripts = scenario.ops?.[op];
	const list = scripts === undefined ? [{ kind: "result", json: {} }] : Array.isArray(scripts) ? scripts : [scripts];
	const index = used.get(op) ?? 0;
	used.set(op, index + 1);
	return list[Math.min(index, list.length - 1)];
}

async function deliver(script, id) {
	switch (script.kind ?? "result") {
		case "none":
			return;
		case "result":
		case "error": {
			const type = (script.kind ?? "result") === "result" ? 2 : 3;
			const payload = script.payloadBase64 ? Buffer.from(script.payloadBase64, "base64") : Buffer.alloc(0);
			await emit(encodeFrame(type, id, script.json ?? {}, payload));
			return;
		}
		case "frames":
			for (const frame of framesOf(script, id)) await emit(frame);
			return;
		case "reply":
			for (const frame of framesOf(script, id)) await emit(frame);
			await deliver(script.then ?? { kind: "result", json: {} }, id);
			return;
		case "raw":
			await emit(Buffer.from(script.hex, "hex"));
			return;
		case "exit": {
			if (script.stderr) writeSync(2, script.stderr);
			process.exit(script.code ?? 1);
		}
	}
}

// Replies are serialized so a scripted pause in one reply cannot reorder the next.
let queue = Promise.resolve();
function enqueue(task) {
	queue = queue.then(task).catch(() => {});
	return queue;
}

async function handleRequest(type, id, json) {
	if (type === 6) {
		if (scenario.pong) await emit(encodeFrame(6, 0, {}));
		return;
	}
	if (type !== 1) return;
	const script = json.op === "hello" ? (scenario.hello ?? DEFAULT_HELLO) : nextScript(json.op);
	await deliver(script, id);
}

let buffer = Buffer.alloc(0);
function pump() {
	for (;;) {
		if (buffer.length < 4) return;
		const length = buffer.readUInt32BE(0);
		if (buffer.length < 4 + length) return;
		const frame = buffer.subarray(4, 4 + length);
		buffer = buffer.subarray(4 + length);
		const type = frame.readUInt8(0);
		const id = frame.readUInt32BE(1);
		const jsonLength = frame.readUInt32BE(5);
		let json;
		try {
			json = JSON.parse(frame.subarray(9, 9 + jsonLength).toString("utf8"));
		} catch {
			json = null;
		}
		record({
			t: elapsedMs(),
			type,
			id,
			json,
			payloadHex: frame.subarray(9 + jsonLength).toString("hex"),
			length,
			frameHex: frame.toString("hex"),
		});
		enqueue(() => handleRequest(type, id, json));
	}
}

process.stdin.on("data", (chunk) => {
	buffer = Buffer.concat([buffer, chunk]);
	pump();
});
process.stdin.on("end", () => process.exit(0));

if (scenario.syncNoise) writeAll(Buffer.from(scenario.syncNoise, "utf8"));
if (scenario.delaySyncMs) await delay(scenario.delaySyncMs);
writeAll(Buffer.from(`PI-ENV ${token}\n`, "utf8"));

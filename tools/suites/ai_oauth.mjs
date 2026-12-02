// Golden values for the provider OAuth flows (`packages/ai/src/auth/oauth/*.ts`).
//
// Every expectation here is recorded by importing and running the real TypeScript. The flows are
// network-shaped, so the recording replaces the three inputs the original reads from the ambient
// environment and nothing else:
//
//   1. **`fetch`.** A scripted handler answers each request and every request the flow made is
//      recorded verbatim: URL, method, the header record the flow wrote, and the body.
//   2. **Time.** `Date.now` and `setTimeout`/`clearTimeout` are replaced by a fake clock whose
//      timers the driver fires in order, so a device-code poll sequence is recorded as the exact
//      millisecond each poll left at, and the credential's `expires` is a deterministic value.
//   3. **Randomness.** `crypto.getRandomValues` and `crypto.randomUUID` are patched, so PKCE
//      challenges, callback paths and Radius state are deterministic. Two flows draw from
//      `node:crypto` instead (`randomBytes` in `openai-codex.ts` and `openai-chatgpt.ts`), which a
//      module import cannot be patched into: their `state`/`nonce` are recorded as the literal
//      `<state>`/`<nonce>`, and the fixture also records how long they were and that they are hex.
//
// Two things are recorded with a deliberate placeholder because the original's value cannot be
// reproduced by any port:
//
//   * `formatErrorDetails` appends `; stack=<V8 stack ...>` to the error message. The suite cuts the
//     message at `; stack=` (`stripStack`), and the port's message must equal the recorded prefix
//     exactly. The missing stack segment is documented in `crates/dpi-ai/src/oauth/mod.rs`.
//   * `JSON.parse`'s failure text is V8's ("Unexpected token 'x', ..."). An `invalidJson` case
//     records the message up to `; details=` and the port is required to keep that prefix and to add
//     a non-empty detail.
//
// The callback server is driven over a real loopback socket, so its response bytes are recorded raw;
// the transport-managed `Date`/`Connection`/`Keep-Alive` headers are removed (`dropTransportHeaders`)
// because Node derives them from the wall clock and the connection, not from the flow.
//
// `github-copilot.ts` imports the generated model catalog, whose JSON data file is gitignored and
// absent in this checkout; the loader hook below supplies a two-model stub so the module loads, and
// the fixture's `knownModelIds` are that stub's ids. The port takes the known ids from its caller for
// exactly this reason (see `crates/dpi-ai/src/oauth/github_copilot.rs`).
//
// `PI_OAUTH_CALLBACK_HOST` is read at module load, so the whole recording runs with it unset; the
// port's env override is covered by a cargo test instead.
//
// Usage: node tools/suites/ai_oauth.mjs > crates/dpi-ai/tests/fixtures/oauth.json

import { connect } from "node:net";
import { registerHooks } from "node:module";
import { setImmediate as realSetImmediate } from "node:timers";

const REPOSITORY_ROOT = "/home/malachi/pi";
const AI_SOURCE = `${REPOSITORY_ROOT}/packages/ai/src`;

const GITHUB_COPILOT_CATALOG_STUB = {
	"anthropic-api": {
		"chat:claude-sonnet-4.6": { type: "chat", id: "claude-sonnet-4.6" },
		"chat:claude-opus-4.6": { type: "chat", id: "claude-opus-4.6" },
	},
	"openai-api": {
		"chat:gpt-5.5": { type: "chat", id: "gpt-5.5" },
	},
};

registerHooks({
	resolve(specifier, context, nextResolve) {
		if (specifier.startsWith("@earendil-works/pi-ai")) {
			const sub = specifier.slice("@earendil-works/pi-ai".length).replace(/^\//, "");
			const target = sub ? `${AI_SOURCE}/${sub}.ts` : `${AI_SOURCE}/index.ts`;
			return { url: `file://${target}`, shortCircuit: true };
		}
		if (specifier.endsWith("/data/github-copilot.json") || specifier === "./data/github-copilot.json") {
			return { url: `file://${AI_SOURCE}/providers/data/github-copilot.json`, shortCircuit: true };
		}
		return nextResolve(specifier, context);
	},
	load(url, context, nextLoad) {
		if (url.endsWith("/providers/data/github-copilot.json")) {
			return { format: "json", source: JSON.stringify(GITHUB_COPILOT_CATALOG_STUB), shortCircuit: true };
		}
		return nextLoad(url, context);
	},
});

delete process.env.PI_OAUTH_CALLBACK_HOST;

// ---------------------------------------------------------------------------------------------
// Environment: fetch, clock, randomness
// ---------------------------------------------------------------------------------------------

const realFetch = globalThis.fetch;
const realDateNow = Date.now;
const realSetTimeout = globalThis.setTimeout;
const realClearTimeout = globalThis.clearTimeout;
const realGetRandomValues = globalThis.crypto.getRandomValues.bind(globalThis.crypto);
const realRandomUUID = globalThis.crypto.randomUUID.bind(globalThis.crypto);

const flush = async () => {
	for (let i = 0; i < 8; i++) await new Promise((resolve) => realSetImmediate(resolve));
};

/** A request a flow made, as the flow wrote it. */
function recordedRequest(input, init) {
	const url = typeof input === "string" ? input : input instanceof URL ? input.toString() : input.url;
	const body = init?.body;
	const headers = init?.headers;
	const headerRecord = [];
	if (headers instanceof Headers) {
		for (const [name, value] of headers.entries()) headerRecord.push([name, value]);
	} else if (headers) {
		for (const [name, value] of Object.entries(headers)) headerRecord.push([name, String(value)]);
	}
	return {
		url,
		method: init?.method ?? "GET",
		headers: headerRecord,
		body:
			body === undefined
				? null
				: typeof body === "string"
					? body
					: body instanceof URLSearchParams
						? body.toString()
						: String(body),
	};
}

/**
 * Replaces `fetch` for the duration of `run`. `handler(request)` returns either a `Response` or
 * `{ status, json }` / `{ status, text }`, and every request is appended to `requests`.
 */
async function withFetch(handler, run) {
	const requests = [];
	globalThis.fetch = async (input, init) => {
		const request = recordedRequest(input, init);
		requests.push(request);
		const answer = await handler(request);
		if (answer instanceof Response) return answer;
		if (answer === "reject") throw new TypeError("fetch failed");
		if (answer.text !== undefined) {
			return new Response(answer.text, { status: answer.status ?? 200, statusText: answer.statusText });
		}
		return new Response(JSON.stringify(answer.json), {
			status: answer.status ?? 200,
			statusText: answer.statusText,
			headers: { "content-type": "application/json" },
		});
	};
	try {
		return { result: await run(requests), requests };
	} finally {
		globalThis.fetch = realFetch;
	}
}

/** The fake clock: `Date.now` plus a timer queue the driver fires in time order. */
class FakeTime {
	constructor(startMs) {
		this.now = startMs;
		this.timers = new Map();
		this.nextId = 1;
		this.fired = [];
	}

	install() {
		Date.now = () => this.now;
		globalThis.setTimeout = (fn, ms) => {
			const id = this.nextId++;
			this.timers.set(id, { at: this.now + Math.max(0, Number(ms) || 0), fn });
			// Node's timeout handles carry `unref`/`ref`/`refresh`; undici calls them on the handle it
			// gets back, so the fake handle has to answer them or an unrelated module throws.
			return {
				id,
				unref() {
					return this;
				},
				ref() {
					return this;
				},
				hasRef() {
					return false;
				},
				refresh() {
					return this;
				},
				[Symbol.toPrimitive]() {
					return id;
				},
			};
		};
		globalThis.clearTimeout = (handle) => {
			this.timers.delete(typeof handle === "object" && handle !== null ? handle.id : handle);
		};
	}

	uninstall() {
		Date.now = realDateNow;
		globalThis.setTimeout = realSetTimeout;
		globalThis.clearTimeout = realClearTimeout;
	}

	earliest() {
		let best;
		for (const [id, timer] of this.timers) {
			if (!best || timer.at < best.timer.at) best = { id, timer };
		}
		return best;
	}

	/** Fires every timer that is due at or before advancing to the next one, then settles. */
	async step() {
		const next = this.earliest();
		if (!next) return false;
		this.now = Math.max(this.now, next.timer.at);
		this.timers.delete(next.id);
		this.fired.push(this.now);
		next.timer.fn();
		await flush();
		return true;
	}
}

/**
 * Runs `start` under a fake clock whose origin is `startMs` and records the millisecond each timer
 * fired at, relative to the origin. Returns the settled outcome rather than throwing, so a script can
 * record both the value and the error message.
 */
async function withFakeTime(startMs, start) {
	const fake = new FakeTime(startMs);
	fake.install();
	const outcome = { settled: false };
	const promise = Promise.resolve().then(start);
	promise.then(
		(value) => {
			outcome.settled = true;
			outcome.value = value;
		},
		(error) => {
			outcome.settled = true;
			outcome.error = error instanceof Error ? error.message : String(error);
		},
	);
	await flush();
	let guard = 0;
	while (!outcome.settled && fake.step !== undefined) {
		const stepped = await fake.step();
		if (!stepped) {
			await flush();
			if (outcome.settled) break;
			if (++guard > 100) throw new Error("the flow neither settled nor scheduled a timer");
			continue;
		}
		guard = 0;
	}
	await flush();
	fake.uninstall();
	if (!outcome.settled) throw new Error("the flow did not settle");
	const timings = fake.fired.map((at) => at - startMs);
	return outcome.error === undefined
		? { expected: { value: outcome.value }, timings, value: outcome.value }
		: { expected: { error: outcome.error }, timings };
}

/** Replaces the randomness `generatePKCE` and `crypto.randomUUID` call sites read. */
function withRandom({ fill, uuid }, run) {
	let next = fill;
	globalThis.crypto.getRandomValues = (array) => {
		for (let i = 0; i < array.length; i++) array[i] = next(i);
		return array;
	};
	globalThis.crypto.randomUUID = () => uuid;
	return Promise.resolve(run()).finally(() => {
		globalThis.crypto.getRandomValues = realGetRandomValues;
		globalThis.crypto.randomUUID = realRandomUUID;
	});
}

/** A deterministic `crypto.getRandomValues`: byte `i` of draw `n` is `n * 0x11 + i`. */
const sequentialFill = (draw) => (index) => (draw * 0x11 + index) & 0xff;

const ZERO_UUID = "11111111-2222-4333-8444-555555555555";

// ---------------------------------------------------------------------------------------------
// Recorded sections
// ---------------------------------------------------------------------------------------------

const { generatePKCE } = await import(`${AI_SOURCE}/auth/oauth/pkce.ts`);
const { trustedHttpUrl } = await import(`${AI_SOURCE}/auth/oauth/trusted-url.ts`);

/** `pkce.ts`: the challenge for a fixed verifier, and nothing else (the module exports one function). */
async function recordPkce() {
	const draws = [];
	for (const draw of [0, 1]) {
		const pkce = await withRandom({ fill: sequentialFill(draw), uuid: ZERO_UUID }, () => generatePKCE());
		draws.push({ draw, verifier: pkce.verifier, challenge: pkce.challenge });
	}
	// RFC 7636 appendix B. The suite computes the challenge the way `pkce.ts` does, so the expectation
	// still comes from the original's own expression of the algorithm rather than from the RFC text.
	const base64urlEncode = (bytes) => {
		let binary = "";
		for (const byte of bytes) binary += String.fromCharCode(byte);
		return btoa(binary).replace(/\+/g, "-").replace(/\//g, "_").replace(/=/g, "");
	};
	const rfcVerifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
	const digest = await crypto.subtle.digest("SHA-256", new TextEncoder().encode(rfcVerifier));
	return { draws, rfc: { verifier: rfcVerifier, challenge: base64urlEncode(new Uint8Array(digest)) } };
}

/** `trusted-url.ts`: the accepted and rejected inputs, with `new URL`'s normalization. */
function recordTrustedUrl() {
	const inputs = [
		"https://accounts.x.ai/oauth2/device",
		"HTTPS://ACCOUNTS.X.AI/oauth2/device",
		"https://accounts.x.ai:443/oauth2/device",
		"http://example.test/callback?code=a b#frag",
		"https://github.com/login/\x1b]8;;evil",
		"https://example.test/path with space",
		"https://example.test",
		"file:///etc/passwd",
		"javascript:alert(1)",
		"data:text/html,<script>",
		"ftp://example.test/x",
		"not a url",
		"//example.test/relative",
		"http://user:pass@example.test:8080/x",
		"http://[::1]:53692/callback",
		"http://example.test/a%2Fb?q=%20",
		`https://example.test/\u0001control`,
	];
	return inputs.map((input) => ({ input, expected: trustedHttpUrl(input) }));
}

const sections = {
	pkce: await recordPkce(),
	trustedUrl: recordTrustedUrl(),
};


const { pollOAuthDeviceCodeFlow } = await import(`${AI_SOURCE}/auth/oauth/device-code.ts`);
const { startOAuthCallbackServer, waitForCallbackOrManualInput } = await import(
	`${AI_SOURCE}/auth/oauth/callback-server.ts`
);

const START_MS = Date.parse("2026-03-09T00:00:00Z");

/** `device-code.ts`: every poll sequence, recorded as the millisecond each poll left at. */
async function recordDeviceCode() {
	const scripts = [
		{ name: "immediate", intervalSeconds: 2, expiresInSeconds: 30, results: [{ status: "pending" }, { status: "complete", value: "token" }] },
		{ name: "waitBeforeFirstPoll", intervalSeconds: 2, expiresInSeconds: 30, waitBeforeFirstPoll: true, results: [{ status: "complete", value: "token" }] },
		{ name: "slowDownWithoutInterval", intervalSeconds: 2, expiresInSeconds: 900, results: [{ status: "slow_down" }, { status: "complete", value: "token" }] },
		{ name: "slowDownWithServerInterval", intervalSeconds: 2, expiresInSeconds: 900, results: [{ status: "slow_down", intervalSeconds: 30 }, { status: "complete", value: "token" }] },
		{ name: "timeout", intervalSeconds: 5, expiresInSeconds: 12, results: [{ status: "pending" }, { status: "pending" }, { status: "pending" }] },
		{ name: "slowDownTimeout", intervalSeconds: 5, expiresInSeconds: 25, waitBeforeFirstPoll: true, results: [{ status: "slow_down" }, { status: "slow_down" }, { status: "pending" }] },
		{ name: "intervalFloor", intervalSeconds: 0.2, expiresInSeconds: 10, results: [{ status: "complete", value: "token" }] },
		{ name: "defaultInterval", results: [{ status: "complete", value: "token" }] },
		{ name: "failed", intervalSeconds: 1, expiresInSeconds: 30, results: [{ status: "failed", message: "provider said no" }] },
	];

	const recorded = [];
	for (const script of scripts) {
		const results = [...script.results];
		const polls = [];
		const outcome = await withFakeTime(START_MS, () =>
			pollOAuthDeviceCodeFlow({
				intervalSeconds: script.intervalSeconds,
				expiresInSeconds: script.expiresInSeconds,
				waitBeforeFirstPoll: script.waitBeforeFirstPoll,
				signal: new AbortController().signal,
				poll: async () => {
					polls.push(Date.now() - START_MS);
					const result = results.shift();
					if (!result) throw new Error("unexpected extra poll");
					return result;
				},
			}),
		);
		recorded.push({
			name: script.name,
			intervalSeconds: script.intervalSeconds ?? null,
			expiresInSeconds: script.expiresInSeconds ?? null,
			waitBeforeFirstPoll: script.waitBeforeFirstPoll === true,
			results: script.results,
			polls,
			timings: outcome.timings,
			expected: outcome.expected,
		});
	}

	// A cancelled wait: the poll aborts its own flow, and the sleep that follows reports it.
	const cancelled = await withFakeTime(START_MS, () => {
		const controller = new AbortController();
		return pollOAuthDeviceCodeFlow({
			intervalSeconds: 5,
			expiresInSeconds: 30,
			signal: controller.signal,
			poll: async () => {
				controller.abort();
				return { status: "pending" };
			},
		});
	});
	recorded.push({ name: "cancelled", cancelled: true, polls: [], timings: cancelled.timings, expected: cancelled.expected });

	return recorded;
}

// ---------------------------------------------------------------------------------------------
// The callback server, driven over a real loopback socket
// ---------------------------------------------------------------------------------------------

/** The transport-managed headers, which a port cannot reproduce byte for byte. */
const TRANSPORT_HEADERS = new Set(["date", "connection", "keep-alive", "transfer-encoding"]);

/** Undoes `Transfer-Encoding: chunked`, which Node picks when a response sets no content-length. */
function dechunk(body) {
	const out = [];
	let rest = body;
	for (;;) {
		const lineEnd = rest.indexOf("\r\n");
		if (lineEnd < 0) break;
		const size = Number.parseInt(rest.slice(0, lineEnd), 16);
		if (!Number.isFinite(size) || size === 0) break;
		out.push(rest.slice(lineEnd + 2, lineEnd + 2 + size));
		rest = rest.slice(lineEnd + 2 + size + 2);
	}
	return out.join("");
}

/** One raw HTTP/1.1 exchange, recorded as status, the flow's headers, and the body. */
function rawExchange(port, requestLine, method = "GET") {
	return new Promise((resolve, reject) => {
		const socket = connect({ host: "127.0.0.1", port }, () => {
			socket.write(`${method} ${requestLine} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n`);
		});
		const chunks = [];
		socket.on("data", (chunk) => chunks.push(chunk));
		socket.on("end", () => {
			const raw = Buffer.concat(chunks).toString("utf8");
			const separator = raw.indexOf("\r\n\r\n");
			const head = raw.slice(0, separator).split("\r\n");
			const statusLine = head[0];
			const status = Number(statusLine.split(" ")[1]);
			const chunked = head
				.slice(1)
				.some((line) => line.toLowerCase().startsWith("transfer-encoding:"));
			const headers = head
				.slice(1)
				.map((line) => {
					const index = line.indexOf(":");
					return [line.slice(0, index), line.slice(index + 1).trim()];
				})
				.filter(([name]) => !TRANSPORT_HEADERS.has(name.toLowerCase()));
			const body = raw.slice(separator + 4);
			resolve({ status, headers, body: chunked ? dechunk(body) : body });
		});
		socket.on("error", reject);
	});
}

function portOf(redirectUri) {
	return Number(new URL(redirectUri).port);
}

function cancelledSignal() {
	const controller = new AbortController();
	controller.abort();
	return controller.signal;
}

async function recordCallbackServer() {
	const stage = (name) => process.stderr.write(`  callbackServer: ${name}\n`);
	const recorded = { redirectUris: [], pages: [], waits: [], manual: [] };

	const start = (options = {}) =>
		startOAuthCallbackServer({
			providerName: "Example",
			host: "127.0.0.1",
			port: 0,
			path: "/callback",
			state: "expected-state",
			complete: async (code) => `completed:${code}`,
			...options,
		});

	const withServer = async (options, run) => {
		const server = await start(options);
		try {
			return await run(server);
		} finally {
			server.close();
		}
	};

	for (const options of [
		{},
		{ redirectHost: "localhost" },
		{ redirectHost: "::1" },
		{ host: "localhost", redirectHost: "localhost" },
	]) {
		await withServer(options, async (server) => {
			const uri = new URL(server.redirectUri);
			recorded.redirectUris.push({
				options: { redirectHost: options.redirectHost ?? null, host: options.host ?? "127.0.0.1" },
				scheme: uri.protocol,
				host: uri.hostname,
				path: uri.pathname,
			});
		});
	}

	// The pages. Each case is one request, its response bytes, and how the wait settled.
	const cases = [
		{ name: "success", completes: true, request: "/callback?code=the-code&state=expected-state" },
		{ name: "wrongPath", request: "/other" },
		{ name: "wrongState", request: "/callback?code=c&state=other" },
		{ name: "missingCode", request: "/callback?state=expected-state" },
		{ name: "providerError", completes: true, request: "/callback?error=access_denied&error_description=User+denied+access&state=expected-state" },
		{ name: "providerErrorWithoutDescription", completes: true, request: "/callback?error=access_denied&state=expected-state" },
	];
	const waitOutcome = async (server, completes) => {
		if (!completes) {
			// The flow keeps waiting after a rejected request: race the wait against a real timer so the
			// recording can say "still pending" without waiting for a callback that never comes.
			const pending = await Promise.race([
				server.wait().then(
					(value) => ({ resolved: value }),
					(error) => ({ rejected: error.message }),
				),
				new Promise((resolve) => realSetTimeout(() => resolve("pending"), 50)),
			]);
			server.cancel();
			await server.wait().catch(() => undefined);
			return { stillWaiting: pending === "pending" };
		}
		try {
			return { value: await server.wait() };
		} catch (error) {
			return { error: error.message };
		}
	};

	for (const item of cases) {
		stage(item.name);
		await withServer({}, async (server) => {
			const response = await rawExchange(portOf(server.redirectUri), item.request);
			const settled = await waitOutcome(server, item.completes === true);
			recorded.waits.push({ name: item.name, request: item.request, response, settled });
		});
	}

	stage("post");
	await withServer({}, async (server) => {
		const response = await rawExchange(portOf(server.redirectUri), "/callback?code=c&state=expected-state", "POST");
		recorded.waits.push({ name: "post", method: "POST", request: "/callback?code=c&state=expected-state", response });
		server.cancel();
		await server.wait();
	});

	stage("noState");
	await withServer({ state: undefined }, async (server) => {
		const response = await rawExchange(portOf(server.redirectUri), "/callback?code=no-state");
		recorded.waits.push({
			name: "noState",
			request: "/callback?code=no-state",
			response,
			settled: { value: await server.wait() },
		});
	});

	stage("completionFailure");
	await withServer(
		{
			complete: async () => {
				throw new Error("token exchange failed");
			},
		},
		async (server) => {
			const response = await rawExchange(portOf(server.redirectUri), "/callback?code=c&state=expected-state");
			let settled;
			try {
				settled = { value: await server.wait() };
			} catch (error) {
				settled = { error: error.message };
			}
			recorded.waits.push({ name: "completionFailure", request: "/callback?code=c&state=expected-state", response, settled });
		},
	);

	stage("secondCallback");
	{
		let finishExchange;
		const server = await start({
			complete: () =>
				new Promise((resolve) => {
					finishExchange = resolve;
				}),
		});
		const first = rawExchange(portOf(server.redirectUri), "/callback?code=c&state=expected-state");
		while (!finishExchange) await flush();
		const second = await rawExchange(portOf(server.redirectUri), "/callback?code=c&state=expected-state");
		server.cancel();
		finishExchange("done");
		const firstResponse = await first;
		recorded.waits.push({
			name: "secondCallback",
			first: { status: firstResponse.status, body: firstResponse.body },
			second: { status: second.status, body: second.body },
			settled: { value: await server.wait() },
		});
		server.close();
	}

	stage("cancelled");
	await withServer({}, async (server) => {
		server.cancel();
		const settled = { value: await server.wait() };
		const late = await rawExchange(portOf(server.redirectUri), "/callback?code=c&state=expected-state");
		recorded.waits.push({ name: "cancelled", response: { status: late.status, body: late.body }, settled });
	});

	stage("abortAndTimeout");
	{
		const controller = new AbortController();
		const server = await start({ signal: controller.signal });
		controller.abort();
		let settled;
		try {
			settled = { value: await server.wait() };
		} catch (error) {
			settled = { error: error.message };
		}
		recorded.waits.push({ name: "aborted", settled });
		server.close();
	}
	await withServer({ timeoutMs: 10 }, async (server) => {
		let settled;
		try {
			settled = { value: await server.wait() };
		} catch (error) {
			settled = { error: error.message };
		}
		recorded.waits.push({ name: "timeout", settled });
	});
	{
		let started;
		try {
			started = await start({ signal: cancelledSignal() });
			started.close();
			recorded.waits.push({ name: "alreadyAborted", settled: { value: "did not throw" } });
		} catch (error) {
			recorded.waits.push({ name: "alreadyAborted", settled: { error: error.message, code: error.code ?? null } });
		}
	}
	{
		const server = await start({});
		server.close();
		let settled;
		try {
			settled = { value: await server.wait() };
		} catch (error) {
			settled = { error: error.message };
		}
		recorded.waits.push({ name: "closed", settled });
	}

	stage("portInUse");
	// The requested port is taken: the error keeps Node's `code`, which the flows match on.
	{
		const blocker = await import("node:http").then(({ createServer }) => createServer());
		await new Promise((resolve) => blocker.listen(0, "127.0.0.1", resolve));
		try {
			const port = blocker.address().port;
			try {
				const server = await start({ port });
				server.close();
				recorded.waits.push({ name: "portInUse", settled: { value: "did not throw" } });
			} catch (error) {
				recorded.waits.push({ name: "portInUse", settled: { error: error.message, code: error.code ?? null } });
			}
		} finally {
			await new Promise((resolve) => blocker.close(resolve));
		}
	}

	stage("manual");
	const interaction = (prompt) => ({ signal: new AbortController().signal, prompt, notify: () => {} });

	await withServer({}, async (server) => {
		const pending = {
			message: "paste",
			placeholder: server.redirectUri,
		};
		const result = waitForCallbackOrManualInput(
			interaction(
				(prompt) =>
					new Promise((_, reject) => {
						prompt.signal?.addEventListener("abort", () => reject(new Error("prompt aborted")), { once: true });
					}),
			),
			server,
			pending,
		);
		await rawExchange(portOf(server.redirectUri), "/callback?code=from-browser&state=expected-state");
		recorded.manual.push({ name: "callbackWins", expected: await result });
	});

	await withServer({}, async (server) => {
		const result = await waitForCallbackOrManualInput(interaction(async () => "pasted"), server, {
			message: "paste",
			placeholder: server.redirectUri,
		});
		recorded.manual.push({ name: "manualWins", expected: result });
	});

	recorded.manual.push({
		name: "noServer",
		expected: await waitForCallbackOrManualInput(interaction(async () => "pasted"), undefined, {
			message: "paste",
			placeholder: "http://localhost/callback",
		}),
	});

	{
		const server = await start({});
		let outcome;
		try {
			outcome = {
				value: await waitForCallbackOrManualInput(
					interaction(async () => {
						throw new Error("prompt cancelled");
					}),
					server,
					{ message: "paste", placeholder: server.redirectUri },
				),
			};
		} catch (error) {
			outcome = { error: error.message };
		}
		server.close();
		recorded.manual.push({ name: "promptFailure", expected: outcome });
	}

	stage("done");
	return recorded;
}

// ---------------------------------------------------------------------------------------------
// Providers
// ---------------------------------------------------------------------------------------------

/** Records one flow's authorize URL, requests, prompts, events and credential. */
function normalizeEphemeralPort(text) {
	return text.replace(/:(\d{4,5})(?=[/?]|$)/g, ":<port>");
}

/** A JWT the original's `decodeJwt` accepts, from `{ payload }`. */
function jwt(payload, { parts = 3 } = {}) {
	const encode = (value) => Buffer.from(JSON.stringify(value)).toString("base64");
	return [encode({ alg: "none" }), encode(payload), "signature"].slice(0, parts).join(".");
}

function recordedCredential(credential) {
	const { type, access, refresh, expires, ...extras } = credential;
	return { type, access, refresh, expires, extras };
}

/** An interaction that answers each prompt from `answers` and records every prompt and event. */
function scriptedInteraction(answers, { signal } = {}) {
	const prompts = [];
	const events = [];
	return {
		interaction: {
			signal: signal ?? new AbortController().signal,
			notify: (event) => events.push(event),
			prompt: async (prompt) => {
				const { signal: _signal, ...recordedPrompt } = prompt;
				prompts.push(recordedPrompt);
				const answer = answers.shift();
				if (answer === undefined) throw new Error(`unexpected prompt: ${prompt.type}`);
				return typeof answer === "function" ? answer(prompt) : answer;
			},
		},
		prompts,
		events,
	};
}

/**
 * Pins `Date.now` without touching the timers: a flow that opens a real socket must keep Node's real
 * `setTimeout`, because undici's connect timeout calls `unref()` on the handle it gets back.
 */
async function withPinnedNow(nowMs, run) {
	Date.now = () => nowMs;
	try {
		return await run();
	} finally {
		Date.now = realDateNow;
	}
}

const { anthropicOAuth } = await import(`${AI_SOURCE}/auth/oauth/anthropic.ts`);

/** `anthropic.ts`: the two login methods, the JSON token request, and the refresh. */
async function recordAnthropic() {
	const recorded = {};
	const tokenAnswer = {
		json: { access_token: "access-token", refresh_token: "refresh-token", expires_in: 3600 },
	};

	// Copy-code login: no callback server, so the whole exchange is deterministic.
	{
		let authUrl = "";
		const scripted = scriptedInteraction([
			"copy_code",
			() => `copied-code#${new URL(authUrl).searchParams.get("state")}`,
		]);
		const notify = scripted.interaction.notify;
		scripted.interaction.notify = (event) => {
			if (event.type === "auth_url") authUrl = event.url;
			notify(event);
		};
		const run = await withRandom({ fill: sequentialFill(0), uuid: ZERO_UUID }, () =>
			withFetch(() => tokenAnswer, () =>
				withPinnedNow(START_MS, () => anthropicOAuth.login(scripted.interaction)),
			),
		);
		recorded.copyCode = {
			authUrl,
			progress: scripted.events.filter((event) => event.type === "progress").map((event) => event.message),
			instructions: scripted.events.find((event) => event.type === "auth_url").instructions,
			prompts: scripted.prompts,
			requests: run.requests,
			expected: recordedCredential(run.result),
		};
	}

	// Browser login with port 53692 occupied: the flow falls back to a free port, and the URL, the
	// prompt's placeholder and the exchange all carry that port.
	{
		const { createServer } = await import("node:http");
		const blocker = createServer();
		await new Promise((resolve) => {
			blocker.once("error", resolve);
			blocker.listen(53692, "127.0.0.1", resolve);
		});
		try {
			let authUrl = "";
			const scripted = scriptedInteraction([
				"browser",
				(prompt) => `${prompt.placeholder}?code=browser-code&state=${new URL(authUrl).searchParams.get("state")}`,
			]);
			const notify = scripted.interaction.notify;
			scripted.interaction.notify = (event) => {
				if (event.type === "auth_url") authUrl = event.url;
				notify(event);
			};
			const run = await withRandom({ fill: sequentialFill(1), uuid: ZERO_UUID }, () =>
				withFetch(() => tokenAnswer, () =>
					withPinnedNow(START_MS, () => anthropicOAuth.login(scripted.interaction)),
				),
			);
			// The port is ephemeral, so every occurrence of it is replaced by one placeholder.
			const placeholder = scripted.prompts.find((prompt) => prompt.type === "manual_code").placeholder;
			const port = new URL(placeholder).port;
			const blankPort = (text) => text.replaceAll(port, "<port>");
			recorded.browser = {
				authUrl: blankPort(authUrl),
				redirectUri: blankPort(placeholder),
				requests: run.requests.map((request) => ({ ...request, body: blankPort(request.body) })),
				expected: recordedCredential(run.result),
			};
		} finally {
			await new Promise((resolve) => blocker.close(resolve));
		}
	}

	recorded.refresh = await withFetch(
		() => ({ json: { access_token: "new-access", refresh_token: "new-refresh", expires_in: 3600 } }),
		() =>
			withPinnedNow(START_MS, () =>
				anthropicOAuth.refresh(
					{ type: "oauth", access: "old-access", refresh: "old-refresh", expires: 0 },
					new AbortController().signal,
				),
			),
	).then((run) => ({ requests: run.requests, expected: recordedCredential(run.result) }));

	// A failed exchange: the message is the original's, minus the V8 stack trace.
	const stripStack = (message) => message.replace(/; stack=[\s\S]*$/, "");
	const loginFailure = async (draw, answer, input) => {
		let authUrl = "";
		const scripted = scriptedInteraction(["copy_code", () => input(authUrl)]);
		const notify = scripted.interaction.notify;
		scripted.interaction.notify = (event) => {
			if (event.type === "auth_url") authUrl = event.url;
			notify(event);
		};
		return withRandom({ fill: sequentialFill(draw), uuid: ZERO_UUID }, () =>
			withFetch(answer, () =>
				withPinnedNow(START_MS, () =>
					anthropicOAuth.login(scripted.interaction).then(
						(value) => ({ value }),
						(error) => ({ error: error.message }),
					),
				),
			),
		).then((run) => ({ requests: run.requests, expected: run.result }));
	};

	const withState = (authUrl) => `the-code#${new URL(authUrl).searchParams.get("state")}`;
	const failed = await loginFailure(5, () => ({ status: 500, text: "boom" }), withState);
	recorded.exchangeFailure = {
		requests: failed.requests,
		expected: failed.expected.error === undefined ? failed.expected : { error: stripStack(failed.expected.error) },
	};

	const invalid = await loginFailure(6, () => ({ status: 200, text: "not-json" }), withState);
	{
		const message = stripStack(invalid.expected.error ?? "");
		const cut = message.indexOf("; details=");
		recorded.invalidJson = {
			expected: { prefix: cut < 0 ? message : message.slice(0, cut), hasDetails: cut >= 0 },
		};
	}

	const mismatched = await loginFailure(7, () => tokenAnswer, () => "the-code#wrong-state");
	recorded.stateMismatch = { expected: mismatched.expected, requests: mismatched.requests };

	recorded.unknownMethod = await anthropicOAuth.login(scriptedInteraction(["something-else"]).interaction).then(
		(value) => ({ value }),
		(error) => ({ error: error.message }),
	);

	recorded.missingCode = await anthropicOAuth.login(scriptedInteraction(["copy_code", "   "]).interaction).then(
		(value) => ({ value }),
		(error) => ({ error: error.message }),
	);

	recorded.toAuth = await anthropicOAuth.toAuth({ type: "oauth", access: "token", refresh: "r", expires: 0 });
	recorded.name = anthropicOAuth.name;
	recorded.isSubscription = anthropicOAuth.isSubscription ?? false;
	recorded.loginLabel = anthropicOAuth.loginLabel ?? null;
	return recorded;
}

sections.deviceCode = await recordDeviceCode();
process.stderr.write("recorded deviceCode\n");
sections.callbackServer = await recordCallbackServer();
process.stderr.write("recorded callbackServer\n");

sections.anthropic = await recordAnthropic();
process.stderr.write("recorded anthropic\n");

const { openaiCodexOAuth } = await import(`${AI_SOURCE}/auth/oauth/openai-codex.ts`);
const { openaiChatGPTOAuth } = await import(`${AI_SOURCE}/auth/oauth/openai-chatgpt.ts`);

/** The structured-error message with its V8 stack segment removed. */
const stripStack = (message) => message.replace(/; stack=[\s\S]*$/, "");

/** Runs `login`, returning either the credential or the error, never throwing. */
async function settle(run) {
	try {
		return { value: await run() };
	} catch (error) {
		return { error: stripStack(error.message) };
	}
}

function normalizeCodexState(url) {
	return url.replace(/state=[0-9a-f]{32}/, "state=<state>");
}

/** A browser-login interaction: selects `browser` and answers the manual prompt from the URL. */
function browserLogin(answerForManual, method = "browser") {
	let authUrl = "";
	const prompts = [];
	const events = [];
	return {
		interaction: {
			signal: new AbortController().signal,
			notify: (event) => {
				if (event.type === "auth_url") authUrl = event.url;
				events.push(event);
			},
			prompt: async (prompt) => {
				const { signal: _signal, ...rest } = prompt;
				prompts.push(rest);
				if (prompt.type === "select") return method;
				return answerForManual(authUrl);
			},
		},
		prompts,
		events,
		url: () => authUrl,
		authUrlEvent: () => events.find((event) => event.type === "auth_url"),
	};
}

const codexRedirect = (code) => (authUrl) =>
	`http://localhost:1455/auth/callback?code=${code}&state=${new URL(authUrl).searchParams.get("state") ?? ""}`;

/** `openai-codex.ts`: the browser originator, the device grant, the JWT account id, the refresh. */
async function recordOpenAiCodex() {
	const recorded = {};
	const accessToken = jwt({ "https://api.openai.com/auth": { chatgpt_account_id: "account-123" } });
	const tokenAnswer = { json: { access_token: accessToken, refresh_token: "refresh-token", expires_in: 3600 } };

	// Browser login through the pasted redirect URL; the state is `randomBytes(16).toString("hex")`.
	{
		const login = browserLogin(codexRedirect("pasted-code"));
		const run = await withRandom({ fill: sequentialFill(0), uuid: ZERO_UUID }, () =>
			withFetch(() => tokenAnswer, () => withPinnedNow(START_MS, () => openaiCodexOAuth.login(login.interaction))),
		);
		const authUrl = login.url();
		recorded.browser = {
			authUrl: normalizeCodexState(authUrl),
			stateLength: new URL(authUrl).searchParams.get("state").length,
			stateIsHex: /^[0-9a-f]+$/.test(new URL(authUrl).searchParams.get("state")),
			instructions: login.authUrlEvent().instructions,
			prompts: login.prompts,
			requests: run.requests,
			expected: recordedCredential(run.result),
		};
	}

	// The app's agent name becomes the originator.
	{
		const login = browserLogin(codexRedirect("pasted-code"));
		await withFetch(() => tokenAnswer, () =>
			withPinnedNow(START_MS, () => openaiCodexOAuth.login(login.interaction, { agentName: "my-app" })),
		);
		recorded.originator = new URL(login.url()).searchParams.get("originator");
	}

	// No account id in the token: login fails.
	{
		const login = browserLogin(codexRedirect("pasted-code"));
		recorded.withoutAccountId = await withFetch(
			() => ({ json: { access_token: jwt({ sub: "no-claim" }), refresh_token: "r", expires_in: 3600 } }),
			() => settle(() => withPinnedNow(START_MS, () => openaiCodexOAuth.login(login.interaction))),
		);
	}

	recorded.refresh = await withFetch(() => tokenAnswer, () =>
		withPinnedNow(START_MS, () =>
			openaiCodexOAuth
				.refresh({ type: "oauth", access: "old", refresh: "old-refresh", expires: 0 }, new AbortController().signal)
				.then((value) => ({ value: recordedCredential(value) })),
		),
	).then((run) => ({ requests: run.requests, expected: run.result }));

	recorded.refreshFailure = await withFetch(
		() => ({ status: 401, statusText: "Unauthorized", text: "could not validate" }),
		() =>
			openaiCodexOAuth
				.refresh({ type: "oauth", access: "old", refresh: "old", expires: 0 }, new AbortController().signal)
				.then(
					(value) => ({ value }),
					(error) => ({ error: stripStack(error.message) }),
				),
	).then((run) => ({ expected: run.result }));

	// The device grant: usercode, then pending until the authorization code arrives.
	{
		let deviceEvent;
		const scripted = scriptedInteraction(["device_code"]);
		scripted.interaction.notify = (event) => {
			if (event.type === "device_code") deviceEvent = event;
			scripted.events.push(event);
		};
		const outcome = await withFakeTime(START_MS, () =>
			withFetch(
				(request) => {
					if (request.url.endsWith("/deviceauth/usercode")) {
						return { json: { device_auth_id: "device-auth-id", user_code: "ABCD-1234", interval: "5" } };
					}
					if (request.url.endsWith("/deviceauth/token")) {
						if (scripted.pollCount === undefined) {
							scripted.pollCount = 0;
						}
						scripted.pollCount += 1;
						return scripted.pollCount === 1
							? { status: 403, json: { error: { code: "deviceauth_authorization_pending" } } }
							: { json: { authorization_code: "device-code", code_verifier: "device-verifier" } };
					}
					return {
						json: { access_token: accessToken, refresh_token: "refresh-token", expires_in: 3600 },
					};
				},
				() => openaiCodexOAuth.login(scripted.interaction),
			),
		);
		recorded.device = {
			deviceEvent: { ...deviceEvent, type: undefined },
			pollCount: scripted.pollCount,
			timings: outcome.timings,
			requests: outcome.value.requests,
			expected: { value: recordedCredential(outcome.value.result) },
		};
	}

	// Device failures: a 404 usercode endpoint, an invalid interval, and a 500 poll.
	const deviceLogin = (answer) =>
		withPinnedNow(START_MS, () =>
			settle(() =>
				withFetch(answer, () => {
					const scripted = scriptedInteraction(["device_code"]);
					return openaiCodexOAuth.login(scripted.interaction);
				}),
			),
		);
	recorded.deviceNotEnabled = await deviceLogin(() => ({ status: 404, text: "" }));
	recorded.deviceInvalidInterval = await deviceLogin(() => ({
		json: { device_auth_id: "id", user_code: "CODE", interval: -1 },
	}));
	{
		const outcome = await withFakeTime(START_MS, () =>
			withFetch(
				(request) => {
					if (request.url.endsWith("/deviceauth/usercode")) {
						return { json: { device_auth_id: "id", user_code: "CODE", interval: 5 } };
					}
					if (request.url.endsWith("/deviceauth/token")) {
						return { status: 500, json: { error: "server_error", error_description: "try again later" } };
					}
					return { json: {} };
				},
				() => openaiCodexOAuth.login(scriptedInteraction(["device_code"]).interaction),
			),
		);
		recorded.devicePollFailure = { timings: outcome.timings, expected: outcome.expected };
	}

	recorded.toAuth = await openaiCodexOAuth.toAuth({ type: "oauth", access: "token", refresh: "r", expires: 0 });
	recorded.name = openaiCodexOAuth.name;
	recorded.isSubscription = openaiCodexOAuth.isSubscription ?? false;
	recorded.loginLabel = openaiCodexOAuth.loginLabel ?? null;
	return recorded;
}

sections.openaiCodex = await recordOpenAiCodex();
process.stderr.write("recorded openaiCodex\n");

/** `openai-chatgpt.ts`: dynamic client registration, the issued client id, and the refresh. */
async function recordOpenAiChatGpt() {
	const recorded = {};
	const deviceId = "e61bbe28-07ef-466d-8e5d-a344f94ab305";
	const tokenAnswer = {
		json: {
			access_token: "access-token",
			refresh_token: "refresh-token",
			expires_in: 3600,
			id_token: "id-token",
			scope: "openid profile email offline_access resource.invoke chatgpt.tokens.use.direct",
		},
	};
	const redirectWith = (clientId) => (authUrl) => {
		const callback = new URL(new URL(authUrl).searchParams.get("redirect_uri"));
		callback.searchParams.set("code", "authorization-code");
		callback.searchParams.set("state", new URL(authUrl).searchParams.get("state"));
		if (clientId) callback.searchParams.set("client_id", clientId);
		return callback.toString();
	};
	const normalize = (url) =>
		url
			.replace(/state=[^&]+/, "state=<state>")
			.replace(/nonce=[^&]+/, "nonce=<nonce>")
			.replace(/code_challenge=[^&]+/, "code_challenge=<challenge>");

	// The happy path: the callback carries the issued client id and the granted scopes.
	{
		const login = browserLogin(redirectWith("oaiapp_issued"));
		const run = await withRandom({ fill: sequentialFill(2), uuid: ZERO_UUID }, () =>
			withFetch(() => tokenAnswer, () =>
				withPinnedNow(START_MS, () =>
					openaiChatGPTOAuth.login(login.interaction, { getDeviceId: () => deviceId }),
				),
			),
		);
		recorded.login = {
			authUrl: normalize(login.url()),
			instructions: login.authUrlEvent().instructions,
			prompts: login.prompts,
			requests: run.requests,
			expected: recordedCredential(run.result),
		};
	}

	// The app's agent name replaces the default hint.
	{
		const login = browserLogin(redirectWith("oaiapp_issued"));
		await withFetch(() => tokenAnswer, () =>
			withPinnedNow(START_MS, () =>
				openaiChatGPTOAuth.login(login.interaction, { getDeviceId: () => deviceId, agentName: "my-app" }),
			),
		);
		recorded.agentNameHint = new URL(login.url()).searchParams.get("agent_name_hint");
	}

	// Registration without an issued client id, an ungranted scope, and a device id that is not a UUID.
	{
		const login = browserLogin(redirectWith(undefined));
		recorded.withoutClientId = await withFetch(() => tokenAnswer, () =>
			settle(() => withPinnedNow(START_MS, () => openaiChatGPTOAuth.login(login.interaction, { getDeviceId: () => deviceId }))),
		);
	}
	{
		const login = browserLogin(redirectWith("oaiapp_issued"));
		recorded.withoutDirectScope = await withFetch(
			() => ({ json: { ...tokenAnswer.json, scope: "openid profile email offline_access resource.invoke" } }),
			() => settle(() => withPinnedNow(START_MS, () => openaiChatGPTOAuth.login(login.interaction, { getDeviceId: () => deviceId }))),
		);
	}
	recorded.withoutDeviceId = await settle(() =>
		withPinnedNow(START_MS, () => openaiChatGPTOAuth.login(browserLogin(redirectWith("x")).interaction)),
	);
	recorded.nonUuidDeviceId = await settle(() =>
		withPinnedNow(START_MS, () =>
			openaiChatGPTOAuth.login(browserLogin(redirectWith("x")).interaction, { getDeviceId: () => "not-a-uuid" }),
		),
	);

	// The manual redirect URL is parsed strictly: a bare code is not enough.
	{
		const result = await withPinnedNow(START_MS, () =>
			settle(() => openaiChatGPTOAuth.login(browserLogin(() => "just-a-code").interaction, { getDeviceId: () => deviceId })),
		);
		recorded.manualNotAUrl = { error: result.error };
	}
	{
		const result = await withPinnedNow(START_MS, () =>
			settle(() =>
				openaiChatGPTOAuth.login(browserLogin(() => "http://127.0.0.1:1455/other?code=c&state=s").interaction, {
					getDeviceId: () => deviceId,
				}),
			),
		);
		recorded.manualWrongPath = { error: result.error };
	}

	// The refresh carries the issued client id and stores the replacement scopes.
	recorded.refresh = await withFetch(
		() => ({ json: { ...tokenAnswer.json, access_token: "new-access", refresh_token: "new-refresh" } }),
		() =>
			withPinnedNow(START_MS, () =>
				openaiChatGPTOAuth
					.refresh(
						{
							type: "oauth",
							access: "old-access",
							refresh: "old-refresh",
							expires: 0,
							clientId: "oaiapp_existing",
							scopes: ["openid", "profile"],
						},
						new AbortController().signal,
					)
					.then((value) => ({ value: recordedCredential(value) })),
			),
	).then((run) => ({ requests: run.requests, expected: run.result }));

	// A refresh response without a new refresh token is rejected.
	{
		const { refresh_token: _drop, ...withoutRefresh } = tokenAnswer.json;
		recorded.refreshWithoutRotation = await withFetch(
			() => ({ json: withoutRefresh }),
			() =>
				openaiChatGPTOAuth
					.refresh(
						{ type: "oauth", access: "old", refresh: "old", expires: 0, clientId: "oaiapp" },
						new AbortController().signal,
					)
					.then(
						(value) => ({ value }),
						(error) => ({ error: stripStack(error.message) }),
					),
		).then((run) => ({ expected: run.result }));
	}
	recorded.refreshWithoutClientId = await withFetch(
		() => ({ json: tokenAnswer.json }),
		() =>
			openaiChatGPTOAuth
				.refresh({ type: "oauth", access: "old", refresh: "old", expires: 0 }, new AbortController().signal)
				.then(
					(value) => ({ value }),
					(error) => ({ error: stripStack(error.message) }),
				),
	).then((run) => ({ expected: run.result }));

	recorded.toAuth = await openaiChatGPTOAuth.toAuth({ type: "oauth", access: "token", refresh: "r", expires: 0 });
	recorded.name = openaiChatGPTOAuth.name;
	recorded.isSubscription = openaiChatGPTOAuth.isSubscription ?? false;
	recorded.loginLabel = openaiChatGPTOAuth.loginLabel ?? null;
	return recorded;
}

sections.openaiChatGpt = await recordOpenAiChatGpt();
process.stderr.write("recorded openaiChatGpt\n");

const { githubCopilotOAuth } = await import(`${AI_SOURCE}/auth/oauth/github-copilot.ts`);
const { kimiCodingOAuth } = await import(`${AI_SOURCE}/auth/oauth/kimi-coding.ts`);
const { metaOAuth } = await import(`${AI_SOURCE}/auth/oauth/meta.ts`);
const { openRouterOAuth } = await import(`${AI_SOURCE}/auth/oauth/openrouter.ts`);
const { createRadiusOAuth } = await import(`${AI_SOURCE}/auth/oauth/radius.ts`);
const { xaiOAuth } = await import(`${AI_SOURCE}/auth/oauth/xai.ts`);

/** The Copilot login's gateway, with the model catalog the case supplies. */
function copilotGateway({ catalog, policy = () => ({ status: 200, text: "" }), catalogAnswer }) {
	return (request) => {
		if (request.url.endsWith("/login/device/code")) {
			return {
				json: {
					device_code: "device-code",
					user_code: "ABCD-EFGH",
					verification_uri: "https://github.com/login/device",
					interval: 1,
					expires_in: 900,
				},
			};
		}
		if (request.url.endsWith("/login/oauth/access_token")) {
			return { json: { access_token: "ghu_refresh_token" } };
		}
		if (request.url.includes("/copilot_internal/v2/token")) {
			return {
				json: {
					token: "tid=test;exp=9999999999;proxy-ep=proxy.individual.githubcopilot.com;",
					expires_at: 9999999999,
				},
			};
		}
		if (request.url.endsWith("/models")) {
			return catalogAnswer ? catalogAnswer(request) : { json: { data: catalog } };
		}
		if (request.url.includes("/models/") && request.url.endsWith("/policy")) {
			return policy(request);
		}
		throw new Error(`unexpected request: ${request.url}`);
	};
}

/** `github-copilot.ts`: the device grant, the catalog classification, the policy POSTs, the refresh. */
async function recordGitHubCopilot() {
	const recorded = {};

	// Login on github.com with a catalog that exercises every policy branch.
	{
		const catalog = [
			{ id: "claude-sonnet-4.6", model_picker_enabled: true, policy: { state: "enabled" }, capabilities: { supports: { tool_calls: true } } },
			{ id: "claude-opus-4.6", model_picker_enabled: true, policy: { state: "unconfigured" }, capabilities: { supports: { tool_calls: true } } },
			{ id: "gpt-5.5", model_picker_enabled: false, policy: { state: "enabled" }, capabilities: { supports: { tool_calls: true } } },
			{ id: "remote-only-model", model_picker_enabled: true, policy: { state: "unconfigured" }, capabilities: { supports: { tool_calls: true } } },
			{ id: "decisions-model", model_picker_enabled: false, capabilities: { type: "decisions", supports: {} } },
			{ id: "disabled-decisions", model_picker_enabled: false, policy: { state: "disabled" }, capabilities: { type: "decisions", supports: {} } },
			{ id: "tool-incapable", model_picker_enabled: true, policy: { state: "unconfigured" }, capabilities: { supports: { tool_calls: false } } },
		];
		const scripted = scriptedInteraction([""]);
		const outcome = await withFakeTime(START_MS, () =>
			withFetch(copilotGateway({ catalog }), () => githubCopilotOAuth.login(scripted.interaction)),
		);
		recorded.login = {
			prompts: scripted.prompts,
			events: scripted.events,
			timings: outcome.timings,
			requests: outcome.value.requests,
			expected: recordedCredential(outcome.value.result),
		};
	}

	// An enterprise domain: every URL moves to that host.
	{
		const scripted = scriptedInteraction(["https://company.ghe.com"]);
		const outcome = await withFakeTime(START_MS, () =>
			withFetch(copilotGateway({ catalog: [] }), () => githubCopilotOAuth.login(scripted.interaction)),
		);
		recorded.enterprise = {
			requests: outcome.value.requests.map((request) => request.url),
			expected: recordedCredential(outcome.value.result),
		};
	}
	recorded.invalidDomain = await withFetch(
		copilotGateway({ catalog: [] }),
		() => settle(() => githubCopilotOAuth.login(scriptedInteraction(["not a domain"]).interaction)),
	);
	recorded.untrustedVerificationUri = await withFetch(
		(request) =>
			request.url.endsWith("/login/device/code")
				? {
						json: {
							device_code: "d",
							user_code: "U",
							verification_uri: "$(id>/tmp/pwned)",
							interval: 1,
							expires_in: 900,
						},
					}
				: { status: 500, text: "" },
		() => settle(() => githubCopilotOAuth.login(scriptedInteraction([""]).interaction)),
	);

	// The refresh re-derives the catalog and keeps the enterprise domain; a throttled catalog is not
	// retried during a refresh.
	const refresh = (catalogAnswer, credential = {}) =>
		withFetch(
			(request) => {
				if (request.url.includes("/copilot_internal/v2/token")) {
					return { json: { token: "tid=test;exp=9999999999;proxy-ep=proxy.individual.githubcopilot.com;", expires_at: 9999999999 } };
				}
				if (request.url.endsWith("/models")) return catalogAnswer(request);
				throw new Error(`unexpected request: ${request.url}`);
			},
			() =>
				withPinnedNow(START_MS, () =>
					githubCopilotOAuth.refresh(
						{ type: "oauth", access: "old-access", refresh: "ghu_refresh_token", expires: 0, ...credential },
						new AbortController().signal,
					),
				),
		).then((run) => ({ requests: run.requests, expected: recordedCredential(run.result) }));

	recorded.refresh = await refresh(() => ({
		json: {
			data: [
				{ id: "claude-sonnet-4.6", model_picker_enabled: true, capabilities: { type: "chat", supports: { tool_calls: true } } },
				{ id: "decisions-model", model_picker_enabled: false, capabilities: { type: "decisions", supports: {} } },
				{ id: "disabled-decisions", model_picker_enabled: false, policy: { state: "disabled" }, capabilities: { type: "decisions", supports: {} } },
			],
		},
	}));
	recorded.refreshEnterprise = await refresh(() => ({ json: { data: [] } }), { enterpriseUrl: "company.ghe.com" });
	{
		const run = await withFetch(
			(request) => {
				if (request.url.includes("/copilot_internal/v2/token")) {
					return { json: { token: "tid=test;exp=9999999999;proxy-ep=proxy.individual.githubcopilot.com;", expires_at: 9999999999 } };
				}
				return { status: 429, statusText: "", json: { error: "too many requests" } };
			},
			() =>
				withPinnedNow(START_MS, () =>
					settle(() =>
						githubCopilotOAuth.refresh(
							{ type: "oauth", access: "old-access", refresh: "ghu_refresh_token", expires: 0 },
							new AbortController().signal,
						),
					),
				),
		);
		recorded.refreshThrottled = { requests: run.requests, expected: run.result };
	}

	// `toAuth`: the proxy endpoint from the access token, the enterprise domain, or the default.
	recorded.toAuth = {};
	for (const [name, credential] of Object.entries({
		proxy: { access: "tid=abc;exp=123;proxy-ep=proxy.enterprise.example;rest" },
		enterprise: { access: "no-proxy-ep", enterpriseUrl: "https://company.ghe.com" },
		individual: { access: "no-proxy-ep" },
	})) {
		recorded.toAuth[name] = await githubCopilotOAuth.toAuth({
			type: "oauth",
			refresh: "r",
			expires: 0,
			...credential,
		});
	}

	recorded.name = githubCopilotOAuth.name;
	recorded.isSubscription = githubCopilotOAuth.isSubscription ?? false;
	recorded.loginLabel = githubCopilotOAuth.loginLabel ?? null;
	recorded.knownModelIds = Object.keys(
		(await import(`${AI_SOURCE}/providers/github-copilot.models.ts`)).GITHUB_COPILOT_MODELS,
	);
	return recorded;
}

sections.githubCopilot = await recordGitHubCopilot();
process.stderr.write("recorded githubCopilot\n");

const KIMI_CLIENT_ID = "17e5f671-d194-4dfb-9706-5516cb48c098";
const META_CLIENT_ID = "1031625952748946";
const XAI_CLIENT_ID = "b1a00492-073a-47ea-816f-4c329264a828";

/** `kimi-coding.ts`: the device grant, the host override, the refresh and its retries. */
async function recordKimiCoding() {
	const recorded = {};
	const host = "https://auth.kimi.com";
	const deviceAnswer = (overrides = {}) => ({
		json: {
			user_code: "ABCD-1234",
			device_code: "device-code-123",
			verification_uri: "https://www.kimi.com/code",
			verification_uri_complete: "https://www.kimi.com/code?user_code=ABCD-1234",
			interval: 5,
			expires_in: 600,
			...overrides,
		},
	});
	const gateway = (answers) => (request) => {
		if (request.url === `${host}/api/oauth/device_authorization`) return deviceAnswer();
		if (request.url === `${host}/api/oauth/token`) {
			const answer = answers.shift();
			if (!answer) throw new Error("unexpected token poll");
			return answer;
		}
		throw new Error(`unexpected request: ${request.url}`);
	};

	// Login: one pending poll, then the token pair.
	{
		const scripted = scriptedInteraction([]);
		const outcome = await withFakeTime(START_MS, () =>
			withFetch(
				gateway([
					{ status: 400, json: { error: "authorization_pending" } },
					{ json: { access_token: "access-token", refresh_token: "refresh-token", expires_in: 3600 } },
				]),
				() => kimiCodingOAuth.login(scripted.interaction),
			),
		);
		recorded.login = {
			events: scripted.events,
			timings: outcome.timings,
			requests: outcome.value.requests,
			expected: recordedCredential(outcome.value.result),
		};
	}

	// The host override, trailing slashes removed.
	{
		process.env.KIMI_CODE_OAUTH_HOST = "https://auth.example.com/";
		try {
			const urls = [];
			const outcome = await withFakeTime(START_MS, () =>
				withFetch(
					(request) => {
						urls.push(request.url);
						if (request.url.endsWith("/device_authorization")) return deviceAnswer({ interval: 1 });
						return { json: { access_token: "a", refresh_token: "r", expires_in: 60 } };
					},
					() => kimiCodingOAuth.login(scriptedInteraction([]).interaction),
				),
			);
			recorded.hostOverride = { urls, expected: recordedCredential(outcome.value.result) };
		} finally {
			delete process.env.KIMI_CODE_OAUTH_HOST;
		}
	}

	recorded.expired = await withFakeTime(START_MS, () =>
		withFetch(gateway([{ status: 400, json: { error: "expired_token" } }]), () =>
			settle(() => kimiCodingOAuth.login(scriptedInteraction([]).interaction)),
		),
	).then((outcome) => outcome.expected);
	recorded.denied = await withFakeTime(START_MS, () =>
		withFetch(gateway([{ status: 400, json: { error: "access_denied" } }]), () =>
			settle(() => kimiCodingOAuth.login(scriptedInteraction([]).interaction)),
		),
	).then((outcome) => outcome.expected);

	const refreshCredential = { type: "oauth", access: "old-access", refresh: "old-refresh", expires: 0 };
	recorded.refresh = await withFetch(
		() => ({ json: { access_token: "new-access", refresh_token: "new-refresh", expires_in: 3600 } }),
		() =>
			withPinnedNow(START_MS, () =>
				kimiCodingOAuth.refresh(refreshCredential, new AbortController().signal).then((value) => ({ value: recordedCredential(value) })),
			),
	).then((run) => ({ requests: run.requests, expected: run.result }));

	// 429 is retried after one second; a 5xx is retried too; `invalid_grant` is not.
	{
		let calls = 0;
		const outcome = await withFakeTime(START_MS, () =>
			withFetch(
				() => {
					calls += 1;
					if (calls === 1) return { status: 429, json: { error: "temporarily_unavailable" } };
					return { json: { access_token: "a", refresh_token: "r", expires_in: 60 } };
				},
				() => settle(() => kimiCodingOAuth.refresh(refreshCredential, new AbortController().signal)),
			),
		);
		recorded.refreshRetry = { calls, timings: outcome.timings, expected: outcome.expected };
	}
	recorded.refreshInvalidGrant = await withFetch(
		() => ({ status: 400, json: { error: "invalid_grant" } }),
		() => settle(() => withPinnedNow(START_MS, () => kimiCodingOAuth.refresh(refreshCredential, new AbortController().signal))),
	);
	{
		let calls = 0;
		const outcome = await withFakeTime(START_MS, () =>
			withFetch(
				() => {
					calls += 1;
					return { status: 503, text: "unavailable" };
				},
				() => settle(() => kimiCodingOAuth.refresh(refreshCredential, new AbortController().signal)),
			),
		);
		recorded.refreshExhausted = { calls, timings: outcome.timings, expected: outcome.expected };
	}

	recorded.toAuth = await kimiCodingOAuth.toAuth({ type: "oauth", access: "token", refresh: "r", expires: 0 });
	recorded.name = kimiCodingOAuth.name;
	recorded.isSubscription = kimiCodingOAuth.isSubscription ?? false;
	recorded.loginLabel = kimiCodingOAuth.loginLabel ?? null;
	return recorded;
}

sections.kimiCoding = await recordKimiCoding();
process.stderr.write("recorded kimiCoding\n");

/** `meta.ts`: the device grant, the identity token, and the Model API key mint. */
async function recordMeta() {
	const recorded = {};
	const authorization = "https://auth.meta.com/oidc/device/authorization/";
	const token = "https://auth.meta.com/oidc/device/token/";
	const mint = "https://api.meta.ai/muse-code/key";
	const dayMs = 24 * 60 * 60 * 1000;

	{
		const scripted = scriptedInteraction([]);
		const answers = [
			{ status: 400, json: { error: "authorization_pending" } },
			{ json: { access_token: "identity-token", token_type: "Bearer" } },
		];
		const outcome = await withFakeTime(START_MS, () =>
			withFetch(
				(request) => {
					if (request.url === authorization) {
						return {
							json: {
								device_code: "device-code-123",
								user_code: "ABCD-1234",
								verification_uri: "https://auth.meta.com/oauth/device/",
								verification_uri_complete: "https://auth.meta.com/oauth/device/?code=ABCD-1234",
								interval: 5,
								expires_in: 600,
							},
						};
					}
					if (request.url === token) return answers.shift();
					return { json: { api_key: "LLM|minted-key" } };
				},
				() => metaOAuth.login(scripted.interaction),
			),
		);
		recorded.login = {
			events: scripted.events,
			timings: outcome.timings,
			requests: outcome.value.requests,
			expected: recordedCredential(outcome.value.result),
		};
	}

	recorded.refresh = await withFetch(
		() => ({ json: { api_key: "LLM|fresh-key" } }),
		() =>
			withPinnedNow(START_MS, () =>
				metaOAuth
					.refresh({ type: "oauth", refresh: "identity-token", access: "LLM|old-key", expires: 1 }, new AbortController().signal)
					.then((value) => ({ value: recordedCredential(value) })),
			),
	).then((run) => ({ requests: run.requests, expected: run.result, lifetimeMs: dayMs }));

	recorded.refreshNoKey = await withFetch(
		() => ({ json: { require_payment: true, action_url: "https://dev.meta.ai/billing" } }),
		() =>
			metaOAuth
				.refresh({ type: "oauth", refresh: "identity-token", access: "", expires: 1 }, new AbortController().signal)
				.then(
					(value) => ({ value }),
					(error) => ({ error: stripStack(error.message) }),
				),
	).then((run) => ({ expected: run.result }));

	recorded.refreshExpired = await withFetch(
		() => ({ status: 401, json: { error_description: "token expired" } }),
		() =>
			metaOAuth
				.refresh({ type: "oauth", refresh: "identity-token", access: "old", expires: 1 }, new AbortController().signal)
				.then(
					(value) => ({ value }),
					(error) => ({ error: stripStack(error.message) }),
				),
	).then((run) => ({ expected: run.result }));

	recorded.toAuth = await metaOAuth.toAuth({ type: "oauth", refresh: "identity-token", access: "LLM|key", expires: 1 });
	recorded.name = metaOAuth.name;
	recorded.isSubscription = metaOAuth.isSubscription ?? false;
	recorded.loginLabel = metaOAuth.loginLabel ?? null;
	recorded.clientId = META_CLIENT_ID;
	return recorded;
}

sections.meta = await recordMeta();
process.stderr.write("recorded meta\n");

const OPENROUTER_TOKEN_URL = "https://openrouter.ai/api/v1/auth/keys";

/** `openrouter.ts`: the one-shot loopback, the permanent key exchange, and the error shapes. */
async function recordOpenRouter() {
	const recorded = {};
	const keyAnswer = { json: { key: "sk-or-test" } };

	// The manual path: a pasted redirect URL carries the code.
	{
		const login = browserLogin((authUrl) => `${new URL(authUrl).searchParams.get("callback_url")}?code=manual-code`);
		const run = await withFetch(
			(request) => (request.url === OPENROUTER_TOKEN_URL ? keyAnswer : realFetch(request.url)),
			() =>
				withRandom({ fill: sequentialFill(3), uuid: ZERO_UUID }, () =>
					withPinnedNow(START_MS, async () => {
						const result = await openRouterOAuth.login(login.interaction);
						recorded.callbackUrl = new URL(login.url()).searchParams.get("callback_url");
						return result;
					}),
				),
		);
		recorded.manual = {
			authUrl: normalizeEphemeralPort(login.url().replace(/callback_url=[^&]+/, "callback_url=<callback>")),
			progress: login.events
				.filter((event) => event.type === "progress")
				.map((event) => normalizeEphemeralPort(event.message)),
			instructions: login.authUrlEvent().instructions,
			prompts: login.prompts.map((prompt) => ({
				...prompt,
				placeholder: normalizeEphemeralPort(prompt.placeholder ?? ""),
			})),
			requests: run.requests.map((request) => ({ ...request, url: normalizeEphemeralPort(request.url) })),
			expected: recordedCredential(run.result),
		};
	}

	// The loopback path: the browser reaches the callback, and the page is the sign-in page.
	{
		const page = { status: 0, body: "" };
		const login = browserLogin(() => new Promise(() => {}));
		let callbackFetch;
		const run = await withFetch(
			(request) => {
				if (request.url === OPENROUTER_TOKEN_URL) return keyAnswer;
				return realFetch(request.url).then(async (response) => {
					page.status = response.status;
					page.body = await response.text();
					return { status: response.status, text: "" };
				});
			},
			() =>
				withRandom({ fill: sequentialFill(4), uuid: "11111111-2222-4333-8444-555555555555" }, () =>
					withPinnedNow(START_MS, async () => {
						const pending = openRouterOAuth.login(login.interaction);
						while (!login.url()) await flush();
						const callbackUrl = new URL(new URL(login.url()).searchParams.get("callback_url"));
						callbackUrl.searchParams.set("code", "authorization-code");
						callbackFetch = globalThis.fetch(callbackUrl);
						const result = await pending;
						await callbackFetch;
						return result;
					}),
				),
		);
		recorded.loopback = {
			authUrl: normalizeEphemeralPort(login.url().replace(/callback_url=[^&]+/, "callback_url=<callback>")),
			requests: run.requests.map((request) => ({ ...request, url: normalizeEphemeralPort(request.url) })),
			page: { status: page.status, endsWithClosePage: page.body.includes("Signed in to OpenRouter") },
			expected: recordedCredential(run.result),
		};
	}

	// Failures: the exchange's error detail, a missing key, an empty paste, a cancelled prompt.
	const loginWithAnswer = (answer, paste) =>
		withFetch(answer, () =>
			withPinnedNow(START_MS, () =>
				settle(() => {
					let login;
					login = browserLogin(() => paste(login.url()));
					return openRouterOAuth.login(login.interaction);
				}),
			),
		).then((run) => ({ requests: run.requests, expected: run.result }));

	recorded.exchangeFailure = await loginWithAnswer(
		(request) => (request.url === OPENROUTER_TOKEN_URL ? { status: 403, json: { error: { message: "invalid code" } } } : realFetch(request.url)),
		(authUrl) => `${new URL(authUrl).searchParams.get("callback_url")}?code=bad-code`,
	);
	recorded.withoutKey = await loginWithAnswer(
		(request) => (request.url === OPENROUTER_TOKEN_URL ? { json: { user_id: "user-1" } } : realFetch(request.url)),
		(authUrl) => `${new URL(authUrl).searchParams.get("callback_url")}?code=code-without-key`,
	);
	recorded.emptyInput = await loginWithAnswer(() => keyAnswer, () => "   ");
	recorded.promptCancelled = await loginWithAnswer(() => keyAnswer, () => {
		throw new Error("Login cancelled");
	});

	recorded.toAuth = await openRouterOAuth.toAuth({ type: "oauth", access: "token", refresh: "", expires: Number.MAX_SAFE_INTEGER });
	recorded.refreshKeepsCredential = await openRouterOAuth.refresh(
		{ type: "oauth", access: "token", refresh: "", expires: Number.MAX_SAFE_INTEGER },
		new AbortController().signal,
	);
	recorded.name = openRouterOAuth.name;
	recorded.isSubscription = openRouterOAuth.isSubscription ?? false;
	recorded.loginLabel = openRouterOAuth.loginLabel ?? null;
	return recorded;
}

sections.openrouter = await recordOpenRouter();
process.stderr.write("recorded openrouter\n");

const RADIUS_GATEWAY = "https://radius.example";

/** `radius.ts`: the gateway device grant, the refresh, the discovery and the browser exchange. */
async function recordRadius() {
	const recorded = {};
	const oauth = createRadiusOAuth({ name: "Radius", gateway: RADIUS_GATEWAY });

	{
		const scripted = scriptedInteraction(["device-code"]);
		const outcome = await withFakeTime(START_MS, () =>
			withFetch(
				(request) => {
					if (request.url === `${RADIUS_GATEWAY}/v1/oauth/device`) {
						return {
							json: {
								device_code: "device-code",
								user_code: "ABCD-1234",
								verification_uri: "https://radius-ui.example/pair",
								expires_in: 600,
								interval: 5,
							},
						};
					}
					if (request.url === `${RADIUS_GATEWAY}/v1/oauth/token`) {
						return {
							json: {
								access_token: "access-token",
								refresh_token: "refresh-token",
								expires_in: 3600,
								scope: "gateway offline_access",
							},
						};
					}
					throw new Error(`unexpected request: ${request.url}`);
				},
				() => oauth.login(scripted.interaction),
			),
		);
		recorded.device = {
			prompts: scripted.prompts,
			events: scripted.events,
			timings: outcome.timings,
			requests: outcome.value.requests,
			expected: recordedCredential(outcome.value.result),
		};
	}

	recorded.refresh = await withFetch(
		() => ({ json: { access_token: "new-access", refresh_token: "new-refresh", expires_in: 3600 } }),
		() =>
			withPinnedNow(START_MS, () =>
				oauth
					.refresh({ type: "oauth", access: "old", refresh: "old-refresh", expires: 0 }, new AbortController().signal)
					.then((value) => ({ value: recordedCredential(value) })),
			),
	).then((run) => ({ requests: run.requests, expected: run.result }));

	// The discovery response decides the browser endpoint; anything that is not http(s) is refused.
	const browser = (discoveryAnswer) =>
		withFetch(discoveryAnswer, () =>
			settle(() => withPinnedNow(START_MS, () => oauth.login(scriptedInteraction(["browser"]).interaction))),
		);
	recorded.badDiscovery = await browser(() => ({ json: { issuer: "https://radius-ui.example" } }));
	recorded.untrustedDiscovery = await browser(() => ({ json: { authorizationEndpoint: "file:///payload.app" } }));
	recorded.untrustedDeviceUri = await withFakeTime(START_MS, () =>
		withFetch(
			() => ({ json: { device_code: "d", user_code: "U", verification_uri: "file:///payload.app", expires_in: 600 } }),
			() => settle(() => oauth.login(scriptedInteraction(["device-code"]).interaction)),
		),
	).then((outcome) => outcome.expected);

	// A token request failure keeps the gateway's OAuth error in the message.
	recorded.tokenFailure = await withFakeTime(START_MS, () =>
		withFetch(
			(request) => {
				if (request.url === `${RADIUS_GATEWAY}/v1/oauth/device`) {
					return {
						json: {
							device_code: "device-code",
							user_code: "ABCD-1234",
							verification_uri: "https://radius-ui.example/pair",
							expires_in: 600,
							interval: 5,
						},
					};
				}
				return { status: 400, json: { error: "invalid_grant", error_description: "code expired" } };
			},
			() => settle(() => oauth.login(scriptedInteraction(["device-code"]).interaction)),
		),
	).then((outcome) => outcome.expected);

	// The browser flow: discovery, the authorize URL, and the code exchanged on the callback.
	{
		let page = { status: 0, body: "" };
		let authorizeUrl = "";
		const scripted = scriptedInteraction(["browser"]);
		scripted.interaction.notify = (event) => {
			if (event.type === "progress") scripted.events.push(event);
			if (event.type !== "auth_url") return;
			scripted.events.push(event);
			authorizeUrl = event.url;
			const callback = new URL(new URL(event.url).searchParams.get("redirect_uri"));
			callback.searchParams.set("code", "browser-code");
			callback.searchParams.set("state", new URL(event.url).searchParams.get("state"));
			scripted.callback = realFetch(callback).then(async (response) => {
				page = { status: response.status, body: await response.text() };
			});
		};
		const run = await withRandom({ fill: sequentialFill(5), uuid: "11111111-2222-4333-8444-555555555555" }, () =>
			withFetch(
				(request) => {
					if (request.url === `${RADIUS_GATEWAY}/v1/oauth`) {
						return { json: { authorizationEndpoint: `${RADIUS_GATEWAY}/authorize` } };
					}
					if (request.url === `${RADIUS_GATEWAY}/v1/oauth/token`) {
						return { json: { access_token: "access", refresh_token: "refresh", expires_in: 3600 } };
					}
					return realFetch(request.url);
				},
				() =>
					withPinnedNow(START_MS, async () => {
						const credential = await oauth.login(scripted.interaction);
						await scripted.callback;
						return credential;
					}),
			),
		);
		recorded.browser = {
			authUrl: authorizeUrl,
			events: scripted.events.map((event) => (event.type === "auth_url" ? { ...event, url: "<url>" } : event)),
			requests: run.requests,
			page: { status: page.status, endsWithClosePage: page.body.includes("Signed in to Radius.") },
			expected: recordedCredential(run.result),
		};
	}

	recorded.name = oauth.name;
	recorded.toAuth = await oauth.toAuth({ type: "oauth", access: "token", refresh: "r", expires: 0 });
	return recorded;
}

sections.radius = await recordRadius();
process.stderr.write("recorded radius\n");

const XAI_DEVICE_CODE_URL = "https://auth.x.ai/oauth2/device/code";
const XAI_TOKEN_URL = "https://auth.x.ai/oauth2/token";

/** `xai.ts`: the device grant, the verification URI rules, and the refresh's refresh-token rule. */
async function recordXai() {
	const recorded = {};
	const deviceAnswer = (overrides = {}) => ({
		json: {
			device_code: "device-code",
			user_code: "ABCD-1234",
			verification_uri: "https://accounts.x.ai/oauth2/device",
			expires_in: 900,
			interval: 5,
			...overrides,
		},
	});
	const tokenAnswer = (overrides = {}) => ({
		json: { access_token: "access-token", refresh_token: "refresh-token", expires_in: 21600, token_type: "Bearer", ...overrides },
	});

	// pending, then slow_down with a server interval of 10, then the token pair.
	{
		const scripted = scriptedInteraction([]);
		const answers = [
			{ status: 400, json: { error: "authorization_pending" } },
			{ status: 400, json: { error: "slow_down", interval: 10 } },
			tokenAnswer(),
		];
		const outcome = await withFakeTime(START_MS, () =>
			withFetch(
				(request) => (request.url === XAI_DEVICE_CODE_URL ? deviceAnswer() : answers.shift()),
				() => xaiOAuth.login(scripted.interaction),
			),
		);
		recorded.login = {
			events: scripted.events,
			timings: outcome.timings,
			requests: outcome.value.requests,
			expected: recordedCredential(outcome.value.result),
		};
	}

	// `verification_uri_complete` wins; `interval: 0` falls back to the poller's default.
	{
		const scripted = scriptedInteraction([]);
		const outcome = await withFakeTime(START_MS, () =>
			withFetch(
				(request) =>
					request.url === XAI_DEVICE_CODE_URL
						? deviceAnswer({
								interval: 0,
								verification_uri_complete: "https://accounts.x.ai/oauth2/device?user_code=ABCD-1234",
							})
						: tokenAnswer(),
				() => xaiOAuth.login(scripted.interaction),
			),
		);
		recorded.verificationUriComplete = {
			events: scripted.events,
			timings: outcome.timings,
			expected: recordedCredential(outcome.value.result),
		};
	}

	const loginFailure = (answer) =>
		withFakeTime(START_MS, () =>
			withFetch(answer, () => settle(() => xaiOAuth.login(scriptedInteraction([]).interaction))),
		).then((outcome) => outcome.expected);
	recorded.untrustedComplete = await loginFailure(() =>
		deviceAnswer({ verification_uri_complete: "http://accounts.x.ai/oauth2/device?user_code=ABCD-1234" }),
	);
	recorded.untrustedUri = await loginFailure(() => deviceAnswer({ verification_uri: "file:///etc/passwd" }));
	recorded.notAUrl = await loginFailure(() => deviceAnswer({ verification_uri: "not a url" }));
	// The token poll's own failures: the device code request succeeds first.
	const pollFailure = (answer) =>
		withFakeTime(START_MS, () =>
			withFetch(
				(request) => (request.url === XAI_DEVICE_CODE_URL ? deviceAnswer({ interval: 1 }) : answer()),
				() => settle(() => xaiOAuth.login(scriptedInteraction([]).interaction)),
			),
		).then((outcome) => ({ timings: outcome.timings, expected: outcome.expected }));
	recorded.denied = await pollFailure(() => ({ status: 400, json: { error: "access_denied" } }));
	recorded.authorizationDenied = await pollFailure(() => ({ status: 400, json: { error: "authorization_denied" } }));
	recorded.expiredToken = await pollFailure(() => ({ status: 400, json: { error: "expired_token" } }));
	recorded.deviceFailure = await pollFailure(() => ({
		status: 500,
		json: { error: "server_error", error_description: "try later" },
	}));

	const refresh = (answer) =>
		withFetch(answer, () =>
			withPinnedNow(START_MS, () =>
				xaiOAuth
					.refresh({ type: "oauth", access: "old-access", refresh: "old-refresh", expires: 0 }, new AbortController().signal)
					.then(
						(value) => ({ value: recordedCredential(value) }),
						(error) => ({ error: stripStack(error.message) }),
					),
			),
		).then((run) => ({ requests: run.requests, expected: run.result }));

	recorded.refreshRotated = await refresh(() => tokenAnswer({ access_token: "new-access", refresh_token: "new-refresh" }));
	recorded.refreshUnrotated = await refresh(() => tokenAnswer({ access_token: "newer-access", refresh_token: undefined }));
	recorded.refreshWithoutExpiry = await refresh(() => tokenAnswer({ expires_in: undefined }));
	recorded.refreshMissingAccess = await refresh(() => tokenAnswer({ access_token: undefined }));
	recorded.refreshError = await refresh(() => ({
		status: 400,
		json: { error: "invalid_grant", error_description: "refresh token revoked" },
	}));

	recorded.toAuth = await xaiOAuth.toAuth({ type: "oauth", access: "token", refresh: "r", expires: 0 });
	recorded.name = xaiOAuth.name;
	recorded.isSubscription = xaiOAuth.isSubscription ?? false;
	recorded.loginLabel = xaiOAuth.loginLabel ?? null;
	return recorded;
}

sections.xai = await recordXai();
process.stderr.write("recorded xai\n");

// Every flow's identity, as `load.ts` exposes it: the name, the subscription flag, the selector
// label, and the request auth each derives.
sections.flows = {
	anthropic: {
		name: sections.anthropic.name,
		isSubscription: sections.anthropic.isSubscription,
		loginLabel: sections.anthropic.loginLabel,
		toAuth: sections.anthropic.toAuth,
	},
	openaiCodex: {
		name: sections.openaiCodex.name,
		isSubscription: sections.openaiCodex.isSubscription,
		loginLabel: sections.openaiCodex.loginLabel,
		toAuth: sections.openaiCodex.toAuth,
	},
	openaiChatGpt: {
		name: sections.openaiChatGpt.name,
		isSubscription: sections.openaiChatGpt.isSubscription,
		loginLabel: sections.openaiChatGpt.loginLabel,
		toAuth: sections.openaiChatGpt.toAuth,
	},
	githubCopilot: {
		name: sections.githubCopilot.name,
		isSubscription: sections.githubCopilot.isSubscription,
		loginLabel: sections.githubCopilot.loginLabel,
		toAuth: sections.githubCopilot.toAuth,
	},
	kimiCoding: {
		name: sections.kimiCoding.name,
		isSubscription: sections.kimiCoding.isSubscription,
		loginLabel: sections.kimiCoding.loginLabel,
		toAuth: sections.kimiCoding.toAuth,
	},
	meta: {
		name: sections.meta.name,
		isSubscription: sections.meta.isSubscription,
		loginLabel: sections.meta.loginLabel,
		toAuth: sections.meta.toAuth,
	},
	openrouter: {
		name: sections.openrouter.name,
		isSubscription: sections.openrouter.isSubscription,
		loginLabel: sections.openrouter.loginLabel,
		toAuth: sections.openrouter.toAuth,
	},
	xai: {
		name: sections.xai.name,
		isSubscription: sections.xai.isSubscription,
		loginLabel: sections.xai.loginLabel,
		toAuth: sections.xai.toAuth,
	},
	radius: { name: sections.radius.name, toAuth: sections.radius.toAuth },
};

process.stdout.write(`${JSON.stringify(sections, null, 2)}\n`);
process.exit(0);

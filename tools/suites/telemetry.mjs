// Golden values for the telemetry contract, the in-memory adapter and the text renderer.
//
// Loads packages/telemetry/src directly (Node 26 strips types) and records what the original does:
// metric instrument sequences, recorded span trees, store query results, propagation round trips and
// `renderTrace`'s exact text. Every timestamp is scripted through `Date.now`/`performance.now`, and
// every scripted reading keeps `wall - monotonic === ORIGIN`, so the first `telemetryNow()` anchors
// onto `ORIGIN` (which is what `performance.timeOrigin` is in the Rust replay) and no later reading
// re-anchors. `performance.timeOrigin` itself cannot be written, which is why the readings are
// chosen to agree with an origin the port sets explicitly.
//
// `crypto.randomUUID` is replaced too, so a recorder's carrier scope is reproducible.
//
// Span scripts are declarative, because the Rust replay has to reproduce the same creation order,
// event order and clock readings. A node is:
//
//   { name, at, attributes?, events?, links?, children?, endAttributes?, status?, error? }
//
// and the replay always does, in this order: start the span at `at` (with `attributes` and `links`),
// record each event at its `at`, recurse into `children` in order, merge `endAttributes`, set
// `status`, and finally throw `error` or return. `links[].to` is an index into the flat list of spans
// created so far, in creation order.

import {
	createTypedMetrics,
	createTypedSpanStarter,
	defineTelemetrySchema,
	InMemoryTelemetryContext,
	NOOP_TELEMETRY_CONTEXT,
	NOOP_TELEMETRY_METRICS,
	NOOP_TELEMETRY_PROPAGATION,
	telemetryNow,
} from "/home/malachi/pi/packages/telemetry/src/index.ts";
import { renderTrace } from "/home/malachi/pi/packages/telemetry/src/render.ts";

const ORIGIN = 19_995;
let wall = 20_000;

Date.now = () => wall;
performance.now = () => wall - ORIGIN;

let scopeCounter = 0;
crypto.randomUUID = () => `scope-${++scopeCounter}`;

function setWall(value) {
	wall = value;
}

/** Runs `body` with the scripted clock reading `value`. */
async function at(value, body) {
	const previous = wall;
	wall = value;
	try {
		return await body();
	} finally {
		wall = previous;
	}
}

/** A recorder whose carrier scope is `scope`, with the UUID counter aligned to it. */
function recorder(scope) {
	scopeCounter = Number(scope.slice("scope-".length)) - 1;
	return new InMemoryTelemetryContext();
}

/**
 * Runs one declarative span script and returns its outcome.
 *
 * `created` collects the spans in creation order so `links[].to` can name an earlier one; `sink`
 * is the recorder a root starts from (the recorder or an extracted parent).
 */
async function runScript(context, roots) {
	const created = [];
	const outcome = { kind: "ok" };

	const build = async (parent, node) => {
		await at(node.at, async () => {
			const options = { name: node.name };
			if (node.attributes) options.attributes = node.attributes;
			if (node.links) {
				options.links = node.links.map((link) => ({
					context: created[link.to],
					...(link.attributes ? { attributes: link.attributes } : {}),
				}));
			}
			try {
				await parent.startSpan(options, async (span) => {
					created.push(span);
					for (const event of node.events ?? []) {
						await at(event.at, async () => span.addEvent(event.name, event.attributes));
					}
					for (const child of node.children ?? []) await build(span, child);
					// A span's end reading is whatever the clock says when the callback resolves; a
					// node that sets `endAt` advances it, which is how a duration gets a value.
					if (node.endAt !== undefined) setWall(node.endAt);
					if (node.endAttributes) span.setAttributes(node.endAttributes);
					if (node.status) span.setStatus(node.status);
					if (node.error) {
						throw Object.assign(new Error(node.error.message), { name: node.error.name });
					}
				});
			} catch (error) {
				outcome.kind = "error";
				outcome.name = error.name;
				outcome.message = error.message;
				throw error;
			}
		});
	};

	for (const root of roots) {
		try {
			await build(context, root);
		} catch {
			// The outcome carries the failure; the remaining roots are not started, which is what a
			// failing script means.
			break;
		}
	}
	return outcome;
}

/** `JSON.parse(JSON.stringify(value))`, which is how a carrier crosses a process boundary. */
function overTheWire(value) {
	return value === undefined ? undefined : JSON.parse(JSON.stringify(value));
}

function handBuiltSpan(id, overrides = {}) {
	return {
		id,
		traceId: "trace",
		name: id,
		startedMs: 0,
		endedMs: 10,
		attributes: {},
		events: [],
		links: [],
		status: { status: "ok" },
		...overrides,
	};
}

export async function generate() {
	const result = {};

	// --- The no-op context ---------------------------------------------------------------------
	let admitted = false;
	let nestedSame = false;
	let firstNoop;
	const noopValue = await NOOP_TELEMETRY_CONTEXT.startSpan(
		{ name: "noop.first", attributes: { kind: "test" } },
		async (span) => {
			admitted = true;
			firstNoop = span;
			const child = await span.startSpan({ name: "noop.child" }, (childSpan) => childSpan);
			nestedSame = Object.is(child, span);
			span.addEvent("event", { count: 1 });
			span.setAttributes({ complete: true });
			span.setStatus({ status: "error", error: { name: "Expected", message: "test" } });
			span.addLink({ context: span });
			return 42;
		},
	);
	const noopRejections = [];
	for (const kind of ["sync", "async"]) {
		const thrown = { kind };
		try {
			await NOOP_TELEMETRY_CONTEXT.startSpan({ name: kind }, () => {
				if (kind === "sync") throw thrown;
				return Promise.reject(thrown);
			});
			noopRejections.push({ kind, rejected: false });
		} catch (error) {
			noopRejections.push({ kind, rejected: true, sameValue: Object.is(error, thrown) });
		}
	}
	result.noop = {
		value: noopValue,
		admitted,
		nestedSame,
		metricsSame: Object.is(firstNoop.metrics, NOOP_TELEMETRY_METRICS),
		propagationSame: Object.is(firstNoop.propagation, NOOP_TELEMETRY_PROPAGATION),
		rootMetricsSame: Object.is(NOOP_TELEMETRY_CONTEXT.metrics, NOOP_TELEMETRY_METRICS),
		counterShared: Object.is(NOOP_TELEMETRY_METRICS.counter("a", { unit: "By" }), NOOP_TELEMETRY_METRICS.counter("b")),
		upDownShared: Object.is(NOOP_TELEMETRY_METRICS.upDownCounter("a"), NOOP_TELEMETRY_METRICS.upDownCounter("b")),
		histogramShared: Object.is(NOOP_TELEMETRY_METRICS.histogram("a"), NOOP_TELEMETRY_METRICS.histogram("b")),
		injectUndefined: NOOP_TELEMETRY_PROPAGATION.inject(NOOP_TELEMETRY_CONTEXT) === undefined,
		extractIsRoot: Object.is(NOOP_TELEMETRY_PROPAGATION.extract({ unknown: "format" }), NOOP_TELEMETRY_CONTEXT),
		rejections: noopRejections,
	};

	// --- Metric instrument sequences -----------------------------------------------------------
	const plain = recorder("scope-1");
	await at(20_001, async () => {
		plain.counter("network.bytes", { description: "Encoded bytes", unit: "By" }).add(12, { direction: "out" });
		const active = plain.upDownCounter("calls.active");
		active.add(1);
		active.add(-1);
		const duration = plain.histogram("call.duration", { unit: "ms", boundaries: [1, 10, 100] });
		await plain.startSpan({ name: "measured" }, async (span) => {
			duration.record(5, { method: "read" }, span);
			await at(20_002, async () => duration.record(-2));
			duration.record(0, { method: "write" });
		});
	});
	const plainMetrics = plain.getMetrics();
	const plainSpans = plain.getSpans();
	const plainRows = await at(20_001, async () => plain.findMetrics({ name: "call.duration" }));

	// All six attribute kinds survive a measurement unchanged.
	const shapes = recorder("scope-2");
	await at(30_000, async () => {
		shapes.counter("shapes").add(1, {
			text: "a",
			number: 2.5,
			flag: true,
			texts: ["a", "b"],
			numbers: [1, 2],
			flags: [true, false],
		});
	});
	const shapeMetrics = shapes.getMetrics();

	// A typed schema binds names, kinds and metadata onto the instruments it hands out.
	const trafficSchema = {
		version: 1,
		spans: {},
		metrics: {
			"network.bytes": {
				kind: "counter",
				description: "Encoded bytes",
				unit: "By",
				attributes: {
					direction: {
						type: "string",
						values: ["in", "out"],
						required: true,
						description: "Direction",
						cardinality: "low",
					},
				},
			},
			"network.active": { kind: "upDownCounter", description: "Open links", attributes: {} },
		},
	};
	const latencySchema = {
		version: 1,
		spans: {},
		metrics: {
			"call.duration": {
				kind: "histogram",
				description: "Call duration",
				unit: "ms",
				boundaries: [1, 10, 100],
				attributes: { method: { type: "string", required: false, description: "Method" } },
			},
		},
	};
	const bound = recorder("scope-3");
	await at(40_000, async () => {
		const metrics = createTypedMetrics(bound, [defineTelemetrySchema(trafficSchema), defineTelemetrySchema(latencySchema)]);
		metrics.counter("network.bytes").add(128, { direction: "out" });
		metrics.upDownCounter("network.active").add(1);
		metrics.upDownCounter("network.active").add(-1);
		await bound.startSpan({ name: "request" }, (span) => {
			metrics.histogram("call.duration").record(12, { method: "read" }, span);
			metrics.histogram("call.duration").record(13);
			metrics.histogram("call.duration").record(14, undefined, span);
		});
	});
	const boundMetrics = bound.getMetrics();
	const boundSpans = bound.getSpans();
	const boundRows = await at(40_000, async () => bound.findMetrics({ name: "network.bytes" }));

	result.metrics = {
		plain: { measurements: plainMetrics, spans: plainSpans, rows: plainRows },
		attributeShapes: shapeMetrics,
		bound: { measurements: boundMetrics, spans: boundSpans, rows: boundRows },
	};

	// --- Metric queries ------------------------------------------------------------------------
	const queried = recorder("scope-4");
	await at(20_001, async () => {
		const counter = queried.counter("hits", { unit: "By" });
		counter.add(2, { method: "read", valid: true });
		counter.add(3, { valid: true, method: "read" });
		counter.add(11, { method: "write", valid: 1 });
		queried.counter("other").add(100, { method: "read", valid: true });
	});
	await at(30_001, async () => {
		queried.counter("hits", { unit: "By" }).add(7, { method: "read", valid: true });
	});
	result.metricQueries = [];
	for (const [name, query] of [
		["all", { name: "hits" }],
		["interval", { name: "hits", startMin: 20_000, startMax: 20_000 }],
		["attributes", { name: "hits", attributes: { method: "read", valid: true } }],
		["numeric-attribute", { name: "hits", attributes: { valid: 1 } }],
		["from-thirty", { name: "hits", startMin: 30_000 }],
		["missing", { name: "absent" }],
	]) {
		result.metricQueries.push({ name, query, rows: await at(40_001, async () => queried.findMetrics(query)) });
	}

	// --- Scripted span trees -------------------------------------------------------------------
	const treeScripts = [
		{
			name: "nested-tree",
			scope: "scope-5",
			roots: [
				{
					name: "root",
					at: 20_000,
					attributes: { request: "a b", attempt: 2, cached: false, tags: ["a", "b"], sizes: [1, 2] },
					events: [
						{ name: "started", at: 20_000.5, attributes: { phase: "tools" } },
						{ name: "waiting", at: 20_001 },
					],
					children: [
						{ name: "child.first", at: 20_002 },
						{
							name: "child.second",
							at: 20_003,
							status: { status: "error", error: { name: "Expected", message: "failed call" } },
							children: [{ name: "grandchild", at: 20_003.5 }],
						},
					],
					endAttributes: { done: true, ignored_shape: [true, false] },
				},
			],
		},
		{
			name: "links-initial-and-late",
			scope: "scope-6",
			roots: [
				{ name: "target", at: 22_000 },
				{
					name: "linked",
					at: 22_001,
					links: [{ to: 0, attributes: { reason: ["initial"] } }],
					children: [{ name: "late", at: 22_002, links: [{ to: 0, attributes: { reason: "late" } }, { to: 1 }] }],
				},
			],
		},
		{
			name: "throws-become-errors",
			scope: "scope-7",
			roots: [
				{
					name: "outer",
					at: 24_000,
					children: [{ name: "inner", at: 24_001, error: { name: "TypeError", message: "bad input" } }],
				},
			],
		},
		{
			name: "explicit-status-survives-throw",
			scope: "scope-8",
			roots: [
				{
					name: "kept",
					at: 26_000,
					status: { status: "ok" },
					error: { name: "Error", message: "after explicit status" },
				},
			],
		},
		{
			name: "durations",
			scope: "scope-19",
			roots: [
				{
					name: "timed",
					at: 90_000,
					events: [
						{ name: "early", at: 90_000.25 },
						{ name: "late", at: 90_010.5, attributes: { step: 2 } },
					],
					children: [{ name: "inner", at: 90_001, endAt: 90_003.75 }],
					endAt: 90_125.5,
				},
			],
		},
		{
			name: "two-roots",
			scope: "scope-9",
			roots: [
				{ name: "first", at: 28_000 },
				{ name: "second", at: 28_001, attributes: { order: 2 } },
			],
		},
	];
	result.trees = [];
	for (const script of treeScripts) {
		const context = recorder(script.scope);
		const outcome = await runScript(context, script.roots);
		const page = await at(30_000, async () => context.findTraces({ limit: 100 }));
		result.trees.push({
			name: script.name,
			scope: script.scope,
			roots: script.roots,
			outcome,
			spans: context.getSpans(),
			page,
			renders: page.traces.map((trace) => renderTrace(trace.spans)),
		});
	}

	// --- Trace queries over a scripted store ---------------------------------------------------
	const storeRoots = [
		{
			name: "old",
			at: 10_000,
			children: [
				{ name: "recent-child", at: 30_000, attributes: { left: 1 } },
				{ name: "split", at: 30_001, attributes: { right: 2 } },
			],
		},
		{
			name: "wanted",
			at: 20_000,
			children: [
				{
					name: "failure",
					at: 20_001,
					attributes: { left: 1, right: 2, valid: true, 'odd."key': "value" },
					status: { status: "error" },
				},
			],
		},
		{ name: "new", at: 40_000, attributes: { valid: 1 } },
	];
	const stored = recorder("scope-10");
	const storedOutcome = await runScript(stored, storeRoots);
	result.storeScript = { roots: storeRoots, outcome: storedOutcome, spans: stored.getSpans() };
	result.queries = [];
	for (const [name, query] of [
		["all", {}],
		["name", { name: "wanted" }],
		["child-name", { name: "failure" }],
		["attributes", { attributes: { left: 1, right: 2 } }],
		["typed-attributes", { attributes: { valid: true, 'odd."key': "value" } }],
		["numeric-attribute", { attributes: { valid: 1 } }],
		["errors", { errors: true }],
		["start-min", { startMin: 20_000 }],
		["start-max", { startMax: 10_000 }],
		["limit-one", { limit: 1 }],
		["no-match", { name: "absent" }],
	]) {
		result.queries.push({ name, query, page: await at(40_001, async () => stored.findTraces(query)) });
	}
	const wide = await at(40_001, async () => stored.findTraces({ limit: 100 }));
	result.storeTrace = await at(40_001, async () => stored.getTrace(wide.traces[0].traceId));
	result.storeMissingTrace = await at(40_001, async () => stored.getTrace("missing") ?? null);
	result.storeRenders = wide.traces.map((trace) => renderTrace(trace.spans));

	// Pagination across equal trace starts: 25 roots, each one child, all starting at the same
	// millisecond, so only the trace id can break the tie.
	const paged = recorder("scope-11");
	const pagedRoots = Array.from({ length: 25 }, (_, index) => ({
		name: "root",
		at: 20_000,
		attributes: { index },
		children: [{ name: "child", at: 20_001 }],
	}));
	await runScript(paged, pagedRoots);
	const firstPage = await at(20_500, async () => paged.findTraces());
	const secondPage = await at(20_500, async () => paged.findTraces({ cursor: firstPage.cursor }));
	const widePage = await at(20_500, async () => paged.findTraces({ limit: 100 }));
	result.pagination = {
		roots: pagedRoots,
		firstCount: firstPage.traces.length,
		firstCursor: firstPage.cursor,
		firstIds: firstPage.traces.map((trace) => trace.traceId),
		secondCount: secondPage.traces.length,
		secondCursor: secondPage.cursor ?? null,
		secondIds: secondPage.traces.map((trace) => trace.traceId),
		wideIds: widePage.traces.map((trace) => trace.traceId),
		wideSpanCounts: widePage.traces.map((trace) => trace.spans.length),
	};

	// --- Propagation ----------------------------------------------------------------------------
	const sender = recorder("scope-12");
	const receiver = recorder("scope-13");
	await at(50_000, async () => {
		await sender.startSpan({ name: "sender" }, (span) => {
			result.senderCarrier = sender.propagation.inject(span);
		});
	});
	await at(50_100, async () => {
		const parent = receiver.propagation.extract(overTheWire(result.senderCarrier));
		await parent.startSpan({ name: "receiver" }, (span) => {
			result.receiverCarrier = receiver.propagation.inject(span);
		});
	});
	const worker = recorder("scope-14");
	await at(50_200, async () => {
		await worker
			.propagation.extract(overTheWire(result.receiverCarrier))
			.startSpan({ name: "worker" }, () => {});
	});
	// An unrecognized, absent or partially non-string carrier falls back to the receiver's root.
	result.fallbacks = [];
	for (const carrier of [
		null,
		{},
		{ unknown: "format" },
		{ "pi-memory-scope": "x", "pi-memory-span": 42, "pi-memory-trace": "t" },
	]) {
		await at(50_300, async () => {
			await receiver.propagation.extract(carrier ?? undefined).startSpan({ name: "fallback" }, () => {});
		});
		result.fallbacks.push({ carrier, injected: receiver.propagation.inject(receiver.propagation.extract(carrier ?? undefined)) ?? null });
	}
	// External identities are opaque: a receiver continues a trace it never recorded.
	await at(50_400, async () => {
		const external = {
			"pi-memory-scope": "external-recorder",
			"pi-memory-span": "external-span",
			"pi-memory-trace": "external-trace",
		};
		const parent = receiver.propagation.extract(external);
		result.externalCarrier = { source: external, injected: receiver.propagation.inject(parent) };
		await parent.startSpan({ name: "continued" }, () => {});
	});
	// Injection detaches: mutating a carrier does not change what the span injects.
	const detach = recorder("scope-15");
	await at(60_000, async () => {
		await detach.startSpan({ name: "target" }, (span) => {
			result.detachedOriginal = detach.propagation.inject(span);
			const mutated = detach.propagation.inject(span);
			mutated["pi-memory-span"] = "999";
			result.detachedMutated = mutated;
			result.detachedAfterMutation = detach.propagation.inject(span);
		});
	});
	result.propagation = {
		sender: sender.getSpans(),
		receiver: receiver.getSpans(),
		worker: worker.getSpans(),
		detach: detach.getSpans(),
		receiverTraces: await at(60_000, async () => receiver.findTraces({ limit: 100 })),
	};

	// --- A trace continued across recorders ----------------------------------------------------
	const remoteSender = recorder("scope-16");
	const remoteReceiver = recorder("scope-17");
	await at(70_000, async () => {
		await remoteSender.startSpan({ name: "sender" }, (span) => {
			result.remoteCarrier = remoteSender.propagation.inject(span);
		});
	});
	const remoteParent = remoteReceiver.propagation.extract(overTheWire(result.remoteCarrier));
	await at(70_100, async () => {
		await remoteParent.startSpan({ name: "receiver" }, () => {});
		await remoteReceiver.startSpan(
			{ name: "linked", links: [{ context: remoteParent, attributes: { reason: "background" } }] },
			(span) => {
				span.addLink({ context: remoteParent });
			},
		);
	});
	const remotePage = await at(70_200, async () => remoteReceiver.findTraces({ limit: 100 }));
	result.remote = {
		sender: await at(70_200, async () => remoteSender.findTraces({ limit: 100 })),
		receiver: remotePage,
		receiverSpans: remoteReceiver.getSpans(),
		renders: remotePage.traces.map((trace) => renderTrace(trace.spans)),
	};

	// --- renderTrace over hand-built spans -----------------------------------------------------
	const renderCases = [];
	const handRoot = handBuiltSpan("root", {
		startedMs: 1000,
		endedMs: 1020,
		attributes: {
			request: "a b",
			attempt: 2,
			cached: false,
			tags: ["a", "b"],
			sizes: [1, 2],
			flags: [true, false],
		},
		events: [
			{ name: "checkpoint", timeMs: 2, attributes: { phase: "tools" } },
			{ name: "tick", timeMs: 3.5, attributes: {} },
		],
		links: [
			{ traceId: "remote-trace", spanId: "remote", attributes: { reason: "steer" } },
			{ traceId: "other-trace", spanId: "other" },
		],
	});
	const handFirst = handBuiltSpan("first", {
		parentId: "root",
		startedMs: 1005,
		endedMs: 1009.5,
		status: { status: "error", error: { name: "Error", message: "failed call" } },
	});
	const handNested = handBuiltSpan("nested", { parentId: "first", startedMs: 1006, endedMs: 1007 });
	const handSecond = handBuiltSpan("second", {
		parentId: "root",
		startedMs: 1010,
		endedMs: 1012,
		status: { status: "error" },
	});
	renderCases.push({
		name: "full-tree",
		spans: [handSecond, handNested, handFirst, handRoot],
		expected: renderTrace([handSecond, handNested, handFirst, handRoot]),
	});

	const orphanLater = handBuiltSpan("later", { parentId: "external", startedMs: 20, endedMs: 30 });
	const orphanChild = handBuiltSpan("child", { parentId: "later", startedMs: 25, endedMs: 30 });
	const orphanEarlier = handBuiltSpan("earlier", {
		startedMs: 10,
		endedMs: 15,
		links: [{ traceId: "trace", spanId: "later" }],
	});
	renderCases.push({
		name: "missing-parent-is-root",
		spans: [orphanLater, orphanChild, orphanEarlier],
		expected: renderTrace([orphanLater, orphanChild, orphanEarlier]),
	});

	const cyclicServer = handBuiltSpan("server:1", {
		name: "server",
		traceId: "server-trace",
		links: [{ traceId: "worker-trace", spanId: "worker:1" }],
	});
	const cyclicWorker = handBuiltSpan("worker:1", {
		name: "worker",
		traceId: "worker-trace",
		links: [{ traceId: "server-trace", spanId: "server:1" }],
	});
	renderCases.push({
		name: "cross-trace-cycles",
		spans: [cyclicServer, cyclicWorker],
		expected: renderTrace([cyclicServer, cyclicWorker]),
	});

	const dedupRoot = handBuiltSpan("server:1", { name: "root" });
	const dedupChild = handBuiltSpan("worker:1", {
		name: "child",
		parentId: "server:1",
		events: [{ name: "done", timeMs: 3, attributes: {} }],
	});
	const dedupGrandchild = handBuiltSpan("worker:2", { name: "grandchild", parentId: "worker:1" });
	const dedupInput = [dedupChild, dedupRoot, dedupGrandchild, structuredClone(dedupRoot), structuredClone(dedupChild)];
	renderCases.push({ name: "deduplicates-by-id", spans: dedupInput, expected: renderTrace(dedupInput) });

	const equalSpans = [
		handBuiltSpan("root"),
		handBuiltSpan("z", { parentId: "root" }),
		handBuiltSpan("a", { parentId: "root" }),
		handBuiltSpan("other"),
	];
	renderCases.push({ name: "equal-start-times", spans: equalSpans, expected: renderTrace(equalSpans) });

	const escapedAttribute = [handBuiltSpan("root", { attributes: { text: 'line one\n"line two"' } })];
	renderCases.push({
		name: "escapes-attribute-strings",
		spans: escapedAttribute,
		expected: renderTrace(escapedAttribute),
	});

	const microseconds = [
		handBuiltSpan("root", {
			startedMs: 1_793_789_452_816.123,
			endedMs: 1_793_789_452_816.431,
			events: [{ name: "half", timeMs: 0.15400000002, attributes: {} }],
		}),
	];
	renderCases.push({ name: "microsecond-durations", spans: microseconds, expected: renderTrace(microseconds) });

	renderCases.push({ name: "empty", spans: [], expected: renderTrace([]) });

	const hostile = "\u001b]0;PWNED\u0007\u001b[2J";
	const hostileSpan = handBuiltSpan("root", {
		name: `name${hostile}`,
		attributes: { [`key${hostile}`]: hostile },
		events: [{ name: `event${hostile}`, timeMs: 1, attributes: {} }],
		links: [{ traceId: hostile, spanId: `span\u009b${hostile}` }],
		status: { status: "error", error: { name: `error${hostile}`, message: `message\u007f${hostile}` } },
	});
	renderCases.push({
		name: "escapes-control-characters",
		spans: [hostileSpan],
		expected: renderTrace([hostileSpan]),
	});

	const deep = Array.from({ length: 400 }, (_, index) =>
		handBuiltSpan(String(index), index === 0 ? {} : { parentId: String(index - 1) }),
	);
	renderCases.push({ name: "deep-chain", spans: deep, expected: renderTrace(deep) });

	const numericKeys = [handBuiltSpan("root", { attributes: { b: 1, 10: 2, 2: 3, a: 4 } })];
	renderCases.push({ name: "numeric-attribute-keys", spans: numericKeys, expected: renderTrace(numericKeys) });

	// Identical start times in a *tree*, where a child precedes a later root in the input.
	const ordered = [
		handBuiltSpan("root", { startedMs: 5 }),
		handBuiltSpan("b", { parentId: "root", startedMs: 5 }),
		handBuiltSpan("a", { parentId: "root", startedMs: 5 }),
		handBuiltSpan("sibling", { startedMs: 5 }),
	];
	renderCases.push({ name: "tree-tie-order", spans: ordered, expected: renderTrace(ordered) });

	result.render = renderCases;

	// --- telemetryNow ---------------------------------------------------------------------------
	const readings = [20_000, 20_000.2504, 20_000.7512, 3_650_004, 3_650_004.125, 3_650_000.0004];
	result.clock = { origin: ORIGIN, readings, values: readings.map((reading) => atSync(reading, () => telemetryNow())) };

	// --- Typed span starter ---------------------------------------------------------------------
	const starterSchema = {
		version: 1,
		spans: {
			operation: {
				description: "Operation",
				parents: { kind: "root_or_external" },
				startAttributes: {
					kind: { type: "string", required: true, values: ["read", "write"], description: "Kind" },
				},
				endAttributes: {},
				status: { default: "ok", errorWhen: "The operation fails" },
			},
			request: {
				description: "Request",
				parents: { kind: "spans", spans: ["operation"] },
				startAttributes: {
					provider: { type: "string", required: true, description: "Provider" },
				},
				endAttributes: { response: { type: "string", description: "Response kind" } },
				status: { default: "ok", errorWhen: "The request fails" },
			},
		},
	};
	const starterRecorder = recorder("scope-18");
	const startSpan = createTypedSpanStarter(starterRecorder, [defineTelemetrySchema(starterSchema)]);
	const startedValue = await at(80_000, async () =>
		startSpan("operation", { kind: "read" }, (_operationSpan, startChildSpan) =>
			startChildSpan("request", { provider: "example" }, (requestSpan) => {
				requestSpan.setAttributes({ response: "cached" });
				return 42;
			}),
		),
	);
	// A thrown `Error` is what a Rust `SpanFailure` can reproduce: the status carries its name and
	// message. A throw of a plain value records a bare `error` status and is covered by the crate's
	// own tests, because a Rust callback cannot throw a non-error.
	const syncError = Object.assign(new Error("sync"), { name: "SyncError" });
	let syncRejected;
	try {
		await startSpan("operation", { kind: "write" }, () => {
			throw syncError;
		});
		syncRejected = null;
	} catch (error) {
		syncRejected = { sameValue: Object.is(error, syncError), name: error.name, message: error.message };
	}
	result.typedStarter = {
		value: startedValue,
		spans: starterRecorder.getSpans(),
		syncRejected,
	};

	// Attribute bags become arrays of `[name, value]` pairs, recursively.
	//
	// Attribute order is part of the contract: two names in JavaScript property order print in that
	// order, and numeric keys come first. A JSON object would not preserve the order through a
	// `serde_json` read (its map sorts keys unless `preserve_order` is on, which would change the
	// feature set of every crate in the workspace), so the fixture spells the pairs out.
	return orderAttributes(result);
}

// `query` objects keep the object form: their `attributes` are filter equalities, where order is
// irrelevant, and keeping them as objects makes the Rust side's query builder read them the way a
// caller would write them.
const ORDERED_KEYS = new Set(["attributes", "endAttributes"]);

function orderAttributes(value) {
	if (Array.isArray(value)) return value.map(orderAttributes);
	if (value === null || typeof value !== "object") return value;
	const out = {};
	for (const [key, entry] of Object.entries(value)) {
		if (key === "query") {
			out[key] = entry;
		} else if (ORDERED_KEYS.has(key) && entry !== null && typeof entry === "object" && !Array.isArray(entry)) {
			out[key] = Object.entries(entry).map(([name, item]) => [name, item]);
		} else {
			out[key] = orderAttributes(entry);
		}
	}
	return out;
}

function atSync(value, body) {
	const previous = wall;
	wall = value;
	try {
		return body();
	} finally {
		wall = previous;
	}
}

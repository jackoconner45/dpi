// `@earendil-works/pi-ai` as an extension sees it: Pi serves its own `compat` entry point plus
// TypeBox's `Type`, so an extension written against either the old global API or the compat one links.
//
// The surface an extension actually calls is small and local: it declares a tool's parameters
// (`Type`, `StringEnum`), builds and consumes an assistant-message event stream
// (`createAssistantMessageEventStream`), prices usage (`calculateCost`), and - for a provider
// extension - registers its own api implementation (`registerApiProvider`) and asks which api a model
// uses (`hasApi`). Everything else on the module is a type, which does not exist at run time, or a
// model-catalog helper the host answers.
//
// ## The stream
//
// `createAssistantMessageEventStream()` is the original's push stream: the provider pushes
// `{type, ...}` events and the consumer awaits them. Its implementation is here rather than in Rust
// because the provider that pushes into it is JavaScript, and the events only cross the boundary
// once, at the end, when the host drains them.
"use strict";

(function () {
	const R = globalThis.__piRuntime;
	if (!R) throw new Error("virtual/pi_ai.js requires modules.js");
	const typebox = globalThis.__piTypebox || { Type: R.Type, Compile: undefined, Value: undefined };
	const { Type } = typebox;

	/** `StringEnum`, which pi-ai's extension view builds with TypeBox's `Unsafe`. */
	function StringEnum(values, options) {
		const options2 = options || {};
		return Object.assign(
			{
				type: "string",
				enum: Array.from(values),
			},
			options2.description ? { description: options2.description } : {},
			options2.default !== undefined ? { default: options2.default } : {},
			options2,
		);
	}

	/** One assistant-message event stream: a queue with a waiter, which is what the original is. */
	class AssistantMessageEventStream {
		constructor() {
			this._queue = [];
			this._waiters = [];
			this._ended = false;
			// Set only for a stream fed by `__host.aiStreamStart`: the adapter runs on the host's
			// own thread and this stream pulls what it has produced, so the events are delivered as
			// they arrive instead of after the request finishes.
			this._hostId = undefined;
			this._hostEnded = false;
			this._hostModel = undefined;
		}

		push(event) {
			if (this._ended) return;
			const waiter = this._waiters.shift();
			if (waiter) waiter({ value: event, done: false });
			else this._queue.push(event);
			if (event && (event.type === "done" || event.type === "error")) this._ended = true;
		}

		end() {
			if (this._hostId !== undefined && !this._hostEnded) {
				// The consumer is done with this stream; release the adapter's queue. A stream the
				// host already reported finished has removed it, which `_hostEnded` records.
				this._hostEnded = true;
				hostStreamWaiters.delete(this);
				try {
					if (typeof R.host.aiStreamEnd === "function") R.host.aiStreamEnd(this._hostId);
				} catch {
					// The host is gone (a stop raced the end); there is nothing left to release.
				}
			}
			this._ended = true;
			for (const waiter of this._waiters.splice(0)) waiter({ value: undefined, done: true });
		}

		[Symbol.asyncIterator]() {
			return this;
		}

		next() {
			if (this._queue.length > 0) return Promise.resolve({ value: this._queue.shift(), done: false });
			if (this._ended) return Promise.resolve({ value: undefined, done: true });
			if (this._hostId !== undefined && !this._hostEnded) {
				// Poll before parking: when the adapter has already produced something, the caller
				// gets it without a pump round-trip.
				pollHostStream(this);
				if (this._queue.length > 0) return Promise.resolve({ value: this._queue.shift(), done: false });
				if (this._ended) return Promise.resolve({ value: undefined, done: true });
			}
			return new Promise((resolve) => {
				this._waiters.push(resolve);
				// The pump (`__pumpOnce`) polls this set between QuickJS jobs, which is what resolves
				// this waiter when the adapter produces its next event.
				if (this._hostId !== undefined && !this._hostEnded) hostStreamWaiters.add(this);
			});
		}
	}

	/** Streams whose consumer is parked on a host event, polled by the engine's pump. */
	const hostStreamWaiters = new Set();

	/**
	 * Takes what the adapter has produced for `stream` and delivers it.
	 *
	 * A poll is a snapshot: the adapter's thread pushes events into a queue and this drains it, so a
	 * poll never blocks the extension's thread. When the adapter reports the stream finished, its
	 * queue is released and the consumer's waiter is resolved with the terminal event (or `done`).
	 */
	function pollHostStream(stream) {
		if (stream._hostId === undefined || stream._hostEnded) return;
		let answer;
		try {
			answer = JSON.parse(R.host.aiStreamPoll(stream._hostId));
		} catch (error) {
			answer = { ok: false, message: error && error.message ? error.message : String(error) };
		}
		if (!answer || answer.ok !== true) {
			stream._hostEnded = true;
			hostStreamWaiters.delete(stream);
			stream.push(hostStreamError(stream._hostModel, (answer && answer.message) || "the host refused the stream"));
			stream.end();
			return;
		}
		const value = answer.value || {};
		for (const event of value.events || []) stream.push(event);
		if (value.done) {
			stream._hostEnded = true;
			hostStreamWaiters.delete(stream);
			// A request the host refused before the adapter produced anything has no terminal event
			// of its own; it becomes one, in the original's shape, so the extension's error handling
			// runs rather than seeing a stream that just stopped.
			if (value.error) stream.push(hostStreamError(stream._hostModel, value.error));
			stream.end();
		} else if (stream._queue.length > 0 || stream._ended) {
			hostStreamWaiters.delete(stream);
		}
	}

	/** The terminal error event a host refusal becomes, in the original's `AssistantMessage` shape. */
	function hostStreamError(model, message) {
		const api = model && model.api ? model.api : "";
		const provider = model && model.provider ? model.provider : "";
		const id = model && model.id ? model.id : "";
		return {
			type: "error",
			reason: "error",
			error: {
				role: "assistant",
				content: [],
				api,
				provider,
				model: id,
				timestamp: Date.now(),
				stopReason: "error",
				errorMessage: message,
				usage: emptyUsage(),
			},
		};
	}

	/**
	 * The engine's pump hook: polls every parked host-fed stream.
	 *
	 * Answers `true` while one is still waiting, which is what keeps `settle_promise` looping - the
	 * same contract a queued child process and the next due timer have. The short sleep keeps the
	 * poll from spinning the CPU while the adapter waits on the network.
	 */
	R.pumpHostStreams = function (wait) {
		if (hostStreamWaiters.size === 0) return false;
		for (const stream of Array.from(hostStreamWaiters)) pollHostStream(stream);
		if (wait !== false && hostStreamWaiters.size > 0) R.host.sleep(2);
		return true;
	};

	function createAssistantMessageEventStream() {
		const stream = new AssistantMessageEventStream();
		// The original's factory answers a stream that is also a promise for the final message, so a
		// consumer that only awaits the stream still gets one.
		stream.result = () =>
			new Promise((resolve) => {
				let last = null;
				const drain = () => {
					stream.next().then((next) => {
						if (next.done) return resolve(last);
						last = next.value;
						drain();
					});
				};
				drain();
			});
		return stream;
	}

	/** The api ids pi-ai ships, which is what `hasApi` answers against. */
	const API_IDS = [
		"anthropic-messages",
		"openai-completions",
		"openai-responses",
		"openai-codex-responses",
		"azure-openai-responses",
		"google-generative-ai",
		"google-vertex",
		"mistral-conversations",
		"bedrock-converse-stream",
		"pi-messages",
	];

	/** `hasApi`, over the ids this build dispatches. */
	function hasApi(api) {
		return API_IDS.includes(String(api));
	}

	/** A registered JavaScript api implementation, kept so `getApiProvider` can answer it back. */
	const apiProviders = new Map();
	let fauxProviders = [];

	function registerApiProvider(provider, sourceId) {
		const id = provider && (provider.api || provider.id);
		if (!id) throw new TypeError("registerApiProvider: the provider must name its api");
		apiProviders.set(String(id), { provider, sourceId });
	}

	function getApiProvider(api) {
		const entry = apiProviders.get(String(api));
		return entry ? entry.provider : undefined;
	}

	function getApiProviders() {
		return Array.from(apiProviders.values(), (entry) => entry.provider);
	}

	function unregisterApiProviders(sourceId) {
		for (const [key, entry] of apiProviders) {
			if (entry.sourceId === sourceId) apiProviders.delete(key);
		}
	}

	/** `calculateCost`: the model's per-million prices, which is the arithmetic the original does. */
	function calculateCost(model, usage) {
		const cost = { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, reasoning: 0, total: 0, totalFromProvider: false };
		if (!model || !model.cost || !usage) return cost;
		const perMillion = (tokens, price) => ((Number(tokens) || 0) * (Number(price) || 0)) / 1_000_000;
		cost.input = perMillion(usage.input, model.cost.input);
		cost.output = perMillion(usage.output, model.cost.output);
		cost.cacheRead = perMillion(usage.cacheRead, model.cost.cacheRead);
		cost.cacheWrite = perMillion(usage.cacheWrite, model.cost.cacheWrite);
		cost.reasoning = perMillion(usage.reasoning, model.cost.output);
		cost.total = cost.input + cost.output + cost.cacheRead + cost.cacheWrite;
		return cost;
	}

	/** The thinking levels, in the order pi-ai ranks them. */
	const EXTENDED_THINKING_LEVELS = ["off", "minimal", "low", "medium", "high", "xhigh", "max"];

	/** `getSupportedThinkingLevels`: `off` for a model that does not reason, else what it maps. */
	function getSupportedThinkingLevels(model) {
		if (!model || !model.reasoning) return ["off"];
		return EXTENDED_THINKING_LEVELS.filter((level) => {
			const mapped = model.thinkingLevelMap ? model.thinkingLevelMap[level] : undefined;
			if (mapped === null) return false;
			if (level === "xhigh" || level === "max") return mapped !== undefined;
			return true;
		});
	}

	/** `clampThinkingLevel`: the nearest supported level, preferring a higher one. */
	function clampThinkingLevel(model, level) {
		const available = getSupportedThinkingLevels(model);
		if (available.includes(level)) return level;
		const requested = EXTENDED_THINKING_LEVELS.indexOf(level);
		if (requested === -1) return available[0] || "off";
		for (let index = requested; index < EXTENDED_THINKING_LEVELS.length; index += 1) {
			if (available.includes(EXTENDED_THINKING_LEVELS[index])) return EXTENDED_THINKING_LEVELS[index];
		}
		for (let index = requested - 1; index >= 0; index -= 1) {
			if (available.includes(EXTENDED_THINKING_LEVELS[index])) return EXTENDED_THINKING_LEVELS[index];
		}
		return available[0] || "off";
	}

	/** The empty usage record, which a stream starts from. */
	function emptyUsage() {
		return {
			input: 0,
			output: 0,
			cacheRead: 0,
			cacheWrite: 0,
			reasoning: 0,
			cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, reasoning: 0, total: 0, totalFromProvider: false },
		};
	}

	/** The catalog helpers: the host owns the catalog, so these ask it rather than inventing one. */
	function catalogModels(provider) {
		try {
			return JSON.parse(R.host.modelCatalog ? R.host.modelCatalog(String(provider || "")) : "[]");
		} catch {
			return [];
		}
	}

	function getModel(provider, id) {
		return catalogModels(provider).find((model) => model && model.id === id) || undefined;
	}

	function getModels(provider) {
		return catalogModels(provider);
	}

	function getProviders() {
		try {
			return JSON.parse(R.host.providerCatalog ? R.host.providerCatalog() : "[]");
		} catch {
			return [];
		}
	}

	function unavailable(member, reason) {
		return R.unavailable(member, reason);
	}

	// --- the transports, answered by the host's own adapters ---------------------------------
	//
	// `stream`/`streamSimple` dispatch on `model.api` to an api implementation, exactly as the
	// original does (`compat.ts`: `resolveApiProvider(model.api)`). Two implementations can answer:
	//
	//   * one the extension registered with `registerApiProvider` - which is how a provider
	//     extension overrides the wire its models answer on, and is why that registry is consulted
	//     first;
	//   * a built-in api id, served by the host. Those are Rust adapters in this build
	//     (`pi_ai::provider_bridges` and friends), reached through `__host.aiStream`.
	//
	// The host call blocks this thread and answers with every event the adapter produced; they are
	// replayed into a real `AssistantMessageEventStream` here. That buffering is the one cost of the
	// seam, and it is deliberate: writing a second SSE implementation in JavaScript is what this
	// port exists to avoid. The event sequence and payloads are the adapter's own, because a
	// consumer (such as `pi-commandcode-provider`) parses them.

	/** A host answer's value, or a thrown error naming the refusal. */
	function hostAnswer(text) {
		const answer = JSON.parse(text);
		if (answer && answer.ok === true) return answer.value;
		throw new Error((answer && answer.message) || "the host refused the request");
	}

	/**
	 * A value as JSON, with the members JSON cannot carry dropped rather than fatal.
	 *
	 * A caller's options may hold a `fetch` or an `AbortSignal`: `JSON.stringify` already drops
	 * functions, and the replacer stops a cycle (an abort signal pointing at itself) from throwing.
	 * The host uses its own client for the request, which is the documented cost of this seam.
	 */
	function toJson(value) {
		const seen = new WeakSet();
		return JSON.stringify(value, (_key, item) => {
			if (typeof item === "function") return undefined;
			if (item && typeof item === "object") {
				if (seen.has(item)) return undefined;
				seen.add(item);
			}
			return item;
		});
	}

	/** The api implementation an extension registered for `api`, when it registered one. */
	function registeredStream(api, kind) {
		const entry = apiProviders.get(String(api || ""));
		if (!entry) return undefined;
		const provider = entry.provider;
		const member = kind === "full" ? provider.stream : provider.streamSimple;
		return typeof member === "function" ? member : undefined;
	}

	/**
	 * One request, as the stream and the terminal message.
	 *
	 * `kind` is `"full"` for `stream` and `"simple"` for `streamSimple`. `result` is the terminal
	 * message the host answered with, when it answered with one; a stream an extension served has
	 * none, and its own terminal event is the answer.
	 */
	function request(kind, model, context, options) {
		if (!model || typeof model !== "object") {
			throw new TypeError("pi-ai.stream(model, context, options): model must be an object");
		}
		const member = registeredStream(model.api, kind);
		if (member) {
			return { stream: member(model, context, options), result: null };
		}
		const payload = toJson({ kind, model, context, options: options === undefined ? null : options });
		if (typeof R.host.aiStreamStart === "function") {
			const answer = hostAnswer(R.host.aiStreamStart(payload));
			const id = Number(answer);
			if (!Number.isFinite(id)) {
				throw new Error("pi-ai.stream: the host did not answer a stream id");
			}
			const stream = createAssistantMessageEventStream();
			stream._hostId = id;
			stream._hostModel = model;
			return { stream, result: null };
		}
		if (typeof R.host.aiStream !== "function") {
			throw new Error(
				"pi-ai.stream is not available in this build: the host has no model transport bound",
			);
		}
		const answer =
			hostAnswer(R.host.aiStream(payload)) || {};
		const stream = createAssistantMessageEventStream();
		for (const event of answer.events || []) stream.push(event);
		stream.end();
		return { stream, result: answer.result === undefined ? null : answer.result };
	}

	/** `stream`/`streamSimple`: the stream, which pulls from the adapter as it produces events. */
	function streamRequest(kind, model, context, options) {
		return request(kind, model, context, options).stream;
	}

	/**
	 * `complete`/`completeSimple`: the final assistant message.
	 *
	 * The host's terminal message when it answered with one; otherwise the stream's own terminal
	 * event, which is what `await stream.result()` resolves to in the original.
	 */
	async function completeRequest(kind, model, context, options) {
		const answer = request(kind, model, context, options);
		if (answer.result) return answer.result;
		return new Promise((resolve) => {
			let message = null;
			const drain = () => {
				answer.stream.next().then((next) => {
					if (next.done) return resolve(message);
					const event = next.value;
					if (event && event.type === "done" && event.message) message = event.message;
					else if (event && event.type === "error" && event.error) message = event.error;
					else if (event && event.partial) message = event.partial;
					drain();
				});
			};
			drain();
		});
	}

	const piAiModule = {
		// TypeBox, which Pi's extension view re-exports
		Type,
		StringEnum,
		// streams
		AssistantMessageEventStream,
		createAssistantMessageEventStream,
		emptyUsage,
		calculateCost,
		hasApi,
		// api registry
		registerApiProvider,
		getApiProvider,
		getApiProviders,
		unregisterApiProviders,
		registerBuiltInApiProviders: () => {},
		resetApiProviders: () => {
			apiProviders.clear();
			fauxProviders = [];
		},
		// thinking levels
		EXTENDED_THINKING_LEVELS,
		getSupportedThinkingLevels,
		clampThinkingLevel,
		// catalog
		getModel,
		getModels,
		getProviders,
		getModelCost: (model) => (model && model.cost) || undefined,
		// transports: api dispatch onto the host's own adapters (see `request` above)
		stream: (model, context, options) => streamRequest("full", model, context, options),
		streamSimple: (model, context, options) => streamRequest("simple", model, context, options),
		complete: (model, context, options) => completeRequest("full", model, context, options),
		completeSimple: (model, context, options) => completeRequest("simple", model, context, options),
		registerFauxProvider: () => {
			const registration = { api: "faux", unregister: () => {} };
			fauxProviders.push(registration);
			return registration;
		},
		// The image surface, as an extension reads it
		generateImages: unavailable("pi-ai.generateImages", "image generation belongs to the host's model runtime"),
	};

	piAiModule.default = piAiModule;
	R.install("pi-ai", piAiModule);
	globalThis.__piAi = piAiModule;
})();

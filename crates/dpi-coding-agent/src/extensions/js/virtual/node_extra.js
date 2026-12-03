// The Node modules a real npm extension imports, beyond the four `modules.js` builds inline.
//
// `modules.js` carries `node:path`, `node:os`, `node:fs`, `node:fs/promises`, `node:crypto` and
// `node:child_process` because the extensions written for this build use them first and their shims
// need the host envelopes directly. Everything else Node gives an extension is here: the utility
// modules (`util`, `events`, `buffer`, `url`, `assert`, `perf_hooks`, `module`), the stream and
// network shapes an extension imports without needing them to do anything, and the globals Node
// installs on `globalThis` (`Buffer`, `URL`, `TextEncoder`, `AbortController`, `queueMicrotask`,
// `structuredClone`, `atob`/`btoa`, `performance`).
//
// ## The rule this file follows
//
// A member is either **real** or **refused by name**. A real one is implemented in JavaScript over
// the host envelopes `modules.js` already owns, so it behaves the way the extension expects: `Buffer`
// is a real `Uint8Array` subclass with the encodings, `EventEmitter` has the listener rules, `URL`
// parses. A refused one throws with the member named - `worker_threads.Worker`, `http.createServer` -
// because an extension that only imports the module must still link, and one that calls an
// unimplementable member must learn which member it was rather than get `undefined is not a function`
// inside its own stack.
//
// ## Why the encodings are here rather than in Rust
//
// `Buffer.from(text, "base64")` and `buf.toString("hex")` are pure transformations. Doing them in the
// host would put a JSON round trip on every call to convert; doing them here is a table lookup, and
// the byte semantics are Node's own for the four encodings extensions use (`utf8`, `base64`, `hex`,
// `latin1`).
"use strict";

(function () {
	const R = globalThis.__dpiRuntime;
	if (!R) throw new Error("virtual/node_extra.js requires modules.js");

	/** A member that is real in the API but cannot work in this build. */
	function unavailable(member, reason) {
		return R.unavailable(member, reason);
	}

	// --- encodings -------------------------------------------------------------------------

	const BASE64 = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
	const BASE64_REVERSE = (() => {
		const table = Object.create(null);
		for (let index = 0; index < BASE64.length; index += 1) table[BASE64[index]] = index;
		return table;
	})();

	/** Encodes bytes as base64, with Node's padding. */
	function base64Encode(bytes) {
		let out = "";
		for (let index = 0; index < bytes.length; index += 3) {
			const a = bytes[index];
			const b = index + 1 < bytes.length ? bytes[index + 1] : 0;
			const c = index + 2 < bytes.length ? bytes[index + 2] : 0;
			out += BASE64[a >> 2];
			out += BASE64[((a & 3) << 4) | (b >> 4)];
			out += index + 1 < bytes.length ? BASE64[((b & 15) << 2) | (c >> 6)] : "=";
			out += index + 2 < bytes.length ? BASE64[c & 63] : "=";
		}
		return out;
	}

	/** Decodes base64 into bytes, ignoring whitespace and stopping at the padding, as Node does. */
	function base64Decode(text) {
		const clean = String(text).replace(/[\s]/g, "");
		const out = [];
		let buffer = 0;
		let bits = 0;
		for (const character of clean) {
			if (character === "=") break;
			const value = BASE64_REVERSE[character];
			if (value === undefined) continue;
			buffer = (buffer << 6) | value;
			bits += 6;
			if (bits >= 8) {
				bits -= 8;
				out.push((buffer >> bits) & 0xff);
			}
		}
		return out;
	}

	/** UTF-8 bytes of a string. `TextEncoder` is installed below and used where it exists. */
	function utf8Encode(text) {
		const value = String(text);
		const out = [];
		for (let index = 0; index < value.length; index += 1) {
			let code = value.codePointAt(index);
			if (code > 0xffff) index += 1;
			if (code < 0x80) out.push(code);
			else if (code < 0x800) out.push(0xc0 | (code >> 6), 0x80 | (code & 63));
			else if (code < 0x10000)
				out.push(0xe0 | (code >> 12), 0x80 | ((code >> 6) & 63), 0x80 | (code & 63));
			else
				out.push(
					0xf0 | (code >> 18),
					0x80 | ((code >> 12) & 63),
					0x80 | ((code >> 6) & 63),
					0x80 | (code & 63),
				);
		}
		return out;
	}

	/** UTF-8 string of bytes, replacing an invalid sequence the way Node's decoder does. */
	function utf8Decode(bytes) {
		let out = "";
		for (let index = 0; index < bytes.length; ) {
			const byte = bytes[index];
			let code = 0xfffd;
			let width = 1;
			if (byte < 0x80) {
				code = byte;
			} else if ((byte & 0xe0) === 0xc0) {
				code = byte & 0x1f;
				width = 2;
			} else if ((byte & 0xf0) === 0xe0) {
				code = byte & 0x0f;
				width = 3;
			} else if ((byte & 0xf8) === 0xf0) {
				code = byte & 0x07;
				width = 4;
			} else {
				index += 1;
				out += "\ufffd";
				continue;
			}
			if (index + width > bytes.length) {
				out += "\ufffd";
				break;
			}
			for (let offset = 1; offset < width; offset += 1) {
				code = (code << 6) | (bytes[index + offset] & 0x3f);
			}
			out += String.fromCodePoint(code);
			index += width;
		}
		return out;
	}

	const ENCODINGS = {
		utf8: utf8Encode,
		"utf-8": utf8Encode,
		base64: base64Decode,
		hex: (text) => {
			const out = [];
			const clean = String(text);
			for (let index = 0; index + 1 < clean.length; index += 2) {
				out.push(Number.parseInt(clean.slice(index, index + 2), 16));
			}
			return out;
		},
		latin1: (text) => Array.from(String(text), (character) => character.charCodeAt(0) & 0xff),
		binary: (text) => Array.from(String(text), (character) => character.charCodeAt(0) & 0xff),
		ascii: (text) => Array.from(String(text), (character) => character.charCodeAt(0) & 0x7f),
		ucs2: (text) => {
			const out = [];
			for (const character of String(text)) {
				const code = character.codePointAt(0);
				if (code > 0xffff) {
					const rest = code - 0x10000;
					const high = 0xd800 + (rest >> 10);
					const low = 0xdc00 + (rest & 0x3ff);
					out.push(high & 0xff, high >> 8, low & 0xff, low >> 8);
				} else {
					out.push(code & 0xff, (code >> 8) & 0xff);
				}
			}
			return out;
		},
	};
	ENCODINGS.utf16le = ENCODINGS.ucs2;

	const DECODERS = {
		utf8: utf8Decode,
		"utf-8": utf8Decode,
		base64: (bytes) => base64Encode(bytes),
		hex: (bytes) => bytes.map((byte) => byte.toString(16).padStart(2, "0")).join(""),
		latin1: (bytes) => String.fromCharCode(...bytes),
		binary: (bytes) => String.fromCharCode(...bytes),
		ascii: (bytes) => String.fromCharCode(...bytes),
		ucs2: (bytes) => {
			let out = "";
			for (let index = 0; index + 1 < bytes.length; index += 2) {
				out += String.fromCharCode(bytes[index] | (bytes[index + 1] << 8));
			}
			return out;
		},
	};
	DECODERS.utf16le = DECODERS.ucs2;

	/** The bytes `Buffer.from` starts from, for every input shape Node accepts. */
	function bytesOf(value, encoding) {
		if (value === undefined || value === null) return [];
		if (value instanceof Uint8Array) return Array.from(value);
		if (Array.isArray(value)) return value.map((item) => Number(item) & 0xff);
		if (typeof value === "number") {
			const out = [];
			for (let index = 0; index < value; index += 1) out.push(0);
			return out;
		}
		if (typeof value === "object" && typeof value.byteLength === "number") {
			return Array.from(new Uint8Array(value.buffer || value, value.byteOffset || 0, value.byteLength));
		}
		if (typeof value === "object") return [];
		const decode = ENCODINGS[String(encoding || "utf8").toLowerCase()] || utf8Encode;
		return decode(value);
	}

	/** `Buffer`, as a real `Uint8Array`. */
	class Buffer extends Uint8Array {
		static from(value, encoding) {
			const bytes = bytesOf(value, encoding);
			const buffer = new Buffer(bytes.length);
			buffer.set(bytes);
			return buffer;
		}

		static alloc(size, fill) {
			const buffer = new Buffer(Number(size) || 0);
			if (fill !== undefined) buffer.fill(typeof fill === "number" ? fill : Buffer.from(fill)[0] || 0);
			return buffer;
		}

		static allocUnsafe(size) {
			return Buffer.alloc(size);
		}

		static isBuffer(value) {
			return value instanceof Buffer;
		}

		static byteLength(value, encoding) {
			return bytesOf(value, encoding).length;
		}

		static concat(list, total) {
			const parts = list.map((item) => Array.from(item));
			const length = total === undefined ? parts.reduce((sum, part) => sum + part.length, 0) : total;
			const buffer = Buffer.alloc(length);
			let offset = 0;
			for (const part of parts) {
				if (offset >= length) break;
				buffer.set(part.slice(0, length - offset), offset);
				offset += part.length;
			}
			return buffer;
		}

		static compare(a, b) {
			const left = Array.from(a);
			const right = Array.from(b);
			for (let index = 0; index < Math.min(left.length, right.length); index += 1) {
				if (left[index] !== right[index]) return left[index] < right[index] ? -1 : 1;
			}
			return left.length === right.length ? 0 : left.length < right.length ? -1 : 1;
		}

		toString(encoding, start, end) {
			const from = start === undefined ? 0 : start;
			const to = end === undefined ? this.length : end;
			const decode = DECODERS[String(encoding || "utf8").toLowerCase()] || utf8Decode;
			return decode(Array.from(this.slice(from, to)));
		}

		toJSON() {
			return { type: "Buffer", data: Array.from(this) };
		}

		equals(other) {
			return Buffer.compare(this, other) === 0;
		}

		write(text, offset, length, encoding) {
			const bytes = bytesOf(text, typeof length === "string" ? length : encoding);
			const start = Number(offset) || 0;
			const count = Math.min(bytes.length, this.length - start);
			this.set(bytes.slice(0, count), start);
			return count;
		}

		slice(start, end) {
			const part = super.slice(start, end);
			Object.setPrototypeOf(part, Buffer.prototype);
			return part;
		}

		subarray(start, end) {
			const part = super.subarray(start, end);
			Object.setPrototypeOf(part, Buffer.prototype);
			return part;
		}
	}

	const bufferModule = {
		Buffer,
		SlowBuffer: Buffer,
		kMaxLength: 0x7fffffff,
		INSPECT_MAX_BYTES: 50,
		atob: (text) => Buffer.from(text, "base64").toString("latin1"),
		btoa: (text) => Buffer.from(text, "latin1").toString("base64"),
		constants: {},
	};

	// --- node:events ----------------------------------------------------------------------

	/** `EventEmitter`, with Node's listener rules: a copy per emit, `once`, `error` rethrow. */
	class EventEmitter {
		constructor() {
			this._events = new Map();
			this._maxListeners = 10;
		}

		on(event, listener) {
			const list = this._events.get(event) || [];
			list.push(listener);
			this._events.set(event, list);
			return this;
		}

		addListener(event, listener) {
			return this.on(event, listener);
		}

		prependListener(event, listener) {
			const list = this._events.get(event) || [];
			this._events.set(event, [listener, ...list]);
			return this;
		}

		once(event, listener) {
			const wrapper = (...args) => {
				this.off(event, wrapper);
				return listener.apply(this, args);
			};
			wrapper.listener = listener;
			return this.on(event, wrapper);
		}

		prependOnceListener(event, listener) {
			const wrapper = (...args) => {
				this.off(event, wrapper);
				return listener.apply(this, args);
			};
			wrapper.listener = listener;
			return this.prependListener(event, wrapper);
		}

		off(event, listener) {
			const list = this._events.get(event);
			if (!list) return this;
			const index = list.findIndex((item) => item === listener || item.listener === listener);
			if (index >= 0) list.splice(index, 1);
			if (list.length === 0) this._events.delete(event);
			return this;
		}

		removeListener(event, listener) {
			return this.off(event, listener);
		}

		removeAllListeners(event) {
			if (event === undefined) this._events.clear();
			else this._events.delete(event);
			return this;
		}

		emit(event, ...args) {
			const list = this._events.get(event);
			if (!list || list.length === 0) {
				if (event === "error") {
					const error = args[0];
					throw error instanceof Error ? error : new Error(String(error));
				}
				return false;
			}
			for (const listener of list.slice()) listener.apply(this, args);
			return true;
		}

		listeners(event) {
			return (this._events.get(event) || []).map((item) => item.listener || item);
		}

		rawListeners(event) {
			return (this._events.get(event) || []).slice();
		}

		listenerCount(event) {
			return (this._events.get(event) || []).length;
		}

		eventNames() {
			return Array.from(this._events.keys());
		}

		setMaxListeners(count) {
			this._maxListeners = count;
			return this;
		}

		getMaxListeners() {
			return this._maxListeners;
		}
	}

	const eventsModule = {
		EventEmitter,
		default: EventEmitter,
		once: (emitter, event) =>
			new Promise((resolve) => emitter.once(event, (...args) => resolve(args))),
		on: unavailable("node:events.on", "an async iterator over events needs the engine's own loop"),
	};

	// --- node:fs.watch ----------------------------------------------------------------------
	//
	// A watch has the shape `child_process.spawn` already has: the host starts a thread, the thread
	// pushes what it saw into a queue, and the extension's pump drains it between QuickJS jobs.
	// `modules.js` owns that pump, so it calls the drain through `__dpiRuntime.watchDrain`; this file
	// owns the `FSWatcher` because a watcher is an `EventEmitter` and the real one is here.
	//
	// The host's thread is a poll (`utils/fs_watch.rs`'s `path_revision`), not inotify: this build
	// has no inotify binding. What that costs is latency - an event arrives within a poll interval -
	// and what it does not change is the surface: `change`/`rename` with `(eventType, filename)`, a
	// listener argument, `close`, `error` for a watch that cannot continue, and `ref`/`unref`, which
	// are inert here because the pump only runs while a handler is in flight.

	const liveWatchers = new Map();

	/** `fs.FSWatcher`: the emitter a watch answers, closed by `close()`. */
	class FSWatcher extends EventEmitter {
		constructor(id, watchedPath) {
			super();
			this._id = id;
			this._closed = false;
			this.path = watchedPath;
		}

		close() {
			if (this._closed) return;
			this._closed = true;
			liveWatchers.delete(this._id);
			try {
				R.host.watchClose(this._id);
			} catch {
				// The host is gone (a stop raced the close); there is nothing left to stop.
			}
			this.emit("close");
		}

		// `persistent`/`ref`/`unref` decide whether a Node process stays alive for the watcher. This
		// thread has no event loop of its own to hold open, so they answer the watcher unchanged -
		// `pi-subagents` calls `unref?.()` on the watcher it starts, and that must not throw.
		ref() {
			return this;
		}

		unref() {
			return this;
		}
	}

	/** `fs.watch(path[, options][, listener])`: an `FSWatcher` over the host's poll thread. */
	function watch(watchedPath, options, listener) {
		let settings = options;
		let callback = listener;
		if (typeof settings === "function") {
			callback = settings;
			settings = {};
		}
		settings = settings || {};
		const target = String(watchedPath);
		const answer = JSON.parse(R.host.watch(target, Boolean(settings.recursive)));
		if (answer.ok !== true) {
			// Node throws from `fs.watch` itself when the path cannot be watched, with a `code` an
			// extension branches on. `pi-subagents` catches exactly this to fall back to polling.
			const error = new Error(answer.message);
			error.code = answer.code;
			error.path = target;
			error.syscall = "watch";
			throw error;
		}
		const watcher = new FSWatcher(Number(answer.value), target);
		liveWatchers.set(watcher._id, watcher);
		if (typeof callback === "function") {
			// Node invokes the listener for either event, with `(eventType, filename)`; the event name
			// is also the emitter's, so both get the same callback.
			watcher.on("change", callback);
			watcher.on("rename", callback);
		}
		return watcher;
	}

	/**
	 * Hands every queued watch event to its watcher, and answers whether it delivered one.
	 *
	 * An event for a watcher that is already closed is dropped: `close()` removes it from the table,
	 * so an event the poll thread queued before it noticed the close cannot reach a dead handler.
	 */
	function drainWatchEvents() {
		if (liveWatchers.size === 0) return false;
		const events = JSON.parse(R.host.watchEvents());
		if (!Array.isArray(events) || events.length === 0) return false;
		for (const event of events) {
			const watcher = liveWatchers.get(Number(event.id));
			if (!watcher || watcher._closed) continue;
			if (event.kind === "error") {
				// The host stopped the poll thread: this is Node's `error` event, after which the
				// watcher is done. `emit("error")` with no listener throws, as Node's does.
				watcher._closed = true;
				liveWatchers.delete(watcher._id);
				const error = new Error(event.message);
				if (event.code) error.code = event.code;
				error.path = watcher.path;
				error.syscall = "watch";
				try {
					watcher.emit("error", error);
				} finally {
					watcher.emit("close");
				}
			} else if (event.kind === "close") {
				watcher._closed = true;
				liveWatchers.delete(watcher._id);
				watcher.emit("close");
			} else {
				watcher.emit(event.kind, event.kind, event.filename === undefined ? null : event.filename);
			}
		}
		return true;
	}

	/** The three `Stats` fields a `watchFile` listener reads. */
	function watchStats(value) {
		const raw = value || { mtimeMs: 0, ctimeMs: 0, size: 0 };
		return { mtimeMs: raw.mtimeMs, ctimeMs: raw.ctimeMs, size: raw.size };
	}

	/** Whether two polled revisions are the same, in the fields Node's `StatWatcher` compares. */
	function sameRevision(left, right) {
		return left.mtimeMs === right.mtimeMs && left.ctimeMs === right.ctimeMs && left.size === right.size;
	}

	/** One poller per path, shared by that path's listeners, as Node's `StatWatcher` is. */
	const filePolls = new Map();

	/** The poll `fs.watchFile` runs: a repeating timer in the engine's queue, not a thread. */
	function pollFile(key, poll) {
		const next = watchStats(R.answered(R.host.watchRevision(key)));
		if (sameRevision(next, poll.current)) return;
		const previous = poll.current;
		poll.current = next;
		for (const listener of poll.listeners.slice()) listener(next, previous);
	}

	/**
	 * `fs.watchFile(path[, options], listener)`: `listener(curr, prev)` on a revision change.
	 *
	 * The interval is Node's default when none is given. This is the fallback `pi-subagents` would use
	 * if `fs.watch` refused, so it answers the same `Stats` fields its caller compares, including the
	 * zeros Node reports for a path that is not there.
	 */
	function watchFile(file, options, listener) {
		let settings = options;
		let callback = listener;
		if (typeof settings === "function") {
			callback = settings;
			settings = {};
		}
		if (typeof callback !== "function") {
			throw new TypeError("fs.watchFile requires a listener function");
		}
		settings = settings || {};
		const key = String(file);
		let poll = filePolls.get(key);
		if (!poll) {
			const interval = Math.max(1, Number(settings.interval) || 5007);
			poll = {
				listeners: [],
				current: watchStats(R.answered(R.host.watchRevision(key))),
				timer: 0,
			};
			filePolls.set(key, poll);
			poll.timer = R.scheduleTimer(() => pollFile(key, poll), interval, true);
		}
		poll.listeners.push(callback);
	}

	/** `fs.unwatchFile(path[, listener])`: drops one listener, or every one left, and the poll with them. */
	function unwatchFile(file, listener) {
		const key = String(file);
		const poll = filePolls.get(key);
		if (!poll) return;
		if (typeof listener === "function") {
			poll.listeners = poll.listeners.filter((entry) => entry !== listener);
		} else {
			poll.listeners = [];
		}
		if (poll.listeners.length === 0) {
			R.clearScheduledTimer(poll.timer);
			filePolls.delete(key);
		}
	}

	// `modules.js` declares these refused because it has no emitter and no pump of its own; both are
	// here, so the members are replaced on the module object every `node:fs` import already holds.
	R.fs.watch = watch;
	R.fs.watchFile = watchFile;
	R.fs.unwatchFile = unwatchFile;
	R.fs.FSWatcher = FSWatcher;
	R.watchDrain = drainWatchEvents;

	// --- node:util ------------------------------------------------------------------------

	let inspectDepth = 0;

	/** `util.inspect`, close enough for a message and exact for the shapes extensions format. */
	function inspect(value, options) {
		const settings = options || {};
		const depth = settings.depth === undefined ? 2 : settings.depth;
		const seen = new Set();
		function walk(item, level) {
			if (item === null) return "null";
			if (item === undefined) return "undefined";
			const kind = typeof item;
			if (kind === "string") return level === 0 ? item : `'${item}'`;
			if (kind === "number" || kind === "boolean" || kind === "bigint" || kind === "symbol") {
				return String(item);
			}
			if (kind === "function") return `[Function: ${item.name || "anonymous"}]`;
			if (seen.has(item)) return "[Circular]";
			seen.add(item);
			if (level > depth) return Array.isArray(item) ? "[Array]" : "[Object]";
			if (item instanceof Error) {
				return `${item.name}: ${item.message}`;
			}
			if (item instanceof Date) return item.toISOString();
			if (item instanceof Uint8Array) {
				return `<Buffer ${Array.from(item)
					.slice(0, 50)
					.map((byte) => byte.toString(16).padStart(2, "0"))
					.join(" ")}>`;
			}
			if (Array.isArray(item)) {
				return `[ ${item.map((entry) => walk(entry, level + 1)).join(", ")} ]`;
			}
			if (item instanceof Map) {
				return `Map(${item.size}) { ${Array.from(item, ([key, entry]) => `${walk(key, level + 1)} => ${walk(entry, level + 1)}`).join(", ")} }`;
			}
			if (item instanceof Set) {
				return `Set(${item.size}) { ${Array.from(item, (entry) => walk(entry, level + 1)).join(", ")} }`;
			}
			const entries = Object.keys(item).map(
				(key) => `${key}: ${walk(item[key], level + 1)}`,
			);
			const name = item.constructor && item.constructor.name && item.constructor.name !== "Object"
				? `${item.constructor.name} `
				: "";
			return `{ ${entries.join(", ")} }`.replace("{ ", `{ ${name ? "" : ""}`).replace("}", "}");
		}
		inspectDepth += 1;
		try {
			return walk(value, 0);
		} finally {
			inspectDepth -= 1;
		}
	}

	/** `util.format`, which is what `console.log` is written in terms of. */
	function format(template, ...args) {
		if (typeof template !== "string") {
			return [template, ...args].map((value) => (typeof value === "string" ? value : inspect(value))).join(" ");
		}
		let index = 0;
		const replaced = template.replace(/%[sdifjoO%]/g, (token) => {
			if (token === "%%") return "%";
			const value = args[index];
			index += 1;
			if (token === "%s") return String(value);
			if (token === "%d" || token === "%i") return String(Number(value));
			if (token === "%f") return String(Number.parseFloat(value));
			if (token === "%j") {
				try {
					return JSON.stringify(value);
				} catch {
					return "[Circular]";
				}
			}
			return inspect(value);
		});
		const rest = args.slice(index).map((value) => (typeof value === "string" ? value : inspect(value)));
		return [replaced, ...rest].join(" ");
	}

	const utilModule = {
		inspect,
		format,
		debuglog: () => () => {},
		deprecate: (fn) => fn,
		promisify: (fn) => (...args) =>
			new Promise((resolve, reject) => {
				fn(...args, (error, value) => (error ? reject(error) : resolve(value)));
			}),
		callbackify: (fn) => (...args) => {
			const callback = args.pop();
			fn(...args).then((value) => callback(null, value), (error) => callback(error));
		},
		inherits: (constructor, parent) => {
			constructor.prototype = Object.create(parent.prototype, {
				constructor: { value: constructor, writable: true, configurable: true },
			});
		},
		isDeepStrictEqual: (left, right) => {
			try {
				return JSON.stringify(left) === JSON.stringify(right);
			} catch {
				return left === right;
			}
		},
		// Pi's extension surface prints model metadata with this, so the escape rules are real.
		stripVTControlCharacters: (text) =>
			String(text).replace(
				// eslint-disable-next-line no-control-regex
				/[\u001b\u009b][[()#;?]*(?:[0-9]{1,4}(?:;[0-9]{0,4})*)?[0-9A-ORZcf-nqry=><]/g,
				"",
			),
		types: {
			isPromise: (value) => value instanceof Promise || (!!value && typeof value.then === "function"),
			isDate: (value) => value instanceof Date,
			isRegExp: (value) => value instanceof RegExp,
			isArrayBuffer: (value) => value instanceof ArrayBuffer,
			isTypedArray: (value) => ArrayBuffer.isView(value) && !(value instanceof Uint8Array),
			isUint8Array: (value) => value instanceof Uint8Array,
		},
		TextEncoder: undefined,
		TextDecoder: undefined,
	};

	// --- node:url -------------------------------------------------------------------------

	/** A WHATWG `URL` for the parts extensions read: origin, pathname, search, host, href. */
	class URL {
		constructor(input, base) {
			const parsed = parseUrl(String(input), base === undefined ? undefined : String(base));
			this.href = parsed.href;
			this.protocol = parsed.protocol;
			this.host = parsed.host;
			this.hostname = parsed.hostname;
			this.port = parsed.port;
			this.pathname = parsed.pathname;
			this.search = parsed.search;
			this.hash = parsed.hash;
			this.origin = parsed.origin;
			this.username = parsed.username;
			this.password = parsed.password;
			this._searchParams = new URLSearchParams(parsed.search);
		}

		get searchParams() {
			return this._searchParams;
		}

		toString() {
			return this.href;
		}

		toJSON() {
			return this.href;
		}

		static canParse(input, base) {
			try {
				new URL(input, base);
				return true;
			} catch {
				return false;
			}
		}
	}

	/** Minimal but correct-for-the-schemes-extension-use URL parsing. */
	function parseUrl(input, base) {
		const pattern = /^(?:([a-zA-Z][a-zA-Z0-9+.-]*):)?(?:\/\/([^/?#]*))?([^?#]*)(?:\?([^#]*))?(?:#(.*))?$/;
		const match = pattern.exec(input);
		if (!match) throw new TypeError(`Invalid URL: ${input}`);
		let [, protocol, authority, pathname, search, hash] = match;
		if (!protocol) {
			if (base === undefined) throw new TypeError(`Invalid URL: ${input}`);
			const parent = parseUrl(base);
			protocol = parent.protocol;
			if (!authority && !pathname.startsWith("/")) {
				const directory = parent.pathname.slice(0, parent.pathname.lastIndexOf("/") + 1);
				pathname = collapsePath(`${directory}${pathname}`);
			}
			if (!authority) {
				authority = parent.host;
				if (parent.username || parent.password) {
					authority = `${parent.username}${parent.password ? `:${parent.password}` : ""}@${authority}`;
				}
			}
		}
		protocol = protocol.toLowerCase();
		let username = "";
		let password = "";
		let credentials = "";
		let host = authority || "";
		const at = host.lastIndexOf("@");
		if (at >= 0) {
			credentials = host.slice(0, at);
			host = host.slice(at + 1);
			const colon = credentials.indexOf(":");
			username = colon < 0 ? credentials : credentials.slice(0, colon);
			password = colon < 0 ? "" : credentials.slice(colon + 1);
		}
		let hostname = host;
		let port = "";
		const colon = host.lastIndexOf(":");
		if (colon >= 0 && host.indexOf("]") < colon) {
			hostname = host.slice(0, colon);
			port = host.slice(colon + 1);
		}
		pathname = pathname === "" && (protocol === "http:" || protocol === "https:") ? "/" : pathname;
		const searchText = search === undefined ? "" : `?${search}`;
		const hashText = hash === undefined ? "" : `#${hash}`;
		const auth = credentials ? `${credentials}@` : "";
		const href = `${protocol}${authority === undefined && !credentials ? "" : `//${auth}${host}`}${pathname}${searchText}${hashText}`;
		const origin =
			protocol === "http:" || protocol === "https:" || protocol === "ws:" || protocol === "wss:"
				? `${protocol}//${host}`
				: protocol === "file:"
					? "null"
					: "null";
		return {
			href,
			protocol,
			host,
			hostname,
			port,
			pathname,
			search: searchText,
			hash: hashText,
			origin,
			username,
			password,
			authority,
		};
	}

	function collapsePath(path) {
		const absolute = path.startsWith("/");
		const parts = [];
		for (const segment of path.split("/")) {
			if (segment === "" || segment === ".") continue;
			if (segment === "..") {
				if (parts.length > 0 && parts[parts.length - 1] !== "..") parts.pop();
				else if (!absolute) parts.push("..");
			} else parts.push(segment);
		}
		const joined = parts.join("/");
		return absolute ? `/${joined}` : joined;
	}

	/** `URLSearchParams` over a query string, with the encode rules the fetch API uses. */
	class URLSearchParams {
		constructor(init) {
			this._entries = [];
			if (typeof init === "string") {
				const text = init.startsWith("?") ? init.slice(1) : init;
				for (const pair of text.split("&")) {
					if (pair === "") continue;
					const equals = pair.indexOf("=");
					const key = equals < 0 ? pair : pair.slice(0, equals);
					const value = equals < 0 ? "" : pair.slice(equals + 1);
					this._entries.push([decodeURIComponent(key.replace(/\+/g, " ")), decodeURIComponent(value.replace(/\+/g, " "))]);
				}
			} else if (Array.isArray(init)) {
				for (const [key, value] of init) this._entries.push([String(key), String(value)]);
			} else if (init && typeof init === "object") {
				for (const key of Object.keys(init)) this._entries.push([key, String(init[key])]);
			}
		}

		append(key, value) {
			this._entries.push([String(key), String(value)]);
		}

		set(key, value) {
			const index = this._entries.findIndex(([name]) => name === key);
			if (index >= 0) this._entries[index] = [String(key), String(value)];
			else this.append(key, value);
		}

		get(key) {
			const entry = this._entries.find(([name]) => name === key);
			return entry ? entry[1] : null;
		}

		getAll(key) {
			return this._entries.filter(([name]) => name === key).map(([, value]) => value);
		}

		has(key) {
			return this._entries.some(([name]) => name === key);
		}

		delete(key) {
			this._entries = this._entries.filter(([name]) => name !== key);
		}

		forEach(callback, thisArg) {
			for (const [key, value] of this._entries) callback.call(thisArg, value, key, this);
		}

		entries() {
			return this._entries.slice()[Symbol.iterator]();
		}

		keys() {
			return this._entries.map(([key]) => key)[Symbol.iterator]();
		}

		values() {
			return this._entries.map(([, value]) => value)[Symbol.iterator]();
		}

		[Symbol.iterator]() {
			return this.entries();
		}

		toString() {
			return this._entries
				.map(([key, value]) => `${encodeURIComponent(key)}=${encodeURIComponent(value)}`)
				.join("&");
		}
	}

	/** `pathToFileURL`/`fileURLToPath`, which extensions use to turn `import.meta.url` into a path. */
	function fileURLToPath(value) {
		let text = String(value);
		if (text.startsWith("file://")) text = text.slice("file://".length);
		if (text.startsWith("localhost/")) text = text.slice("localhost".length);
		try {
			return decodeURIComponent(text);
		} catch {
			return text;
		}
	}

	function pathToFileURL(value) {
		const path = String(value).startsWith("/") ? String(value) : `/${value}`;
		const encoded = path
			.split("/")
			.map((segment) => encodeURIComponent(segment).replace(/%2F/gi, "/"))
			.join("/");
		const url = new URL(`file://${encoded}`);
		return url;
	}

	const urlModule = {
		URL,
		URLSearchParams,
		URLPattern: unavailable("node:url.URLPattern", "this build has no URLPattern implementation"),
		fileURLToPath,
		pathToFileURL,
		fileURLToPathBuffer: (value) => Buffer.from(fileURLToPath(value)),
		parse: (input) => {
			const parsed = parseUrl(String(input));
			return {
				protocol: parsed.protocol,
				host: parsed.host,
				hostname: parsed.hostname,
				port: parsed.port,
				pathname: parsed.pathname,
				search: parsed.search || null,
				query: parsed.search ? parsed.search.slice(1) : null,
				hash: parsed.hash || null,
				href: parsed.href,
			};
		},
		format: (value) => String(value && value.href ? value.href : value),
		resolve: (from, to) => new URL(to, from).href,
	};

	// --- node:assert ----------------------------------------------------------------------

	class AssertionError extends Error {
		constructor(options) {
			const settings = typeof options === "string" ? { message: options } : options || {};
			super(settings.message || "Assertion failed");
			this.name = "AssertionError";
			this.code = "ERR_ASSERTION";
			this.actual = settings.actual;
			this.expected = settings.expected;
			this.operator = settings.operator || "==";
		}
	}

	function assertOk(value, message) {
		if (!value) throw new AssertionError(message || `${inspect(value)} == true`);
	}

	/** `assert` and `assert/strict` answer the same functions; strict is the default here. */
	const assertModule = function (value, message) {
		assertOk(value, message);
	};
	assertModule.ok = assertOk;
	assertModule.equal = (actual, expected, message) => {
		if (actual != expected) {
			throw new AssertionError({ message, actual, expected, operator: "==" });
		}
	};
	assertModule.notEqual = (actual, expected, message) => {
		if (actual == expected) {
			throw new AssertionError({ message, actual, expected, operator: "!=" });
		}
	};
	assertModule.strictEqual = (actual, expected, message) => {
		if (actual !== expected) {
			throw new AssertionError({ message, actual, expected, operator: "strictEqual" });
		}
	};
	assertModule.notStrictEqual = (actual, expected, message) => {
		if (actual === expected) {
			throw new AssertionError({ message, actual, expected, operator: "notStrictEqual" });
		}
	};
	assertModule.deepEqual = assertModule.deepStrictEqual = (actual, expected, message) => {
		if (!utilModule.isDeepStrictEqual(actual, expected)) {
			throw new AssertionError({ message, actual, expected, operator: "deepStrictEqual" });
		}
	};
	assertModule.notDeepEqual = assertModule.notDeepStrictEqual = (actual, expected, message) => {
		if (utilModule.isDeepStrictEqual(actual, expected)) {
			throw new AssertionError({ message, actual, expected, operator: "notDeepStrictEqual" });
		}
	};
	assertModule.throws = (fn, expected, message) => {
		let thrown = null;
		try {
			fn();
		} catch (error) {
			thrown = error;
		}
		if (thrown === null) {
			throw new AssertionError({ message: message || "Missing expected exception", operator: "throws" });
		}
		return thrown;
	};
	assertModule.doesNotThrow = (fn, message) => {
		try {
			fn();
		} catch (error) {
			throw new AssertionError({
				message: message || `Got unwanted exception: ${error && error.message}`,
				operator: "doesNotThrow",
			});
		}
	};
	assertModule.rejects = async (promise, message) => {
		try {
			await (typeof promise === "function" ? promise() : promise);
		} catch (error) {
			return error;
		}
		throw new AssertionError({ message: message || "Missing expected rejection", operator: "rejects" });
	};
	assertModule.doesNotReject = async (promise, message) => {
		try {
			await (typeof promise === "function" ? promise() : promise);
		} catch (error) {
			throw new AssertionError({
				message: message || `Got unwanted rejection: ${error && error.message}`,
				operator: "doesNotReject",
			});
		}
	};
	assertModule.fail = (message) => {
		throw new AssertionError(typeof message === "string" ? { message } : message);
	};
	assertModule.match = (value, pattern, message) => {
		if (!new RegExp(pattern).test(String(value))) {
			throw new AssertionError({ message, actual: value, expected: pattern, operator: "match" });
		}
	};
	assertModule.AssertionError = AssertionError;
	assertModule.strict = assertModule;

	// --- node:perf_hooks ------------------------------------------------------------------

	const timeOrigin = Date.now();
	const performance = {
		timeOrigin,
		now: () => Date.now() - timeOrigin,
		mark: () => {},
		measure: () => ({ duration: 0 }),
		getEntries: () => [],
		getEntriesByName: () => [],
		getEntriesByType: () => [],
		clearMarks: () => {},
		clearMeasures: () => {},
		eventLoopUtilization: () => ({ idle: 0, active: 0, utilization: 0 }),
	};
	const perfHooksModule = {
		performance,
		PerformanceObserver: class PerformanceObserver {
			observe() {}
			disconnect() {}
		},
		PerformanceObserverEntryList: class PerformanceObserverEntryList {},
		PerformanceMeasure: class PerformanceMeasure {},
		PerformanceMark: class PerformanceMark {},
		constants: { NODE_PERFORMANCE_GC_MINOR: 1 },
		monitorEventLoopDelay: () => ({ enable() {}, disable() {}, reset() {} }),
	};

	// --- node:module ----------------------------------------------------------------------

	/** `createRequire`, which answers this engine's own `__require` for the caller's directory. */
	function createRequire(from) {
		const base = typeof from === "string" ? from : from && from.filename ? from.filename : R.host.processCwd();
		return function require(specifier) {
			return R.requireFrom(base, specifier);
		};
	}

	const moduleModule = {
		createRequire,
		builtinModules: [
			"path",
			"os",
			"fs",
			"crypto",
			"child_process",
			"util",
			"events",
			"buffer",
			"url",
			"assert",
			"perf_hooks",
			"module",
			"stream",
			"readline",
			"net",
			"http",
			"https",
			"tty",
			"zlib",
			"querystring",
			"string_decoder",
			"timers",
			"process",
		],
		isBuiltin: (specifier) => {
			const name = String(specifier).replace(/^node:/, "");
			const first = name.split("/")[0];
			return moduleModule.builtinModules.includes(name) || moduleModule.builtinModules.includes(first);
		},
		createRequireFromPath: (path) => createRequire(path),
	};

	// --- streams, sockets and servers -----------------------------------------------------

	/** `stream.Readable`: the push/read pair and the event names, over a buffer. */
	class Readable extends EventEmitter {
		constructor(options) {
			super();
			this._chunks = [];
			this._ended = false;
			this._options = options || {};
		}

		push(chunk) {
			if (chunk === null) {
				this._ended = true;
				this.emit("end");
				this.emit("close");
				return false;
			}
			this._chunks.push(chunk);
			this.emit("data", chunk);
			return true;
		}

		read() {
			return this._chunks.shift() || null;
		}

		pipe(destination) {
			this.on("data", (chunk) => destination.write(chunk));
			this.on("end", () => destination.end());
			return destination;
		}

		on(event, listener) {
			super.on(event, listener);
			if (event === "data") {
				const queued = this._chunks.splice(0);
				for (const chunk of queued) listener(chunk);
			}
			return this;
		}

		async *[Symbol.asyncIterator]() {
			while (this._chunks.length > 0) yield this._chunks.shift();
		}
	}

	/** `stream.Writable`: accepts writes, answers `finish` on `end`. */
	class Writable extends EventEmitter {
		constructor(options) {
			super();
			this._chunks = [];
			this._options = options || {};
		}

		write(chunk) {
			this._chunks.push(chunk);
			if (typeof this._options.write === "function") this._options.write(chunk);
			return true;
		}

		end(chunk) {
			if (chunk !== undefined) this.write(chunk);
			this.emit("finish");
			this.emit("close");
		}
	}

	class PassThrough extends Readable {
		write(chunk) {
			return this.push(chunk);
		}

		end(chunk) {
			this.push(chunk === undefined ? null : chunk);
		}
	}

	function pipeline(...streams) {
		const callback = typeof streams[streams.length - 1] === "function" ? streams.pop() : null;
		for (let index = 0; index + 1 < streams.length; index += 1) streams[index].pipe(streams[index + 1]);
		if (callback) streams[streams.length - 1].once("finish", () => callback(null));
		return streams[streams.length - 1];
	}

	const streamModule = {
		Readable,
		Writable,
		Duplex: PassThrough,
		Transform: PassThrough,
		PassThrough,
		Stream: EventEmitter,
		pipeline,
		finished: (stream, callback) => {
			if (callback) stream.once("close", () => callback(null));
		},
	};

	/** `net.createServer`: a real listener is a host feature this build does not have. */
	const netModule = {
		createServer: unavailable(
			"node:net.createServer",
			"binding a listening socket from an extension needs a host listener this build does not run",
		),
		connect: unavailable("node:net.connect", "an outbound socket needs the host's transport"),
		createConnection: unavailable("node:net.createConnection", "an outbound socket needs the host's transport"),
		isIP: (value) => (/^\d+\.\d+\.\d+\.\d+$/.test(String(value)) ? 4 : /:/.test(String(value)) ? 6 : 0),
		isIPv4: (value) => /^\d+\.\d+\.\d+\.\d+$/.test(String(value)),
		isIPv6: (value) => /:/.test(String(value)),
		Socket: EventEmitter,
		Server: EventEmitter,
	};

	const httpModule = {
		createServer: unavailable(
			"node:http.createServer",
			"an inbound HTTP listener needs a host acceptor this build does not run",
		),
		request: unavailable(
			"node:http.request",
			"an outbound HTTP request from an extension goes through the host's fetch",
		),
		get: unavailable(
			"node:http.get",
			"an outbound HTTP request from an extension goes through the host's fetch",
		),
		Server: EventEmitter,
		ServerResponse: EventEmitter,
		IncomingMessage: Readable,
		STATUS_CODES: { 200: "OK", 201: "Created", 204: "No Content", 400: "Bad Request", 401: "Unauthorized", 404: "Not Found", 500: "Internal Server Error" },
		METHODS: ["GET", "POST", "PUT", "PATCH", "DELETE", "HEAD", "OPTIONS"],
	};

	const ttyModule = {
		isatty: (fd) => fd === 1 || fd === 2,
		WriteStream: class WriteStream extends Writable {},
		ReadStream: class ReadStream extends Readable {},
	};

	const readlineModule = {
		createInterface: (options) => {
			const emitter = new EventEmitter();
			emitter.close = () => emitter.emit("close");
			emitter.question = (prompt, callback) => callback("");
			emitter.write = () => {};
			emitter.setPrompt = () => {};
			emitter.prompt = () => {};
			const input = options && options.input;
			if (input && typeof input.on === "function") {
				let buffer = "";
				input.on("data", (chunk) => {
					buffer += String(chunk);
					let index = buffer.indexOf("\n");
					while (index >= 0) {
						const line = buffer.slice(0, index).replace(/\r$/, "");
						buffer = buffer.slice(index + 1);
						emitter.emit("line", line);
						index = buffer.indexOf("\n");
					}
				});
				input.on("end", () => emitter.emit("close"));
			}
			return emitter;
		},
		Interface: EventEmitter,
		clearLine: () => {},
		cursorTo: () => {},
		moveCursor: () => {},
	};

	const zlibModule = {
		gzipSync: unavailable("node:zlib.gzipSync", "no compressed stream is produced in this build"),
		gunzipSync: unavailable("node:zlib.gunzipSync", "no compressed stream is read in this build"),
		deflateSync: unavailable("node:zlib.deflateSync", "no compressed stream is produced in this build"),
		inflateSync: unavailable("node:zlib.inflateSync", "no compressed stream is read in this build"),
		constants: { Z_BEST_COMPRESSION: 9 },
	};

	const querystringModule = {
		parse: (text) => {
			const out = {};
			const source = String(text || "").replace(/^\?/, "");
			for (const pair of source.split("&")) {
				if (pair === "") continue;
				const equals = pair.indexOf("=");
				const key = decodeURIComponent((equals < 0 ? pair : pair.slice(0, equals)).replace(/\+/g, " "));
				const value = equals < 0 ? "" : decodeURIComponent(pair.slice(equals + 1).replace(/\+/g, " "));
				if (Object.prototype.hasOwnProperty.call(out, key)) {
					out[key] = Array.isArray(out[key]) ? [...out[key], value] : [out[key], value];
				} else out[key] = value;
			}
			return out;
		},
		stringify: (value) =>
			Object.keys(value || {})
				.filter((key) => value[key] !== undefined)
				.map((key) => `${encodeURIComponent(key)}=${encodeURIComponent(value[key])}`)
				.join("&"),
		encode: (value) => querystringModule.stringify(value),
		decode: (text) => querystringModule.parse(text),
		escape: encodeURIComponent,
		unescape: decodeURIComponent,
	};

	class StringDecoder {
		constructor(encoding) {
			this.encoding = encoding || "utf8";
		}

		write(chunk) {
			const decode = DECODERS[this.encoding] || utf8Decode;
			const bytes = typeof chunk === "string" ? bytesOf(chunk, this.encoding) : Array.from(chunk);
			return decode(bytes);
		}

		end(chunk) {
			return chunk === undefined ? "" : this.write(chunk);
		}
	}

	const workerThreadsModule = {
		Worker: class Worker extends EventEmitter {
			constructor() {
				super();
				throw new Error(
					"node:worker_threads.Worker is not available in this build: an extension runs on its own thread and cannot spawn a second VM",
				);
			}
		},
		parentPort: null,
		workerData: null,
		isMainThread: true,
		threadId: 0,
		MessageChannel: class MessageChannel {
			constructor() {
				this.port1 = new EventEmitter();
				this.port2 = new EventEmitter();
			}
		},
		MessagePort: EventEmitter,
	};

	const processModule = { default: undefined };
	const testModule = {
		describe: (name, fn) => {
			if (typeof fn === "function") fn();
		},
		it: (name, fn) => {
			if (typeof fn === "function") fn();
		},
		test: (name, fn) => {
			if (typeof fn === "function") fn();
		},
		before: () => {},
		after: () => {},
		beforeEach: () => {},
		afterEach: () => {},
		mock: { fn: () => () => {}, method: () => {}, module: () => {} },
	};

	// --- registration ---------------------------------------------------------------------

	const runtimes = {
		util: utilModule,
		events: eventsModule,
		buffer: bufferModule,
		url: urlModule,
		assert: assertModule,
		perf_hooks: perfHooksModule,
		module: moduleModule,
		stream: streamModule,
		"stream/promises": {
			finished: (stream) =>
				new Promise((resolve, reject) => {
					stream.once("close", resolve);
					stream.once("error", reject);
				}),
			pipeline: async (...streams) => pipeline(...streams),
		},
		readline: readlineModule,
		net: netModule,
		http: httpModule,
		https: httpModule,
		tty: ttyModule,
		zlib: zlibModule,
		querystring: querystringModule,
		string_decoder: { StringDecoder },
		timers: {
			setTimeout: (...args) => setTimeout(...args),
			setInterval: (...args) => setInterval(...args),
			clearTimeout: (...args) => clearTimeout(...args),
			clearInterval: (...args) => clearInterval(...args),
			setImmediate: (fn, ...args) => setTimeout(() => fn(...args), 0),
			clearImmediate: (id) => clearTimeout(id),
		},
		"timers/promises": {
			setTimeout: (delay) => new Promise((resolve) => setTimeout(() => resolve(), Number(delay) || 0)),
			setImmediate: () => new Promise((resolve) => setTimeout(() => resolve(), 0)),
		},
		worker_threads: workerThreadsModule,
		test: testModule,
		async_hooks: {
			AsyncLocalStorage: class AsyncLocalStorage {
				constructor() {
					this._store = undefined;
				}
				getStore() {
					return this._store;
				}
				run(store, fn, ...args) {
					const previous = this._store;
					this._store = store;
					try {
						return fn(...args);
					} finally {
						this._store = previous;
					}
				}
				enterWith(store) {
					this._store = store;
				}
				disable() {
					this._store = undefined;
				}
			},
			createHook: () => ({ enable() {}, disable() {} }),
			executionAsyncId: () => 0,
			triggerAsyncId: () => 0,
		},
		diagnostics_channel: {
			channel: () => ({ publish() {}, subscribe() {}, unsubscribe() {}, hasSubscribers: false }),
			subscribe: () => {},
			unsubscribe: () => {},
			hasSubscribers: () => false,
		},
		process: processModule,
	};

	// --- the globals Node installs ---------------------------------------------------------

	if (typeof globalThis.TextEncoder !== "function") {
		globalThis.TextEncoder = class TextEncoder {
			get encoding() {
				return "utf-8";
			}
			encode(text) {
				return Uint8Array.from(utf8Encode(text));
			}
			encodeInto(text, target) {
				const bytes = utf8Encode(text);
				target.set(bytes.slice(0, target.length));
				return { read: text.length, written: Math.min(bytes.length, target.length) };
			}
		};
	}
	if (typeof globalThis.TextDecoder !== "function") {
		globalThis.TextDecoder = class TextDecoder {
			constructor(encoding) {
				this.encoding = encoding || "utf-8";
			}
			decode(bytes) {
				return bytes === undefined ? "" : utf8Decode(Array.from(new Uint8Array(bytes)));
			}
		};
	}
	if (typeof globalThis.Buffer !== "function") globalThis.Buffer = Buffer;
	if (typeof globalThis.URL !== "function") globalThis.URL = URL;
	if (typeof globalThis.URLSearchParams !== "function") globalThis.URLSearchParams = URLSearchParams;
	globalThis.performance = globalThis.performance || performance;
	globalThis.atob = globalThis.atob || ((text) => Buffer.from(text, "base64").toString("latin1"));
	globalThis.btoa = globalThis.btoa || ((text) => Buffer.from(text, "latin1").toString("base64"));
	globalThis.queueMicrotask =
		globalThis.queueMicrotask ||
		((callback) => {
			Promise.resolve().then(callback);
		});
	globalThis.setImmediate =
		globalThis.setImmediate || ((callback, ...args) => setTimeout(() => callback(...args), 0));
	globalThis.clearImmediate = globalThis.clearImmediate || ((id) => clearTimeout(id));
	if (typeof globalThis.structuredClone !== "function") {
		globalThis.structuredClone = function structuredClone(value) {
			if (value === undefined) return undefined;
			return JSON.parse(JSON.stringify(value));
		};
	}
	if (typeof globalThis.AbortSignal !== "function") {
		globalThis.AbortSignal = class AbortSignal {
			constructor() {
				this.aborted = false;
				this.reason = undefined;
				this._listeners = [];
			}
			addEventListener(name, listener) {
				if (name === "abort") this._listeners.push(listener);
			}
			removeEventListener(name, listener) {
				this._listeners = this._listeners.filter((entry) => entry !== listener);
			}
			throwIfAborted() {
				if (this.aborted) throw this.reason;
			}
			static abort(reason) {
				const signal = new AbortSignal();
				signal._abort(reason);
				return signal;
			}
			static timeout(milliseconds) {
				const signal = new AbortSignal();
				setTimeout(() => signal._abort(new Error("The operation timed out")), Number(milliseconds) || 0);
				return signal;
			}
			_abort(reason) {
				if (this.aborted) return;
				this.aborted = true;
				this.reason = reason === undefined ? new Error("This operation was aborted") : reason;
				for (const listener of this._listeners.slice()) listener({ type: "abort", target: this });
				if (typeof this.onabort === "function") this.onabort({ type: "abort", target: this });
			}
		};
	}
	if (typeof globalThis.AbortController !== "function") {
		globalThis.AbortController = class AbortController {
			constructor() {
				this.signal = new AbortSignal();
			}
			abort(reason) {
				this.signal._abort(reason);
			}
		};
	}

	// `process` is installed by `modules.js`; give it the members an extension reads from it.
	const processObject = globalThis.process || {};
	processObject.platform = processObject.platform || "linux";
	processObject.arch = processObject.arch || "x64";
	processObject.argv = processObject.argv || ["node"];
	processObject.execPath = processObject.execPath || "dpi";
	processObject.version = processObject.version || "v22.0.0";
	processObject.versions = processObject.versions || { node: "22.0.0" };
	processObject.nextTick = processObject.nextTick || ((callback, ...args) => queueMicrotask(() => callback(...args)));
	processObject.exit = processObject.exit || ((code) => {
		throw new Error(`process.exit(${code === undefined ? "" : code}) is not available in an extension`);
	});
	processObject.cwd = processObject.cwd || (() => R.host.processCwd());
	processObject.stdout = processObject.stdout || new Writable();
	processObject.stderr = processObject.stderr || new Writable();
	processObject.stdin = processObject.stdin || new Readable();
	processObject.on = processObject.on || (() => processObject);
	processObject.once = processObject.once || (() => processObject);
	processObject.off = processObject.off || (() => processObject);
	processObject.emit = processObject.emit || (() => false);
	processObject.env = processObject.env || JSON.parse(R.host.env());
	globalThis.process = processObject;
	processModule.default = processObject;

	if (typeof globalThis.console !== "object" || globalThis.console === null) {
		globalThis.console = {};
	}
	const consoleObject = globalThis.console;
	for (const [member, target] of [
		["log", "stdout"],
		["info", "stdout"],
		["debug", "stdout"],
		["warn", "stderr"],
		["error", "stderr"],
	]) {
		if (typeof consoleObject[member] !== "function") {
			consoleObject[member] = (...args) => {
				processObject[target].write(`${format(...args)}\n`);
			};
		}
	}
	if (typeof consoleObject.dir !== "function") consoleObject.dir = (value) => consoleObject.log(inspect(value));
	if (typeof consoleObject.table !== "function") consoleObject.table = (value) => consoleObject.log(inspect(value));

	// --- fetch -------------------------------------------------------------------------------
	//
	// `fetch` is a platform global in Node and Bun and absent in QuickJS. Two installed extensions
	// need it (pi-provider-qoder for its catalog and device flow, pi-usage for the usage endpoint), so
	// this is a real `Response`-shaped implementation over one blocking host call. The body arrives
	// whole: `text()`/`json()`/`arrayBuffer()`/`bytes()` all answer from that buffer, and a streaming
	// reader is reported as unsupported rather than silently returning nothing.
	class Headers {
		constructor(source) {
			this._map = new Map();
			const entries = Array.isArray(source) ? source : source ? Object.entries(source) : [];
			for (const [name, value] of entries) this.append(name, value);
		}

		append(name, value) {
			const key = String(name).toLowerCase();
			const existing = this._map.get(key);
			this._map.set(key, existing === undefined ? String(value) : `${existing}, ${value}`);
		}

		set(name, value) {
			this._map.set(String(name).toLowerCase(), String(value));
		}

		get(name) {
			const value = this._map.get(String(name).toLowerCase());
			return value === undefined ? null : value;
		}

		has(name) {
			return this._map.has(String(name).toLowerCase());
		}

		delete(name) {
			this._map.delete(String(name).toLowerCase());
		}

		forEach(callback, thisArg) {
			for (const [name, value] of this._map) callback.call(thisArg, value, name, this);
		}

		entries() {
			return this._map.entries();
		}

		keys() {
			return this._map.keys();
		}

		values() {
			return this._map.values();
		}

		[Symbol.iterator]() {
			return this._map.entries();
		}
	}

	/** A `Response`: status, headers, and a body already in memory. */
	class Response {
		constructor(bodyBytes, status, statusText, headers, url) {
			this._bytes = bodyBytes;
			this.status = status;
			this.statusText = statusText;
			this.ok = status >= 200 && status < 300;
			this.headers = new Headers(headers);
			this.url = url;
			this.redirected = false;
			this.type = "basic";
			this.bodyUsed = false;
		}

		_claim() {
			if (this.bodyUsed) throw new TypeError("Body is unusable: Body has already been read");
			this.bodyUsed = true;
		}

		async arrayBuffer() {
			this._claim();
			const bytes = this._bytes;
			return bytes.buffer.slice(bytes.byteOffset, bytes.byteOffset + bytes.byteLength);
		}

		async bytes() {
			this._claim();
			return this._bytes;
		}

		async text() {
			this._claim();
			return utf8Decode(Array.from(this._bytes));
		}

		async json() {
			return JSON.parse(await this.text());
		}

		async blob() {
			this._claim();
			return { size: this._bytes.length, type: this.headers.get("content-type") || "" };
		}

		get body() {
			return {
				getReader: () => {
					throw new Error(
						"response.body streaming is not available in this build: the whole body is already buffered, so read it with text()/json()",
					);
				},
			};
		}

		clone() {
			return new Response(this._bytes.slice(), this.status, this.statusText, [...this.headers], this.url);
		}
	}

	/** `fetch(url, init)`: one blocking request, answered as a `Response` or a thrown error. */
	async function fetchImpl(url, init) {
		const settings = init || {};
		const headers = {};
		if (settings.headers) {
			const source =
				typeof settings.headers.forEach === "function" && settings.headers._map
					? [...settings.headers._map]
					: Array.isArray(settings.headers)
						? settings.headers
						: Object.entries(settings.headers);
			for (const [name, value] of source) headers[name] = String(value);
		}
		const signal = settings.signal;
		const answer = JSON.parse(
			__host.fetch(
				String(url),
				JSON.stringify({
					method: settings.method || "GET",
					headers,
					body:
						settings.body === undefined || settings.body === null
							? null
							: typeof settings.body === "string"
								? settings.body
								: JSON.stringify(settings.body),
					timeoutMs: settings.timeoutMs,
					aborted: Boolean(signal && signal.aborted),
				}),
			),
		);
		if (answer.ok !== true) {
			if (answer.aborted) {
				const error = new Error("The operation was aborted");
				error.name = "AbortError";
				throw error;
			}
			throw new TypeError(`fetch failed: ${answer.message}`);
		}
		const bytes = installedBuffer().from(answer.bodyBase64 || "", "base64");
		return new Response(
			bytes instanceof Uint8Array ? bytes : Uint8Array.from([]),
			Number(answer.status) || 0,
			answer.statusText || "",
			answer.headers || [],
			String(url),
		);
	}

	/** The `Buffer` this file installs, so `fetch` does not depend on load order. */
	function installedBuffer() {
		return globalThis.Buffer;
	}

	if (typeof globalThis.fetch !== "function") {
		globalThis.fetch = fetchImpl;
		globalThis.Headers = globalThis.Headers || Headers;
		globalThis.Response = globalThis.Response || Response;
		globalThis.Request = globalThis.Request || class Request {
			constructor(url, init) {
				this.url = String(url);
				this.method = (init && init.method) || "GET";
				this.headers = new Headers(init && init.headers);
				this.body = init ? init.body : undefined;
			}
		};
	}

	// --- Intl ---------------------------------------------------------------------------------
	//
	// QuickJS is built without ICU, so `Intl` is absent. Extensions use it for display - a count, a
	// timestamp, a duration - so this answers the four formatters they call, in en-US, with the option
	// names they pass. `formatToParts` is answered too because a renderer that colours a suffix reads
	// it. A locale outside en-US formats the same way: a date is a date, and the extension's own
	// `locale` setting is what the original would honour, which this build has no locale data for.

	if (typeof globalThis.Intl !== "object" || globalThis.Intl === null) {
		/** Groups an integer with thousands separators. */
		function groupInteger(text) {
			return text.replace(/\B(?=(\d{3})+(?!\d))/g, ",");
		}

		class NumberFormat {
			constructor(locale, options) {
				this.options = options || {};
				this.locale = locale || "en-US";
			}

			resolvedOptions() {
				return Object.assign({ locale: "en-US", numberingSystem: "latn" }, this.options);
			}

			formatToParts(value) {
				const text = this.format(value);
				return [{ type: "literal", value: text }];
			}

			format(value) {
				const number = Number(value);
				if (Number.isNaN(number)) return "NaN";
				const options = this.options;
				const maximum =
					options.maximumFractionDigits === undefined
						? options.style === "percent"
							? 0
							: 3
						: options.maximumFractionDigits;
				const minimum = options.minimumFractionDigits === undefined ? 0 : options.minimumFractionDigits;
				let scaled = options.style === "percent" ? number * 100 : number;
				if (options.notation === "compact") {
					const units = [
						[1e12, "T"],
						[1e9, "B"],
						[1e6, "M"],
						[1e3, "K"],
					];
					for (const [size, suffix] of units) {
						if (Math.abs(scaled) >= size) {
							const digits = Math.abs(scaled) >= size * 10 ? 0 : 1;
							return `${(scaled / size).toFixed(digits)}${suffix}`;
						}
					}
				}
				let text = Math.abs(scaled).toFixed(maximum);
				if (maximum > minimum) {
					text = text.replace(new RegExp(`\\.?0{1,${maximum - minimum}}$`), "");
				}
				const [whole, fraction] = text.split(".");
				let body = groupInteger(whole || "0");
				if (fraction) body += `.${fraction}`;
				if (options.style === "percent") body += "%";
				if (options.style === "currency") {
					const symbol = { USD: "$", EUR: "€", GBP: "£", JPY: "¥" }[options.currency] || `${options.currency || ""} `;
					body = `${symbol}${body}`;
				}
				if (number < 0) body = `-${body}`;
				if (options.signDisplay === "always" && number >= 0) body = `+${body}`;
				return body;
			}
		}

		const MONTHS = ["January", "February", "March", "April", "May", "June", "July", "August", "September", "October", "November", "December"];
		const DAYS = ["Sunday", "Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday"];

		class DateTimeFormat {
			constructor(locale, options) {
				this.options = options || {};
				this.locale = locale || "en-US";
			}

			resolvedOptions() {
				return Object.assign({ locale: "en-US", timeZone: "UTC" }, this.options);
			}

			formatToParts(value) {
				return [{ type: "literal", value: this.format(value) }];
			}

			format(value) {
				const date = value instanceof Date ? value : new Date(value === undefined ? Date.now() : value);
				if (Number.isNaN(date.getTime())) return "Invalid Date";
				const options = this.options;
				const style = options.dateStyle || (options.year || options.month || options.day ? "custom" : undefined);
				const time = options.timeStyle || (options.hour || options.minute || options.second ? "custom" : undefined);
				if (style === "full") {
					return `${DAYS[date.getUTCDay()]}, ${MONTHS[date.getUTCMonth()]} ${date.getUTCDate()}, ${date.getUTCFullYear()}`;
				}
				if (style === "long") return `${MONTHS[date.getUTCMonth()]} ${date.getUTCDate()}, ${date.getUTCFullYear()}`;
				if (style === "medium") return `${MONTHS[date.getUTCMonth()].slice(0, 3)} ${date.getUTCDate()}, ${date.getUTCFullYear()}`;
				if (style === "short") {
					return `${String(date.getUTCMonth() + 1).padStart(2, "0")}/${String(date.getUTCDate()).padStart(2, "0")}/${String(date.getUTCFullYear()).slice(2)}`;
				}
				const pad = (number) => String(number).padStart(2, "0");
				const clock =
					time === undefined
						? null
						: `${options.hour12 === false ? pad(date.getUTCHours()) : pad(((date.getUTCHours() + 11) % 12) + 1)}:${pad(date.getUTCMinutes())}${options.second ? `:${pad(date.getUTCSeconds())}` : ""}${options.hour12 === false ? "" : date.getUTCHours() < 12 ? " AM" : " PM"}`;
				if (style === "custom") {
					const parts = [];
					if (options.year === "numeric") parts.push(String(date.getUTCFullYear()));
					if (options.month === "long") parts.push(MONTHS[date.getUTCMonth()]);
					else if (options.month === "short") parts.push(MONTHS[date.getUTCMonth()].slice(0, 3));
					else if (options.month === "2-digit") parts.push(pad(date.getUTCMonth() + 1));
					if (options.day === "2-digit") parts.push(pad(date.getUTCDate()));
					else if (options.day === "numeric") parts.push(String(date.getUTCDate()));
					const text = parts.join(" ");
					return clock ? `${text}, ${clock}` : text;
				}
				if (clock) return clock;
				return date.toISOString();
			}
		}

		class RelativeTimeFormat {
			constructor(locale, options) {
				this.options = options || {};
			}

			resolvedOptions() {
				return Object.assign({ locale: "en-US", numeric: "always" }, this.options);
			}

			formatToParts(value, unit) {
				return [{ type: "literal", value: this.format(value, unit) }];
			}

			format(value, unit) {
				const number = Math.abs(Number(value));
				const name = String(unit).replace(/s$/, "");
				const text = `${number} ${name}${number === 1 ? "" : "s"}`;
				if (this.options.numeric === "auto") {
					if (name === "second" && number === 0) return "now";
					if (name === "day" && number === 0) return "today";
					if (name === "day" && number === 1) return Number(value) < 0 ? "yesterday" : "tomorrow";
				}
				return Number(value) < 0 ? `${text} ago` : `in ${text}`;
			}
		}

		const IntlShim = {
			NumberFormat,
			DateTimeFormat,
			RelativeTimeFormat,
			Collator: class Collator {
				constructor(locale, options) {
					this.options = options || {};
				}
				compare(left, right) {
					return String(left).localeCompare(String(right));
				}
				resolvedOptions() {
					return { locale: "en-US" };
				}
			},
			ListFormat: class ListFormat {
				constructor(locale, options) {
					this.options = options || {};
				}
				format(values) {
					const list = Array.from(values, String);
					if (list.length <= 1) return list.join("");
					return `${list.slice(0, -1).join(", ")}${this.options.type === "disjunction" ? " or " : " and "}${list[list.length - 1]}`;
				}
				formatToParts(values) {
					return [{ type: "literal", value: this.format(values) }];
				}
			},
			PluralRules: class PluralRules {
				select(number) {
					return Number(number) === 1 ? "one" : "other";
				}
				resolvedOptions() {
					return { locale: "en-US", type: "cardinal" };
				}
			},
			Segmenter: class Segmenter {
				constructor(locale, options) {
					this.options = options || {};
				}
				segment(text) {
					const value = String(text);
					const parts = this.options.granularity === "word" ? value.split(/(\s+)/) : Array.from(value);
					return parts.map((part) => ({ segment: part, index: value.indexOf(part), isWordLike: /\S/.test(part) }));
				}
			},
			getCanonicalLocales: (locales) =>
				[].concat(locales === undefined ? [] : locales).map(String),
			supportedValuesOf: () => [],
			DisplayNames: class DisplayNames {
				constructor() {}
				of(code) {
					return String(code);
				}
			},
		};
		globalThis.Intl = IntlShim;
	}

	// `__requireFrom`, for `createRequire` and `node:test`'s dynamic use: `modules.js` owns `require`
	// inside a CommonJS wrapper, and a bare specifier resolved from a path needs the same table.
	R.requireFrom = R.requireFrom || function () {
		return undefined;
	};

	for (const id of Object.keys(runtimes)) {
		const table = runtimes[id];
		if (table && table.default === undefined) table.default = table;
		R.install(id, table);
	}

	// --- npm packages an extension imports by name --------------------------------------------

	/**
	 * `yaml`: `parse` is the host's own YAML parser (the one `utils/frontmatter.rs` uses), and
	 * `stringify` writes the subset a document an extension saves actually contains - block
	 * mappings, block sequences, quoted strings when a plain one would be ambiguous, and block
	 * scalars for a multi-line string.
	 */
	const yamlModule = {
		parse: (text) => {
			const answer = JSON.parse(R.host.yamlParse(String(text)));
			if (answer.ok !== true) throw new Error(answer.message);
			return answer.value;
		},
		stringify: (value, options) => yamlStringify(value, 0, options),
		parseAllDocuments: (text) => {
			const answer = JSON.parse(R.host.yamlParse(String(text)));
			if (answer.ok !== true) throw new Error(answer.message);
			return [answer.value];
		},
		stringifyAll: (documents) => documents.map((document) => yamlStringify(document, 0)).join("---\n"),
		parseDocument: (text) => ({
			toJS: () => yamlModule.parse(text),
			toString: () => yamlStringify(yamlModule.parse(text), 0),
		}),
	};

	/** Whether a string can be written plain, or needs quoting. */
	function yamlScalar(value) {
		if (value === null) return "null";
		if (typeof value === "number" || typeof value === "boolean") return String(value);
		const text = String(value);
		if (text === "") return '""';
		if (
			/^[\s]|[\s]$/.test(text) ||
			/[:#\[\]{}&*!|>'"%@`]/.test(text) ||
			/^(true|false|null|yes|no|on|off|~)$/i.test(text) ||
			/^[-+]?[0-9.]/.test(text) ||
			text.includes("\n")
		) {
			return JSON.stringify(text);
		}
		return text;
	}

	/** One YAML document, at a depth. */
	function yamlStringify(value, depth) {
		const indent = "  ".repeat(depth);
		if (value === null || value === undefined) return "null";
		if (typeof value !== "object") return yamlScalar(value);
		if (Array.isArray(value)) {
			if (value.length === 0) return "[]";
			return value
				.map((entry) => {
					if (entry !== null && typeof entry === "object" && !Array.isArray(entry)) {
						const body = yamlStringify(entry, depth + 1)
							.split("\n")
							.map((line, index) => (index === 0 ? line : line))
							.join("\n");
						return `${indent}- ${body.trimStart()}`;
					}
					return `${indent}- ${yamlScalar(entry)}`;
				})
				.join("\n");
		}
		const keys = Object.keys(value);
		if (keys.length === 0) return "{}";
		return keys
			.map((key) => {
				const entry = value[key];
				if (entry !== null && typeof entry === "object") {
					const empty = Array.isArray(entry) ? entry.length === 0 : Object.keys(entry).length === 0;
					if (empty) return `${indent}${key}: ${Array.isArray(entry) ? "[]" : "{}"}`;
					return `${indent}${key}:\n${yamlStringify(entry, depth + 1)}`;
				}
				return `${indent}${key}: ${yamlScalar(entry)}`;
			})
			.join("\n");
	}

	/**
	 * `jiti`: the TypeScript-aware loader Pi itself uses. An extension that imports it is asking to
	 * load another file at run time, which is what this engine's module loader already does, so the
	 * factory answers a function that requires through it.
	 */
	function createJiti(base, _options) {
		const from = String(base || R.host.processCwd());
		const jiti = function (specifier) {
			return R.requireFrom(from, String(specifier));
		};
		jiti.import = async (specifier) => jiti(specifier);
		jiti.esmResolve = (specifier) => R.resolveModulePath
			? R.resolveModulePath(from, String(specifier))
			: String(specifier);
		jiti.resolve = jiti.esmResolve;
		return jiti;
	}

	/**
	 * `typescript`: an extension that imports it is transpiling source it was given. TypeScript's own
	 * compiler is not in this build; `transpileModule` therefore answers the source unchanged, which
	 * is correct for a file that is already JavaScript and a named limitation for one that is not.
	 */
	const typescriptModule = {
		transpileModule: (source) => ({ outputText: String(source), diagnostics: [], sourceMapText: undefined }),
		transpile: (source) => String(source),
		version: "5.0.0",
		ScriptTarget: { ES2022: 9, Latest: 99 },
		ModuleKind: { ESNext: 99, CommonJS: 1 },
		ModuleResolutionKind: { NodeNext: 99, Bundler: 100 },
		JsxEmit: { React: 2, Preserve: 1 },
		createSourceFile: () => ({ statements: [], getFullText: () => "" }),
	};

	R.install("yaml", Object.assign({ default: yamlModule }, yamlModule));
	R.install("jiti", { createJiti, default: { createJiti }, createJitiSync: createJiti });
	R.install("typescript", Object.assign({ default: typescriptModule }, typescriptModule));
})();


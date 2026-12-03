// The extension-side module system: `__require`, the built-in modules an extension imports, and the
// Node globals those modules need.
//
// Pi serves these from memory: `core/extensions/virtual-modules.ts` lists the specifiers `jiti` aliases,
// and `dpi-ai-extension-view.ts` is what `@earendil-works/pi-ai` resolves to for an extension (dpi-ai's
// compat surface plus TypeBox's `Type`, which dpi-ai's own entry point no longer re-exports). This file
// answers the same specifiers with the subset of that surface the installed extensions use, so a file
// written for Pi loads here without being edited.
//
// ## What crosses to the host
//
// Only I/O. `__host.fs`/`os`/`crypto`/`env`/`pid`/`processCwd`/`agentDir` each answer or take JSON, and
// the file system members answer an envelope - `{ ok: true, value }` or `{ ok: false, code, message }` -
// because a Node error carries a `code` an extension branches on (`err.code === "EEXIST"`, which sudo's
// temp-file retry reads) and an error thrown across the Rust boundary cannot carry one. Everything else
// here (path arithmetic, the schema builders, the file-mutation queue) is plain JavaScript over those
// answers, so the Rust side stays a set of system calls rather than a re-implementation of Node.
//
// ## What is absent, and how honestly
//
// `node:child_process` is the one module whose members cannot work: `spawn` and `execFile` need a
// subprocess event loop - a `close` event, an `error` event, a stdin stream, `kill`, `unref` - and this
// extension thread drains QuickJS's job queue and returns; it never waits on a child. The members are
// present and throw with that requirement named, which is the same rule `prelude.js` applies to the
// `api` members this build cannot honour: an extension that calls one learns why, and one that only
// imports the module loads. `setTimeout` is absent for the same reason and throws the same way.
"use strict";

(function () {
	// --- the host envelope ----------------------------------------------------------------

	/** Unwraps a file system answer, turning a failure into a Node-shaped error. */
	function answered(text) {
		const answer = JSON.parse(text);
		if (answer.ok !== true) {
			const error = new Error(answer.message);
			error.code = answer.code;
			throw error;
		}
		return answer.value;
	}

	// --- the deferred work the engine pumps ------------------------------------------------
	//
	// Two kinds, because an extension's thread has no event loop: a timer (a queue of callbacks with a
	// due time) and a queued child process (a thunk that runs it once its listeners are attached). The
	// engine calls `__pumpOnce` between QuickJS jobs, which is what makes `await`ing either settle.

	/** Scheduled callbacks, in no particular order; `__pumpOnce` finds the next due one. */
	const timers = [];
	/** Child processes queued by `spawn`, run by `__pumpOnce`. */
	const pendingChildren = [];
	let nextTimerId = 1;

	/** Schedules `callback` and answers the id `clearTimeout` takes. */
	function scheduleTimer(callback, delay, repeats) {
		const id = nextTimerId;
		nextTimerId += 1;
		timers.push({ id, due: Date.now() + delay, delay, repeats: repeats === true, callback });
		return id;
	}

	/** Removes a scheduled callback by id. */
	function clearScheduledTimer(id) {
		const index = timers.findIndex((timer) => timer.id === id);
		if (index >= 0) timers.splice(index, 1);
	}

	/** Calls one file system operation, which is answered synchronously by the host. */
	function fsCall(op, args) {
		return answered(__host.fs(op, JSON.stringify(args)));
	}

	// --- node:path ------------------------------------------------------------------------

	/** Collapses `.`, `..`, and repeated separators, which is what `path.normalize` does. */
	function collapse(input) {
		const absolute = input.startsWith("/");
		const parts = [];
		for (const segment of input.split("/")) {
			if (segment === "" || segment === ".") continue;
			if (segment === "..") {
				if (parts.length > 0 && parts[parts.length - 1] !== "..") parts.pop();
				else if (!absolute) parts.push("..");
				continue;
			}
			parts.push(segment);
		}
		const joined = parts.join("/");
		if (absolute) return `/${joined}`;
		return joined === "" ? "." : joined;
	}

	const pathModule = {
		sep: "/",
		delimiter: ":",
		join: function () {
			const parts = Array.prototype.slice
				.call(arguments)
				.filter((part) => typeof part === "string" && part !== "");
			return collapse(parts.join("/"));
		},
		resolve: function () {
			let resolved = "";
			for (const part of Array.prototype.slice.call(arguments).reverse()) {
				if (typeof part !== "string" || part === "") continue;
				resolved = resolved === "" ? part : `${part}/${resolved}`;
				if (part.startsWith("/")) break;
			}
			if (!resolved.startsWith("/")) resolved = `${__host.processCwd()}/${resolved}`;
			return collapse(resolved);
		},
		dirname: function (value) {
			const trimmed = value.replace(/\/+$/, "");
			const index = trimmed.lastIndexOf("/");
			if (index < 0) return ".";
			if (index === 0) return "/";
			return trimmed.slice(0, index);
		},
		basename: function (value, extension) {
			const trimmed = value.replace(/\/+$/, "");
			const index = trimmed.lastIndexOf("/");
			const name = index < 0 ? trimmed : trimmed.slice(index + 1);
			if (extension && name !== extension && name.endsWith(extension)) {
				return name.slice(0, name.length - extension.length);
			}
			return name;
		},
		isAbsolute: (value) => value.startsWith("/"),
		// `relative`, `extname`, `parse` and `format`: the rest of `node:path` an extension reads.
		relative: function (from, to) {
			const start = pathModule.resolve(from);
			const end = pathModule.resolve(to);
			if (start === end) return "";
			const fromParts = start.split("/").filter(Boolean);
			const toParts = end.split("/").filter(Boolean);
			let shared = 0;
			while (
				shared < fromParts.length &&
				shared < toParts.length &&
				fromParts[shared] === toParts[shared]
			) {
				shared += 1;
			}
			const up = fromParts.slice(shared).map(() => "..");
			return [...up, ...toParts.slice(shared)].join("/");
		},
		extname: function (value) {
			const name = pathModule.basename(String(value));
			const dot = name.lastIndexOf(".");
			if (dot <= 0) return "";
			return name.slice(dot);
		},
		normalize: (value) => collapse(String(value)),
		parse: function (value) {
			const text = String(value);
			const basename = pathModule.basename(text);
			const extension = pathModule.extname(text);
			return {
				root: text.startsWith("/") ? "/" : "",
				dir: pathModule.dirname(text),
				base: basename,
				ext: extension,
				name: extension ? basename.slice(0, basename.length - extension.length) : basename,
			};
		},
		format: function (value) {
			const parts = [];
			if (value.dir) parts.push(value.dir);
			if (value.base) parts.push(value.base);
			else parts.push(`${value.name || ""}${value.ext || ""}`);
			return parts.join("/").replace(/\/\//g, "/");
		},
		toNamespacedPath: (value) => String(value),
	};
	pathModule.posix = pathModule;
	pathModule.win32 = pathModule;

	// --- node:fs --------------------------------------------------------------------------

	/** `fs.Stats`, with the two questions extensions ask of it. */
	function stats(raw) {
		return {
			mtimeMs: raw.mtimeMs,
			mode: raw.mode,
			size: raw.size,
			isFile: () => raw.isFile,
			isDirectory: () => raw.isDirectory,
		};
	}

	/** `fs.Dirent`s when `withFileTypes` was asked for, and plain names otherwise. */
	function entries(raw, options) {
		if (options && options.withFileTypes) {
			return raw.map((entry) => ({
				name: entry.name,
				isDirectory: () => entry.isDirectory,
				isFile: () => !entry.isDirectory,
				isSymbolicLink: () => Boolean(entry.isSymbolicLink),
				isBlockDevice: () => false,
				isCharacterDevice: () => false,
				isFIFO: () => false,
				isSocket: () => false,
			}));
		}
		return raw.map((entry) => entry.name);
	}

	const promises = {
		readFile: (file) => Promise.resolve().then(() => fsCall("readFile", { path: file })),
		writeFile: (file, text, options) =>
			Promise.resolve().then(() =>
				fsCall("writeFile", {
					path: file,
					text,
					mode: options ? options.mode : undefined,
					exclusive: Boolean(options && options.flag === "wx"),
				}),
			),
		appendFile: (file, text) =>
			Promise.resolve().then(() => fsCall("appendFile", { path: file, text })),
		unlink: (file) => Promise.resolve().then(() => fsCall("unlink", { path: file })),
		stat: (file) => Promise.resolve().then(() => stats(fsCall("stat", { path: file }))),
		readdir: (dir, options) =>
			Promise.resolve().then(() => entries(fsCall("readdir", { path: dir }), options)),
		mkdir: (dir, options) =>
			Promise.resolve().then(() =>
				fsCall("mkdir", { path: dir, recursive: Boolean(options && options.recursive) }),
			),
		rm: (file, options) =>
			Promise.resolve().then(() =>
				fsCall("rm", {
					path: file,
					recursive: Boolean(options && options.recursive),
					force: Boolean(options && options.force),
				}),
			),
		access: (file) => Promise.resolve().then(() => fsCall("access", { path: file })),
		realpath: (file) =>
			Promise.resolve().then(() => fsCall("realpath", { path: file })),
		lstat: (file) => Promise.resolve().then(() => stats(fsCall("lstat", { path: file }))),
		chmod: (file, mode) =>
			Promise.resolve().then(() => fsCall("chmod", { path: file, mode: Number(mode) || 0o644 })),
		rename: (from, to) => Promise.resolve().then(() => fsCall("rename", { path: from, to })),
		copyFile: (from, to) => Promise.resolve().then(() => fsCall("copyFile", { path: from, to })),
		mkdtemp: (prefix) =>
			Promise.resolve().then(() => fsCall("mkdtemp", { path: "", prefix: String(prefix || "") })),
		open: (file, flags) => Promise.resolve().then(() => fileHandle(file, flags)),
		readFileBytes: (file) =>
			Promise.resolve().then(() => {
				const base64 = fsCall("readFileBytes", { path: file });
				return typeof globalThis.Buffer === "function"
					? globalThis.Buffer.from(base64, "base64")
					: base64;
			}),
	};

	/**
	 * `fs.promises.open`, as a handle over its path.
	 *
	 * The host answers one operation per call (`write`, `read`, `truncate`, `close`), so the handle
	 * holds the path and the flags and forwards; a handle that outlives its `close` throws the way
	 * Node's does rather than silently writing.
	 */
	function fileHandle(file, flags) {
		const path = String(file);
		let closed = false;
		const call = (operation, extra) => {
			if (closed) throw new Error("FileHandle is closed");
			return fsCall("open", Object.assign({ path, operation }, extra || {}));
		};
		const handle = {
			fd: -1,
			async write(data, position) {
				return call("write", { text: String(data), position });
			},
			async read(buffer, offset, length, position) {
				const answer = call("read", {
					position: position === undefined || position === null ? 0 : position,
					length: length || 0,
				});
				const bytes =
					typeof globalThis.Buffer === "function"
						? globalThis.Buffer.from(answer.base64 || "", "base64")
						: [];
				if (buffer && typeof buffer.set === "function") {
					buffer.set(Array.from(bytes).slice(0, buffer.length), offset || 0);
				}
				return { bytesRead: answer.bytesRead || 0, buffer };
			},
			async truncate(length) {
				return call("truncate", { length: Number(length) || 0 });
			},
			async sync() {
				return call("sync");
			},
			async datasync() {
				return call("datasync");
			},
			async close() {
				closed = true;
				return null;
			},
			async stat() {
				return stats(fsCall("stat", { path }));
			},
			async chmod(mode) {
				return fsCall("chmod", { path, mode: Number(mode) || 0o644 });
			},
		};
		if (flags === "w" || flags === "w+") fsCall("writeFile", { path, text: "" });
		return handle;
	}


	const fsModule = {
		promises,
		readFileSync: (file) => fsCall("readFile", { path: file }),
		readdirSync: (dir, options) => entries(fsCall("readdir", { path: dir }), options),
		statSync: (file) => stats(fsCall("stat", { path: file })),
		lstatSync: (file) => stats(fsCall("lstat", { path: file })),
		existsSync: function (file) {
			try {
				fsCall("stat", { path: file });
				return true;
			} catch {
				return false;
			}
		},
		writeFileSync: (file, text, options) =>
			fsCall("writeFile", {
				path: file,
				text: typeof text === "string" ? text : String(text),
				mode: typeof options === "number" ? options : options ? options.mode : undefined,
				exclusive: Boolean(options && (options.flag === "wx" || options.flag === "wx+")),
			}),
		appendFileSync: (file, text) => fsCall("appendFile", { path: file, text: String(text) }),
		mkdirSync: (dir, options) =>
			fsCall("mkdir", { path: dir, recursive: Boolean(options && options.recursive) }),
		rmSync: (file, options) =>
			fsCall("rm", {
				path: file,
				recursive: Boolean(options && options.recursive),
				force: Boolean(options && options.force),
			}),
		rmdirSync: (dir) => fsCall("rm", { path: dir, recursive: false, force: false }),
		unlinkSync: (file) => fsCall("unlink", { path: file }),
		realpathSync: Object.assign(
			(file) => fsCall("realpath", { path: file }),
			// `fs.realpathSync.native` is the same call in Node; an extension that names it must not
			// get `undefined`.
			{ native: (file) => fsCall("realpath", { path: file }) },
		),
		accessSync: (file) => fsCall("access", { path: file }),
		chmodSync: (file, mode) => fsCall("chmod", { path: file, mode: Number(mode) || 0o644 }),
		renameSync: (from, to) => fsCall("rename", { path: from, to }),
		copyFileSync: (from, to) => fsCall("copyFile", { path: from, to }),
		mkdtempSync: (prefix) => fsCall("mkdtemp", { path: "", prefix: String(prefix || "") }),
		symlinkSync: (target, link) => fsCall("symlink", { path: link, target: String(target) }),
		// `fs.constants`: the flags an extension passes to `open`, as numbers.
		constants: {
			F_OK: 0,
			R_OK: 4,
			W_OK: 2,
			X_OK: 1,
			COPYFILE_EXCL: 1,
			O_RDONLY: 0,
			O_WRONLY: 1,
			O_RDWR: 2,
			O_CREAT: 64,
			O_EXCL: 128,
			O_TRUNC: 512,
			O_APPEND: 1024,
		},
		// `virtual/node_extra.js` replaces this: a watch is an `EventEmitter` over a host poll thread,
		// and that file owns both. The refusal stays as what an extension would learn if the extra
		// modules ever failed to load.
		watch: unavailable(
			"node:fs.watch",
			"the watch surface is installed by virtual/node_extra.js over the host's poll thread",
		),
		watchFile: unavailable(
			"node:fs.watchFile",
			"the watchFile surface is installed by virtual/node_extra.js over the host's poll",
		),
		unwatchFile: unavailable(
			"node:fs.unwatchFile",
			"the unwatchFile surface is installed by virtual/node_extra.js over the host's poll",
		),
		createWriteStream: unavailable(
			"node:fs.createWriteStream",
			"a writable stream over a descriptor needs the host's event loop",
		),
		createReadStream: unavailable(
			"node:fs.createReadStream",
			"a readable stream over a descriptor needs the host's event loop",
		),
	};

	// --- node:os, node:crypto -------------------------------------------------------------

	const osModule = {
		homedir: () => __host.os("home"),
		tmpdir: () => __host.os("temp"),
		EOL: "\n",
		platform: () => "linux",
		arch: () => "x64",
		type: () => "Linux",
		release: () => "",
		hostname: () => "localhost",
		totalmem: () => 8 * 1024 * 1024 * 1024,
		freemem: () => 4 * 1024 * 1024 * 1024,
		cpus: () => [],
		networkInterfaces: () => ({}),
		userInfo: () => ({ username: "", homedir: __host.os("home"), shell: "/bin/sh", uid: 0, gid: 0 }),
		constants: {
			signals: {
				SIGHUP: 1,
				SIGINT: 2,
				SIGKILL: 9,
				SIGTERM: 15,
			},
			errno: {},
		},
	};

	const cryptoModule = {
		// `randomBytes` answers the Buffer Node answers; sudo names its temp file with
		// `toString("hex")`, and an extension that wants the bytes gets them.
		randomBytes: function (size) {
			const hex = answered(__host.crypto("randomHex", size));
			const bytes = ENCODINGS_HEX(hex);
			return typeof globalThis.Buffer === "function"
				? globalThis.Buffer.from(bytes)
				: { length: size, toString: () => hex };
		},
		randomUUID: () => answered(__host.crypto("uuid", 0)),
		// `createHash`/`createHmac`: a hasher the caller updates and digests. The digest is computed
		// by the host, which owns the algorithm; `update` accumulates and `digest` is the one call.
		createHash: function (algorithm) {
			let message = "";
			const hasher = {
				update(chunk, encoding) {
					message +=
						typeof chunk === "string"
							? decodeText(chunk, encoding)
							: bufferToText(chunk);
					return hasher;
				},
				digest(encoding) {
					const hex = __host.digest(String(algorithm), message, null);
					return encoding === "hex" || encoding === undefined ? hex : hexToText(hex, encoding);
				},
			};
			return hasher;
		},
		createHmac: function (algorithm, key) {
			let message = "";
			const hasher = {
				update(chunk, encoding) {
					message +=
						typeof chunk === "string"
							? decodeText(chunk, encoding)
							: bufferToText(chunk);
					return hasher;
				},
				digest(encoding) {
					const hex = __host.digest(String(algorithm), message, bufferToText(key));
					return encoding === "hex" || encoding === undefined ? hex : hexToText(hex, encoding);
				},
			};
			return hasher;
		},
		timingSafeEqual: (left, right) => {
			const a = Array.from(left);
			const b = Array.from(right);
			if (a.length !== b.length) return false;
			let difference = 0;
			for (let index = 0; index < a.length; index += 1) difference |= a[index] ^ b[index];
			return difference === 0;
		},
		getRandomValues: (array) => {
			const hex = answered(__host.crypto("randomHex", array.length));
			const bytes = ENCODINGS_HEX(hex);
			for (let index = 0; index < array.length; index += 1) array[index] = bytes[index];
			return array;
		},
		constants: { RSA_PKCS1_PADDING: 1 },
		webcrypto: undefined,
	};

	/** Bytes of a hex string, which is how the host hands randomness back. */
	function ENCODINGS_HEX(text) {
		const out = [];
		for (let index = 0; index + 1 < text.length; index += 2) {
			out.push(Number.parseInt(text.slice(index, index + 2), 16));
		}
		return out;
	}

	/** A string's bytes for a hasher's `update`, in the encoding the caller named. */
	function decodeText(text, encoding) {
		const name = String(encoding || "utf8").toLowerCase();
		if (name === "base64") return hexToText(Array.from(text, (character) => character.charCodeAt(0)).map((byte) => byte.toString(16).padStart(2, "0")).join(""), "latin1");
		if (name === "hex") return hexToText(String(text), "latin1");
		if (name === "latin1" || name === "binary") return text;
		return text;
	}

	/** A chunk's text form for a hasher's `update`. */
	function bufferToText(chunk) {
		if (chunk === undefined || chunk === null) return "";
		if (typeof chunk === "string") return chunk;
		if (chunk instanceof Uint8Array) {
			return Array.from(chunk, (byte) => String.fromCharCode(byte)).join("");
		}
		return String(chunk);
	}

	/** Hex back to text in one of the encodings `digest` accepts. */
	function hexToText(hex, encoding) {
		const bytes = ENCODINGS_HEX(hex);
		const name = String(encoding || "hex").toLowerCase();
		if (name === "hex") return hex;
		if (name === "base64") {
			return typeof globalThis.Buffer === "function"
				? globalThis.Buffer.from(bytes).toString("base64")
				: hex;
		}
		return bytes.map((byte) => String.fromCharCode(byte)).join("");
	}


	// --- node:child_process ---------------------------------------------------------------
	//
	// An extension runs on its own thread with no event loop, so a child is run to completion by the
	// host and its output is delivered between QuickJS jobs - which is why `spawn` does not run the
	// process here: a listener attached after the call must still see `data` and `close`. `__pumpOnce`
	// (installed below) does that, and the engine calls it while a handler awaits.

	/** A member that is real in the API but cannot work in this build. */
	function unavailable(member, reason) {
		const fn = function () {
			throw new Error(`${member} is not available in this build: ${reason}`);
		};
		Object.defineProperty(fn, "name", { value: member.slice(member.lastIndexOf(".") + 1) });
		return fn;
	}

	/** One host call: the whole child, run to completion. */
	function runProcess(command, args, stdinText) {
		const raw = __host.runProcess(
			command,
			JSON.stringify(args || []),
			stdinText === undefined || stdinText === null ? null : String(stdinText),
		);
		return JSON.parse(raw);
	}

	/** A minimal `EventEmitter`: `on`/`once`/`off`/`emit`/`listenerCount`. */
	function emitter() {
		const listeners = new Map();
		const api = {
			on(event, callback) {
				const list = listeners.get(event) || [];
				list.push(callback);
				listeners.set(event, list);
				return api;
			},
			once(event, callback) {
				const wrapper = (...args) => {
					api.off(event, wrapper);
					callback(...args);
				};
				return api.on(event, wrapper);
			},
			off(event, callback) {
				const list = listeners.get(event) || [];
				const index = list.indexOf(callback);
				if (index >= 0) list.splice(index, 1);
				return api;
			},
			removeListener(event, callback) {
				return api.off(event, callback);
			},
			emit(event, ...args) {
				for (const callback of (listeners.get(event) || []).slice()) callback(...args);
				return true;
			},
			listenerCount(event) {
				return (listeners.get(event) || []).length;
			},
		};
		return api;
	}

	/**
	 * `child_process.spawn`: a real asynchronous child.
	 *
	 * The process starts in the host and its stdio arrives as events the pump drains, so a long-lived
	 * child - an MCP server, a watcher, a REPL - keeps running while the extension's handler returns.
	 * `execFile`/`exec`/`*Sync` are the blocking shapes and go through the host's one-shot call.
	 */
	function spawnChild(command, args, options) {
		let argv = args;
		let settings = options;
		if (argv && !Array.isArray(argv)) {
			settings = argv;
			argv = [];
		}
		settings = settings || {};
		const child = emitter();
		const stdin = emitter();
		child.stdin = stdin;
		child.stdout = emitter();
		child.stderr = emitter();
		child.pid = -1;
		child.killed = false;
		child.exitCode = null;
		child.signalCode = null;
		const answer = answered(__host.spawn(String(command), JSON.stringify(argv || []), settings.cwd || null));
		const id = Number(answer);
		child.pid = id;
		child._id = id;
		stdin.write = (chunk) => {
			__host.childWrite(id, String(chunk));
			return true;
		};
		stdin.end = (chunk) => {
			if (chunk !== undefined && chunk !== null) __host.childWrite(id, String(chunk));
			__host.childEnd(id);
		};
		child.kill = (signal) => {
			child.killed = __host.childKill(id);
			child.signalCode = signal === undefined ? "SIGTERM" : String(signal);
			return child.killed;
		};
		// `ref`/`unref` are about the event loop's liveness, which this pump does not model.
		child.ref = () => child;
		child.unref = () => child;
		liveChildren.set(id, child);
		return child;
	}

	/** Children whose events the pump still delivers. */
	const liveChildren = new Map();

	/** Delivers whatever the host has queued for the live children. */
	function drainChildEvents() {
		if (liveChildren.size === 0) return false;
		const events = JSON.parse(__host.childEvents());
		if (!Array.isArray(events) || events.length === 0) return false;
		for (const event of events) {
			const child = liveChildren.get(Number(event.id));
			if (!child) continue;
			if (event.kind === "stdout") child.stdout.emit("data", event.data);
			else if (event.kind === "stderr") child.stderr.emit("data", event.data);
			else if (event.kind === "exit") {
				child.exitCode = event.data === "null" ? null : Number(event.data);
				child.emit("exit", child.exitCode, null);
			} else if (event.kind === "close") {
				child.emit("close", child.exitCode, null);
				liveChildren.delete(Number(event.id));
			}
		}
		return true;
	}

	/** `child_process.execFile`: the callback is scheduled, so it runs asynchronously like Node's. */
	function execFileChild(file, args, options, callback) {
		if (typeof args === "function") {
			callback = args;
			args = [];
			options = {};
		} else if (args && !Array.isArray(args) && typeof args === "object") {
			callback = options;
			options = args;
			args = [];
		}
		const argv = args || [];
		const result = runProcess(file, argv, null);
		const stdout = result.stdout || "";
		const stderr = result.stderr || "";
		let failure = null;
		if (result.error) {
			failure = new Error(result.message);
			failure.code = result.error;
			failure.stdout = stdout;
			failure.stderr = stderr;
		} else if (result.status !== 0) {
			failure = new Error(`Command failed: ${[file, ...argv].join(" ")}\n${stderr}`);
			failure.code = result.status;
			failure.signal = result.signal ?? null;
			failure.stdout = stdout;
			failure.stderr = stderr;
		}
		if (typeof callback === "function") {
			scheduleTimer(() => callback(failure, stdout, stderr), 0);
			return { stdout, stderr, pid: -1 };
		}
		// `util.promisify(execFile)` reads `.then`, so the promise form is the same call.
		return {
			then(resolve, reject) {
				failure ? reject(failure) : resolve({ stdout, stderr });
			},
			catch(handler) {
				if (failure) handler(failure);
			},
		};
	}

	/** The shell form of a command, which `exec`/`execSync` take: `sh -c <line>`. */
	function shellArguments(command) {
		return ["-c", String(command)];
	}

	/** `child_process.execSync`: runs the line through `sh`, answers stdout, throws on a non-zero exit. */
	function execSyncChild(command, options) {
		const settings = options || {};
		const result = runProcess("/bin/sh", shellArguments(command), settings.input ?? null);
		const stdout = result.stdout || "";
		if (result.error || result.status !== 0) {
			const error = new Error(
				result.error
					? result.message
					: `Command failed: ${command}\n${result.stderr || ""}`,
			);
			error.status = result.status;
			error.stdout = stdout;
			error.stderr = result.stderr || "";
			error.pid = -1;
			throw error;
		}
		return settings.encoding === "buffer" ? toBuffer(stdout) : stdout;
	}

	/** `child_process.spawnSync`: the same run, reported in the result object Node answers. */
	function spawnSyncChild(command, args, options) {
		let argv = args;
		let settings = options;
		if (argv && !Array.isArray(argv)) {
			settings = argv;
			argv = [];
		}
		settings = settings || {};
		const result = runProcess(command, argv || [], settings.input ?? null);
		const stdout = result.stdout || "";
		const stderr = result.stderr || "";
		let error = null;
		if (result.error) {
			error = new Error(result.message);
			error.code = result.error;
		} else if (result.status !== 0) {
			error = new Error(`Command failed: ${command} ${(argv || []).join(" ")}\n${stderr}`);
			error.status = result.status;
		}
		return {
			pid: -1,
			output: [null, stdout, stderr],
			stdout,
			stderr,
			status: result.error ? null : result.status,
			signal: result.signal ?? null,
			error,
		};
	}

	/** `child_process.execFileSync`: like `execFile`, but synchronous and throwing. */
	function execFileSyncChild(file, args, options) {
		let argv = args;
		let settings = options;
		if (argv && !Array.isArray(argv)) {
			settings = argv;
			argv = [];
		}
		settings = settings || {};
		const result = runProcess(file, argv || [], settings.input ?? null);
		if (result.error || result.status !== 0) {
			const error = new Error(
				result.error
					? result.message
					: `Command failed: ${[file, ...(argv || [])].join(" ")}\n${result.stderr || ""}`,
			);
			error.status = result.status;
			error.stdout = result.stdout || "";
			error.stderr = result.stderr || "";
			throw error;
		}
		return settings.encoding === "buffer" ? toBuffer(result.stdout || "") : result.stdout || "";
	}

	/** A string as a Buffer, for the `encoding: "buffer"` form. */
	function toBuffer(text) {
		return typeof globalThis.Buffer === "function"
			? globalThis.Buffer.from(String(text))
			: String(text);
	}

	const childProcessModule = {
		spawn: spawnChild,
		execFile: execFileChild,
		execFileSync: execFileSyncChild,
		spawnSync: spawnSyncChild,
		execSync: execSyncChild,
		exec: function (command, options, callback) {
			if (typeof options === "function") {
				callback = options;
				options = {};
			}
			const settings = options || {};
			const result = runProcess("/bin/sh", shellArguments(command), settings.input ?? null);
			const stdout = result.stdout || "";
			const stderr = result.stderr || "";
			let failure = null;
			if (result.error) {
				failure = new Error(result.message);
				failure.code = result.error;
			} else if (result.status !== 0) {
				failure = new Error(`Command failed: ${command}\n${stderr}`);
				failure.code = result.status;
			}
			if (failure) {
				failure.stdout = stdout;
				failure.stderr = stderr;
			}
			if (typeof callback === "function") {
				scheduleTimer(() => callback(failure, stdout, stderr), 0);
			}
			return { stdout, stderr, pid: -1 };
		},
	};

	// --- @earendil-works/pi-ai ------------------------------------------------------------

	/**
	 * TypeBox's `Type`, in the part extensions use to declare a tool's parameters.
	 *
	 * A schema is the JSON Schema TypeBox produces, because that is what a tool definition's
	 * `parameters` is: `typebox`'s builders return a schema with JSON Schema keywords, so the object
	 * these build is the object `JSON.stringify` would write.
	 */
	const OPTIONAL = Symbol("typebox.optional");

	/** A schema whose only member is its `type`, with the builder's options merged in. */
	function primitive(kind) {
		return function (options) {
			return Object.assign({ type: kind }, options || {});
		};
	}

	const Type = {
		String: primitive("string"),
		Number: primitive("number"),
		Integer: primitive("integer"),
		Boolean: primitive("boolean"),
		Array: (items, options) => Object.assign({ type: "array", items }, options || {}),
		Union: (members, options) => Object.assign({ anyOf: members }, options || {}),
		Literal: function (value) {
			let kind = "string";
			if (typeof value === "number") kind = Number.isInteger(value) ? "integer" : "number";
			else if (typeof value === "boolean") kind = "boolean";
			return { type: kind, const: value };
		},
		Object: function (properties) {
			const required = [];
			const fields = {};
			for (const name of Object.keys(properties)) {
				fields[name] = properties[name];
				if (properties[name][OPTIONAL] !== true) required.push(name);
			}
			const schema = { type: "object" };
			if (required.length > 0) schema.required = required;
			schema.properties = fields;
			return schema;
		},
		Optional: function (schema) {
			const optional = Object.assign({}, schema);
			Object.defineProperty(optional, OPTIONAL, { value: true, enumerable: false });
			return optional;
		},
	};

	// dpi-ai's own entry point does not export `Type`; the coding agent's extension view does, which is
	// what this answers. The rest of that view is the provider surface, which no extension here reads.
	const piAiModule = { Type };

	// --- @earendil-works/pi-coding-agent --------------------------------------------------

	/** Per-file mutation queues, `utils/file-mutation-queue.ts`'s concept without the realpath key. */
	const fileQueues = new Map();

	const piCodingAgentModule = {
		// `defineTool` is the identity function: it exists to infer the definition's parameters.
		defineTool: (definition) => definition,
		getAgentDir: () => __host.agentDir(),
		withFileMutationQueue: function (file, fn) {
			const previous = fileQueues.get(file) || Promise.resolve();
			const run = previous.then(() => fn(), () => fn());
			const tail = run.then(
				() => {},
				() => {},
			);
			fileQueues.set(file, tail);
			tail.then(() => {
				if (fileQueues.get(file) === tail) fileQueues.delete(file);
			});
			return run;
		},
	};

	// --- the registry ---------------------------------------------------------------------

	const BUILTINS = {
		path: pathModule,
		os: osModule,
		fs: fsModule,
		"fs/promises": promises,
		crypto: cryptoModule,
		child_process: childProcessModule,
		"dpi-ai": piAiModule,
		"dpi-coding-agent": piCodingAgentModule,
	};

	// The surface the additional virtual modules are written against. They live in their own files
	// (`extensions/js/virtual/*.js`), are evaluated after this one, and register themselves through
	// `install`, so each is one file instead of one more section of this one. Everything they need
	// from the host crosses through here: the same envelopes, the same timers, the same process
	// runner, so a module in `virtual/` cannot invent a second I/O path.
	globalThis.__dpiRuntime = {
		host: __host,
		answered,
		fsCall,
		stats,
		entries,
		scheduleTimer,
		clearScheduledTimer,
		spawnChild,
		runProcess,
		unavailable,
		path: pathModule,
		os: osModule,
		fs: fsModule,
		promises,
		crypto: cryptoModule,
		childProcess: childProcessModule,
		Type,
		// `node:module`'s `createRequire` resolves a bare specifier the same way the CommonJS
		// wrapper does; both go through the host's `moduleSource`.
		requireFrom,
		// A CommonJS file the ES module loader was handed: evaluated once, under its own path, so a
		// `require` of it and an `import` of it are the same instance.
		commonJs: function (path, source) {
			const cached = loaded[path];
			if (cached) return cached.exports;
			return evaluate(path, source);
		},
		install: function (id, module) {
			BUILTINS[id] = module;
			return module;
		},
	};


	/** Loaded file modules, keyed by resolved path: a module is evaluated once, as Node caches it. */
	const loaded = Object.create(null);

	// The same table, by its `modules/` id, for the ES module path: the Rust loader wraps each entry
	// as a module whose named exports are this object's keys, so `import { join } from "node:path"`
	// and `require("node:path").join` are the same function.
	globalThis.__dpiModules = BUILTINS;

	/** Wraps a module's CommonJS body, so its `const`s stay out of the context's global scope. */
	function evaluate(path, source) {
		const module = { exports: {} };
		loaded[path] = module;
		// `require` and `__require` are the same function: a CommonJS extension writes `require(...)`,
		// and Pi's own wrapper exposes the specifier under both names.
		const wrapper = new Function(
			"module",
			"exports",
			"require",
			"__require",
			"__filename",
			"__dirname",
			source,
		);
		const from = (specifier) => requireFrom(path, specifier);
		wrapper(
			module,
			module.exports,
			from,
			from,
			path,
			pathModule.dirname(path),
		);
		return module.exports;
	}

	/**
	 * The module `specifier` names, resolved against `from`.
	 *
	 * The host answers what the specifier means - a built-in id, or a file read and transformed - and
	 * this decides whether it has been loaded already. A refusal is thrown with the host's message,
	 * which names the specifier and what this build serves.
	 */
	function requireFrom(from, specifier) {
		const resolved = answered(__host.moduleSource(from, specifier));
		if (resolved.kind === "builtin") {
			const module = BUILTINS[resolved.id];
			if (!module) throw new Error(`this build has no module for \`${specifier}\``);
			return module;
		}
		const cached = loaded[resolved.path];
		if (cached) return cached.exports;
		return evaluate(resolved.path, resolved.source);
	}

	/** The entry point: the extension's own file, whose default export is its factory. */
	globalThis.__runModule = function (path, source) {
		return evaluate(path, source);
	};

	// --- the Node globals those modules read ---------------------------------------------

	/**
	 * The text of one `write` chunk, which Node accepts as a string or a buffer.
	 *
	 * A chunk that is neither is `String()`-ed, which is what a stream does with a value it cannot
	 * encode rather than throwing in the middle of an extension's handler.
	 */
	function chunkText(chunk) {
		if (typeof chunk === "string") return chunk;
		if (chunk !== null && typeof chunk === "object" && typeof chunk.toString === "function") {
			return chunk.toString();
		}
		return String(chunk);
	}

	/**
	 * One `process.stdout`/`process.stderr` stream.
	 *
	 * The interactive mode owns the alternate screen: a line written straight to the terminal lands
	 * on top of a frame the renderer believes is already correct, so it repaints nothing and the
	 * damage - including whichever composer rows it covered - stays. The host appends these writes to
	 * the debug log instead, which is where an extension's diagnostics are read, and nothing here can
	 * reach the painter. `columns`/`rows` stay the published width and height a renderer sizes its
	 * text with.
	 */
	function diagnosticStream(name) {
		return {
			columns: 80,
			rows: 24,
			isTTY: false,
			write(chunk, encoding, callback) {
				const done = typeof encoding === "function" ? encoding : callback;
				__host.log(name, chunkText(chunk));
				if (typeof done === "function") done();
				return true;
			},
			end(chunk, encoding, callback) {
				if (chunk !== undefined && typeof chunk !== "function") this.write(chunk, encoding);
				const done = typeof chunk === "function" ? chunk : callback;
				if (typeof done === "function") done();
			},
		};
	}

	globalThis.process = {
		pid: __host.pid(),
		env: JSON.parse(__host.env()),
		cwd: () => __host.processCwd(),
		stdout: diagnosticStream("stdout"),
		stderr: diagnosticStream("stderr"),
		stdin: { isTTY: false },
	};

	// --- timers and the pump ---------------------------------------------------------------
	//
	// `setTimeout` is a queue, not a thread: the engine calls `__pumpOnce` between QuickJS jobs, so an
	// `await new Promise((resolve) => setTimeout(resolve, ms))` settles instead of hanging. That is what
	// `wait.js` polls with and what `sudo.js` times its `sudo -S -v` probe with.

	globalThis.setTimeout = function (callback, delay, ...args) {
		return scheduleTimer(() => callback(...args), Math.max(0, Number(delay) || 0));
	};
	globalThis.setInterval = function (callback, delay, ...args) {
		return scheduleTimer(() => callback(...args), Math.max(1, Number(delay) || 1), true);
	};
	globalThis.clearTimeout = function (id) {
		clearScheduledTimer(id);
	};
	globalThis.clearInterval = globalThis.clearTimeout;

	/**
	 * The longest a settle waits for a one-shot timer.
	 *
	 * A handler that awaits `setTimeout(..., ms)` is waiting on the pump, so the pump waits for it -
	 * but only this long. Beyond it the timer is background work (a maintenance tick, a poll of a
	 * remote service) rather than something the running handler is blocked on, and waiting would make
	 * every event pay that delay. The value is above the second-long poll a `wait`-style tool uses and
	 * below the multi-second maintenance ticks extensions arm at session start.
	 */
	const MAX_TIMER_WAIT_MS = 2_000;

	/**
	 * Runs one unit of deferred work: a queued child, a due timer, or a wait for the next one-shot.
	 *
	 * A repeating timer is background work, not something a handler awaits: an extension that arms
	 * `setInterval(reconcile, 30_000)` and returns must not keep the turn open for 30 seconds. So a
	 * repeat timer fires only when it is already due, and its firing alone does not extend the settle
	 * loop; a one-shot timer does, because `await new Promise((resolve) => setTimeout(resolve, ms))`
	 * is how an extension waits. A one-shot further away than [`MAX_TIMER_WAIT_MS`] is left pending:
	 * nothing in a turn waits that long.
	 */
	/**
	 * Pumps the live children, and answers whether one produced something.
	 *
	 * A child that is alive and quiet is ambiguous: it may be about to exit (a CLI printing its last
	 * line) or it may be a server that will not speak again (an MCP server). So a silent child gets a
	 * bounded budget - about a quarter second - of polling, and after that the settle stops waiting:
	 * a background server must not hold the turn open, and a finishing command has its `close` well
	 * inside that window.
	 */
	let silentChildPumps = 0;
	function pumpChildren() {
		if (liveChildren.size === 0) {
			silentChildPumps = 0;
			return false;
		}
		if (drainChildEvents()) {
			silentChildPumps = 0;
			return true;
		}
		if (silentChildPumps >= 25) return false;
		silentChildPumps += 1;
		__host.sleep(10);
		if (drainChildEvents()) {
			silentChildPumps = 0;
			return true;
		}
		return true;
	}

	/**
	 * Pumps the live watchers, and answers whether one produced an event.
	 *
	 * A watch is `virtual/node_extra.js`'s `fs.watch`: the host's poll thread queues what it saw and
	 * this drains it, which is the same shape as a child's stdio. The drain is looked up through
	 * `__dpiRuntime` because that file owns the watcher table and this one owns the pump.
	 */
	function pumpWatches() {
		const drain = __dpiRuntime.watchDrain;
		return typeof drain === "function" ? drain() === true : false;
	}

	/**
	 * Polls the host-fed assistant-message streams, and answers whether one is still waiting.
	 *
	 * `virtual/dpi_ai.js` owns the streams - it created them for `__host.aiStreamStart` - and this
	 * file owns the pump, so the poll is reached through `__dpiRuntime` for the same reason the watch
	 * drain is. This is what makes an extension-provided provider stream incrementally: the adapter
	 * produces on the host's thread, and each pump round delivers what is ready to the extension's
	 * own `AssistantMessageEventStream`.
	 */
	function pumpHostStreams(wait) {
		const pump = __dpiRuntime.pumpHostStreams;
		return typeof pump === "function" ? pump(wait) === true : false;
	}

	/// Whether a child process is still alive: the settle loop waits on this rather than concluding a
/// handler awaits something nothing settles. A child's output arrives on this thread's pump, and on a
/// loaded machine the event may simply not be there yet when the pump looks, which used to fail a
/// handler that awaits a process (`sudo -S -v` under a busy cargo build).
globalThis.__pumpHasLiveChildren = function () {
		return liveChildren.size > 0;
	};

globalThis.__pumpOnce = function () {
		if (pendingChildren.length > 0) {
			const run = pendingChildren.shift();
			run();
			return true;
		}
		if (pumpChildren()) return true;
		if (pumpWatches()) return true;
		if (pumpHostStreams()) return true;
		if (timers.length === 0) return false;
		const now = Date.now();
		// A repeat timer is background work: it fires when it is due, but its firing does not keep the
		// settle loop alive. An extension that arms `setInterval(reconcile, 1000)` and returns would
		// otherwise hold every turn open for as long as it runs.
		for (const timer of timers.slice()) {
			if (!timer.repeats || timer.due > now) continue;
			timer.due = now + timer.delay;
			timer.callback();
		}
		// A one-shot timer *is* something a handler awaits, so it settles: the due ones now, then the
		// nearest one that is near enough to be a real wait rather than a stray schedule.
		let fired = false;
		for (const timer of timers.slice()) {
			if (timer.repeats || timer.due > now) continue;
			clearScheduledTimer(timer.id);
			timer.callback();
			fired = true;
		}
		if (fired) return true;
		const upcoming = timers.filter((timer) => !timer.repeats);
		if (upcoming.length > 0) {
			let next = upcoming[0];
			for (const timer of upcoming) if (timer.due < next.due) next = timer;
			const wait = next.due - Date.now();
			if (wait <= MAX_TIMER_WAIT_MS) {
				// The wait is sliced so a watch event queued while the handler sleeps is delivered
				// before the timer fires: a handler that awaits a delay is exactly when a watcher's
				// events can be drained, and sleeping the whole wait would hold them back.
				let remaining = wait;
				while (remaining > 0) {
					const slice = Math.min(remaining, 25);
					__host.sleep(slice);
					remaining -= slice;
					if (pumpWatches()) return true;
					if (pumpHostStreams()) return true;
				}
				clearScheduledTimer(next.id);
				next.callback();
				return true;
			}
		}
		return false;
	};

	/**
	 * One pump round for the engine's idle loop, answering whether anything ran.
	 *
	 * The difference from [`__pumpOnce`] is what it *does not* do: it never sleeps for a distant
	 * timer. The engine calls this when no request is in flight, so a background watch event or timer
	 * can be delivered without waiting for the next dispatch - `pi-subagents`' background result
	 * delivery is a `fs.watch` plus a timer, and an idle VM would otherwise hold its events until the
	 * user sent another message.
	 */
	globalThis.__pumpIdle = function () {
		if (pendingChildren.length > 0) {
			const run = pendingChildren.shift();
			run();
			return true;
		}
		// The idle round never sleeps for a silent child or a distant timer: the request loop calls
		// it every 50ms, and a 10ms sleep per round would be a permanent CPU cost for any extension
		// with a long-lived child (an MCP server).
		if (drainChildEvents()) return true;
		if (pumpWatches()) return true;
		if (pumpHostStreams(false)) return true;
		const now = Date.now();
		let fired = false;
		for (const timer of timers.slice()) {
			if (timer.due > now) continue;
			if (timer.repeats) {
				timer.due = now + timer.delay;
				timer.callback();
			} else {
				clearScheduledTimer(timer.id);
				timer.callback();
			}
			fired = true;
		}
		return fired;
	};

	/** Whether anything is deferred, so the engine can stop pumping. */
	globalThis.__hasPendingWork = function () {
		return timers.length > 0 || pendingChildren.length > 0;
	};
})();

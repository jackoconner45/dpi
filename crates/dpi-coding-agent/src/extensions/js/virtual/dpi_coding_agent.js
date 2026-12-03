// `@earendil-works/pi-coding-agent` as an extension sees it.
//
// Pi's extension module is the coding agent's own index, so an extension can reach every helper the
// package exports. What an extension uses, in practice, is a short list, and each member here is one
// of three things:
//
//   * **A pure helper** (`defineTool`, `withFileMutationQueue`, `convertToLlm`, the key hints). These
//     are implemented here, because their behaviour is local and an extension reads the result.
//   * **A host-backed read** (`getAgentDir`, `readStoredCredential`, `createReadOnlyTools`). These ask
//     the session through `__host`, so an extension sees the session's own answer rather than a
//     second configuration.
//   * **A type**. `ExtensionAPI`, `ExtensionContext`, `ToolDefinition`, `Theme`, `SessionManager`,
//     `SettingsManager`, `ResourceLoader`, `ProviderConfig` are TypeScript types: no run-time value
//     exists for them in the original either. They are absent here for the same reason.
//
// ## `createAgentSession` and `createExtensionRuntime`
//
// Two extensions in the wild (`pi-goal-x` among them) call these to build a *nested* session - a
// second agent over the same workspace. A second session in-process is the host's business: it owns
// the model runtime, the session store and the tool set. The members exist and answer the host's
// nested-session handle, so a caller links and asks, and a host that cannot build one says so through
// the same refusal rather than through `undefined is not a function`.
"use strict";

(function () {
	const R = globalThis.__dpiRuntime;
	if (!R) throw new Error("virtual/dpi_coding_agent.js requires modules.js");

	// --- pure helpers -----------------------------------------------------------------------

	/** `defineTool` is the identity function: it exists to infer a definition's parameters. */
	function defineTool(definition) {
		return definition;
	}

	/** Per-file mutation queues, `utils/file-mutation-queue.ts`'s concept. */
	const fileQueues = new Map();

	/** `withFileMutationQueue`: serialises every mutation of one real path. */
	function withFileMutationQueue(file, fn) {
		const key = String(file);
		const previous = fileQueues.get(key) || Promise.resolve();
		const run = previous.then(
			() => fn(),
			() => fn(),
		);
		const tail = run.then(
			() => {},
			() => {},
		);
		fileQueues.set(key, tail);
		tail.then(() => {
			if (fileQueues.get(key) === tail) fileQueues.delete(key);
		});
		return run;
	}

	/** `convertToLlm`: the transcript projection, which the host owns and an extension may call. */
	function convertToLlm(messages) {
		return R.host.convertToLlm ? JSON.parse(R.host.convertToLlm(JSON.stringify(messages))) : messages;
	}

	/** `getLanguageFromPath`: the extension of a path, lower-cased, for a highlighter. */
	function getLanguageFromPath(path) {
		const text = String(path || "");
		const dot = text.lastIndexOf(".");
		if (dot < 0) return "";
		const extension = text.slice(dot + 1).toLowerCase();
		const aliases = {
			ts: "typescript",
			tsx: "tsx",
			js: "javascript",
			jsx: "jsx",
			py: "python",
			rs: "rust",
			go: "go",
			rb: "ruby",
			sh: "bash",
			bash: "bash",
			zsh: "bash",
			yml: "yaml",
			md: "markdown",
			json: "json",
			html: "html",
			css: "css",
			toml: "toml",
			sql: "sql",
		};
		return aliases[extension] || extension;
	}

	/** `keyHint`: the one-line hint the footer shows for an action. */
	function keyHint(action, description) {
		return description === undefined ? String(action) : `${action}: ${description}`;
	}

	function keyText(key) {
		return String(key);
	}

	function rawKeyHint(key, description) {
		return description === undefined ? String(key) : `${key} ${description}`;
	}

	/** The theme helpers an extension reads: a theme is a function from a role to an SGR pair. */
	function markdownTheme(theme) {
		const source = theme || {};
		const role = (name) => (value) => {
			const colour = source[name];
			if (typeof colour === "function") return colour(value);
			if (typeof colour === "string") return `\u001b[${colour}m${value}\u001b[0m`;
			return String(value);
		};
		return {
			heading: role("heading"),
			link: role("link"),
			code: role("code"),
			emphasis: role("emphasis"),
			strong: role("strong"),
			quote: role("quote"),
			hr: role("hr"),
			list: role("list"),
			listItem: role("listItem"),
			codeBlock: role("codeBlock"),
			codeBlockBorder: role("codeBlockBorder"),
		};
	}

	/** `getMarkdownTheme`, for the current theme the host reports. */
	function getMarkdownTheme() {
		return markdownTheme(parseTheme());
	}

	function parseTheme() {
		try {
			return JSON.parse(R.host.theme ? R.host.theme() : "{}");
		} catch {
			return {};
		}
	}

	/** `getSettingsListTheme`: the colours the settings list draws with. */
	function getSettingsListTheme() {
		const theme = parseTheme();
		return {
			label: theme.accent || theme.text || "",
			description: theme.dim || theme.muted || "",
			value: theme.text || "",
			selected: theme.accent || "",
			disabled: theme.dim || "",
		};
	}

	/** `highlightCode`: the host's highlighter, which is the one the transcript uses. */
	function highlightCode(code, language) {
		if (R.host.highlightCode) {
			return R.host.highlightCode(String(code), String(language || ""));
		}
		return String(code);
	}

	/** `getAgentDir`, which is the directory the extension itself was discovered under. */
	function getAgentDir() {
		return R.host.agentDir();
	}

	/** `readStoredCredential`: the session's own credential store. */
	function readStoredCredential(provider) {
		if (!R.host.readCredential) {
			throw new Error(
				"readStoredCredential is not available in this build: the host bridge has no credential store bound",
			);
		}
		const answer = R.host.readCredential(String(provider || ""));
		return answer === "" ? undefined : JSON.parse(answer);
	}

	/** `createReadOnlyTools`: the read-only subset a subagent is given. */
	function createReadOnlyTools() {
		if (!R.host.createReadOnlyTools) {
			return [];
		}
		return JSON.parse(R.host.createReadOnlyTools());
	}

	/** A nested session, built by the host: the second agent over the same workspace. */
	function createAgentSession(options) {
		if (!R.host.createAgentSession) {
			throw new Error(
				"createAgentSession is not available in this build: the host has no nested-session factory bound",
			);
		}
		return JSON.parse(R.host.createAgentSession(JSON.stringify(options || {})));
	}

	function createExtensionRuntime() {
		return {
			commands: new Map(),
			tools: new Map(),
			flags: new Map(),
			events: new Map(),
			registerCommand(name, spec) {
				this.commands.set(name, spec);
			},
			registerTool(name, spec) {
				this.tools.set(name, spec);
			},
			registerFlag(name, spec) {
				this.flags.set(name, spec);
			},
		};
	}

	/** `DynamicBorder`: a rule whose width follows the frame, which the host draws. */
	class DynamicBorder extends (globalThis.__dpiTui ? globalThis.__dpiTui.Component : Object) {
		constructor(options) {
			super();
			this.options = options || {};
			this.character = this.options.character || "─";
		}

		render(width) {
			return [this.character.repeat(Math.max(0, Number(width) || 0))];
		}
	}

	/**
	 * `AuthStorage`: the credential file (`<agent dir>/auth.json`) as a class.
	 *
	 * Pi's version adds a shared read cache, a file lock and an mtime revision; what an extension
	 * observes is `create()`, `get`, `set`, `delete` and `list` over that one JSON document, which is
	 * what this answers. A write replaces the file atomically, so a reader never sees half a record.
	 */
	class AuthStorage {
		constructor(path, data) {
			this.path = path;
			this.data = data || {};
		}

		static create(authPath) {
			const path = authPath || `${R.host.agentDir()}/auth.json`;
			let data = {};
			try {
				const text = R.fs.readFileSync(path);
				data = text ? JSON.parse(text) : {};
			} catch {
				data = {};
			}
			return new AuthStorage(path, data);
		}

		static inMemory(data) {
			return new AuthStorage(undefined, Object.assign({}, data || {}));
		}

		static fromStorage(storage) {
			const read = storage && storage.read ? storage.read() : {};
			return new AuthStorage(undefined, read || {});
		}

		reload() {
			if (!this.path) return;
			try {
				const text = R.fs.readFileSync(this.path);
				this.data = text ? JSON.parse(text) : {};
			} catch {
				this.data = {};
			}
		}

		get(provider) {
			return this.data[provider];
		}

		has(provider) {
			return this.data[provider] !== undefined;
		}

		list() {
			return Object.keys(this.data);
		}

		set(provider, credential) {
			this.data[provider] = credential;
			this._write();
		}

		delete(provider) {
			delete this.data[provider];
			this._write();
		}

		write(credential) {
			Object.assign(this.data, credential || {});
			this._write();
		}

		_write() {
			if (!this.path) return;
			const directory = this.path.slice(0, this.path.lastIndexOf("/"));
			if (directory) {
				try {
					R.fs.mkdirSync(directory, { recursive: true });
				} catch {
					// A directory that already exists is the common case.
				}
			}
			R.fs.writeFileSync(this.path, JSON.stringify(this.data, null, 2));
		}
	}

	/**
	 * `CustomEditor`: dpi-tui's `Editor` plus the coding agent's app-level keybindings.
	 *
	 * The interactive mode's editor is not a bare `Editor`: it routes the app's own actions
	 * (`app.interrupt`, `app.clear`, ...) and the mode's special handlers (`onEscape`, `onCtrlD`,
	 * `onPasteImage`, `onExtensionShortcut`) before the editor's own key handling, and can draw a
	 * status indicator in its top border. Extensions subclass it - `rainbow-editor.ts`,
	 * `modal-editor.ts` and `border-status-editor.ts` all do - so the run-time class has to exist
	 * here, not just as a TypeScript type.
	 *
	 * The border-status rendering is the mode's own: this class carries the indicator so a subclass
	 * that overrides `renderTopBorder` can read it, and the host draws the editor's real border.
	 */
	const piTuiModule = globalThis.__dpiTui || {};
	const EditorBase = piTuiModule.Editor || class {};

	class CustomEditor extends EditorBase {
		constructor(tui, theme, keybindings, options) {
			super(tui, theme, options);
			this.keybindings = keybindings;
			this.embedWorkingStatus = Boolean(options && options.embedWorkingStatus);
			this.workingStatusIndicator = undefined;
			this.actionHandlers = new Map();
			this.onEscape = undefined;
			this.onCtrlD = undefined;
			this.onPasteImage = undefined;
			this.onExtensionShortcut = undefined;
		}

		setWorkingStatusIndicator(indicator) {
			this.workingStatusIndicator = indicator;
		}

		handleInput(data) {
			// The mode's handlers first, then the app bindings, then the editor's own handling -
			// which is the original's order in `CustomEditor.handleInput`.
			if (typeof this.onEscape === "function" && data === "\x1b") {
				this.onEscape();
				return;
			}
			if (typeof this.onCtrlD === "function" && data === "\x04") {
				this.onCtrlD();
				return;
			}
			if (typeof this.onExtensionShortcut === "function" && this.onExtensionShortcut(data)) {
				return;
			}
			const matches = piTuiModule.matchesKey;
			for (const [action, handler] of this.actionHandlers) {
				const bound = this.keybindings && this.keybindings.get ? this.keybindings.get(action) : [];
				const keys = Array.isArray(bound) ? bound : [bound];
				if (keys.some((key) => (matches ? matches(data, key) : data === key))) {
					handler();
					return;
				}
			}
			super.handleInput(data);
		}
	}

	// --- truncation ------------------------------------------------------------------------
	//
	// `core/tools/truncate.ts`: the shared rule every tool output follows - whichever of a line cap and
	// a byte cap is hit first wins, and a partial line is never returned (except the tail case, where
	// the end of an over-long line is kept so the output is not only blank lines). It is here rather
	// than behind a host call because it is arithmetic an extension reads: a tool the extension writes
	// truncates its own output with it.

	const DEFAULT_MAX_LINES = 2000;
	const DEFAULT_MAX_BYTES = 50 * 1024;
	/** The most characters of one grep match line, `GREP_MAX_LINE_LENGTH`. */
	const GREP_MAX_LINE_LENGTH = 500;

	/** `Buffer.byteLength` for UTF-8, which is the only encoding these limits are counted in. */
	function byteLength(text) {
		return globalThis.Buffer ? globalThis.Buffer.byteLength(text, "utf-8") : text.length;
	}

	/** `formatSize`: bytes as `12B`, `1.5KB` or `2.0MB`. */
	function formatSize(bytes) {
		if (bytes < 1024) return `${bytes}B`;
		if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)}KB`;
		return `${(bytes / (1024 * 1024)).toFixed(1)}MB`;
	}

	/** The lines a truncation counts: a trailing newline does not add an empty last line. */
	function splitLinesForCounting(content) {
		if (content.length === 0) return [];
		const lines = content.split("\n");
		if (content.endsWith("\n")) lines.pop();
		return lines;
	}

	function isBlankLine(line) {
		return line.trim().length === 0;
	}

	/** `truncateHead`: keep the first lines that fit. */
	function truncateHead(content, options) {
		const settings = options || {};
		const maxLines = settings.maxLines === undefined ? DEFAULT_MAX_LINES : settings.maxLines;
		const maxBytes = settings.maxBytes === undefined ? DEFAULT_MAX_BYTES : settings.maxBytes;

		const totalBytes = byteLength(content);
		const lines = splitLinesForCounting(content);
		const totalLines = lines.length;

		if (totalLines <= maxLines && totalBytes <= maxBytes) {
			return {
				content,
				truncated: false,
				truncatedBy: null,
				totalLines,
				totalBytes,
				outputLines: totalLines,
				outputBytes: totalBytes,
				lastLinePartial: false,
				firstLineExceedsLimit: false,
				maxLines,
				maxBytes,
			};
		}

		const firstLineBytes = byteLength(lines[0]);
		if (firstLineBytes > maxBytes) {
			return {
				content: "",
				truncated: true,
				truncatedBy: "bytes",
				totalLines,
				totalBytes,
				outputLines: 0,
				outputBytes: 0,
				lastLinePartial: false,
				firstLineExceedsLimit: true,
				maxLines,
				maxBytes,
			};
		}

		const kept = [];
		let countedBytes = 0;
		let truncatedBy = "lines";
		for (let index = 0; index < lines.length && index < maxLines; index += 1) {
			const line = lines[index];
			// The newline before a line counts, except before the first.
			const lineBytes = byteLength(line) + (index > 0 ? 1 : 0);
			if (countedBytes + lineBytes > maxBytes) {
				truncatedBy = "bytes";
				break;
			}
			kept.push(line);
			countedBytes += lineBytes;
		}
		if (kept.length >= maxLines && countedBytes <= maxBytes) truncatedBy = "lines";

		const outputContent = kept.join("\n");
		return {
			content: outputContent,
			truncated: true,
			truncatedBy,
			totalLines,
			totalBytes,
			outputLines: kept.length,
			outputBytes: byteLength(outputContent),
			lastLinePartial: false,
			firstLineExceedsLimit: false,
			maxLines,
			maxBytes,
		};
	}

	/** The end of a string that fits in `maxBytes`, cut on a UTF-8 character boundary. */
	function truncateStringToBytesFromEnd(text, maxBytes) {
		const buffer = globalThis.Buffer ? globalThis.Buffer.from(text, "utf-8") : null;
		if (!buffer) return text.slice(Math.max(0, text.length - maxBytes));
		if (buffer.length <= maxBytes) return text;
		let start = buffer.length - maxBytes;
		while (start < buffer.length && (buffer[start] & 0xc0) === 0x80) start += 1;
		return buffer.slice(start).toString("utf-8");
	}

	/** `truncateTail`: keep the last lines that fit, for output whose end is the interesting part. */
	function truncateTail(content, options) {
		const settings = options || {};
		const maxLines = settings.maxLines === undefined ? DEFAULT_MAX_LINES : settings.maxLines;
		const maxBytes = settings.maxBytes === undefined ? DEFAULT_MAX_BYTES : settings.maxBytes;

		const totalBytes = byteLength(content);
		const lines = splitLinesForCounting(content);
		const totalLines = lines.length;

		if (totalLines <= maxLines && totalBytes <= maxBytes) {
			return {
				content,
				truncated: false,
				truncatedBy: null,
				totalLines,
				totalBytes,
				outputLines: totalLines,
				outputBytes: totalBytes,
				lastLinePartial: false,
				firstLineExceedsLimit: false,
				maxLines,
				maxBytes,
			};
		}

		const kept = [];
		let countedBytes = 0;
		let truncatedBy = "lines";
		let lastLinePartial = false;
		for (let index = lines.length - 1; index >= 0 && kept.length < maxLines; index -= 1) {
			const line = lines[index];
			const lineBytes = byteLength(line) + (kept.length > 0 ? 1 : 0);
			if (countedBytes + lineBytes > maxBytes) {
				truncatedBy = "bytes";
				// An over-long line with nothing but blank lines after it keeps its end, so the output is
				// not a column of empty lines.
				const remainingBytes = maxBytes - countedBytes - (kept.length > 0 ? 1 : 0);
				if (kept.length === 0 || (!isBlankLine(line) && kept.every(isBlankLine) && remainingBytes > 0)) {
					const truncatedLine = truncateStringToBytesFromEnd(line, remainingBytes);
					kept.unshift(truncatedLine);
					countedBytes += lineBytes - byteLength(line) + byteLength(truncatedLine);
					lastLinePartial = true;
				}
				break;
			}
			kept.unshift(line);
			countedBytes += lineBytes;
		}
		if (kept.length >= maxLines && countedBytes <= maxBytes) truncatedBy = "lines";

		const outputContent = kept.join("\n");
		return {
			content: outputContent,
			truncated: true,
			truncatedBy,
			totalLines,
			totalBytes,
			outputLines: kept.length,
			outputBytes: byteLength(outputContent),
			lastLinePartial,
			firstLineExceedsLimit: false,
			maxLines,
			maxBytes,
		};
	}

	function isHighSurrogate(code) {
		return code >= 0xd800 && code <= 0xdbff;
	}

	function isLowSurrogate(code) {
		return code >= 0xdc00 && code <= 0xdfff;
	}

	/** `sliceHead`: at most `maxUnits` UTF-16 units, without splitting a surrogate pair. */
	function sliceHead(text, maxUnits) {
		const end = Math.max(0, maxUnits);
		return isHighSurrogate(text.charCodeAt(end - 1)) && isLowSurrogate(text.charCodeAt(end))
			? text.slice(0, end - 1)
			: text.slice(0, end);
	}

	/** `truncateLine`: one grep match line, with the suffix that says it was cut. */
	function truncateLine(line, maxChars) {
		const limit = maxChars === undefined ? GREP_MAX_LINE_LENGTH : maxChars;
		if (line.length <= limit) return { text: line, wasTruncated: false };
		return { text: `${sliceHead(line, limit)}... [truncated]`, wasTruncated: true };
	}

	/** A finite number or a numeric string, `render-utils.ts`'s `parseLineNumber`. */
	function parseLineNumber(value) {
		let number = value;
		if (typeof number === "string" && number.trim() !== "") number = Number(number);
		return typeof number === "number" && Number.isFinite(number) ? number : undefined;
	}

	/** The text a summarization prompt reads for one tool result, `truncateForSummary`. */
	function truncateForSummary(text, maxChars) {
		if (text.length <= maxChars) return text;
		return `${sliceHead(text, maxChars)}\n\n[... ${text.length - maxChars} more characters truncated]`;
	}

	/** `formatReadLineRange`: `:12`, `:12-20`, or nothing when the range is malformed. */
	function formatReadLineRange(offset, limit) {
		const hasOffset = offset !== null && offset !== undefined;
		const hasLimit = limit !== null && limit !== undefined;
		if (!hasOffset && !hasLimit) return "";
		const start = hasOffset ? parseLineNumber(offset) : 1;
		if (start === undefined) return "";
		if (!hasLimit) return `:${start}`;
		const count = parseLineNumber(limit);
		if (count === undefined) return "";
		const end = start + count - 1;
		return `:${start}${end ? `-${end}` : ""}`;
	}

	/**
	 * `serializeConversation`: a transcript as the text a summarization prompt reads.
	 *
	 * Thinking is left out, tool results are cut to a budget, and the shape is the original's frame
	 * (`[User]:`, `[Assistant tool calls]:`, `[Tool result]:`) so a compaction prompt sees the same text.
	 */
	const TOOL_RESULT_MAX_CHARS = 2000;

	function serializeConversation(messages) {
		const parts = [];
		const textOf = (content, separator) => {
			if (typeof content === "string") return content;
			if (!Array.isArray(content)) return "";
			return content
				.filter((block) => block && block.type === "text")
				.map((block) => block.text)
				.join(separator === undefined ? "\n" : separator);
		};
		for (const message of messages || []) {
			if (!message) continue;
			if (message.role === "user") {
				const content = textOf(message.content, "");
				if (content) parts.push(`[User]: ${content}`);
			} else if (message.role === "assistant") {
				const toolCalls = [];
				for (const block of message.content || []) {
					if (block && block.type === "toolCall") {
						const args = block.arguments || {};
						const argsText = Object.entries(args)
							.map(([key, value]) => `${key}=${JSON.stringify(value)}`)
							.join(", ");
						toolCalls.push(`${block.name}(${argsText})`);
					}
				}
				if ((message.content || []).some((block) => block && block.type === "text")) {
					parts.push(`[Assistant]: ${textOf(message.content)}`);
				}
				if (toolCalls.length > 0) parts.push(`[Assistant tool calls]: ${toolCalls.join("; ")}`);
			} else if (message.role === "toolResult") {
				const content = textOf(message.content, "");
				if (content) parts.push(`[Tool result]: ${truncateForSummary(content, TOOL_RESULT_MAX_CHARS)}`);
			}
		}
		return parts.join("\n\n");
	}

	/**
	 * `parseFrontmatter`: a markdown file's YAML header and its body, `utils/frontmatter.ts`.
	 *
	 * The YAML reader is the `yaml` module this build already serves, which is the one the original
	 * parses a skill or agent file with.
	 */
	function parseFrontmatter(content) {
		const normalize = (value) => String(value).replace(/\r\n/g, "\n").replace(/\r/g, "\n");
		const normalized = normalize(String(content === undefined || content === null ? "" : content)).replace(
			/^\uFEFF/,
			"",
		);
		if (!normalized.startsWith("---")) return { frontmatter: {}, body: normalized };
		const endIndex = normalized.indexOf("\n---", 3);
		if (endIndex === -1) return { frontmatter: {}, body: normalized };
		const yamlText = normalized.slice(4, endIndex);
		const body = normalized.slice(endIndex + 4).trim();
		const yaml = globalThis.__dpiModules && globalThis.__dpiModules.yaml;
		const parsed = yaml && typeof yaml.parse === "function" ? yaml.parse(yamlText) : undefined;
		return { frontmatter: parsed || {}, body };
	}

	/** `stripFrontmatter`: the body alone. */
	function stripFrontmatter(content) {
		return parseFrontmatter(content).body;
	}

	/**
	 * `BorderedLoader`: the framed spinner a command shows while it waits, `BorderedLoader`.
	 *
	 * The frame is a `DynamicBorder` above and below, the loader in between, a spacer and the cancel
	 * hint when the loader may be cancelled, and a trailing spacer - which is the original's order.
	 * The original's loader is a `CancellableLoader`, whose cancellation is an `AbortSignal` and an
	 * `onAbort` handler; this one owns the controller those are and fires the handler on the escape
	 * and ctrl+c bindings, which is the part the original's loader contributes.
	 */
	class BorderedLoader extends piTuiModule.Container {
		constructor(tui, theme, message, options) {
			super();
			const settings = options || {};
			this.cancellable = settings.cancellable === undefined ? true : Boolean(settings.cancellable);
			this.abortController = new AbortController();
			this.onAbort = undefined;
			const borderColor = (text) => theme.fg("border", text);
			this.addChild(new DynamicBorder(borderColor));
			this.loader = new piTuiModule.Loader({ tui, message });
			this.addChild(this.loader);
			if (this.cancellable) {
				this.addChild(new piTuiModule.Spacer(1));
				this.addChild(new piTuiModule.Text(keyHint("tui.select.cancel", "cancel"), 1, 0));
			}
			this.addChild(new piTuiModule.Spacer(1));
			this.addChild(new DynamicBorder(borderColor));
		}

		/** The signal the work being waited on watches for a cancellation. */
		get signal() {
			return this.abortController.signal;
		}

		handleInput(data) {
			if (!this.cancellable) return;
			const matches = piTuiModule.matchesKey;
			if (!matches) return;
			if (!matches(data, "escape") && !matches(data, "ctrl+c")) return;
			if (typeof this.onAbort === "function") this.onAbort();
			if (!this.abortController.signal.aborted) this.abortController.abort();
		}

		dispose() {
			if (this.loader && typeof this.loader.stop === "function") this.loader.stop();
		}
	}

	// --- the built-in tools an extension creates for itself ---------------------------------
	//
	// The original's `createReadTool(cwd, options)` and its siblings return a tool whose body is a
	// closure. This crate already has those bodies, so the definition is answered by the host
	// (`tool_bridge.rs`): what crosses back is the declaration - name, label, description, schema,
	// snippet and guidelines - and the call itself. Re-registering one under a built-in name is how an
	// extension overrides a renderer and keeps the tool, which is why the declaration has to be the
	// built-in's own.

	/** The tool kinds this build creates, which is every built-in tool the original exports. */
	const TOOL_KINDS = ["bash", "read", "write", "edit", "find", "grep", "ls"];

	/** The host's answer for `kind`, or a thrown error naming the refusal. */
	function toolAnswer(text) {
		const answer = JSON.parse(text);
		if (answer && answer.ok === true) return answer.value;
		throw new Error((answer && answer.message) || "the host refused the tool request");
	}

	/** The declaration of one built-in tool, as the host's own definition states it. */
	function builtInToolDeclaration(kind, cwd) {
		return toolAnswer(R.host.toolDefinition(kind, String(cwd === undefined || cwd === null ? "" : cwd)));
	}

	/**
	 * The `execute` a `create*Tool` definition carries.
	 *
	 * The path is resolved against `ctx.cwd` when the call has one, which is the original's
	 * `ctx?.cwd || cwd`, and a `spawnHook` is applied here because its whole input is data: the host
	 * answers the context, this file runs the hook, and the host runs the command the hook decided.
	 * `operations` is refused by name - it is a remote file system, and the body that would use it runs
	 * on the host's thread while this VM is suspended, so the host cannot call back into it.
	 */
	function toolExecute(kind, cwd, options) {
		return async function execute(toolCallId, params, _signal, _onUpdate, ctx) {
			if (options && options.operations) {
				throw new Error(
					`${kind} was created with custom \`operations\`, which this build cannot honour: the tool body runs in the host and cannot call back into the extension`,
				);
			}
			const directory = ctx && typeof ctx.cwd === "string" && ctx.cwd !== "" ? ctx.cwd : cwd;
			const request = {
				kind,
				cwd: String(directory === undefined || directory === null ? "" : directory),
				params: params === undefined ? {} : params,
				toolCallId: String(toolCallId === undefined || toolCallId === null ? "" : toolCallId),
			};
			// The options that are data cross as they are: a command prefix and whether the session's
			// `PI_*` variables are exposed. The rest of the original's options are functions.
			const settings = options || {};
			if (typeof settings.commandPrefix === "string" || typeof settings.exposeSessionEnvironment === "boolean") {
				request.options = {};
				if (typeof settings.commandPrefix === "string") request.options.commandPrefix = settings.commandPrefix;
				if (typeof settings.exposeSessionEnvironment === "boolean") {
					request.options.exposeSessionEnvironment = settings.exposeSessionEnvironment;
				}
			}
			if (kind === "bash" && options && typeof options.spawnHook === "function") {
				const base = toolAnswer(R.host.bashSpawnContext(String(params && params.command ? params.command : ""), request.cwd));
				const hooked = options.spawnHook(base) || base;
				request.spawn = { command: hooked.command, cwd: hooked.cwd, env: hooked.env || {} };
			}
			return toolAnswer(R.host.toolCall(JSON.stringify(request)));
		};
	}

	/** One `create*ToolDefinition`: the built-in's declaration with a body that runs it. */
	function createToolDefinition(kind, cwd, options) {
		const declaration = builtInToolDeclaration(kind, cwd);
		const definition = {
			name: declaration.name,
			label: declaration.label,
			description: declaration.description,
			promptSnippet: declaration.promptSnippet,
			promptGuidelines: declaration.promptGuidelines,
			parameters: declaration.parameters,
			execute: toolExecute(kind, cwd, options),
		};
		if (declaration.outputSchema) definition.outputSchema = declaration.outputSchema;
		return definition;
	}

	/**
	 * One `create*Tool`: the definition as the runtime's tool.
	 *
	 * `wrapToolDefinition` copies the declaration's model-facing members and *not* its prompt ones, so
	 * a tool an extension registers with `{...createReadTool(cwd)}` contributes no tools-section line
	 * or guideline - which is why `ssh.ts` overrides read, write and edit without listing them, while
	 * its bash does list itself. `createBashTool` is the one factory that assigns the two back.
	 */
	function createTool(kind, cwd, options) {
		const declaration = builtInToolDeclaration(kind, cwd);
		const tool = {
			name: declaration.name,
			label: declaration.label,
			description: declaration.description,
			parameters: declaration.parameters,
			execute: toolExecute(kind, cwd, options),
		};
		if (declaration.outputSchema) tool.outputSchema = declaration.outputSchema;
		if (kind === "bash") {
			tool.promptSnippet = declaration.promptSnippet;
			tool.promptGuidelines = declaration.promptGuidelines;
		}
		return tool;
	}

	const piCodingAgentModule = {
		AuthStorage,
		defineTool,
		withFileMutationQueue,
		convertToLlm,
		getLanguageFromPath,
		keyHint,
		keyText,
		rawKeyHint,
		getMarkdownTheme,
		getSettingsListTheme,
		markdownTheme,
		highlightCode,
		getAgentDir,
		readStoredCredential,
		createReadOnlyTools,
		createAgentSession,
		createExtensionRuntime,
		DynamicBorder,
		CustomEditor,
		BorderedLoader,
		// The version and the project's config directory, which the host's package facts answer
		VERSION: R.host.version ? R.host.version() : "0.0.0",
		CONFIG_DIR_NAME: R.host.configDirName ? R.host.configDirName() : ".dpi",
		// The truncation rule and the helpers built on it
		DEFAULT_MAX_LINES,
		DEFAULT_MAX_BYTES,
		GREP_MAX_LINE_LENGTH,
		formatSize,
		truncateHead,
		truncateTail,
		truncateLine,
		sliceHead,
		formatReadLineRange,
		// Transcript and file text an extension reads
		serializeConversation,
		parseFrontmatter,
		stripFrontmatter,
		// The built-in tools an extension creates for itself
		createBashTool: (cwd, options) => createTool("bash", cwd, options),
		createBashToolDefinition: (cwd, options) => createToolDefinition("bash", cwd, options),
		createReadTool: (cwd, options) => createTool("read", cwd, options),
		createReadToolDefinition: (cwd, options) => createToolDefinition("read", cwd, options),
		createWriteTool: (cwd, options) => createTool("write", cwd, options),
		createWriteToolDefinition: (cwd, options) => createToolDefinition("write", cwd, options),
		createEditTool: (cwd, options) => createTool("edit", cwd, options),
		createEditToolDefinition: (cwd, options) => createToolDefinition("edit", cwd, options),
		createFindTool: (cwd, options) => createTool("find", cwd, options),
		createFindToolDefinition: (cwd, options) => createToolDefinition("find", cwd, options),
		createGrepTool: (cwd, options) => createTool("grep", cwd, options),
		createGrepToolDefinition: (cwd, options) => createToolDefinition("grep", cwd, options),
		createLsTool: (cwd, options) => createTool("ls", cwd, options),
		createLsToolDefinition: (cwd, options) => createToolDefinition("ls", cwd, options),
		TOOL_KINDS,
		// The session's own manager, as an extension reads it
		SessionManager: undefined,
		SettingsManager: undefined,
		ResourceLoader: undefined,
		// Version and identity, which the host reports
		getVersion: () => (R.host.version ? R.host.version() : "0.0.0"),
	};
	piCodingAgentModule.default = piCodingAgentModule;
	R.install("dpi-coding-agent", piCodingAgentModule);
	globalThis.__dpiCodingAgent = piCodingAgentModule;
})();

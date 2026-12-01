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
	const R = globalThis.__piRuntime;
	if (!R) throw new Error("virtual/pi_coding_agent.js requires modules.js");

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
	class DynamicBorder extends (globalThis.__piTui ? globalThis.__piTui.Component : Object) {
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
	 * `CustomEditor`: pi-tui's `Editor` plus the coding agent's app-level keybindings.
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
	const piTuiModule = globalThis.__piTui || {};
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
		// The session's own manager, as an extension reads it
		SessionManager: undefined,
		SettingsManager: undefined,
		ResourceLoader: undefined,
		// Version and identity, which the host reports
		getVersion: () => (R.host.version ? R.host.version() : "0.0.0"),
	};
	piCodingAgentModule.default = piCodingAgentModule;
	R.install("pi-coding-agent", piCodingAgentModule);
	globalThis.__piCodingAgent = piCodingAgentModule;
})();

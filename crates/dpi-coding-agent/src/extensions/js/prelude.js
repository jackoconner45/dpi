// The extension-side JavaScript: the `api` object an extension's factory receives.
//
// This runs inside each extension's QuickJS context, before its module. It is Pi's `ExtensionAPI` in
// the part that matters for dispatch: `on` appends to a handler table, `registerTool` (and the rest)
// appends to a registration table, and the host reads both.
//
// ## Why the API is built in JS rather than Rust
//
// Pi's `createExtensionAPI` returns one object whose methods close over mutable maps. Building that
// object in Rust would mean exposing a Rust struct's methods through rquickjs one by one (27 of them),
// each with its own argument marshalling. Building it here means the methods are ordinary functions
// over plain objects, and the boundary is crossed only for what Rust must do: report a registration or
// a command and a tool's definition (`__host.register`, `__host.command`, `__host.registerTool`), queue
// an action for the session, and read back the values the host holds.
//
// ## What is deferred, and how honestly
//
// Members whose host support does not exist yet (a model runtime bound into this bridge, the live UI)
// are present and throw a specific diagnostic when called, naming what they need. A silent no-op would
// tell an extension its registration worked when it did not; a missing member would produce
// `TypeError: api.setModel is not a function`, which says nothing about why.
//
// The `ui` object carries only `notify`, which is what a handler reports a line through; the dialog
// members need a person and are absent, and `ctx.hasUI` - the mode's answer, read from `__host.hasUI` -
// is what Pi documents an extension to check before using them.

"use strict";

(function () {
	// The handler table: event name -> array of handlers, in registration order.
	const handlers = Object.create(null);
	// The registration table: what the host needs to know about, per kind.
	const registrations = {
		tools: Object.create(null),
		commands: Object.create(null),
		flags: Object.create(null),
		shortcuts: Object.create(null),
		providers: Object.create(null),
		virtualModels: Object.create(null),
		mcpServers: Object.create(null),
		markdownTransformers: [],
		toolRenderers: Object.create(null),
		messageRenderers: Object.create(null),
		entryRenderers: Object.create(null),
		middleware: [],
	};

	// The interface state an extension sets: widgets, a footer, a header, an editor component and
	// custom components, all kept as factories because a component is a function and only this VM can
	// call one. The host holds the *names* through `uiSet` and asks this table to draw.
	const widgetFactories = new Map();
	// The widget factories as the renderer bridge's `kind: "widget"` table: key -> a function the
	// bridge can call. A widget factory's signature is `(tui, theme)`, not a renderer's
	// `(payload, options, theme)`, so each entry is a wrapper that supplies the two.
	const widgetRenderers = Object.create(null);
	// What a widget factory receives as `tui`. Installed widgets use two members: `requestRender()`
	// to repaint after their own state changed, and `focusedComponent` to test whether the editor has
	// focus (pi-subagents' card greps it structurally for `getText`/`setText`). Everything else is a
	// no-op: the mode owns focus, the terminal and the frame.
	const widgetTuiFocus = {
		render: function () {
			return [];
		},
		invalidate: function () {},
		handleInput: function () {
			return false;
		},
		getText: function () {
			return __host.uiGet("editorText", "");
		},
		setText: function () {},
	};
	const widgetTui = {
		requestRender: function () {
			// The mode's own `ctx.ui.requestRender` stamp: the host compares it each frame and
			// redraws when it moved, which is how a widget's repaint request becomes a frame.
			__host.uiSet("renderRequest", "", String(Date.now()));
		},
		get focusedComponent() {
			return widgetTuiFocus;
		},
		get columns() {
			return 80;
		},
		get rows() {
			return 24;
		},
	};
	/**
	 * The `footerData` a custom footer factory is handed.
	 *
	 * `getGitBranch` and `getExtensionStatuses` are host reads (the renderer owns the repo and the
	 * status table), and `onBranchChange` subscribes to a repaint: the port re-reads the branch every
	 * frame, so a subscription only has to exist and answer its unsubscribe - which is what a footer
	 * that calls it expects.
	 */
	const footerDataProvider = {
		getGitBranch: function () {
			try {
				const answer = hostJson(__host.footerData("gitBranch"));
				return typeof answer === "string" && answer ? answer : undefined;
			} catch {
				return undefined;
			}
		},
		getExtensionStatuses: function () {
			// A `ReadonlyMap<string, string>`, as the original's `FooterDataProvider` answers.
			try {
				const answer = hostJson(__host.footerData("statuses"));
				const entries =
					answer && typeof answer === "object" ? Object.entries(answer) : [];
				return new Map(entries.map(([key, text]) => [String(key), String(text)]));
			} catch {
				return new Map();
			}
		},
		onBranchChange: function () {
			return function () {};
		},
	};

	/**
	 * The one instance of each custom component, by kind.
	 *
	 * Pi calls `setFooter(factory)` once and then `render(width)` on the component it returned, every
	 * frame. Calling the factory per frame would reset a `${animation}` and duplicate every
	 * subscription a footer registers, so the instance is built on the first ask and reused; setting
	 * a new factory (or clearing one) disposes it.
	 */
	const factoryComponents = {
		footer: undefined,
		header: undefined,
		editor: undefined,
	};

	function resetFactoryComponent(kind) {
		const component = factoryComponents[kind];
		factoryComponents[kind] = undefined;
		if (component && typeof component.dispose === "function") {
			try {
				component.dispose();
			} catch {
				// A dispose that throws is the extension's problem; the component is gone either way.
			}
		}
	}

	/**
	 * The component a factory kind draws, built once.
	 *
	 * These are the `rendererTable` entries for `kind: "footer" | "header" | "editor"`: the host asks
	 * for the component at a width, the component answers its lines, and `__dpiTuiSerialize` turns them
	 * into the tree the renderer rebuilds.
	 */
	function factoryComponent(kind) {
		const key = kind === "footer" ? "__footer__" : kind === "header" ? "__header__" : "__editor__";
		const entry = widgetFactories.get(key);
		if (!entry) return undefined;
		if (factoryComponents[kind] === undefined) {
			factoryComponents[kind] =
				kind === "footer"
					? entry.factory(widgetTui, globalThis.__dpiTuiTheme, footerDataProvider)
					: kind === "header"
						? entry.factory(widgetTui, globalThis.__dpiTuiTheme)
						: entry.factory(widgetTui, globalThis.__dpiTuiTheme, globalThis.__dpiKeybindings);
		}
		return factoryComponents[kind];
	}

	const terminalInputHandlers = new Map();
	const autocompleteProviders = [];
	let nextUiToken = 1;

	/**
	 * One dialog request.
	 *
	 * The host answers it: the interactive mode shows the real dialog and the headless modes answer
	 * the cancel answer, which is what Pi's no-op UI context does. An answer of `undefined` is a
	 * cancelled selection, and `false` a declined confirmation.
	 */
	function uiDialog(kind, request) {
		const raw = __host.uiDialog(kind, JSON.stringify(request));
		const answer = hostJson(raw);
		if (!answer || answer.cancelled) return Promise.resolve(kind === "confirm" ? false : undefined);
		return Promise.resolve(answer.value);
	}

	/** Reports a name to the host, so a diagnostic can say which extension registered what. */
	function note(kind, name) {
		try {
			__host.register(kind, name);
		} catch {
			// The host is allowed to refuse a report without refusing the registration: Pi reports
			// collisions as diagnostics and still keeps the last registration.
		}
	}

	/**
	 * A provider registration as data, with every function replaced by a marker.
	 *
	 * A function is a VM value the host cannot hold, so the host is told *that* a member is callable
	 * (`{ $function: "<path>" }`) and asks `__callProvider` for its answer. Data members pass through
	 * unchanged: `api`, `baseUrl`, `models` and `headers` are what the host composes from.
	 *
	 * The walk is cycle-guarded because a registration is authored data, not model output: the same
	 * sub-object (a `headers` map shared by every model) must still serialise, and a cycle becomes
	 * `null`, which is what `JSON.stringify` would have thrown on anyway.
	 */
	function markProviderFunctions(value, path, seen) {
		if (typeof value === "function") return { $function: path };
		if (value === null || typeof value !== "object") return value;
		if (seen.has(value)) return null;
		seen.add(value);
		try {
			if (Array.isArray(value)) {
				return value.map((item, index) =>
					markProviderFunctions(item, `${path}[${index}]`, seen),
				);
			}
			const out = {};
			for (const key of Object.keys(value)) {
				out[key] = markProviderFunctions(value[key], path ? `${path}.${key}` : key, seen);
			}
			return out;
		} finally {
			seen.delete(value);
		}
	}

	/**
	 * A member that is real in the API but cannot work in this build.
	 *
	 * Throwing with the requirement named is the only honest option: an extension that calls it learns
	 * why, and one that never calls it is unaffected.
	 */
	function deferred(member, reason) {
		const fn = function () {
			throw new Error(
				`${member} is not available in this build: ${reason}`,
			);
		};
		Object.defineProperty(fn, "name", { value: member.slice(member.lastIndexOf(".") + 1) });
		return fn;
	}

	const api = {};

	// --- dispatch surface -------------------------------------------------------------------

	api.on = function (event, handler) {
		if (typeof event !== "string") throw new TypeError("api.on(event, handler): event must be a string");
		if (typeof handler !== "function") throw new TypeError("api.on(event, handler): handler must be a function");
		// Pi's `on` returns an unsubscribe function; several extensions store it and call it later.
		(handlers[event] || (handlers[event] = [])).push(handler);
		const list = handlers[event];
		return function off() {
			const index = list.indexOf(handler);
			if (index !== -1) list.splice(index, 1);
		};
	};

	// `dpi.events`: the extension-to-extension bus. Handlers stay here (a function is not a value the
	// host can hold) and are addressed by token; the host keeps the channel table and hands a message
	// to every subscriber's thread, which is what makes an emit from one extension reach another.
	const busHandlers = new Map();
	let nextBusToken = 1;

	api.events = {
		/** The event names the host emits, so an extension can validate a name without guessing. */
		all: function () {
			return __host.eventNames().slice();
		},
		/**
		 * Subscribes to a bus channel, answering the unsubscribe function Pi's `on` returns.
		 *
		 * A channel name is the extension's own (Pi's are constants such as
		 * `subagent:async-complete`), not one of the lifecycle events `api.on` takes.
		 */
		on: function (channel, handler) {
			if (typeof channel !== "string" || !channel) {
				throw new TypeError("api.events.on(channel, handler): channel must be a non-empty string");
			}
			if (typeof handler !== "function") {
				throw new TypeError("api.events.on(channel, handler): handler must be a function");
			}
			const token = nextBusToken;
			nextBusToken += 1;
			busHandlers.set(token, handler);
			__host.eventsSubscribe(channel, token);
			return function off() {
				if (!busHandlers.has(token)) return;
				busHandlers.delete(token);
				__host.eventsUnsubscribe(channel, token);
			};
		},
		/** Publishes on a channel. Delivery does not wait for the subscribers. */
		emit: function (channel, data) {
			if (typeof channel !== "string" || !channel) {
				throw new TypeError("api.events.emit(channel, data): channel must be a non-empty string");
			}
			__host.eventsEmit(channel, JSON.stringify(data === undefined ? null : data));
		},
	};

	/** Delivers one bus message to its local handler, which the host calls from the dispatch loop. */
	globalThis.__eventBusDeliver = function (channel, token, payload) {
		const handler = busHandlers.get(Number(token));
		if (!handler) return;
		let data = null;
		try {
			data = JSON.parse(payload);
		} catch {
			data = payload;
		}
		try {
			handler(data);
		} catch (error) {
			// A subscriber that throws must not take the emitter down, which is what Pi's bus does.
			try {
				__host.register("busError", String(channel));
			} catch {}
		}
	};

	// --- tools and commands -----------------------------------------------------------------

	api.registerTool = function (definition) {
		if (!definition || typeof definition !== "object") {
			throw new TypeError("api.registerTool(definition): definition must be an object");
		}
		if (typeof definition.name !== "string" || !definition.name) {
			throw new TypeError("api.registerTool(definition): definition.name must be a non-empty string");
		}
		// The host needs the execute function itself, not a description of it, so the definition is
		// kept whole and the host asks for it by name when the tool is called. What a host exposes to a
		// model is the rest, which crosses as JSON because a function cannot.
		registrations.tools[definition.name] = definition;
		__host.registerTool(
			JSON.stringify({
				name: definition.name,
				label: definition.label || "",
				description: definition.description || "",
				parameters: definition.parameters === undefined ? null : definition.parameters,
				promptSnippet: definition.promptSnippet || "",
				promptGuidelines: definition.promptGuidelines || [],
				annotations: definition.annotations === undefined ? null : definition.annotations,
			}),
		);
		note("tool", definition.name);
	};

	api.getCommands = function () {
		return Object.keys(registrations.commands);
	};

	// Pi takes `(name, options)`. An object with `name` is accepted too, because the table the host
	// reads is keyed by name and a script that builds one object is describing the same registration.
	function named(nameOrDefinition, options) {
		if (typeof nameOrDefinition === "string") {
			return { name: nameOrDefinition, options: options || {} };
		}
		const definition = nameOrDefinition || {};
		return { name: definition.name, options: definition };
	}

	api.registerCommand = function (nameOrDefinition, options) {
		const { name, options: definition } = named(nameOrDefinition, options);
		if (typeof name !== "string" || !name) {
			throw new TypeError("api.registerCommand(name, options): name must be a non-empty string");
		}
		registrations.commands[name] = definition;
		note("command", name);
		__host.command(name, JSON.stringify({ description: definition.description || "" }));
	};

	api.registerFlag = function (nameOrDefinition, options) {
		const { name, options: definition } = named(nameOrDefinition, options);
		if (typeof name !== "string" || !name) {
			throw new TypeError("api.registerFlag(name, options): name must be a non-empty string");
		}
		registrations.flags[name] = definition;
		note("flag", name);
		__host.flag(name, JSON.stringify({ default: definition.default, description: definition.description, type: definition.type }));
	};

	api.getFlag = function (name) {
		const text = __host.getFlag(name);
		return text === "" ? undefined : JSON.parse(text);
	};

	api.registerShortcut = function (keyOrDefinition, options) {
		const { name: key, options: definition } = named(keyOrDefinition, options);
		if (typeof key !== "string" || !key) {
			throw new TypeError("api.registerShortcut(key, options): key must be a non-empty string");
		}
		registrations.shortcuts[key] = definition;
		note("shortcut", key);
	};

	api.registerMarkdownTransformer = function (transformer) {
		if (typeof transformer !== "function") {
			throw new TypeError("api.registerMarkdownTransformer(transformer): transformer must be a function");
		}
		// Pi's transformers run in registration order, so the array is the order.
		registrations.markdownTransformers.push(transformer);
		return function off() {
			const index = registrations.markdownTransformers.indexOf(transformer);
			if (index !== -1) registrations.markdownTransformers.splice(index, 1);
		};
	};

	/**
	 * `dpi.registerMessageRenderer(customType, renderer)`.
	 *
	 * A custom message's row is drawn by the extension's own renderer, which returns a
	 * `@earendil-works/pi-tui` component. The table lives here so the host can ask for the row for a
	 * given `customType`; a renderer is looked up by the message's own type, as the original does.
	 */
	api.registerMessageRenderer = function (customType, renderer) {
		if (typeof customType !== "string" || !customType) {
			throw new TypeError(
				"api.registerMessageRenderer(type, renderer): type must be a non-empty string",
			);
		}
		if (typeof renderer !== "function") {
			throw new TypeError(
				"api.registerMessageRenderer(type, renderer): renderer must be a function",
			);
		}
		registrations.messageRenderers[customType] = renderer;
		note("messageRenderer", customType);
	};

	/** `dpi.registerEntryRenderer(customType, renderer)`, for a session entry's row. */
	api.registerEntryRenderer = function (customType, renderer) {
		if (typeof customType !== "string" || !customType) {
			throw new TypeError(
				"api.registerEntryRenderer(type, renderer): type must be a non-empty string",
			);
		}
		if (typeof renderer !== "function") {
			throw new TypeError(
				"api.registerEntryRenderer(type, renderer): renderer must be a function",
			);
		}
		registrations.entryRenderers[customType] = renderer;
		note("entryRenderer", customType);
	};

	api.registerToolRenderer = function (toolName, renderer) {
		registrations.toolRenderers[toolName] = renderer;
		note("toolRenderer", toolName);
	};

	// --- session and settings reads ---------------------------------------------------------

	/**
	 * Reads a JSON text the host produced, since the bridge answers text rather than objects: a Rust
	 * closure returning a QuickJS value leaves a GC reference alive at runtime teardown.
	 */
	function hostJson(text) {
		return text === "" || text === undefined ? undefined : JSON.parse(text);
	}

	/**
	 * The value of a host answer, or a thrown `Error` naming the refusal.
	 *
	 * Most host members answer a bare JSON value; the ones that can refuse - a model call, a catalog
	 * read - answer `{ ok, value }` or `{ ok: false, message }`. Unwrapping here is what makes such a
	 * refusal a thrown error at the call site, which is how the original's rejected promise reads.
	 */
	function hostAnswer(text) {
		const answer = hostJson(text);
		if (answer === undefined || answer === null) return undefined;
		if (answer.ok === true) return answer.value;
		throw new Error(answer.message || "the host refused the call");
	}

	// `ctx.modelRegistry`'s catalog reads: the host's runtime is the authority on which models exist
	// and what api each answers on, so both ask it rather than inventing a table.
	function findModel(provider, id) {
		const model = hostAnswer(__host.modelFind(String(provider || ""), String(id || "")));
		return model === null ? undefined : model;
	}

	function listModels(provider) {
		const models = hostAnswer(
			__host.modelList(provider === undefined ? undefined : String(provider)),
		);
		return Array.isArray(models) ? models : [];
	}

	api.getSettings = function () {
		return hostJson(__host.getSettings());
	};

	api.getSessionName = function () {
		return hostJson(__host.getSessionName());
	};

	api.setSessionName = function (name) {
		hostJson(__host.setSessionName(name === undefined ? "" : String(name)));
	};

	api.getThinkingLevel = function () {
		return __host.getThinkingLevel();
	};

	api.setThinkingLevel = function (level) {
		__host.setThinkingLevel(level);
	};

	api.getActiveTools = function () {
		return __host.getActiveTools();
	};

	api.setActiveTools = function (names) {
		__host.setActiveTools(names);
	};

	api.getAllTools = function () {
		return __host.getAllTools();
	};

	api.getMcpServers = function () {
		// The host answers JSON text, not an array: a Rust closure that returns a QuickJS value leaves
		// a reference alive when the runtime is freed. One `JSON.parse` per read is the cost.
		const servers = hostJson(__host.getMcpServers());
		return Array.isArray(servers) ? servers : [];
	};

	/**
	 * `dpi.sendUserMessage(content, options)`: a user turn.
	 *
	 * The prompt path, not the transcript path: the session runs this exactly as it runs a typed
	 * turn, so `deliverAs` steers or follows up behind a running turn. The call returns as soon as
	 * the turn has *started*, which is the original's fire-and-forget promise; the host reports a
	 * failure after that through its own error path.
	 */
	api.sendUserMessage = function (content, options) {
		hostAnswer(
			__host.sendUserMessage(
				JSON.stringify(content === undefined ? null : content),
				options === undefined ? undefined : JSON.stringify(options),
			),
		);
	};

	api.setLabel = function (entryId, label) {
		hostJson(__host.setLabel(String(entryId), label === undefined ? "" : String(label)));
	};

	// `dpi.exec(command, args, options)`: Pi's `ExecResult` is `{ stdout, stderr, code, killed, truncated }`.
	// The host runs the process on this thread and answers it as JSON, so the call is awaited the same way
	// `execCommand` is.
	api.exec = function (command, args, options) {
		const result = hostJson(
			__host.exec(
				JSON.stringify({
					command,
					args: args || [],
					cwd: options && options.cwd,
				}),
			),
		);
		return result === undefined ? { stdout: "", stderr: "", code: -1, killed: false, truncated: false } : result;
	};

	// --- MCP servers ------------------------------------------------------------------------

	api.registerMcpServer = function (nameOrDefinition, config) {
		const { name, options: definition } = named(nameOrDefinition, config);
		if (typeof name !== "string" || !name) {
			throw new TypeError("api.registerMcpServer(name, config): name must be a non-empty string");
		}
		registrations.mcpServers[name] = definition;
		// The whole config crosses, not just the name: the host validates it, stores it in the
		// runtime's registry and the MCP extension connects it at `session_start`. Serialising it here
		// is what makes a JavaScript extension able to contribute a server at all.
		__host.mcpServer(name, JSON.stringify(definition === undefined ? {} : definition));
		note("mcpServer", name);
	};

	api.unregisterMcpServer = function (name) {
		delete registrations.mcpServers[name];
		__host.unregisterMcpServer(String(name));
	};

	// --- providers and virtual models --------------------------------------------------------

	// Registrations are queued: the host installs them at `bindCore`, which is when it can apply
	// provider overrides. A registration that declares functions crosses twice - once as data, with
	// each function replaced by `{ $function: "<member path>" }`, and once as a callable, which is the
	// table below. `JSON.stringify` alone would drop `streamSimple` and the whole OAuth flow, which is
	// what made every JavaScript provider uninstallable.
	api.registerProvider = function (name, config) {
		if (typeof name !== "string" || !name) {
			throw new TypeError("api.registerProvider(name, config): name must be a non-empty string");
		}
		const declaration = config || {};
		// The functions stay here, on the extension's own thread, because only this VM can call one;
		// `__callProvider` is the entry point the host calls them through.
		registrations.providers[name] = declaration;
		__host.provider(name, JSON.stringify(markProviderFunctions(declaration, "", new Set())));
		note("provider", name);
	};
	api.registerVirtualModel = function (definition) {
		const declared = definition || {};
		// A virtual model's `route` is a function like a provider's `streamSimple`: it stays in this
		// VM and the host reaches it through `__callProvider`, so the definition crosses with the
		// same markers a provider registration uses.
		const key = `${declared.provider}/${declared.id}`;
		registrations.virtualModels[key] = declared;
		__host.virtualModel(JSON.stringify(markProviderFunctions(declared, "", new Set())));
		note("virtualModel", definition && definition.id ? definition.id : "");
	};
	/**
	 * `dpi.unregisterProvider(name)`: removes a provider this or another extension registered.
	 *
	 * The removal reaches the same runtime catalog the registration landed in, so its models stop
	 * being selectable. A name nothing registered is a no-op, as in the original.
	 */
	api.unregisterProvider = function (name) {
		if (typeof name !== "string" || !name) {
			throw new TypeError("api.unregisterProvider(name): name must be a non-empty string");
		}
		hostAnswer(__host.unregisterProvider(name));
		delete registrations.providers[name];
	};
	/**
	 * `dpi.setModel(model)`: switches the session's model.
	 *
	 * `model` is the object `ctx.model` answers, or the pair a registration composed. The answer is
	 * the original's: `true` once the session is on that model, `false` when the provider has no auth.
	 * A synchronous boolean here is awaited exactly like the original's promise - `await dpi.setModel(m)`
	 * resolves both - so an extension written against either shape works.
	 */
	api.setModel = function (model) {
		if (!model || typeof model !== "object") {
			throw new TypeError("api.setModel(model): model must be an object");
		}
		return Boolean(hostAnswer(__host.setModel(JSON.stringify(model))));
	};
	/**
	 * `dpi.unregisterVirtualModel(provider, id)`: drops one virtual model's registration.
	 *
	 * The pair is what `registerVirtualModel`'s definition named, because a virtual model's id is
	 * only unique within its provider.
	 */
	api.unregisterVirtualModel = function (provider, id) {
		if (typeof provider !== "string" || !provider) {
			throw new TypeError("api.unregisterVirtualModel(provider, id): provider must be a non-empty string");
		}
		if (typeof id !== "string" || !id) {
			throw new TypeError("api.unregisterVirtualModel(provider, id): id must be a non-empty string");
		}
		hostAnswer(__host.unregisterVirtualModel(provider, id));
	};
	// `dpi.appendEntry(customType, data)` persists state in the transcript: the session appends the
	// entry and reports it, which is how a later `getEntries()` in this session - and the next
	// `session_start` - sees it.
	api.appendEntry = function (customType, data) {
		if (typeof customType !== "string" || !customType) {
			throw new TypeError("api.appendEntry(customType, data): customType must be a non-empty string");
		}
		const result = hostJson(
			__host.appendEntry(customType, data === undefined ? undefined : JSON.stringify(data)),
		);
		return result === undefined ? undefined : result;
	};

	/**
	 * `dpi.sendMessage(message, options)`: an extension-injected message.
	 *
	 * The message reaches the transcript as a `custom_message` entry, which is what the original's
	 * `sendCustomMessage` appends when the agent is idle. `triggerTurn` and `deliverAs` steer a
	 * running turn in the original; this host appends, which is the idle path and the one an
	 * extension's background work uses.
	 */
	api.sendMessage = function (message, options) {
		if (!message || typeof message !== "object") {
			throw new TypeError("api.sendMessage(message): message must be an object");
		}
		const customType = message.customType;
		if (typeof customType !== "string" || !customType) {
			throw new TypeError("api.sendMessage(message): message.customType must be a non-empty string");
		}
		__host.appendCustomMessage(
			customType,
			JSON.stringify(message.content === undefined ? null : message.content),
			Boolean(message.display),
			message.details === undefined ? undefined : JSON.stringify(message.details),
		);
		note("message", customType);
	};

	// --- the returned surface ----------------------------------------------------------------

	/**
	 * The host's view: the handler table, the registrations, and the tools' execute functions.
	 *
	 * Called once, after the factory returns. `__host` is the only Rust object the prelude touches.
	 */
	globalThis.__api = api;
	globalThis.__snapshot = function () {
		return {
			handlers: handlers,
			tools: registrations.tools,
			commands: registrations.commands,
			flags: registrations.flags,
			shortcuts: registrations.shortcuts,
			markdownTransformers: registrations.markdownTransformers,
			toolRenderers: registrations.toolRenderers,
			messageRenderers: registrations.messageRenderers,
			entryRenderers: registrations.entryRenderers,
			mcpServers: registrations.mcpServers,
		};
	};

	/**
	 * Delivers one event to every handler registered for it.
	 *
	 * Sequential and awaited, because Pi's `emit` awaits each handler in registration order and lets the
	 * last non-undefined result win. A handler that throws is reported and the loop continues: Pi
	 * records the error against the extension and keeps dispatching, so one broken handler cannot
	 * disable the rest.
	 *
	 * Returns the list of replies, each `{ ok: true, value }` or `{ ok: false, error }`, so the host
	 * can report a failure without losing the replies from the handlers that succeeded.
	 */
	/**
	 * Boundary handlers read the drafts applied so far and the preview rebuilt after each one. The
	 * engine serialises events in Rust, so this state crosses on the bridge and is merged here.
	 */
	function injectBoundary(event) {
		if (event.type !== "turn_end" && event.type !== "agent_before_settle") return event;
		const text = typeof __host.boundary === "function" ? __host.boundary() : "";
		if (!text) return event;
		try {
			const state = JSON.parse(text);
			event.entries = state.entries;
			event.continue = state.continue;
			event.context = state.context;
		} catch {
			// A missing state is the base event, which the host builds before any handler ran.
		}
		return event;
	}

	globalThis.__emit = function (eventJson) {
		// A fresh context for this event: the host it reads is the one dispatching.
		if (globalThis.__ctxRefresh) globalThis.__ctxRefresh();
		const event = injectBoundary(JSON.parse(eventJson));
		const list = handlers[event.type] ? handlers[event.type].slice() : [];
		if (list.length === 0) return "[]";
		return (async function () {
			const replies = [];
			// One event object per handler, threaded through the list: Pi applies each handler's result
			// before the next one runs, so a `context` handler's pruning is visible to the handler after
			// it. Handing every handler the same pre-dispatch object would lose that.
			let current = event;
			for (const handler of list) {
				try {
					// The snapshot is what the original compares against, because a handler may answer
					// by editing `event.messages` in place instead of returning a replacement.
					const handed = JSON.stringify(current);
					const value = await handler(current, globalThis.__ctx);
					// `undefined` is Pi's "no opinion", and it must not become a `null` reply.
					if (value === undefined) {
						if (JSON.stringify(current) !== handed) {
							// An in-place edit is a real answer. Return the whole event so the host can
							// read the member that changed, whatever kind of event this was.
							replies.push({ ok: true, value: current });
						}
						continue;
					}
					// A replacement supersedes the object, so the next handler sees the new state.
					current = value;
					replies.push({ ok: true, value: value });
				} catch (error) {
					replies.push({
						ok: false,
						error: error && error.message ? String(error.message) : String(error),
						stack: error && error.stack ? String(error.stack) : undefined,
					});
				}
			}
			return JSON.stringify(replies, jsonReplacer);
		})();
	};

	/**
	 * Delivers one event to the handler at `index` only.
	 *
	 * The events whose handlers edit have to be dispatched one at a time: the host rebuilds the event
	 * from the running state between handlers, which is what makes a `tool_result` redaction visible
	 * to the handler after it. Running the whole list here would hand every handler the same object.
	 *
	 * Returns `null` when the extension has no handler at that index, which is how the host learns the
	 * list is exhausted, and otherwise one `{ ok, value }` or `{ ok: false, error }` entry.
	 */
	globalThis.__emitOne = function (eventJson, index) {
		if (globalThis.__ctxRefresh) globalThis.__ctxRefresh();
		const event = injectBoundary(JSON.parse(eventJson));
		const list = handlers[event.type] ? handlers[event.type].slice() : [];
		const handler = list[index];
		if (typeof handler !== "function") return "null";
		return (async function () {
			try {
				const handed = JSON.stringify(event);
				const value = await handler(event, globalThis.__ctx);
				if (value === undefined) {
					// An in-place edit is a real answer; `undefined` with no change is no opinion.
					if (JSON.stringify(event) !== handed) {
						return JSON.stringify({ ok: true, value: event }, jsonReplacer);
					}
					return JSON.stringify({ ok: true, value: null }, jsonReplacer);
				}
				return JSON.stringify({ ok: true, value: value }, jsonReplacer);
			} catch (error) {
				return JSON.stringify({
					ok: false,
					error: error && error.message ? String(error.message) : String(error),
					stack: error && error.stack ? String(error.stack) : undefined,
				});
			}
		})();
	};

	/**
	 * The event tags this extension has at least one handler for.
	 *
	 * Pi's `hasHandlers(tag)` reads the extension's handler table; the host asks for this because the
	 * table lives in here.
	 */
	globalThis.__handlerTags = function () {
		return JSON.stringify(Object.keys(handlers).filter((tag) => handlers[tag] && handlers[tag].length > 0));
	};

	/**
	 * Calls one of this extension's registered tools.
	 *
	 * A definition's `execute` is a function the host keeps, so it is the host that calls it: this is
	 * the same entry point a tool call from the model would take, minus the call id. The parameter list
	 * is Pi's `(toolCallId, params, signal, onUpdate, ctx)`; the context is the one the current
	 * dispatch built, and the abort signal is absent because nothing here is streaming.
	 */
	globalThis.__callTool = function (name, paramsJson) {
		if (globalThis.__ctxRefresh) globalThis.__ctxRefresh();
		return (async function () {
			const definition = registrations.tools[name];
			if (!definition) {
				return JSON.stringify({ ok: false, error: `no tool named \`${name}\` is registered` });
			}
			try {
				const value = await definition.execute(
					null,
					JSON.parse(paramsJson),
					undefined,
					undefined,
					globalThis.__ctx,
				);
				return JSON.stringify({ ok: true, value: value === undefined ? null : value }, jsonReplacer);
			} catch (error) {
				return JSON.stringify({
					ok: false,
					error: error && error.message ? String(error.message) : String(error),
					stack: error && error.stack ? String(error.stack) : undefined,
				});
			}
		})();
	};

	/**
	 * The registered commands that carry `getArgumentCompletions`.
	 *
	 * A name list rather than the functions: the host needs to know which rows to ask, and asking is
	 * `__argumentCompletions`.
	 */
	globalThis.__commandCompleterNames = function () {
		const names = Object.keys(registrations.commands).filter(
			(name) => typeof registrations.commands[name].getArgumentCompletions === "function",
		);
		return JSON.stringify({ ok: true, value: names });
	};

	/**
	 * One command's argument completions for `prefix`, `getArgumentCompletions(argumentPrefix)`.
	 *
	 * Pi accepts an array, `null`, or a promise of either; all three collapse to an array or `null`
	 * here so the host has one shape to read. An item is normalised to `{ value, label, description }`
	 * the way the palette's own items are, because a completer may return only `value`.
	 */
	globalThis.__argumentCompletions = function (name, prefix) {
		return (async function () {
			const definition = registrations.commands[name];
			if (!definition || typeof definition.getArgumentCompletions !== "function") {
				return JSON.stringify({ ok: true, value: null });
			}
			try {
				const items = await definition.getArgumentCompletions(String(prefix));
				if (!Array.isArray(items)) {
					return JSON.stringify({ ok: true, value: null });
				}
				return JSON.stringify({
					ok: true,
					value: items.map((item) => ({
						value: String(item.value),
						label: item.label === undefined ? String(item.value) : String(item.label),
						description: item.description === undefined ? undefined : String(item.description),
					})),
				});
			} catch (error) {
				return JSON.stringify({
					ok: false,
					error: error && error.message ? String(error.message) : String(error),
				});
			}
		})();
	};

	/**
	 * Runs one of this extension's registered commands, `/name <args>`.
	 *
	 * Pi's command handler is `(args, ctx)`; the command context's session control is not modelled
	 * here, so the handler receives the event context. Its answer is the handler's return value, and
	 * what a user sees is what it reported through `ctx.ui.notify`.
	 */
	globalThis.__callCommand = function (name, args) {
		if (globalThis.__ctxRefresh) globalThis.__ctxRefresh();
		return (async function () {
			const definition = registrations.commands[name];
			if (!definition || typeof definition.handler !== "function") {
				return JSON.stringify({ ok: false, error: `no command named \`${name}\` is registered` });
			}
			try {
				const value = await definition.handler(String(args), globalThis.__ctx);
				return JSON.stringify({ ok: true, value: value === undefined ? null : value }, jsonReplacer);
			} catch (error) {
				return JSON.stringify({
					ok: false,
					error: error && error.message ? String(error.message) : String(error),
					stack: error && error.stack ? String(error.stack) : undefined,
				});
			}
		})();
	};

	// --- the renderer bridge ----------------------------------------------------------------
	//
	// A registered renderer (`registerMessageRenderer`, `registerEntryRenderer`,
	// `registerToolRenderer`) answers a `@earendil-works/pi-tui` component, and only this VM can build
	// one: the renderer is a closure in this context. So the host asks for a row by name - through
	// `__host.uiRender`, or `Request::UiRender` on the extension's thread - and this table answers by
	// running the renderer here and recording what it returned as a tree (`pi_tui.js`'s
	// `serializeExtensionComponent`), which is plain JSON.
	//
	// A renderer that throws is treated exactly as one that returns `undefined`: Pi's
	// `CustomMessageComponent` wraps the call in `try { ... } catch { /* fall through */ }` and draws
	// its default row, so the answer is `{ none: true }` carrying the message for the log. A broken
	// renderer degrades one row; it does not break the transcript.

	/** The renderer table for a kind the host names, or `undefined` for an unknown kind. */
	function rendererTable(kind) {
		switch (String(kind)) {
			case "message":
				return registrations.messageRenderers;
			case "entry":
				return registrations.entryRenderers;
			case "tool":
				return registrations.toolRenderers;
			// A widget factory is asked the same way a renderer is: the host names the key and this
			// table answers the component it built. It is a separate table because a widget's factory
			// takes `(tui, theme)`, which the entry beside it wraps.
			case "widget":
				return widgetRenderers;
			// The custom components a factory installs. Each table has one entry, named after its
			// kind, so the host asks `render_extension("footer", "footer", ...)` and gets the
			// component's tree - the footer's factory is handed `footerData`, the others are not.
			case "footer":
				return { footer: function () { return factoryComponent("footer"); } };
			case "header":
				return { header: function () { return factoryComponent("header"); } };
			case "editor":
				return { editor: function () { return factoryComponent("editor"); } };
			default:
				return undefined;
		}
	}

	/** An error's message, for the `error` field of a refusal. */
	function errorMessage(error) {
		return error && error.message ? String(error.message) : String(error);
	}

	/** A binding's configured keys, as the original's `keyText` formats them. */
	function keyText(binding) {
		try {
			return String(JSON.parse(__host.tui("keyText", JSON.stringify({ binding: String(binding) }))) || "");
		} catch {
			return "";
		}
	}

	/** A binding's keys followed by a description, styled as the original's `keyHint`. */
	function keyHint(binding, description) {
		const theme = globalThis.__dpiTuiTheme;
		if (!theme) return `${keyText(binding)} ${description}`;
		return theme.fg("dim", keyText(binding)) + theme.fg("muted", ` ${description}`);
	}

	/** The `options` a renderer receives: the host's, plus the key hints the original adds. */
	function rendererOptions(raw) {
		const options = Object.assign({}, raw || {});
		if (options.expanded === undefined) options.expanded = false;
		if (options.outputPad === undefined) options.outputPad = 1;
		options.keyText = keyText;
		options.keyHint = keyHint;
		return options;
	}

	/**
	 * Runs the renderer registered for `name` and answers its component tree.
	 *
	 * `kind` is `"message"`, `"entry"`, `"tool"` or `"widget"`; `payloadJson` is the message/entry/tool
	 * object the original hands the renderer (a widget gets none), and `optionsJson` carries
	 * `expanded`, `outputPad` and `width`.
	 *
	 * Answers `{ tree }` when the renderer returned a component, and `{ none: true }` when it returned
	 * `undefined` or threw - the host draws its default row in either case, which is what Pi does.
	 * `missing: true` marks "no renderer of that name", so a host can tell that from "no opinion".
	 */
	globalThis.__runRenderer = function (kind, name, payloadJson, optionsJson) {
		const table = rendererTable(kind);
		const renderer = table ? table[String(name)] : undefined;
		if (typeof renderer !== "function") return JSON.stringify({ none: true, missing: true });
		let payload;
		try {
			payload = JSON.parse(
				payloadJson === undefined || payloadJson === null || payloadJson === ""
					? "null"
					: payloadJson,
			);
		} catch (error) {
			return JSON.stringify({
				none: true,
				error: `a ${kind} payload was not JSON: ${errorMessage(error)}`,
			});
		}
		let raw = {};
		if (optionsJson !== undefined && optionsJson !== null && optionsJson !== "") {
			try {
				raw = JSON.parse(optionsJson);
			} catch {
				raw = {};
			}
		}
		const options = rendererOptions(raw);
		// Several installed renderers size their own text from `process.stdout.columns` (pi-subagents'
		// `renderResult` does). The row's width is the honest answer, so it is published for the call:
		// a renderer that asks for the terminal width gets the width this row is being drawn at, which
		// is what a component would have been handed anyway.
		const stdout = globalThis.process && globalThis.process.stdout;
		if (stdout && typeof options.width === "number" && options.width > 0) {
			stdout.columns = Math.floor(options.width);
		}
		let component;
		try {
			component = renderer(payload, options, globalThis.__dpiTuiTheme);
		} catch (error) {
			return JSON.stringify({
				none: true,
				error: errorMessage(error),
				stack: error && error.stack ? String(error.stack) : undefined,
			});
		}
		if (component === undefined || component === null) return JSON.stringify({ none: true });
		if (typeof component.then === "function") {
			return JSON.stringify({
				none: true,
				error: `the ${kind} renderer for \`${name}\` returned a promise; Pi's renderers are synchronous`,
			});
		}
		try {
			const serialize = globalThis.__dpiTuiSerialize;
			if (typeof serialize !== "function") {
				return JSON.stringify({ none: true, error: "dpi-tui installed no tree serializer" });
			}
			return JSON.stringify({ tree: serialize(component, options) });
		} catch (error) {
			return JSON.stringify({
				none: true,
				error: errorMessage(error),
				stack: error && error.stack ? String(error.stack) : undefined,
			});
		}
	};

	/**
	 * Delivers one raw key sequence to the custom component of `kind`.
	 *
	 * A custom editor owns its input: `setEditorComponent` swaps in a component whose
	 * `handleInput(data)` decides what a keystroke means, and the built-in editor must not also see
	 * it. The host asks this from its input path, which is synchronous, so the answer is JSON text:
	 * `{ handled }` plus the component's own `getText()` when it has one (a submit reads it).
	 */
	globalThis.__runInput = function (kind, inputJson) {
		const component = factoryComponents[String(kind)];
		if (!component) return JSON.stringify({ none: true, missing: true });
		let input;
		try {
			input = JSON.parse(inputJson === undefined || inputJson === null ? "null" : inputJson);
		} catch {
			return JSON.stringify({ none: true, error: "the input was not JSON" });
		}
		try {
			const handled =
				typeof component.handleInput === "function" ? component.handleInput(input) : false;
			let text = null;
			if (typeof component.getText === "function") {
				const value = component.getText();
				text = value === undefined || value === null ? null : String(value);
			}
			return JSON.stringify({ handled: Boolean(handled), text });
		} catch (error) {
			return JSON.stringify({ none: true, error: errorMessage(error) });
		}
	};

	/** The types this extension has a renderer for, so a host can skip rows it cannot draw. */
	globalThis.__rendererTypes = function (kind) {
		const table = rendererTable(kind);
		return JSON.stringify(table ? Object.keys(table) : []);
	};

	/**
	 * Calls one function member of a provider this extension registered, answering an
	 * `{ ok, value }` / `{ ok: false, error }` envelope.
	 *
	 * The host calls this for the members it found behind a `{ $function }` marker: `streamSimple`,
	 * `stream`, `refreshModels`, an OAuth flow's callbacks, `images.<api>` and `classifiers.<api>`.
	 * The answer is JSON because that is all the host can read, so a provider's stream - an async
	 * iterator of assistant-message events - is drained here and answered as `{ events: [...] }`,
	 * which is the shape the port's translator already reads.
	 */
	globalThis.__callProvider = function (providerName, member, argumentsJson) {
		return (async function () {
			// A virtual model's router is registered under `<provider>/<id>`: the id is unique only
			// within its provider, so the pair is the key the host holds and the key the definition
			// was stored under.
			const virtual = registrations.virtualModels[providerName];
			const config = registrations.providers[providerName] || virtual;
			if (!config) {
				return JSON.stringify({
					ok: false,
					error: `no provider is registered as \`${providerName}\``,
				});
			}
			const parts = String(member).split(".");
			let target = config;
			for (const part of parts) {
				if (target === null || target === undefined) break;
				target = target[part];
			}
			if (typeof target !== "function") {
				return JSON.stringify({
					ok: false,
					error: `provider \`${providerName}\` has no function \`${member}\``,
				});
			}
			// A nested member (`oauth.login`) is written as a method of its own group, so `this` is
			// the group rather than the whole registration: that is how the original calls it too.
			const self = parts.length > 1 ? config[parts[0]] : config;
			try {
				const args = JSON.parse(argumentsJson);
				// A virtual model's `route(request, ctx)` takes the extension context as its second
				// argument, exactly as the original passes it. The host sends only the request, so the
				// context is built here, on the VM side that owns it.
				if (virtual && typeof globalThis.__makeContext === "function") {
					args.push(globalThis.__ctx || globalThis.__makeContext());
				}
				let value = await target.apply(self, args);
				if (isEventStream(value)) value = { events: await drainEvents(value) };
				return JSON.stringify({ ok: true, value: value === undefined ? null : value });
			} catch (error) {
				return JSON.stringify({
					ok: false,
					error: error && error.message ? String(error.message) : String(error),
					stack: error && error.stack ? String(error.stack) : undefined,
				});
			}
		})();
	};

	/**
	 * Drains a provider's stream to its terminal event, forwarding each event as it is produced.
	 *
	 * This is the streaming counterpart of `__callProvider`. The member returns an
	 * `AssistantMessageEventStream` and fills it over time (its own `streamSimple` is still running
	 * while this loop awaits), so each event is handed to the host through
	 * `__host.providerStreamEmit` the moment it crosses. The host translates it into its own
	 * `AssistantMessageEventStream` there and then, which is what the terminal UI renders
	 * token-by-token instead of after the call answers.
	 *
	 * A member that answers a finished list instead of a stream is still accepted - its events are
	 * forwarded in order - so the two shapes do not disagree about a provider.
	 */
	globalThis.__callProviderStream = function (providerName, member, argumentsJson, token) {
		return (async function () {
			const config = registrations.providers[providerName];
			if (!config) {
				return JSON.stringify({
					ok: false,
					error: `no provider is registered as \`${providerName}\``,
				});
			}
			const parts = String(member).split(".");
			let target = config;
			for (const part of parts) {
				if (target === null || target === undefined) break;
				target = target[part];
			}
			if (typeof target !== "function") {
				return JSON.stringify({
					ok: false,
					error: `provider \`${providerName}\` has no function \`${member}\``,
				});
			}
			const self = parts.length > 1 ? config[parts[0]] : config;
			try {
				const args = JSON.parse(argumentsJson);
				const value = await target.apply(self, args);
				if (isEventStream(value)) {
					while (true) {
						const next = await value.next();
						if (next.done) break;
						emitProviderEvent(token, next.value);
						const type = next.value && next.value.type;
						if (type === "done" || type === "error") break;
					}
				} else {
					// An adapter that answered its whole list synchronously: forward the events in
					// order, which is the same sequence a stream would have yielded.
					const events = Array.isArray(value)
						? value
						: value && Array.isArray(value.events)
							? value.events
							: null;
					if (!events) {
						throw new Error(
							`provider \`${providerName}\` \`${member}\` did not answer an event stream`,
						);
					}
					for (const event of events) emitProviderEvent(token, event);
				}
				return JSON.stringify({ ok: true, value: null });
			} catch (error) {
				return JSON.stringify({
					ok: false,
					error: error && error.message ? String(error.message) : String(error),
					stack: error && error.stack ? String(error.stack) : undefined,
				});
			}
		})();
	};

	/** Hands one event of a streaming provider member to the host, in order. */
	function emitProviderEvent(token, event) {
		try {
			__host.providerStreamEmit(token, JSON.stringify(event));
		} catch {
			// The host is gone (a stop raced the call); there is nowhere left to deliver this event.
		}
	}

	/** Whether a value is the assistant-message event stream a provider answers with. */
	function isEventStream(value) {
		return (
			value !== null &&
			typeof value === "object" &&
			typeof value.next === "function" &&
			typeof value.push === "function"
		);
	}

	/**
	 * Drains a provider's stream to its terminal event.
	 *
	 * The stream settles itself when it pushes `done`/`error`; a stream that stops without one is
	 * ended here, so a provider that forgets the terminal event does not leave the host waiting.
	 */
	async function drainEvents(stream) {
		const events = [];
		while (true) {
			const next = await stream.next();
			if (next.done) break;
			events.push(next.value);
			const type = next.value && next.value.type;
			if (type === "done" || type === "error") break;
		}
		return events;
	}

	/**
	 * `JSON.stringify`'s replacer, which refuses what JSON cannot carry.
	 *
	 * Pi's handlers return plain data; a reply containing a function or a cycle is a bug in the
	 * extension, and saying so beats `TypeError: Converting circular structure to JSON` with no
	 * extension name attached.
	 */
	function jsonReplacer(key, value) {
		if (typeof value === "function") {
			throw new TypeError(
				`a reply cannot contain a function (at "${key}"); replies are JSON`,
			);
		}
		if (typeof value === "bigint") {
			throw new TypeError(`a reply cannot contain a BigInt (at "${key}")`);
		}
		return value;
	}

	/**
	 * Builds `__ctx`, the extension context Pi hands to every handler.
	 *
	 * Only the members that do not need the live UI are present. `hasUI` is false and `ui` is absent,
	 * which is what Pi's headless modes expose; an extension that checks `ctx.hasUI` - as the
	 * documentation tells it to - behaves correctly rather than crashing.
	 */
	/**
	 * Rebuilds the context for one event.
	 *
	 * Called per event rather than once, because the host answers for the dispatch in flight: `cwd`,
	 * `mode` and the idle/trust flags are the caller's, and a load-time snapshot would report the host
	 * that loaded the extension instead of the one asking the question.
	 */
	globalThis.__makeContext = function () {
		globalThis.__ctx = {
			get cwd() {
				return __host.cwd();
			},
			get mode() {
				return __host.mode();
			},
			// Pi's `hasUI` is whether a dialog can be shown, which is the mode's answer and not a
			// constant: a print run has a `ui` whose `notify` draws nothing.
			get hasUI() {
				return __host.hasUI();
			},
			get model() {
				return hostJson(__host.currentModel());
			},
			// `ctx.scopedModels`: the session's live `--models` cycle list, `{ model, thinkingLevel }`
			// per entry. A getter rather than a snapshot, because `/scoped-models` replaces the list
			// while the session runs and an extension that reads it after the change must see it.
			get scopedModels() {
				const scoped = hostJson(__host.scopedModels());
				return Array.isArray(scoped) ? scoped : [];
			},
			get thinkingLevel() {
				return __host.getThinkingLevel();
			},
			isIdle: function () {
				return __host.isIdle();
			},
			isProjectTrusted: function () {
				return __host.isProjectTrusted();
			},
			hasPendingMessages: function () {
				return __host.hasPendingMessages();
			},
			getContextUsage: function () {
				return hostJson(__host.getContextUsage());
			},
			getSystemPrompt: function () {
				return __host.getSystemPrompt();
			},
			abort: function () {
				__host.abort();
			},
			shutdown: function () {
				__host.shutdown();
			},
			compact: function (options) {
				__host.compact(options);
			},
			// `ctx.signal`: the abort signal for the run in flight. An extension passes it to its own
			// fetches and timers, so it must answer an `AbortSignal`-shaped object whose `aborted` flips
			// when the host aborts. The flip is checked here rather than pushed, because this side has no
			// event loop to push through.
			get signal() {
				const host = __host;
				const controller = {
					aborted: false,
					reason: undefined,
					_listeners: [],
					addEventListener(name, listener) {
						if (name === "abort") this._listeners.push(listener);
					},
					removeEventListener(name, listener) {
						this._listeners = this._listeners.filter((entry) => entry !== listener);
					},
					throwIfAborted() {
						if (this.aborted) throw this.reason;
					},
				};
				Object.defineProperty(controller, "aborted", {
					get() {
						return host.isAborted ? Boolean(host.isAborted()) : false;
					},
				});
				return controller;
			},
			getActiveTools: function () {
				return api.getActiveTools();
			},
			getAllTools: function () {
				return api.getAllTools();
			},
			getThinkingLevel: function () {
				return api.getThinkingLevel();
			},
			// `ctx.ui`: the extension's view of the interface.
			//
			// Every member Pi documents exists. The ones that *set* something (status, widget, title,
			// working message, editor text) record state the host reads and the interactive renderer
			// draws; the ones that *ask* (select, confirm, input, editor, custom) go to the host as a
			// dialog request, which a headless run answers with the cancel answer and the interactive
			// mode answers with the user's choice. Nothing is a no-op that silently drops a call,
			// because an extension that draws a footer expects it to appear.
			ui: {
				// `ctx.ui.theme`: the painting functions a handler styles its own line with. The theme is
				// `pi_tui.js`'s, which asks the host for a token's open and close sequences, so a status
				// line an extension draws is the colour the transcript is drawn in. It is a getter
				// because the module that owns it is evaluated after this file.
				get theme() {
					return globalThis.__dpiTuiTheme;
				},
				notify: function (message, type) {
					__host.notify(String(message), type === undefined ? "info" : String(type));
				},
				setStatus: function (key, text) {
					__host.uiSet("status", String(key), text === undefined ? "" : String(text));
				},
				setWidget: function (key, content, options) {
					const name = String(key);
					// One key is one widget: string lines, a component factory, or absent. Setting either
					// form has to drop the other, and `undefined` has to drop whichever is there. The
					// bridge keeps a widget's body in the row's *name* (`widget:<key>/<lines>`), so a
					// clear is its own call: passing an empty body only names the bare row, which would
					// leave the previous body's row on screen forever.
					__host.uiSet("widget:" + name, "", "");
					__host.uiSet("widgetFactory", name, "");
					if (content === undefined) {
						widgetFactories.delete(name);
						delete widgetRenderers[name];
						return;
					}
					// A component factory is kept here: the host asks for the component it draws rather
					// than receiving a function it cannot hold. The row's value is the options JSON,
					// which is where `placement` lives; the factory itself is reachable through the
					// renderer bridge's `kind: "widget"` table.
					if (typeof content === "function") {
						widgetFactories.set(name, { factory: content, options: options || {} });
						widgetRenderers[name] = function () {
							return content(widgetTui, globalThis.__dpiTuiTheme);
						};
						__host.uiSet("widgetFactory", name, JSON.stringify(options || {}));
						return;
					}
					widgetFactories.delete(name);
					delete widgetRenderers[name];
					const lines = Array.isArray(content) ? content.map(String).join("\n") : String(content);
					__host.uiSet("widget:" + name, lines, JSON.stringify(options || {}));
				},
				setFooter: function (factory) {
					resetFactoryComponent("footer");
					if (typeof factory === "function") {
						widgetFactories.set("__footer__", { factory, options: {} });
						__host.uiSet("footerFactory", "", "1");
					} else {
						widgetFactories.delete("__footer__");
						__host.uiSet("footerFactory", "", "");
					}
				},
				setHeader: function (factory) {
					resetFactoryComponent("header");
					if (typeof factory === "function") {
						widgetFactories.set("__header__", { factory, options: {} });
						__host.uiSet("headerFactory", "", "1");
					} else {
						widgetFactories.delete("__header__");
						__host.uiSet("headerFactory", "", "");
					}
				},
				setEditorComponent: function (factory) {
					resetFactoryComponent("editor");
					if (typeof factory === "function") {
						widgetFactories.set("__editor__", { factory, options: {} });
						__host.uiSet("editorFactory", "", "1");
					} else {
						widgetFactories.delete("__editor__");
						__host.uiSet("editorFactory", "", "");
					}
				},
				setTitle: function (title) {
					__host.uiSet("title", "", String(title));
				},
				setWorkingMessage: function (message) {
					__host.uiSet("workingMessage", "", message === undefined ? "" : String(message));
				},
				setWorkingVisible: function (visible) {
					__host.uiSet("workingVisible", "", visible === false ? "0" : "1");
				},
				setWorkingIndicator: function (options) {
					__host.uiSet("workingIndicator", "", JSON.stringify(options === undefined ? null : options));
				},
				setHiddenThinkingLabel: function (label) {
					__host.uiSet("hiddenThinkingLabel", "", label === undefined ? "" : String(label));
				},
				pasteToEditor: function (text) {
					__host.uiSet("editorPaste", "", String(text));
				},
				setEditorText: function (text) {
					__host.uiSet("editorText", "", String(text));
				},
				getEditorText: function () {
					return __host.uiGet("editorText", "");
				},
				// The theme registry. `getAllThemes` answers every selectable theme as `{ name, path }`
				// (a generated or in-memory theme has no path), and `getTheme` answers one as data:
				// `{ name, path, appearance, colorMode, colors }`, where `colors` maps each theme token
				// to its hex. The original's `Theme` carries painting functions instead, which cannot
				// cross this boundary; the token table is what those functions would paint.
				getAllThemes: function () {
					const themes = hostJson(__host.uiThemes());
					return Array.isArray(themes) ? themes : [];
				},
				getTheme: function (name) {
					const theme = hostJson(__host.uiTheme(String(name)));
					return theme === null ? undefined : theme;
				},
				// Accepts a name or a theme object this context answered, which is how the original
				// lets an extension read a theme and switch back to it. A successful switch is applied
				// and persisted; the answer is the original's `{ success, error? }`.
				setTheme: function (theme) {
					const name = theme && typeof theme === "object" ? theme.name : theme;
					if (typeof name !== "string" || !name) {
						throw new TypeError("ui.setTheme(theme): theme must be a name or a theme object");
					}
					const result = hostJson(__host.uiSetTheme(name));
					return result === undefined ? { success: false, error: "UI not available" } : result;
				},
				// `ctx.ui.getEditorComponent()`: the factory `setEditorComponent` installed, or
				// `undefined` while the default editor is in use. It answers the function itself, as
				// the original does, so an extension can wrap it and set the wrapper back. A widget
				// factory is never reported here: only the editor slot is an editor.
				getEditorComponent: function () {
					const entry = widgetFactories.get("__editor__");
					return entry && typeof entry.factory === "function" ? entry.factory : undefined;
				},
				onTerminalInput: function (handler) {
					const token = nextUiToken;
					nextUiToken += 1;
					terminalInputHandlers.set(token, handler);
					__host.uiTerminalInputSubscribe(token);
					return function off() {
						terminalInputHandlers.delete(token);
						__host.uiTerminalInputUnsubscribe(token);
					};
				},
				addAutocompleteProvider: function (factory) {
					autocompleteProviders.push(factory);
				},
				// Tool output expansion and a forced redraw: the two members a widget-drawing extension
				// calls on every state change. `requestRender` is what makes a widget it just re-set
				// appear without waiting for the next keystroke.
				setToolsExpanded: function (expanded) {
					__host.uiSet("toolsExpanded", "", expanded === false ? "0" : "1");
				},
				getToolsExpanded: function () {
					return __host.uiGet("toolsExpanded", "") === "1";
				},
				requestRender: function () {
					__host.uiSet("renderRequest", "", String(Date.now()));
				},
				select: function (title, options, opts) {
					return uiDialog("select", { title: String(title), options: (options || []).map(String), opts: opts || {} });
				},
				confirm: function (title, message, opts) {
					return uiDialog("confirm", { title: String(title), message: String(message), opts: opts || {} });
				},
				input: function (title, placeholder, opts) {
					return uiDialog("input", {
						title: String(title),
						placeholder: placeholder === undefined ? "" : String(placeholder),
						opts: opts || {},
					});
				},
				editor: function (title, prefill) {
					return uiDialog("editor", { title: String(title), prefill: prefill === undefined ? "" : String(prefill), opts: {} });
				},
				custom: function (factory, options) {
					const token = nextUiToken;
					nextUiToken += 1;
					widgetFactories.set("__custom__:" + token, { factory, options: options || {} });
					return uiDialog("custom", { token, opts: options || {} });
				},
			},
			// `ctx.sessionManager`: Pi's `ReadonlySessionManager`, member for member.
			//
			// The transcript itself comes from the host; the tree operations are derived here from the
			// entries' own `id`/`parentId`, which is exactly how the original's manager computes them
			// (a branch is the parent chain from the leaf, the tree is the parent map).
			sessionManager: {
				getEntries: function () {
					return JSON.parse(__host.sessionEntries());
				},
				getSessionId: function () {
					const id = __host.sessionId();
					return id === "" ? undefined : id;
				},
				getSessionFile: function () {
					const file = __host.sessionFile();
					return file === "" ? undefined : file;
				},
				getCwd: function () {
					return __host.cwd();
				},
				getSessionDir: function () {
					const file = __host.sessionFile();
					if (file === "") return undefined;
					const index = file.lastIndexOf("/");
					return index < 0 ? undefined : file.slice(0, index);
				},
				getHeader: function () {
					const header = hostJson(__host.sessionProjection());
					return header && header.header ? header.header : null;
				},
				getLeafId: function () {
					const entries = this.getEntries();
					return entries.length === 0 ? null : entries[entries.length - 1].id;
				},
				getLeafEntry: function () {
					const entries = this.getEntries();
					return entries.length === 0 ? undefined : entries[entries.length - 1];
				},
				getEntry: function (id) {
					return this.getEntries().find((entry) => entry.id === id);
				},
				getLabel: function (id) {
					const entry = this.getEntry(id);
					return entry ? entry.label : undefined;
				},
				// The parent chain from the leaf to the root, oldest first, which is the branch a
				// compaction or a summary walks.
				getBranch: function () {
					const entries = this.getEntries();
					const byId = new Map(entries.map((entry) => [entry.id, entry]));
					const branch = [];
					let current = entries.length === 0 ? undefined : entries[entries.length - 1];
					const seen = new Set();
					while (current) {
						if (seen.has(current.id)) break;
						seen.add(current.id);
						branch.unshift(current);
						current = current.parentId ? byId.get(current.parentId) : undefined;
					}
					return branch;
				},
				buildContextEntries: function () {
					return this.getBranch();
				},
				// The same list under the name `pi-subagents` calls it by: Pi exports both spellings and
				// an extension that predates the rename uses this one.
				buildSessionContext: function () {
					return this.getBranch();
				},
				// `{ id: entry, children: [...] }` from the root, which is what a tree view draws.
				getTree: function () {
					const entries = this.getEntries();
					const byId = new Map(entries.map((entry) => [entry.id, entry]));
					const roots = [];
					const nodes = new Map(entries.map((entry) => [entry.id, { id: entry.id, entry, children: [] }]));
					for (const entry of entries) {
						const node = nodes.get(entry.id);
						const parent = entry.parentId ? nodes.get(entry.parentId) : undefined;
						if (parent) parent.children.push(node);
						else roots.push(node);
					}
					return roots;
				},
				getSessionName: function () {
					return hostJson(__host.getSessionName());
				},
				// The conversation a request is built from, `buildSessionProjection()`.
				buildSessionProjection: function () {
					return hostJson(__host.sessionProjection());
				},
			},
			modelRegistry: {
				// `find(provider, id)`: one model from the runtime's own catalog, or `undefined`.
				//
				// `pi-commandcode-provider` asks this at session start to find out whether the host's
				// selection is its registered transport (`registered.api`), and rebinds it when it is
				// not. Answering from the runtime is what makes that comparison honest: the model
				// returned is the one the session would dispatch, `api` member included.
				find: findModel,
				getModel: findModel,
				// `getModels(provider)` / `list()`: the runtime's chat catalog.
				getModels: listModels,
				list: function () {
					return listModels(undefined);
				},
				// `hasConfiguredAuth(model)`: whether the provider has a credential resolved for it.
				hasConfiguredAuth: function (model) {
					return __host.modelHasConfiguredAuth(JSON.stringify(model || null));
				},
				// `complete(model, request, options)`: one non-streamed response. The host blocks this
				// thread while the transport runs, which is what awaiting the original's promise means
				// from inside one handler.
				complete: function (model, request, options) {
					const result = hostJson(
						__host.modelComplete(
							JSON.stringify(model || null),
							JSON.stringify(request || null),
							options === undefined ? undefined : JSON.stringify(options),
						),
					);
					return result === undefined ? undefined : result;
				},
				// `find(provider, id)`: one model from the runtime's own catalog, or `undefined`.
				//
				// `pi-commandcode-provider` asks this at session start to find out whether the host's
				// selection is its registered transport (`registered.api`), and rebinds it when it is
				// not. Answering from the runtime is what makes that comparison honest: the model
				// returned is the one the session would dispatch, `api` member included.
				find: function (provider, id) {
					const model = hostAnswer(__host.modelFind(String(provider || ""), String(id || "")));
					return model === null ? undefined : model;
				},
				getModel: function (provider, id) {
					return ctx.modelRegistry.find(provider, id);
				},
				// `getModels(provider)` / `list()`: the runtime's chat catalog.
				getModels: function (provider) {
					const models = hostAnswer(
						__host.modelList(provider === undefined ? undefined : String(provider)),
					);
					return Array.isArray(models) ? models : [];
				},
				list: function () {
					return ctx.modelRegistry.getModels(undefined);
				},
			},
		};
		globalThis.__ctxRefresh = globalThis.__makeContext;
		return globalThis.__ctx;
	};
})();

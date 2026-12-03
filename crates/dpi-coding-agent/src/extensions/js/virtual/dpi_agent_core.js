// `@earendil-works/pi-agent-core`, in the part an extension touches: the `Agent` shape and its types.
//
// A subagent extension builds an `Agent` over a model and a tool set and runs it. The types
// (`AgentMessage`, `AgentTool`, `AgentToolResult`, `StreamFn`, `ThinkingLevel`) are compile-time in
// TypeScript and have no run-time value, so the module exports no binding for them; what it exports
// is the two things an extension actually constructs.
//
// The agent loop itself is `pi-agent`'s, in Rust, and a JavaScript extension cannot own a second one.
// `Agent` here is therefore a thin handle: it records the options it was built with and runs a turn
// through the host, which is the session's own agent. That is the same conclusion `dpi-ai`'s
// transport reaches - one loop, one transport, and extensions describe rather than implement.
"use strict";

(function () {
	const R = globalThis.__dpiRuntime;
	if (!R) throw new Error("virtual/dpi_agent_core.js requires modules.js");

	/** The thinking levels the agent accepts, which is also the order it ranks them in. */
	const THINKING_LEVELS = ["off", "minimal", "low", "medium", "high", "xhigh", "max"];

	/**
	 * `Agent`: the options it was built with, and a `run` that asks the host for one turn.
	 *
	 * The fields are the original's (`model`, `systemPrompt`, `tools`, `messages`, `thinkingLevel`)
	 * because an extension reads them back to clone or extend an agent.
	 */
	class Agent {
		constructor(options) {
			const settings = options || {};
			this.model = settings.model;
			this.systemPrompt = settings.systemPrompt;
			this.tools = settings.tools || [];
			this.messages = settings.messages || [];
			this.thinkingLevel = settings.thinkingLevel || "medium";
			this.streamFn = settings.streamFn;
			this.listeners = new Map();
			this._aborted = false;
		}

		on(event, listener) {
			const list = this.listeners.get(event) || [];
			list.push(listener);
			this.listeners.set(event, list);
			return this;
		}

		off(event, listener) {
			const list = this.listeners.get(event) || [];
			this.listeners.set(event, list.filter((entry) => entry !== listener));
			return this;
		}

		emit(event, payload) {
			for (const listener of (this.listeners.get(event) || []).slice()) listener(payload);
		}

		abort() {
			this._aborted = true;
			this.emit("abort", {});
		}

		async run(prompt) {
			this._aborted = false;
			this.emit("agent_start", {});
			return R.host.runAgent
				? JSON.parse(R.host.runAgent(JSON.stringify({ prompt, messages: this.messages })))
				: null;
		}
	}

	const piAgentCoreModule = {
		Agent,
		THINKING_LEVELS,
		thinkingLevels: THINKING_LEVELS,
	};
	piAgentCoreModule.default = piAgentCoreModule;
	R.install("dpi-agent-core", piAgentCoreModule);
	globalThis.__dpiAgentCore = piAgentCoreModule;
})();

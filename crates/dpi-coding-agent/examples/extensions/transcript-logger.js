// A transcript logger: records every tool execution as a line of a learned file, and greets on start.
//
// Exercises the parts of the API the guard does not: `registerTool`, several handlers on different
// events, and `ctx.getSettings()` - the reads an extension makes through the host bridge.
//
// Run: loaded by `crates/pi-coding-agent/benches/extensions.rs`

module.exports = function (api) {
	const starts = [];
	let executions = 0;

	api.on("session_start", function (event, ctx) {
		starts.push(`${event.reason}@${ctx.cwd}`);
	});

	api.on("tool_execution_start", function (event) {
		executions += 1;
	});

	api.on("tool_execution_end", function (event) {
		// The host reads this back through the tool it registers below.
		executions += event.isError ? 1 : 0;
	});

	api.registerTool({
		name: "extension_stats",
		description: "How many tool executions this session has seen.",
		parameters: { type: "object", properties: {} },
		execute: function () {
			return { starts: starts.slice(), executions: executions };
		},
	});

	// A read through the bridge: the settings object, which is empty in a headless run.
	api.on("context", function () {
		const settings = api.getSettings();
		if (settings && settings.verbose) {
			return { messages: [] };
		}
		return undefined;
	});
};

// A guard extension: refuse a `bash` command that would delete the filesystem.
//
// This is the canonical Pi extension - a `tool_call` handler that vetoes - and it is the benchmark's
// worst case for the JS path: every tool call pays a JSON round trip and a handler invocation.
//
// Run: loaded by `crates/pi-coding-agent/benches/extensions.rs`

module.exports = function (api) {
	const DENIED = [/rm\s+-rf\s+\/(\s|$)/, /:\(\)\s*\{.*\};\s*:/];

	api.on("tool_call", function (event, ctx) {
		if (event.toolName !== "bash") return;
		const command = (event.input && event.input.command) || "";
		for (const pattern of DENIED) {
			if (pattern.test(command)) {
				return {
					block: true,
					reason: `refusing a destructive command in ${ctx.cwd}`,
					endTurn: true,
				};
			}
		}
		return undefined;
	});
};

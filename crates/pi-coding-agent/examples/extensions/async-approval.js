// An async extension: every handler is `async` and awaits, including a `Promise.all` over several
// awaits and a rejection caught by `try`/`catch`.
//
// This is the load-bearing case for the engine's job-queue driving. If `await` did not settle, the
// handlers would never answer and this extension would be stuck at its first event.
//
// Run: loaded by `crates/pi-coding-agent/benches/extensions.rs` and by the integration test.

module.exports = function (api) {
	api.on("tool_call", async function (event, ctx) {
		// Awaiting inside a handler must work, as it does in Pi.
		await null;
		if (event.toolName !== "bash") return undefined;
		const command = (event.input && event.input.command) || "";
		const checked = await Promise.all([/\bnpm publish\b/.test(command), /--force\b/.test(command)]);
		if (checked[0] && checked[1]) {
			return { block: true, reason: "refusing a forced publish" };
		}
		return undefined;
	});

	api.on("tool_result", async function (event) {
		try {
			await Promise.reject(new Error("deliberate"));
		} catch {
			// A caught rejection is not a failed handler: the reply is still produced.
		}
		if (!event.isError) return undefined;
		return { output: event.output };
	});
};

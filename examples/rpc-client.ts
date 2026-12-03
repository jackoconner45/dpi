/**
 * Run one prompt through a Pi RPC child process.
 *
 * Build the coding-agent package first, then run:
 * node examples/rpc-client.ts "Explain this repository"
 */

import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import { RpcClient } from "@dpi/coding-agent";

const exampleDirectory = dirname(fileURLToPath(import.meta.url));
const prompt = process.argv.slice(2).join(" ") || "Explain this repository in one paragraph.";

const client = new RpcClient({
	// The dpi binary from the release archive or a source build; set DPI_BIN when it is not on PATH.
	cliPath: process.env.DPI_BIN ?? "dpi",
	args: ["--no-session"],
});

const unsubscribe = client.onEvent((event) => {
	if (event.type === "message_update" && event.assistantMessageEvent.type === "text_delta") {
		process.stdout.write(event.assistantMessageEvent.delta);
	} else if (event.type === "tool_execution_start") {
		process.stderr.write(`\n[tool: ${event.toolName}]\n`);
	}
});

try {
	await client.start();
	await client.promptAndWait(prompt);
	process.stdout.write("\n");
} finally {
	unsubscribe();
	await client.stop();
}

/**
 * Bash Spawn Hook Example
 *
 * Adjusts command, cwd, and env before execution.
 *
 * Usage:
 *   dpi -e ./bash-spawn-hook.ts
 */

import type { ExtensionAPI } from "@dpi/coding-agent";
import { createBashTool } from "@dpi/coding-agent";

export default function (dpi: ExtensionAPI) {
	const cwd = process.cwd();

	const bashTool = createBashTool(cwd, {
		spawnHook: ({ command, cwd, env }) => ({
			command: `source ~/.profile\n${command}`,
			cwd,
			env: { ...env, DPI_SPAWN_HOOK: "1" },
		}),
	});

	dpi.registerTool({
		...bashTool,
		execute: async (id, params, signal, onUpdate, _ctx) => {
			return bashTool.execute(id, params, signal, onUpdate);
		},
	});
}

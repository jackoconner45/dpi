// Records which extension hooks the host dispatched, into $HOOK_LOG.
//
// Loaded by tools/parity/check-extensions.sh through a scratch agent directory: the port and the
// original both load it, run one tool-call turn and one command, and the two logs must match line
// for line. A hook the host silently drops shows up as a missing line rather than as a passing test.
import * as fs from "node:fs";

const LOG = process.env.HOOK_LOG || "/tmp/parity/hook.log";

function note(line) {
    try {
        fs.appendFileSync(LOG, line + "\n");
    } catch {
        // Recording is the whole point; nothing to do if the file cannot be written.
    }
}

export default function (pi) {
    note("factory");
    pi.on("session_start", (event) => note("session_start:" + (event && event.reason ? event.reason : "?")));
    pi.on("tool_call", (event) => note("tool_call:" + event.toolName));
    pi.on("tool_result", (event) => note("tool_result:" + event.toolName + ":" + (event.isError ? "error" : "ok")));
    pi.on("turn_end", () => note("turn_end"));
    pi.registerCommand("hookprobe", {
        description: "Record a command dispatch",
        handler: async (_args, ctx) => {
            note("command");
            if (ctx && ctx.ui && ctx.ui.notify) ctx.ui.notify("hookprobe ran");
        },
    });
}

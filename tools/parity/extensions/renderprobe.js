// Proves the message-renderer bridge: an extension draws its own transcript row.
//
// The command sends a custom message through `pi.sendMessage`; the renderer registered for that
// `customType` answers a `Text` component, which the host must draw instead of the default
// `[customType]` row. Run with tools/parity/check-extensions.sh --render.
import { Text } from "@earendil-works/pi-tui";

export default function (pi) {
    pi.registerMessageRenderer("renderprobe", (message, options, theme) => {
        const body = typeof message.content === "string" ? message.content : "(blocks)";
        return new Text(theme.fg("accent", "RENDERED:") + body, options.outputPad || 1, 0);
    });
    pi.registerEntryRenderer("renderentry", (entry, options, theme) => {
        return new Text(theme.fg("accent", "ENTRY:") + JSON.stringify(entry.data), options.outputPad || 1, 0);
    });
    pi.registerCommand("renderprobe", {
        description: "Send a custom message this extension renders itself",
        handler: async () => {
            pi.sendMessage({
                customType: "renderprobe",
                content: "hello from the extension",
                display: true,
                details: { probe: true },
            });
            pi.appendEntry("renderentry", { status: "done" });
        },
    });
}

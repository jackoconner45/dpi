/**
 * The session-backed extension API members, exercised for parity.
 *
 * `pi.sendUserMessage`, `pi.setModel`, `pi.unregisterProvider`, `pi.unregisterVirtualModel`,
 * `ctx.scopedModels`, and the theme members of `ctx.ui` (`getAllThemes`, `getTheme`, `setTheme`,
 * `getEditorComponent`). Each answer is written with `ctx.ui.notify`, so the transcript is what the
 * two binaries are compared on: the same calls, the same reported facts.
 *
 * Run with `tools/parity/check-api-members.sh`.
 */

export default function (pi) {
	pi.registerCommand("apiprobe", {
		description: "Exercise the session-backed API members",
		handler: async (args, ctx) => {
			// --- ctx.scopedModels ---------------------------------------------------------
			const scoped = ctx.scopedModels;
			ctx.ui.notify(
				`probe scoped:${scoped.length}:${scoped.map((entry) => `${entry.model.id}:${entry.thinkingLevel ?? "-"}`).join("|")}`,
				"info",
			);

			// --- ctx.ui themes ------------------------------------------------------------
			const themes = ctx.ui.getAllThemes();
			ctx.ui.notify(
				`probe themes:${themes.some((theme) => theme.name === "dark")}:${themes.every((theme) => typeof theme.name === "string")}`,
				"info",
			);
			const dark = ctx.ui.getTheme("dark");
			ctx.ui.notify(
				`probe getTheme:${dark ? dark.name : "none"}:${dark && dark.colors ? typeof dark.colors.accent : "no-colors"}`,
				"info",
			);
			ctx.ui.notify(`probe missing:${ctx.ui.getTheme("no-such-theme") === undefined}`, "info");
			const applied = ctx.ui.setTheme("light");
			ctx.ui.notify(`probe setTheme:${JSON.stringify(applied)}`, "info");
			const restored = ctx.ui.setTheme(dark);
			ctx.ui.notify(`probe restore:${JSON.stringify(restored)}`, "info");

			// --- ctx.ui.getEditorComponent ------------------------------------------------
			ctx.ui.notify(`probe editor:${ctx.ui.getEditorComponent() === undefined}`, "info");

			// --- pi.unregisterProvider / pi.unregisterVirtualModel ------------------------
			pi.unregisterProvider("no-such-provider");
			pi.unregisterVirtualModel("no-such-provider", "no-such-model");
			ctx.ui.notify("probe unregister:ok", "info");

			// --- pi.setModel --------------------------------------------------------------
			const current = ctx.model;
			const changed = await pi.setModel(current);
			ctx.ui.notify(`probe setModel:${changed}`, "info");

			// --- pi.sendUserMessage -------------------------------------------------------
			pi.sendUserMessage("probe user message");
			ctx.ui.notify("probe sendUserMessage:ok", "info");
		},
	});
}

/**
 * A custom footer, exercised for parity.
 *
 * `ctx.ui.setFooter(factory)` installs a component the mode draws in place of its built-in footer.
 * The probe installs one from `session_start` (so it is there on the first frame), and its `/footerprobe`
 * command toggles it so a run shows both the custom and the restored built-in footer.
 *
 * The footer itself is deliberately simple but uses everything a real one does: the theme, the
 * `footerData` reads (`getGitBranch`, `getExtensionStatuses`, `onBranchChange`) and a width-aware
 * layout.
 */

export default function (pi) {
	let installed = false;

	const install = (ctx) => {
		ctx.ui.setFooter((tui, theme, footerData) => {
			// A footer that repaints on a branch change: the subscribe has to exist and answer an
			// unsubscribe, and it must be registered once - a factory called per frame would pile up.
			const unsubscribe = footerData.onBranchChange(() => tui.requestRender());
			let renders = 0;
			return {
				dispose: unsubscribe,
				invalidate() {},
				render(width) {
					renders += 1;
					const branch = footerData.getGitBranch() || "no-branch";
					const statuses = Array.from(footerData.getExtensionStatuses().entries())
						.map(([key, text]) => `${key}=${text}`)
						.join(",");
					const left = theme.fg("dim", `probe footer branch=${branch} statuses=[${statuses}]`);
					const right = theme.fg("muted", `renders=${renders > 0 ? ">0" : "0"}`);
					const pad = Math.max(1, width - 34 - 12);
					return [`${left}${" ".repeat(pad)}${right}`];
				},
			};
		});
		ctx.ui.setStatus("probe", "status-from-probe");
	};

	pi.on("session_start", (_event, ctx) => {
		install(ctx);
		installed = true;
	});

	pi.registerCommand("footerprobe", {
		description: "Toggle the custom footer",
		handler: async (_args, ctx) => {
			if (installed) {
				ctx.ui.setFooter(undefined);
				installed = false;
				ctx.ui.notify("probe footer: restored built-in", "info");
			} else {
				install(ctx);
				installed = true;
				ctx.ui.notify("probe footer: installed custom", "info");
			}
		},
	});
}

/**
 * A custom header, exercised for parity.
 *
 * `ctx.ui.setHeader(factory)` replaces the startup header (logo, version, key hints) with a component
 * of the extension's own. Installed from `session_start`, so the very first frame a user sees carries
 * it - which is what the parity run captures.
 */

export default function (pi) {
	pi.on("session_start", (_event, ctx) => {
		ctx.ui.setHeader((tui, theme) => {
			let renders = 0;
			return {
				invalidate() {},
				render(width) {
					renders += 1;
					const title = theme.fg("accent", "probe header");
					const hint = theme.fg("dim", `width=${width} renders=${renders > 0 ? ">0" : "0"}`);
					const pad = Math.max(1, width - 12 - hint.length);
					return [` ${title}${" ".repeat(pad)}${hint}`];
				},
			};
		});
	});
}

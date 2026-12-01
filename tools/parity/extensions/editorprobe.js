/**
 * A custom editor, exercised for parity.
 *
 * `ctx.ui.setEditorComponent(factory)` replaces the component that owns the keystrokes. The probe's
 * editor mirrors every printable key in upper case into its own buffer and draws it with a marker, so
 * a frame shows both that input reached the extension and what the component decided to do with it.
 *
 * Escape exits the editor (like the original's editors do not, but a probe should be able to restore
 * the session), and `/editorprobe` toggles the component back to the built-in editor.
 */

export default function (pi) {
	let installed = false;
	let text = "";

	const install = (ctx) => {
		ctx.ui.setEditorComponent((tui, theme, keybindings) => ({
			invalidate() {},
			render(width) {
				const label = theme.fg("accent", "probe-editor>");
				const body = theme.fg("text", text);
				const hint = theme.fg("dim", `(${text.length} chars, width=${width})`);
				return [` ${label} ${body}`, ` ${hint}`];
			},
			handleInput(data) {
				if (data === "\r" || data === "\n") return false;
				if (data === "\x7f") {
					text = text.slice(0, -1);
					return true;
				}
				// Printable ASCII only: the probe is about routing, not key parsing.
				if (data.length === 1 && data >= " " && data <= "~") {
					text += data.toUpperCase();
					return true;
				}
				return false;
			},
			getText() {
				return text;
			},
			// The mode clears the input after a command by calling `setText` on the component; a
			// custom editor has to offer it, exactly as `CustomEditor` does.
			setText(value) {
				text = String(value === undefined || value === null ? "" : value);
			},
		}));
		installed = true;
	};

	pi.registerCommand("editorprobe", {
		description: "Install or restore the custom editor",
		handler: async (_args, ctx) => {
			if (installed) {
				ctx.ui.setEditorComponent(undefined);
				installed = false;
				text = "";
				ctx.ui.notify("probe editor: restored built-in", "info");
			} else {
				install(ctx);
				text = "";
				ctx.ui.notify("probe editor: installed custom", "info");
			}
		},
	});
}

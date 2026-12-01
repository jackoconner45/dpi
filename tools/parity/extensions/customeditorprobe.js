/**
 * A custom editor written the way the shipped examples write one: a subclass of `CustomEditor`.
 *
 * `rainbow-editor.ts`, `modal-editor.ts` and `border-status-editor.ts` all extend the class the
 * package exports, so an extension that does the same must load and run. The probe adds one marker
 * row under the editor's own lines and installs itself from a command.
 */

import { CustomEditor } from "@earendil-works/pi-coding-agent";

class ProbeEditor extends CustomEditor {
	render(width) {
		const lines = super.render(width);
		return lines.concat(["[probe-custom-editor]"]);
	}
}

export default function (pi) {
	pi.registerCommand("ceditorprobe", {
		description: "Install a CustomEditor subclass",
		handler: async (_args, ctx) => {
			ctx.ui.setEditorComponent((tui, theme, keybindings) => new ProbeEditor(tui, theme, keybindings));
			ctx.ui.notify("probe custom-editor: installed", "info");
		},
	});
}

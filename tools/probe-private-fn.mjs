// Measures a TypeScript module's private functions by extracting their real bodies and evaluating
// them. Re-typing a predicate into a probe only tests your own reading of it; this runs the original.
//
// Usage:
//   node --conditions=source tools/probe-private-fn.mjs <file.ts> <fn> [<fn> ...]
//
// It prints each function's source, so you can see what was actually measured, then writes an
// importable `.ts` shim next to the scratch directory so a driver script can call them.
//
// Limits, so the output is never mistaken for more than it is:
//   * A function that closes over module state it does not take as a parameter will throw at call
//     time, which is how you find out the extraction is not self-contained.
//   * The brace matcher understands string and comment delimiters but not regular-expression
//     literals containing braces or quotes; a function using one may extract wrong.
//   * Type annotations are kept, which is why the shim is a `.ts` file for Node's type stripping
//     rather than a `new Function` body.

import { mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { join } from "node:path";

const [file, ...names] = process.argv.slice(2);
if (!file || names.length === 0) {
	console.error("usage: probe-private-fn.mjs <file.ts> <fn> [<fn> ...]");
	process.exit(2);
}

const lines = readFileSync(file, "utf8").split(/(?<=\n)/);

/** The function text, from its `function NAME(` line to the matching body brace. */
function extract(name) {
	const startLine = lines.findIndex((line) =>
		new RegExp(`^(export )?(async )?function ${name}\\(`).test(line),
	);
	if (startLine < 0) throw new Error(`no function ${name} in ${file}`);
	// The body brace is the LAST `{` on the signature line: a return type such as
	// `: { stopReason: string }` contains braces earlier on the same line.
	const bodyColumn = lines[startLine].lastIndexOf("{");
	if (bodyColumn < 0) throw new Error(`no body brace for ${name}`);

	let depth = 0;
	const out = [lines[startLine]];
	for (let index = startLine; index < lines.length; index++) {
		const text = lines[index];
		let column = index === startLine ? bodyColumn : 0;
		let inString = null;
		while (column < text.length) {
			const character = text[column];
			if (inString) {
				if (character === "\\") {
					column += 2;
					continue;
				}
				if (character === inString) inString = null;
			} else if (character === '"' || character === "'" || character === "`") {
				inString = character;
			} else if (character === "{") {
				depth++;
			} else if (character === "}") {
				depth--;
				if (depth === 0) {
					if (index !== startLine) out.push(text.slice(0, column + 1));
					return out.join("");
				}
			}
			column++;
		}
		if (index !== startLine) out.push(text);
	}
	throw new Error(`unbalanced braces for ${name}`);
}

const bodies = names.map(extract);
for (const [index, body] of bodies.entries()) {
	console.log(`--- ${names[index]} (${body.split("\n").length - 1} lines)`);
	console.log(body);
}

// The shim: the bodies plus an export list, written to the scratch directory - NEVER next to the
// source, because that would add an untracked file to the tree being ported. A driver script imports
// it by path. `const` declarations a body needs (such as an SDK enum) must be added by the driver,
// because they live outside the function.
const shimDir = process.env.PROBE_SHIM_DIR ?? join(process.env.HOME ?? ".", ".hermes/cache/scratch");
const shim = join(shimDir, `${names[0].replace(/[^a-z0-9]/gi, "_")}_extracted.ts`);
mkdirSync(shimDir, { recursive: true });
writeFileSync(
	shim,
	`// Extracted verbatim from ${file} by tools/probe-private-fn.mjs.\n` +
		`// Add any module constants the bodies reference before importing these.\n\n` +
		`${bodies.join("\n\n")}\n\nexport { ${names.join(", ")} };\n`,
);
console.log(`\nwrote ${shim}`);

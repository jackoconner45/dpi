// Measures a TypeScript module's private functions by extracting their real bodies and evaluating
// them. Re-typing a predicate into a probe only tests your own reading of it; this runs the original.
//
// Usage:
//   node --conditions=source tools/probe-private-fn.mjs <file.ts> <fn> [<fn> ...]
//
// Prints each function's source, so what was measured is visible, then writes an importable `.ts`
// shim to `$PROBE_SHIM_DIR` (default `~/.hermes/cache/scratch`) - never next to the source, because
// that would add an untracked file to the tree being ported.
//
// Limits, so the output is never mistaken for more than it is:
//   * A function that closes over module state not passed as a parameter throws at call time, which
//     is how you find out the extraction is not self-contained. Add the constant to the shim, taken
//     from the source rather than retyped.
//   * The brace matcher understands string and comment delimiters but not regular-expression
//     literals containing braces or quotes; a function using one may extract wrong.
//   * Type annotations are kept, which is why the shim is `.ts` for Node's type stripping rather
//     than a `new Function` body.

import { mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { join } from "node:path";

const [file, ...names] = process.argv.slice(2);
if (!file || names.length === 0) {
	console.error("usage: probe-private-fn.mjs <file.ts> <fn> [<fn> ...]");
	process.exit(2);
}

const lines = readFileSync(file, "utf8").split(/(?<=\n)/);

/** Walks forward from a position, skipping strings, counting brace depth; returns where depth hits 0. */
function findBodyEnd(startLine, startColumn) {
	let depth = 0;
	for (let index = startLine; index < lines.length; index++) {
		const text = lines[index];
		let column = index === startLine ? startColumn : 0;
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
			} else if (character === "/" && text[column + 1] === "/") {
				break;
			} else if (character === "{") {
				depth++;
			} else if (character === "}") {
				depth--;
				if (depth === 0) return { line: index, column };
			}
			column++;
		}
	}
	throw new Error(`unbalanced braces from line ${startLine + 1}`);
}

/**
 * The body brace: the first `{` after the parameter list closes.
 *
 * Neither "last `{` on the signature line" nor "first `{` after the name" works in both directions:
 * a multi-line signature puts the body brace on a later line, and a return type such as
 * `: { stopReason: string }` puts braces before it on the same line.
 */
function findBodyStart(startLine) {
	let depth = 0;
	let started = false;
	for (let index = startLine; index < lines.length; index++) {
		const text = lines[index];
		let column = 0;
		while (column < text.length) {
			const character = text[column];
			if (character === '"' || character === "'" || character === "`") {
				const quote = character;
				column++;
				while (column < text.length && text[column] !== quote) {
					if (text[column] === "\\") column++;
					column++;
				}
			} else if (character === "(") {
				depth++;
				started = true;
			} else if (character === ")") {
				depth--;
				if (started && depth === 0) {
					// The body opens at the next `{` after the parameter list.
					let scanLine = index;
					let scanColumn = column + 1;
					while (scanLine < lines.length) {
						const found = lines[scanLine].indexOf("{", scanColumn);
						if (found >= 0) return { line: scanLine, column: found };
						scanLine++;
						scanColumn = 0;
					}
					throw new Error(`no body brace for line ${startLine + 1}`);
				}
			}
			column++;
		}
	}
	throw new Error(`no parameter list closed from line ${startLine + 1}`);
}

function extract(name) {
	const startLine = lines.findIndex((line) =>
		new RegExp(`^(export )?(async )?function ${name}\\(`).test(line),
	);
	if (startLine < 0) throw new Error(`no function ${name} in ${file}`);
	const body = findBodyStart(startLine);
	const end = findBodyEnd(body.line, body.column);

	const out = [lines[startLine]];
	for (let index = startLine + 1; index < end.line; index++) out.push(lines[index]);
	if (end.line !== startLine) out.push(`${lines[end.line].slice(0, end.column + 1)}\n`);
	return out.join("");
}

const bodies = names.map(extract);
for (const [index, body] of bodies.entries()) {
	console.log(`--- ${names[index]} (${body.split("\n").length - 1} lines)`);
	console.log(body);
}

const shimDir = process.env.PROBE_SHIM_DIR ?? join(process.env.HOME ?? ".", ".hermes/cache/scratch");
mkdirSync(shimDir, { recursive: true });
const shim = join(shimDir, `${names[0].replace(/[^a-z0-9]/gi, "_")}_extracted.ts`);
writeFileSync(
	shim,
	`// Extracted verbatim from ${file} by tools/probe-private-fn.mjs.\n` +
		`// Add any module constants the bodies reference before importing these.\n\n` +
		`${bodies.join("\n\n")}\n\nexport { ${names.join(", ")} };\n`,
);
console.log(`\nwrote ${shim}`);

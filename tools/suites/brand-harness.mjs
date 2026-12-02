// Renders the original with the port's app constants.
//
// Several recorded fixtures are the original's *rendered* output: the help page, a bash-execution
// frame. Their layout is computed from the app name (`pi` -> `dpi` changes column widths and
// trailing padding), so substituting the text afterwards leaves the alignment wrong. Importing the
// original's `config.ts` with these three constants substituted makes the original render `dpi`
// itself, and the recording is then correct by construction.
//
// The original reads its name from its own `package.json`, which this harness must not edit (the
// TypeScript checkout is read-only input), so the module text is rewritten at load time instead.
//
// Usage, before importing anything that reaches `config.ts`:
//
//   import { registerBrandedAppConstants } from "./brand-harness.mjs";
//   registerBrandedAppConstants();

import { registerHooks } from "node:module";

import { brandText } from "../brand.mjs";

/**
 * The modules that own the product's name and the help text.
 *
 * Substituting their *source* rather than their output keeps every computed column (the help page's
 * `padEnd`, the env-var table) correct, because the original lays the page out from the substituted
 * names. Substituting the rendered page afterwards leaves the padding one character off.
 */
const BRANDED_SOURCES = [/\/packages\/coding-agent\/src\/config\.ts$/, /\/packages\/coding-agent\/src\/cli\/args\.ts$/];

/**
 * Registers a `load` hook that renders the original's `config.ts` with the port's identity.
 *
 * @param {string} [suffix] the URL suffix that names the original's config module
 */
export function registerBrandedAppConstants() {
	registerHooks({
		load(url, context, nextLoad) {
			if (!BRANDED_SOURCES.some((pattern) => pattern.test(url))) return nextLoad(url, context);
			// Ask Node for its own load first: the module is TypeScript and only Node's transform
			// can erase the type-only syntax.
			const loaded = nextLoad(url, context);
			return { ...loaded, source: brandText(String(loaded.source), ["words"]) };
		},
	});
}

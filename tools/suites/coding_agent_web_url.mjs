// Golden values for `utils/web-url.ts`: the web-URL test and normalization, and the display fallback.
//
// Two functions, and the corpus is chosen for the URL-standard rules rather than for coverage by name:
//
//   1. **Which scheme.** `HTTP://` is a web URL; `file:` and `javascript:` are not, and neither is a
//      relative path. The test is on the parsed protocol, so the case of it does not matter and the
//      text does not decide.
//   2. **Normalization.** A default port is dropped, the host is lowercased, an empty path becomes
//      `/`, and a backslash in an `http` URL becomes a slash. `href` is what the user sees, so each of
//      those is observable.
//   3. **Percent-encoding.** A control character in the path becomes `%07`; a space becomes `%20`; a
//      non-ASCII path is UTF-8 percent-encoded. A tab or newline is removed outright, which is the one
//      case that is *not* encoded and is easy to get wrong by reusing an encoder for every character.
//   4. **The fallback.** A value that is not a web URL is printed with control characters replaced, and
//      runs of them collapse to one space rather than one space each.
//
// Usage: node tools/gen-golden.mjs coding_agent_web_url \
//   crates/dpi-coding-agent/tests/fixtures/coding_agent_web_url.json

import { existsSync, mkdtempSync, writeFileSync } from "node:fs";
import { registerHooks } from "node:module";
import { tmpdir } from "node:os";
import { join } from "node:path";

const REPOSITORY_ROOT = "/home/malachi/pi";

const PACKAGES = {
	"@earendil-works/pi-ai": `${REPOSITORY_ROOT}/packages/ai/src`,
	"@earendil-works/pi-agent-core": `${REPOSITORY_ROOT}/packages/agent/src`,
	"@earendil-works/pi-schema": `${REPOSITORY_ROOT}/packages/schema/src`,
	"@earendil-works/pi-mcp": `${REPOSITORY_ROOT}/packages/mcp/src`,
	"@earendil-works/pi-telemetry": `${REPOSITORY_ROOT}/packages/telemetry/src`,
	"@earendil-works/pi-tui": `${REPOSITORY_ROOT}/packages/tui/src`,
	"@earendil-works/pi-codemode": `${REPOSITORY_ROOT}/packages/codemode/src`,
};

let emptyJson;
function emptyJsonPath() {
	if (!emptyJson) {
		const dir = mkdtempSync(join(tmpdir(), "pi-empty-json-"));
		emptyJson = join(dir, "empty.json");
		writeFileSync(emptyJson, "{}");
	}
	return emptyJson;
}

function resolveSource(specifier) {
	for (const [name, dir] of Object.entries(PACKAGES)) {
		if (specifier === name) {
			for (const candidate of [`${dir}/index.ts`, `${dir}/index.tsx`]) {
				if (existsSync(candidate)) return candidate;
			}
			continue;
		}
		if (specifier.startsWith(`${name}/`)) {
			const sub = specifier.slice(name.length + 1).replace(/^dist\//, "").replace(/\.js$/, "");
			for (const candidate of [`${dir}/${sub}.ts`, `${dir}/${sub}/index.ts`, `${dir}/${sub}.tsx`]) {
				if (existsSync(candidate)) return candidate;
			}
		}
	}
	return undefined;
}

registerHooks({
	resolve(specifier, context, nextResolve) {
		const found = resolveSource(specifier);
		if (found) return { url: `file://${found}`, shortCircuit: true };
		if (specifier.endsWith(".json") && specifier.includes("/data/")) {
			return { url: `file://${emptyJsonPath()}`, shortCircuit: true };
		}
		return nextResolve(specifier, context);
	},
});

/**
 * The cases, as written here rather than read from the module: they are inputs.
 *
 * Each is a plain JSON string, so a control character travels as an escape rather than as a byte in the
 * fixture. `\u0000` is deliberately absent: `URL.canParse` accepts it in a path and percent-encodes it,
 * but the fixture is written with `JSON.stringify`, which round-trips it, so it would be comparable -
 * it is left out only because a NUL in a fixture makes a diff unreadable.
 */
const CASES = [
	// Scheme and shape.
	"https://example.com",
	"https://example.com/",
	"HTTP://Example.COM/Path",
	"HtTpS://ex.com",
	"https://ex.com:443/",
	"http://ex.com:80/",
	"http://ex.com:8080/",
	"https://ex.com:8080/",
	"https://ex.com/a/b?c=d#e",
	"https://ex.com/a/b?c=d#e f",
	"https://user:pw@ex.com/",
	"https://ex.com",
	"https://ex.com.",
	"https://ex.com\\a\\b",
	"https:/ex.com",
	"https:ex.com",
	"http://",
	"https://",
	// Not web URLs.
	"file:///tmp/x",
	"ftp://ex.com/",
	"javascript:alert(1)",
	"data:text/plain,hello",
	"mailto:a@b.c",
	"tel:+1",
	"foo",
	"./relative",
	"/absolute/path",
	"//host/path",
	"?query",
	"#hash",
	"",
	"   ",
	"  https://ok.com  ",
	"\thttps://tabs.example\t",
	"not a url at all",
	"https://ex.com:abc/",
	"http://[::1]/",
	"http://[::1]:8080/",
	// Percent-encoding and control characters.
	"https://ex.com/a b",
	"https://ex.com/a%20b",
	"https://ex.com/a\u0007b",
	"https://ex.com/\u00fc",
	"https://ex.com/a\tb",
	"https://ex.com/a\nb",
	"https://ex.com/a\u001b[31mb",
	"https://ex.com/\u4f60\u597d",
	"https://ex.com/\u00e9\u00e8",
	"https://ex.com/a?b=c d",
	"https://ex.com/a#b\u0007c",
	// Display fallbacks: strings that are not web URLs and carry control characters.
	"plain\u0007text",
	"a\u001b[31mred\u001b[0m",
	"line\nbreak",
	"tab\there",
	"multi\u0001\u0002run",
	"\u0000lead",
	"trail\u0000",
	"bell\u0007\u0007\u0007",
	"\u007f\u0080\u009f",
	"", 
	"pi.dev/session/1234",
];

export async function generate() {
	const { webUrl, displayUrl } = await import(
		`${REPOSITORY_ROOT}/packages/coding-agent/src/utils/web-url.ts`
	);

	const cases = CASES.map((input) => ({
		input,
		// `URL.canParse` is what the original tests first, recorded so a port that disagrees about
		// whether the text parses at all is visible rather than absorbed into the `href`.
		canParse: URL.canParse(input),
		webUrl: webUrl(input) ?? null,
		displayUrl: displayUrl(input),
	}));

	return { cases };
}

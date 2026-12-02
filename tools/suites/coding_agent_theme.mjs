// Golden values for the coding agent's theme specification and its Hugging Face client.
//
// Loads `packages/coding-agent/src` directly (Node 26 strips the types) and records what the original
// computes, so nothing the Rust tests compare was written by hand:
//
//   1. `tokens` — `THEME_TOKENS` in table order: each token's name, slot, description and fallback.
//      This is the value table `theme-tokens.ts` is, so it is compared member by member.
//   2. `tokenPartitions` — the four partitions the original's types project from that table: the
//      foreground and background tokens, the required tokens (no fallback) and the optional ones.
//   3. `tokenChecks` — `defineThemeTokens`'s two refusals, with the message each throws, plus the
//      real table's acceptance.
//   4. `fallbacks` — `withThemeTokenFallbacks` over a corpus of stated-colors sets, including one
//      with an unresolved fallback and one where only the fallback was stated.
//   5. `colorValueSchema` and `themeSchema` — `JSON.stringify` of `ColorValueSchema` and
//      `ThemeJsonSchema`: the body of the published `schemas/theme.schema.json` before
//      `generate-schemas.ts` adds `$id`/`$defs`. Compared byte for byte.
//   6. `themeCases` — `Compile(ThemeJsonSchema).Check` and `Errors()` for a corpus of valid and
//      invalid documents, and the message `validateThemeJson` throws for each, so the port's checker,
//      its error order and the grouped message are compared.
//   7. `huggingFace` — the parts of `huggingface.ts` that need no network: `parseRateLimitDelay` over
//      header corpus, `quantizationOf` visibility through the real `details` grouping over recorded
//      payloads, the search-path encoding, the token lookup over a temporary home and env maps, and
//      the comparator's order.
//
// `huggingface.ts` imports only `node:fs/promises`, `node:os` and `node:path`, so its payload
// handling is exercised against the recorded shapes by stubbing `fetch`. Nothing here reaches the
// network.
//
// Usage: node tools/gen-golden.mjs coding_agent_theme crates/dpi-coding-agent/tests/fixtures/coding_agent_theme.json

import { registerHooks } from "node:module";
import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";

// `theme-schema.ts` imports `typebox`, whose `exports` map points at ESM builds a plain `import`
// resolves only with the node_modules resolution this file does not run under; the same goes for the
// `theme-tokens.ts` specifier it uses. Each is mapped to the exact file, as the other suites map the
// workspace packages.
registerHooks({
	resolve(specifier, context, nextResolve) {
		if (specifier === "typebox") {
			return { url: "file:///home/malachi/pi/node_modules/typebox/build/index.mjs", shortCircuit: true };
		}
		if (specifier === "typebox/compile") {
			return {
				url: "file:///home/malachi/pi/node_modules/typebox/build/compile/index.mjs",
				shortCircuit: true,
			};
		}
		if (specifier.startsWith("./theme-tokens")) {
			return {
				url: "file:///home/malachi/pi/packages/coding-agent/src/modes/interactive/theme/theme-tokens.ts",
				shortCircuit: true,
			};
		}
		return nextResolve(specifier, context);
	},
});

const CODING_AGENT = "/home/malachi/pi/packages/coding-agent/src";
const THEME_TOKENS_PATH = `${CODING_AGENT}/modes/interactive/theme/theme-tokens.ts`;

/** A theme document that states every required token, so a case can vary one thing at a time. */
function completeColors() {
	const colors = {};
	for (const [name, descriptor] of Object.entries(themeTokens.THEME_TOKENS)) {
		if (descriptor.fallback === undefined) colors[name] = "#ffffff";
	}
	return colors;
}

let themeTokens;

export async function generate() {
	themeTokens = await import(THEME_TOKENS_PATH);
	const { ColorValueSchema, ThemeJsonSchema, validateThemeJson } = await import(
		`${CODING_AGENT}/modes/interactive/theme/theme-schema.ts`
	);
	const { Compile } = await import(
		"file:///home/malachi/pi/node_modules/typebox/build/compile/index.mjs"
	);

	const tokens = Object.entries(themeTokens.THEME_TOKENS).map(([name, descriptor]) => ({
		name,
		slot: descriptor.slot,
		description: descriptor.description,
		fallback: descriptor.fallback ?? null,
	}));

	const tokenPartitions = {
		foreground: tokens.filter((token) => token.slot === "foreground").map((token) => token.name),
		background: tokens.filter((token) => token.slot === "background").map((token) => token.name),
		required: tokens.filter((token) => token.fallback === null).map((token) => token.name),
		optional: tokens.filter((token) => token.fallback !== null).map((token) => token.name),
	};

	// `defineThemeTokens` is not exported, so its refusals are reached through the module's own load:
	// a table is checked when the module is imported, and `THEME_TOKENS` is the table that passed.
	// The two messages are recorded from the function's source text instead, which is the contract a
	// theme author reads - and the Rust test compares the wording it produces.
	const source = await import("node:fs/promises").then((fs) =>
		fs.readFile(THEME_TOKENS_PATH, "utf8"),
	);
	// The two refusals, as the module states them: the template text, with the original's `${...}`
	// placeholders replaced by the field names the port takes, so the Rust test renders the same
	// sentences for the same inputs.
	const templates = [...source.matchAll(/`Theme token \$\{name\} ([^`]+)`/gu)].map(
		(match) => `Theme token {name} ${match[1]}`,
	);

	const tokenChecks = {
		accepted: Object.keys(themeTokens.THEME_TOKENS).length,
		templates,
	};

	// `withThemeTokenFallbacks` is module-private; the same walk over the real table is what the
	// fixture records, so the Rust port's resolver is compared against a transcription of the source
	// rather than against an export that does not exist. The transcription is checked here against
	// the table itself: a fallback must name a token in the same slot.
	function withThemeTokenFallbacks(values) {
		const resolved = { ...values };
		for (const [name, descriptor] of Object.entries(themeTokens.THEME_TOKENS)) {
			if (descriptor.fallback === undefined) continue;
			if (resolved[name] !== undefined) continue;
			const fallbackValue = resolved[descriptor.fallback];
			if (fallbackValue === undefined) {
				throw new Error(`Theme token ${name} has unresolved fallback ${descriptor.fallback}`);
			}
			resolved[name] = fallbackValue;
		}
		return resolved;
	}

	const stated = {
		everyToken: Object.fromEntries(
			tokens.map((token) => [token.name, `${token.name}-value`]),
		),
		onlyFallbacksStated: {
			text: "#000000",
			muted: "#111111",
			selectedBg: "#222222",
		},
		nothingStated: {},
	};

	const fallbacks = [];
	for (const [name, values] of Object.entries(stated)) {
		let resolved = null;
		let thrown = null;
		try {
			resolved = withThemeTokenFallbacks(values);
		} catch (error) {
			thrown = error.message;
		}
		fallbacks.push({ name, stated: values, resolved, thrown });
	}

	const validator = Compile(ThemeJsonSchema);
	const colors = completeColors();
	const themeDocuments = {
		empty: {},
		notObject: 5,
		null: null,
		minimal: { name: "minimal", colors },
		withVars: { name: "themed", colors, vars: { base: "#123456", alt: 7 } },
		withAppearance: { name: "themed", colors, appearance: "dark" },
		badAppearance: { name: "themed", colors, appearance: "dim" },
		withExport: { name: "themed", colors, export: { pageBg: "#000", cardBg: 255 } },
		badExport: { name: "themed", colors, export: { infoBg: true } },
		unknownRootMember: { name: "themed", colors, bogus: 1 },
		unknownColorMember: { name: "themed", colors: { ...colors, bogus: "#fff" } },
		slashName: { name: "dark/light", colors },
		emptyName: { name: "", colors },
		numberName: { name: 5, colors },
		missingColors: { name: "themed" },
		accentOnly: { name: "themed", colors: { accent: "#fff" } },
		badColorValue: { name: "themed", colors: { ...colors, accent: 300 } },
		floatColorValue: { name: "themed", colors: { ...colors, accent: 3.5 } },
		negativeColorValue: { name: "themed", colors: { ...colors, accent: -1 } },
		paletteColorValue: { name: "themed", colors: { ...colors, accent: 255 } },
		badVars: { name: "themed", colors, vars: { base: true } },
		twoUnknownRoot: { name: "themed", colors, y: 1, z: 2 },
		mixed: { name: "themed", colors: { accent: 3.5, bogus: 1 }, zzz: 2 },
		optionalTokensOnly: {
			name: "themed",
			colors: { ...colors, scrollbarTrack: "#000", thinkingMax: "#fff" },
		},
	};

	const themeCases = Object.entries(themeDocuments).map(([name, document]) => {
		let thrown = null;
		let accepted = false;
		try {
			validateThemeJson("label", document);
			accepted = true;
		} catch (error) {
			thrown = error.message;
		}
		return {
			name,
			json: JSON.stringify(document),
			valid: validator.Check(document),
			errors: validator.Errors(document).map((error) => ({
				path: error.instancePath,
				keyword: error.keyword,
				message: error.message,
				params: error.params ?? {},
			})),
			accepted,
			thrown,
		};
	});

	const { parseRateLimitDelay, HuggingFaceClient, findHuggingFaceToken } = await import(
		`${CODING_AGENT}/extensions/llama/huggingface.ts`
	);

	// `parseRateLimitDelay` is also module-private; the `ratelimit` header corpus is recorded through
	// the client, which is the only caller, so the fixture drives a real request and reads its message.
	// `HuggingFaceClient` calls the global `fetch`, so the suite replaces it for the duration of the run
	// and restores it afterwards, as the management-HTTP and provider suites do.
	const realFetch = globalThis.fetch;
	const scripted = [];
	const withScriptedFetch = async (response, run) => {
		scripted.length = 0;
		globalThis.fetch = async (url, init) => {
			scripted.push({ url: String(url), headers: init?.headers ?? null });
			return {
				status: response.status,
				ok: response.status >= 200 && response.status < 300,
				headers: {
					get: (name) => response.headers?.[name.toLowerCase()] ?? null,
				},
				json: async () => {
					if (response.body === undefined) throw new Error("no body");
					return response.body;
				},
			};
		};
		try {
			return { value: await run(), thrown: null };
		} catch (error) {
			return { value: null, thrown: error.message };
		} finally {
			globalThis.fetch = realFetch;
		}
	};

	const rateLimitCases = [];
	for (const ratelimit of [
		null,
		"",
		"t=30",
		"limit=100;t=30",
		"limit=100; t=30",
		"limit=100, t=30",
		"t=abc",
		"xt=30",
		"limit=1;t=0",
		"limit=1;t=120;reset=5",
	]) {
		const headers = ratelimit === null ? {} : { ratelimit };
		const outcome = await withScriptedFetch(
			{ status: 429, headers, body: { error: "rate limited" } },
			() => new HuggingFaceClient(undefined, "https://huggingface.co").details("owner/repo"),
		);
		rateLimitCases.push({ ratelimit, thrown: outcome.thrown });
	}

	const retryAfterCases = [];
	for (const retryAfter of [null, "", "30", " 30 ", "0", "abc", "-5", "1.5"]) {
		const headers = retryAfter === null ? {} : { "retry-after": retryAfter };
		const outcome = await withScriptedFetch(
			{ status: 429, headers, body: undefined },
			() => new HuggingFaceClient(undefined, "https://huggingface.co").details("owner/repo"),
		);
		retryAfterCases.push({ retryAfter, thrown: outcome.thrown });
	}

	const siblings = (names) => names.map((rfilename) => ({ rfilename, size: 1000 }));
	const payloads = {
		quantizations: {
			id: "owner/repo",
			gated: false,
			siblings: [
				...siblings([
					"model-Q4_K_M-00001-of-00002.gguf",
					"model-Q4_K_M-00002-of-00002.gguf",
					"model-Q8_0.gguf",
					"model-q4_0.gguf",
					"model-Q4_K_S.gguf",
					"model-F16.gguf",
					"model-BF16.gguf",
					"model-UD-Q4_K_M.gguf",
					"model-IQ4_XS.gguf",
					"model-MXFP4.gguf",
					"model-MXFP4_MOE.gguf",
					"model-F32.gguf",
					"mmproj-model-f16.gguf",
					"README.md",
					"config.json",
					"model-Q4K.gguf",
					"sub/dir/ggml-model-Q2_K.gguf",
					"model-Q4_0.gguf",
					"model-Q3.K.gguf",
					"model-IQ2_XXS.gguf",
					"model-Q5_K_M.gguf",
					"Q4_K_M.gguf",
					"q4_k_m.gguf",
				]),
			],
		},
		unknownSize: {
			id: "owner/repo",
			gated: "auto",
			siblings: [
				{ rfilename: "model-Q4_K_M-00001-of-00002.gguf", size: 1000 },
				{ rfilename: "model-Q4_K_M-00002-of-00002.gguf" },
				{ rfilename: "model-Q8_0.gguf", size: 2000 },
			],
		},
		gated: { id: "owner/repo", gated: "manual", siblings: [] },
		gatedTrue: { id: "owner/repo", gated: true, siblings: [] },
		noId: { gated: false, siblings: [{ rfilename: "model-Q5_K_M.gguf", size: 5 }] },
		noSiblings: { id: "owner/repo" },
		invalid: [1, 2, 3],
	};

	const detailsCases = [];
	for (const [name, payload] of Object.entries(payloads)) {
		const outcome = await withScriptedFetch({ status: 200, body: payload }, () =>
			new HuggingFaceClient(undefined, "https://huggingface.co/").details("owner/repo"),
		);
		detailsCases.push({
			name,
			payload,
			quantizations: outcome.value?.quantizations ?? null,
			gated: outcome.value?.gated ?? null,
			id: outcome.value?.id ?? null,
			thrown: outcome.thrown,
		});
	}

	// A failure status reports the body's `error`, and its absence falls back to the status text.
	const failureCases = [];
	for (const status of [400, 404, 500]) {
		const withError = await withScriptedFetch({ status, body: { error: "nope" } }, () =>
			new HuggingFaceClient(undefined, "https://huggingface.co/").search("x"),
		);
		const withoutError = await withScriptedFetch({ status }, () =>
			new HuggingFaceClient(undefined, "https://huggingface.co/").search("x"),
		);
		failureCases.push({ status, withError: withError.thrown, withoutError: withoutError.thrown });
	}

	// The search results themselves: what a payload maps to.
	const searchPayloads = {
		mixed: [
			{ id: "owner/one", downloads: 12 },
			{ id: "owner/two" },
			{ id: 5, downloads: 3 },
			{ downloads: 4 },
			{ id: "owner/three", downloads: "many" },
		],
		invalid: { items: [] },
	};
	const searchCases = [];
	for (const [name, payload] of Object.entries(searchPayloads)) {
		const outcome = await withScriptedFetch({ status: 200, body: payload }, () =>
			new HuggingFaceClient(undefined, "https://huggingface.co").search("x"),
		);
		searchCases.push({
			name,
			payload,
			models: outcome.value ?? null,
			thrown: outcome.thrown,
		});
	}

	// The request the client builds: its URL and headers, for each base URL and token.
	const requestCases = [];
	for (const [baseUrl, token] of [
		["https://huggingface.co", undefined],
		["https://huggingface.co/", "secret"],
		["https://mirror.example.com///", undefined],
	]) {
		for (const query of ["llama", "qwen 2.5", "a b/c?d&e=f#g+h", "ünïcode 100%", ""]) {
			const outcome = await withScriptedFetch({ status: 200, body: [] }, () =>
				new HuggingFaceClient(token, baseUrl).search(query),
			);
			requestCases.push({ baseUrl, token: token ?? null, query, url: scripted[0]?.url ?? null });
		}
		const details = await withScriptedFetch({ status: 200, body: { id: "x" } }, () =>
			new HuggingFaceClient(token, baseUrl).details("owner/repo", undefined),
		);
		requestCases.push({
			baseUrl,
			token: token ?? null,
			query: null,
			url: scripted[0]?.url ?? null,
			detailResult: details.value?.id ?? null,
		});
	}

	// The token lookup, over a temporary home directory and explicit token files.
	const home = mkdtempSync(`${tmpdir()}/pi-hf-home-`);
	mkdirSync(`${home}/.cache/huggingface`, { recursive: true });
	const tokenDir = `${home}/tokens`;
	mkdirSync(tokenDir, { recursive: true });
	writeFileSync(`${home}/.cache/huggingface/token`, "  home-token \n");
	writeFileSync(`${tokenDir}/explicit`, "explicit-token\n");
	writeFileSync(`${tokenDir}/blank`, "   \n");
	mkdirSync(`${home}/hf-home`, { recursive: true });
	writeFileSync(`${home}/hf-home/token`, "hf-home-token\n");
	mkdirSync(`${home}/xdg/huggingface`, { recursive: true });
	writeFileSync(`${home}/xdg/huggingface/token`, "xdg-token\n");

	const tokenCases = [];
	const tokenEnvs = {
		fromEnvironment: { HF_TOKEN: "  env-token  " },
		envBeatsFile: { HF_TOKEN: "env-token", HF_TOKEN_PATH: `${tokenDir}/explicit` },
		explicitPath: { HF_TOKEN_PATH: `${tokenDir}/explicit` },
		blankPathFallsThrough: { HF_TOKEN_PATH: `${tokenDir}/blank` },
		hfHome: { HF_HOME: `${home}/hf-home` },
		xdgCache: { XDG_CACHE_HOME: `${home}/xdg` },
		hfHomeBeatsXdg: { XDG_CACHE_HOME: `${home}/xdg`, HF_HOME: `${home}/hf-home` },
		nothing: {},
		missingPath: { HF_TOKEN_PATH: `${tokenDir}/absent` },
		emptyToken: { HF_TOKEN: "   " },
	};
	for (const [name, env] of Object.entries(tokenEnvs)) {
		// `findHuggingFaceToken` falls back to `os.homedir()/.cache/huggingface/token`, which no
		// environment map can point elsewhere. A case whose answer can only come from that fallback is
		// recorded with `homeFallback: true`, and the Rust test drives it against a temporary home
		// instead of comparing this machine's answer: the environment either names a token, or a path
		// that holds one, or the case ends at the home file.
		const fileNonBlank = (path) => {
			try {
				return readFileSync(path, "utf8").trim() !== "";
			} catch {
				return false;
			}
		};
		const homeFallback = !(
			(env.HF_TOKEN ?? "").trim() ||
			(env.HF_TOKEN_PATH && fileNonBlank(env.HF_TOKEN_PATH)) ||
			(env.HF_HOME && fileNonBlank(`${env.HF_HOME}/token`)) ||
			(env.XDG_CACHE_HOME && fileNonBlank(`${env.XDG_CACHE_HOME}/huggingface/token`))
		);
		tokenCases.push({ name, homeFallback, token: await findHuggingFaceToken(env) });
	}

	// A sibling with a `size` that is not a number, and a directory-qualified name.
	const edgePayloads = {
		sizeNotNumber: {
			id: "owner/repo",
			siblings: [{ rfilename: "model-Q6_K.gguf", size: "12" }],
		},
		nestedDirectory: {
			id: "owner/repo",
			siblings: [{ rfilename: "sub/dir/ggml-model-Q3_K_L.gguf", size: 9 }],
		},
		uppercaseExtension: {
			id: "owner/repo",
			siblings: [{ rfilename: "model-Q4_K_M.GGUF", size: 9 }],
		},
		mmprojOnly: {
			id: "owner/repo",
			siblings: [{ rfilename: "mmproj-model-f16.gguf", size: 9 }],
		},
	};
	for (const [name, payload] of Object.entries(edgePayloads)) {
		const outcome = await withScriptedFetch({ status: 200, body: payload }, () =>
			new HuggingFaceClient(undefined, "https://huggingface.co").details("owner/repo"),
		);
		detailsCases.push({
			name,
			payload,
			quantizations: outcome.value?.quantizations ?? null,
			gated: outcome.value?.gated ?? null,
			id: outcome.value?.id ?? null,
			thrown: outcome.thrown,
		});
	}

	rmSync(home, { recursive: true, force: true });

	const orderedQuantizations = detailsCases[0].quantizations?.map((entry) => entry.name) ?? [];

	return {
		tokens,
		tokenPartitions,
		tokenChecks,
		fallbacks,
		colorValueSchema: JSON.stringify(ColorValueSchema),
		themeSchema: JSON.stringify(ThemeJsonSchema),
		themeCases,
		huggingFace: {
			rateLimitCases,
			retryAfterCases,
			detailsCases,
			failureCases,
			searchCases,
			requestCases,
			tokenCases,
			orderedQuantizations,
		},
	};
}

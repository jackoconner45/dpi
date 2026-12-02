// Golden values for the coding agent's leaf utilities.
//
// Four modules' observable answers are recorded here, each by importing the real TypeScript:
//
//   * `core/export-html/ansi-to-html.ts`: ANSI-escaped text to inline-styled HTML, the escape
//     stripper, and the div wrapper.
//   * `utils/html.ts`: the entity decoder, both as one entity and at an index in a larger string.
//   * `utils/changelog.ts`: entry parsing, the link rewriter, the version comparison and the
//     "unseen entries" filter.
//   * `utils/version-check.ts`: the semver comparison, the newer-version test and the transport
//     error text.
//   * `utils/git.ts`: `parseGitUrl` for every URL shape the package manager accepts, which also
//     exercises the ported subset of `hosted-git-info`.
//
// Every input is written verbatim in the fixture, so the Rust test can replay it; nothing here
// depends on a clock, a network or the filesystem.
//
// Usage: node tools/gen-golden.mjs coding_agent_leaf \
//   crates/dpi-coding-agent/tests/fixtures/coding_agent_leaf.json

import { mkdtempSync, writeFileSync } from "node:fs";
import { registerHooks } from "node:module";
import { tmpdir } from "node:os";
import { join } from "node:path";

// `utils/version-check.ts` imports `pi-user-agent.ts`, which imports `@earendil-works/pi-ai`; a
// source checkout has no `dist/`, so the package is resolved to its source entry points. Registered
// before any dynamic import below, which is why those are dynamic.
registerHooks({
	resolve(specifier, context, nextResolve) {
		const sources = {
			"@earendil-works/pi-ai": "file:///home/malachi/pi/packages/ai/src/index.ts",
			"@earendil-works/pi-ai/compat": "file:///home/malachi/pi/packages/ai/src/compat.ts",
			"@earendil-works/pi-schema": "file:///home/malachi/pi/packages/schema/src/index.ts",
			"@earendil-works/pi-schema/formats": "file:///home/malachi/pi/packages/schema/src/formats/index.ts",
			"@earendil-works/pi-telemetry": "file:///home/malachi/pi/packages/telemetry/src/index.ts",
		};
		if (sources[specifier]) return { url: sources[specifier], shortCircuit: true };
		// `pi-ai`'s generated provider catalogues are gitignored, so a checkout has no data files.
		// The modules that import them only need an object, and `core/bug-report.ts` reaches them
		// through the compaction path; an empty document stands in.
		if (specifier.endsWith(".json") && specifier.includes("/data/")) {
			return { url: `file://${emptyJsonPath()}`, shortCircuit: true };
		}
		return nextResolve(specifier, context);
	},
});

/** An empty JSON document, created once, for the provider data modules that a checkout omits. */
let emptyJson;
function emptyJsonPath() {
	if (!emptyJson) {
		const dir = mkdtempSync(join(tmpdir(), "pi-empty-json-"));
		emptyJson = join(dir, "empty.json");
		writeFileSync(emptyJson, "{}");
	}
	return emptyJson;
}

const ANSI = "/home/malachi/pi/packages/coding-agent/src/core/export-html/ansi-to-html.ts";
const BUG_REPORT = "/home/malachi/pi/packages/coding-agent/src/core/bug-report.ts";
const HTTP_DISPATCHER = "/home/malachi/pi/packages/coding-agent/src/core/http-dispatcher.ts";
const SYNTAX_HIGHLIGHT = "/home/malachi/pi/packages/coding-agent/src/utils/syntax-highlight.ts";
const HTML = "/home/malachi/pi/packages/coding-agent/src/utils/html.ts";
const CHANGELOG = "/home/malachi/pi/packages/coding-agent/src/utils/changelog.ts";
const GIT = "/home/malachi/pi/packages/coding-agent/src/utils/git.ts";

/**
 * A lone surrogate has no UTF-8 encoding, so it cannot appear in the fixture. The one input that
 * produces one (`&#xD800;`) is recorded as this marker, and the Rust test documents the port's
 * answer for it: `None`.
 */
const LONE_SURROGATE = "<lone-surrogate>";

/** The marker for a string that is not well formed UTF-16, else the string itself. */
function encodeLoneSurrogates(value) {
	if (typeof value !== "string" || value.isWellFormed()) return value;
	return LONE_SURROGATE;
}

/** A nested JSON-friendly copy, so `undefined` members become absent and the fixture is plain JSON. */
function plain(value) {
	return value === undefined ? undefined : JSON.parse(JSON.stringify(value));
}

/**
 * An error in the shape `formatVersionCheckError` inspects: a message, and a cause that is a single
 * error or an `AggregateError` holding several.
 */
function makeFetchError(message, causes) {
	const error = new Error(message);
	if (causes !== undefined) {
		const built = causes.map((cause) => {
			const inner = new Error(cause.message ?? "");
			if (cause.code !== undefined) inner.code = cause.code;
			return inner;
		});
		error.cause = built.length === 1 ? built[0] : new AggregateError(built);
	}
	return error;
}

export async function generate() {
	const ansiModule = await import(ANSI);
	const htmlModule = await import(HTML);
	const changelogModule = await import(CHANGELOG);
	const gitModule = await import(GIT);
	const versionModule = await import("/home/malachi/pi/packages/coding-agent/src/utils/version-check.ts");

	const ansiInputs = [
		"",
		"plain text",
		"a < b & c > d \"quoted\" 'single'",
		"\u001b[31mred\u001b[0m plain",
		"\u001b[1;4mheading\u001b[0m",
		"\u001b[38;5;196mextended\u001b[0m",
		"\u001b[38;5;16mcube\u001b[0m",
		"\u001b[38;5;232mdark\u001b[0m",
		"\u001b[38;5;255mlight\u001b[0m",
		"\u001b[38;2;12;34;56mrgb\u001b[0m",
		"\u001b[48;5;21;97mbright on blue\u001b[0m",
		"\u001b[90mgray\u001b[0m\u001b[107mbright bg\u001b[0m",
		"\u001b[2mdim\u001b[22m normal\u001b[3m italic\u001b[23m plain\u001b[4m underline\u001b[24m",
		"\u001b[39mdefault fg\u001b[49m default bg",
		"\u001b[31mouter\u001b[32minner\u001b[39mouter again\u001b[0m",
		"before\u001b[2Kmiddle\u001b[1;1Hafter",
		"a\u001b]0;title\u0007b",
		"link: \u001b]8;;https://example.com\u001b\\text\u001b]8;;\u001b\\ end",
		"osc8 with params: \u001b]8;id=1;https://example.com/x?q=1\u0007click\u001b]8;;\u0007",
		"unsafe: \u001b]8;;javascript:alert(1)\u0007no\u001b]8;;\u0007",
		"mailto: \u001b]8;;mailto:a@b.c\u0007mail\u001b]8;;\u0007",
		"stray \u001b escape and \u001b[ incomplete",
		"apc \u001b_some payload\u0007 done",
		"unterminated osc \u001b]8;;https://example.com",
		"\u001b[m reset at start",
		"\u001b[31;1mred then \u001b[0;32mgreen\u001b[0m",
		"\u001b[38;5;999 odd palette index\u001b[0m",
		"tab\tand newline\nhere",
		"\u001b[31m",
		"\u001b[31munterminated span",
	];

	const ansi = ansiInputs.map((input) => ({
		input,
		html: ansiModule.ansiToHtml(input),
		stripped: ansiModule.stripAnsiEscapes(input),
	}));

	const ansiLines = [
		ansiModule.ansiLinesToHtml([]),
		ansiModule.ansiLinesToHtml(["", "plain", "\u001b[31mred\u001b[0m"]),
	];

	const entities = [
		"amp",
		"lt",
		"gt",
		"quot",
		"apos",
		"nbsp",
		"AMP",
		"#65",
		"#x41",
		"#X41",
		"#x1F600",
		"#0",
		"#xD800",
		"#x110000",
		"#-1",
		"#",
		"#x",
		"#xg",
		"#  65",
		"#12abc",
		"#x41 ",
		"#999999999999999999999",
	];

	const html = {
		entities: entities.map((entity) => ({
			entity,
			decoded: encodeLoneSurrogates(htmlModule.decodeHtmlEntity(entity) ?? null),
		})),
		at: [
			"a&amp;b",
			"&amp;",
			"&&amp;",
			"x&#65;y",
			"&nbsp;",
			"&thisiswaytoolong;",
			"&amp",
			"text with no entity",
			"&amp;&lt;",
			"&#x1F600;",
		].map((input) => {
			const results = [];
			for (let index = 0; index < input.length; index++) {
				const decoded = htmlModule.decodeHtmlEntityAt(input, index);
				results.push(
					decoded === undefined
						? null
						: { text: encodeLoneSurrogates(decoded.text), length: decoded.length },
				);
			}
			return { input, results };
		}),
	};

	const changelogTexts = [
		"# Changelog\n\n## [1.2.3] - 2026-01-01\n\n### Added\n\n- thing\n\n## [1.2.2]\n\n### Fixed\n\n- other\n",
		"## Unreleased\n\n- pending\n\n## [0.1.0]\n\n### Added\n\n- first\n",
		"## [1.0.0]\nno trailing newline",
		"## not a version\n## [2.0.0] - x\nbody\n## 2.1.0\n\nbody two\n",
		"",
		"## [1.0.0]\n\n\n\n## [1.0.1]\nnotes only\n\n\n",
		"## 10.20.30 released\n- big\n",
		"## [1.2]\nnot a full version\n",
	];

	// `parseChangelog` reads a file, so the suite writes each text to a temporary one and the Rust
	// test does the same with the same text. The absent-file case is recorded too.
	const changelogDir = mkdtempSync(join(tmpdir(), "pi-changelog-"));
	const changelogParse = changelogTexts.map((text, index) => {
		const path = join(changelogDir, `${index}.md`);
		writeFileSync(path, text);
		return { text, entries: plain(changelogModule.parseChangelog(path)) };
	});
	changelogParse.push({
		text: null,
		entries: plain(changelogModule.parseChangelog(join(changelogDir, "missing.md"))),
	});

	const linkCases = [
		["see [docs](docs/usage.md) for more", "1.2.3"],
		["[dir](docs/)", "1.2.3"],
		["[x](https://github.com/earendil-works/pi/blob/main/README.md)", "1.2.3"],
		["[x](https://github.com/earendil-works/pi/tree/master/docs/guide.md)", "v2.0.0"],
		["[x](https://github.com/badlogic/pi-mono/blob/main/a.md)", "1.0.0"],
		["[x](https://github.com/earendil-works/pi-mono/issues/1)", "1.0.0"],
		["[x](https://example.com/absolute)", "1.0.0"],
		["[x](//example.com/protocol-relative)", "1.0.0"],
		["[x](#anchor)", "1.0.0"],
		["[x](../../outside.md)", "1.0.0"],
		["[x](src/../lib/file.ts)", "1.0.0"],
		["[x](file.ts#L10)", "1.0.0"],
		["[x](file.ts?raw=1#L10)", "1.0.0"],
		["![img](assets/logo.png)", "1.0.0"],
		["[a](one.md) and [b](two.md)", "1.0.0"],
		["[a](one.md \"title\")", "1.0.0"],
		["[](empty.md)", "1.0.0"],
		["[x]()", "1.0.0"],
		["no links here", "1.0.0"],
		["[x](/root/relative.md)", "1.0.0"],
		["[x](spaced path.md)", "1.0.0"],
		["[x](a.md) trailing ) paren", "1.0.0"],
		["[x](https://github.com/earendil-works/pi/blob/main/README.md#section)", "1.0.0"],
	];

	const linkCasesNormalized = linkCases.map(([markdown, version]) => ({
		markdown,
		version,
		result: changelogModule.normalizeChangelogLinks(markdown, version),
	}));

	const versionCompare = [
		["1.2.3", "1.10.0"],
		["1.2.3", "1.2.3"],
		["2.0.0", "1.99.99"],
		["1.2.3-rc.1", "1.2.3"],
		["1.2.3-alpha", "1.2.3-beta"],
		["1.2.3-alpha.1", "1.2.3-alpha"],
		["1.2.3+build", "1.2.3"],
		["1.2.3", "1.2"],
		["", "1.0.0"],
		["1.0.0", "1.0.0.0"],
		["01.0.0", "1.0.0"],
		["v1.0.0", "1.0.0"],
		["1.0.0-1", "1.0.0-alpha"],
		["1.0.0-alpha.2", "1.0.0-alpha.10"],
		["1.0.0-a.b.c", "1.0.0-a.b"],
	];

	const changelog = {
		parse: changelogParse,
		links: linkCasesNormalized,
		compare: [
			[{ major: 0, minor: 10, patch: 0 }, { major: 0, minor: 9, patch: 0 }],
			[{ major: 1, minor: 0, patch: 0 }, { major: 0, minor: 99, patch: 99 }],
			[{ major: 1, minor: 2, patch: 3 }, { major: 1, minor: 2, patch: 3 }],
			[{ major: 1, minor: 2, patch: 2 }, { major: 1, minor: 2, patch: 3 }],
		].map(([left, right]) => ({
			left: left,
			right: right,
			result: changelogModule.compareVersions(
				{ ...left, content: "" },
				{ ...right, content: "" },
			),
		})),
		newEntries: [
			["## 0.1.5\nnew\n## 0.1.4\nold", "0.1.4"],
			["## 0.1.5\nnew\n## 0.1.4\nold", "v0.1.5-20261020.7"],
			["## 0.1.5\nnew\n## 0.1.4\nold", "0.1.5"],
			["## 0.1.5\nnew\n## 0.1.4\nold", "nonsense"],
			["## 0.1.5\nnew\n## 1.0.0\nnewer", "0.1.5"],
		].map(([text, lastVersion]) => {
			const path = join(changelogDir, `entries-${lastVersion.replace(/[^a-z0-9.-]/gi, "_")}.md`);
			writeFileSync(path, text);
			const entries = changelogModule.parseChangelog(path);
			const result = changelogModule.getNewEntries(entries, lastVersion);
			return {
				text,
				lastVersion,
				result: result === undefined ? null : result.map((entry) => `${entry.major}.${entry.minor}.${entry.patch}`),
			};
		}),
	};

	const versions = {
		compare: versionCompare.map(([left, right]) => ({
			left,
			right,
			result: versionModule.comparePackageVersions(left, right) ?? null,
		})),
		newer: [
			["2.0.0", "1.0.0"],
			["1.0.0", "1.0.0"],
			["1.0.0", "2.0.0"],
			["build-b", "build-a"],
			["nonsense", "nonsense"],
			["1.6.2", "1.6.1"],
		].map(([candidate, current]) => ({
			candidate,
			current,
			result: versionModule.isNewerPackageVersion(candidate, current),
		})),
		errorText: [
			{
				message: "fetch failed",
				causes: [
					{ code: "ENOTFOUND", message: "getaddrinfo" },
					{ code: "ENOTFOUND", message: null },
				],
			},
			{ message: "fetch failed", causes: [{ code: null, message: "socket hang up" }] },
			{
				message: "fetch failed",
				causes: [
					{ code: "ECONNRESET", message: "reset" },
					{ code: "ETIMEDOUT", message: "timeout" },
				],
			},
			{ message: "fetch failed", causes: [] },
			{ message: "fetch failed", causes: null },
			{ message: "plain message", causes: null },
		].map(({ message, causes }) => ({
			message,
			causes,
			result: versionModule.formatVersionCheckError(
				makeFetchError(
					message,
					causes === null
						? undefined
						: causes.map((cause) => ({
								code: cause.code ?? undefined,
								message: cause.message ?? undefined,
							})),
				),
			),
		})),
	};

	const gitUrls = [
		"https://github.com/user/repo",
		"https://github.com/user/repo.git",
		"https://github.com/user/repo/tree/main",
		"https://github.com/user/repo#readme",
		"https://github.com/user/repo@v1.2.0",
		"https://github.com/user/repo.git@v1.2.0",
		"git+https://github.com/user/repo.git",
		"git+ssh://git@github.com/user/repo.git",
		"git://github.com/user/repo.git",
		"http://github.com/user/repo",
		"ssh://git@github.com/user/repo",
		"git:github.com/user/repo",
		"git:user/repo",
		"git:git@github.com:user/repo.git",
		"git@github.com:user/repo.git",
		"git:git@github.com:user/repo@v3",
		"https://gitlab.com/group/subgroup/project",
		"https://gitlab.com/group/subgroup/project.git",
		"https://gitlab.com/group/project/-/tree/main",
		"https://bitbucket.org/team/repo",
		"https://bitbucket.org/team/repo.git",
		"https://bitbucket.org/team/repo/get/main.tar.gz",
		"https://gist.github.com/abcdef123456",
		"https://gist.github.com/owner/abcdef123456",
		"https://gist.github.com/owner/abcdef123456/raw",
		"https://git.sr.ht/~user/repo",
		"https://git.sr.ht/~user/repo/archive/main.tar.gz",
		"https://example.com/user/repo",
		"https://example.com/user/repo.git",
		"example.com/user/repo",
		"git:example.com/user/repo",
		"user/repo",
		"lodash",
		"../relative/path",
		"/absolute/path",
		"./file.tgz",
		"git:https://github.com/user/../evil",
		"https://github.com/user",
		"https://github.com/",
		"ftp://github.com/user/repo",
		"https://github.com/user/repo@",
		"https://www.github.com/user/repo",
		"https://github.com/user/repo?tab=readme",
		"",
		"   ",
		"git:   ",
		"git:github.com/",
		"GIT:user/repo",
		"https://github.com/User/Repo.Name",
	];

	const git = gitUrls.map((input) => ({
		input,
		result: plain(gitModule.parseGitUrl(input)) ?? null,
	}));

	const bugReportModule = await import(BUG_REPORT);
	const redactUrls = [
		"https://user:pw@example.com/x?api_key=abc&foo=1",
		"https://example.com/plain",
		"https://example.com/x?a=1&token=t&b=2",
		"https://example.com/x?token=t&token=u",
		"https://example.com/x?Token=upper",
		"https://example.com/a%20b?x=1&x=2",
		"https://example.com/path#fragment?api_key=no",
		"proxy:https://user:pw@example.com/x",
		"git+https://user:pw@example.com/r.git",
		"not a url at all",
		"",
		"mailto:user@example.com",
		"//example.com/protocol-relative",
		"https://example.com?cookie=c&authorization=a&passwd=p&secret=s&credential=c",
		"http://example.com:8080/x?x-api-key=k",
		"https://example.com/x?apiKey=camel&API_KEY=upper&apikey=lower",
	].map((input) => ({ input, result: bugReportModule.redactUrl(input) }));

	const redactJson = [
		'{"apiKey":"sk","name":"plain"}',
		'{"settings":{"apiKey":"sk","baseUrl":"https://alice:zzz@h/x"},"list":["https://h/?token=t"],"keep":3}',
		'{"2":"two","1":"one","b":1,"a":"https://h/?secret=s"}',
		'{"nested":[{"password":"p"},null,true]}',
		'["https://h/?token=t","plain"]',
		'{"nullish":null}',
	].map((input) => ({
		input,
		result: JSON.stringify(bugReportModule.redactJsonValue(JSON.parse(input))),
	}));

	const bugReport = {
		redactUrls,
		redactJson,
		files: [
			{
				metadata: { schemaVersion: 1, id: "0192f0", hint: null },
				diagnostics: { schemaVersion: 1, assistant: [] },
				sessionJsonl: '{"type":"message"}\n',
				summary: "## What went wrong\n",
			},
			{
				metadata: { schemaVersion: 1 },
				diagnostics: {},
				summary: "no trailing newline",
			},
			{ metadata: { schemaVersion: 1 }, diagnostics: { entries: [] } },
		].map((bundle) => ({
			// The documents are recorded as their text, not as objects: key order is part of what
			// `JSON.stringify(value, null, 2)` writes, and a JSON object in the fixture would lose
			// the order the report was built with.
			metadataText: JSON.stringify(bundle.metadata),
			diagnosticsText: JSON.stringify(bundle.diagnostics),
			sessionJsonl: bundle.sessionJsonl ?? null,
			summary: bundle.summary ?? null,
			files: bugReportModule.bugReportFiles(bundle),
		})),
		archiveNames: ["0192f0", "abc", "x.y"].map((id) => ({
			id,
			result: bugReportModule.bugReportArchiveFileName(id),
		})),
	};

	// `renderHighlightedHtml` takes the theme's formatters as functions. The fixture cannot hold a
	// function, so a theme is recorded as `{ scope: label }` plus an optional default label, and both
	// sides build the same formatter: `[label]text[/label]`.
	const syntaxHighlightModule = await import(SYNTAX_HIGHLIGHT);
	const themeFrom = (spec) => {
		const theme = {};
		for (const [scope, label] of Object.entries(spec.scopes ?? {})) {
			theme[scope] = (text) => `[${label}]${text}[/${label}]`;
		}
		if (spec.default !== null && spec.default !== undefined) {
			const label = spec.default;
			theme.default = (text) => `[${label}]${text}[/${label}]`;
		}
		return theme;
	};
	const syntaxHighlight = [
		{
			html: '<span class="hljs-keyword">if</span> x',
			spec: { scopes: { keyword: "keyword" } },
		},
		{
			html: '<span class="hljs-keyword">if</span> <span class="hljs-string">"x"</span> tail',
			spec: { scopes: { keyword: "keyword", string: "string" }, default: "plain" },
		},
		{
			html: '<span class="hljs-title function.invoke">f</span>',
			spec: { scopes: { title: "title" } },
		},
		{
			html: '<span class="hljs-template-tag">x</span>',
			spec: { scopes: { template: "template" } },
		},
		{
			html: ["one", "two", "", "three"].join("\n"),
			spec: { scopes: {}, default: "plain" },
		},
		{
			html: 'a &amp; b &lt;c&gt; <span class="hljs-number">1</span>',
			spec: { scopes: { number: "number" }, default: null },
		},
		{
			html: '<span class="hljs-keyword"><span class="hljs-string">nested</span></span> out',
			spec: { scopes: { keyword: "keyword", string: "string" }, default: "plain" },
		},
		{
			html: '<span class="foo hljs-comment">c</span>',
			spec: { scopes: { comment: "comment" } },
		},
		{
			html: 'unterminated <span class="hljs-keyword">tail',
			spec: { scopes: { keyword: "keyword" } },
		},
		{
			html: "</span>stray close",
			spec: { scopes: {}, default: "plain" },
		},
	].map(({ html, spec }) => ({
		html,
		spec,
		result: syntaxHighlightModule.renderHighlightedHtml(html, themeFrom(spec)),
	}));

	// `fetchWithRetry` is exercised in Rust against a scripted transport, since the original's
	// transport is the global `fetch`. What is recorded here is its policy surface: the parsed retry
	// count and the status set a retry applies to, both read from the module's own answers.
	const managementHttpModule = await import("/home/malachi/pi/packages/coding-agent/src/utils/management-http.ts");
	// `fetchWithRetry` calls the global `fetch`, so the suite replaces it with a scripted one for the
	// duration of the run and restores it afterwards. That pins the transport the same way the
	// provider suites do, and it means every case below records how many attempts the policy made.
	const realFetch = globalThis.fetch;
	const withScriptedFetch = async (status, run) => {
		let calls = 0;
		globalThis.fetch = async () => {
			calls += 1;
			return { status, ok: status >= 200 && status < 300, body: { cancel: async () => {} } };
		};
		try {
			await run();
		} finally {
			globalThis.fetch = realFetch;
		}
		return calls;
	};

	const retryable = [];
	for (const status of [200, 400, 408, 425, 429, 500, 501, 502, 503, 504, 505]) {
		const calls = await withScriptedFetch(status, () =>
			managementHttpModule.fetchWithRetry("https://example.com", undefined, { maxRetries: 1 }),
		);
		retryable.push({ status, calls });
	}
	const retryCounts = [];
	for (const maxRetries of [undefined, 0, -1, 2, 2.9, Number.NaN, Number.POSITIVE_INFINITY]) {
		const calls = await withScriptedFetch(500, () =>
			managementHttpModule.fetchWithRetry("https://example.com", undefined, { maxRetries }),
		);
		retryCounts.push({ maxRetries: maxRetries === undefined ? null : String(maxRetries), calls });
	}
	const transportFailureCounts = [];
	for (const maxRetries of [undefined, 0, 1]) {
		let calls = 0;
		globalThis.fetch = async () => {
			calls += 1;
			throw new Error("connection reset");
		};
		try {
			await managementHttpModule.fetchWithRetry("https://example.com", undefined, { maxRetries });
		} catch {
			// The last attempt's failure is the answer.
		} finally {
			globalThis.fetch = realFetch;
		}
		transportFailureCounts.push({
			maxRetries: maxRetries === undefined ? null : String(maxRetries),
			calls,
		});
	}

	const httpDispatcherModule = await import(HTTP_DISPATCHER);
	const httpDispatcher = {
		parse: [
			"300000",
			" 45000 ",
			"disabled",
			"DISABLED",
			"",
			"soon",
			"0x10",
			"1e3",
			"Infinity",
			"1500.9",
			"0",
			60000,
			0,
			-1,
			1.5,
			null,
			true,
			{},
			[],
		].map((input) => ({
			input,
			result: httpDispatcherModule.parseHttpIdleTimeoutMs(input) ?? null,
		})),
		format: [0, 30_000, 45_000, 60_000, 120_000, 300_000, 1500, 1, 123_456].map((input) => ({
			input,
			result: httpDispatcherModule.formatHttpIdleTimeoutMs(input),
		})),
	};

	return {
		ansi,
		ansiLines,
		html,
		changelog,
		versions,
		git,
		bugReport,
		httpDispatcher,
		syntaxHighlight,
		managementHttp: { retryable, retryCounts, transportFailureCounts },
	};
}

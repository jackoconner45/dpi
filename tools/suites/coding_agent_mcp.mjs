// Golden values for the coding agent's MCP configuration, trust store and session-cwd handling.
//
// Ported modules: core/mcp-servers.ts, extensions/mcp/config.ts, extensions/mcp/log.ts,
// core/radius-mcp.ts, core/session-cwd.ts, core/trust-manager.ts.
//
// What is recorded, and why each group is worth recording:
//
//   1. `validation` - `validateMcpServerConfig`'s verdict and the entry it returns, so pi's
//      `exposure`/`toolExposure`/`auth` checks, the alias rewrite and pi-mcp's own messages have to
//      match, not merely agree on validity.
//   2. `toolExposure`, `matcher`, `isMcpToolName`, `cwdCallback` - the small pure helpers, one case
//      per rule (exact name before pattern, first pattern wins, `*` is not `.`, ...).
//   3. `loadConfig` - both files read for real from a scratch directory: overrides, clashes, a
//      project `auth`, a broken file, `autoEnableCodemode`. Paths are recorded as `<root>/...` so the
//      Rust test can replay the same tree anywhere.
//   4. `edit` - `update`/`add`/`remove` rewrite a file: the recorded text is byte-exact, which is what
//      catches a lost key order, a changed indent or a missing trailing newline.
//   5. `log` - one log line per rule, with the instant pinned.
//   6. `radius` - which entry `planRadiusMcpServer` builds, including name selection and the removal
//      of `oauth`.
//   7. `trustOptions`, `trustParent`, `trustLookup`, `trustWrite`, `trustResources` - the trust
//      store's answers, its written file, and which project resources are gated.
//   8. `sessionCwd` - a session whose directory is gone: the issue, its two messages and its options.
//
// The scratch root is `/tmp` rather than `os.tmpdir()`: the trust walk reads every ancestor of the
// working directory, and `TMPDIR` may point inside the user's home, where `~/.agents/skills` would
// change the answer. Every path recorded here contains `<root>`, never the machine's own path.
//
// Usage: node tools/gen-golden.mjs coding_agent_mcp \
//   crates/dpi-coding-agent/tests/fixtures/coding_agent_mcp.json

import { mkdtempSync, mkdirSync, rmSync, writeFileSync, readFileSync, existsSync } from "node:fs";
import { registerHooks } from "node:module";
import { join, dirname } from "node:path";

// The two workspace packages these modules import resolve to `dist/` by default, and a source
// checkout has none: `source` is the condition their `exports` field names. Registered before the
// dynamic imports below, which are dynamic for that reason.
registerHooks({
	resolve(specifier, context, nextResolve) {
		if (specifier === "@earendil-works/pi-mcp") {
			return { url: "file:///home/malachi/pi/packages/mcp/src/index.ts", shortCircuit: true };
		}
		if (specifier.startsWith("@earendil-works/pi-ai/")) {
			return {
				url: `file:///home/malachi/pi/packages/ai/src/${specifier.slice("@earendil-works/pi-ai/".length)}.ts`,
				shortCircuit: true,
			};
		}
		if (specifier === "@earendil-works/pi-schema") {
			return { url: "file:///home/malachi/pi/packages/schema/src/index.ts", shortCircuit: true };
		}
		if (specifier === "@earendil-works/pi-telemetry") {
			return { url: "file:///home/malachi/pi/packages/telemetry/src/index.ts", shortCircuit: true };
		}
		return nextResolve(specifier, context);
	},
});

const SRC = "/home/malachi/pi/packages/coding-agent/src";

/** Every string in `value` with `root` replaced by `<root>`, so a fixture is machine-independent. */
function substitute(value, root) {
	if (typeof value === "string") return value.split(root).join("<root>");
	if (Array.isArray(value)) return value.map((item) => substitute(item, root));
	if (value && typeof value === "object") {
		const out = {};
		for (const [key, inner] of Object.entries(value)) out[key] = substitute(inner, root);
		return out;
	}
	return value;
}

/** Creates one case's directory tree from `{ relativePath: text | null }`. */
function makeTree(root, files) {
	for (const [path, text] of Object.entries(files ?? {})) {
		const full = join(root, path);
		if (text === null) {
			mkdirSync(full, { recursive: true });
			continue;
		}
		mkdirSync(dirname(full), { recursive: true });
		writeFileSync(full, text);
	}
}

/** Removes a case's directory so the next case starts empty. */
function clearTree(root) {
	rmSync(root, { recursive: true, force: true });
	mkdirSync(root, { recursive: true });
}

/** A copy of a value with `<root>` substituted by `root`, for replaying a setup or an expectation. */
function restore(value, root) {
	if (typeof value === "string") return value.split("<root>").join(root);
	if (Array.isArray(value)) return value.map((item) => restore(item, root));
	if (value && typeof value === "object") {
		const out = {};
		for (const [key, inner] of Object.entries(value)) out[key] = restore(inner, root);
		return out;
	}
	return value;
}

export async function generate() {
	const mcp = await import(`${SRC}/core/mcp-servers.ts`);
	const config = await import(`${SRC}/extensions/mcp/config.ts`);
	const log = await import(`${SRC}/extensions/mcp/log.ts`);
	const radius = await import(`${SRC}/core/radius-mcp.ts`);
	const trust = await import(`${SRC}/core/trust-manager.ts`);
	const cwd = await import(`${SRC}/core/session-cwd.ts`);

	const root = mkdtempSync(join("/tmp", "pi-coding-agent-mcp-"));
	const agentDir = join(root, "agent");
	const projectDir = join(root, "project");
	mkdirSync(agentDir, { recursive: true });
	mkdirSync(projectDir, { recursive: true });

	const recorded = {};

	try {
		// 1. validateMcpServerConfig.
		// [label, server name, entry]. The name is separate because the validator's first check is the
		// name's spelling, and most cases are about the entry.
		const VALIDATION_CASES = [
			["files", "files", { command: "npx", args: ["-y", "server"], env: { A: "1" }, cwd: "sub" }],
			["docs", "docs", { url: "https://example.com/mcp", headers: { Authorization: "Bearer ${TOKEN}" } }],
			["typed", "typed", { type: "streamable-http", url: "http://localhost:3000/mcp" }],
			["sse", "sse", { type: "sse", url: "https://a.example/sse" }],
			["bare", "s", { command: "x" }],
			["neither", "s", {}],
			["bad name", "bad name", { command: "x" }],
			["not an object", "s", "npx"],
			["bad args", "s", { command: "x", args: "a b" }],
			["bad timeout", "s", { command: "x", timeout: 0 }],
			["bad enabled", "s", { command: "x", enabled: "yes" }],
			["bad url", "s", { url: "file:///x" }],
			["alias", "s", { command: "x", exposure: "codemode-deferred" }],
			["tool alias", "s", { command: "x", toolExposure: { read: "codemode-deferred", "mcp__*": "hidden" } }],
			["exposure", "s", { command: "x", exposure: "sometimes" }],
			["tool exposure", "s", { command: "x", toolExposure: { read: "sometimes" } }],
			["tool exposure map", "s", { command: "x", toolExposure: [] }],
			["auth", "s", { url: "https://a.example", auth: { provider: "radius" } }],
			["auth empty", "s", { url: "https://a.example", auth: { provider: "" } }],
			["auth insecure", "s", { url: "http://a.example/mcp", auth: { provider: "radius" } }],
			["auth loopback", "s", { url: "http://127.0.0.1:9000/mcp", auth: { provider: "radius" } }],
			["cimd", "s", { url: "https://a.example", oauth: { clientRegistration: "cimd" } }],
			[
				"cimd callback",
				"s",
				{ url: "https://a.example", oauth: { clientRegistration: "cimd", callbackUrl: "http://localhost/callback" } },
			],
			[
				"cimd other path",
				"s",
				{ url: "https://a.example", oauth: { clientRegistration: "cimd", callbackUrl: "http://localhost/other" } },
			],
			["unknown fields", "s", { command: "x", shared: true, runOn: "host", description: "Docs", timeout: 30 }],
		];
		// `entryText` is the entry as the original object wrote it: `toolExposure`'s rule is "the first
		// pattern in the object wins", so its key order is part of the input, and a JSON round-trip
		// through a sorted map would lose it.
		recorded.validation = VALIDATION_CASES.map(([label, name, entry]) => {
			const result = mcp.validateMcpServerConfig(name, entry);
			const entryText = JSON.stringify(entry);
			if (typeof result === "string") {
				return { label, name, entryText, error: result, kind: null, config: null };
			}
			return { label, name, entryText, error: null, kind: "url" in result ? "http" : "stdio", config: result };
		});

		// 2. The small helpers.
		const exposed = (entry) => mcp.validateMcpServerConfig("s", entry);
		recorded.toolExposure = [
			{ entry: { command: "x" }, tool: "read" },
			{ entry: { command: "x", exposure: "direct" }, tool: "read" },
			{ entry: { command: "x", exposure: "direct", toolExposure: { read: "hidden" } }, tool: "read" },
			{
				entry: { command: "x", toolExposure: { "mcp__*": "deferred", "*": "hidden" } },
				tool: "mcp__docs__search",
			},
			{ entry: { command: "x", toolExposure: { "mcp__*": "deferred", "*": "hidden" } }, tool: "write" },
			{ entry: { command: "x", toolExposure: { "a*": "hidden", "*b": "direct" } }, tool: "ab" },
		].map(({ entry, tool }) => ({
			entryText: JSON.stringify(entry),
			tool,
			exposure: mcp.getMcpToolExposure(exposed(entry), tool),
		}));

		recorded.matcher = [
			{ entries: ["read", "mcp__*", "a.b"], names: ["read", "mcp__docs__x", "a.b", "axb", "write", "READ"] },
			{ entries: [], names: ["read"] },
			{ entries: ["*"], names: ["", "anything", "a\nb"] },
			{ entries: ["a*b*c"], names: ["abc", "axxbyyc", "acb", "abcd"] },
			// `$` matches before one final line terminator, which is JavaScript's rule and the
			// reason these belong in the fixture rather than only in a unit test.
			{ entries: ["a*b", "a", "a*"], names: ["a\n", "ab\r\n", "a\n\n", "a\rb", "b"] },
		].map(({ entries, names }) => {
			const matches = mcp.createToolNameMatcher(entries);
			return { entries, results: Object.fromEntries(names.map((name) => [name, matches(name)])) };
		});

		recorded.isMcpToolName = [
			"mcp__docs__search",
			"mcp__",
			"read",
			"list_mcp_resources",
			"list_mcp_resource_templates",
			"read_mcp_resource",
			"mcp_docs",
		].map((name) => ({ name, isMcp: mcp.isMcpToolName(name) }));

		recorded.cwdCallback = [undefined, "http://localhost:8080/callback", "http://127.0.0.1/callback", "http://[::1]/callback", "http://localhost/other", "https://example.com/callback"].map(
			(callbackUrl) => ({
				callbackUrl: callbackUrl ?? null,
				ok: mcp.isClientMetadataDocumentCallback(callbackUrl),
			}),
		);

		// 3. loadMcpConfig.
		const loadCases = [
			{
				name: "global_only",
				files: {
					"agent/mcp.json": JSON.stringify(
						{ mcpServers: { files: { command: "npx", args: ["-y", "files"] } } },
						null,
						"\t",
					),
				},
				projectTrusted: true,
			},
			{
				name: "project_replaces_and_overrides",
				files: {
					"agent/mcp.json": JSON.stringify({
						mcpServers: {
							files: { command: "npx", args: ["-y", "files"], enabled: true },
							docs: { url: "https://example.com/mcp" },
						},
					}),
					"project/.pi/mcp.json": JSON.stringify({
						autoEnableCodemode: false,
						mcpServers: {
							files: { enabled: false, exposure: "hidden" },
							docs: { url: "http://localhost:3000/mcp", exposure: "direct" },
						},
					}),
				},
				projectTrusted: true,
			},
			{
				name: "untrusted_project_is_not_read",
				files: {
					"agent/mcp.json": JSON.stringify({ mcpServers: { files: { command: "x" } } }),
					"project/.pi/mcp.json": JSON.stringify({ mcpServers: { files: { command: "other" } } }),
				},
				projectTrusted: false,
			},
			{
				name: "refusals",
				files: {
					"agent/mcp.json": JSON.stringify({
						mcpServers: {
							"my-server": { command: "x" },
							my_server: { command: "y" },
							broken: { command: "x", exposure: "nope" },
							override_without_base: { enabled: false },
						},
					}),
					"project/.pi/mcp.json": JSON.stringify({
						mcpServers: {
							missing: { enabled: false },
							"my-server": { enabled: false, command: "z" },
							extra: { enabled: false, url: "https://a.example" },
							authed: { url: "https://a.example", auth: { provider: "radius" } },
						},
					}),
				},
				projectTrusted: true,
			},
			{
				// A file `JSON.parse` cannot read is not part of this fixture: the message is V8's,
				// and the port reports the parser's own wording. A file that parses but has the wrong
				// shape is, because that message is the module's.
				name: "wrong_shape",
				files: {
					"agent/mcp.json": JSON.stringify({ mcpServers: [] }),
					"project/.pi/mcp.json": JSON.stringify([1, 2]),
				},
				projectTrusted: true,
			},
			{
				name: "no_files",
				files: {},
				projectTrusted: true,
			},
			{
				name: "auto_enable_wrong_type",
				files: { "agent/mcp.json": JSON.stringify({ autoEnableCodemode: "yes", mcpServers: {} }) },
				projectTrusted: false,
			},
		];
		recorded.loadConfig = loadCases.map(({ name, files, projectTrusted }) => {
			clearTree(join(root, "load"));
			makeTree(join(root, "load"), files);
			const base = join(root, "load");
			const loaded = config.loadMcpConfig({
				agentDir: join(base, "agent"),
				cwd: join(base, "project"),
				projectTrusted,
			});
			return substitute(
				{
					name,
					files,
					projectTrusted,
					servers: loaded.servers.map((server) => ({
						name: server.name,
						kind: "url" in server.config ? "http" : "stdio",
						config: server.config,
						source: server.source,
						scope: server.scope ?? null,
						override: server.override ?? null,
					})),
					autoEnableCodemode: loaded.autoEnableCodemode ?? null,
					errors: loaded.errors,
					projectConfig: loaded.projectConfig ?? null,
				},
				root,
			);
		});

		// 4. The edits.
		const editCases = [
			{
				name: "disable_in_global",
				file: '{\n    "mcpServers": {\n        "files": {\n            "command": "npx"\n        }\n    }\n}\n',
				action: { kind: "update", name: "files", patch: { enabled: false } },
			},
			{
				name: "re_enable_removes_the_key",
				file: '{\n\t"mcpServers": {\n\t\t"files": {\n\t\t\t"command": "npx",\n\t\t\t"enabled": false,\n\t\t\t"exposure": "hidden"\n\t\t}\n\t}\n}\n',
				action: { kind: "update", name: "files", patch: { enabled: true, exposure: "codemode" } },
			},
			{
				name: "override_created_in_project",
				file: '{\n  "mcpServers": {}\n}\n',
				action: { kind: "update", name: "files", patch: { enabled: false }, override: true },
			},
			{
				name: "override_keeps_defaults",
				file: '{\n  "other": 1\n}\n',
				action: { kind: "update", name: "files", patch: { enabled: true, exposure: "codemode" }, override: true },
			},
			{
				name: "update_missing",
				file: '{\n  "mcpServers": {}\n}\n',
				action: { kind: "update", name: "files", patch: { enabled: false } },
			},
			{
				name: "add_replaces",
				file: '{\n  "mcpServers": {\n    "files": {\n      "command": "old",\n      "shared": true\n    }\n  }\n}\n',
				action: {
					kind: "add",
					name: "files",
					config: { command: "new", args: ["-y"] },
					// The entry as it would be validated from a file, key order included: the test
					// parses this text, because the fixture's parsed copy lost that order.
					configText: JSON.stringify({ command: "new", args: ["-y"] }),
				},
			},
			{
				name: "add_creates_file",
				file: null,
				action: {
					kind: "add",
					name: "docs",
					config: { url: "https://example.com/mcp" },
					configText: JSON.stringify({ url: "https://example.com/mcp" }),
				},
			},
			{
				name: "remove",
				file: '{\n  "mcpServers": {\n    "a": { "command": "x" },\n    "b": { "command": "y" }\n  },\n  "keep": true\n}\n',
				action: { kind: "remove", name: "a" },
			},
			{
				name: "remove_missing",
				file: '{\n  "mcpServers": {\n    "b": { "command": "y" }\n  }\n}\n',
				action: { kind: "remove", name: "a" },
			},
			{
				name: "not_a_server_map",
				file: '{\n  "mcpServers": []\n}\n',
				action: { kind: "remove", name: "a" },
			},
			{
				// `JSON.stringify`'s `space` is cut to ten characters, so a twelve-space file is
				// rewritten with ten.
				name: "deep_indent_is_cut_to_ten",
				file: '{\n            "mcpServers": {}\n}\n',
				action: { kind: "add", name: "x", config: { command: "y" }, configText: JSON.stringify({ command: "y" }) },
			},
			{
				// A CRLF file keeps its indentation and gains `\n` line breaks, as the original's
				// `JSON.stringify` output plus its trailing newline does.
				name: "crlf_file",
				file: '{\r\n\t"mcpServers": {}\r\n}\r\n',
				action: { kind: "add", name: "x", config: { command: "y" }, configText: JSON.stringify({ command: "y" }) },
			},
		];
		recorded.edit = editCases.map(({ name, file, action }) => {
			clearTree(join(root, "edit"));
			const path = join(root, "edit", "nested", "mcp.json");
			if (file !== null) {
				mkdirSync(dirname(path), { recursive: true });
				writeFileSync(path, file);
			}
			let result = null;
			let error = null;
			try {
				if (action.kind === "update") {
					config.updateMcpServerConfig(path, action.name, action.patch, { override: action.override });
					result = true;
				} else if (action.kind === "add") {
					result = config.addMcpServerConfig(path, action.name, action.config);
				} else {
					result = config.removeMcpServerConfig(path, action.name);
				}
			} catch (thrown) {
				error = thrown.message.split(root).join("<root>");
			}
			return {
				name,
				file,
				action,
				result,
				error,
				text: existsSync(path) ? readFileSync(path, "utf8").split(root).join("<root>") : null,
			};
		});

		// 5. Log lines.
		recorded.log = [
			{ server: "docs", params: { level: "info", logger: "fetch", data: "started" } },
			{ server: "docs", params: { data: { nested: [1, "two", null] } } },
			{ server: "s", params: { level: "error", logger: "", data: "boom" } },
			{ server: "s", params: { data: "line one\nline two\r\nline three" } },
			{ server: "s", params: "raw string params" },
			{ server: "s", params: { level: "debug", data: { b: 1, a: 2 } } },
			// No `data` at all: the original logs `String(undefined)`.
			{ server: "s", params: { level: "notice" } },
		].map(({ server, params }) => ({
			server,
			// The text, not the parsed value: `JSON.stringify`'s own order is what the line shows, and
			// a parsed copy in a sorted map would not carry it.
			paramsText: JSON.stringify(params),
			nowMs: 1731000000000,
			line: log.formatMcpLogMessage(server, params, new Date(1731000000000)),
		}));

		// 6. planRadiusMcpServer.
		const radiusCases = [
			{ name: "missing", files: {}, providerId: "radius" },
			{ name: "existing_gateway", files: { "agent/mcp.json": JSON.stringify({ mcpServers: { docs: { url: "https://radius.pi.dev/mcp/" } } }) }, providerId: "radius" },
			{ name: "already_logged_in", files: { "agent/mcp.json": JSON.stringify({ mcpServers: { radius: { url: "https://radius.pi.dev/mcp", auth: { provider: "radius" } } } }) }, providerId: "radius" },
			{
				name: "name_taken",
				files: {
					"agent/mcp.json": JSON.stringify({ mcpServers: { radius: { command: "x" }, radius_mcp: { command: "y" } } }),
				},
				providerId: "radius",
			},
			{
				name: "project_ignored",
				files: {
					"project/.pi/mcp.json": JSON.stringify({ mcpServers: { radius: { url: "https://radius.pi.dev/mcp", auth: { provider: "radius" } } } }),
				},
				providerId: "radius",
			},
		];
		recorded.radius = radiusCases.map(({ name, files, providerId }) => {
			clearTree(join(root, "radius"));
			makeTree(join(root, "radius"), files);
			const base = join(root, "radius");
			const plan = radius.planRadiusMcpServer(providerId, join(base, "agent"), join(base, "project"));
			return substitute(
				{
					name,
					files,
					providerId,
					plan: plan ? { mcpPath: plan.mcpPath, name: plan.name, config: plan.config } : null,
				},
				root,
			);
		});

		// 7. Trust.
		clearTree(join(root, "tools"));
		const trustRoot = join(root, "tools");
		const cases = join(trustRoot, "cases");
		const deep = join(cases, "a", "b", "c");
		mkdirSync(deep, { recursive: true });
		const home = join(trustRoot, "home");
		mkdirSync(home, { recursive: true });

		recorded.trustOptions = [
			{ cwd: join(trustRoot, "one"), includeSessionOnly: false },
			{ cwd: join(trustRoot, "one"), includeSessionOnly: true },
			{ cwd: "/", includeSessionOnly: false },
		].map(({ cwd: dir, includeSessionOnly }) => ({
			cwd: dir,
			includeSessionOnly,
			options: trust.getProjectTrustOptions(dir, { includeSessionOnly }),
		}));

		recorded.trustParent = [join(trustRoot, "one", "two"), "/", "/tmp/"].map((dir) => ({
			cwd: dir,
			parent: trust.getProjectTrustParentPath(dir) ?? null,
		}));

		// A store written by hand, then queried from several directories.
		const agentTrust = join(trustRoot, "agent");
		mkdirSync(agentTrust, { recursive: true });
		const trustData = {
			[join(cases)]: true,
			[join(cases, "a", "b")]: false,
			[join(trustRoot, "nulled")]: null,
			[join(trustRoot, "nulled", "child")]: true,
		};
		const trustText = `${JSON.stringify(trustData, null, 2)}\n`;
		writeFileSync(join(agentTrust, "trust.json"), trustText);
		const store = new trust.ProjectTrustStore(agentTrust);
		const lookupQueries = [
			join(cases, "a", "b", "c"),
			join(cases, "a"),
			join(cases, "a", "b"),
			join(trustRoot, "nulled", "child"),
			join(trustRoot, "nulled"),
			join(trustRoot, "elsewhere"),
		].map((dir) => {
			const entry = store.getEntry(dir);
			return {
				cwd: dir,
				decision: store.get(dir),
				path: entry?.path ?? null,
				entryDecision: entry?.decision ?? null,
			};
		});
		recorded.trustLookup = { text: trustText, queries: lookupQueries };

		recorded.trustWrite = (() => {
			const dir = join(trustRoot, "write");
			mkdirSync(join(dir, "agent"), { recursive: true });
			const store = new trust.ProjectTrustStore(join(dir, "agent"));
			const updates = [
				{ path: join(dir, "z"), decision: true },
				{ path: join(dir, "a"), decision: false },
				{ path: join(dir, "m"), decision: null },
				{ path: join(dir, "keep"), decision: true },
			];
			store.setMany(updates);
			store.set(join(dir, "keep"), null);
			return {
				updates: updates.map(({ path, decision }) => ({ path, decision })),
				text: readFileSync(join(dir, "agent", "trust.json"), "utf8"),
				after: [
					store.get(join(dir, "z")),
					store.get(join(dir, "a")),
					store.get(join(dir, "m")),
					store.get(join(dir, "keep")),
				],
			};
		})();

		// `hasTrustRequiringProjectResources` reads `$HOME`; pin it for the run.
		const realHome = process.env.HOME;
		process.env.HOME = home;
		try {
			clearTree(join(trustRoot, "resources"));
			const resources = join(trustRoot, "resources");
			makeTree(resources, {
				"home/.agents/skills/user-skill": "x",
				"plain/project": null,
				"with-settings/.pi/settings.json": "{}",
				"with-mcp/.pi/mcp.json": "{}",
				"with-skills/project/.agents/skills/local": "x",
				"with-user-skills/.agents/skills": null,
			});
			recorded.trustResources = {
				home,
				files: {
					"home/.agents/skills/user-skill": "x",
					"plain/project": null,
					"with-settings/.pi/settings.json": "{}",
					"with-mcp/.pi/mcp.json": "{}",
					"with-skills/project/.agents/skills/local": "x",
					"with-user-skills/.agents/skills": null,
				},
				queries: [
					join(resources, "plain", "project"),
					join(resources, "with-settings"),
					join(resources, "with-mcp"),
					join(resources, "with-skills", "project"),
					join(resources, "with-user-skills"),
					join(home, ".agents", "skills"),
				].map((dir) => ({ cwd: dir, gated: trust.hasTrustRequiringProjectResources(dir) })),
			};
		} finally {
			if (realHome === undefined) delete process.env.HOME;
			else process.env.HOME = realHome;
		}

		// 8. Session cwd.
		clearTree(join(root, "cwd"));
		const cwdRoot = join(root, "cwd");
		mkdirSync(join(cwdRoot, "present"), { recursive: true });
		const sessionSource = (cwdPath, sessionFile) => ({
			getCwd: () => cwdPath,
			getSessionFile: () => sessionFile,
		});
		recorded.sessionCwd = [
			{ cwd: join(cwdRoot, "missing"), file: join(cwdRoot, "s.jsonl") },
			{ cwd: join(cwdRoot, "present"), file: join(cwdRoot, "s.jsonl") },
			{ cwd: join(cwdRoot, "missing"), file: undefined },
			{ cwd: "", file: join(cwdRoot, "s.jsonl") },
		].map(({ cwd: dir, file }) => {
			const issue = cwd.getMissingSessionCwdIssue(sessionSource(dir, file), join(cwdRoot, "fallback"));
			return {
				cwd: dir,
				file: file ?? null,
				issue: issue ?? null,
				error: issue ? cwd.formatMissingSessionCwdError(issue) : null,
				prompt: issue ? cwd.formatMissingSessionCwdPrompt(issue) : null,
				options: issue ? cwd.getMissingSessionCwdOptions(issue) : null,
			};
		});


		// 9. Tools: `extensions/mcp/tools.ts`.
		//
		// What is recorded is what the model and a script receive: the converted content, the
		// details, the structured result (without `_meta`), the error flag, and the tool's declared
		// schemas as JSON text. The schemas are text because their order is part of what a provider
		// reads, and a parsed copy in a sorted map would lose it.
		const tools = await import(`${SRC}/extensions/mcp/tools.ts`);
		// Not `toolExposure`: that name already holds the per-tool rule's cases above.
		recorded.exposureMapping = ["codemode", "deferred", "direct", "hidden"].map((exposure) => ({
			exposure,
			toolExposure: tools.toToolExposure(exposure),
		}));

		const saveStub = () => {
			const saved = [];
			const saveOutput = async (data, extension) => {
				saved.push({
					data: typeof data === "string" ? data : `<${Buffer.from(data).toString("base64")}>`,
					extension,
				});
				return `/tmp/saved${extension}`;
			};
			return { saved, saveOutput };
		};
		const CONVERT_CASES = [
			{
				name: "content_blocks",
				result: {
					content: [
						{ type: "text", text: "line one" },
						{ type: "text", text: "line two" },
						{ type: "image", data: "AAAA", mimeType: "image/png" },
						{ type: "audio", data: "", mimeType: "audio/wav" },
					],
				},
				options: {},
			},
			{
				name: "resource_link_readable",
				result: {
					content: [
						{
							type: "resource_link",
							uri: "docs://guide",
							name: "guide",
							title: "The Guide",
							mimeType: "text/markdown",
							size: 2048,
							description: "How to use it",
						},
					],
				},
				options: { readableResources: true },
			},
			{
				name: "resource_link_unreadable",
				result: { content: [{ type: "resource_link", uri: "docs://guide", name: "guide" }] },
				options: { readableResources: false },
			},
			{
				name: "binary_resource_saved",
				result: {
					content: [
						{
							type: "resource",
							resource: { uri: "file:///r/report.pdf", mimeType: "application/pdf", blob: "JVBERg==" },
						},
						{ type: "resource", resource: { uri: "docs://logo", mimeType: "image/png", blob: "AAAA" } },
					],
				},
				options: {},
			},
			{
				name: "error_without_text",
				result: { content: [], isError: true },
				options: {},
			},
			{
				name: "error_with_text",
				result: { content: [{ type: "text", text: "nope" }], isError: true },
				options: {},
			},
			{
				name: "structured_only",
				result: { content: [], structuredContent: [{ id: 1 }, null] },
				options: {},
			},
			{
				name: "meta_is_dropped",
				result: {
					content: [{ type: "text", text: "ok" }],
					structuredContent: { ok: true },
					_meta: { trace: "x" },
					custom: 7,
				},
				options: {},
			},
			{
				name: "long_text_is_cut",
				result: { content: [{ type: "text", text: `${"a".repeat(15000)}${"b".repeat(15000)}` }] },
				options: {},
			},
		];
		recorded.convertResult = [];
		for (const testCase of CONVERT_CASES) {
			const { saved, saveOutput } = saveStub();
			const converted = await tools.convertMcpResult("docs", "t", testCase.result, {
				saveOutput,
				...testCase.options,
			});
			recorded.convertResult.push({
				name: testCase.name,
				resultText: JSON.stringify(testCase.result),
				options: testCase.options,
				content: converted.content,
				details: converted.details,
				structuredContent: converted.structuredContent,
				isError: converted.isError ?? null,
				saved,
			});
		}

		// A definition whose input schema is beyond this crate's schema AST: `$defs`, a `$ref`, an
		// `anyOf` and a vendor keyword. The model must be sent all of it.
		const DECLARED_TOOL = {
			name: "search",
			title: "Docs search",
			description: "  Search the docs.  ",
			inputSchema: {
				type: "object",
				properties: {
					query: { type: "string" },
					mode: { anyOf: [{ const: "fast" }, { $ref: "#/$defs/Slow" }] },
					extra: { type: "object", $ref: "#/$defs/Slow" },
				},
				required: ["query"],
				$defs: { Slow: { type: "object", properties: { wait: { type: "number" } } } },
				"x-vendor-thing": { note: "kept" },
			},
			outputSchema: { type: "object", properties: { hits: { type: "array" } } },
			annotations: { title: "Ignore me", readOnlyHint: true, destructiveHint: "not a boolean", openWorldHint: false },
		};
		const createDefinition = (tool, overrides = {}) => {
			const calls = [];
			const definition = tools.createMcpToolDefinition({
				server: "docs",
				tool,
				name: "mcp__docs__search",
				exposure: "codemode",
				namespace: { name: "mcp__docs", aliases: ["docs"], description: "Docs", instructions: "Read the docs." },
				timeoutMs: 1234,
				readableResources: () => true,
				getClient: async () => ({
					callTool: async (name, args, options) => {
						calls.push({
							name,
							args,
							timeoutMs: options.timeoutMs,
							hasSignal: options.signal !== undefined,
						});
						options.onProgress?.({ progress: 1, total: 3 });
						options.onProgress?.({ progress: 2, message: "Halfway" });
						return { content: [{ type: "text", text: "found it" }] };
					},
				}),
				...overrides,
			});
			return { definition, calls };
		};
		// The port's JSON objects are serde maps at this boundary, whose keys are sorted; a text
		// comparison therefore uses the same order on both sides, and the parse-only field still
		// checks that nothing was dropped.
		const withSortedKeys = (value) => {
			if (Array.isArray(value)) return value.map(withSortedKeys);
			if (value && typeof value === "object") {
				return Object.fromEntries(Object.keys(value).sort().map((key) => [key, withSortedKeys(value[key])]));
			}
			return value;
		};
		const recordDefinition = async (label, tool, overrides) => {
			const { definition, calls } = createDefinition(tool, overrides);
			const updates = [];
			const result = await definition.execute("call-1", { query: "x" }, undefined, (update) => updates.push(update));
			return {
				label,
				toolText: JSON.stringify(tool),
				name: definition.name,
				labelText: definition.label,
				description: definition.description,
				exposure: definition.exposure,
				namespace: definition.namespace ?? null,
				parametersText: JSON.stringify(definition.parameters),
				parametersSortedText: JSON.stringify(withSortedKeys(definition.parameters)),
				outputSchemaText: JSON.stringify(definition.outputSchema),
				outputSchemaSortedText: JSON.stringify(withSortedKeys(definition.outputSchema)),
				annotations: definition.annotations ?? null,
				calls,
				updates,
				result: {
					content: result.content,
					details: result.details ?? null,
					structuredContent: result.structuredContent ?? null,
					isError: result.isError ?? null,
				},
			};
		};
		recorded.toolDefinitions = [];
		recorded.toolDefinitions.push(await recordDefinition("full", DECLARED_TOOL));
		recorded.toolDefinitions.push(
			await recordDefinition("title_fallback", {
				name: "quiet",
				title: "Quiet tool",
				inputSchema: { type: "object" },
			}),
		);
		recorded.toolDefinitions.push(
			await recordDefinition("no_description", { name: "bare", inputSchema: { type: "object" } }),
		);

		// 10. Resources: `extensions/mcp/resources.ts`.
		const resources = await import(`${SRC}/extensions/mcp/resources.ts`);
		const recordDefinitions = () =>
			resources.createMcpResourceToolDefinitions({ exposure: "direct", servers: () => [] }).map((definition) => ({
				name: definition.name,
				label: definition.label,
				description: definition.description,
				parametersText: JSON.stringify(definition.parameters),
				parametersSortedText: JSON.stringify(withSortedKeys(definition.parameters)),
				outputSchemaText: JSON.stringify(definition.outputSchema),
				outputSchemaSortedText: JSON.stringify(withSortedKeys(definition.outputSchema)),
				exposure: definition.exposure,
				annotations: definition.annotations ?? null,
			}));
		recorded.resourceDefinitions = recordDefinitions();

		// A resource server as the tools see it. `calls` records what was asked of it.
		const resourceServer = (name, behaviour = {}) => {
			const calls = [];
			const resourcesOf = behaviour.resources ?? [];
			const templates = behaviour.templates ?? [];
			return {
				name,
				calls,
				timeoutMs: 5000,
				async resourcesPage(cursor) {
					calls.push({ method: "resourcesPage", cursor: cursor ?? null });
					if (behaviour.fail) throw new Error(behaviour.fail);
					return { resources: resourcesOf, nextCursor: behaviour.nextCursor };
				},
				async resourceTemplatesPage(cursor) {
					calls.push({ method: "resourceTemplatesPage", cursor: cursor ?? null });
					if (behaviour.fail) throw new Error(behaviour.fail);
					return { resourceTemplates: templates, nextCursor: behaviour.nextCursor };
				},
				async allResources() {
					calls.push({ method: "allResources" });
					if (behaviour.fail) throw new Error(behaviour.fail);
					return resourcesOf;
				},
				async allResourceTemplates() {
					calls.push({ method: "allResourceTemplates" });
					if (behaviour.fail) throw new Error(behaviour.fail);
					return templates;
				},
				async readResource(uri) {
					calls.push({ method: "readResource", uri });
					if (behaviour.readFail) throw new Error(behaviour.readFail);
					return behaviour.read ?? { contents: [] };
				},
			};
		};
		const RESOURCE_CASES = [
			{
				name: "list_one_server",
				tool: "list",
				params: { server: "docs" },
				behaviours: [
					{
						name: "docs",
						resources: [
							{ uri: "docs://a", name: "a", title: "A", mimeType: "text/plain", size: 3, _meta: { x: 1 }, icons: [{}] },
							{ uri: "ui://app", name: "app", mimeType: "text/html; profile=mcp-app" },
							{ uri: "ui://other", name: "other" },
						],
						nextCursor: "c2",
					},
				],
			},
			{
				name: "cursor_without_server",
				tool: "list",
				params: { cursor: "c1" },
				behaviours: [{ name: "docs" }],
			},
			{
				name: "unknown_server",
				tool: "list",
				params: { server: "nope" },
				behaviours: [{ name: "docs" }],
			},
			{
				name: "all_servers_sorted",
				tool: "list",
				params: {},
				behaviours: [
					{ name: "zeta", resources: [{ uri: "z://1", name: "z" }] },
					{ name: "alpha", resources: [{ uri: "a://1", name: "a" }] },
				],
			},
			{
				name: "all_servers_with_a_failure",
				tool: "list",
				params: {},
				behaviours: [{ name: "broken", fail: "boom" }, { name: "ok", resources: [{ uri: "o://1", name: "o" }] }],
			},
			{
				name: "bad_argument_type",
				tool: "list",
				params: { server: 7 },
				behaviours: [{ name: "docs" }],
			},
			{
				name: "templates_one_server",
				tool: "templates",
				params: { server: "docs" },
				behaviours: [
					{
						name: "docs",
						templates: [
							{ uriTemplate: "docs://{id}", name: "by id", mimeType: "text/plain", _meta: { y: 2 } },
							{ uriTemplate: "ui://{id}", name: "app", mimeType: "text/html;profile=\"mcp-app\"" },
						],
					},
				],
			},
			{
				name: "read_multiple",
				tool: "read",
				params: { server: "docs", uri: "docs://dir" },
				behaviours: [
					{
						name: "docs",
						read: {
							contents: [
								{ uri: "docs://a", text: "first", _meta: { z: 1 } },
								{ uri: "docs://b", mimeType: "application/pdf", blob: "JVBERg==" },
							],
						},
					},
				],
			},
			{
				name: "read_empty",
				tool: "read",
				params: { server: "docs", uri: "docs://empty" },
				behaviours: [{ name: "docs", read: { contents: [] } }],
			},
			{
				name: "read_missing_arguments",
				tool: "read",
				params: { uri: "docs://a" },
				behaviours: [{ name: "docs" }],
			},
			{
				name: "read_failure",
				tool: "read",
				params: { server: "docs", uri: "docs://a" },
				behaviours: [{ name: "docs", readFail: "no such resource" }],
			},
			{
				name: "blank_server_is_absent",
				tool: "templates",
				params: { server: "   " },
				behaviours: [{ name: "docs", templates: [] }],
			},
		];
		recorded.resourceCalls = [];
		for (const testCase of RESOURCE_CASES) {
			const servers = testCase.behaviours.map(({ name, ...behaviour }) => resourceServer(name, behaviour));
			const definitions = resources.createMcpResourceToolDefinitions({
				exposure: "deferred",
				servers: () => servers,
			});
			const toolName =
				testCase.tool === "list"
					? "list_mcp_resources"
					: testCase.tool === "templates"
						? "list_mcp_resource_templates"
						: "read_mcp_resource";
			const definition = definitions.find((candidate) => candidate.name === toolName);
			let result = null;
			let error = null;
			try {
				const converted = await definition.execute("call-1", testCase.params, undefined);
				result = {
					content: converted.content,
					details: converted.details ?? null,
					structuredContent: converted.structuredContent ?? null,
				};
			} catch (thrown) {
				error = thrown instanceof Error ? thrown.message : String(thrown);
			}
			recorded.resourceCalls.push({
				name: testCase.name,
				tool: toolName,
				params: testCase.params,
				behaviours: testCase.behaviours,
				result,
				error,
				calls: servers.map((server) => ({ server: server.name, calls: server.calls })),
			});
		}

		// 11. The `mcp_servers` section: `extensions/mcp/index.ts`.
		const index = await import(`${SRC}/extensions/mcp/index.ts`);
		const entry = (name, config) => ({ name, config, source: "/agent/mcp.json", scope: "global" });
		const sectionCase = (name, servers) => ({
			name,
			servers: servers.map((server) => ({
				name: server.entry.name,
				configText: JSON.stringify(server.entry.config),
				instructions: server.connection?.instructions ?? null,
			})),
			section: index.renderServersSection(servers) ?? null,
		});
		recorded.serversSection = [
			sectionCase("mixed", [
				{ entry: entry("docs", { url: "https://docs.example/mcp", exposure: "codemode", description: "Docs search" }) },
				{ entry: entry("later", { command: "x", exposure: "deferred" }), connection: { instructions: "Use sparingly." } },
				{ entry: entry("direct", { command: "y", exposure: "direct" }) },
				{ entry: entry("off", { command: "z", enabled: false }) },
			]),
			sectionCase("tool_override_makes_it_indirect", [
				{ entry: entry("mixed", { command: "x", exposure: "direct", toolExposure: { read: "codemode" } }) },
			]),
			sectionCase("none", [{ entry: entry("direct", { command: "x", exposure: "direct" }) }]),
			sectionCase("empty", []),
			sectionCase("long_description", [
				{
					entry: entry("docs", { command: "x", description: "d".repeat(400) }),
					connection: { instructions: `i${"e".repeat(400)}` },
				},
			]),
			sectionCase("many_servers", [
				...Array.from({ length: 40 }, (_, index) => ({
					entry: entry(`s${String(index).padStart(2, "0")}`, { command: "x", description: `Server ${index} does things` }),
				})),
			]),
			sectionCase("two_routes", [
				{ entry: entry("a", { command: "x", exposure: "codemode" }) },
				{ entry: entry("b", { command: "y", exposure: "deferred" }) },
			]),
		];
		recorded.maxServersSectionChars = index.MAX_SERVERS_SECTION_CHARS;
		recorded.mcpServersSection = index.MCP_SERVERS_SECTION;

		return substitute(recorded, root);
	} finally {
		rmSync(root, { recursive: true, force: true });
	}
}

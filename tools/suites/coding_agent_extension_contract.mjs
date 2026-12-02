// Golden values for the Rust extension contract (core/extensions/types.ts).
//
// The contract is not a type-for-type port, so there is no byte stream to record. What *is* recorded
// is the part that must not drift: the set of events the original's `ExtensionEvent` union declares,
// and the events the contract deliberately leaves to the TUI. A port that missed an event, or
// invented one, then fails a test that could not have been written from memory.
//
// The list is derived rather than transcribed: the suite reads the union's text and extracts the
// member names, then checks each name appears as a `type:` literal somewhere in the module. That way a
// new event upstream shows up here without anyone editing this file.
//
// Usage: node tools/gen-golden.mjs coding_agent_extension_contract \
//   crates/dpi-coding-agent/tests/fixtures/coding_agent_extension_contract.json

const SOURCE = "/home/malachi/pi/packages/coding-agent/src/core/extensions/types.ts";

/** Reads the union's member names from `export type ExtensionEvent = A | B | ... ;`. */
function unionMembers(text, unionName) {
	const start = text.indexOf(`export type ${unionName} =`);
	if (start === -1) throw new Error(`${unionName} not found`);
	const end = text.indexOf(";", start);
	const body = text.slice(start, end);
	return body
		.slice(body.indexOf("=") + 1)
		.split("|")
		.map((member) => member.replace(/^\s*type\s+/, "").trim())
		.filter((member) => /^[A-Z][A-Za-z0-9_]*$/.test(member));
}

/**
 * The `type:` literal each event interface declares, which is the tag the host routes on.
 *
 * An interface is attributed to an event by name: `SessionStartEvent` -> `session_start`. A few
 * members of the union are themselves unions (`ToolCallEvent`, `ToolResultEvent`, `SessionEvent`,
 * `ContextEvent`), and those contribute the tags of their own members.
 */
function declaredTags(text, members) {
	// Only the interfaces the union names contribute a tag, plus the members of the three nested
	// unions it reaches. Scanning the whole module would sweep in unrelated discriminator literals
	// (`type: "boolean"`, `type: "image"`, the model type tags), which is not the event set.
	const nested = ["SessionEvent", "ContextEvent", "ToolCallEvent", "ToolResultEvent", "BeforeAgentStartEvent"];
	const wanted = new Set(members);
	for (const unionName of nested) {
		const start = text.indexOf(`export type ${unionName} =`);
		if (start === -1) continue;
		const end = text.indexOf(";", start);
		for (const name of text
			.slice(start, end)
			.slice(text.slice(start, end).indexOf("=") + 1)
			.split("|")
			.map((member) => member.replace(/^\s*type\s+/, "").trim())) {
			if (/^[A-Z][A-Za-z0-9_]*$/.test(name)) wanted.add(name);
		}
	}
	// A union member may carry its tag on an interface it `extends` (`ToolCallEvent`'s members all
	// extend `ToolCallEventBase`, which declares `type: "tool_call"`), so the inheritance chain is
	// followed. Without this the three base-tagged events are missed.
	// The declaration may put `{` or `extends` on the next line, so the space after the name cannot
	// be required: `interface CacheWarmingDecisionEvent\n\textends Pick<...> {`.
	const interfaceAt = (source, name) => source.search(new RegExp(`interface ${name}\\b`));
	const interfaceBody = (name) => {
		const at = interfaceAt(text, name);
		if (at === -1) return undefined;
		return text.slice(at, text.indexOf("\n}", at));
	};
	const tags = new Set();
	const seen = new Set();
	const visit = (member) => {
		if (seen.has(member)) return;
		seen.add(member);
		const body = interfaceBody(member);
		if (body === undefined) return;
		const tag = body.match(/type:\s*"([a-z0-9_]+)"/);
		if (tag) {
			tags.add(tag[1]);
			return;
		}
		// No tag of its own: take it from the base it extends.
		const base = body.match(/interface\s+\w+\s+extends\s+(\w+)/);
		if (base) visit(base[1]);
	};
	for (const member of wanted) visit(member);
	return tags;
}

/**
 * The module's export surface, as `name -> kind`, read from the source text.
 *
 * The original's types are erased at run time, so the runtime namespace holds only the ten functions. The
 * rest is read from the declarations, which is a scan rather than an import - so the scan is checked
 * against the runtime namespace below, and a name this parser stops seeing would fail the suite rather
 * than silently shrink the expected set.
 *
 * Kinds are `interface`, `type` and `function`. A re-export counts as the kind of the thing re-exported,
 * which for every re-export in this module is a type.
 */
function exportSurface(text) {
	const found = new Map();
	const add = (name, kind) => {
		const existing = found.get(name);
		if (existing && existing !== kind) {
			throw new Error(`${name} is declared as both ${existing} and ${kind}`);
		}
		found.set(name, kind);
	};
	for (const match of text.matchAll(/^export interface (\w+)/gm)) add(match[1], "interface");
	for (const match of text.matchAll(/^export type (\w+)\s*=/gm)) add(match[1], "type");
	for (const match of text.matchAll(/^export function (\w+)/gm)) add(match[1], "function");
	for (const match of text.matchAll(/^export type \{([^}]*)\}/gm)) {
		for (const name of match[1].split(",").map((entry) => entry.trim()).filter(Boolean)) {
			add(name, "type");
		}
	}
	if (/^export \{/m.test(text)) {
		throw new Error("the module has a value re-export, which the kind set does not carry");
	}
	return [...found.entries()]
		.map(([name, kind]) => ({ name, kind }))
		.sort((left, right) => (left.name < right.name ? -1 : left.name > right.name ? 1 : 0));
}

export async function generate() {
	const { readFileSync } = await import("node:fs");
	const path = await import("node:path");
	const text = readFileSync(SOURCE, "utf8");

	// Three of the union's members are interfaces declared in sibling modules and re-exported here
	// (`CacheWarmingDecisionEvent` lives in `../cache-warmer.ts`). Those tags belong to the event set,
	// so the re-exported modules are read too and their declared tags added.
	const siblingTags = new Set();
	for (const match of text.matchAll(/export type \{([^}]*)\}\s+from\s+"(\.\.\/[a-z-]+)\.ts"/g)) {
		const names = match[1].split(",").map((name) => name.trim()).filter(Boolean);
		const sibling = path.join(path.dirname(SOURCE), `${match[2]}.ts`);
		let siblingText;
		try {
			siblingText = readFileSync(sibling, "utf8");
		} catch {
			continue;
		}
		for (const name of names) {
			const at = siblingText.search(new RegExp(`interface ${name}\\b`));
			if (at === -1) continue;
			const body = siblingText.slice(at, siblingText.indexOf("\n}", at));
			const tag = body.match(/type:\s*"([a-z0-9_]+)"/);
			if (tag) siblingTags.add(tag[1]);
		}
	}

	const members = unionMembers(text, "ExtensionEvent");
	const tags = declaredTags(text, members);
	for (const tag of siblingTags) tags.add(tag);

	// Every union member that is an interface with a `type:` literal is one tag. The nested unions
	// contribute the tags of the interfaces they name, which `declaredTags` already collected.
	const memberTags = {};
	for (const member of members) {
		const interfaceAt = text.indexOf(`interface ${member} `);
		if (interfaceAt === -1) continue;
		const end = text.indexOf("\n}", interfaceAt);
		const body = text.slice(interfaceAt, end);
		const tag = body.match(/type:\s*"([a-z0-9_]+)"/);
		if (tag) memberTags[member] = tag[1];
	}

	// The runtime namespace, which Node can import because the module's imports are all `import type`.
	// Ten functions is what a reader can check by hand; the parser's `function` rows must be exactly these.
	const namespace = await import(SOURCE);
	const runtimeExports = Object.keys(namespace).sort();

	const typeExports = exportSurface(text);
	const parsedFunctions = typeExports
		.filter((entry) => entry.kind === "function")
		.map((entry) => entry.name);
	if (JSON.stringify(parsedFunctions) !== JSON.stringify(runtimeExports)) {
		throw new Error(
			`the parser's function exports ${JSON.stringify(parsedFunctions)} differ from the module's namespace ${JSON.stringify(runtimeExports)}`,
		);
	}

	return {
		source: SOURCE,
		/** Every export the module declares, as `name -> kind`, sorted by name. */
		typeExports,
		/** The names the module exports at run time, sorted. */
		runtimeExports,
		unionMembers: members,
		/** Every tag literally declared in the module, sorted. */
		allDeclaredTags: [...tags].sort(),
		/** `EventInterfaceName -> tag`, for the members that carry one directly. */
		memberTags,
		/** The tags the contract must carry: every declared tag that is not a UI prompt event. */
		eventTags: [...tags].filter((tag) => !tag.startsWith("ui_")).sort(),
		/** The tags the contract deliberately leaves to the TUI. */
		uiTags: [...tags].filter((tag) => tag.startsWith("ui_")).sort(),
		/** The interfaces that names the contract cannot model, for the record. */
		uiContextMembers: [
			"ui",
			"hasUI",
			"setEditorComponent",
			"setHeader",
			"setFooter",
			"setWidget",
			"theme",
		],
	};
}

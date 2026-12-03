// Rewrites committed oracle fixtures through the brand substitution the generators apply.
//
// A fixture is recorded from the TypeScript original, so it names `pi` wherever the original names
// itself. The port names `dpi`. `tools/brand.mjs` holds the one rule set; `gen-golden.mjs` applies it
// to a fresh recording, and this script applies the same function in place so the fixtures already
// committed agree with it. Running it twice changes nothing.
//
// Why in place rather than a full regeneration: regenerating all 98 suites re-runs the original's
// implementation (the width suite alone walks every code point) and needs the original's built
// packages. The substitution is the only intended difference between the recording and the fixture,
// so applying it to the committed file is the same edit, and `--check` proves the repository is
// already substituted.
//
// Usage: node tools/brand-fixtures.mjs           rewrite every fixture
//        node tools/brand-fixtures.mjs --check   exit 1 if any fixture is not substituted

import { readdirSync, readFileSync, statSync, writeFileSync } from "node:fs";
import { join } from "node:path";

import { brandText, profileFor } from "./brand.mjs";

const roots = ["crates"];
const fixtures = [];

/** Every `tests/fixtures/*.json` under `crates/`, with the suite name its file is named after. */
function collect(directory) {
	for (const entry of readdirSync(directory)) {
		const path = join(directory, entry);
		if (statSync(path).isDirectory()) {
			if (entry === "fixtures") {
				for (const file of readdirSync(path)) {
					if (file.endsWith(".json")) fixtures.push({ path: join(path, file), suite: file.replace(/\.json$/, "") });
				}
				continue;
			}
			collect(path);
		}
	}
}
for (const root of roots) collect(root);

const check = process.argv.includes("--check");
// These suites render the original with dpi's app constants (tools/suites/brand-harness.mjs), so
// their recording is already branded and the text rules would only re-edit it.
const NATIVELY_BRANDED = new Set(["coding_agent_cli_args", "coding_agent_bash_execution", "coding_agent_cli_golden"]);
let drifted = 0;
for (const { path, suite } of fixtures) {
	if (NATIVELY_BRANDED.has(suite)) continue;
	const before = readFileSync(path, "utf8");
	const after = brandText(before, profileFor(suite));
	if (before === after) continue;
	if (check) {
		console.error(`not substituted: ${path}`);
		drifted += 1;
	} else {
		writeFileSync(path, after);
		console.log(`substituted: ${path}`);
	}
}
if (check) process.exit(drifted === 0 ? 0 : 1);
console.log(`${fixtures.length} fixtures checked, ${drifted} drifted`);

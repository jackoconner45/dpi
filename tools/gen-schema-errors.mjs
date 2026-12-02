// Writes the original's errors for every test value the suite rejects, as the error-wording oracle.
//
// A consumer displays these strings, so `ValidationError` must agree word for word. Rather than hand-write
// expected messages, this runs `@earendil-works/pi-schema` over the same suite the Rust conformance test
// reads and records what it produced. `crates/dpi-schema/tests/errors.rs` asserts the port matches.
//
//   node tools/gen-schema-errors.mjs
//
// Output: crates/dpi-schema/tests/fixtures/errors.json

import { writeFileSync, mkdirSync } from "node:fs";
import { dirname, join } from "node:path";

const ROOT = join(import.meta.dirname, "..");
const PKG = "/home/malachi/pi/packages/schema";
const OUT = join(ROOT, "crates/dpi-schema/tests/fixtures/errors.json");

const { compile } = await import(`${PKG}/src/index.ts`);
const { formats } = await import(`${PKG}/src/formats/index.ts`);
const { suiteFiles, suiteSchemas } = await import(`${PKG}/test/suite.ts`);

const schemas = suiteSchemas();
const cases = [];
for (const file of suiteFiles()) {
	const options = {
		draft: file.draft,
		schemas,
		formats: file.name.includes("/optional/format/") ? formats : undefined,
		// Unresolved references are an error the compile reports, not a validation error, so they are
		// left out: their wording is checked by `validator.rs`'s own tests.
	};
	for (const group of file.groups) {
		for (const test of group.tests) {
			let validator;
			try {
				validator = compile(group.schema, options);
			} catch {
				continue;
			}
			const errors = validator.errors(test.data);
			if (errors.length === 0) continue;
			cases.push({
				file: file.name,
				draft: file.draft,
				group: group.description,
				test: test.description,
				errors: errors.map((error) => [error.path, error.keyword, error.message]),
			});
		}
	}
}

mkdirSync(dirname(OUT), { recursive: true });
writeFileSync(OUT, JSON.stringify({ cases }));
console.log(`wrote ${cases.length} error cases to ${OUT}`);

#!/usr/bin/env node
// Golden values for npm's semver, as `core/package-manager.ts` uses it.
//
// Why record instead of reimplement: `package-manager.ts` imports six functions from the `semver`
// package (`valid`, `validRange`, `gt`, `satisfies`, `maxSatisfying`, `rcompare`), and npm's dialect is
// NOT Rust's `semver` crate's dialect. npm accepts `^`, `~`, `x`/`*` wildcards, `||` unions, hyphen
// ranges (`1.2 - 1.4`) and space-separated conjunctions; it also has its own coercion and prerelease
// rules, where a prerelease only satisfies a range that names a prerelease of the same tuple. Rust's
// crate has none of those, so "use the semver crate" is not an option and a hand-written matcher
// without an oracle would be a guess.
//
// This drives the real npm `semver` the original imports, so every case is recorded rather than
// reasoned about.
//
// Usage: node tools/gen-golden.mjs coding_agent_semver \
//   crates/dpi-coding-agent/tests/fixtures/coding_agent_semver.json

import { createRequire } from "node:module";
import { existsSync } from "node:fs";
import { dirname, join } from "node:path";

const REPOSITORY_ROOT = "/home/malachi/pi";

/** The `semver` the coding agent resolves, found by walking up from its package. */
function resolveSemver() {
	const require = createRequire(join(REPOSITORY_ROOT, "packages/coding-agent/package.json"));
	for (const candidate of [REPOSITORY_ROOT, join(REPOSITORY_ROOT, "packages/coding-agent")]) {
		const path = join(candidate, "node_modules/semver");
		if (existsSync(path)) return path;
	}
	return require.resolve("semver");
}

/**
 * The version strings worth recording.
 *
 * Chosen to hit npm's dialect where it differs from a naive parser: leading `v`, prereleases, build
 * metadata, a partial version, and a non-version.
 */
const VERSIONS = [
	"1.2.3",
	"1.2.3-beta.1",
	"1.2.3-beta.2",
	"1.2.4",
	"1.3.0",
	"2.0.0",
	"2.0.0-rc.1",
	"0.1.0",
	"0.0.1",
	"10.20.30",
	"v1.2.3",
	"1.2.3+build.5",
	"1.2",
	"not-a-version",
	"",
];

/**
 * The range strings worth recording.
 *
 * Every range operator npm accepts, plus the shapes a package's own `engines`/`peerDependencies` use.
 */
const RANGES = [
	"1.2.3",
	"=1.2.3",
	"^1.2.3",
	"^0.1.0",
	"^0.0.1",
	"~1.2.3",
	"~1.2",
	"~1",
	">=1.2.3",
	">1.2.3",
	"<=2.0.0",
	"<2.0.0",
	">=1.0.0 <2.0.0",
	">=1.0.0 <=2.0.0",
	"1.2.x",
	"1.x",
	"*",
	"",
	"latest",
	"1.2.3 - 1.4.0",
	"^1.0.0 || ^2.0.0",
	">=1.0.0-beta.1 <1.0.0",
	"^1.2.3-beta.1",
	"~1.2.3-beta.1",
	">=1.2.3-beta.1",
	"1.2.3-beta.1",
];

export async function generate() {
	const require = createRequire(join(REPOSITORY_ROOT, "packages/coding-agent/package.json"));
	const semver = require(resolveSemver());

	// `valid`: a version string normalized, or null. `package-manager.ts` uses it to decide whether a
	// configured version is an exact version or a range.
	const valid = VERSIONS.map((version) => ({
		version,
		result: semver.valid(version) ?? null,
	}));

	// `validRange`: a range normalized, or null when it is not a range.
	const validRange = RANGES.map((range) => ({
		range,
		result: semver.validRange(range) ?? null,
	}));

	// `satisfies`: the range-membership matrix. This is the bulk of the recorded behaviour.
	const satisfies = [];
	for (const range of RANGES) {
		const row = [];
		for (const version of VERSIONS) {
			row.push(semver.satisfies(version, range) ? 1 : 0);
		}
		satisfies.push({ range, row });
	}

	// `gt`: ordering pairs, including a prerelease against its release.
	const gtPairs = [];
	for (let i = 0; i < VERSIONS.length; i += 1) {
		for (let j = 0; j < VERSIONS.length; j += 1) {
			const left = VERSIONS[i];
			const right = VERSIONS[j];
			// `gt` throws on an invalid version, so only valid pairs are recorded.
			if (semver.valid(left) === null || semver.valid(right) === null) continue;
			gtPairs.push({ left, right, result: semver.gt(left, right) });
		}
	}

	// `rcompare`: descending sort, which is how the newest version is picked.
	const sortable = VERSIONS.filter((version) => semver.valid(version) !== null);
	const rcompare = {
		versions: sortable,
		sorted: [...sortable].sort(semver.rcompare),
	};

	// `maxSatisfying`: the newest version inside a range.
	const maxSatisfying = RANGES.map((range) => ({
		range,
		result: semver.maxSatisfying(sortable, range) ?? null,
	}));

	return {
		generatedBy: "tools/suites/coding_agent_semver.mjs",
		semverVersion: semver.SEMVER_SPEC_VERSION ?? null,
		versions: VERSIONS,
		ranges: RANGES,
		valid,
		validRange,
		satisfies,
		gt: gtPairs,
		rcompare,
		maxSatisfying,
	};
}

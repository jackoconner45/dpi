#!/usr/bin/env bash
# Maps the original's brand to dpi's, so a parity comparison is about behaviour rather than a name.
# Reads stdin, writes stdout. The rule set is tools/brand.mjs's, the same one the fixtures go through.
set -uo pipefail
cd "$(dirname "$0")/../.." || exit 1
node -e '
import("./tools/brand.mjs").then(({ brandText }) => {
	let text = "";
	process.stdin.setEncoding("utf8");
	process.stdin.on("data", (chunk) => { text += chunk; });
	process.stdin.on("end", () => process.stdout.write(brandText(text, ["words"])));
});'

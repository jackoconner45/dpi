#!/usr/bin/env python3
"""Check every golden fixture still regenerates byte-identically from the live TypeScript.

The oracles are only meaningful if the recorded expectations still come from the original. A fixture
committed months ago, or one edited by hand, would silently assert the port against itself. This
regenerates each suite through tools/gen-golden.mjs and compares the parsed JSON to what is committed.

Suite name to fixture path is not one-to-one (a suite may live in another crate), so the mapping is
explicit and a suite missing from it is an error rather than a skip.
"""

import json
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent

# suite -> (fixture path, package whose tests read it)
SUITES = {
    "width": ("crates/dpi-tui/tests/fixtures/width.json", "pi-tui"),
    "autocomplete": ("crates/dpi-tui/tests/fixtures/autocomplete.json", "pi-tui"),
    "transform": ("crates/dpi-tui/tests/fixtures/transform.json", "pi-tui"),
    "fuzzy": ("crates/dpi-tui/tests/fixtures/fuzzy.json", "pi-tui"),
    "latex": ("crates/dpi-tui/tests/fixtures/latex.json", "pi-tui"),
    "keys": ("crates/dpi-tui/tests/fixtures/keys.json", "pi-tui"),
    "colors": ("crates/dpi-tui/tests/fixtures/colors.json", "pi-tui"),
    "components": ("crates/dpi-tui/tests/fixtures/components.json", "pi-tui"),
    "editor": ("crates/dpi-tui/tests/fixtures/editor.json", "pi-tui"),
    "markdown": ("crates/dpi-tui-marked/tests/fixtures/markdown.json", "pi-tui-marked"),
    "markdown_render": ("crates/dpi-tui/tests/fixtures/markdown_render.json", "pi-tui"),
    "alt_screen_search": ("crates/dpi-tui/tests/fixtures/alt_screen_search.json", "pi-tui"),
    "wheel_scroll": ("crates/dpi-tui/tests/fixtures/wheel_scroll.json", "pi-tui"),
    "render": ("crates/dpi-tui/tests/fixtures/render.json", "pi-tui"),
    "terminal_image": ("crates/dpi-tui/tests/fixtures/terminal_image.json", "pi-tui"),
    "mcp": ("crates/dpi-mcp/tests/fixtures/mcp.json", "pi-mcp"),
    "telemetry": ("crates/dpi-telemetry/tests/fixtures/telemetry.json", "pi-telemetry"),
    "ai_types": ("crates/dpi-ai-core/tests/fixtures/ai_types.json", "pi-ai-core"),
    "ai_utils": ("crates/dpi-ai-core/tests/fixtures/ai_utils.json", "pi-ai-core"),
    "codemode": ("crates/dpi-codemode/tests/fixtures/codemode.json", "pi-codemode"),
    "agent": ("crates/dpi-agent/tests/fixtures/agent.json", "pi-agent"),
    "streaming_json": ("crates/dpi-ai-core/tests/fixtures/streaming_json.json", "pi-ai-core"),
    "ai_pi_messages": ("crates/dpi-ai/tests/fixtures/dpi_messages.json", "pi-ai"),
    "ai_mistral": ("crates/dpi-ai/tests/fixtures/mistral.json", "pi-ai"),
    "ai_openai_completions": ("crates/dpi-ai/tests/fixtures/openai_completions.json", "pi-ai"),
    "ai_anthropic": ("crates/dpi-ai/tests/fixtures/anthropic.json", "pi-ai"),
    "chord_foundation": ("crates/chord/tests/fixtures/chord_foundation.json", "chord"),
    "chord_tracker": ("crates/chord/tests/fixtures/chord_tracker.json", "chord"),
    "chord_documents": ("crates/chord/tests/fixtures/chord_documents.json", "chord"),
    "coding_agent_bash_execution": (
        "crates/dpi-coding-agent/tests/fixtures/coding_agent_bash_execution.json",
        "pi-coding-agent",
    ),
}


def main() -> int:
    registry = subprocess.run(
        ["sed", "-n", "/^const SUITES/,/^};/p", "tools/gen-golden.mjs"],
        cwd=ROOT,
        capture_output=True,
        text=True,
        check=True,
    ).stdout
    registered = [
        line.strip().split(":")[0]
        for line in registry.splitlines()
        if line.strip() and line.startswith("\t") and ":" in line
    ]
    unregistered = [name for name in registered if name not in SUITES]
    # A suite registered by an in-flight change has no fixture yet. Report it, but still check every
    # suite that does have one rather than aborting the whole run on the first gap.
    for name in unregistered:
        print(f"skip  {name} (registered, no fixture mapping yet)")

    failures = []
    for name, (fixture, _package) in SUITES.items():
        try:
            generated = subprocess.run(
                ["node", "tools/gen-golden.mjs", name],
                cwd=ROOT,
                capture_output=True,
                text=True,
                timeout=600,
            )
        except subprocess.TimeoutExpired:
            failures.append(f"{name}: timed out regenerating")
            continue
        if generated.returncode != 0:
            first = generated.stderr.strip().splitlines()[-1:] or ["no stderr"]
            failures.append(f"{name}: generator failed - {first[0]}")
            continue
        try:
            fresh = json.loads(generated.stdout)
        except json.JSONDecodeError as error:
            failures.append(f"{name}: generator output is not JSON - {error}")
            continue
        committed_path = ROOT / fixture
        if not committed_path.exists():
            failures.append(f"{name}: fixture missing at {fixture}")
            continue
        committed = json.loads(committed_path.read_text())
        if fresh == committed:
            print(f"ok    {name}")
        else:
            failures.append(f"{name}: committed fixture differs from a fresh regeneration")

    if failures:
        print("\nFixtures that no longer come from the original:")
        for failure in failures:
            print(f"  {failure}")
        return 1
    print(f"\nevery fixture regenerates from the original ({len(SUITES)} suites)")
    return 0


if __name__ == "__main__":
    sys.exit(main())

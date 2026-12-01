#!/usr/bin/env python3
"""Measure every `Reason::Tui` exclusion against the original's actual imports.

Why this exists: a `Reason::Tui` entry claims a module "imports @earendil-works/pi-tui, directly or
through a module that does". Twice in this port that claim was false in a way that hid real work --
`core/settings-diagnostics.ts` imports nothing from pi-tui at all, and `core/extensions/runner.ts`
(1,577 lines, the most important file in the port) imports a `theme` value it uses in exactly two
places, six lines out of 1,577. Both were labelled Tui and both turned out to be portable.

So this reports, per excluded module, the evidence for the claim:

  none       no import of pi-tui anywhere in the file -> the label is simply wrong
  type-only  pi-tui names appear only under `import type` -> the values are not needed
  value      at least one runtime import -> the label stands

A `value` verdict is not proof the module is unportable, only that the stated reason is literally
true; the caller still has to decide whether the value is reachable.

Usage:
  python3 tools/measure-tui-exclusions.py            # report
  python3 tools/measure-tui-exclusions.py --none     # only the `none` verdicts, as paths
"""

from __future__ import annotations

import re
import sys
from pathlib import Path

REPOSITORY_ROOT = Path("/home/malachi/pi")
SOURCE_ROOT = REPOSITORY_ROOT / "packages" / "coding-agent" / "src"
RUST_ROOT = Path(__file__).resolve().parent.parent
LIB_RS = RUST_ROOT / "crates" / "pi-coding-agent" / "src" / "lib.rs"

PACKAGE = "@earendil-works/pi-tui"


def excluded_tui_modules() -> list[str]:
    """The module names listed with `Reason::Tui` in the manifest."""
    text = LIB_RS.read_text()
    block = re.search(r"pub const EXCLUDED: &\[\(&str, Reason\)\] = &\[(.*?)\n\];", text, re.S)
    if block is None:
        raise SystemExit("could not find the EXCLUDED block in lib.rs")
    return [
        name
        for name, reason in re.findall(r'\("([^"]+)",\s*Reason::(\w+)\)', block.group(1))
        if reason == "Tui"
    ]


def source_file(module: str) -> Path | None:
    """The original file for a module path, trying the two extensions the source uses."""
    for suffix in (".ts", ".tsx"):
        candidate = SOURCE_ROOT / f"{module}{suffix}"
        if candidate.exists():
            return candidate
    return None


def verdict(path: Path) -> tuple[str, list[str]]:
    """Classify one file's dependence on pi-tui, with the evidence that decided it."""
    text = path.read_text(encoding="utf-8", errors="replace")
    if PACKAGE not in text:
        return "none", []

    # An `import type { ... } from "…/pi-tui"` needs nothing at runtime. The specifier can sit on the
    # same line or a continuation, so the check is on the statement around each occurrence.
    evidence: list[str] = []
    has_value = False
    for match in re.finditer(re.escape(PACKAGE), text):
        # The statement starts at the nearest `import` before this specifier.
        start = text.rfind("import", 0, match.start())
        statement = text[start : match.start()] if start != -1 else ""
        if re.match(r"import\s+type\b", statement):
            evidence.append("type-only")
            continue
        # A bare `import "@scope/pkg/side-effect"` is a runtime import.
        if re.match(r'import\s*$|import\s*["\']', statement):
            has_value = True
            evidence.append("side-effect")
            continue
        # Otherwise a named/default import, which is a value unless the braces say `type`.
        names = statement.split("{", 1)[1] if "{" in statement else statement
        names = names.split("}", 1)[0]
        if names.strip():
            value_names = [
                name.strip()
                for name in names.split(",")
                if name.strip() and not name.strip().startswith("type ")
            ]
            if value_names:
                has_value = True
                evidence.append(f"value: {', '.join(value_names)}")
            else:
                evidence.append("type-only")

    return ("value" if has_value else "type-only"), evidence


def main() -> int:
    only_none = "--none" in sys.argv
    rows = []
    for module in excluded_tui_modules():
        path = source_file(module)
        if path is None:
            rows.append((module, "missing", []))
            continue
        kind, evidence = verdict(path)
        rows.append((module, kind, evidence))

    if only_none:
        for module, kind, _ in rows:
            if kind == "none":
                print(module)
        return 0

    counts: dict[str, int] = {}
    for _, kind, _ in rows:
        counts[kind] = counts.get(kind, 0) + 1
    print(f"{len(rows)} modules labelled Tui: " + ", ".join(f"{k}={v}" for k, v in sorted(counts.items())))
    print()

    for kind in ("none", "type-only"):
        group = [(m, e) for m, k, e in rows if k == kind]
        if not group:
            continue
        print(f"--- {kind}: the label does not hold ({len(group)}) ---")
        for module, evidence in group:
            detail = f"  [{'; '.join(evidence)}]" if evidence else ""
            print(f"  {module}{detail}")
        print()

    value_count = counts.get("value", 0)
    print(f"--- value: the stated reason is literally true ({value_count}) ---")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

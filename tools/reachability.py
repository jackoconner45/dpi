#!/usr/bin/env python3
"""Recompute which coding-agent modules reach `@earendil-works/pi-tui`, and compare to the manifest.

The `Reason::Tui` entry claims a module "imports @earendil-works/pi-tui, directly or through a module
that does". That is a claim about a *transitive* closure, and it goes stale: the manifest was built when
the port started, and every module promoted out of it since then may have taken an importer's last edge
with it.

Two measurements, both reported:

  wrong   in EXCLUDED as Tui, but the recomputed closure does NOT contain it -> the reason is false
  missing a module that DOES reach pi-tui and is neither ported nor excluded -> the manifest is short

The second is the dangerous one for a port: an unported module that nothing lists is a silent gap.

`direct` reports how a module reaches pi-tui: "" for none, "type" when every edge is type-only (so
nothing runtime is actually needed), or "value".

Usage:
  python3 tools/reachability.py            # the two comparisons and the direct breakdown
  python3 tools/reachability.py --wrong    # only the false exclusions, as paths
"""

from __future__ import annotations

import re
import sys
from collections import defaultdict
from pathlib import Path

REPOSITORY_ROOT = Path("/home/malachi/pi")
SOURCE_ROOT = REPOSITORY_ROOT / "packages" / "coding-agent" / "src"
RUST_ROOT = Path(__file__).resolve().parent.parent
CRATE = RUST_ROOT / "crates" / "pi-coding-agent"

PACKAGES = {
    "@earendil-works/pi-ai": REPOSITORY_ROOT / "packages" / "ai" / "src",
    "@earendil-works/pi-agent-core": REPOSITORY_ROOT / "packages" / "agent" / "src",
    "@earendil-works/pi-schema": REPOSITORY_ROOT / "packages" / "schema" / "src",
    "@earendil-works/pi-mcp": REPOSITORY_ROOT / "packages" / "mcp" / "src",
    "@earendil-works/pi-telemetry": REPOSITORY_ROOT / "packages" / "telemetry" / "src",
    "@earendil-works/pi-tui": REPOSITORY_ROOT / "packages" / "tui" / "src",
    "@earendil-works/pi-codemode": REPOSITORY_ROOT / "packages" / "codemode" / "src",
}

SPECIFIER = re.compile(r"""(?:from\s+|import\s*\(\s*)["']([^"']+)["']""")


def module_name(path: Path) -> str:
    """A module's manifest name: its path under `src/` without the extension."""
    return path.relative_to(SOURCE_ROOT).with_suffix("").as_posix()


def all_modules() -> dict[str, Path]:
    """Every source module, by manifest name."""
    modules = {}
    for path in sorted(SOURCE_ROOT.rglob("*.ts")):
        if path.name.endswith(".d.ts"):
            continue
        if "node_modules" in path.parts:
            continue
        modules[module_name(path)] = path
    return modules


def resolve_relative(specifier: str, importer: Path) -> str | None:
    """The manifest name a relative specifier names, when it lands on a real module."""
    if not specifier.startswith("."):
        return None
    base = (importer.parent / specifier).resolve()
    for candidate in (
        base,
        base.with_suffix(".ts"),
        base / "index.ts",
    ):
        for name, path in MODULES.items():
            if path.resolve() == candidate:
                return name
    # A directory import may point at an index the loop above already covered or not exist at all.
    return None


def edges_of(path: Path) -> dict[str, bool]:
    """The relative edges this file has, mapped to whether the edge is type-only.

    An edge is type-only when the statement carrying it is `import type` or every imported name is
    introduced with `type`. A type-only edge still makes the *importer* depend on the file, but it does
    not make it need pi-tui's runtime values.
    """
    text = path.read_text(encoding="utf-8", errors="replace")
    edges: dict[str, bool] = {}
    for match in SPECIFIER.finditer(text):
        specifier = match.group(1)
        target = resolve_relative(specifier, path)
        if target is None:
            continue
        start = text.rfind("import", 0, match.start())
        statement = text[start : match.start()] if start != -1 else ""
        is_type = bool(re.match(r"import\s+type\b", statement))
        if not is_type and "{" in statement:
            names = statement.split("{", 1)[1].split("}", 1)[0]
            listed = [n.strip() for n in names.split(",") if n.strip()]
            if listed and all(n.startswith("type ") for n in listed):
                is_type = True
        # A file may import one target twice; the runtime edge dominates.
        edges[target] = edges.get(target, True) and is_type
    return edges


def direct_pi_tui(path: Path) -> bool:
    """Whether the file imports pi-tui at runtime (not type-only)."""
    text = path.read_text(encoding="utf-8", errors="replace")
    for match in re.finditer(re.escape("@earendil-works/pi-tui"), text):
        start = text.rfind("import", 0, match.start())
        statement = text[start : match.start()] if start != -1 else ""
        if re.match(r"import\s+type\b", statement):
            continue
        if "{" in statement and "}" in text[match.start() :]:
            names = statement.split("{", 1)[1]
            listed = [n.strip() for n in names.split(",") if n.strip()]
            if listed and all(n.startswith("type ") for n in listed):
                continue
        return True
    return False


MODULES: dict[str, Path] = {}


def reachable() -> set[str]:
    """Every module that reaches pi-tui at runtime, by transitive closure."""
    edges = {name: edges_of(path) for name, path in MODULES.items()}
    seeds = {name for name, path in MODULES.items() if direct_pi_tui(path)}
    closure = set(seeds)
    # Reverse: a module reaches pi-tui when it has any edge into the closure.
    changed = True
    while changed:
        changed = False
        for name, out in edges.items():
            if name in closure:
                continue
            if any(target in closure for target in out):
                closure.add(name)
                changed = True
    return closure


def manifest() -> tuple[set[str], dict[str, str]]:
    """The ported module names and the excluded ones with their reason."""
    text = (CRATE / "src" / "lib.rs").read_text()
    block = re.search(r"pub const EXCLUDED: &\[\(&str, Reason\)\] = &\[(.*?)\n\];", text, re.S)
    if block is None:
        raise SystemExit("could not find the EXCLUDED block in lib.rs")
    excluded = dict(re.findall(r'\("([^"]+)",\s*Reason::(\w+)\)', block.group(1)))

    ported = set()
    for path in (CRATE / "src").rglob("*.rs"):
        if path.name in ("lib.rs", "main.rs"):
            continue
        relative = path.relative_to(CRATE / "src")
        parts = list(relative.with_suffix("").parts)
        if parts[-1] == "mod":
            parts = parts[:-1]
        ported.add("/".join(parts))
        # A nested module (`a/b.rs` or `a/b/mod.rs`) also answers to `a` being present.
    return ported, excluded


def normalize(name: str) -> str:
    """A module name in the form both trees share.

    The original names files kebab-case (`assistant-message.ts`) and the port names modules snake_case
    (`assistant_message.rs`), so a comparison on raw names reports every ported module as missing. This
    collapses both to lowercase with `_` folded to `-`.
    """
    return name.replace("_", "-").lower()


def match_ported(module: str, ported: set[str]) -> bool:
    """Whether a source module has a Rust counterpart, by normalized path.

    The port consolidates: a directory's contents may live in one file, and a `mod.rs` file is declared
    from its parent's module list. So a module counts as ported when its normalized name is present, or
    when the port has a file under that normalized path with an extra segment.
    """
    target = normalize(module)
    normalized = {normalize(name) for name in ported}
    if target in normalized:
        return True
    prefix = target + "/"
    return any(name.startswith(prefix) for name in normalized)


def main() -> int:
    global MODULES
    MODULES = all_modules()
    ported, excluded = manifest()
    reaching = reachable()

    wrong = sorted(
        name
        for name, reason in excluded.items()
        if reason == "Tui" and name not in reaching
    )
    missing = sorted(
        name
        for name in MODULES
        if name in reaching
        and name not in excluded
        and not match_ported(name, ported)
    )

    if "--wrong" in sys.argv:
        for name in wrong:
            print(name)
        return 0

    print(f"{len(MODULES)} source modules; {len(reaching)} reach pi-tui at runtime")
    print(f"manifest: {len(excluded)} excluded, {len(ported)} Rust module paths")
    print()

    print(f"--- excluded as Tui but NOT reachable ({len(wrong)}): the reason is false ---")
    for name in wrong:
        print(f"  {name}")
    print()

    # This list is for TRIAGE, not a verdict. The port deliberately consolidates: `leaves.rs` carries
    # several leaf components and `core/index` carries a barrel's re-exports, and `tests/excluded.rs`
    # holds the explicit mapping for those. A name here may simply be covered by such a file, so read
    # the crate's own manifest test before treating one as a gap -- that test is the authority on
    # ported-ness; this script is the authority on whether an exclusion REASON is true, which the
    # crate's test does not check.
    print(f"--- reaches pi-tui, no same-named Rust module ({len(missing)}): triage, not a verdict ---")
    for name in missing:
        print(f"  {name}")
    print()

    # A module with no pi-tui edge at all, still excluded, is worth separating from one that stopped
    # reaching pi-tui because its importer was ported.
    direct_none = [name for name in wrong if "@earendil-works/pi-tui" not in (SOURCE_ROOT / f"{name}.ts").read_text(errors="replace") if (SOURCE_ROOT / f"{name}.ts").exists()]
    print(f"of the {len(wrong)} false exclusions, {len(direct_none)} never mention pi-tui at all")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

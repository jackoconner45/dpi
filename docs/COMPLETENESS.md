# Completeness: does each "complete" crate cover its source?

> **Historical note (2026-12-02).** This document records the state of the port at the date it was
> written and has only been rebranded for dpi. The current, measured state is
> [WORKLIST.md](WORKLIST.md); where the two disagree, WORKLIST is right.


A crate marked complete is only complete if every source file in the original has a counterpart. File
names do not line up (`box.ts` becomes `components/basic.rs`, `kill-ring.ts` lives in `editor.rs`), so
a name-by-name diff produces false gaps. This records what was actually checked, per crate, and the
evidence that decides each case.

Audited 2026-11-27 against `/home/malachi/pi/packages/<pkg>/src`.

## dpi-tui — 47 TS files, 60 Rust files

14 TS names have no same-named Rust file. All accounted for:

| TS file | Where it went |
| --- | --- |
| `box.ts`, `spacer.ts`, `text.ts`, `truncated-text.ts` | `components/basic.rs` |
| `h-stack.ts`, `v-stack.ts` | `stack.rs` / `composite.rs` |
| `kill-ring.ts`, `undo-stack.ts` | `components/editor.rs`, `history.rs` |
| `latex.ts` | `latex/` |
| `native-modifiers.ts`, `native-platform.ts` | `keys.rs`, `clipboard.rs` |
| `native-module-path.ts` | **deliberately not ported** - resolves absolute paths to a compiled `.node` addon, which a pure-Rust crate has none of |
| `index.ts` | `lib.rs` |
| `utils.ts` | folded into the modules that used it |

## dpi-schema — 38 TS files, 25 Rust files

`src/formats/*.ts` collapses into 5 Rust files, so a file diff is meaningless. The check that matters:
all 22 registered JSON Schema format names are present (draft 2020-12 and 7), and the official
JSON-Schema-Test-Suite passes **4204 of 4213 cases** across 144 files.

## dpi-agent — 6 TS files, 19 Rust files

`index.ts` → `lib.rs`; `types.ts` → `types.rs` and per-concern modules.

## Also audited

`dpi-mcp`, `dpi-telemetry`, `dpi-codemode` were name-diffed the same way; their unmatched names are
`index`, `errors`, `types`, and module directories that split by concept rather than by file. None
indicated absent functionality — each was located by concept search before being written off.

## What this does not prove

Presence of a module is not proof that every branch of it is ported. The oracles are what constrain
behaviour, and `tools/check-fixtures.py` is what keeps them honest. This document only closes the
question "was a whole file forgotten", which a green test suite cannot answer on its own.

## What a green suite also does not prove: which modules the fixtures touch

Every name above was located "by concept search before being written off", and that search is the
weak step. A module can have a Rust counterpart, compile, and pass the suite while **no fixture ever
exercises it** — the test count says nothing about it.

Measured on 2026-11-27: `components/box.ts` had no case in `tools/suites/components.mjs` at all.
Probing it against the original found four divergences immediately — a childless box painting
padding rows the original omits, a render cache keyed only on width so a changed child returned a
stale frame, a swapped background painter never repainting, and a duplicated trailing margin. All
four had been green for as long as the crate existed, because nothing compared them.

The check is mechanical, and belongs beside the name diff:

```
for each module in packages/tui/src, grep every tools/suites/*.mjs for its name
```

A module with no hit is unverified regardless of its test count. The residue is the real work list.
`box` now has nine recorded cases; `editor.mjs` now records the `focus` flag that `handled` alone
could not distinguish; `terminal.mjs` did not exist and `terminal.rs`'s negotiation parsing had no
counterpart at all.

### The residual "no suite hit" list, checked by hand on 2026-11-27

Nine `packages/tui/src` names have no suite that mentions them. Each was checked against the
original rather than assumed:

| Module | Verdict |
| --- | --- |
| `native-platform.ts`, `native-modifiers.ts`, `native-module-path.ts` | not ported, and each says so in `lib.rs`; they resolve a compiled `.node` addon a pure-Rust crate has none of |
| `index.ts` | is the re-export list, which `tests/api_surface.rs` now asserts name for name |
| `editor-component.ts` | the `EditorComponent` trait, exercised through `Editor` in every `editor.mjs` case |
| `oklab.ts` | its conversions are recorded in `colors.mjs` (`colorToOkhsl`, `okhslColor`) under the `colors.ts` names |
| `undo-stack.ts` | exercised through `Editor`'s undo/redo scripts in `editor.mjs` |
| `layout-node.ts` | exercised through every layout in `render.mjs`, which walks `LayoutNode` to place boxes |
| `components/h-stack.ts` | **verified by hand**: all four aligns and a width-starved case are byte-identical to the original; the shared stack logic is recorded under `v-stack.ts` |
| `components/mouse-region.ts` | **verified by hand**: the child's `capture` flag is preserved and the region's handler is skipped when the child handles the event, matching the original exactly |

The two "verified by hand" rows were compared against the running TypeScript with a scratch program,
not from a reading, and are the reason a hand check belongs beside the oracle count rather than
replacing it: a fixture for either would add little, but saying nothing left them indistinguishable
from an omission.

## dpi-coding-agent - 266 TS modules, 187 with a counterpart

The manifest is the measurement here, because the crate has its own gate: `tests/excluded.rs` recomputes
the set from the TypeScript import graph and fails when a module is ported and still listed, listed and
already ported, or in neither set. At this snapshot 187 of the original's 266 modules have a Rust
counterpart at the mirrored path, and the remaining 79 are the interactive mode, the CLI entry points,
the `photon` image pipeline and a few JavaScript-runtime boundaries - each named with its reason in
`EXCLUDED`, which is the list the test enforces.

### A file that exists is not a file that compiles

Measured 2026-11-28: thirteen `src/cli/*` modules and three interactive modules existed on disk and were
declared by no `mod` item. They had never been compiled or tested, and the manifest gate above could not
see it, because it maps *files* to original modules. Every one of them failed to build once declared -
`Credential::OAuth` had been renamed, `resolve_theme_setting` had lost its `Option` wrapper, two structs
derived `Eq` over a type that is only `PartialEq`, and `stop_theme_watcher` had never existed. The gate
now also has `every_source_file_is_declared_in_a_module_tree`, which requires every `src/**/*.rs` to be
declared by its parent module (an inline module directory is resolved to the nearest ancestor file, and
`#[path]` is accepted). A green suite had been hiding a whole unported subsystem.

What the gate does not prove is the same thing the tui section above says: a module with a counterpart
can still be unverified. The check that matters is per-module oracle coverage, and each ported slice
names its suite in `crates/dpi-coding-agent/docs/STATUS.md`. Slices that landed with a module but no
suite are the residue, and there is one known case: the interactive components (37 files, inline unit
tests only, one end-to-end scripted test) - the live work in that area is still adding them.

## dpi-ai - the adapters, by original module

`api/bedrock-converse-stream.ts` (1,489) and `api/openai-codex-responses.ts` (1,719) are the two
adapters that are not yet complete; every other `api/*.ts` module has a counterpart, as does
`auth/oauth/*` (15 modules) and the image surface. `providers/faux.ts` and `providers/compat-schema.ts`
are the two provider-level modules whose port is optional for behaviour and named as gaps until they
land.

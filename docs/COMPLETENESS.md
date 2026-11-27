# Completeness: does each "complete" crate cover its source?

A crate marked complete is only complete if every source file in the original has a counterpart. File
names do not line up (`box.ts` becomes `components/basic.rs`, `kill-ring.ts` lives in `editor.rs`), so
a name-by-name diff produces false gaps. This records what was actually checked, per crate, and the
evidence that decides each case.

Audited 2026-11-27 against `/home/malachi/pi/packages/<pkg>/src`.

## pi-tui — 47 TS files, 57 Rust files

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

## pi-schema — 38 TS files, 25 Rust files

`src/formats/*.ts` collapses into 5 Rust files, so a file diff is meaningless. The check that matters:
all 22 registered JSON Schema format names are present (draft 2020-12 and 7), and the official
JSON-Schema-Test-Suite passes **4204 of 4213 cases** across 144 files.

## pi-agent — 6 TS files, 19 Rust files

`index.ts` → `lib.rs`; `types.ts` → `types.rs` and per-concern modules.

## Also audited

`pi-mcp`, `pi-telemetry`, `pi-codemode` were name-diffed the same way; their unmatched names are
`index`, `errors`, `types`, and module directories that split by concept rather than by file. None
indicated absent functionality — each was located by concept search before being written off.

## What this does not prove

Presence of a module is not proof that every branch of it is ported. The oracles are what constrain
behaviour, and `tools/check-fixtures.py` is what keeps them honest. This document only closes the
question "was a whole file forgotten", which a green test suite cannot answer on its own.

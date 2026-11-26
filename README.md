# rust-pi

A pure-Rust port of [pi](https://github.com/earendil-works/pi), starting with the terminal UI
framework `@earendil-works/pi-tui`.

The goal is not "similar"; it is the same. The renderers keep a previous frame and repaint only the
lines that changed, inside synchronized-output markers, so a one-byte difference changes what the
next frame draws. Every module is therefore verified against golden values extracted from the
original TypeScript, which Node runs directly with no build step.

## Where to start

- `docs/PLAN.md` - the approach, the module map, the verification harness, and every place the port
  necessarily differs from the original.
- `crates/pi-tui/src/lib.rs` - the module map in code.

## Verifying

```
cargo test
cargo clippy --all-targets
cargo fmt --check
```

`cargo test` runs the unit tests and the oracle suites. The oracle fixtures are generated, never
hand-written; `node tools/gen-golden.mjs <suite> <out.json>` regenerates one from the TypeScript
implementation, and `tools/gen-*-tables.mjs` regenerate the Unicode and LaTeX tables.

## Status

The TUI library is ported and green: width, ANSI, text transform, keys, keybindings, colours,
oklab, fuzzy, word navigation, editor, input, select list, settings list, scroll view, terminal
images, LaTeX, autocomplete, and both renderers -- 267 tests across 15 oracle suites, clippy and
rustfmt clean. The markdown parser (`marked` 18 plus `marked-cjk-friendly`) matches the original's
token tree on 1,062 documents.

Not yet ported: the `Markdown` component that renders a token tree to lines, and the remaining
packages of the wider repo. See `docs/PLAN.md`.

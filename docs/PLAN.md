# Porting pi-tui to Rust

`~/rust-pi` is a from-scratch Rust port of `~/pi/packages/tui` (`@earendil-works/pi-tui`, 20.4k LOC
of TypeScript). The requirement is not "similar": the port must render byte-identical output.

## Why byte-identical is verifiable

The original is a differential renderer. It keeps the previous frame and repaints only changed
lines, wrapping updates in `CSI 2026` synchronized output. Any disagreement in a line's bytes -
one extra reset, one space of padding, a wide character measured as one cell instead of two -
changes which lines the next frame repaints, so "looks the same" is not enough: the emitted stream
has to match.

So every slice is verified two ways:

1. **Oracle fixtures.** `tools/suites/*.mjs` import the real TypeScript implementation (Node 26
   runs the `.ts` sources directly, no build step) and write its exact output to
   `crates/pi-tui/tests/fixtures/*.json`. Rust tests assert against those fixtures. A failure means
   the port disagrees with the original, not that a hand-written expectation is stale.
2. **Cargo tests** for behaviour the oracle cannot express, such as reference cycles or focus
   handling.

Never hand-write an expected string in a fixture. Generate it.

## Layout

```
Cargo.toml                    workspace
crates/pi-tui/                the library (mirrors packages/tui/src)
  src/
    lib.rs                    re-exports; module map
    unicode/tables.rs         @generated: classification tables from V8's ICU
    raw_mode.rs               termios raw mode
    ansi.rs                   escape scanning, SGR tracker          [done]
    width.rs                  visibleWidth and graphemes           [done]
    terminal.rs               Terminal trait, VirtualTerminal, ProcessTerminal [done]
    component.rs              Component, Focusable, mouse types    [done]
    transform.rs              wrap/truncate/slice/extractSegments
    keys.rs                   key sequence matching (1511 LOC)
    keybindings.rs            configurable bindings
    colors.rs, oklab.rs       colour model and conversion
    fuzzy.rs, word_navigation.rs, autocomplete.rs
    kill_ring.rs, undo_stack.rs, stdin_buffer.rs
    program_status.rs, program_resume.rs, terminal_colors.rs
    terminal_image.rs         Kitty/iTerm2 graphics
    latex.rs                  math rendering
    layout.rs, layout_node.rs
    tui.rs                    TuiBase: render loop, focus, overlays
    tui_main_screen.rs        scrollback renderer (differential)
    tui_alt_screen.rs         fullscreen renderer (viewport)
    components/               Text, Box, Editor, Markdown, SelectList, ...
crates/pi-tui-marked/         marked 18 + marked-cjk-friendly port
tools/gen-golden.mjs          fixture generator entry point
tools/suites/*.mjs            one suite per module, imported by gen-golden
tools/gen-unicode-tables.mjs  regenerates unicode/tables.rs
```

## Conventions

- One concept per file, named after it, first line a comment saying what the file is for.
- Every public item has a doc comment saying what it does or guarantees.
- Comments explain *why*, never *what the next line does*.
- Port behaviour, not structure: where the original uses a JS pattern with no direct analogue
  (closures for callbacks, `Set<Component>` for identity, optional chaining), use the idiomatic
  Rust equivalent and say why in a comment if the mapping is not obvious.
- File a comment wherever the port deliberately differs, and cite the original's line.
- No `unsafe` outside `raw_mode.rs` and the `ioctl` size query in `terminal.rs`.
- Every module ships its oracle fixture suite. Interactive or stateful behaviour ships cargo tests.

## Verification commands

```
cargo test                       # unit + oracle tests
cargo clippy --all-targets       # no warnings
cargo fmt --check
node tools/gen-golden.mjs width crates/pi-tui/tests/fixtures/width.json
```

## Status

- [x] width kernel, verified against the oracle for all 1.1M code points
- [x] ansi scanning and SGR tracking
- [x] Terminal trait, VirtualTerminal, ProcessTerminal
- [x] Component contract
- [ ] transform (wrap/truncate/slice)
- [ ] keys, keybindings
- [ ] colors, oklab
- [ ] marked
- [ ] components
- [x] main-screen renderer, byte-identical against the render oracle
- [ ] alt-screen renderer: lifecycle and viewport paint done, layout-frame/scroll/selection pipeline pending
- [ ] terminal_image, latex, autocomplete

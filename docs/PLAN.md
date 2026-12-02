# Porting dpi-tui to Rust

> **Historical note (2026-12-02).** This document records the state of the port at the date it was
> written and has only been rebranded for dpi. The current, measured state is
> [WORKLIST.md](WORKLIST.md); where the two disagree, WORKLIST is right.


`~/rust-dpi` is a from-scratch Rust port of `~/pi/packages/tui` (`@dpi/tui`, 20.4k LOC
of TypeScript). The requirement is not "similar": the port must render byte-identical output.

## Dependency surface

The port is a custom library, not a wrapper. The whole workspace has two runtime dependencies,
both pure-data Unicode tables:

```
dpi-tui
├── dpi-tui-marked            (this workspace; zero dependencies)
├── unicode-segmentation     grapheme and word boundaries (UAX #29)
└── unicode-width            East Asian width
```

`dpi-tui-marked` — the `marked` 18 and `marked-cjk-friendly` port — depends on nothing at all: every
scanner whose JavaScript regex used a lookaround or a backreference is hand-written, and its
character tables are generated from the engine the original runs on. Nothing shells out to Node,
and no `.ts` file is loaded at runtime; `tools/` is only used to produce oracles, never by the
library.

`unicode-segmentation` and `unicode-width` provide the two Unicode algorithms that would be
thousands of lines of table to hand-maintain; the tables the original's behaviour actually depends
on (zero-width classification, RGI emoji, CJK scripts) are generated from V8's own ICU instead, so
classification cannot drift with a crate's Unicode version.

## Why byte-identical is verifiable

The original is a differential renderer. It keeps the previous frame and repaints only changed
lines, wrapping updates in `CSI 2026` synchronized output. Any disagreement in a line's bytes -
one extra reset, one space of padding, a wide character measured as one cell instead of two -
changes which lines the next frame repaints, so "looks the same" is not enough: the emitted stream
has to match.

So every slice is verified two ways:

1. **Oracle fixtures.** `tools/suites/*.mjs` import the real TypeScript implementation (Node 26
   runs the `.ts` sources directly, no build step) and write its exact output to
   `crates/dpi-tui/tests/fixtures/*.json`. Rust tests assert against those fixtures. A failure means
   the port disagrees with the original, not that a hand-written expectation is stale.
2. **Cargo tests** for behaviour the oracle cannot express, such as reference cycles or focus
   handling.

Never hand-write an expected string in a fixture. Generate it.

## Verification status

| Suite | What it proves | Cases |
| --- | --- | --- |
| `width_oracle` | `visibleWidth` | all 1.1M code points + 4000 mixed |
| `transform_oracle` | wrap, truncate, slice, segments, background | 21,407 assertions |
| `keys_oracle` | key parsing, matching, bindings | ~1.71M assertions |
| `colors_oracle` | colour model, oklab, terminal colours, program status | 6,960 |
| `fuzzy_oracle` | fuzzy scoring, word navigation | 1,020 + 325 |
| `latex_oracle` | LaTeX rendering, inline and display | 82 expressions x 2 |
| `autocomplete_oracle` | token extraction, path ops, ordering, queries | ~1,000 cases |
| `editor_oracle` | Editor keystroke scripts | 124 scripts, 8 mouse, 10 wrap |
| `components_oracle` | Input, SelectList, SettingsList, ScrollView rendering | generated matrix |
| `markdown_render_oracle` | Markdown block and inline rendering | 61 documents x 4 widths |
| `terminal_image_oracle` | capability detection, encoders, cell sizing, dimension parsers | generated matrix |
| `alt_screen_search_oracle` | match finding, navigation, highlighting | generated matrix |
| `wheel_scroll_oracle` | wheel burst, gesture and acceleration timing | generated matrix |
| `render_oracle` | **both renderers, full byte streams** | 50 scenarios, 134 frames |
| `markdown_oracle` (marked) | full token tree vs marked 18 | 1,062 documents x 2 tokenizers |

`render_oracle` is the top-level proof: it replays scripted scenarios through both renderers
(first paint at many sizes, styled content with SGR and OSC 8 links, differential repaint, resize,
typed input) and compares the emitted byte stream.

Every suite is proven to compare rather than pass vacuously by `tools/verify-oracles.sh`, which
corrupts an expected value in each fixture and requires the matching test to fail.

The fullscreen renderer runs the layout-frame pipeline, and the oracle covers scrolling at three
sizes, the wheel, follow-end, scrollbars (`always`, `auto` and its host-clock hide), nested
overscroll chaining versus containment, the scroll-only cache-reuse path (its frame must show the
previous render count), drag/word/line selection, search with and without matches, the jump-to-end
label, a flash, copy-on-release through OSC 52, and a Kitty image cropped as it scrolls out of view.

## Layout

```
Cargo.toml                    workspace
crates/dpi-tui/                the library (mirrors packages/tui/src)
  src/
    lib.rs                    re-exports; module map
    unicode/tables.rs         @generated: classification + CJK script tables from V8's ICU
    latex/tables.rs           @generated: symbol/operator/accent tables from latex.ts
    raw_mode.rs               termios raw mode
    ansi.rs                   escape scanning, SGR tracker
    width.rs                  visibleWidth and graphemes
    transform.rs              wrap/truncate/slice/extractSegments
    composite.rs              compositing one line onto another at a column
    terminal.rs               Terminal trait, VirtualTerminal, ProcessTerminal
    component.rs              Component contract, mouse events, cursor markers
    overlay.rs                overlay geometry
    stack.rs, layout_node.rs  flexbox allocation and the layout tree
    layout.rs                 layout walker and painter
    tui.rs                    TuiBase: render loop, focus, overlays, scheduling
    tui_main_screen.rs        scrollback renderer (differential)
    tui_alt_screen.rs         fullscreen renderer (viewport)
    keys.rs, keybindings.rs   input parsing and the binding registry
    colors.rs, oklab.rs       colour model and conversion
    terminal_colors.rs        OSC colour-scheme replies
    terminal_image.rs         Kitty/iTerm2 graphics
    program_status.rs, program_resume.rs
    fuzzy.rs, word_navigation.rs
    history.rs                kill ring and undo stack
    stdin_buffer.rs           input sequence reassembly
    base64.rs, sha256.rs      encoders for the image and resume protocols
    js_number.rs, js_string.rs  JS numeric/string semantics the originals depend on
    autocomplete.rs           slash-command and path completion
    alt_screen_search.rs      transcript search: corpus, matches, navigation, the search box
    wheel_scroll.rs           wheel event to line count, with the injectable platform check
    latex/mod.rs              math rendering
    components/               Text, Box, Editor, SelectList, ...
crates/dpi-tui-marked/         marked 18 + marked-cjk-friendly port
tools/gen-golden.mjs          fixture generator entry point
tools/suites/*.mjs            one suite per module
tools/gen-*-tables.mjs        table generators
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

## Known deviations

Each is a real difference from the original, documented at the point it occurs:

- **Word navigation over CJK.** ICU segments with dictionaries, so `日本語` is one word but a cursor
  inside it yields `本` + `語`. Rust has no such dictionary; the port groups same-script runs, which
  matches ICU on word boundaries and can differ only mid-word. `fuzzy_oracle` asserts the exact set
  and fails if it grows.
- **Transcript search matching.** The original matches with `new RegExp(escapedQuery, "giu")`. Rust
  has no regex dependency here and its case mappings are not V8's: JavaScript matches the Kelvin
  sign with `k` and long s with `s` but not dotless i with `i`, while `to_lowercase` disagrees on
  exactly those. So `tools/gen-casefold-tables.mjs` scans all 1,114,112 code points, measures V8's
  case-insensitive equality between the 3,037 that fold, checks that the relation is an equivalence,
  and writes one fold key per class to `unicode/casefold.rs`; the matcher compares fold keys. Matching
  is leftmost and non-overlapping, like `matchAll`'s `g` flag, and every query character is literal.
  `alt_screen_search` asserts 1,197 query/row-set cases against the original.
- **Colour channels.** Raw Oklab/OKLCH/OKHSL channels compare with a 1e-9 epsilon: same IEEE-754
  operations, different libms for `sin`/`cos`/`cbrt`. Everything that reaches the terminal (hex
  strings, SGR, palette indices, base64, MACs) is compared exactly.
- **Timers.** The original owns `setTimeout`; the port exposes deadlines (`StdinBuffer::timeout_ms`,
  loader `next_deadline`) and the host drives the clock, so no thread or event loop is hidden inside
  the library.
- **`flattenLines`.** Omitted: it exists to flatten V8 rope strings, which Rust does not have.
- **Component handles.** Components hold a weak `RenderHandle` instead of the TUI object, breaking
  the reference cycle the original relies on the GC for.
- **Fuzzy match scores.** Scores are exact; the oracle compares them with a 1e-9 tolerance only to
  absorb float last-bit differences, and match/no-match is exact.
- **Autocomplete collation.** `localeCompare` sorts command names, directory listings and `@` paths.
  `autocomplete::locale_compare` reproduces ICU root collation for printable ASCII (the whole set is
  checked character by character against the original) and falls back to code point order otherwise,
  so `café` does not sort with `cafe` and CJK sorts by code point.
- **`os.homedir()` needs no library.** `HOME` first, then the passwd entry keyed on the effective
  uid, which is what Node falls back to, so an unset `HOME` still expands `~`.
- **Autocomplete is synchronous.** The original returns promises, takes an `AbortSignal` and drops
  stale answers; a provider here answers immediately, so there is no request to cancel. The external
  `fd` search is a `FileSearch` trait whose default shells out, so the walk is testable without fd.

## Commands

```
cargo test                       # unit + oracle tests
cargo clippy --all-targets       # must be warning-free
cargo fmt --check
./tools/check-generated.sh       # tables match their generators
./tools/verify-oracles.sh        # every oracle actually compares
node tools/gen-golden.mjs <suite> <out.json>   # regenerate a fixture
```

## Guarding the guards

Two scripts exist because the verification itself can rot:

- `tools/check-generated.sh` regenerates the Unicode and LaTeX tables and compares them byte for
  byte with the committed files. A hand edit that looks harmless changes how text is measured or how
  a formula renders, and nothing else would catch it. The generators pipe through rustfmt so a
  clean regeneration is an exact no-op rather than a whitespace argument.
- `tools/verify-oracles.sh` corrupts an expected value in each fixture and requires the matching
  test to fail. A suite that asserts against an empty list looks identical to one that passes
  because the port is right, and this is the only cheap way to tell them apart.

The second script has a subtlety worth remembering: it must corrupt an **expected output**, not an
input. Flipping an input field still passes, because the port recomputes a self-consistent answer
for the new input. Each suite therefore names the fields holding expected values.

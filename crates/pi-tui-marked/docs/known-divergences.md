# Markdown oracle: known divergences

The token-tree oracle (`crates/pi-tui-marked/tests/markdown_oracle.rs`) compares the port's lexer
against marked for every document in `tools/suites/markdown-corpus.mjs`. The corpus now holds 3,395
documents; **the committed fixture holds 1,062**, so the oracle currently asserts against 31% of its
designed coverage.

Regenerating it (`node tools/gen-golden.mjs markdown`) makes 10 of 6,790 comparisons fail. The two
causes below are the whole of it. Until both are fixed the fixture is deliberately left as it was:
green while covering less, rather than red. `tools/check-fixtures.py` reports the drift so it cannot
be forgotten.

## 1. An indented line after a paragraph is merged as a code token, not swallowed

The one reachable with no table involved:

    "windows\n    indented code\n---"

    marked: paragraph.text = "windows\nindented code\n"
    port:   paragraph.text = "windows\n    indented code"

**Mechanism, established from the live regex** (`node_modules/marked/lib/marked.esm.js.map` carries
the original `rules.ts`, and the built tokenizer's own regex can be printed). The gfm paragraph rule
substitutes the *table* rule in, and gfmTable's second alternative is a bare code-indent line:

    (?: {4}| {0,3}\t)[^\n]

So an indented line **interrupts a paragraph in gfm**, with no delimiter row needed. Measured:

    rules.block.paragraph.exec("a\n    b\n---")  ->  cap[1] === "a"

The paragraph is cut at `"a"`; the code token for `    b\n` is then merged in by `blockTokens`
(Lexer.ts:151-159), contributing `\n` + its already-dedented text `b\n`. That is the whole result.

The port's `interrupts_paragraph` checks `table(rest)`, which requires a delimiter row, so it answers
`false` for `    b` and the paragraph swallows the line. `table_is_interrupt` should answer `true`
for any line starting `    ` or `\t`.

## Why it is still not fixed

A first attempt adding exactly that (`table_interrupts_paragraph`) made **315 of 6,790** comparisons
differ instead of 10: it fired in cases where marked's regex does *not* cut, because the cut depends
on what follows the indented line, not on the line alone. marked expresses cut-then-merge in one
regex; the port has a separate scanner and a merge, so the interrupt needs the same lookahead the
regex has. Expressing it as a per-line predicate is wrong, and the attempt was reverted.

The next attempt should restructure `paragraph()` to find the cut position the way the regex does -
scanning forward for the first line that ends the paragraph, including a code-indent line - rather
than asking "does this next line interrupt?" one line at a time.

Measured, to pin the rule rather than describe it:

| input | marked | port |
| --- | --- | --- |
| `"a\n    b\n"` | text `"a\n    b"` | text `"a\n    b"` (agree) |
| `"a\n    b\n---"` | text `"a\nb\n"` | text `"a\n    b"` |
| `"a\n    b\n    c\n---"` | text `"a\n    b\n  c\n"` | differs |

Note the first row: with nothing after it, both agree — the code rule never gets a chance. This is
why matching the 10 failing documents by pattern would not have been a fix.

## 2. A table document emits more top-level tokens than marked

Four documents that contain a table (`| a\|b | c |`) produce a longer top-level token list than
marked's. Not yet isolated to a rule; the failing documents are enumerated by running the oracle
against a regenerated fixture.

The five failing documents start with a table `raw` whose pipe escaping and following lines differ
from marked's split. That points at table row parsing, but the token *count* difference means
something is being emitted that marked merges — verify before assuming.

## How to finish it

1. `node tools/gen-golden.mjs markdown > /tmp/markdown.json`
2. Copy it over `crates/pi-tui-marked/tests/fixtures/markdown.json`.
3. `cargo test -p pi-tui-marked --test markdown_oracle` — the assertion lists every differing document
   with the exact path into the tree, e.g. `.tokens.len: expected 3, got 5`.
4. Fix, then confirm with `python3 tools/check-fixtures.py` that the fixture regenerates identically
   from the original.

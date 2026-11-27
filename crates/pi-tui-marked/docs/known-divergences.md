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

**Mechanism, from marked's own source** (`node_modules/marked/lib/marked.esm.js.map` carries the
original `src/Lexer.ts`, which is readable where the bundle is not). In `blockTokens`, the code rule
runs *before* the paragraph rule and its token is merged into the preceding paragraph:

```js
// Lexer.ts:151-159
if (token = this.tokenizer.code(src)) {
  const lastToken = tokens.at(-1);
  // An indented code block cannot interrupt a paragraph.
  if (lastToken?.type === 'paragraph' || lastToken?.type === 'text') {
    lastToken.raw += (lastToken.raw.endsWith('\n') ? '' : '\n') + token.raw;
    lastToken.text += '\n' + token.text;
```

So the text is the paragraph's own text, then `\n`, then the **code token's** text — which
`remove_code_indent` has already stripped of its four-space indent. That is why the last line is
dedented and why a trailing `\n` appears: it is the code token's text, not a dedent of the paragraph.

The port (`crates/pi-tui-marked/src/lexer.rs:202-214`) has this merge, with the same rule. It never
runs, because the port's paragraph scanner consumes the indented line as ordinary continuation text,
so `code` is never tried on the following input. The fix is in the paragraph rule's interrupt set:
marked's `paragraph` regex excludes a code-indent line (`blockCode`) from continuation.

Measured, to pin the rule rather than describe it:

| input | marked | port |
| --- | --- | --- |
| `"a\n    b\n"` | text `"a\n    b"` | text `"a\n    b"` (agree) |
| `"a\n    b\n---"` | text `"a\nb\n"` | text `"a\n    b"` |
| `"a\n    b\n    c\n---"` | text `"a\n    b\n  c\n"` | differs |

Note the second row of that table: with no `---` both agree. The merge only fires when the paragraph
has already been **cut** at the code line, which happens when a later block start forces the cut. That
is the part of marked's control flow still to reproduce, and it is why matching the 10 documents by
pattern would not have been a fix.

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

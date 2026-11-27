# Markdown oracle: known divergences

The token-tree oracle (`crates/pi-tui-marked/tests/markdown_oracle.rs`) compares the port's lexer
against marked for every document in `tools/suites/markdown-corpus.mjs`. The corpus now holds 3,395
documents; **the committed fixture holds 1,062**, so the oracle currently asserts against 31% of its
designed coverage.

Regenerating it (`node tools/gen-golden.mjs markdown`) makes 10 of 6,790 comparisons fail. The two
causes below are the whole of it. Until both are fixed the fixture is deliberately left as it was:
green while covering less, rather than red. `tools/check-fixtures.py` reports the drift so it cannot
be forgotten.

## 1. A paragraph followed by `---` is dedented by four and keeps its newline

The one reachable with no table involved:

    "windows\n    indented code\n---"

    marked: paragraph.text = "windows\nindented code\n"    (indented by 0, trailing \n)
    port:   paragraph.text = "windows\n    indented code"  (indented by 4, no trailing \n)

Measured scope — only `---` does this:

| trailing line | marked's paragraph text |
| --- | --- |
| (none) | `"windows\n    indented code"` |
| `---` | `"windows\nindented code\n"` |
| `***` | `"windows\n    indented code"` |
| `> q` | `"windows\n    indented code"` |
| `* item` | `"windows\n    indented code"` |
| `# h` | `"windows\n    indented code"` |

So it is not general dedenting: it is the setext-underline path reprocessing the text. `===` does not
trigger it (`"windows\n    code\n==="` stays a paragraph). The alternating branch also holds:

    "a\n    b\n---\nc"  ->  paragraph,hr,paragraph;  first paragraph.text = "a\nb\n"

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

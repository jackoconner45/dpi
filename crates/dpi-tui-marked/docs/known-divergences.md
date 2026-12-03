# Markdown oracle: the three rules that were wrong, and how they were found

This file used to record divergences deliberately left unfixed. Both are fixed, and the oracle now
compares the port against marked for **every** document in `tools/suites/markdown-corpus.mjs`: 6,790
comparisons over 3,395 documents, with `python3 tools/check-fixtures.py` reporting `ok markdown`, so the
fixture regenerates byte-identically from the original.

The record is kept because each rule took more than one wrong guess to get right, and the wrong guesses
are the useful part.

## The starting point: the fixture was stale

The corpus grew from 1,062 to 3,395 documents and the committed fixture was never regenerated, so the
oracle was asserting against 31% of what the suite generates. Nothing about that is visible from a green
test run. `tools/check-fixtures.py` — which regenerates every suite and compares — is what found it, and
regenerating exposed 10 failing comparisons.

## Rule 1: a paragraph is cut at a table header that follows it

Symptom:

    "a\n    b\n---"
    marked: paragraph.text = "a\nb\n"
    port:   paragraph.text = "a\n    b"

**Wrong guess #1**: marked dedents an indented continuation line. Measured — it does not. `***`, `===`,
`# h`, `> q` and `* item` all leave the line alone; only `---` changed anything.

**Wrong guess #2**: that a few lines of marked were wrong, from reading a regex fragment out of the
sourcemap in isolation.

**Wrong guess #3**, committed to this file before being tested: that the *code-indent* alternative
interrupts the paragraph, so any four-space line should cut it. Implementing exactly that made **315 of
6,790** comparisons differ instead of 10. It was reverted.

**The answer**, found by instrumenting the live tokenizer to print the paragraph regex's `cap[1]` for
three inputs that differ only in what follows the indented line:

    "a\n    b\n"           -> cap[1] = "a\n    b"      no cut
    "a\n    b\n---"        -> cap[1] = "a"             cut
    "a\n    b\n    c\n---" -> cap[1] = "a\n    b"      cut before "    c"

That pattern is a **table**. The gfm paragraph rule substitutes the table rule in, and gfmTable's header
alternative is ` *([^\n ].*)\n {0,3}delimiter` — ` *`, unbounded leading space. So `    b\n---` is a
table header plus delimiter row, and the paragraph must end before it.

The port checked `table()` only after `leading_up_to_three`, which returns `None` for a four-space
indent, so the check never ran for exactly the lines that needed it. The fix tests `table(line)` before
the guard. `blockTokens` then merges the `    b\n` code token into the cut paragraph — a path the port
already had — supplying `b\n` already dedented.

## Rule 2: a bare tab line does not end a table's rows

Symptom: a table followed by `"\t\n"` and more text produced `[table, space, paragraph]` where marked
produces one `table`.

The row-stop's `code` alternative is `(?: {4}| {0,3}\t)[^\n]` — the indent **and a non-newline
character**. `indent_code` answers `Some` for the indent alone, so a line holding only a tab ended the
table. The fix requires a character to follow the indent.

## Rule 3: a table's rows are ended by a list starting at 1 only

Symptom: `"| a | c |\n|---|---|\n2) item\n"` produced `[table, list]` where marked produces `[table]`.

The row-stop's `list` alternative is ` {0,3}(?:[*+-]|1[.)])[ \t]` — a bullet, or an ordered marker
whose number is exactly **1**. `bullet_marker` accepts any number, so `2) item` ended the table. The
row-stop now has its own narrower check; `bullet_marker` keeps its wider meaning for lists.

## What to take from it

All three were found by asking the original and measuring, not by reading its code:

- `node -e` with the real `Marked` for behaviour;
- `Tokenizer.prototype` instrumentation to print the regex captures;
- the `marked.esm.js.map` sourcemap to read `rules.ts` when the bundle itself is minified.

Two of the three wrong guesses came from reasoning about a regex fragment in isolation. A fragment says
nothing until it is run against the input that matters.

## How to re-check it

```sh
cargo test -p dpi-tui-marked --test markdown_oracle   # 6,790 comparisons
python3 tools/check-fixtures.py                      # the fixture still comes from the original
```

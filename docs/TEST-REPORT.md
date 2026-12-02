# Test report — Rust port vs the TypeScript original

> **Historical note (2026-12-02).** This document records the state of the port at the date it was
> written and has only been rebranded for dpi. The current, measured state is
> [WORKLIST.md](WORKLIST.md); where the two disagree, WORKLIST is right.


Live log, written as the testing goal proceeds. Every entry names the command and the result.
The acceptance bar for this report is `tools/parity/verify-all.sh` plus the manual tmux sessions in
§3; findings are in §2 with their fix commit and regression check.

Environment: Linux, tmux, `target/debug/dpi` (the port), `/home/malachi/dpi` run through
`node packages/coding-agent/src/cli.ts` (the original). Real credential = the user's default
`commandcode/deepseek/deepseek-v4.1-flash`; the deterministic harnesses use the mock provider on
127.0.0.1:18080.

## 1. Automated sweep

`tools/parity/verify-all.sh` from a clean tree (commit `9fc02d7`):

| Check | Result |
| --- | --- |
| `cargo fmt --check` | PASS |
| `cargo clippy --workspace --exclude chord --all-targets --no-deps` | PASS (0 warnings) |
| `cargo test --workspace --exclude chord` | PASS |
| TUI scenarios (`compare.sh`, 37) | see §1.1 |
| colour-exact (`PARITY_KEEP_COLOUR=1`) | see §1.1 |
| extensions (plain / `--installed` / `--render`) | see §1.1 |
| API members, completions, print, RPC, resume | see §1.1 |

### 1.1 Harness results

`verify-all.sh` (run at `9fc02d7`, before the `hyperlink` and default-tool-row fixes in `ed9c652`):

```
PASS cargo fmt --check
PASS cargo clippy (excl. chord)      0 warnings
PASS cargo test (excl. chord)
PASS TUI scenarios (compare.sh)      37/37 identical
PASS colour-exact prompt model       identical
PASS extension hooks                 identical
PASS installed extensions            tool list + system prompt identical
PASS extension renderers             identical
PASS extension API members           identical
PASS extension completions           all four identical
PASS print mode                      stdout/stderr/exit identical
PASS RPC mode                        stdout/stderr/exit identical
PASS rpc-resume                      identical
SKIP example extension sweep         (run separately: 77/78 load)
────────────────────────────────────────────────
PASS 13   FAIL 0   SKIP 1
```

## 2. Findings

### F1 — TUI colours darker than the original (reported by the user) — **fixed**

- **Symptom**: every screen read slightly darker than the TS TUI.
- **Reproduction**: start both binaries on a 120×40 tmux pane with `TERM=xterm-256color`, capture
  with escapes (`capture-pane -p -e`) and compare the SGR sequences. Before the fix the port painted
  the editor's two rule lines `38;2;118;129;134` (the `borderMuted` token) where the original painted
  `38;2;151;118;229` (the `thinkingHigh` token, okhsl(295 73% 59%) in `dark.json`).
- **Root cause**: the original's `updateEditorBorderColor` (`interactive-mode.ts:4777-4786`) sets the
  editor's border to `theme.getThinkingBorderColor(level)` — and to `getBashModeBorderColor()` while
  the buffer starts with `!`. The port never installed a border painter, so `Editor` kept
  `theme.borderColor` (`borderMuted`). Under the default `high` thinking level that is a visible
  purple → grey shift on the composer's box.
- **Fix**: `crates/dpi-coding-agent/src/modes/interactive/tui_renderer.rs` installs a border painter
  that reads the live thinking level from the session and a bash-mode flag driven by the editor's
  `on_change`. Commit `9fc02d7`.
- **Regression check**: `tools/parity/check-colors.sh` compares the *multiset* of SGR sequences for
  three screens (startup, `!` typed, `/thinking` open) and asserts the thinking-high colour is
  present. On the pre-fix binary it fails (`colours start: DIFF`, `colours bash: DIFF`, and the
  assertion fires); on the fixed binary all three are `IDENTICAL`.

### F3 — a tool with no renderer drew its raw argument JSON — **fixed**

- **Symptom**: in a live session and on resume, an extension tool (`web_search` from tinyfish) was
  drawn as `web_search`, a blank line, then `{"max_results":1,"query":"…"}`. The original draws
  `web_search max_results=1 query="…"` on one line, then the output.
- **Root cause**: `ToolExecutionComponent`'s no-renderer branch (`tool_execution.rs`) used
  `format_tool_execution`, which prints the name, a blank line and `JSON.stringify(args)`. Every
  built-in tool has a renderer, so no harness scenario had ever taken that branch; extension tools are
  the only callers. The original's default is `formatToolCallWithArgs` plus the result text.
- **Fix**: the branch now renders `format_tool_call_with_args` and the capped result text (the same
  helper the custom-renderer fallback uses). `ed9c652`.
- **Evidence**: resume the same session file in both binaries — before: `web_search` / blank /
  `{"max_results":1,…}`; after: `web_search max_results=1 query="rust axum 0.8 release date"`,
  identical to TS.
- **Regression check**: `fallback_tool_renders_name_args_and_output` now asserts the arguments are on
  the header line and that the raw JSON block is absent.

### F5 — `/export` dropped the system prompt and tool list — **fixed**

- **Symptom**: exporting the same resumed session in both binaries produced an HTML document whose
  `session-data` script lacked `systemPrompt` (34,411 chars) and `tools`; the port's file was 204 KB of
  data against the original's 294 KB.
- **Root cause**: `/export` goes through `SessionCore::export_to_html` → the `SessionExporter` seam,
  whose `to_html` can only read the `SessionStore`; the implementation then called
  `export_from_file`, which has no live agent state. The module header recorded this as a deliberate
  difference, but the original's `exportSessionToHtml(sessionManager, this.state, …)` does carry both.
- **Fix**: the seam has `to_html_with_state` (defaulting to `to_html`), `FileSessionExporter`
  implements it by opening the file for its header/entries and layering the live `systemPrompt` and
  tool declarations on top, and `export_to_html` passes `self.agent.state()`. Commit `5a2e…` (this
  slice).
- **Evidence**: the same session now exports `systemPrompt` 34,411 chars — byte-identical to the
  original — plus `tools`.
- **Regression check**: `tools/parity/check-export.sh` resumes one session file in both binaries, runs
  `/export`, decodes `session-data` and requires the five members with an identical `systemPrompt`.

### F6 — active extension tools differ at export time — **open, recorded**

- Resuming the same session shows the port with the six `pi-goal-x` tools active and the original with
  `subagent_supervisor` instead (`check-export.sh` prints the set difference as a note). Entry counts
  differ by one for the same reason: what a resumed session appends at startup depends on the loaded
  extensions. This is a tool-activation question (`registerTool`'s activation policy), not the export
  path, and needs its own investigation.

### F4 — `/bug` report metadata differs — **open, recorded**

- `/bug`'s local bundle (both binaries export `report.json` + `diagnostics.json`; the flow and its
  screens are identical) differs in two fields:
  - `extensions[].source` is `"local"` for the four auto-discovered user extensions where the original
    says `"auto"` (the extension *loader* now labels them `auto` — `ad9824b` — but `DefaultResourceLoader`'s
    `apply_extension_source_info` overwrites it through `find_source_info_for_path`, which falls back
    to a port-only `default_source_info_for_path` that answers `local`).
  - the four built-in extensions (`builtin:codemode`, `builtin:llama.cpp`, `builtin:mcp`,
    `builtin:tool-search`) are absent from the port's list, because built-in paths are removed before
    loading and the report describes only loaded extensions.
- **Effect**: metadata only; the bug bundle's content, the local zip, and the report's other fields
  match. Not fixed yet; the two locations are named above.

### F2 — /goal extension (reported by the user) — **not reproducible on HEAD; one port-only extension failure found and fixed**

- **Reported**: errors at first start and the `/goal` extension not working.
- **Driven end to end on the port** (real credential, tmux): `/goal` → guided draft instructions →
  topic question → clarification select → auditor select → "Goal draft ready" with a Confirm dialog;
  `/goal-list` and `/goal-status` output. The TS binary produces the same text; the only frame
  difference is the startup update banner arriving after the command's output in one fast run (the
  port's update check resolved later — a timing artefact, gone with a 30 s wait).
- **Port-only failure found in the same area**: running the port inside `/home/malachi/dpi` failed to
  load that repo's project extension `prompt-url-widget.ts`:
  `Could not find export 'hyperlink' in module '@dpi/tui'` (TS: no error). Root cause:
  the port's virtual `dpi-tui` module did not export `hyperlink`, which the original has
  (`packages/tui/src/terminal-image.ts:811`, signature `(text, url)`, 8192-char URL cap). Fixed in
  `crates/dpi-coding-agent/src/extensions/js/virtual/dpi_tui.js`.
- **Regression check**: `tools/parity/check-project-extensions.sh` loads each extension in
  `/home/malachi/pi/.dpi/extensions` through both binaries and compares their load diagnostics. With
  the export removed again it prints, for `prompt-url-widget.ts`:
  `ts: <no load error>` / `rs: Error: Failed to load extension … Could not find export 'hyperlink' …`;
  with the fix all four are `IDENTICAL`.
- **Still open**: the user's exact `/goal` error text was not available, so it is not yet proven that
  the reported symptom is the same one. This report records what was driven; the error text is
  requested in the turn summary.

## 3. Manual sessions (real credential)

All sessions run in tmux on socket `manual`, real default credential, cwd `/tmp/m1` (or the noted
directory), the two binaries on the same pane size (110×40).

| # | Session | Result |
| --- | --- | --- |
| M1 | startup + real turn ("say hello and name the model") | port replies and renders; footer usage/cost update; TS same structure (wording differs, which is the model, not the harness) |
| M2 | tool use: "write /tmp/m1/<file> with exact content" | both create the file byte-identically (`hello-from-write`), both show the write row; port's row also reports `Took 0.0s` |
| M3 | `/goal` guided draft (port, then TS) | topic → clarification select → auditor select → "Goal draft ready" + Confirm dialog; text identical |
| M3b | `/goal-list`, `/goal-status` | line multisets identical (only startup-banner timing differs) |
| M4 | `/sudo status` | port prints `SUDO_PASSWORD: set` / `passwordless sudo: no` |
| M4b | tinyfish `web_search` ("rust axum 0.8 release date", max_results 1) | port returns results; row format now matches TS after F3 |
| M5 | `/compact` | both answer `Error: Compaction failed: Nothing to compact (session too small)` |
| M5b | `/resume` via `--session <file>` | both replay the same transcript; after F3 the frames match (only banner timing differs) |
| M6 | `/export /tmp/m1/export-<w>.html` | both write the file and report `Session exported to:`; file sizes differ (488 KB vs 579 KB) — HTML body text is the same 7 rendered lines; the difference is embedded assets, not the transcript |
| M7 | `/bug test bundle` → no transcript → no summary → Export as Zip | both export a zip with `report.json` + `diagnostics.json`; F4 records the metadata delta |

Not yet exercised on the real credential: stickily `web_fetch`, the `wait` tool, and `edit`/`bash`
(covered by parity scenarios on the mock and by the `write` session here).

## 4. verify-all summary

See §1.1. The final gate run (after every fix in this report) is appended here when task-6 runs.

## 5. Example-extension matrix

`/tmp/xprobe/run.sh` (78 examples, `-p hi --mode json --offline -e <path>` through both binaries):
**77 load identically**; `gondolin` needs `node:dgram` (a QEMU/VM package) and times out on the TS
side too. Re-verified on the examples that previously failed after the extension-surface fixes:
`bash-spawn-hook`, `built-in-tool-renderer`, `custom-compaction`, `custom-header`,
`custom-provider-anthropic`, `custom-provider-gitlab-duo`, `doom-overlay`, `handoff`, `minimal-mode`,
`overlay-qa-tests`, `overlay-test`, `plan-mode`, `preset`, `provider-payload`, `qna`, `ssh`,
`summarize`, `tool-override`, `truncated-tool`, `with-deps` — all exit 0 like the original.

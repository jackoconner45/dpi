# Test report — Rust port vs the TypeScript original

Live log, written as the testing goal proceeds. Every entry names the command and the result.
The acceptance bar for this report is `tools/parity/verify-all.sh` plus the manual tmux sessions in
§3; findings are in §2 with their fix commit and regression check.

Environment: Linux, tmux, `target/debug/pi` (the port), `/home/malachi/pi` run through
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
- **Fix**: `crates/pi-coding-agent/src/modes/interactive/tui_renderer.rs` installs a border painter
  that reads the live thinking level from the session and a bash-mode flag driven by the editor's
  `on_change`. Commit `9fc02d7`.
- **Regression check**: `tools/parity/check-colors.sh` compares the *multiset* of SGR sequences for
  three screens (startup, `!` typed, `/thinking` open) and asserts the thinking-high colour is
  present. On the pre-fix binary it fails (`colours start: DIFF`, `colours bash: DIFF`, and the
  assertion fires); on the fixed binary all three are `IDENTICAL`.

### F2 — /goal extension (reported by the user) — **not reproducible on HEAD; one port-only extension failure found and fixed**

- **Reported**: errors at first start and the `/goal` extension not working.
- **Driven end to end on the port** (real credential, tmux): `/goal` → guided draft instructions →
  topic question → clarification select → auditor select → "Goal draft ready" with a Confirm dialog;
  `/goal-list` and `/goal-status` output. The TS binary produces the same text; the only frame
  difference is the startup update banner arriving after the command's output in one fast run (the
  port's update check resolved later — a timing artefact, gone with a 30 s wait).
- **Port-only failure found in the same area**: running the port inside `/home/malachi/pi` failed to
  load that repo's project extension `prompt-url-widget.ts`:
  `Could not find export 'hyperlink' in module '@earendil-works/pi-tui'` (TS: no error). Root cause:
  the port's virtual `pi-tui` module did not export `hyperlink`, which the original has
  (`packages/tui/src/terminal-image.ts:811`, signature `(text, url)`, 8192-char URL cap). Fixed in
  `crates/pi-coding-agent/src/extensions/js/virtual/pi_tui.js`.
- **Regression check**: `tools/parity/check-project-extensions.sh` loads each extension in
  `/home/malachi/pi/.pi/extensions` through both binaries and compares their load diagnostics. With
  the export removed again it prints, for `prompt-url-widget.ts`:
  `ts: <no load error>` / `rs: Error: Failed to load extension … Could not find export 'hyperlink' …`;
  with the fix all four are `IDENTICAL`.
- **Still open**: the user's exact `/goal` error text was not available, so it is not yet proven that
  the reported symptom is the same one. This report records what was driven; the error text is
  requested in the turn summary.

## 3. Manual sessions (real credential)

| # | Session | Result |
| --- | --- | --- |
| M1 | startup + `/goal` guided draft (port) | flow completes; frames compared with TS, text identical modulo the update-banner timing above |
| M2 | `/goal-list`, `/goal-status` (port vs TS) | line multisets identical |

Pending: real multi-turn turn, file-edit tool use, /sudo + tinyfish + wait, /compact + /resume, /export.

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

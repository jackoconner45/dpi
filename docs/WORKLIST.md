# WORKLIST — the authoritative gap list

Written 2026-12-01 during the goal baseline audit. This file supersedes
`crates/pi-coding-agent/docs/REMAINING.md` for deciding what is left: that document is badly stale
(it lists eight items as open that are implemented, and has two contradictory `### 5.3` sections,
one saying fullscreen is "not ported" and the other saying it is "done").

Everything below was measured live against `/home/malachi/pi`, not read from an older note. Each
row names what was run and what it produced.

## Measured baseline (all re-run during this audit)

| Check | Result |
| --- | --- |
| `cargo build` | green |
| `tools/parity/compare.sh` (28 TUI scenarios) | **28/28 IDENTICAL** |
| `tools/parity/check-extensions.sh` (hook dispatch) | IDENTICAL |
| `tools/parity/check-extensions.sh --installed` | tool list + system prompt IDENTICAL |
| `tools/parity/check-extensions.sh --render` | IDENTICAL |
| `tools/parity/check-api-members.sh` | IDENTICAL |
| `tools/parity/print_compare.sh` | stdout/stderr/exit IDENTICAL |
| `tools/parity/rpc_compare.sh` | stdout differs **only** by the docs path each binary names for its own checkout; stderr/exit IDENTICAL |
| `cargo test --workspace --no-fail-fast` | 3 failing targets (below) |

## The user's real extensions: proven working, not merely listed

The `.pi/agent/extensions` set was driven through both binaries under tmux, comparing settled
frames and the `--mode json` system message. Extensions: `sudo.js`, `tinyfish.js`, `wait.js`,
`evolving-skills/` (`index.js`, `prompt.js`, `skills.js`).

- All five register on startup — `[Extensions] compprobe.js, evolving-skills, sudo.js, tinyfish.js,
  wait.js` matches the original byte for byte.
- The tool *definitions* the model receives are **byte-identical** for all seven tools:
  `read`, `bash`, `edit`, `write`, `web_search`, `web_fetch`, `wait`. `web_search`/`web_fetch` come
  from `tinyfish.js` and `wait` from `wait.js`, so the TypeScript-compiled-to-JS extensions are
  running their own `registerTool` path natively in QuickJS.
- `sudo.js`'s `tool_call` hook fires: a `TOOLCALL` turn produces the identical tool row in both.
- `/sudo` and `/evolve` produce identical output (only the scratch-directory path differs).
- System prompt sections `preamble`, `tools`, `rules`, `cwd` are IDENTICAL; `docs` differs only by
  which checkout it names, which is the same benign difference `rpc_compare.sh` shows.

### One real divergence, and the port is the correct side

`/sudo status` (and any extension command with `getArgumentCompletions` whose completion exactly
matches the typed argument) behaves differently. Minimised with a probe extension:

```
pi.registerCommand("compprobe", {
  getArgumentCompletions: (prefix) => "status".startsWith(prefix) ? [{ value: "status", label: "Show status" }] : null,
  handler: async (args, ctx) => ctx.ui.notify("ARGS=[" + args + "]", "info"),
});
```

- **Original**: `/compprobe status` + Enter leaves the text sitting in the editor, unexecuted. A
  **second** Enter runs it. The first Enter is swallowed by the exact-match completion.
- **Port**: the first Enter runs it; a second Enter is harmless.

So the port executes one keystroke earlier. This is not a bug to "fix" — matching the original here
would mean reproducing a lost keystroke. It is recorded as a deliberate, documented divergence, and
needs a line in the divergence register (`docs/PACKAGES.md` / crate docs) so it is not mistaken for
drift later. Nothing else about command dispatch differs.

## The three failing test targets

1. `-p chord --lib` — **out of scope** by the goal (chord and durable are excluded). Left red on
   purpose; not to be fixed, not to be "worked around".
2. `-p pi-coding-agent --test excluded` — one problem:
   `modes/interactive/components/extension_editor_slot.rs has no counterpart in the original, or its
   path differs`. The file is a genuine port-internal helper (`setEditorComponent`'s input-owning
   slot) with no upstream module of that name. The manifest needs an entry for it — the check
   treats any Rust module without an upstream counterpart as a manifest error. `S`.
3. `-p pi-coding-agent --test coding_agent_interactive_commands` — two failures, both the same
   assertion: `driver.editor_focused()` is false after a dialog is cancelled.
   - `extension_ui::a_confirm_dialog_records_the_answer_the_prelude_expects`
   - `share_and_bug::the_driver_mounts_bug_dialogs_and_cancel_restores_the_editor`

   Cancel does not return focus to the editor. This is an interactive-mode regression introduced
   during the custom-editor work: `extension_editor_slot.rs` owns the keystrokes now, and the cancel
   path does not re-focus the slot. `S`–`M`. It is a real user-visible bug (after cancelling a
   dialog you would have to click/refocus), so it is not merely a stale test.

## Genuinely open, verified by reading both sides

None of these are "does the feature exist" — they are the residue after checking each claim.

- `core/bug-report-upload.ts` — not ported. `/bug` works, the upload arm reports
  `UPLOAD_UNAVAILABLE` and offers the zip the original offers. `M`.
- `core/share`'s Radius arm — not ported; `/share` falls through to the gist as the original does
  with no credential. Needs an async credential read the sync UI thread cannot await, plus
  `POST {gateway}/v1/artifacts`. `L` if in scope.
- `pi-ai`: Vertex ADC, Anthropic workload identity federation, codex `session-resources` cleanup —
  each documented with a refusal instead of a fabricated request. `M` each.
- `pi-mcp` OAuth modules are ported but unverified against a mock authorization server. `S` to
  verify, more if it fails.
- `api.registerVirtualModel` from a scripted extension: the route is a function the JSON queue
  cannot carry. Named at the point of skip. `M`.
- The bug-report summary request has no cancel signal, so Escape during it cannot abort. `S`.

## Orchestration notes for whoever works this list

- The tree has **272 uncommitted modifications**. Two agents must never edit the same file; assign
  by file, not by feature, and land one `cargo test` per slice.
- `cargo` itself is safe to run concurrently from separate worktrees but **not** two `cargo test`
  on the same `target/` — they lock and serialise, which looks like a hang. Serialise the test runs,
  or give a lane its own `CARGO_TARGET_DIR`.
- Parity harnesses bind tmux socket `parity` and the mock provider on `127.0.0.1:18080`. A lane
  that runs them must use a distinct `PARITY_SOCKET`/port, or it will capture another lane's frames
  and produce phantom diffs.

## Progress log

- **task-2 done.** `modes/interactive/components/extension_editor_slot` added to `CONTRACT_MODULES`
  (`--test excluded` 4/4 green). Root cause of the two `interactive_commands` failures was focus
  being set on the inner `CustomEditor` while the layout mounts the `ExtensionEditorSlot` wrapper;
  every selector-close, tree-fork, model/thinking-select, startup (`run_with`) and `TestDriver::new`
  path now focuses the slot, and `editor_focused()` asks the slot. `-p pi-coding-agent`: 1856 passed,
  0 failed. `compare.sh` still 28/28 IDENTICAL.
- **task-1 finding:** `crates/pi-coding-agent/docs/REMAINING.md` is stale (8 items listed open are
  implemented; duplicate `### 5.3`). Trust this file instead.

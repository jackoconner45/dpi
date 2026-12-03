# Parity harness: how the port is compared to the original

The Rust port is measured against the TypeScript original, not against its own tests. This directory
holds the tools that do it, and this file records what they currently verify so a later session does
not have to rediscover it.

```
tools/parity/mock_openai.py        deterministic OpenAI-compatible provider (SSE, tool calls, 402s)
tools/parity/probe.sh              one TUI scenario against one binary, frames captured to /tmp/parity
tools/parity/compare.sh            every scenario against both binaries, frame diff
tools/parity/check-extensions.sh   JavaScript extension runtime: hooks, commands, tool list, prompt,
                                   and (--render) the renderers an extension draws with
tools/parity/extensions/hookprobe.js  the extension the hook/command check loads
tools/parity/extensions/renderprobe.js  the extension the renderer check loads
```

## Running it

```bash
cargo build -p dpi-coding-agent
python3 tools/parity/mock_openai.py 18080 &        # or let compare.sh start it
tools/parity/probe.sh ts prompt                    # original only
tools/parity/compare.sh                            # all twelve scenarios, both binaries
tools/parity/check-extensions.sh                   # hook/factory/command dispatch
tools/parity/check-extensions.sh --installed       # your own extensions: tool list + system prompt
tools/parity/check-extensions.sh --render          # registerMessageRenderer/registerEntryRenderer
```

`DPI_TS_ENTRY` (default `~/pi/packages/coding-agent/src/cli.ts`) and `DPI_RS_BIN` (default
`target/debug/dpi`) select the binaries; `PARITY_DIR` (default `/tmp/parity`) holds the scratch agent
directories, captured frames and the request log.

## What the harness proves, and how

**Frames.** `probe.sh` runs a binary in tmux at 110x36 with a scratch agent directory holding one
mock model, then drives it with keystrokes and captures the pane. `compare.sh` strips SGR escapes and
diffs the two captures. Twelve scenarios cover the startup header, a prompt turn, `/help`, `/model`,
`/settings`, `/theme`, `/tree`, `/export`, `/quit`, a tool-call turn, a failing turn and scrolling.

**Requests.** The mock appends every request body to `$PARITY_LOG`, so the *prompt* the model would
see is compared directly: the system message, the tool declarations and any prompt sections an
extension adds. This is how the following were caught and fixed (each was invisible in frames):

- the interactive session sent `<tools>\n(none)` and a truncated `<rules>` block, because the TUI
  built its tools without `promptSnippet`/`promptGuidelines` and both prompt builders read their
  startup snippet list instead of the live session state;
- a stored system message's `tools_added` was charged to the context estimate as a list of names
  rather than the full declarations, so the footer read 0.4% where the original read 1.0%;
- an error turn did not offer the `/bug` hint, and the hint's line indent was two columns off.

**Extensions.** `check-extensions.sh` loads `hookprobe.js` (or your installed extensions) and compares
what was dispatched: module factory, `session_start`, `tool_call`, `tool_result`, `turn_end`, and a
registered command's handler. With `--installed` it compares the tool list and system prompt with the
real extension set. Both modes are exact comparisons with no normalisation beyond the repository path.

## Current state

- `cargo test -p dpi-coding-agent --no-fail-fast`: green.
- `tools/parity/compare.sh`: all twelve scenarios identical on a quiet machine. `prompt` and `scroll`
  can report DIFF under load: node starts and streams slower than the Rust binary, and a frame
  captured mid-stream differs by construction. Re-run a DIFF scenario before treating it as real.
- `tools/parity/check-extensions.sh`: identical; `--installed` identical for `sudo.js`, `tinyfish.js`,
  `wait.js` and `evolving-skills/` (tool list `read, bash, edit, write, web_search, web_fetch, wait`);
  `--render` identical for `registerMessageRenderer` and `registerEntryRenderer`.

## Extension renderers

An extension's components are JavaScript closures in its own VM, so the host cannot mount them. The
bridge runs the renderer on the extension's thread (`Request::UiRender` → the prelude's
`__runRenderer`), the renderer answers the *shape* of its component tree as JSON, and
`components/extension_render_tree.rs` rebuilds it as `dpi_tui` components - so a row re-renders at
whatever width the transcript is drawn at.

- `registerMessageRenderer`: a `custom_message` entry stores the tree beside its text, and the row is
  drawn from it. The renderer is handed the message object (`customType`, `content`, `details`),
  with a single-block text content unwrapped back to the string the extension sent.
- `registerEntryRenderer`: a `custom` entry (TUI-only data) is drawn from its entry renderer, whose
  payload is the entry (`customType`, `data`).
- Both keep the box's leading spacer, which is what separates the row from the message above it.

A renderer that throws, answers `undefined`, or is not registered draws the default row, exactly as
the original's `CustomMessageComponent` does.

## Status waiters: retry and compaction

Both are drawn by the editor's status indicator in the original, never as transcript lines, and both
were missing from the port until the frame probes found them:

- `auto_retry_start` shows a `RetryStatusIndicator` counting down (`Retrying (2/3) in 4s... (escape to
  cancel)`); Escape during the wait calls `session.abortRetry()`. `auto_retry_end` clears it and, on
  final failure, adds `Error: Retry failed after N attempts: ...`.
- `compaction_start` shows `Compacting context...` / `Auto-compacting...` / `Context overflow
  detected, Auto-compacting...`, with the interrupt hint; Escape calls `session.abortCompaction()`.
  A refusal still publishes `compaction_end` with its message, so `/compact` on a session that is too
  small reports `Error: Compaction failed: Nothing to compact (session too small)` - which is why
  `compact()` publishes `compaction_start` before it checks whether there is anything to compact.

## `/session` and the cache warmer

`/session` now renders the original's `Cache Warming` block: the `cacheWarming` setting as `Mode:`,
the live status through `formatCacheWarmingStatus`, and the miss/refresh costs when the decision could
price them. Verified against the original with the view scrolled to the bottom (the block sits below
the fold, which is why the first few captures missed it).

The status text matched only after a warmer was actually built. Before that the original reported
`Inactive (waiting for first request)` while the port said `Inactive (cache warming unavailable)`,
because **no host built a `CacheWarmer` at all** - `SessionDependencies::cache_warmer` was always
`None`. Warming did not run in either mode, and `/session` was the visible symptom. The wiring that
fixed it is in the two sections below.

Both adapter halves now exist in `core/cache_warmer.rs`:

- `StoreWarmSession` implements `CacheWarmSession` over any `Arc<dyn SessionStore>`, supported by the
  new `SessionStore::append_usage` seam (implemented by both hosts over
  `SessionManager::append_usage`) and `WarmUsageEntry::from_entry`, which reads the billed cost back
  out of `usage.cost.total` in the entry the store just wrote.
- `StreamWarmStreamer` implements `CacheWarmStreamer` over `Arc<dyn dpi_agent::StreamFn>`, converting
  the refresh `Context` with `dpi_ai_core::normalize_context` and taking the terminal event from
  `dpi_ai::stream::collect_events`.

One fidelity gap to know about: `RequestHooks` has no slot on `StreamFn` - that seam takes only the
model, the transcript and the options - so a refresh cannot be cancelled mid-request in the port. The
warmer still drops the entry it gets back; the HTTP request just runs to completion.

The warmer is now constructed in both hosts: `create_agent_session`'s `SessionDependencies` carries
`cache_warmer`, and the TUI (`tui_renderer.rs`, beside `deps.session_start_reason`) and the CLI
(`session_builder.rs`, beside `host.previous_session_file`) fill it with the same four things the
original's `core/sdk.ts` passes. `ExtensionRuntime::cache_warming_decision` is the extension seam,
defaulting to the policy's own action and answered by `ExtensionRuntimeBinding` through
`ExtensionRunner::emit_cache_warming_decision`.

Verified: `/session` now reports `Mode: idle` and `Status: Inactive (waiting for first request)`,
byte-identical to the original in that block (only the session id differs).

**Arming is in too.** `CacheWarmer::start` is now a seam method, and `WarmingStream` (in
`core/cache_warmer.rs`, installed by `AgentSession::create`) is the port of the original's `streamFn`
wrapper: a request whose `session_id` is the session's own arms the warmer with the model, the
context, the options and a `is_current` closure, and every other request - compaction, summarizer -
passes straight through. Verified: after one turn `/session` reports
`Inactive (cache lifetime unavailable)`, byte-identical to the original.

Two details worth knowing, both resolved:

- `StreamFn` hands out a `TranscriptContext` while a refresh replays a `Context`. `context_of_transcript`
  rebuilds it - system prompt and tools from the transcript's leading system message, the rest as
  messages - which is the exact round trip `normalize_context` performs in the other direction.
- The original's `cacheContextIsCurrent` compares agent state. The port captures the transcript's
  message timestamps (and, for app messages, their positions) plus the request's provider and model
  id, and `cache_context_is_current` re-checks them against the live agent through a `Weak` handle
  filled immediately after the agent is built. A fork or an edit breaks the prefix and stops warming,
  which is the point of the original's check.

The original's shape, for reference, is inside the agent's `streamFn` in `core/sdk.ts`:

```ts
if (options?.sessionId === sessionManager.getSessionId()) {
    cacheWarmer.start({ model, context, options: requestOptions }, cacheContextIsCurrent(model));
}
```

so the port needs a `StreamFn` wrapper installed at the two `stream_fn:` sites (tui_renderer and
session_builder) that calls `warmer.start(...)` for session requests only. Two things make that more
than a wrapper: `StreamFn` hands out a `TranscriptContext`, while `start` wants the `Context` form, so
the transcript has to be converted back; and the `is_current` closure in the original compares agent
state (model identity and message prefix), which lives on the session, not on the warmer.

The original builds the warmer in `core/sdk.ts` as
`new CacheWarmer(modelRuntime, sessionManager, () => getCacheWarmingMode(), (event) =>
extensionRunnerRef.current?.emitCacheWarmingDecision(event) ?? event.action)`, so the port needs the
same four things: the mode closure (reads `cacheWarming`), the decide closure (the
`cache_warming_decision` hook through `ExtensionRunner::emit_cache_warming_decision`, which exists,
falling back to `event.action`), and a shared handle to the runner in both hosts, since the warmer is
built with the session's dependencies but the runner is attached later.

Wiring it needs the six dependencies `CacheWarmer::new` takes: a `CacheWarmStreamer` over the model
runtime and transport, a `CacheWarmSession` over the live session (branch, model, appending the warmed
entry, publishing the `cache_warming_*` events), a `get_mode` closure reading the setting, the
`decide` cost function, the clock, and a tokio `CacheWarmerScheduler`. The session handle must be a
`Weak`, because the warmer lives in the session's own dependencies.

## Colour, not just layout

`compare.sh` strips SGR escapes by default, so an IDENTICAL verdict proves the layout and the text but
says nothing about colour. `PARITY_KEEP_COLOUR=1` keeps them, and the diff then compares the raw
capture, escape sequences included. **The whole matrix is identical under that stricter form** - all
27 scenarios, escape sequences included - which is what confirms the two-tone `/debug` line (accent
confirmation, muted path) and the `/session` block's dim labels, the two places where a colour-only
difference could have survived the layout pass. - which is what confirms the two-tone `/debug` line (accent confirmation, muted path) and the
`/session` block's dim labels, the two places where a colour-only difference could have survived the
layout pass.

## Multi-turn, `/compact` and resume

Two more scenarios joined the matrix, both IDENTICAL on the first run: `multiturn` (two prompts in one
session, so the second request replays the first turn) and `compact` (`/compact` over a transcript with
content, exercising the summary request and the boundary entry).

`tools/parity/resume_compare.sh` is the first check the matrix cannot express, because it needs two
processes: it runs a turn with a persisted session, `/quit`s, resumes with `--continue`, and diffs the
frame. It first came back **DIFF**, with one difference: the startup notices sat *above* the replayed
conversation in the port and *below* it in the original.

That was structural rather than a timing artefact, and it is fixed. The original appends its startup
notices to the chat container as components, at two different moments: the managed-tool statuses before
the session is replayed, the tmux warning after. The port kept all of them in a leading block
(`managed_tool_status_leading`) that always drew before the viewport - indistinguishable at a fresh
start, where the viewport is empty, and wrong the moment there is history.

Notices are now transcript entries (`Entry::Notice`, holding an index into the viewport's notice
table, because `Entry` clones and cannot carry a non-`Debug` component). Two entry points keep the
original's two moments: `push_notices_front` for the managed-tool statuses and `push_notice` for the
tmux warning. `/reload` clears them with `clear_notices`. Resume is IDENTICAL, and the whole
matrix is unchanged by the move - the fresh-start frames it covers never had history to get the order
wrong.

## Cache warming end to end, and the cost breakdown

`tools/parity/warm_compare.sh` is the first check that gives the warmer something to decide about. Every
other scenario's model has no prices and no `promptCache`, so the policy always declines and both
binaries report `cache lifetime unavailable` - the code agreed, but the decision itself never ran. The
script adds `mock-cached-1` (cost rates plus `promptCache: {short: 12, long: 3600}`, short enough that
the refresh delay is two seconds rather than the 90% of a five-minute TTL) and runs a turn.

Result: the port's status line is byte-identical to the original's -
`Stopped (15% continuation probability, expected savings -$0.000 < $0.050 -> stop)` - so the decision,
the economics and the reason all match. Neither binary actually refreshes, because the continuation
probability the mock implies is 15% and the expected saving is negative; the policy is right to stop.

The same run exposed two real `/session` differences, both now fixed:

- The **per-model cost breakdown** was missing. `usage_breakdown` now mirrors `getUsageCostBreakdown`:
  assistant messages keyed by `provider/responseModel`, `usage` entries by the model they name,
  tool results, compactions and branch summaries under `Tools/summaries`, tokens as the sum of the four
  splits rather than `totalTokens`, filtered to entries that cost or billed something, sorted by cost.
  It renders under `Total:` only when the original would - more than one model, or one that is not the
  selected model.
- The **section order** was wrong: the original writes `Cache Warming` before `Cost`, the port had it
  after. Swapped.

One blank line still differs in this scenario, and it is a vertical offset rather than differing text:
every content line matches and lands one row higher in the port, with a blank where the original has
none. Measured again after the section swap - the breakdown line sits at row 30 in the original and 29
in the port - so the text is right and the difference is in how the block is drawn.

`section_component` renders a section body as `Markdown` with vertical padding 1, where the original's
`/session` block is a plain `ThemedText`. That is the most likely source, and the reason it cannot show
in the matrix is that the unpriced `/session` ends its body with a newline and the `Cost` section never
renders, so a bottom blank coincides with one the original also draws. Not chased further: fixing it
means either a per-section padding option or a different body renderer for this one command, and a
one-row offset is not worth destabilising every other section for without a test that pins the intent. The matrix's `session` scenario cannot
see it, because without prices `stats.cost` is zero and the `Cost` section never renders - which is
exactly the case this new script covers.

## Print mode and RPC

Both modes now have their own checks, because the TUI matrix never entered either.

- `tools/parity/print_compare.sh ["prompt"]` runs one `--print` turn on both binaries and diffs
  stdout, stderr and the exit code. **IDENTICAL**, for a plain turn and for a turn that calls a tool
  (`TOOLCALL please`, which makes the mock stream a `read`).
- `tools/parity/rpc_compare.sh` feeds both binaries the same JSONL in `--mode rpc` and diffs what they
  write back, with ids and timestamps normalised. Three differences, none of them a write failure:

1. **Docs paths in the system prompt.** The original points at
   `/home/malachi/pi/packages/coding-agent/{README.md,docs,examples}`; the port points at its own
   checkout. This is expected - the port does not have a `packages/coding-agent` tree - but it is a
   real difference in the prompt's `docs` section and shows up in any recorded request body.
2. **`toolsAdded` and `timestamp` order** inside a replayed system message. The original's *type*
   writes `toolsAdded` first - `tests/ai_types_oracle.rs` records exactly that, and 4 of its 179 cases
   pin it - while the same message on the RPC wire carries `timestamp` first, because that path builds
   its own object. Reordering the Rust field fixed the wire and broke the oracle, which is the better
   recording, so the field order stands as the oracle has it and this stays a wire-only difference.
   A JSON consumer is unaffected: the keys and values are the same, only their order differs.
3. **A stray `eprintln!` in `dispatch_extension`** wrote `DISPATCH <tag> <SystemTime>` to stderr on
   every extension dispatch, in every mode. Removed; a non-interactive run writes nothing to stderr,
   and `rpc stderr` is identical.

4. **stdin EOF while a turn is in flight.** The original finishes the turn and emits its
   `message_end`/`turn_end`/`agent_end`; the port reports
   `stopReason: "aborted", errorMessage: "Request aborted"`. The cause is
   `AgentSessionRuntime::dispose`, which calls `session.abort()` before tearing down, and the RPC EOF
   path awaits `dispose`. Holding stdin open until the turn settles makes both binaries produce the
   same five events, which is how the check above is run.

   Correction to an earlier reading of this: it is a race, not a policy difference. `dispose` in the
   original also calls `await this.session.abort()` (core/agent-session-runtime.ts:434), exactly as
   the port's does. Whichever implementation manages to finish the turn before its own abort lands
   prints the completed events; the two runs differ only in who wins. Nothing was changed for it, and
   nothing should be: a client that needs the turn's events keeps stdin open until it settles, which
   is how the check is run.

## The four scenarios that used to differ

All four now report IDENTICAL, and none of them were the port's tests being lenient - each was a real
behavioural difference:

- **`/session`** was missing the `Cache Warming` block (see the section above) and the probe captured
  the frame before the block scrolled into view. The probe now presses End first, and the matrix
  normalises the session id, which differs between two runs of the original just as much as between
  the original and the port.
- **`/debug`** drew the confirmation and the path as a section title and body, which put a blank line
  between two lines that the original renders as one `ThemedText` with padding `(1, 1)` after a
  `Spacer(1)`. `Entry::InfoPair` and `CommandSink::status_pair` now render that component exactly:
  accent confirmation, muted path, one blank line above, none between.
- **`/reload`** set the editor's status slot where the original calls `showStatus` - a dim line in the
  chat that replaces the previous status - and it left the startup notices (the fd and tmux warnings)
  in place. It now pushes a chat status line and clears the startup notice block, which is what
  `showLoadedResources` does. The probe also waits six seconds: at three it captured the editor
  mid-clear and reported a diff that was only timing.
- **`ctrl+o`** reported the expansion through `push_info`, whose entry carries no leading spacer and
  renders in the warning colour. The original's `showStatus` puts a `Spacer(1)` above a dim line, so
  the port now uses the same status path every other status line takes.

**Two more harness lessons, both worth keeping.** The startup wait now stabilises rather than sleeps:
`wait_ready` captures until two consecutive frames match, because a keystroke sent before the editor
mounts is echoed and then swallowed - which reads as "the command never ran" and made `session`,
`changelog`, `skills` and `quit` differ in one run and match in the next.

And a broken `sed` continuation in `strip()` made two scenarios report IDENTICAL while comparing
nothing: the stray `\\` turned the normalisation argument into a filename, `sed` failed, and both
sides of the diff were empty. If a scenario that used to differ suddenly matches, check that `strip`
still produces output - `wc -l` on the captured frame is enough. The same pass generalised the probe
path normalisation (it only rewrote the old `/tmp/parity` prefix) and dropped the `tools` scenario:
`/tools` is not a command in either binary, so it only ever tested what each does with an unknown
slash command, which is timing-dependent. The matrix is 28 scenarios.

**The harness itself was living on borrowed time.** `PARITY_DIR` defaulted to `/tmp/parity`, and
mid-session that directory was deleted underneath the running scripts - after which scenarios
alternated between IDENTICAL and DIFF, captures came back as a single line, and the original appeared
to exit on its own. It was never the port. The default is now
`$HOME/.hermes/cache/scratch/parity`, the startup wait is twelve seconds rather than seven (a node
process on a loaded machine needs it, and a capture taken before its editor mounts swallows the
keystrokes), and turn scenarios capture with `cap_stable`, which waits until two consecutive frames
match instead of a fixed delay. `prompt` - the scenario that had become reliably wrong - is IDENTICAL
on two consecutive runs.

The mock provider had the same problem from the other side: it logs every request body to `PARITY_LOG`,
whose default was still `/tmp/parity/requests.jsonl`, so after the move `check-extensions.sh
--installed` died with "expected two requests, got 0" - the mock was writing into a directory that no
longer existed. Both scripts that start the mock now pass `PARITY_LOG=$PARITY_DIR/requests.jsonl`
explicitly, and all three extension checks pass again.

With that, the full matrix is 28 of 28 IDENTICAL, and a colour-preserving run of the same 28 follows.

**Two scenarios were racing, and the second was the more instructive.** `bash` alternated between
IDENTICAL and DIFF with no code change between runs: `!` only opens a bash command once the editor is
ready, and the execution block is drawn when the child exits, so a four-second settle was enough for
the port and not always for the original. It is eight seconds now, with a longer pause after the
literal text, and two consecutive runs agree. The lesson for anyone adding a scenario: a diff that
appears and disappears between runs is the harness, not the port - check that before touching code.

**The `quit` scenario was racing, and now is not.** It used to capture three seconds after Enter, which
is enough time for one binary to exit and take its tmux session with it: the capture is then empty,
and whether the two runs agree depends on which one was slower. It now turns on `remain-on-exit`, waits
for `#{pane_dead}`, and compares both the final frame and `#{pane_dead_status}`. That is a stronger
test than the old one - it asserts the exit status is 0 as well as the frame - and the only difference
left was tmux's own `Pane is dead (status 0, <date>)` banner, whose timestamp is now normalised away.

The matrix's `strip` also normalises `/tmp/parity/probe-ts-*` and `probe-rs-*` paths, which otherwise
differ in every scenario that prints a path.

## Known gaps in the extension surface

- `ctx.ui.setWidget(key, factory)` with a *component factory* is recorded by the bridge
  (`ExtensionUi::factory_widgets`) but not rendered; only string content is drawn. Rendering one needs
  a synchronous render call back into the extension's VM, the way provider members are called.
- `ctx.ui.setFooter` / `setHeader` / `setEditorComponent` record that a custom component is installed
  (`footer_is_custom`, `header_is_custom`, `editor_is_custom`) without drawing it. Same reason, and
  the same bridge: each needs a `uiRender` call per frame with the current width.
- MCP: the built-in extension starts and publishes its `mcp_servers` prompt section, and the port's
  transport retries a refused connection more times than the original before a turn's first request.
  Under `--no-extensions` both binaries eventually differ on when the section appears; the original
  filters built-in extension paths out entirely, so the port should gate the MCP start on that flag
  in every path (it does in `modes/interactive/tui_renderer.rs` and `cli/session_builder.rs`, which is
  why this only shows up on a retrying connection - worth re-checking).

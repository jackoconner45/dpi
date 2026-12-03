# TUI parity: the TypeScript original and the Rust port

`tools/tui_compare.sh` launches both binaries in tmux at a fixed 110x36, drives the same
keystrokes, captures the pane at fixed checkpoints and diffs the frames after normalising the
paths and ids that legitimately differ. This file records what it finds.

Original: `node /home/malachi/pi/packages/coding-agent/src/cli.ts` (v1.6.1, run from source with
Node's type stripping — the repo has no `dist/bundle/cli.js`). Port: `target/debug/dpi`.

## Running it

```sh
cd /home/malachi/rust-pi
cargo build -p dpi-coding-agent
tools/tui_compare.sh                 # every scenario; exit 1 if any frame differs
tools/tui_compare.sh settings tree   # named scenarios
tools/tui_compare.sh --list
```

Frames and diffs land in `/tmp/tui-compare` (`OUT=...` overrides): `<scenario>.<step>.txt` is the
raw pane, `.norm` the normalised copy, `diff-<scenario>.<step>.txt` the unified diff, `.snapshot` a
frame kept for the record but not diffed.

Each binary runs in its own agent directory (`DPI_CODING_AGENT_DIR`), with no extensions, skills,
MCP servers, prompt templates or context files, against a mock OpenAI-compatible provider embedded
in the script (`--offline` keeps the startup network checks out of the picture). The mock streams
SSE; `TOOLCALL` produces a `read` tool call, `BOOM` an HTTP 402, `SLOW` a response long enough to
interrupt mid-stream, anything else `MOCK_REPLY: <prompt>`. A pane is driven only once its frame
has settled and the asynchronous tmux extended-keys warning has landed, so the comparison does not
race the startup notices, and a scenario's frames from an earlier run are deleted first.

Two scenarios load an extension: `extcmd` and `extpalette` are the only two that keep
`--no-extensions`, and their agent directory gets a probe extension (`write_probe_extension` in the
script) registering `/zzprobe`, whose handler reports through `ctx.ui.notify` and injects a
`custom_message`.

## Results

| # | Scenario | Result | Reproduce |
|---|----------|--------|-----------|
| 1 | Startup banner and status dock | **PASS** | `tools/tui_compare.sh startup` |
| 2 | Typing and sending a prompt | **PASS** | `tools/tui_compare.sh prompt` |
| 3 | `/help` (not a command in 1.6.1: passes through to the model in both) | **PASS** | `tools/tui_compare.sh help` |
| 4 | `/model` selector | **PASS** | `tools/tui_compare.sh model` |
| 5 | `/settings` | **PASS** | `tools/tui_compare.sh settings` |
| 6 | `/theme` (not a command in 1.6.1; colours compared with `--use-theme light` and the escape stream) | **PASS** | `tools/tui_compare.sh theme` |
| 7 | `/tree` selector | **PASS** | `tools/tui_compare.sh tree` |
| 8 | `/export` (in-memory session error row) | **PASS** | `tools/tui_compare.sh export` |
| 9 | `/quit` (what the terminal holds afterwards) | **PASS** | `tools/tui_compare.sh quit` |
| 10 | Tool call row (`read`) | **PASS** | `tools/tui_compare.sh tool` |
| 11 | Error row (402 from the provider) | **PASS** | `tools/tui_compare.sh error` |
| 12 | Escape interrupt mid-stream (the binding the header advertises) | **PASS** | `tools/tui_compare.sh cancel` |
| 13 | Ctrl+C while streaming, and Ctrl+C on a draft (clear, not cancel) | **PASS** | `tools/tui_compare.sh ctrl-c` |
| 14 | PageUp / PageDown / End scroll | **PASS** | `tools/tui_compare.sh scroll` |
| 15 | Extension command dispatch (`/zzprobe` runs the handler) | **PASS** | `tools/tui_compare.sh extcmd` |
| 16 | Palette listing of a registered extension command | **PASS** | `tools/tui_compare.sh extpalette` |
| 17 | Extension factory widget above and below the editor | **PASS** | `tools/tui_compare.sh extwidget` |
| 18 | Extension handler failure row with its stack | **PASS** | `tools/tui_compare.sh exterror` |

Eighteen pass, none differ.

Three of the eighteen load an extension: `extcmd` and `extpalette` (a probe registering `/zzprobe`),
`extwidget` (a probe registering one widget above the editor and one below) and `exterror` (a probe
whose handler throws on `agent_start`).

### The factory-widget bridge

An extension's widget is a `Component` the original holds in its own realm and renders directly. Here
it lives in the extension's QuickJS heap, so `ctx.ui.setWidget(key, (tui, theme) => component)` is
registered as a `kind: "widget"` renderer and the `widgetFactory/<key>` row carries its options
(the placement). `components/extension_widget.rs` asks `ExtensionRuntimeBinding::render_extension`
for the tree on every draw and converts it with `extension_render_tree`, which is the same path a
message renderer takes. A factory that throws, or answers nothing, draws zero rows, so it can never
take space from the composer. The original caps a widget's height for the array form only; that is
where the cap is applied.

### The `(sub)` status segment

The footer's cost segment appears when the session's provider is authenticated with a subscription:
OAuth plus the provider's `auth.oauth.isSubscription`, with `kimi-coding` kept as the original's
exception. The port reaches that through `ModelCatalog::is_using_subscription`.

### A handler failure's stack

`showExtensionError` draws the message row and then the handler's stack, dim and indented, with no
blank line between them. The row text is byte-identical; the stack body is compared structurally
rather than byte-for-byte because the frame names differ by engine — QuickJS reports `eval_script`
where Node reports a source file.

Two naming notes. `/help` and `/theme` are **not** builtin commands in 1.6.1 (`core/slash-commands.ts`
has neither), so both binaries send them to the model; the frames are identical and the help
affordance that exists is `ctrl+o` plus the hotkey footer, which the startup frame covers. The
theme is therefore exercised the way the UI selects one — at startup, `--use-theme light`,
comparing the escape stream cell by cell. Likewise `ctrl+c` mid-stream does nothing in either
binary: the header's `ctrl+c/ctrl+d clear/exit` is an input action, not a cancel (scenario 13
checks that both clear a draft identically). The scenario that matters for cancelling is `escape`,
scenario 12.

## What the extension scenarios prove

`/zzprobe hi`, submitted as text, must run the probe's handler:

```
 Warning: tmux extended-keys is off. ...

 ZZPROBE-HANDLER-RAN args=[hi]


 [zzprobe]

 ZZPROBE-CUSTOM-MESSAGE
```

The notify line is `ctx.ui.notify(.., "info")` (under a blank line, one column of padding, dim);
the `[zzprobe]` block is `dpi.sendMessage({ display: true })`, drawn as `CustomMessageComponent`
does. Neither pane contains `MOCK_REPLY: /zzprobe`, and `/tmp/tui-compare/requests.jsonl` holds no
request mentioning `zzprobe` — the command never reached the model. Typing `/zzpro` instead shows
the palette row:

```
→ zzprobe     [u] Probe command registered by a test extension.
```

`[u]` is `getAutocompleteSourceTag`'s scope tag (`npm:` and git sources spell the package out after
it), and the row sits after the built-ins and the prompt templates, before the skills.

## Normalisation the harness applies

`normalise()` rewrites the agent directory, the working directory, session ids, elapsed-time
suffixes and the V8 version, and additionally:

* collapses a run of the mock's ` streaming` words to ` streaming <STREAM>`. How many chunks
  reached the transcript before the interrupt is a race between the SSE writes and the keystroke;
  it differs run to run even for the same binary.
* deletes the partial ` MOCK_REPLY: SLOW please …` line outright. In `cancel` the original sometimes
  aborts before the first chunk and sometimes after three; the scenario asserts that the interrupt
  ends the run and leaves ` Operation aborted`, not how much text had arrived. (Both binaries do
  keep the partial text when chunks arrived; the frames differ only in the count.)

## Divergences fixed in this work

Each was a real frame difference at some point; the entry records the cause and the fix.

### 1. `/settings` panicked: `RefCell already mutably borrowed`

`if let Some(selector) = state.borrow_mut().pending_selector.take()` held the `RefMut` for the whole
body, so `open_selector`'s own `state.borrow()` panicked. Fixed by taking the selector into a local
first (`let pending = state.borrow_mut().pending_selector.take();`), which is the shape the loop
uses today. `tui_renderer.rs`.

### 2. `/export`'s error row was indented three cells with no spacer

Command failures reached `push_info` (a status line) while the original's `showError` adds
`Spacer(1)` then a one-space error line. Fixed by giving the entry its own variant —
`Entry::Error`, with `push_error` and the `Update::Refused`/`LineKind::Error`/`SinkSender::error`
sites using it — plus a `Entry::Warning` for `showWarning`'s shape. `chat_viewport.rs`,
`tui_renderer.rs`.

### 3. Tool call row: one blank line too many before the reply

`FnLinesComponent::render` kept a single whitespace-only line that the original's `Text.render`
drops. Fixed there.

### 4. `/quit` left the composer instead of the transcript

The fullscreen layout root now swaps to the regular document on stop
(`State::document_mount_children` plus the trailing spacer), so the alt-screen exit reprints the
whole transcript. Frame matches (`quit` PASS); the footer keeps the pre-quit figure.

### 5. Escape mid-stream did not interrupt the response

The session flag was set but the live request kept running, and the row printed `   aborted` with a
three-space indent. Fixed by `core/agent_session/abort_stream.rs`: an `AbortableStream` wraps the
host `StreamFn`, each request installs a `CancelToken` in `SessionCore.stream_in_flight`, and
`abort()` cancels it. `chat_viewport` maps `stop_reason == Aborted` to ` Operation aborted` and no
longer pushes the stray `aborted` info line. The frame matches once the streaming-chunk count is
normalised (see above).

### 6. Extension slash commands were sent to the model

Typing `/zzprobe` produced `MOCK_REPLY: /zzprobe`: the command table held `zzprobe:1`/`zzprobe:2`
and nothing named `zzprobe`. Cause: `ExtensionRuntimeBinding::with_runner_locked{,_async}` replayed
every command on `runner.bridge()` onto the binding's bridge, and in the interactive host the two
are the same `HostBridge` (it is the one `load_paths` builds), so every registration was copied onto
itself. `resolveRegisteredCommands` then suffixed the duplicates and the session's
`command("zzprobe")` lookup found nothing, so `prompt()` fell through to a normal run.

Fixed in `core/extensions/runtime_binding.rs` (`replay_commands` skips a `(owner, name)` the host
already answers) and in the interactive host:

* `completion_provider` (`tui_renderer.rs`) adds `extensions.commands()` to the palette after the
  built-ins and templates and before the skills, filtered against the built-in names, with
  `prefix_autocomplete_description`'s `[u]`/`[p]`/`[t]` tag. That is `createBaseAutocompleteProvider`
  in `interactive-mode.ts`.
* The dispatch needed no new branch: the original's submit handler does not know extension commands
  either — it forwards the line to `prompt()`, which tries `_tryExecuteExtensionCommand` before
  anything else. The port's `SessionCore::prompt` already did that; it just never found the command.
* The handler's output now renders: `ctx.ui.notify` becomes a `showStatus`/`showWarning`/`showError`
  line (`Entry::ExtensionStatus`/`Warning`/`Error`), and `dpi.sendMessage({ display: true })` is drawn
  from the store on `entry_appended` as `[customType]` + body (`Entry::CustomMessage`). Before this,
  a notification collapsed into a plain `Info` line with no spacer and an injected message was
  invisible.

### 7. `session_start` was emitted once, not per session

The original emits it from `bindExtensions` for every session with a reason (`startup`, then
`new`/`resume`/`fork`) and the previous file. The port passed `Startup` for every rebuild and only
dispatched the event at process start, so after `/new` an extension's `session_start` never ran
against the session the user was in. Fixed by threading the `RuntimeTarget`'s reason and
`previous_session_file` through `assemble`'s `SessionDependencies` and dispatching the event from
`rebind` (`spawn_session_start`). Verified with a probe extension logging the event: both binaries
write `start reason=startup` then `start reason=new` after `/new`.

### 8. `/mcp` did not resolve in the interactive host

`assemble` started the MCP extension but never attached it to the runner, so its command and its
events went nowhere. One line — `attach_mcp_extension(&extensions, mcp)`, guarded by `--no-mcp` /
`--no-extensions` as in `cli/session_builder.rs` — plus the `mcp_servers` section in
`HostPrompt::options` (`prompt_servers_section()`), because the interactive prompt builder is built
before the extension exists and reads the published handle per render.

### 9. The startup `[Extensions]` block

Kept. Checked against the original at 110x36 with the same agent directory holding one extension:
both print `[Extensions]` followed by the file names, in the same place. The block is absent from
the harness frames only because those scenarios load no extensions.

## Harness artifacts fixed while bringing it up

The first runs reported differences that were the harness's, not the port's. For the record:

* `send()` forwarded the tmux target as a keystroke — `send "$SESSION" Enter` typed
  `cmp-prompt-ts` into the editor before pressing Enter. `send` now shifts the target off.
* Frames were captured as soon as the footer painted, which raced the asynchronous tmux
  extended-keys warning: it lands after the first prompt in the original and before it in the
  port, so `prompt`, `help`, `scroll`, `theme` and `export` diffed on notice ordering only. The
  harness now waits for the frame to stay unchanged for 0.8s before driving, waits for the warning
  line itself, and re-checks after each reply.
* Keystrokes typed before the app had entered raw mode were dropped by the original (its editor
  stayed empty). `type_text` now proves the text reached the editor and retries.
* A blank reference frame would have passed vacuously; `compare` flags `ts-empty`.
* A scenario's frames from an earlier run were still on disk and got compared (`cancel` reported a
  stale `streaming` checkpoint); `run_one` deletes them first.
* Mid-stream frames carry the spinner phase and however many chunks arrived in that tick
  (`⠇` vs `⠏`, one word vs two), so they are kept as `.snapshot` and not diffed.

## Not covered here

* Mouse, selection/copy, image (Kitty/iTerm2) rendering, narrow terminals, resize mid-frame.
* Settings reached only through `/settings` rows below the fold.
* Extension install/uninstall prompts; those need the user's npm tree.
* A `/resume` and `/fork` frame: `session_start` re-emission for both is covered by the probe log,
  not by a tmux scenario, because both need a second session file to resume from.

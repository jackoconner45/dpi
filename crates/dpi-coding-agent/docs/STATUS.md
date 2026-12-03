# Coding-agent port: status
> **Measured note (2026-12-03).** This page records the port as it stood when each slice landed.
> Current numbers, from a full run: `cargo test -p dpi-coding-agent` 1,857 passed / 0 failed;
> `cargo test --workspace` 195 binaries / 4,141 passed / 0 failed; `tools/parity/compare.sh`
> 36/36 scenarios identical; `tools/parity/verify-all.sh` PASS 10 / FAIL 0. The authoritative list
> is [../../../docs/WORKLIST.md](../../../docs/WORKLIST.md).

## Verified baseline (2026-12-01)

Measured live against `/home/malachi/dpi`, not read from older notes:

- `cargo test -p dpi-coding-agent`: green (1,857 tests across 68 binaries).
- `dpi --help`, every subcommand help (`install`, `remove`, `update`, `list`, `config`, `auth`, `mcp`)
  and `dpi list`: byte-identical.
- `tools/parity/print_compare.sh`: identical stdout/stderr/exit.
- `tools/parity/compare.sh`: 36/36 TUI scenarios identical (the `prompt` scenario races under load;
  re-run alone it is identical).
- `tools/parity/check-extensions.sh`, `--installed`, `--render`: identical, including the user's own
  compiled `sudo.js`, `tinyfish.js`, `wait.js` and `evolving-skills/`.
- `tools/parity/check-api-members.sh` (new): identical. It exercises `dpi.sendUserMessage`,
  `dpi.setModel`, `dpi.unregisterProvider`, `dpi.unregisterVirtualModel`, `ctx.scopedModels` and the
  `ctx.ui` theme/editor members, answering each through `ctx.ui.notify` so the panes can be diffed.
- `tools/parity/rpc_compare.sh`: differs only in the system prompt's docs path (each binary names its
  own checkout) and one key order the ai-types oracle pins.

### Syntax highlighting is real now

`highlight.js` 10.7.3 - the version the original depends on - is vendored under
`assets/highlight.js/` (191 grammars, BSD-3, LICENSE beside them), generated into
`src/utils/highlight_assets.rs` by `tools/gen-highlight-assets.mjs`, and executed in QuickJS by
`src/utils/highlight_engine.rs`. `highlight_code` and the markdown theme's `highlight_code` both run
the library, so read/write/diff rows and markdown code blocks are coloured exactly as the original's
are; a language highlight.js does not know still takes the original's plain `mdCodeBlock` branch.

### `dpi.sendUserMessage` runs a turn in the TUI

It used to spawn the turn on a Tokio handle while the TUI pumped its agent from its own command
channel, so nothing happened. `SessionAccess` now has a prompt sink
(`core/extensions/session_access.rs::set_prompt_sink`) that the interactive mode installs beside its
command channel, and `Command::Prompt` carries `Option<StreamingBehavior>` so a prompt without
`deliverAs` is a plain turn.

### Custom footer and header components are drawn

`ctx.ui.setFooter(factory)` and `ctx.ui.setHeader(factory)` install a real component:
`components/extension_footer.rs` and `components/extension_header.rs` replace the built-in block at
draw time, the prelude memoises the factory's component so its animation and subscriptions survive
across frames (`factoryComponents`), and `__host.footerData` supplies `getGitBranch`
(`git rev-parse --abbrev-ref HEAD` in the session cwd), `getExtensionStatuses` (a `ReadonlyMap` of the
`ctx.ui.setStatus` table) and `onBranchChange`.

Verified with `tools/parity/check-api-members.sh EXT=footerprobe.js` (custom footer installed from
`session_start`, and the `/footerprobe` toggle back to the built-in one) and `EXT=headerprobe.js`
(custom header on the first frame): both **IDENTICAL** to the original. The header keeps the blank
rows above and below it, because the original swaps the child inside `headerContainer`, not the
container.

### Known remaining gaps

- `ctx.ui.setEditorComponent` is recorded (`editorFactory`) and not drawn: a custom editor has to own
  the input path, not just the drawing, so it is the one member of that trio still open.
- `dpi-ai`: Vertex ADC, Anthropic workload identity federation, and codex `session-resources` cleanup
  are still documented gaps.
- `dpi-mcp`'s OAuth modules (`discovery`, `client_settings`, `callback`, `loopback`, `sign_in`,
  `auth_provider`) are ported but not yet verified against a mock authorization server.

## Suite

`cargo test -p dpi-coding-agent`: **1,857 passed, 0 failed, 0 ignored**. Nothing is
ignored for a `#[ignore]` reason any more: the five extension-loader oracle tests that encoded the
original's `.ts` fixtures now run and pass, because TypeScript extensions load (REMAINING 3.7).
`cargo clippy -p dpi-coding-agent -p dpi-ai --all-targets -- -D warnings` is clean, `cargo fmt --check`
is clean.


## Streaming usage: the original's numbers are aliasing, and the port now matches

`--mode json`'s `message_update` events carry usage. The port reported zeros while the original reported
`input: 12, output: 5, totalTokens: 17` on every delta, which looked like the original seeding the prompt
count at stream start. It is not: the original's completions adapter initialises usage to zeros
(`api/openai-completions.ts:326-342`) and only replaces it when a chunk reports usage (`:565-567`,
`parseChunkUsage` `:1530-1577`); the prompt estimate sizes `maxTokens` and never reaches usage
(`simple-options.ts:28`). The `12` is **aliasing** - the provider pushes one mutable `output` object into
every event (`:399`, `:444`), so a consumer that lags the producer reads whatever `output.usage` has
become by then (`agent/src/agent-loop.ts:443-449`). A delayed-usage mock shows both sides reporting zeros
on early deltas and `12/5` on `text_end`; a fast mock makes every delta read `12`.

`dpi-ai-core::stream::AssistantMessageEventStream` now records the provider's latest usage
(`latest_usage()`), and `dpi-agent`'s `message_update` keeps the event's snapshot for content but takes
usage from it - the same producer-state-a-behind-consumer view the original exposes.
`reasoning` and `cost.totalFromProvider` follow from that: they are optional in the original's types and
only appear once a parsed usage exists.

Verified: the two-binary JSON comparison over one print-mode turn reports **no differing events** (18
events, ids/timestamps/repo prefix normalised), where it previously reported 8.

## Export HTML: byte-identical

`--export` used to differ in exactly one way: the order of the `:root` custom properties - the port
emitted them alphabetically, the original in the order its theme object was built. The order now comes
from `theme::SYSTEM_EXPORT_ORDER`, the key order `system-theme.ts` declares its palette in, which is what
the original's block follows; `generate_theme_vars` emits the resolved colours in that order and appends
anything the list does not name (nothing today) in name order so a future token cannot silently vanish.

Verified by exporting the **same session file** with both binaries: `diff` is empty, 4540 lines each.
Before the change the same comparison produced 101-105 lines of moved declarations.

A JSON theme still falls back to name order: its colours come from the file, and the port does not keep
file order. The system theme is the default and what `--export` uses unless one is configured.

## Assets the system prompt names

The prompt tells the model where the harness documents itself: `<package_dir>/README.md`,
`<package_dir>/docs` and `<package_dir>/examples` (`core/system_prompt.rs`, resolved through
`config::{get_readme_path, get_docs_path, get_examples_path}`). The repository shipped only the first two
- `docs/` held this port's own notes and there was no `examples/` at all - so two of the three paths the
prompt advertises did not exist. Both are now present with the original's contents
(`docs/` keeps the port's `COMPLETENESS.md`/`GAPS.md`/`REMAINING.md`/`STATUS.md` alongside the user
documents; `examples/` is the original's 134-file tree). Verified against the original's request: the
docs block is now identical apart from the repository prefix.

Where the Rust port of `packages/coding-agent` (79,258 TypeScript lines, 266 modules) stands, what is
deliberately not ported, and where the next session resumes. The authority for scope is
`../../docs/PACKAGES.md` and the crate doc in `../src/lib.rs`.

## Landed in the port-completion continuation (2026-11-28)

- `modes/json-event.ts`: `to_json_session_event` now projects the session's whole event union, with
  the original's member order. The `coding_agent_modes` oracle drives all 50 recorded events from
  real TypeScript; its two stale generator inputs were corrected and the fixture regenerated.
- `core/extensions/runner.ts`: `ExtensionRunner` with the four reply-merge policies and one-handler
  editing dispatch. Its 43-case oracle is live, and the `reply_from_json`/prelude spellings now match
  the original (`trusted`, `terminate`, boundary, cache warming, user bash, flag defaults).
- `modes/print-mode.ts` and `modes/rpc/{rpc-types,rpc-mode,rpc-client}.ts`: the print and RPC wire
  contracts are live against the fixture's 11 + 38 + 40 + 13 + 3 + 33 recorded cases, and both modes
  are now driven by real hosts over the live session runtime (`modes/print_host.rs`,
  `modes/rpc/host.rs` with `host/transcript.rs` and `host/bash.rs`). `--print`, `--mode json` and
  `--mode rpc` each run a complete turn against a provider and exit with the original's code.
- `core/extensions/runtime_binding`: a live `ExtensionRuntime` over `ExtensionRunner` now discovers
  and loads user `.js` extensions from the two directories and is installed in the interactive
  session; `tests/coding_agent_live_extensions.rs` proves a real handler runs in a prompt.
- The interactive binary now parses CLI args, builds a real `AgentSession` with coding tools and a
  provider transport, and drives a TUI viewport. `tests/coding_agent_interactive.rs` covers a full
  prompt → streamed events → rendered transcript over a scripted transport, plus abort and help.
- `core/model-resolver`, `core/skills`: stale `Reason::Tui` exclusions removed now that the modules
  are ported; the four new mode modules and the runner likewise left `EXCLUDED`.

Verified again after the mode hosts landed: `cargo test -p dpi-coding-agent --no-fail-fast` (all
targets) and `cargo clippy -p dpi-coding-agent --all-targets -- -D warnings` are green with no
`#[allow]` on library code beyond the documented structural ones. Against the local mock
OpenAI-completions endpoint these were run by hand and observed: `--print` prints the assistant text
and exits 0, `--mode json` writes the session header then the event lines, `--mode rpc` answers
`get_state` and streams a `prompt` turn, and the interactive TUI round trip (prompt → streamed reply →
transcript), `!command` bash blocks and `/quit` all work under a pty.

One transport fix landed in `dpi-ai` (`lazy_stream::forward_stream`): a member stream that ends with a
result but pushes no terminal event - a provider with no stream implementation, for instance - now
forwards that message. Before it, the outer stream ended empty and the agent reported "the assistant
message stream ended without a done or error event" instead of the member's own text. The regression
test is `a_member_result_ending_the_stream_is_forwarded`.

Verified: `cargo test -p dpi-coding-agent --no-fail-fast`, `cargo clippy -p dpi-coding-agent
--all-targets -- -D warnings`, `cargo fmt --check` and `tools/verify-oracles.sh` (50 suites) are all
green. A tmux smoke test drove a full round trip against a local mock OpenAI-completions endpoint:
startup, prompt submission, HTTP request, SSE deltas and the rendered assistant text. The
`models.json` `providers` wrapper, inline `apiKey`, `--model` selection and the runtime credential
overlay are all wired; a missing key is reported in the viewport rather than as `MissingStreamFn`.

## Parity measured against the original, not assumed (2026-11-28, later)

The TypeScript CLI can be run from source in this environment (`node --experimental-strip-types
~/pi/packages/coding-agent/src/cli.ts`, after `npm run hydrate-model-data && npm run build:offline`
in `packages/ai`), so the port was diffed against it byte for byte:

- `--version` prints `1.6.1`, the release the port mirrors (`config::MIRRORED_VERSION`); the original
  reads the same number from its `package.json`.
- `--help` is byte-identical (197 lines), and so is `--list-models` against the same `models.json`.
- `--print --model mock/model-1 "hello"` is byte-identical and exits 0 in both.
- A session file written by both contains the same header, model change, thinking change and three
  messages; the differences found were real port bugs, now fixed: the system prompt's Guidelines
  block lost every tool guideline (`CliPrompt::options` passed an empty map, so only the two closing
  rules survived), and the `docs` section resolved against an empty package dir (`/README.md`)
  because a cargo build has no `package.json`; `get_package_dir` now falls back to the repository the
  crate is built from.
- The TUI was compared at 120x40 under a pty by replaying both byte streams through a small screen
  emulator. The startup screen and a full prompt turn match line for line except three things, each
  being fixed: the managed-tool status line (`Warning: fd not found. Offline mode enabled, skipping
  download.`), the footer's context percentage after a turn (the original recomputes it from the
  last usage; the port showed a stale text estimate), and the exit hint (`To resume this session:`
  plus the quoted `dpi --session …` command).
- `fs.readdirSync` in Node returns names sorted byte-wise (libuv scandir), while `std::fs::read_dir`
  returns filesystem order. That single difference reordered the `<available_skills>` block and would
  have reordered prompts, themes and extension discovery too; every site that mirrors a `readdirSync`
  is being switched to the sorted order.

## Extensions wired into the session lifecycle (2026-11-28, after the extension layer landed)

With `core/extensions/{runner,loader,runtime_binding}.rs` and the QuickJS runtime in place, the
lifecycle the port had stubbed now runs through them:

- `AgentSessionRuntime::teardown_current` dispatches `session_shutdown` through the session's own
  extension runtime, before the host's UI teardown and before the session is invalidated - the
  original's step 2 of `teardownCurrent`.
- `switch_session`, `new_session` and `import_session` ask `session_before_switch`, and `fork` asks
  `session_before_fork`, through `has_handlers` + `emit` with `ExtensionReply::Cancel` as the veto, in
  addition to the host's own veto. Handler errors are reported through `report_error`.
- CLI extension flag values reach the services: `args.unknown_flags` (`--flag`, `--flag=value`) is
  passed as `extension_flag_values`, so `apply_extension_flag_values` runs, unregistered names produce
  the original's `Unknown option: --x` diagnostic, and a bare string flag produces `Extension flag
  "--x" requires a value`.

What is still a stub, each named where it lives: `ExtensionRuntimeBinding::registered_tools()` and
`flag_values()` return empty, and its `commands()` handlers answer "cannot be invoked by the scripted
runtime", because the runner hands out resolved commands and tools without the extension that owns
them (`HostBridge::register_command`/`register_tool` and `ResolvedCommand` carry no owner). The engine
already has `JsExtension::call_tool` and `JsExtension::call_command`, so the missing piece is owner
attribution in the runner, not the bridge itself.

## Extension behaviour measured end to end (2026-08-28, same day, against the running original)

Fixture extensions and a request-logging mock (`tools-mock.mjs`, `tool-loop-mock.mjs` in the session
scratch dir) drove these comparisons; every line below is an observed request body, not a reading.

- Extension tools are declared to the model: the original sends `read,bash,edit,write,probetool`, and
  so does the port now. They are deliberately **not** in the system prompt's `<tools>` section - the
  original does not put them there either.
- A tool call runs through the extension: the mock's tool_call for `probetool` produced a second
  request carrying `{"tool_call_id":"call_probe_1","content":"probe-ok"}` in both implementations.
- `input` handlers transform the prompt identically (`"plain words"` -> `"plain words [rewritten]"`).
- `--help` lists registered extension flags on both sides; the flag's own description is shown by the
  original where the port still prints `Registered by <path>` (being fixed).
- `get_commands` over RPC: the port lists the extension command but not the two built-in extension
  commands (`llama`, `mcp`), and it synthesizes the command's `sourceInfo` instead of reporting the
  extension's real path/scope/baseDir.

Fixed since that measurement, each re-verified against the original in the same run:

- Tools declared to the model include the extension's (`read,bash,edit,write,probetool` on both sides),
  and the MCP-style tool call round trip returns the extension's payload on both.
- Tools registered *inside* handlers now reach the request: with handlers on `session_start`,
  `resources_discover` and `before_agent_start`, both implementations send
  `read,bash,edit,write,fromstart,fromdiscover,frombefore`.
- Extension flag values reach `dpi.getFlag`: a string flag shows its default (`[marker=unset]`) and the
  CLI override (`--marker=hello` -> `[marker=hello]`) in the request text on both sides, and a flag
  no extension registered is still the original's `Unknown option` diagnostic.
- `--help`'s extension-flag section is byte-identical, description included.
- An extension command's `sourceInfo` is the real path with `source: "auto"`, `scope: "user"` and its
  `baseDir`, as the original reports.

Still open in this area: the two built-in extension commands (`llama`, `mcp`) are absent from
`get_commands` (port 15, original 17), and `dpi.exec` does not run a process yet - the host function
queues the command and answers the string `"queued"` where the original awaits it and resolves
`{ stdout, stderr, code }`.

## Landed after that, and the suite is green

- Built-in tools run with the session's tool context (`core/tools/session_tool_context.rs`): a slot created
  before the session and bound right after `AgentSession::create`, whose factory gives every built-in
  definition a per-call context. `read` now resizes with the selected model's
  `inputLimits.images.resize` and sets `details.imageUnsupportedByModel` for a text-only model. Measured
  against the original with the same 2400x100 PNG and a 100x100 profile: both produce a 100x4 image with
  the same note text and the same saved `details`; before the change the port used the 2000px fallback
  and no flag. `codemode` and `tool_search` carry the same factory, so codemode's nested calls reach
  the session instead of answering "Tool calls need a session".
- `cargo test -p dpi-coding-agent`: 1,857 passed, 0 failed (the ignored five are the
  extension-loader oracle tests blocked by the TypeScript gap, `docs/REMAINING.md` 3.7).
  `cargo clippy -p dpi-coding-agent --all-targets -- -D warnings` is clean, and `cargo fmt` is applied.

## Landed after that

- The `/` command menu offers every builtin command. `completion_provider` built it from a
  seven-name allow-list, so `/bug`, `/share`, `/settings`, `/export`, `/compact`, `/resume`, `/login`
  and the rest were missing from the menu - and because the menu filters fuzzily and Enter accepts the
  highlighted entry, typing `/bug` and pressing Enter ran `/skill:debug` (the skill named "debug"
  matched the substring "bug") and sent its expanded text to the model. The menu now offers all 23
  builtin commands plus prompt templates and skills: 38 entries against the original's 40, the two
  absent ones being the built-in extension commands (`llama`, `mcp`), and the first five entries match
  the original's order exactly. Verified under tmux: `/bug` now opens "Report a bug / What went
  wrong? (optional)", matching the original's dialog.

## Landed later still

- `/scoped-models` applies its selection to the running session: the enabled ids become the Ctrl+P cycle
  list through `AgentSession::set_scoped_models`, where the command previously persisted `enabledModels`
  and left the cycle untouched.
- RPC `get_commands` reports real provenance for prompt templates and skills. `seams::PromptTemplate`
  and `seams::Skill` carry the `SourceInfo` the resource loader recorded, so a template answers
  `path: …/agent/prompts/fix.md, source: auto, scope: user, baseDir: …/agent` instead of a
  `<prompt:fix>` placeholder. Verified against the original: the whole list is byte-identical apart from
  the two built-in extension commands (`llama`, `mcp`) that need 2.3/2.5.
- `dpi auth login` runs the real flow (see `docs/REMAINING.md` 7.1).

## Landed later the same day

- Compaction is model-backed (`core/compaction/summarize.rs`, `core/agent_session/compactor.rs`): the
  automatic threshold, `/compact` (with `<text>` as the focus) and `/tree`'s Summarize make a real
  request, dispatch `session_before_compact`/`session_compact`/`session_compact_failed`, and retry an
  overflowed turn once. The settings defaults now match `settings-defaults.ts` (16384/20000 and
  `branchSummary` 16384; they were 8000/2000 and 1000).
- `dpi-ai` has the real provider catalog: 43 providers, 1669 chat / 71 image / 83 classifier models,
  generated by `tools/gen-provider-catalog.mjs` and gated by `tools/check-generated.sh`. A fresh
  install lists the original's models; `--model provider/id` resolves the original's base URL, limits
  and cost instead of an invented host.
- `/export` and RPC `export_html` write the document `dpi --export` writes (`core/session_exporter.rs`),
  honour an explicit path, and render a session that has no file yet from the store's entries.
- A compaction entry's timestamp survives the file round trip
  (`session_manager::store::timestamp_ms_from_iso`); it was read back as 0, which made the stale-usage
  comparison always say "predates the boundary".
- Extension provenance: a command and a tool now carry their extension's `SourceInfo`, not the
  loader's directory guess (`resource-loader.ts applyExtensionSourceInfo`).

## Landed since the last completeness pass (2026-11-28)

- Extension runtime: an extension's `tool` is declared in the request and executed through the
  extension (throw becomes a tool error), `command` runs and its notifications/replies are recorded,
  `flag` values resolve (default, `--flag=value` override, string-flag rules), and every registered
  command carries a real `SourceInfo`, so RPC `get_commands` reports the extension path. The tool
  registry is re-read before each request, so tools registered in `session_start`,
  `resources_discover`, `before_agent_start` or `input` reach the next request.
- Interactive host applies `--flag` values through the same binding print and RPC use.
- Directory reads are sorted where the original's `readdir` order is user-visible (skills, prompt
  templates, package entries, theme files, extension discovery, the JS `fs.readdir`, tool lookup).
- `dpi export` writes the original's document (see the byte-difference note below).

## Export HTML: one documented byte difference (2026-11-28)

`dpi export` now produces a document of the same length as the original's (4541 lines for a
three-message session) and is identical except for the order of the `:root` custom properties: the
original writes them in the order its theme object was built (family order for the system theme, file
order for a JSON theme), while the port resolves colours through a `BTreeMap` and therefore writes
them alphabetically. Same declarations, same values, and a stylesheet does not observe declaration
order. The comment in `core/export_html/index.rs::generate_theme_vars` says so; making it byte-equal
needs an ordered colour store in `modes/interactive/theme`, which is a refactor of its own.

## Scope, decided once

The package cannot be ported whole, and pretending otherwise would be the one real failure mode here.
Excluded sets are computed from the import graph rather than guessed. Measured 2026-11-27 over all 266 modules / 79,258 lines. The two exclusions overlap, which is why the
union is smaller than their sum; the counts are closures, not additions.

| Set | Modules | Lines | Why |
| --- | --- | --- | --- |
| reaches `dpi-tui` | 157 | 60,710 | the interactive mode, its 18 components, themes, renderers |
| reaches `@silvia-odwyer/photon-node` | 104 | 42,923 | a native/WASM image library with no Rust counterpart |
| **union excluded** | **162** | **61,374** | |
| remainder | 104 | 17,884 | |
| ↳ reaches the unported `dpi-ai` facade | 19 | 8,013 | `Models`, `createModels`, the auth types |
| ↳ **genuinely portable** | **85** | **9,871** | |

The `dpi-ai` row is a reachability closure, not a direct-import count: a module blocked through a
sibling is blocked just the same, and `tests/excluded.rs` uses that rule so an `AiDispatch` exclusion
must reach a module importing one of `MISSING_PI_AI`. That leaves **85 modules / 9,871 lines** as the
portable set, and `tests/excluded.rs` recomputes every closure from the TypeScript tree. It fails when
a module is in none of the three sets, when a reason is not demonstrable, or when a module is listed
as both pending and excluded, and it warns when a `PENDING` module already has a Rust counterpart.

Neither exclusion is laziness, and both are checkable rather than asserted: `tests/excluded.rs` fails a
module marked `Tui` that does not reach the TUI, marked `NativeModule` that imports no package, or
marked `AiDispatch` that reaches no module importing one of `MISSING_PI_AI`. Stubbing `Models` would let
a caller compile against behaviour that does not exist, so those 19 modules land when the `dpi-ai`
dispatch slice does - stated in `docs/PACKAGES.md` as the next `dpi-ai` work.

## What is ported

Grouped by the original's directory. Line counts are this crate's.

| Original | Port | Tests |
| --- | --- | --- |
| `core/messages.ts` | `messages.rs` | oracle, 10 |
| `core/event-bus.ts` | `event_bus.rs` | — |
| `core/diagnostics.ts` | `diagnostics.rs` | — |
| `core/timings.ts` | `timings.rs` | — |
| `core/output-guard.ts` | `output_guard.rs` | — |
| `core/mcp-servers.ts` | `mcp_servers.rs` | oracle |
| `core/trust-manager.ts` | `trust_manager.rs` | oracle |
| `core/session-cwd.ts` | `session_cwd.rs` | oracle |
| `core/radius-mcp.ts` | `radius_mcp.rs` | oracle |
| `extensions/mcp/config.ts`, `log.ts` | `extensions/mcp/` | oracle |
| `core/tools/truncate.ts` | `truncate.rs` | oracle |
| `core/tools/output-accumulator.ts` | `output_accumulator.rs` | oracle |
| `core/tools/file-mutation-queue.ts` | `file_mutation_queue.rs` | oracle |
| `core/tools/path-utils.ts` | `path_utils.rs` | oracle |
| `utils/dpi-user-agent.ts` | `utils/dpi_user_agent.rs` | oracle |
| `utils/open-browser.ts` | `utils/open_browser.rs` | unit |
| `utils/terminal-question.ts` | `utils/terminal_question.rs` | unit |
| `utils/paths.ts` | `utils/paths.rs` | oracle |
| `utils/windows-self-update.ts` | `utils/windows_self_update.rs` | unit |
| `utils/fs-watch.ts` | `utils/fs_watch.rs` | unit |
| `utils/frontmatter.ts` | `utils/frontmatter.rs`, `utils/yaml.rs` | oracle |
| `utils/clipboard-command.ts` | `utils/clipboard_command.rs` | unit |
| `utils/flush-stdout.ts` | `utils/flush_stdout.rs` | unit |
| `utils/wsl.ts` | `utils/wsl.rs` | oracle |
| `utils/tools-manager.ts` | `utils/tools_manager.rs` | oracle |
| `core/footer-data-provider.ts` | `core/footer_data_provider.rs` | unit |
| `core/auth-storage.ts` | `core/auth_storage.rs` | oracle, 5 |
| `core/models-store.ts` | `core/models_store.rs` | oracle, 5 |
| `core/virtual-models.ts` | `core/virtual_models.rs` | oracle, 4 |
| `core/provider-composer.ts` | `core/provider_composer.rs` | oracle |
| `core/remote-catalog-provider.ts` | `core/remote_catalog_provider.rs` | 8 |
| `core/model-registry.ts` | `core/model_registry.rs` | 3 |
| `core/cache-stats.ts` | `core/cache_stats.rs` | oracle, 9 |
| `core/cache-warmer.ts` | `core/cache_warmer.rs` | oracle, 3 (21 scripted runs) |
| `core/auth-guidance.ts` | `core/auth_guidance.rs` | oracle |
| `modes/interactive/theme/theme-tokens.ts` | `modes/interactive/theme/theme_tokens.rs` | oracle |
| `modes/interactive/theme/theme-schema.ts` | `modes/interactive/theme/theme_schema.rs` | oracle |
| `extensions/llama/huggingface.ts` | `extensions/llama/huggingface.rs` | oracle |
| `cli/auth-terminal.ts` | `cli/auth_terminal.rs` | unit |
| `modes/interactive/external-editor.ts` | `modes/interactive/external_editor.rs` | unit |
| `modes/interactive/model-search.ts` | `modes/interactive/model_search.rs` | oracle |
| `modes/rpc/jsonl.ts` | `modes/rpc/jsonl.rs` | oracle |
| `utils/` leaf helpers | `ansi.rs`, `mime.rs`, `text.rs`, `json.rs`, `shell.rs`, `child_process.rs`, `abort.rs`, `sleep.rs`, `output_files.rs` | oracle |
| `core/exec.ts` | `exec.rs` | — |
| `utils/git.ts` | `git.rs` | oracle |
| `utils/changelog.ts` | `changelog.rs` | oracle |
| `utils/version-check.ts` | `version_check.rs` | oracle |
| `utils/zip.ts` | `zip.rs` | unit |
| `utils/html.ts` | `html.rs` | oracle |
| `core/export-html/ansi-to-html.ts` | `ansi_to_html.rs` | oracle |
| `core/bug-report.ts` | `bug_report.rs` | — |
| `core/http-dispatcher.ts` | `http_dispatcher.rs` | — |
| config layer | `config.rs`, `settings_schema.rs`, `settings_defaults.rs`, `resolve_config_value.rs`, `model_config.rs`, `dpi_manifest.rs`, `preferred_providers.rs`, `provider_matching.rs`, `radius.rs`, `defaults.rs`, `experimental.rs` | oracle |
| `core/client-identity.ts` | `client_identity.rs` | oracle |
| `experimental/source-resolver.ts` | `experimental/source_resolver.rs` | oracle |
| `bun/restore-sandbox-env.ts` | `bun/restore_sandbox_env.rs` | oracle |
| `core/extensions/dpi-ai-extension-view.ts` (its `StringEnum`) | `core/extensions/dpi_ai_extension_view.rs` | oracle |
| — | `typebox.rs` | unit |

## Where the port stands

Measured, not asserted: **84,000+ Rust source lines and 30 test files, 1,099 tests passing**. Zero clippy
warnings and `cargo fmt` clean. `PENDING` names the two compaction modules a worker is porting now; every
other module the exclusion rules leave portable has a Rust counterpart.

| | |
| --- | --- |
| Rust source | 176 files / 83,573 lines |
| Oracle suites, each proven load-bearing by `tools/verify-oracles.sh` | 19 |
| `EXCLUDED`, each with a demonstrable reason | 115 |
| -> reaches `dpi-tui` | 97 |
| -> a JavaScript runtime boundary | 9 |
| -> a native module (`photon`, `clipboard`) | 7 |
| -> needs a `dpi-ai` piece still unported | 2 |

The last group is no longer "the `Models` facade": `dpi-ai` landed its dispatch layer, and the two that
remain are `extensions/llama/provider` and `extensions/mcp/oauth`, each needing specific unported auth
names (`CredentialStore`, `AuthInteraction`, ...) rather than the facade as a whole. `MISSING_PI_AI` lists
those names and `tests/excluded.rs` fails an `AiDispatch` entry that does not reach one, which is what
keeps this number honest as `dpi-ai` fills in.

### Landed this slice

`core/compaction/compaction.ts` (1,106 lines) as `compaction/compaction.rs`, with
`tests/coding_agent_compaction.rs` (13 cases) against `tools/suites/coding_agent_compaction.mjs`. The
recorded decisions: `shouldCompact` is **strictly greater than** (a session exactly on the boundary does
not compact); a cut never lands on a tool result; an all-zero native `totalTokens` falls back to the
components, because the original writes `||`; and `estimateProjectedContextTokens` distrusts a usage
figure recorded before a context edit. The prompt cases are the strongest evidence in this suite: they
drive the original's `generateSummaryWithUsage` with a stub stream and record the context it actually
sent, so the port's prompts are compared against bytes the original produced rather than a template.

`core/compaction/branch-summarization.ts` (398 lines) as `compaction/branch_summarization.rs`, with
`tests/coding_agent_branch_summary.rs` (10 cases) against `tools/suites/coding_agent_branch_summary.mjs`.
The budget walk keeps the **newest** end; a summary entry is admitted past the budget only **below 90%**
spent; file operations come from entries the budget **dropped**; and an extension-generated summary's
*text* is still sent while only its `details` are untrusted.

That last fixture found a real bug in an already-shipped module: `estimate_tokens` charged **zero** for a
custom entry, so every `branchSummary`, `compactionSummary`, `custom` and `bashExecution` message was
free. A transcript of nothing but summaries estimated as empty, which would have stopped compaction from
ever firing. The original charges the summary text, the command plus output, or the content blocks, and
`estimate.rs` now does the same.

`core/source-info.ts`, `core/slash-commands.ts`, `core/system-prompt.ts` and `core/keybindings.ts` -
the four leaf modules that blocked the extension runner - with `tests/coding_agent_source_info.rs`,
`..._slash_commands.rs`, `..._system_prompt.rs` and `..._keybindings.rs` against
`tools/suites/coding_agent_prompt.mjs` (which records the system prompt whole for 24 option sets, plus
3 forced prompts, 9 invalid names, 6 section diffs, 24 normalizations and 5 skill blocks) and
`tools/suites/coding_agent_keybindings.mjs` (which re-imports `keybindings.ts` once per host with
`process.platform` and the WSL variables set, so every host variant is recorded).

`core/cache-warmer.ts` against the newly ported `dpi-ai` `cache-warming` policy, with
`tests/coding_agent_cache_warmer.rs` and `ai/tests/cache_warming.rs` against
`tools/suites/{coding_agent_cache_warmer,ai_cache_warming}.mjs` - 171 decisions over a prompt-size x
cost-set x phase grid, 21 scripted runs through the real TypeScript with fake timers, and 183 rendered
status and usage lines. The decision logic was ported rather than stubbed: it imports only
`calculateCost` over a caller-supplied `Model`, so the pricing stays data and the policy stays arithmetic.

`core/settings-diagnostics.ts`, with `tests/coding_agent_settings_diagnostics.rs` (4 cases) against
`tools/suites/coding_agent_settings_diagnostics.mjs`. Two small functions that are only ever read by a
user, and the oracle caught a real bug in the first pass: the original tests `path ?` so an **empty**
path names the scope rather than the file, and a port that matched `Some(path)` reported
`Invalid settings file : bad`.

`core/nested-tool-calls.ts` and `core/session-export.ts`, with
`tests/coding_agent_nested_calls.rs` (13 cases) against
`tools/suites/coding_agent_nested_calls.mjs`. The two decisions the oracle pinned: the nested-call record
is *visibly* bounded (arguments past a size limit become their byte count, calls past 256 are dropped,
and `complete` goes false - a silent truncation is the failure mode), and an export re-chains every
`parentId` from its own header, because the exported file does not hold the live session's ancestors.

`dpi-ai`'s retry policy and `uuidv7` are now ported, so `session_manager`'s ad-hoc `uuid_v7_like` delegates
to the real generator (`dpi_ai::uuid::uuidv7_at`) instead of a `RandomState` hash, and the compaction
subsystem's last blocker is gone: `core/compaction/{compaction,branch-summarization}.ts` left `EXCLUDED`
along with `core/session-export.ts` and `core/nested-tool-calls.ts`.

`core/session-manager.ts` (2,041 lines) as `session_manager/{mod,context,store}.rs`, with
`tests/coding_agent_session_manager.rs` (18 cases) against
`tools/suites/coding_agent_session_manager.mjs`. The three decisions the oracle pinned, each of which a
plausible port gets wrong: a retained *older* compaction contributes nothing while the newest one's
summary does; a system message inside a kept range is dropped in favour of the boundary's own
`systemMessage`; and a store writes no file until a user or assistant message exists, at which point the
first write is an exclusive create.

`core/tools/` in full - `bash`, `read`, `edit`, `write`, `edit-diff`, the registry, and all eight
renderers - against `tools/suites/coding_agent_builtin_tools.mjs` and `coding_agent_tool_search.mjs`.
`edit-diff` is a statement-for-statement port of jsdiff 8.0.4.

The data layer - `auth-storage`, `provider-composer`, `virtual-models`, `remote-catalog-provider`,
`models-store`, `model-registry`, `cache-stats` - against `tools/suites/coding_agent_data_layer.mjs`.
These were the 19 that `AiDispatch` held back; `dpi-ai`'s auth and registry surface was enough.

`extensions/tool_definition.rs`: `ToolDefinition` and the tool types around it, which every tool module
and the session both depend on.

The interactive mode's components are under way. Landed: `theme.rs` (the token table every component
renders through, with the built-in JSON documents embedded and `appearance` detected from the theme's own
colours), `leaves.rs`, `user_message.rs`, `assistant_message.rs`, `keybinding_hints.rs`,
The session layer landed: `agent_session/` (21 files), `session_manager`, `settings_manager`, `sdk`,
`model_runtime`, `agent_session_runtime`, `agent_session_services`.

The interactive mode's components are under way. Landed: `theme.rs` (the token table every component
renders through, with the built-in JSON documents embedded and `appearance` detected from the theme's own
colours), `leaves.rs`, `user_message.rs`, `assistant_message.rs`, `keybinding_hints.rs`,
`countdown_timer.rs`, `dpi_logo.rs`, `bordered_loader.rs`, `footer.rs`, `markdown_transform.rs`,
`visual_truncate.rs`, `provider_brand.rs`, `status_indicator.rs`, plus `core/tools/render_utils.rs` and
`core/usage_totals.rs`.

**`tool-execution` stays excluded, and the reason is concrete.** It needs `utils/image-convert.ts`, which
loads `photon` (`@silvia-odwyer/photon-node`) - a WASM image library that re-encodes a non-PNG screenshot
for the Kitty graphics protocol. That is a native module, so the whole tool-execution row waits on it
rather than being stubbed behind a "no image conversion" path.

Six rules this slice learned the hard way:

* **One Rust module per original module, at the mirrored path.** Bundling four small components into one
  file failed the manifest gate; the pairing is what lets a reviewer see which original a Rust file
  answers for. `extensions/markdown` likewise is declared as a contract split of `types.ts`.
* **Check for an existing type before writing one.** `usage_totals` defined its own `UsageTotals` beside a
  `TokenTotals` with the same five fields; `shorten_home_path` replaced a hand-rolled path shortening;
  `core/radius.ts` was already ported as top-level `radius.rs` with seven exports. **Read the re-export
  list in `lib.rs` before assuming a module is missing.**
* **A test against the wrong entry kind proves nothing.** The footer's cache-hit rate comes only from an
  assistant *message*; a test built from a recorded `Usage` entry passed for the wrong reason.
* **A test that misjudges its component's own padding asserts nothing.** `Text` pads every line to the full
  width, faithfully to the original; assertions about content trim it.
* **Assert widths in cells, never bytes.** A spinner glyph such as `⠋` is three bytes and one cell, so a
  byte-length check against a width is off by two per glyph.
* **Never `write_file` over a path before checking it is absent.** A stray `core/radius.rs` shadowed the
  real top-level module and took a build cycle to untangle; the crate is untracked, so git could not have
  recovered it.

## Verified against the original, not assumed

Three behaviours in this port look wrong and are right. Each was confirmed by running the original
TypeScript, and each has a test that records the finding so it is not "fixed" later:

| Behaviour | Looks like | Actually |
| --- | --- | --- |
| `formatReadLineRange(0, 0)` | `":0"` | `":0--1"` - the end suffix is emitted whenever the end is truthy, and `-1` is |
| A partial tool result with an error | `"Took 1.0s"` | `"Elapsed 1.0s"` - an error ends the clock, but the label still follows `isPartial` |
| A throttle mentioning "too many tokens" | context overflow | only the formatted `Throttling error:` prefix is excluded; the raw AWS code *is* overflow |

The pattern matters more than the three cases: in each one the port already matched and the *test* was
wrong, so the fix was to correct the expectation against the recorded original rather than to change the
code to match a guess.

## Extensions are JavaScript, in QuickJS

Extensions in dpi are `.js`/`.ts` modules whose default export is a factory receiving the `api` object.
They are not Rust, and this port does not turn them into Rust: an extension is the user's own code and
must keep working as written.

So the engine is QuickJS, the same engine dpi uses. `src/extensions/js/` carries:

| | |
| --- | --- |
| `engine.rs` | one runtime, one thread, one channel per extension: create the context, evaluate the prelude, call the factory, keep the handler table |
| `prelude.js` | the `api` object, built in JavaScript because it is 27 closures over plain objects. It reports registrations to the host through `__host` and throws a named diagnostic for a member whose Rust side does not exist yet |
| `api.rs` | `__host`: the values and requests an extension reaches without marshalling JSON - the cwd, the mode, trust, the session id, `exec` |
| `registry.rs` | discovery (two directories, one level, `index.js`/`index.ts` or a `dpi.extensions` manifest) and the adapter that makes a scripted extension indistinguishable from a compiled one |

A member that cannot work in this build is **present and throws**, naming what it needs. Absent or
silently no-op are both refused: the first produces `TypeError: api.setModel is not a function`, which
says nothing about why, and the second tells an extension its registration worked when it did not.

Deferred members today are the ones needing a live UI (`ui.*`) - a headless run has no `ui`, and its
absence is reported through `__host.hasUI` so an extension can branch, which is exactly what dpi's
`ctx.hasUI` exposes.

`tests/coding_agent_js_extensions.rs` (18 cases) drives real JavaScript through the engine.

## Where the extension runner resumes

`ExtensionRunner` (`core/extensions/runner.ts`, 1,577 lines) is the last piece of the extension path
and it is **not** ported. Its prerequisite is now closed: `ExtensionEvent` carries what a scripted
handler reads, and `ExtensionReply` has a variant for every answer.

**Closed** (each was a handler receiving `undefined`):

| Event | Restored |
| --- | --- |
| `Context`, `ContextWithSystem` | `messages` |
| `ToolResult` | `toolCallId`, `parentToolCallId`, `input`, `content`, `structuredContent`, `isError`, `usage`, `details` |
| `MessageEnd` | `message` |
| `Input` | `images`, `streamingBehavior` |
| `BeforeAgentStart` | `systemPrompt`, `systemPromptOptions`, `prompt`, `images`, `message`, `messageType` |
| `SessionBeforeCompact` | `preparation`, `branchEntries`, `reason`, `willRetry` |
| `SessionBeforeTree` | `preparation` |

and `ExtensionReply` gained `Message`, `BeforeAgentStart`, `Input`, `BeforeCompact`, `BeforeTree`
beside the `Messages`/`ToolResult` it already had, each with its `applies_to` tag and its
`reply_from_json` arm.

`tests/coding_agent_event_payloads.rs` proves the round trip for four of them by driving a real `.js`
extension through QuickJS and asserting what the handler saw, not that a struct has a field.

**What is left**, and the runner's own work:

1. `ExtensionRuntime` has one implementor, `NoExtensions`. The runner implements it and its four merge
   rules are already extracted from `runner.ts` (see this file's earlier note, and the comments in
   `src/extensions/event.rs` for `tool_result`).
2. `runner.ts` also drives one extension at a time for the editing events -
   `ScriptedExtensions::extensions_mut` exists for that. A batch `dispatch` hands every extension the
   same event, which is right for observation and wrong for an edit.
3. `bindCore`, the deferred provider and virtual-model registrations, and the pending-flag replay are
   the binding step; `ModelRegistry::register_provider` and `register_virtual_model` already exist.

## Known deviations

Each is stated where it occurs in the code; collected here so a later pass can find them.

| Port | Difference | Why |
| --- | --- | --- |
| `messages.rs` | a caller must register `convert_to_llm` as its transformer | `dpi-agent`'s default conversion drops a custom entry; the original casts it through. The conversion is explicit here rather than a cast |
| `output_guard.rs` | the guard is a value whose `Drop` restores the route | the original's `restoreStdout` is a plain function a caller can forget on an error path |
| `event_bus.rs` | a handler future is spawned onto the ambient runtime | no detached task exists without a runtime, and the library owns none; emitting with no runtime reports the error rather than dropping the handler silently |
| `timings.rs` | the clock is a parameter | `docs/PLAN.md`: no clock is hidden inside the library |
| `syntax_highlight.rs` | — | see the file: it is the one module whose JS dependency (`highlight.js`) decides the shape |
| everywhere | `process.env` and the filesystem are read at the original's call sites | both are trust boundaries, and a required root directory replaces an implicit cwd where the original infers one |
| `utils/paths.rs` | the platform rules are a [`PathPlatform`] parameter, and `resolvePath` takes its base directory | the original reads `process.platform`/`process.cwd()`; a library owns neither, and a test that records the Windows answer asks for it explicitly |
| `utils/yaml.rs` | a YAML subset rather than the `yaml` package | frontmatter is a flat mapping of scalars, block scalars and short flow collections; an anchor, tag or unclosed flow collection is refused rather than guessed, and the decided subset is stated in the file |
| `utils/frontmatter.rs` | the parsed block is a `JsonValue`, and a malformed one is an error | the original's generic `parseFrontmatter<T>` has no Rust counterpart that a caller can constrain; the two callers read named fields off the object |
| `utils/tools_manager.rs` | the network is the caller's `ManagementFetch`, and the release redirect's `Location` arrives as the response body | `ManagementFetch` models a status and a body; a host that can expose the header answers it there, and the version parsing - the part that carries the rules - is unchanged |
| `utils/tools_manager.rs` | the extraction directory's uniqueness is the pid and a counter, not time plus a UUID | the crate owns no clock and no randomness |
| `utils/fs_watch.rs` | watching is a `WatcherHost` trait; the retry delay and the poll revision are the ported policy | `std` has no file watcher and the workspace has no `notify`, so the host owns the event loop |
| `core/footer_data_provider.rs` | the host drives the watch loop and calls `notify_branch_change` | the crate starts no threads and owns no clock, so the debounce and retry timers are the caller's |
| `cli/auth_terminal.rs` | the raw-mode secret read is a `SecretInput` state machine over a `SecretSource` | a raw terminal is the host's, and `#![deny(unsafe_code)]` rules out the termios calls; the byte-to-key rules are unchanged |
| `modes/interactive/external_editor.rs` | the scratch directory is `<temp_root>/dpi-editor-<pid>-<n>` and `temp_root` is a parameter | `std` has no `mkdtemp` and the crate does not read the host's temporary directory |
| `utils/windows_self_update.rs` | Windows-only; the non-Windows path moves nothing | only Windows cannot replace a loaded addon, so the problem does not exist elsewhere and the honest answer is a no-op |
| `utils/flush_stdout.rs` | `flush_stdout_with_timeout` runs the flush on a helper thread | `stdout().flush()` blocks in `write` rather than in `flush`, so a timeout needs a thread the crate starts only on request |
| `bun/restore_sandbox_env.rs` | `restored_sandbox_env` answers the map the original would install into `process.env` | writing the process environment is `unsafe` in Rust 2024 and the crate denies `unsafe`; the parse and both guards are unchanged |
| `core/client_identity.rs` | the version is the argument; `load_client_identity` is the `package.json` read | a Rust module does not read a file at load, which is the same split `config.rs` makes for every derived constant |
| `experimental/source_resolver.rs` | the alias table is data, and the hook's answer is `resolve_source_specifier` | `registerHooks` is a Node API; the ordering, the root guard and the extension rule are unchanged, and the hook is the host's two-line wrapper |
| `core/extensions/dpi_ai_extension_view.rs` | `string_enum` answers the JSON object `Type.Unsafe` wraps; the compat re-exports are absent | the compat entry point is the unported `AiDispatch` set; the accepted members are runtime strings, which `typebox::Schema::Enum` cannot hold |

## Measured

83 Rust files, 29,372 lines of source and 6,871 lines of tests, against 85 portable TypeScript
modules / 9,871 lines. **488 tests across 14 suites.** `PENDING` is empty and the stale-entry check
reports none, so every module the exclusion rules leave portable has a Rust counterpart.

## Verification

```
cargo test -p dpi-coding-agent          # unit + oracle tests
cargo clippy -p dpi-coding-agent --all-targets   # must be warning-free
cargo fmt -p dpi-coding-agent --check
node tools/gen-golden.mjs coding_agent_messages crates/dpi-coding-agent/tests/fixtures/coding_agent_messages.json
bash tools/verify-oracles.sh           # proves each suite is not vacuous
```

Eleven oracle suites: `coding_agent_messages`, `coding_agent_mcp`, `coding_agent_tools`,
`coding_agent_leaf`, `coding_agent_config`, `coding_agent_util`, `coding_agent_theme`,
`coding_agent_events`, `coding_agent_runtime`, `coding_agent_extension`, `coding_agent_llama`. Each
fixture is generated by a `tools/suites/coding_agent_*.mjs` that imports the real TypeScript; none is
hand-written. `coding_agent_extension` is the exception in kind: the Rust extension contract is
idiomatic rather than a type-for-type mirror, so its fixture records the event set the original's union
declares and the test asserts the contract carries exactly that set.

## What is left, and why

Nothing portable. `PENDING` is empty; the 189 excluded modules fall into four groups, each with a
demonstrable reason that `tests/excluded.rs` re-derives from the import graph rather than trusting:

| Reason | Modules | What would unblock it |
| --- | --- | --- |
| `Tui` | 154 | the interactive half: `dpi-tui` exists, so these could be ported next in dependency order |
| `AiDispatch` | 18 | `dpi-ai`'s `Models`/`AuthStorage` facade, which is a `dpi-ai` slice rather than a coding-agent one |
| `JsRuntime` | 9 | nothing: a JavaScript module/asset boundary or a `process`/undici entrypoint has no Rust counterpart |
| `NativeModule` | 8 | nothing: `photon` and `highlight.js` have no Rust counterpart here (`typebox` and `yaml` are ported as the subsets their consumers use) |

The `Tui` group is the real remaining work, and it is the interactive mode: 154 modules that render.
It was left alone deliberately - the standing rule is that anything reaching the TUI is not this
port's to guess at while `dpi-tui` is being ported alongside it.

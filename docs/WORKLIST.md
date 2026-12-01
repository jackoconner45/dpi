# WORKLIST — the measured gap list

Rewritten 2026-12-01 (second pass) from a live run of every harness and a read of both trees. This file
supersedes every earlier status note, and it supersedes `crates/pi-coding-agent/docs/REMAINING.md`,
`docs/COMPLETENESS.md` and the state column of `docs/PACKAGES.md`: those were measured against earlier
checkouts and now understate the port in several places (each stale claim is listed in §5).

Nothing below is inherited. Each row names the command or the file:line that produced it.

Source of truth: `/home/malachi/pi` (the TypeScript package) and the built binary
`target/debug/pi`. The port is compared against that checkout, not against a released version.

## 1. Measured baseline

Commands run from `/home/malachi/rust-pi`, in this order, on 2026-12-01 after commit `04ca36a`:

> **2026-12-01, second measurement (after the fix slices below).** `cargo fmt --check` clean; `cargo clippy --workspace --exclude chord --all-targets` warning-free (chord keeps its 15, untouched by instruction); `cargo test --workspace --exclude chord` green; `compare.sh` **37/37 IDENTICAL** (28 original + 9 selector scenarios); every extension harness, print, RPC, resume and the new completions harness identical; 77 of the 78 example extensions load (gondolin needs `node:dgram`, and the original times out on it too).

| Check | Command | Result |
| --- | --- | --- |
| build | `cargo build --workspace --all-targets` | **green**, 8m03s, 5 rustc warnings |
| tests | `cargo test --workspace --no-fail-fast` | 193 targets; **2 red**: `-p chord --lib` (out of scope) and `-p pi-ai --test providers_all_oracle` — fixed, see §2 |
| format | `cargo fmt --check` | **146 files drifted** — fixed |
| lints | `cargo clippy --workspace --all-targets` | **49 warnings**: 17 in `chord` (out of scope by the goal), **32 in scope** |
| TUI frames | `tools/parity/compare.sh` | **28/28 IDENTICAL** |
| extension hooks | `tools/parity/check-extensions.sh` | IDENTICAL |
| installed set | `tools/parity/check-extensions.sh --installed` | tool list IDENTICAL, system prompt IDENTICAL |
| extension render | `tools/parity/check-extensions.sh --render` | IDENTICAL |
| extension API | `tools/parity/check-api-members.sh` | IDENTICAL |
| print mode | `tools/parity/print_compare.sh` | stdout/stderr/exit IDENTICAL |
| RPC | `tools/parity/rpc_compare.sh` | was **DIFF** — fixed, see §2 |
| `--help` with the real agent dir | `node … cli.ts --help` vs `target/debug/pi --help`, both with `~/.pi/agent` | was **16 stderr lines vs 0** — fixed, see §2 |

The TUI/RPC harnesses bind tmux socket `parity` and `127.0.0.1:18080`; the numbers above are from a
run where nothing else owned them.

## 2. Fixed in this pass (each was a real, measurable divergence)

1. **`providers_all_generated.rs` had drifted from its generator.** `radius` declared
   `apis: ["pi-messages", "pi-decision"], single_api: false`; the original's `builtinProviders()` builds
   a single-api provider (`node tools/gen-provider-catalog.mjs --check` reported the drift, and
   `node tools/gen-golden.mjs ai_providers` produced the fixture the port's table disagreed with).
   Regenerated; `-p pi-ai --test providers_all_oracle` is green.
2. **`cargo fmt`** across 146 files.
3. **RPC system-message member order.** The `SystemMessage` type declares `toolsAdded` before
   `timestamp` (the type oracle pins that), but the original's live message is built as
   `{ role, content, sections, timestamp }` and the agent loop appends the tool declarations, so
   `JSON.stringify` writes `timestamp` first. `modes/json_event.rs` now rebuilds that order for
   `message_start`/`message_end`/`agent_end`. `rpc_compare.sh` additionally normalises each side's own
   docs path (`packages/coding-agent` vs the repo root), which was the only remaining difference.
4. **Startup diagnostics.** `pi --help` printed four skill-frontmatter warnings and a package-theme
   warning that the original never prints: `cli/session_builder.rs::discover()` merged
   skill/prompt/theme diagnostics into the startup list, while the original keeps them on
   `getSkills().diagnostics` / `getThemes().diagnostics` only. Removed from the startup list.
5. **Extension load-failure text.** A module with no factory reported
   `the extension has no default-exported factory (…)`; the original says
   `Extension does not export a valid factory function: <path>`. `JsLoadError::NoFactory` now carries the
   path and the sentence matches.

## 3. Every "not ported" marker, triaged

`grep -rn "not ported\|Not ported\|unported\|not implemented" crates/pi-coding-agent/src
crates/pi-ai/src crates/pi-env/src crates/pi-evals/src crates/pi-codemode/src crates/pi-schema/src
crates/pi-tui/src` → ~30 distinct sites outside `chord`. Opening the original module for each:

### 3a. Stale — the thing is implemented elsewhere (delete the paragraph)

| Marker | Reality |
| --- | --- |
| `core/bug_report.rs:13-27` | metadata/diagnostics/summary live in `modes/interactive/bug_report.rs:619,689,791`; `/bug` is mounted (`commands/command.rs:138`) |
| `utils/syntax_highlight.rs:15-22`, `core/tools/renderers/write.rs:9-13`, `extensions/codemode/renderer.rs:24-26` | `highlight()` runs: `utils/highlight_engine.rs:103` executes vendored highlight.js 10.7.3 in QuickJS; called from `renderers/index.rs:231` and `theme.rs:769` |
| `core/model_runtime.rs:502` | `createVirtualModel` is `core/virtual_models.rs:351`, registered at `core/model_registry.rs:871`, route crosses as a VM handle at `extensions/js/engine.rs:765-800` |
| `modes/rpc/host/bash.rs:4-5` | the glue is there (`:26`): prefix, abort token, chunk events, transcript record |
| `utils/version_check.rs:9-13` | the request is ported (`:343`) |
| `package_manager_cli.rs:37-40` | catalog refresh network half is ported (`core/remote_catalog_provider.rs`) |
| `modes/interactive/components/llama/ui.rs:24-32` "no `ctx.ui.custom`" | the JS prelude *does* implement `ctx.ui.custom` (`extensions/js/prelude.js:1550`); the host answers every non-text dialog `cancelled` — see §4 |
| `dispatch.rs:18-20`, `models_registry.rs:19-22`, `provider_catalog.rs:21-22`, `provider_registry.rs:23` | the named pieces exist (`apply_auth.rs`, `models_facade.rs`, `catalog_refresh.rs`); these headers describe an earlier slice |
| `compat_registry.rs:15-19` | its own builtins *are* installed (`:240-262`); `missing_builtin_api_ids()` is empty |
| `codex/mod.rs:23-25`, `codex/websocket.rs:386-388` | `session_resources.rs` exists; the *wiring* is what is missing (§4) |
| `config.rs:19`, `cli/config_selector.rs:122` | theme watcher exists and is stopped; the marker is about a watcher the original also no-ops |
| `utils/paths.rs:15-22`, `trust_manager.rs:10` | only `markPathIgnoredByCloudSync` is genuinely absent (§4) |
| `extensions/builtin.rs:147-176` | defensive: every `builtin:` path has an implementation |

### 3b. Genuinely stubbed (work to do)

| Gap | Port | Original |
| --- | --- | --- |
| extension custom components (`ctx.ui.custom`) | `modes/interactive/tui_renderer.rs:3543` answers `DIALOG_CANCELLED` for every dialog kind except select/confirm/input/editor | `modes/interactive/interactive-mode.ts` mounts the component; this is why `/llama` has no manager UI and `snake.ts`/`space-invaders.ts`/`modal-editor.ts` close instantly |
| `/bug` and `/share` cancel signals | `core/bug_report_upload.rs:119` passes `signal: None`; `tui_renderer.rs:3925` creates a token nothing cancels; both flows run on the render thread | `bug-report.ts:186,193` passes and polls `loader.signal`; `session-share.ts:174` runs the gist/upload async with the loader |
| codemode worker pool | `extensions/codemode/execute.rs:54-58` — no `PI_CODEMODE_MAX_WORKERS`, no `reserveCodemodeWorker`, no 60 s wait | `execute.ts:61-110,591` |
| ~~`resources_discover` return value~~ **fixed** | the session parses the offered skill paths into an overlay and rebuilds the prompt; `dynamic-resources` now has its skill in `sections.skills` | `interactive-mode.ts` applies the offered paths to the loader |
| `ctx.ui.custom` components | `tui_renderer.rs:3543` answers every non-text dialog `cancelled`, so an extension's own component never mounts (`/llama`, snake, space-invaders, modal-editor) | `showExtensionCustom` mounts the component and routes input to it |
| `markPathIgnoredByCloudSync` | absent (`utils/paths.rs:15-22`) | three `xattr`/`setfattr` spawns (`utils/paths.ts:169-184`), called for the install root |
| `httpProxy` setting | schema only (`settings_schema.rs:288`), no consumer | `applyHttpProxySettings` (`core/http-dispatcher.ts:45`, `main.ts:134`) |
| `pi update` on a managed install | falls through to `npm install -g` (`package_manager_cli.rs:1256-1259`) | routes `PI_MANAGED_INSTALL_ROOT` to the installer API |
| MCP browser sign-in | `extensions/mcp/cli.rs:1573-1610` uses pi-ai's callback server: no `state` check, no `iss`, pi-ai's failure wording | `pi_mcp::oauth::loopback`/`callback` are ported (`crates/pi-mcp/src/oauth/`), carry the original words (`callback.rs:101,406`) and are unused |
| ~~extension argument completions~~ **fixed** | `getArgumentCompletions` now crosses on the extension's queue (`extensions/js/completions.rs`) and the palette row carries it; `tools/parity/check-completions.sh` compares the menu, the swallowed Enter and the control | `interactive-mode.ts:906-914` |
| `/login` completer | missing (`tui_renderer.rs` has `/model` and `/thinking` only) | `interactive-mode.ts:884-895` |
| `/login` argument completer | missing from the palette; `/model` and `/thinking` have one | `interactive-mode.ts:884-895` (`getLoginProviderCompletionOptions` over the picker's providers) |
| compaction live path | the card now replays on resume (`1fa3fe9`); the event that follows a compaction in the same process is still the spinner only | `interactive-mode.ts:3897-3934` clears and re-renders with the card, then the cost notice (no counterpart for the notice) |
| `pi-ai` telemetry | `crates/pi-ai/src/telemetry.rs` is a 4-line PLACEHOLDER; no `pi-telemetry` dependency | `telemetry.ts` schema + `observeModelRequest`, called from `models.ts:945,967,995` |

### 3c. Proprietary — stub honestly, wire when the user has a server

| Gap | Why |
| --- | --- |
| `/bug` upload arm, `/update` | Pi's own endpoints (`pi.dev/api/…`) |
| `/share` Radius gateway arm | radius gateway; the gist arm is implemented and is the fallback |
| managed self-update via `pi.dev/api/installer/releases` | same; must refuse rather than run npm |
| radius provider dynamic catalogue | gateway `/models`; without it a custom gateway yields **zero** models (`providers_all.rs:250-254`) |
| OpenRouter catalog personalisation | models/user endpoint |

### 3d. Out of scope by the goal

`crates/chord`, `packages/durable`, `apps/p2`, `apps/p3`, `apps/p2-mac`. `crates/pi-env` stands in for
the minimal `pi-durable` env contract it needs (documented in `crates/pi-env/src/lib.rs`).

## 4. The work that is left, by area

### pi-ai (audited export by export against 215 TS modules)

Ported 63 / partial 24 / missing 7. No chat adapter is orphaned: all ten are reachable from
`providers_all.rs:562-601`.

- **Anthropic workload identity federation** is refused (`anthropic.rs:1915`; detection at
  `:1763-1784` is a ready hook). Original does the OIDC exchange (`api/anthropic-messages.ts:587-615`).
- **Vertex ADC absent** (`google_vertex.rs:273-278`): no `GOOGLE_APPLICATION_CREDENTIALS`, no gcloud
  file, no metadata server.
- **Bedrock credential chain**: SSO, assume-role/web-identity, `credential_process`, IMDS/container
  (`bedrock/credentials.rs:18-30,338`); signer lacks clock-skew and key cache (`bedrock/sigv4.rs:24-30`).
- **`x-opencode-session` never sent** — `apply_auth.rs:247-256` is an unconditional `None`
  (`providers/opencode-headers.ts`).
- **Per-provider classifier maps unwired**: `classifiers_for` (`providers_all.rs:476-502`) has one
  branch (`pi-decision`). openai, github-copilot, opencode, openrouter, typesafe, cloudflare-workers-ai
  are empty; `copilotV1`'s `/v1` rewrite is missing.
- **Per-provider filters unwired**: `builtin_catalog` hardcodes `CatalogFilters::default()`
  (`providers_all.rs:420-424`), so the Copilot account allow-list and the OpenAI OAuth filter never apply.
- **`Models` facade is five free functions**: `complete`, `completeSimple`, `getAuth`, `login`,
  `logout`, `refresh`, `getAvailable*`, `getAvailableOfType`, `withClientIdentity`, `hasApi` and the
  deferred trio are absent (`models.ts:755-1285`); there is no aggregate `Models` type.
- **compat entry points absent**: `stream`/`streamSimple`/`complete`/`completeSimple`, `withEnvApiKey`,
  `registerFauxProvider` (`compat.ts:162,226-320`), plus `env-api-keys.ts` they need.
- **Codex sockets not cleaned up**: `register_session_resource_cleanup` is never called from
  `codex/websocket.rs` although `session_resources.rs` is ported.
- **radius refresh hook**: provider has no `refresh_models` member, so the dynamic catalogue never runs.
- **`personalizeOpenRouterCatalog`** missing (`providers/openrouter-api.ts`).
- **telemetry** as above.
- **Orphans to wire or delete**: `cloudflare.rs`, `cloudflare_ai_binding.rs`.
- **MISSING utilities**: `env-api-keys.ts`, `node-http-proxy.ts` (proxy delegated to `HttpClient`),
  `model-catalog.ts` (`flatten*`), `sleep.ts` free function, `getModelType`/`isModelType` helpers.

### interactive mode (64 TS modules, 73 Rust modules)

Covered by the 35 TUI scenarios: `interactive-mode`, `tui-renderer`, `chat-viewport`, `footer`,
`custom-editor`, `keybinding-hints`, `dynamic-border`, `model-selector`, `settings-selector`/`-submenu`,
`tree-selector`, `user-message-selector`, `user-message`, `assistant-message`, `markdown-transform`,
`tool-execution` (**read renderer only**), `bash-execution`, `status-indicator`, `custom-message`,
`pi-logo`, plus `model-search`, theme tables and the resource loader by suites.

**No scenario at all** for: `bug-report`, `external-editor` (Ctrl+G), `model-catalog-refresh`,
`program-resume-reporter`, `program-status-reporter`, `session-share`, `theme-controller`,
`system-theme`, `thinking-selector`, `session-selector`(+search), `scoped-models-selector`,
`trust-selector`, `login-dialog`, `oauth-selector`, `radius-login-selector`, `auth-url`,
`provider-brand`, `first-time-setup`, `extension-input`, `extension-selector`, `extension-editor`,
`custom-entry`, `bordered-loader`, `countdown-timer`, `branch-summary-message`,
`skill-invocation-message`, `mermaid`, `armin`, `earendil-announcement`, `easter-egg-3d`,
`visual-truncate`. Two scenario names (`theme`, `skills`) are stale: neither is a command in either
binary, so both submit a prompt.

Table parity is otherwise good: theme tokens 56/56 identical in order/description/fallback, keybinding
oracles regenerate with zero diffs, tool renderer registry identical, `dark.json`/`light.json`
byte-equal, builtin slash-command tables identical.

### coding-agent, non-TUI

Genuine residue is the stub list in §3b. Everything else that the module headers call unported is
implemented; `/share`'s gist arm, the bug-report bundle, managed-install detection, RPC bash, extension
flags in print/RPC all work.

## 5. Stale claims this pass corrected

- `docs/PACKAGES.md` says the interactive mode, CLI entry points and image pipeline remain — the
  interactive mode and CLI are ported and 28 scenarios compare identical.
- `docs/COMPLETENESS.md` measures `docs/suites` coverage that has since grown; its "no suite" residue
  list is out of date.
- `crates/pi-coding-agent/docs/REMAINING.md` lists eight finished items as open and repeats `### 5.3`.
- The per-module headers in §3a each describe a slice boundary as if it were the final state.
- `docs/GAPS.md` is generated and accurate at the marker level, but many markers are the stale ones
  above; regenerate it after the headers are fixed.

## 6. How to work this list

- One writer per file. Assign lanes by file, never by feature: this tree has several modules a single
  feature touches.
- `cargo` is safe across worktrees but two `cargo test` runs against one `target/` serialise and look
  like a hang. Give each lane its own `CARGO_TARGET_DIR` or serialise the runs.
- The parity harnesses own tmux socket `parity` and `127.0.0.1:18080`. A lane must set its own
  `PARITY_SOCKET` and port, or it captures another lane's frames.
- A `DIFF` under load can be a captured mid-stream frame; re-run the scenario before believing it.
- Regenerate, never hand-edit: `tools/gen-provider-catalog.mjs`, `tools/gen-golden.mjs`,
  `tools/check-generated.sh`, `tools/verify-oracles.sh`.

## 7. What still stands between the port and "everything identical"

Ordered by user impact. Each has its evidence above; none is a guess.

1. **Provider auth chains** (`pi-ai`): Vertex ADC, Anthropic workload identity federation,
   Bedrock SSO/assume-role/IMDS. A deployment that relies on the cloud SDK's credential discovery
   cannot authenticate. (Explicit API keys and static Bedrock keys work.)
2. **`ctx.ui.custom` components**: every extension component is answered `cancelled`, so `/llama`
   has no manager UI and snake/space-invaders/modal-editor close instantly.
3. **`/bug` and `/share` block the render thread** and ignore Escape: the upload/gist arm runs inside
   the UI thread's `block_on` with `signal: None`, where the original runs it async under the
   loader's cancel token.
4. **MCP browser sign-in** still uses pi-ai's callback server: no `state` comparison, no `iss`
   forwarding, and pi-ai's wording. `pi_mcp::oauth::loopback`/`callback` are ported and unused.
5. **Two prompt-section gaps**: a tool registered during `session_start` is declared but its snippet
   is missing from `sections.tools`; a `before_agent_start` handler's edited
   `systemPromptOptions.sections` reaches the runner but not the emitted message.
6. **`/login` argument completer** missing (the provider picker's provider list).
7. **Scenario coverage**: ~24 interactive modules still have no TUI scenario (login/logout dialogs,
   trust, resume, first-time setup, extension dialogs, easter eggs, branch summary, mermaid).
8. **Smaller**: codemode worker pool/`PI_CODEMODE_MAX_WORKERS`, `httpProxy` setting unused,
   `markPathIgnoredByCloudSync`, OpenRouter catalogue personalisation, prompt-template paths from
   `resources_discover`.

## 8. Progress log

- **2026-12-01, baseline pass.** Committed the 1,263-file work-in-progress tree (after adding the
  generated fixture directories to `.gitignore`), reformatted the workspace, fixed the provider-table
  drift, the RPC member order and the startup diagnostics, and replaced this file with the measured
  list above. Parity at that point: 28/28 TUI, all extension checks, print and RPC identical.

## 8. Example-extension load matrix (78 examples, measured)

Every example in `/home/malachi/pi/packages/coding-agent/examples/extensions` was loaded through both
binaries with `-p hi --mode json --offline -e <path>` and compared on exit code, load errors, the
system-prompt sections and the `toolsAdded` list. Result: **52 identical, 20 fail to load only in the
port, 5 load but silently lose behaviour, 1 env-dependent on both sides.**

### Failures, by root cause (all in the extension surface, not the loader)

1. **Missing virtual-module exports** — `uuidv7` from `@earendil-works/pi-ai` (3 examples),
   `createBashTool`/`createBashToolDefinition` from `@earendil-works/pi-coding-agent` (3),
   `CONFIG_DIR_NAME` (2), `VERSION` (1), `BorderedLoader` (1), `anthropicMessagesApi` from
   `@earendil-works/pi-ai/compat` (1), `parseKey` and `CURSOR_MARKER` from `@earendil-works/pi-tui` (2).
2. **`Key.ctrlAlt` is not a function** — `plan-mode` throws at `registerShortcut`, because the port
   exports `Key` as a data object where the original exports constructor functions.
3. **Bare Node builtin specifiers are not served** — only `node:`-prefixed names resolve; `fs`, `os`
   and `child_process` are rejected (4 examples). Any published extension written against Node
   conventions dies here.
4. **No `node_modules` resolution** — `ms`, `@anthropic-ai/sdk`, `@earendil-works/gondolin` are not
   served (2 examples plus the 1 env-dependent).

### Silent behaviour losses (both exit 0)

- `pi.registerTool` inside a `session_start` handler (`dynamic-tools`): the tool reaches
  `toolsAdded` and the registry (dedup by name, sections rebuilt after the dispatch), but its
  `promptSnippet` line still does not appear in `sections.tools`; the snippet is in the builder's own
  input (measured with a temporary debug print), so the remaining gap is in the message the run
  carries, not in registration.
- `event.systemPromptOptions.sections` (`prompt-customizer`): the event now carries the map and the
  reply's edited `systemPromptOptions` is read back into the run's options (sections and
  selectedTools) — the throw is gone and the edit is proven to reach the runner — but the section
  still does not appear in the emitted message for the same reason as the snippet above.
- A `resources_discover` handler's return value is ignored (`dynamic-resources`).
- `event.systemPromptOptions.sections` is `undefined` (`prompt-customizer` throws).
- `ctx.ui.theme` is `undefined` (`status-line`, `working-indicator` throw, then no-op).
- Extension `console.*` and `process.stderr.write` are swallowed (the original forwards them).

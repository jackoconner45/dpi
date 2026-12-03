# What is left in the coding-agent port

The audit behind this file is a read of the tree, not a summary of other docs: every row names a
`path:line` that was opened, the TypeScript that does the work there, and what the port does instead.
Line numbers are from the tree at the time of writing and will drift (the extension binding was being
edited while this was written); the symbol named beside each one is what to grep for.

Size is about the work, not the importance: **S** is one concern in one or two files with no new
mechanism, **M** is a slice in one subsystem (2-5 files, usually with the seam already in place), **L** is
a subsystem of its own.

Ordered by what a user hits first. `docs/STATUS.md` says where the port stands overall;
`docs/GAPS.md` is the generated register of every claim the code makes about itself.

## Done recently (kept so this file does not repeat itself)

- The extension layer: `core/extensions/{runner,loader,runtime_binding}.rs` over QuickJS
  (`extensions/js/`), with the print, RPC and interactive hosts all binding it.
- Extension registrations now reach the session: `ExtensionRuntimeBinding::registered_tools`,
  `commands` and `flag_values` (`src/core/extensions/runtime_binding.rs`) answer from the bridge
  through `registered_tool_definition` and `command_handler` instead of returning empty, and
  `apply_flag_values` applies `--flag`/`--flag=value` before the first dispatch (done while this audit
  was in progress; the interactive host is the one caller still missing - see 3.1).
- The modes: `modes/print_host.rs`, `modes/rpc/host.rs` and the interactive renderer, each driving the
  live session runtime; `/settings`, `/scoped-models`, `/resume`, `/login`, `/logout`, `/model`,
  `/thinking` and `/tree` are mounted.
- The image stack: `utils/{photon,image_convert,image_resize,image_process}.rs`.
- `core/resource_loader.rs`, `core/model_resolver.rs`, `core/virtual_models.rs`,
  `core/models_store.rs`, `core/provider_composer.rs`, `core/remote_catalog_provider.rs` - ported and
  oracle-tested, each previously named as unported in a comment elsewhere (those comments were
  corrected).
- `dpi-ai`'s dispatch facade (`models_facade::stream`, `generate_images`) and the provider bridges, which
  the sessions' transport uses.

---

## 1. Providers and the model catalog

### 1.1 `dpi-ai`'s built-in provider catalog - **done**

- `crates/dpi-ai/src/providers_all.rs` builds all 43 providers from `providers_all_generated.rs` (the
  table: id, name, base URL, headers, api-key env vars, OAuth flow, api ids, single-api-or-map) and
  `providers_data/*.json` (one provider's models, copied from the original's own objects).
  `tools/gen-provider-catalog.mjs` derives both from `packages/ai/src/providers/all.ts` and
  `env-api-keys.ts`; `tools/check-generated.sh` fails on drift.
- Auth is the original's: `EnvApiKeyAuth` for the standard providers, and
  `crates/dpi-ai/src/provider_auth_builtin.rs` for the four that differ (Anthropic's
  `ANTHROPIC_AUTH_TOKEN` header and federation env, Bedrock's AWS chain, Vertex's ADC, Cloudflare's
  account and gateway ids); the nine OAuth providers construct their existing flows.
- Both hosts register the catalog (`cli/session_builder.rs`, `modes/interactive/tui_renderer.rs`), so
  `--list-models` lists the shipped catalog for a configured provider and a fresh install no longer
  has an empty list.
- Gaps kept in `providers_all.rs`'s module docs: classifier dispatch (1.5), the azure
  `openai-completions` wrapper, and `refreshModels`.

### 1.2 A `--model provider/id` reference invents the model's base URL and limits - **done**

- `--model provider/id` resolves against the catalog (`providers_all::get_builtin_models`), so it
  carries the original's `baseUrl`, `contextWindow`, `maxTokens`, `cost`, `input` and `reasoning`; an
  id the catalog does not have resolves to nothing instead of an invented model. The two duplicated
  fallbacks (`cli/session_builder.rs`, `modes/interactive/tui_renderer.rs`) are gone.


### 1.3 `ModelRegistry::stream`/`stream_simple`/`complete` refuse - **M**

- Port: `crates/dpi-coding-agent/src/core/model_registry.rs:290` (`stream`), `:305` (`stream_simple`),
  `:321` (`complete`) return `Err(STREAM_UNAVAILABLE)`.
- Original: `packages/coding-agent/src/core/model-registry.ts:134` delegates to
  `runtime.stream/streamSimple/complete`.
- Why it is now a wiring gap: `dpi-ai` has the assembly - `crates/dpi-ai/src/models_facade.rs:214`
  (`stream`) - and both hosts already build its `FacadeDeps` for the session's own transport
  (`cli/session_builder.rs`'s `provider_stream`).
- Effect: an extension calling `ctx.modelRegistry.complete()` gets a refusal; nothing in the CLI does.
- Files: `core/model_registry.rs` (hold a `FacadeDeps`, or a closure that builds one),
  `cli/session_builder.rs`, `modes/interactive/tui_renderer.rs`.
- The refusal string also needs rewording: `STREAM_UNAVAILABLE` (`core/model_registry.rs:63`) says
  `dpi-ai`'s assembly "is not ported", and the test at `core/model_registry.rs:555` asserts that
  substring, so the two change together.

### 1.4 `ModelRegistry::generate_images` refuses - **S**

- Port: `core/model_registry.rs:408` returns `Err(IMAGES_UNAVAILABLE)`.
- Original: `packages/coding-agent/src/core/model-registry.ts:182` delegates to
  `runtime.generateImages`.
- Available: `crates/dpi-ai/src/models_facade.rs:347` (`generate_images`) with
  `images::api_registry::RegistryImages` as the `ImagesDispatch`.
- Files: `core/model_registry.rs` (the provider lookup the neighbouring methods already do).

### 1.5 `ModelRegistry::classify` refuses, and `dpi-ai` has no classifier dispatch - **M**

- Port: `core/model_registry.rs:394` returns `Err(CLASSIFY_UNAVAILABLE)`.
- Original: `packages/coding-agent/src/core/model-registry.ts:178` delegates to
  `runtime.classify` (`packages/coding-agent/src/core/model-runtime.ts:862`).
- Missing on both sides: `dpi-ai` has per-api classifier implementations (`dpi_decision.rs:619`,
  `typesafe_system_one.rs:89`, `llama_cpp_classify.rs:482`, `openai_decisions.rs:375`,
  `cloudflare_workers_ai_system_one.rs:133`) but no registry that picks one from a model's api - the
  piece `models_facade` would call.
- Callers: codemode's `models.classify` namespace (`packages/coding-agent/src/extensions/codemode/execute.ts:868`)
  and the llama provider's decision classifier. Both are downstream of 2.2, so this can follow it.
- Files: `crates/dpi-ai` (a `ClassifierDispatch` beside `images::api_registry`),
  `core/model_registry.rs`.

### 1.6 `get_available_of_type` answers empty for image and classifier models - **S**

- Port: `core/model_registry.rs:365` returns the chat list for `ModelType::Chat` and `Vec::new()`
  otherwise.
- Original: `packages/coding-agent/src/core/model-registry.ts:156` (`getAvailableOfType`) narrows the
  runtime's availability by type.
- Effect: an extension's image/classifier model list is empty; codemode's `models` namespace would
  find nothing even with 1.5 done.
- Files: `core/model_registry.rs`, `core/model_runtime.rs` (all-types availability).

### 1.7 The remote catalog is ported and wired to nothing - **done**

- `core/remote_catalog_provider.rs`'s `with_remote_catalog(provider, stored, generatedAt)` computes
  the merged catalog the original's two getters answer -
  `mergeModels(provider.getAllModels(), remoteModels(store, generatedAt).filter(provider))` - and
  rebuilds the `Provider` through `dpi-ai`'s new `Provider::with_models` (the api implementations are
  shared, so the provider still streams). `with_personalized_catalog` is `withPersonalizedCatalog`'s
  restore half: a saved list replaces the catalog, an empty one leaves the built-in list.
- `core/model_runtime.rs`'s `decorate_builtin` applies them on every rebuild, which is when the
  original's `refreshModels` restore runs: `radius` untouched, `openrouter` personalized, every other
  built-in from `providers_all`'s table with `get_builtin_model_data_generated_at`. A provider
  `models.json` declares is not a built-in and is not decorated, as in the original.
- Tests: `tests/coding_agent_remote_catalog.rs` - a newer entry extends the list and overrides a
  shipped id, an older one and an absent one leave the provider untouched (same `Arc`), an entry
  naming another provider contributes nothing, an unknown generation prefers the store, the api and
  the stream member are the original's, the personalized replacement, and the runtime composition
  over both a seeded `CatalogStore` and a seeded `models-store.json` file.
- `--list-models` is byte-identical to the original for a seeded `models-store.json`: a newer entry,
  a same-id override, an older entry, and no store.
- Not ported: `personalizeOpenRouterCatalog`, the network personalizer, so only the personalized
  *restore* half applies and nothing writes an OpenRouter entry.

### 1.8 A refreshed catalog is never written - **the store is a file; nothing writes it yet**

- `core/model_runtime.rs`'s `FileCatalogStore` is the synchronous `CatalogStore` over
  `FileAuthStorageBackend`'s `with_lock`, reading and writing the `models-store.json` document whose
  format `core/models_store.rs` already owned (`parse_models`/`stored_text`, now `pub(crate)`). The
  runtime's default store is it, beside `models.json`, as the original's `FileModelsStore`; a read
  caches by file revision, so one rebuild reads the file once, and a write survives a new store.
- Still absent: the refresh never calls `CatalogStore::write`, because no network refresh exists
  (`refresh` ignores `allow_network`). The network phase of `withRemoteCatalog` is what persists a
  fetched catalog, so this closes with 1.9 / the refresh wiring, not with the store.

### 1.9 The interactive mode's catalog refresh is excluded for one missing type - **S**

- Port: `src/lib.rs:159` lists `modes/interactive/model-catalog-refresh` as `Reason::AiDispatch`;
  `dpi-ai` has no `ModelsRefreshResult`, which that module imports
  (`packages/coding-agent/src/modes/interactive/model-catalog-refresh.ts:1`).
- The runtime's own refresh exists (`core/model_runtime.rs` `refresh`), so what is missing is the race
  against the abort signal and the message it reports.
- Files: `crates/dpi-ai` (the result type), `modes/interactive/model_catalog_refresh.rs` (new),
  `src/lib.rs`, the renderer's startup.

---

### 1.9 Azure's Responses bridge reaches the wire - **done**

The bridge computed its `WireProfile` and then nobody used it: `openai_responses::execute` built the
HTTP request with `build_request(..)`, which is the **plain** default profile, ignoring
`request.wire` entirely. So an Azure model sent a plain OpenAI request: `POST /responses` with no
`?api-version`, the model id where the *deployment* belongs, and no `api-key` header.

Evidence, both binaries against a logging mock, `azureBaseUrl` + `azureApiVersion: v1` in `models.json`:
original `POST /responses?api-version=v1`, port `POST /responses`; after the fix the port also sends
`POST /responses?api-version=v1`.

`execute` now builds with `build_request_with_wire(.., &request.wire)`. `build_request` stays as the
plain entry point for a caller that preflights a plain request, so no other adapter changes behaviour
(`WireProfile::default()` is what the plain path passed before).
`tests/provider_bridges_wire.rs::azure_sends_the_deployment_and_api_version` went from failing to
passing; the rest of `dpi-ai`'s suite is unchanged.

## 2. The built-in extensions

The original ships four (`packages/coding-agent/src/extensions/index.ts:7`): `llama.cpp`, `codemode`,
`tool-search`, `mcp`. This port loads none of them.

### 2.1 `builtin:` paths resolve, and the built-in list exists - **done for two of four**

`extensions/builtin.rs` is the Rust equivalent of `src/extensions/index.ts`: four entries in the
original's order with `builtin`/`replaceable` flags, `codemode` and `tool-search` constructed from the
existing `create_codemode_extension` / `create_tool_search_extension`, `builtin_tool_definitions`
turning them into session definitions with `ToolSource::Extension("builtin:<name>")`, replacement
through `omit_replaced_extensions` (a user extension replacing one drops the built-in with the
original's warning). All four names are implemented now, so no `builtin:` path reports a gap.

Both hosts split `builtin:` paths off the extension list, append the built-in tools and bind the
actions after session creation. Verified live against the original with the mock provider, tool list per
request, seven configurations: `--print` gives `read,bash,edit,write`; `--tools codemode,tool_search`
gives `codemode,tool_search`; `defaultTools:["read","codemode"]` gives `read,codemode`; `-nbt` gives
none - identical on both sides. `-e builtin:nope` still reports `Unknown built-in extension` with exit
1; `-e builtin:mcp` and `builtin:llama.cpp` start the session without a diagnostic.

Still open: the built-ins cannot yet be disabled through the `extensions` setting because the hosts
pass no `extension_factories` to the loader options - both are inactive by default, so only the
startup listing differs.

### 2.2 The `codemode` and `tool_search` tools reach the model - **done**

See 2.1. `codemode` is registered inactive (`defaultActive: false`, which the port's factory was
missing), `tool_search` likewise, and the session's activation loop now follows the original's
`includeAllExtensionTools`: only extension tools are considered, and `defaultActive` is respected, which
also fixed `defaultTools` and `-nbt` activating `read`/`bash`/`edit`/`write` regardless.

Remaining in this area: `BuiltinActions`' `send_message`, `send_user_message`, `append_entry`,
`set_label`, `refresh_tools` and `get_commands` are no-ops because the session has no method for them
(3.3-3.5), so codemode's `store()` does not persist, and `get_settings` is a session-start snapshot.

### 2.3 The MCP extension is ported and configured servers connect - **done**

- `extensions/mcp/index.rs` carries the state machine (`McpExtensionHost`: session start/shutdown,
  `tool_call` waits, `mcp_servers_change`, `/mcp` and its status/manager actions, tool-name
  assignment and collision handling) and `McpExtension`, the compiled `builtin:mcp` extension the
  print host adds to its runner. `binding.rs`'s `start_mcp` connects, `wait_for_direct_servers`
  keeps the first request behind a `direct` server, and `attach_mcp_extension` registers `/mcp`.
- Verified end to end against a fake stdio server: `mcp__<server>__<tool>` in the request's tools for
  `exposure: "direct"`; `<mcp_servers>` in the system prompt (and nothing else) for the default
  `codemode` exposure; no connection at all under `--no-mcp` or `--no-extensions`.
- Still open in this area: the interactive host (`modes/interactive/tui_renderer.rs`) is owned
  elsewhere, so it starts MCP but does not yet add `McpExtension` to its runner - `/mcp` and
  `session_shutdown` reach the extension in print/RPC runs only. The OAuth sign-in pieces the module
  docs list (`sign-in`, `callback`, `loopback`, `discovery`, `client-settings`, `auth-provider`) are
  carried by `dpi-mcp/src/oauth/{flow,provider}.rs` plus `dpi-ai`'s loopback server; `dpi mcp login`
  completes a full authorization-code + PKCE flow against a local OAuth server in this port.

### 2.4 `ctx.getMcpServers()` answers an empty list - **S** (blocked on `extensions/js/**`)

- Port: `extensions/js/api.rs` - `getMcpServers` is a constant empty vector.
- Original: `packages/coding-agent/src/core/extensions/loader.ts:509` reads the runtime's registered
  servers, which the MCP extension registers.
- Why it cannot be fixed outside `extensions/js/**`: `prelude.js` keeps `registerMcpServer`'s
  configurations in a JS-local map and reports only the *name* to the bridge, so no Rust side ever
  sees a registrable server; the `McpServerRegistry` lives in `ExtensionRuntimeState`, which the
  bridge has no handle to. Fixing it needs the prelude to send the validated config to a host
  function, the bridge to keep a registry handle, and `getMcpServers` to answer JSON text parsed by
  the prelude (a QuickJS value returned from a closure trips the runtime's teardown assertion).
- Files: `extensions/js/prelude.js`, `extensions/js/api.rs`, `core/extensions/runtime_binding.rs`.

---

## 3. The extension API surface

This section moves fastest: the bridge is being filled in. Each row names the symbol to check.

### 3.1 `--flag` values reach print and RPC but not the interactive mode - **S**

- Port: `cli/session_builder.rs:798` calls `ExtensionRuntimeBinding::apply_flag_values`
  (`core/extensions/runtime_binding.rs:230`); the interactive host passes
  `extension_flag_values: None` (`modes/interactive/tui_renderer.rs:1112`) and never calls
  `apply_flag_values`, so a registered flag keeps its default and an unknown `--flag` is reported as
  `Unknown option` by `core/agent_session_services.rs:294`'s path.
- Original: `packages/coding-agent/src/core/extensions/runner.ts:665`/`:681` (`getFlags`,
  `getFlagValues`) - the values reach the runtime before the first dispatch in every mode.
- Files: `modes/interactive/tui_renderer.rs` (call it with `extension_flag_values(&args)`).

### 3.2 `bindCore`'s provider queue is drained; virtual models cannot be - **was M, provider half done**

`extensions/js/api.rs` queues what an extension registers while loading. Both hosts now install the
provider registrations as soon as the runtime exists
(`runtime_binding::install_queued_provider_registrations`): each queued `{name, config}` goes through
`ModelRuntime::register_provider`, which validates and composes it exactly as a `models.json` provider,
and a failure is reported as a diagnostic (`failed to register provider "<name>": …`) instead of being
dropped. The queue is drained once, so a session replacement cannot apply the same provider twice.
Test: `tests/coding_agent_extension_runtime.rs::a_registered_provider_is_installed_into_the_runtime_once`
— a `.js` extension calling `api.registerProvider` ends up in the runtime's provider table, and a second
install finds nothing.

What cannot follow: `api.registerVirtualModel`. A virtual model's `route` is a function
(`VirtualModelRegistration::route`), and the bridge's queue carries JSON, so a scripted extension's
definition cannot be turned into one. The hosts name the limitation for each definition they skip
(`virtual model "<id>" was registered by an extension, and this build cannot install it: its route is a
function the extension host cannot carry`). A compiled extension can supply a route directly.

### 3.3 Three `ExtensionAPI` members are absent from the bridge - **S**

- Port: `extensions/js/prelude.js` assigns 30 members; the original's `ExtensionAPI`
  (`packages/coding-agent/src/core/extensions/types.ts:1646`) also has `sendMessage`,
  `registerMessageRenderer` and `registerEntryRenderer`, which are not present at all - a call is
  `TypeError: api.sendMessage is not a function`, not the bridge's named diagnostic.
- Original: `sendMessage` appends a custom message
  (`packages/coding-agent/src/core/extensions/loader.ts:405`); `registerMessageRenderer` and
  `registerEntryRenderer` (`loader.ts:332`, `:366`) register renderers the TUI draws, so they matter
  only with 3.6. `sendMessage` is useful immediately (the `dpi.sendMessage` in the docs).
- Files: `extensions/js/prelude.js`, `extensions/js/api.rs` (a queued request like `command`),
  `core/extensions/runtime_binding.rs`, `core/agent_session/agent_session.rs` (append a custom
  message).

### 3.7 TypeScript extensions load - **done**

`.ts` is a first-class extension file: `is_extension_file` accepts it, the loader erases the source
before the engine sees it (`core/extensions/loader.rs:934` -> `extensions/js/type_erasure.rs`, oxc
`=0.95.0` with a hand-written `VisitMut`), and the registry's `index.ts`/`index.js` package entries both
resolve.

- Erasure is strip-only mode, as Node's `stripTypeScriptTypes` is: type annotations, `interface`, `type`,
  `as`, generics, `satisfies`, `declare` and type imports go; a construct with a runtime half is
  *refused* with a named message rather than half-emitted - `enum`, a runtime `namespace`, constructor
  parameter properties, decorators, and `.tsx`. Measured against Node: AST-identical on the 129 files
  both accept, and the same refusals on the rest.
- The module rewriter accepts `export default function(` without a space, which both codegens emit and
  which the original's own examples use (67 of 85 of them); before this the rewriter rejected them.
- Tests: `tests/coding_agent_extension_loader.rs` 11/11 with **nothing ignored** - `discovery_matches
  _the_originals` (the test that used to fail because `.ts` was invisible) passes, as do the fixture
  trees the original ships. `extensions/js/type_erasure.rs` carries the per-construct tests.

## 4. Sessions: compaction

### 4.1 Compaction is model-backed - **done**

`core/compaction/summarize.rs` holds the request, `complete_summarization` (retries through
`retry_assistant_call` with `cacheRetention: none`, a fresh routing id, the transport stream drained),
and the original's three refusals. `core/agent_session/compactor.rs` (`ModelCompactor`) implements both
`Compactor` and `BranchSummarizer` over the store, the settings and the session's own `StreamFn`, and
both hosts install it, so auto-compaction fires, `/compact` returns a result and `/tree`'s Summarize
works. `tests/coding_agent_compaction.rs` covers the threshold, a manual compact with `/compact <text>`
as the focus, an extension veto, a summarization failure (`session_compact_failed`), the
overflow-compact-and-retry-once path, and retry events.

The settings defaults were wrong and are fixed: `compaction.reserveTokens`/`keepRecentTokens` were
8000/2000 and `branchSummary.reserveTokens` 1000, where `settings-defaults.ts` has 16384/20000 and
16384 - a session compacted far too late and kept a tenth of the history.

### 4.2 Branch summarization is model-backed - **done**

`core/compaction/branch_summarization.rs`'s `generate_branch_summary` walks the budget from the model
window less `branchSummary.reserveTokens`, answers `No content to summarize` for an empty branch, and
assembles the abort/failure/preamble/footer forms; `navigation.rs` passes the retry callbacks so
`summarization_retry_*` reaches the listener table.

### 4.3 `/export` and RPC `export_html` are wired - **done**

`core/session_exporter.rs` holds `FileSessionExporter`; both hosts install it (`cli/session_builder.rs`,
`modes/interactive/tui_renderer.rs`), so `/export` and the RPC command write the document `dpi --export`
writes. A session with no file yet (the original writes one only once there is a conversation) is
rendered from the store's entries instead; the header is the one field the `SessionStore` seam does
not carry, so that document says `"header": null`.

The document is now **byte-identical** to the original's, `:root` order included:
`theme::SYSTEM_EXPORT_ORDER` carries `system-theme.ts`'s literal key order, which is the order the
original writes the block in. Exporting the same session file with both binaries gives an empty `diff`
over 4540 lines. A JSON theme still falls back to name order (file order is not kept).

---

### 4.4 A new session is written inside its project directory - **done**

`cli/session_builder.rs::resolve_session_dir`'s fallback was a flat `{agent_dir}/sessions`, while the
original's `SessionManager.create` falls back to `getDefaultSessionDir(cwd)` (`session-manager.ts:1777`,
`getDefaultSessionDirPath` `:600`). It now calls the port's own
`session_manager::default_session_dir_path(cwd, agent_dir, platform)`, with `cwd` threaded in from
`build_runtime`.

Verified live: a print-mode turn writes `sessions/--home-malachi-rust-pi--/<timestamp>_<id>.jsonl` on both
sides, so `/resume`, `--continue` and cross-implementation history all agree.

### 4.5 A JSON theme's export order - **S, open, one measurement short**

The system theme's `:root` block is byte-identical (see 4.3). A JSON theme's block follows the *file's*
colour order in the original; the port writes name order, so a JSON theme would not match.

Measured: **no CLI flag reaches the export's theme resolver on either side**. With a custom theme at
`<agent>/themes/custom.json` (a `dark.json` copy, `colors` reordered, `accent` set to `#123456`),
`--theme custom`, `--use-theme custom` and `--use-theme nosuchtheme` all leave the document on the system
theme in both implementations, and the unknown name is accepted silently - the original's `applyTheme` runs
for the interactive TUI, not for a one-shot export.

From the **TUI** the theme does apply: `/export` in the port's fullscreen TUI writes a document containing
`#123456`, so the JSON theme is in effect on that path. The comparison is one measurement short - the
original's TUI export produced no file in the same tmux harness (it may need a longer startup, or its
`/export` may open a picker), so the two blocks have not been compared. Found in passing while reading that file: `exportToHtml` takes its theme from `options.themeName` **and
`settingsManager.getTheme()`** (`agent-session.ts:4466-4469`), which is why no CLI flag reached it - the
setting is the selector. That is the missing half of this item; loading the same JSON theme through
`settings.json` in both implementations and comparing the block order is what remains.

### 5.6 The footer's context percentage - **done**

Was `2.6%/100k` against the original's `0.0%/100k` for the same exchange: the projection the footer read
held no assistant message, so the estimate fell through to the system-prompt text (~2,600 tokens). Fixed in
the tree; the live footer now reads `0.0%/100k`, matching the original.

Regression test now covers the seam the host actually uses, not the fixture that let the bug through:
`modes/interactive/tui_renderer.rs::footer_context_seam::the_context_figure_uses_the_committed_usage_not_a
_character_estimate` reads through `AppStore` (the same `SessionStore` the host casts at
`tui_renderer.rs:1409`), asserts the projection holds all three messages including the assistant, and that
`stats::context_usage` answers `17.0` tokens = `0.0%`. Verified pre-fix: restoring the old boundary rule
in `agent_session/compaction.rs::estimate_projected` makes it fail with `Some(2855.0)` while
`coding_agent_interactive_commands::the_footer_context_figure_comes_from_the_reported_usage` still passes -
exactly the gap that hid the bug.

### 5.5 `/help` is not a divergence after all - **closed, my error**

I recorded this as a defect from a 110x36 capture: the port's `/help` pane showed the `ponytail-help`
skill's body where the original's showed the startup banner. That reading was wrong - I compared the head of
one pane against the tail of the other. Both panes contain the banner **and** three `ponytail` mentions:
`/help` runs `skill:ponytail-help` in **both** implementations, because neither has a builtin `help` command
(`core/slash_commands.rs::BUILTIN_ROWS` mirrors the original's `BUILTIN_SLASH_COMMANDS`, which has none).
`help: IDENTICAL` from `tui_compare.sh` therefore means parity, not a fix.

What the detour did produce, and keeps: two tests in `crates/dpi-tui/src/components/editor.rs` pinning the
resolution rule that the earlier fix depends on - `confirming_slash_help_runs_the_command_not_a_skill_that
_contains_the_word` and `confirming_an_exact_typed_name_ignores_a_skill_row_listed_first` - each verified to
fail when the resolution is reverted to "use the highlighted row".

### 5.8 The "flaky" editor test was `ETXTBSY`, not a directory collision - **done**

`modes::interactive::external_editor::tests::a_non_zero_exit_leaves_the_prompt_unchanged` failed once in a
parallel run with `External editor failed: Text file busy (os error 26)`. Not the temp-directory collision it
looked like: a test writes `editor.sh` and execs it, and a concurrent `Command::spawn` on another thread
forks while that file is still open for writing, so the forked child holds the descriptor and the `exec`
fails. Each scratch base is now per test (`dpi-coding-agent-editor-<pid>-<test name>`), and the fixture runs
as `/bin/sh <script>` so the exec target is never a file being written. 25 runs of the editor tests and 20
full runs of the 1098-test binary: no failures.

### 5.7 `/quit` does not print the resume hint - **S, open**

What the terminal holds after a prompt and `/quit`, both binaries at 110x36 in the same agent dir:

- original: leaves the session id and
  `To resume this session:` / `dpi --session 01a22683-d67d-7361-9632-a0202f447f68`, then exits 0.
- port: a blank screen. No resume line at all (51 lines of pane difference, all of them this).

The printing code exists (`tui_renderer.rs:4746-4763`, `format_resume_command` in
`commands/resume.rs:37`), so the line is being gated out rather than missing. `format_resume_command`
returns `None` unless all of: stdout is a tty, the manager reports `is_persisted()`, and
`session_file()` names a path that **exists**. In tmux stdout is a tty, so the failing gate is one of the
other two. Ordering points at the file: the exit path formats the hint **before** it sends
`Command::Quit` and joins the agent thread (`tui_renderer.rs:4746-4765`), and a session file is written when
the session persists - so at hint time the path may not exist yet and `session_file().filter(|path|
Path::new(path).exists())` drops it. Flush (or ensure the file) before formatting the hint and the line
appears; the alternative gate is `session_slot.manager()` being `None` for a session that was never named,
which one probe answers.

That is the `FullscreenExitOutput::ResumeHint` path: `exit_preserves_screen(fullscreen, resume_hint)` is
already `true` in the port (`tui_renderer.rs`, tested by `renderer_mode_tests`), so the screen is preserved
- but nothing prints the hint itself. Find where the original writes `To resume this session:` plus the
`dpi --session <id>` line (it is part of `stopInteractiveTui`'s resume-hint branch,
`interactive-mode.ts:1011-1018`) and print it in the port's exit path, through the same `ProgramResumeReporter`
seam the CLI already has (`modes/interactive/program_resume_reporter.rs`).

### 5.4 Fullscreen panicked on the first keystroke - **done (crash), found while testing 4.5**

`/export` typed into the TUI made the port die with

```
thread 'main' panicked at crates/dpi-tui/src/tui.rs:385: RefCell already mutably borrowed
  AltScreen::handle_viewport_input -> AltScreen::size -> TuiBase::columns -> terminal.borrow
  <- poll_terminal_input -> tick -> deliver_event -> forward_input
```

`TuiBase::poll_terminal_input` holds the terminal **mutably** for the whole input pass, and the
alternate screen's viewport handling asked the base for columns/rows, which borrowed the same `RefCell`
again. Since fullscreen is the default mode, any keystroke could hit it - the regular screen never did,
which is why no test caught it.

Fix: `TuiBase` caches the size a frame was drawn at (`cached_size`, set in `draw`, where no input pass is
in progress) and `columns`/`rows` answer from it, with a regression test that borrows the terminal
mutably and then asks for the size (`tui::tests::the_size_answers_while_the_terminal_is_borrowed`).

Driven live afterwards with real keystrokes at 110x36: a prompt and its reply, `PageUp`/`PageDown`/`End`/
`Home`, character editing (`Left`/`Right`/`Backspace`/`C-a`/`C-e`/`Tab`/`Escape`), `/help`, `C-c`, `/quit`
- the process survived every step, and `/export` from inside it writes its document (285,294 bytes for a
three-message session).

The lesson worth keeping: the fullscreen slice passed its tests and matched the original's frames while
being unusable for a user, because no test sent input to an `AltScreen`. Frame comparison cannot see the
input path.

### 5.0 The status dock's position was a mode difference, not a layout bug - **closed**

Measured at 110x36, the original with `--tui-mode regular` docks the status block immediately after the
content (rows 22-26), exactly as the port's regular mode did. The bottom-anchored dock (rows 32-36) is
the original's **default fullscreen** frame. The divergence was that the port defaulted to regular while
the original's default is fullscreen (`settings-manager.ts:1265-1273`, `settings-defaults.ts:66-70`).

After 5.3 landed, both binaries at 110x36 with no flags produce **identical** frames (36 rows, including
the `tmux extended-keys` warning). The one remaining difference is in the explicitly-requested regular
mode: one blank line sits at row 18 on the original and row 23 on the port, i.e. the regular renderer
clears one row more before docking.

### 5.3 `fullscreen` is a renderer mode - **done**

The setting (and `--tui-mode`, which wins) picks between the inline renderer and the alternate-screen one,
as the original's `createInteractiveTui` does; fullscreen installs a persistent layout root and holds the
alternate screen for the session; `/settings` reports the mode the renderer actually uses and reapplies
a change; exit stops with `preserve_screen` only for `fullscreen` + `resume-hint`, and switches a
fullscreen renderer to the regular one for `transcript` (`interactive-mode.ts:1011-1018`).
`fullscreenCopyOnSelect` and `fullscreenWheelScrollLines` reach the alternate screen.
`modes/interactive/tmux_keyboard.rs` is `checkTmuxKeyboardSetup` (`interactive-mode.ts:1396-1445`): only
when `TMUX` is set, `tmux show -gv extended-keys` and `-gv extended-keys-format` with a 2 s timeout each,
no answer meaning no warning.

Verification: `tests` for the mode decision (default, explicit regular, unknown value), the flag winning
over the setting, the `/settings` row and the four exit combinations
(`tui_renderer::renderer_mode_tests`), plus the live 110x36 comparison above - fullscreen frames identical,
regular frames one blank line apart.

### 5.1 `/share` is mounted in the renderer - **done, Radius upload still absent**

The driver builds the real `SessionShareContext` (session manager from `SessionSlot`/`AppStore`, the
session's system prompt and tool list, `SystemGh`, `export_session_html` over the live manager, the
destination from `sessionShareDestination`) and `FlowUi` maps onto `State::selector` and
`viewport.push_info`. Verified live under tmux: with no `gh` login it answers
`Error: GitHub CLI is not logged in. Run 'gh auth login' first.`, with `gh` logged in it exported the
document and printed `Share URL: …` / `Gist: …`, and on a session with no conversation it answers
`Error: Failed to export session: Nothing to export yet - start a conversation first` - all three
identical to the original's.

Still absent: the Radius arm, for the two reasons below; `radius` answers
`Radius authentication is not configured. Run '/login radius' first.` and `auto` falls through to the
gist, which is the original's no-credential behaviour. The hooks it needs are the async credential read
(`ModelRuntime::get_auth`, which the sync UI thread cannot await) and `POST {gateway}/v1/artifacts`.

### 5.2 `/bug` is mounted in the renderer - **done, report upload still absent**

`State::bug_run`, `pending_bug`, `pending_bug_summary`, `Command::BugSummary`/`Update::BugSummary`
(parked and resumed outside the `RefCell` borrow), `FlowHost` implementing both `FlowUi` and
`BugReportHost`, and `start_bug` building the report from the live session (system prompt, tools,
message count, model, thinking level, provider description), both settings documents, and the
extension list with each extension's own provenance and `hidden` flag. The model summary runs on the
agent thread through the session's own auth and transport (`generate_bug_report_summary`, the
original's prompt, instruction text, 4096-token cap and failure lines).

Verified live under tmux: `/bug` opens `Report a bug` / `What went wrong? (optional)`, Enter moves to
`Include the session transcript?`, Escape and Ctrl+C both report `Bug report cancelled` and return the
editor. Still absent: `core/bug-report-upload.ts`, so an upload choice reports `UPLOAD_UNAVAILABLE` and
offers the zip the original offers; and the summary request has no cancel signal, so Escape during it
cannot abort (the port's existing `BorderedLoader` limitation).

### 5.3 Fullscreen mode is not ported - **M**

- Port: `modes/interactive/tui_renderer.rs:1720` - "the port's renderer runs the regular layout only;
  fullscreen is not ported", and the settings menu is told `TuiMode::Regular` whatever the setting says.
- Original: the `fullscreen` setting switches `dpi-tui`'s alternate-screen layout; `dpi-tui` has it
  (`crates/dpi-tui/src/tui_alt_screen.rs`).
- Files: `modes/interactive/tui_renderer.rs` (layout choice at startup and on a settings change),
  `modes/interactive/components/settings_menu.rs` (report the real mode).
- Sized after reading both sides: this is bigger than the one-line setting it looks like. The original's
  fullscreen is a *renderer mode* with its own lifecycle, not a flag on the regular one:
  `renderer.mode === "fullscreen"` decides `startInteractiveTui` (a persistent `fullscreenLayoutRoot`
  set through `tui.setLayoutRoot`), `stopInteractiveTui` (whether the alternate screen is preserved or
  the transcript is dumped on exit, `FullscreenExitOutput`), and it carries its own
  `fullscreenCopyOnSelect` / `fullscreenWheelScrollLines` settings (`interactive-mode.ts:550`,
  `:739`, `:1006`, `:1011`). `dpi-tui` has the pieces (`crates/dpi-tui/src/tui_alt_screen.rs`:
  `AltScreen`, `alt_screen_with_options`, `set_layout_root`, `set_mouse_enabled`,
  `alt_screen_is_active`), so the work is a mode switch in the renderer plus the layout root and the
  exit behaviour, and the settings menu reporting the real mode. Verify by running both binaries with
  `fullscreen` on and off and comparing the frame layout and what the terminal holds after `/quit`.

### 5.4 The model selector reports itself unavailable when the catalog is empty - **S**

- Port: `modes/interactive/tui_renderer.rs:3626`.
- Cause: 1.1/1.2, now done - there was nothing to list. The message is the original's behaviour for a
  session with no models at all (no credential, no `models.json`); an empty list for a configured
  provider is not.

---

## 6. Tools

### 6.1 The `read` tool's image branch - **done**

- `core/tools/read.rs` now reads the file as bytes, runs `process_image` with the selected model's
  resize profile (`ctx.model.inputLimits.images.resize`, falling back to the tool's own
  `resizeOptions`), and answers the text note plus the image block, or the omission note. It sets
  `details.imageUnsupportedByModel` when the model takes no image input, and `structuredContent` is
  the image form codemode's `image()` accepts.
- The model reaches the tool through `ExtensionToolContext::selected_model`
  (`extensions/tool_definition.rs`), a `ToolModel` carrying the id, provider, input modalities and
  `inputLimits`. Original: `packages/coding-agent/src/core/tools/read.ts:270`-`290`.
- Oracle: `tests/fixtures/coding_agent_images.json`'s `readToolCases` runs the original's `read.ts`
  for a plain PNG/JPEG, a resized PNG, a converted BMP, an undecodable PNG, a model that takes no
  images and no context at all; `tests/coding_agent_images.rs` compares the blocks, notes and details.

### 6.2 A prompt's images are processed - **done**

- `core/agent_session/prompt.rs` (`normalize_prompt_images`) decodes each image, runs
  `utils::image_process::process_image` with `image_auto_resize` and the routed model's resize profile
  (`SessionCore::limits_model`, the port's `_limitsModel`), and keeps the converted/resized bytes.
  Original: `packages/coding-agent/src/core/agent-session.ts:2152`.

---

## 7. The CLI

### 7.1 `dpi auth login` runs the real flow - **done**

`cli/stdin_login_terminal.rs` supplies the `LoginTerminal` a process runs on its own stdin: questions
read a line, secrets read stdin in raw mode through `dpi_tui::raw_mode` (so nothing echoes) and restore
it on `finish`, and `interactive` is the original's `process.stdin.isTTY`. `entry.rs` installs it with
a device id from `SettingsManager::get_or_create_device_id` (new: the `deviceId` key, created and
persisted the first time, as `settings-manager.ts:1091` does). The auth runtime now carries the built-in
provider catalog and composes it, so a provider is found rather than reported unknown.

Verified against the original for three non-interactive runs - no provider, an unknown provider, and
`anthropic --api-key` - all byte-identical on stderr with the same exit code (1). The interactive path
now runs the real OAuth or API-key login.

### 7.2 The latest-release lookup - **done, one message short**

`utils/version_check.rs` now issues the request the module doc said was unported:
`get_latest_pi_release` / `get_latest_pi_version` over `dpi_ai::http::HttpClient`, with the original's
`fetchWithRetry` rules (`DPI_OFFLINE` answers without asking, a non-2xx status is "no answer" and is not
retried, a transport failure is retried twice, the default 10 s deadline) and its two headers.
`entry.rs` looks the release up for `dpi update` and hands it to the package command, so self-update
runs instead of always reporting "Could not determine latest dpi version".

Verified against the original: with `DPI_OFFLINE=1` and with the network unreachable, `dpi update` output
and exit code are byte-identical. Five tests with a scripted client cover a release body, a refused
status, the retry budget, the single attempt without `retry`, and `DPI_OFFLINE`.

Still short: `getSelfUpdatePlan` throws `Could not determine latest dpi version: <cause>` when the
lookup *throws*; the port's seam carries `Option<LatestPiRelease>`, so a transport failure and an
unhelpful answer both read as the period-terminated sentence.

---

### 7.x The `--mode json` usage is empty while streaming, and two usage members are missing - **done**

Measured with one print-mode turn each side on the same mock provider (`--mode json`, 18 events, same
type sequence, everything else identical after normalising ids and the repository prefix in the docs
section). The port's `message_update` used to report the zero usage record, while the original
reported the provider's parsed usage with `reasoning` and `cost.totalFromProvider`.

Neither side seeds `usage.input` from the prompt. `openai-completions.ts` builds `output.usage` as
all zero (`:326-342`), and only a chunk carrying `usage` replaces it (`:565-567`) with
`parseChunkUsage` (`:1530-1577`); the prompt estimate in `simple-options.ts:28` sizes `maxTokens` and
never reaches `usage`. The 12 tokens in the original's early updates are the original's aliasing: the
provider pushes one mutable `output` object into every event (`openai-completions.ts:399`, `:444`),
the agent loop copies that object when it consumes the event (`agent-loop.ts:443-449`), and the JSON
projection reads `event.message.usage` there (`json-event.ts:56-59`). A fast stream is fully parsed
before the consumer reads the first delta, so every delta shows the final usage; a slow stream shows
zeros until the usage chunk arrives and the final usage on `text_end`. Reproduced both timings against
the original with a mock that delays the usage chunk.

The two members were not a serialisation bug: `reasoning` and `cost.totalFromProvider` are optional
in `types.ts:489` and `:503`, and the original omits them when undefined (its `message_start` carries
neither). They were absent only because the port reported the zero record; `parseChunkUsage` always
sets `reasoning` and `calculateCost` (`models.ts:1289-1308`) always sets `totalFromProvider: false`,
so a parsed usage carries both.

The fix keeps the original's aliasing where it is observable: the stream records the latest pushed
usage and `AssistantMessageEventStream::latest_usage` exposes it, which the agent loop now copies
into `message_update` instead of the event's push-time snapshot. The slow-stream timing is unchanged
(early deltas zero), and the fast stream matches the original byte for byte. The adapter-level
`partial` remains a snapshot and stays in `PARTIAL_ALIASING_CASES`, with the reason recorded at
`openai_completions.ts`'s "`partial` in a streaming event" section. Tests:
`latest_usage_is_the_producer_state_a_behind_consumer_sees`,
`json_mode_reports_the_provider_usage_on_every_streaming_update`, and the recorded case
`update_with_a_provider_reported_usage` in `tests/fixtures/coding_agent_events.json`.

### 7.6 RPC mode does not exit when stdin closes - **S, open**

First live comparison of `--mode rpc` (never measured before): same agent dir, same mock, one request on
stdin - `{"id":"1","type":"prompt","message":"hello"}` - then EOF.

- Content matches: both emit 7 lines with the same event sequence (`response`, `agent_start`, `turn_start`,
  `message_start`/`message_end` for the system message, then for the user message), and the only body
  difference is the system prompt's three documentation paths, which name each repository.
- **Exit differs**: the original exits 0 when stdin reaches EOF; the port keeps running until killed
  (`timeout` had to kill it, exit 124). A supervisor that pipes a request and waits for the process to end
  would hang on the port.

Refined by a second measurement: with **no** request on stdin, both binaries exit 0 at EOF, so the reader
and the loop's end are fine (`modes/rpc/host.rs`'s `StdinInput` thread ends at EOF and closes the channel).
The hang needs an in-flight turn: the request is answered with
`agent_start`, `turn_start`, `message_start`/`message_end` for the system and user messages, and then -
identically on both sides - no assistant message before the stream ends. The original `process.exit(0)`s at
that point; the port waits for the turn it started, which is why it outlives the pipe.

Read the loop (`modes/rpc/rpc_mode.rs:389-416`): on end of input it already does the right thing on paper -
`running.abort_all()`, drain the set, then `host.dispose().await`. So the wait is **not** the pending prompt
task being joined; the suspects are `host.dispose()` (which may await the very turn the abort was meant to
cancel) and anything the aborted turn left holding the process open. Instrument those two and the hang will
name itself; the fix is then to make end of input behave like the original's `process.exit(0)` - dispose
without awaiting work that the exit discards.

## 8. Stale claims that are strings, not comments

Recorded rather than edited, because a `const` or a message is code and its test changes with it:

- `core/model_runtime.rs:76` `COMPOSITION_UNAVAILABLE` - "provider composition requires
  core/provider-composer.ts, which is not ported". Composition is ported (`core/provider_composer.rs`,
  `ConfigComposer`); the real condition is "this caller supplied no composer", which is what
  `PassthroughComposer` means.
- `core/model_registry.rs:63`, `:66`, `:70` - the three refusal strings name `dpi-ai` pieces that now
  exist (1.3-1.5). `core/model_registry.rs:555` asserts two of their substrings.
- `core/agent_session_services.rs:397` - the error a caller sees when it passes no `resource_loader`:
  "core/resource-loader.ts is not ported ...". The module is ported; the message should say the caller
  must supply the sendable view of its loader.
- `extensions/js/api.rs:1012` - a diagnostic reason that still says `needs dpi-ai's Models facade`.

---

## Count

**11 small, 12 medium, 2 large.**

| Size | Items |
| --- | --- |
| S | 1.4, 1.6, 1.8, 1.9, 2.4, 3.1, 3.3, 4.3, 5.1, 5.4, 7.1 |
| M | 1.3, 1.5, 2.1, 2.2, 3.2, 3.4, 3.5, 4.1, 4.2, 5.2, 5.3, 7.2 |
| L | 2.3, 3.6 |

## The two to do first

1. **Compaction and branch summarization (4.1, 4.2)** - the only remaining gap that makes an ordinary
   working session fail outright, and the half that decides *what* to send is already ported and
   oracle-tested; what is missing is one request behind a seam both hosts already implement.
2. **The refusals whose engine is already ported: `/export` (4.3) and `generate_images` (1.4)** - two
   small fixes that each turn a user-visible failure into the original's behaviour, and they remove the
   port's worst kind of dishonesty: a message saying "not ported" about code that is. The `read` tool's
   images (6.1) and prompt images (6.2) are done.
The provider catalog (1.1, 1.2) is no longer on this list: both hosts register all 43 providers from
`dpi-ai`'s generated table, so a fresh install with a credential lists the shipped catalog and
`--model provider/id` resolves the original's endpoint, limits, price and modalities.

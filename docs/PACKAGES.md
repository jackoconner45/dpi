# Package map

> **Historical note (2026-12-02).** This document records the state of the port at the date it was
> written and has only been rebranded for dpi. The current, measured state is
> [WORKLIST.md](WORKLIST.md); where the two disagree, WORKLIST is right.


The dependency graph of the repo, in the order the port has to follow. A package can be ported once
everything to its left is done.

```
dpi-telemetry ─┐
dpi-schema ────┼─> dpi-ai-core ──> dpi-agent ──┐
              │                             ├─> coding-agent ──> apps/p3
dpi-mcp ───────┤                             │
dpi-codemode ──┘                             │
                                            │
chord ──> durable ──> env ──────────────────┘
```

Measured from the TypeScript sources. Three columns, because they were being conflated:

- **src** is `packages/<pkg>/src` only - the code that has to be ported.
- **with tests** adds `test/`, which the port does not carry: its tests are the recorded oracles.
- **Rust** is the port's own `crates/<pkg>/src`, which is larger than the source because every
  struct, error variant and doc comment is explicit.

| Package | src | with tests | Rust | State |
| --- | --- | --- | --- | --- |
| `tui` | 20,410 | 42,453 | 46,855 | **complete** |
| `marked + cjk-friendly` | 3,000 | — | 7,558 | **complete** |
| `telemetry` | 1,630 | 2,703 | 4,539 | **complete** |
| `schema` | 4,852 | 8,847 | 32,677 | **complete** |
| `mcp` | 4,935 | 8,497 | 11,336 | **complete** |
| `ai (types + utils)` | 1,602 | — | 9,008 | **complete** |
| `codemode` | 3,051 | 5,220 | 3,942 | **complete** |
| `agent` | 2,549 | 6,878 | 6,645 | **complete** |
| `ai (providers)` | 29,633 | 81,986 | 146k | landing: 11 of ~14 adapters done, plus 4 partial:  `mistral`, `pi-messages`, `openai-completions`, `anthropic-messages`, `openai-responses`, `google-generative-ai`, `google-vertex`, `azure-openai-responses` (+ its endpoint rules), `pi-decision`, `openai-decisions` and `llama-cpp-classify` (+ the shared `classifier` types); `openai-codex-responses` (URL + retry policy), `bedrock-converse-stream` (capabilities, stop reasons, errors), `lazy` (setup-failure message), `system-one-shared` (wire request + `noul` mapping) |
| `env` | 2,573 | 4,549 | — | needs chord + durable |
| `evals` | 1,447 | 2,277 | — | CI tooling; depends on coding-agent |
| `durable` | 35,915 | 99,107 | — | not started |
| `chord` | 70,548 | 189,259 | 16,497 | foundation + delta (ops, pieces, tracker, watch) + documents; see `crates/chord/docs/STATUS.md` |
| `coding-agent` | 79,258 | 189,243 | 105k | the non-TUI half is ported: migrations, the HTML export, package management, the resource loader, the extension contract and loader, and the bundled MCP/llama/codemode/tool-search extensions all have counterparts, each with an oracle. What remains is the interactive mode (`modes/interactive/*`), the CLI entry points (`main`, `index`, `cli/*`), and the image pipeline (a documented pixel-level reduction). See `crates/dpi-coding-agent/docs/STATUS.md` |
| `apps/p2` | 28,929 | 88,001 | — | not started |
| `apps/p3` | 3,248 | 7,592 | — | not started |

**Where the port stands, measured.** The port covers roughly 120,000 of the 218,337 TypeScript source
lines in scope (durable excluded): about 55% of the packages, with `tui`, `schema`, `telemetry`, `mcp`,
`agent`, `codemode`, `env` and the `ai` type surface complete, `ai`'s providers nearly complete, and
`coding-agent` split between a ported non-TUI half and an interactive half still in progress. That number understates the work done, because the port
started with the hardest to verify (the TUI's renderers, the schema validator against the official
conformance suite, the JS sandbox) and those are the modules every later package calls. It is also
the honest denominator: `chord` alone is 70,548 lines and `coding-agent` 79,258.

## Why this order

- `schema` and `telemetry` have **no** dependencies, so nothing blocks them and two packages depend
  on each.
- `ai` needs both, and `agent` needs `ai`. `agent` only consumes `ai`'s *types* and a handful of
  runtime helpers (`utils/transcript.ts`, `validation.ts`, `identity.ts`, `event-stream.ts`), so
  `dpi-ai-core` carries the type surface plus those helpers before the 28k lines of provider
  implementations - that unblocks `agent` without waiting.
- `mcp` and `codemode` are leaves (their only npm dependencies are `cross-spawn` and
  `quickjs-wasi`), so they can go in parallel with everything above.
- `coding-agent` depends on six packages, so it comes last; `chord`/`durable`/`env` are a separate
  branch that `coding-agent` does not need.

## Per-package notes

- **`tui`** — see `docs/PLAN.md`. Its oracle approach (generate expectations by running the
  original, then prove the fixture is load-bearing) is the pattern every later package follows.
- **`schema`** — ships the official JSON-Schema-Test-Suite as a fixture (1.6 MB, drafts 2020-12
  and 7). Conformance against that suite, with the same documented exceptions, is the acceptance
  test.
- **`telemetry`** — a callback/trait contract plus an in-memory reference store and a text renderer.
  Everything observable is oracle-able.
- **`mcp`** — JSON-RPC over stdio/HTTP. The wire envelopes are the contract, so those are what the
  oracle records. Needs an async runtime; that decision is documented in the crate.
- **`ai`** — 28k LOC of provider clients. `dpi-ai-core` carries the type surface and the runtime
  helpers `agent` consumes; the providers are mechanical per-provider HTTP and can be done one at a
  time later. `utils/streaming-json.ts` (`ToolCallArgumentsStream`) is the one helper `agent` imports
  that stays with the providers, because it exists to reassemble their streamed tool-call text.
- **`codemode`** — runs model-written JavaScript in QuickJS compiled to WebAssembly. The port embeds
  `rquickjs`, which vendors the same engine family (quickjs-ng) as C sources: the one C build in the
  workspace, and the reason every engine-produced string in the oracle matches byte for byte. The
  prelude is shipped verbatim, so the JavaScript half of the package is the original's text, not a
  rewrite; what differs is the transport (a native thread and channels instead of a wasm worker), the
  absence of the deterministic `start()` mode, and the absence of the `remote`/`cloudflare` backends,
  each documented in the crate.
- **`chord` / `durable`** — the largest and most intricate packages, and the only ones with a design
  document (`packages/chord/docs/`) that the port must follow rather than merely mirror.
- **`coding-agent`** — started, and deliberately partial. Two dependency subtrees are out of scope and
  so is everything that reaches them: `dpi-tui` (93 modules, 39,622 lines, the interactive mode and
  its 22k lines of components) and `dpi-codemode` (the codemode extension). A third exclusion is the
  19 modules that call `dpi-ai`'s `Models` dispatch facade or its auth types, neither of which is
  ported; those are `dpi-ai` work, not `coding-agent` work, and stubbing them would let a caller
  compile against behaviour that does not exist. That leaves 90 modules / 10,535 lines to
  port, and `crates/dpi-coding-agent/src/lib.rs` lists all three sets by name: `PENDING`, `EXCLUDED`
  with its `Reason`, and ported. `tests/excluded.rs` computes the closures from the TypeScript tree
  and fails if a module is in none of them, or if a listed reason has gone stale — so "not ported"
  cannot become a silent gap.

## Known deviations, per crate

A deviation is a place where the port cannot be the original and says so, rather than a bug. Each
is documented at the point it occurs; collected here so a later pass can find them.

| Crate | Difference | Why it cannot match |
| --- | --- | --- |
| `dpi-tui` | no native clipboard / `flattenLines` absent | a Node N-API addon and V8 rope flattening have no Rust counterpart; the clipboard is a trait with command backends instead |
| `dpi-schema` | `typebox-static.ts` not ported | `Static<S>` is a compile-time type function; a Rust caller already has a type |
| `dpi-schema` | V8's `JSON.parse` error text | the message comes from the engine; the decision and the reported path match |
| `dpi-ai-core` | `parse_json_with_repair`'s error wording | same reason; success/failure and the `Received arguments:` block match |
| `dpi-codemode` | engine version 0.16 vs 0.17, host timezone, wall-clock interrupts | wasm QuickJS cannot be reused; its interrupt budget needs no timer, and a Rust host always has one |
| `dpi-mcp` | ordered `Json` wire type | `serde_json`'s map sorts, so field order needs a type that preserves it |
| `dpi-ai` | `AssistantMessageEvent.partial` is the state at push time | the original pushes a *reference* into every event and its async queue copies only on dequeue, so a recorded `partial` carries the accumulated text, usage and stop reason the turn wrote after the event was pushed. Matching it means `Rc<RefCell<AssistantMessage>>` in the shared streaming type for every provider. Named per scenario in `PARTIAL_ALIASING_CASES` (7 of 19 Mistral, 9 of 29 openai-completions, 0 of 33 anthropic-messages, whose recorded events the port reproduces exactly), asserted exactly so the gap cannot grow |
| `dpi-ai` | the `openai` SDK's request construction is reproduced, not imported | the adapter talks through the SDK, whose URL join, `Headers` merge and `x-stainless-*` telemetry are observable in a request. Reproducing them keeps the body and header record byte-comparable; the SDK's `x-stainless-*` values come from the caller's `Runtime` because the SDK reads `process.platform`/`arch`, which a library must not read |
| `dpi-ai` | the `anthropic-messages` adapter's workload identity federation is not ported | the SDK performs the OIDC exchange over its own HTTP client and caches the token; a model configured for it fails with a message naming the unsupported path instead of a fabricated request |
| `dpi-ai` | an Anthropic SSE parse failure reports a different engine sentence | the original's text is V8's (`Unexpected token 'n', "{not json" is not valid JSON`); the event name and the quoted `data=…; raw=…` frame match, and `PARSE_ERROR_CASES` names the scenario |
| `dpi-ai` | `AnthropicOptions.client` is absent | injecting a live SDK client is a hook, not data, and there is no SDK to inject |
| `coding-agent` | `dpi_ai_core::CancelToken` replaces the DOM `AbortSignal` in `utils/abort.ts` and `utils/sleep.ts` | the token is a one-way flag with no listener registry or waker, so a cancel-aware wait polls it every 10 ms; a cancelled race drops the future instead of leaving a promise to settle unseen, and it cannot carry a caller-supplied `signal.reason` |
| `coding-agent` | `utils/mime.ts`'s file entry point is synchronous | `tokio`'s `fs` feature is not enabled for this crate, so the header read is one `std::fs` read on the caller's thread; the byte-level decision is the same function as the in-memory one |
| `coding-agent` | the file mutation queue is a per-key `tokio::sync::Mutex`, not a promise chain | key resolution is a blocking canonicalize, so registration is synchronous and there is no await between reading the registry and replacing its entry; the entry is dropped when the last waiter releases it |
| `coding-agent` | `utils/shell.ts` signals through `kill(1)`, and `get_shell_env` takes the bin directory | `libc` is not a dependency and `unsafe` is denied; `getBinDir()` lives in `config.ts`, which is a different pending module. The `which`/`where` lookup also has no timeout, because `std::process` has none |
| `coding-agent` | `core/tools/path-utils.ts` omits the NFD variant | producing a decomposed filename needs Unicode tables this crate has no dependency for; the narrow no-break space and curly-apostrophe variants are plain character replacements and are kept |
| `coding-agent` | the HTML export's CSS declares its theme variables in name order | `get_resolved_theme_colors` is a `BTreeMap` here, so the declaration block is sorted where the original's follows the theme JSON document. Every declaration and every other byte of the document is compared: `coding_agent_export_html` hashes the document with the block sorted on both sides, and compares all 67 declarations by name |
| `coding-agent` | the export takes its templates from the caller (`ExportTemplates::from_dir`) | the original resolves them from its own package directory (`getExportTemplateDir`); a library here is handed the directory, the same split `config.rs` makes for every package-derived path |
| `coding-agent` | `migrations.ts` returns the lines it would print | the crate owns no stdout route (`output_guard.rs`); the text is the original's minus its chalk escapes, and `coding_agent_migrations` compares the tree, the modes and the lines |
| `coding-agent` | the session store re-reads a stored `message` through the ordered JSON value | `serde_json` sorts an object's members, and an export or a rewrite must reproduce the file's own order; the entry parser keeps every other field as it was |
| `coding-agent` | `utils/child-process.ts` collects the child's pipes into the wait's result | a Rust `AsyncRead` cannot be shared with a caller's `data` listeners; the idle-grace rule after exit and the exit code are the same. `cross-spawn` has no counterpart, so Windows callers must invoke `cmd /C` themselves |

## Adding a package

1. Read the whole source package, not excerpts.
2. Create `crates/<name>`, add it to the root `Cargo.toml` members.
3. Port module by module, generating an oracle suite for each as you go.
4. Add the suite to `tools/verify-oracles.sh` and confirm it is not vacuous.
5. Update the table above.

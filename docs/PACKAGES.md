# Package map

The dependency graph of the repo, in the order the port has to follow. A package can be ported once
everything to its left is done.

```
pi-telemetry ─┐
pi-schema ────┼─> pi-ai-core ──> pi-agent ──┐
              │                             ├─> coding-agent ──> apps/p3
pi-mcp ───────┤                             │
pi-codemode ──┘                             │
                                            │
chord ──> durable ──> env ──────────────────┘
```

Measured from the TypeScript sources (`packages/*/src`). The Rust column is the port's own size,
which is larger than the source because Rust makes every struct, error variant and doc comment
explicit.

| Package | LOC | Files | Ported to | Rust LOC | State |
| --- | --- | --- | --- | --- | --- |
| `tui` | 20,410 | 40 | `crates/pi-tui` | 45,706 | **complete** |
| `marked` (+cjk-friendly) | 3,000 | 2 | `crates/pi-tui-marked` | 7,558 | **complete** |
| `telemetry` | 1,630 | 8 | `crates/pi-telemetry` | 4,539 | **complete** |
| `schema` | 4,852 | 43 | `crates/pi-schema` | 32,677 | **complete** |
| `mcp` | 4,935 | 30 | `crates/pi-mcp` | 11,336 | **complete** |
| `ai` (types + utils) | 1,602 | 7 | `crates/pi-ai-core` | 9,008 | **complete** |
| `codemode` | 3,051 | 17 | `crates/pi-codemode` | 3,942 | **complete** |
| `agent` | 2,549 | 6 | `crates/pi-agent` | 6,645 | **complete** |
| `ai` (providers) | 28,691 | 214 | `crates/pi-ai` | — | 1 of ~14 providers; see below |
| `env` | 2,573 | 9 | — | — | needs `chord` + `durable` |
| `evals` | 1,447 | — | — | — | later |
| `durable` | 35,915 | — | — | — | later |
| `chord` | 70,548 | — | — | — | later |
| `coding-agent` | 79,258 | — | — | — | last of the packages |
| `apps/p2` | 171,471 | — | — | — | not started |
| `apps/p3` | 44,353 | — | — | — | not started |

## Why this order

- `schema` and `telemetry` have **no** dependencies, so nothing blocks them and two packages depend
  on each.
- `ai` needs both, and `agent` needs `ai`. `agent` only consumes `ai`'s *types* and a handful of
  runtime helpers (`utils/transcript.ts`, `validation.ts`, `identity.ts`, `event-stream.ts`), so
  `pi-ai-core` carries the type surface plus those helpers before the 28k lines of provider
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
- **`ai`** — 28k LOC of provider clients. `pi-ai-core` carries the type surface and the runtime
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

## Known deviations, per crate

A deviation is a place where the port cannot be the original and says so, rather than a bug. Each
is documented at the point it occurs; collected here so a later pass can find them.

| Crate | Difference | Why it cannot match |
| --- | --- | --- |
| `pi-tui` | no native clipboard / `flattenLines` absent | a Node N-API addon and V8 rope flattening have no Rust counterpart; the clipboard is a trait with command backends instead |
| `pi-schema` | `typebox-static.ts` not ported | `Static<S>` is a compile-time type function; a Rust caller already has a type |
| `pi-schema` | V8's `JSON.parse` error text | the message comes from the engine; the decision and the reported path match |
| `pi-ai-core` | `parse_json_with_repair`'s error wording | same reason; success/failure and the `Received arguments:` block match |
| `pi-codemode` | engine version 0.16 vs 0.17, host timezone, wall-clock interrupts | wasm QuickJS cannot be reused; its interrupt budget needs no timer, and a Rust host always has one |
| `pi-mcp` | ordered `Json` wire type | `serde_json`'s map sorts, so field order needs a type that preserves it |
| `pi-ai` | `AssistantMessageEvent.partial` is the state at push time | the original pushes a *reference* into every event and its async queue copies only on dequeue, so a recorded `partial` carries the accumulated text, usage and stop reason the turn wrote after the event was pushed. Matching it means `Rc<RefCell<AssistantMessage>>` in the shared streaming type for every provider. Named per scenario in `PARTIAL_ALIASING_CASES` (7 of 19 Mistral), asserted exactly so the gap cannot grow |

## Adding a package

1. Read the whole source package, not excerpts.
2. Create `crates/<name>`, add it to the root `Cargo.toml` members.
3. Port module by module, generating an oracle suite for each as you go.
4. Add the suite to `tools/verify-oracles.sh` and confirm it is not vacuous.
5. Update the table above.

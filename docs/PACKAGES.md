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

Measured from the TypeScript sources. Three columns, because they were being conflated:

- **src** is `packages/<pkg>/src` only - the code that has to be ported.
- **with tests** adds `test/`, which the port does not carry: its tests are the recorded oracles.
- **Rust** is the port's own `crates/<pkg>/src`, which is larger than the source because every
  struct, error variant and doc comment is explicit.

| Package | src | with tests | Rust | State |
| --- | --- | --- | --- | --- |
| `tui` | 20,410 | 42,453 | 45,706 | **complete** |
| `marked + cjk-friendly` | 3,000 | — | 7,558 | **complete** |
| `telemetry` | 1,630 | 2,703 | 4,539 | **complete** |
| `schema` | 4,852 | 8,847 | 32,677 | **complete** |
| `mcp` | 4,935 | 8,497 | 11,336 | **complete** |
| `ai (types + utils)` | 1,602 | — | 9,008 | **complete** |
| `codemode` | 3,051 | 5,220 | 3,942 | **complete** |
| `agent` | 2,549 | 6,878 | 6,645 | **complete** |
| `ai (providers)` | 29,633 | 81,986 | 66k | 3 of ~14 (`mistral`, `pi-messages`, `openai-completions`) |
| `env` | 2,573 | 4,549 | — | needs chord + durable |
| `evals` | 1,447 | 2,277 | — | CI tooling; depends on coding-agent |
| `durable` | 35,915 | 99,107 | — | not started |
| `chord` | 70,548 | 189,259 | 12,058 | foundation + delta (ops, pieces, tracker, watch); see `crates/chord/docs/STATUS.md` |
| `coding-agent` | 79,258 | 162,728 | 1,547 | started: 11 of 90 planned modules; the 176 that reach `pi-tui`/`pi-codemode`/the missing `pi-ai` facade are excluded, see `crates/pi-coding-agent/src/lib.rs` |
| `apps/p2` | 28,929 | 88,001 | — | not started |
| `apps/p3` | 3,248 | 7,592 | — | not started |

**Where the port stands, measured.** 58,740 of the 261,403 TypeScript source lines are ported -
22% of the packages, by the measure above. That number understates the work done, because the port
started with the hardest to verify (the TUI's renderers, the schema validator against the official
conformance suite, the JS sandbox) and those are the modules every later package calls. It is also
the honest denominator: `chord` alone is 70,548 lines and `coding-agent` 79,258.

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
- **`coding-agent`** — started, and deliberately partial. Two dependency subtrees are out of scope and
  so is everything that reaches them: `pi-tui` (93 modules, 39,622 lines, the interactive mode and
  its 22k lines of components) and `pi-codemode` (the codemode extension). A third exclusion is the
  19 modules that call `pi-ai`'s `Models` dispatch facade, its auth types or `cache-warming`, none of
  which are ported; those are `pi-ai` work, not `coding-agent` work, and stubbing them would let a
  caller compile against behaviour that does not exist. That leaves 90 modules / 10,535 lines to
  port, and `crates/pi-coding-agent/src/lib.rs` lists all three sets by name: `PENDING`, `EXCLUDED`
  with its `Reason`, and ported. `tests/excluded.rs` computes the closures from the TypeScript tree
  and fails if a module is in none of them, or if a listed reason has gone stale — so "not ported"
  cannot become a silent gap.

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
| `pi-ai` | `AssistantMessageEvent.partial` is the state at push time | the original pushes a *reference* into every event and its async queue copies only on dequeue, so a recorded `partial` carries the accumulated text, usage and stop reason the turn wrote after the event was pushed. Matching it means `Rc<RefCell<AssistantMessage>>` in the shared streaming type for every provider. Named per scenario in `PARTIAL_ALIASING_CASES` (7 of 19 Mistral, 9 of 29 openai-completions), asserted exactly so the gap cannot grow |
| `pi-ai` | the `openai` SDK's request construction is reproduced, not imported | the adapter talks through the SDK, whose URL join, `Headers` merge and `x-stainless-*` telemetry are observable in a request. Reproducing them keeps the body and header record byte-comparable; the SDK's `x-stainless-*` values come from the caller's `Runtime` because the SDK reads `process.platform`/`arch`, which a library must not read |

## Adding a package

1. Read the whole source package, not excerpts.
2. Create `crates/<name>`, add it to the root `Cargo.toml` members.
3. Port module by module, generating an oracle suite for each as you go.
4. Add the suite to `tools/verify-oracles.sh` and confirm it is not vacuous.
5. Update the table above.

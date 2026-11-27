# Package map

The dependency graph of the repo, in the order the port has to follow. A package can be ported once
everything to its left is done.

```
pi-telemetry ─┐
pi-schema ────┼─> pi-ai ──> agent-core ──┐
              │                          ├─> coding-agent ──> apps/p3
pi-mcp ───────┤                          │
pi-codemode ──┘                          │
                                         │
chord ──> durable ──> env ───────────────┘
```

Measured from the TypeScript sources (`packages/*/src`):

| Package | LOC | Files | Ported to | State |
| --- | --- | --- | --- | --- |
| `tui` | 20,410 | 40 | `crates/pi-tui` | **complete** |
| `marked` (+cjk-friendly) | 3,000 | 2 | `crates/pi-tui-marked` | **complete** |
| `telemetry` | 1,630 | 8 | `crates/pi-telemetry` | **complete** |
| `schema` | 4,852 | 43 | `crates/pi-schema` | **complete** |
| `mcp` | 4,935 | 30 | `crates/pi-mcp` | **complete** |
| `ai` (types + utils) | 1,602 | 7 | `crates/pi-ai-core` | **complete** |
| `agent` | 2,549 | 6 | — | next (needs `pi-ai-core` + `pi-schema`) |
| `codemode` | 3,051 | 17 | `crates/pi-codemode` | **complete** |
| `ai` (providers) | 28,691 | 214 | — | later |
| `env` | 2,573 | 9 | — | needs `chord` + `durable` |
| `evals` | 1,447 | — | — | later |
| `durable` | 35,915 | — | — | later |
| `chord` | 70,548 | — | — | later |
| `coding-agent` | 79,258 | — | — | last of the packages |
| `apps/p2` | 171,471 | — | — | not started |
| `apps/p3` | 44,353 | — | — | not started |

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

## Adding a package

1. Read the whole source package, not excerpts.
2. Create `crates/<name>`, add it to the root `Cargo.toml` members.
3. Port module by module, generating an oracle suite for each as you go.
4. Add the suite to `tools/verify-oracles.sh` and confirm it is not vacuous.
5. Update the table above.

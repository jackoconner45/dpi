# Divergence register

> **Historical note (2026-12-02).** This document records the state of the port at the date it was
> written and has only been rebranded for dpi. The current, measured state is
> [WORKLIST.md](WORKLIST.md); where the two disagree, WORKLIST is right.


Every place the port deliberately behaves differently from `/home/malachi/dpi`, with the reason and
what would have to change to close it. Anything not in this file is a bug, not a divergence. Review
before claiming parity: `docs/WORKLIST.md` is the work list, this is the list of decisions.

## Intentional parity: original bugs the port reproduces

| Behaviour | Where | Why |
| --- | --- | --- |
| An extension command whose `getArgumentCompletions` returns a row that exactly matches the typed argument consumes the first Enter instead of submitting; a second Enter runs it | `crates/dpi-tui/src/components/editor.rs` (`confirm_autocomplete`), verified by `tools/parity/check-completions.sh` | It is what the original does (`packages/tui/src/components/editor.ts:784-789,2450-2462`). "Identical" was chosen over "fixed"; fixing it here would make the port diverge on a keystroke users may depend on. |

## Platform substitutions (no Node runtime)

| Area | Port | Original | Why it cannot be identical |
| --- | --- | --- | --- |
| Module loading | QuickJS ES modules + `rquickjs` loader; `.ts` files go through `type_erasure.rs` (oxc) | `jiti` (Node) | No Node process. Type erasure is not transpilation: a `.ts` extension using `enum`, a runtime namespace, a parameter property or a decorator is refused with the eraser's message instead of being compiled. |
| `node:native` addons | not served | `require` of a compiled `.node` addon | A pure-Rust binary has no Node ABI. No extension in the installed, bundled or example sets uses one. |
| `undefined` for TS-only types | absent members | TypeScript types (`ExtensionAPI`, `Theme`, …) | No run-time value exists upstream either. |

## Proprietary endpoints, stubbed until a server exists

These are dpi's own services. The local half works; the remote half answers an honest failure rather
than fabricating success. Wiring them later means replacing one arm each.

| Feature | Port behaviour | Original | Close by |
| --- | --- | --- | --- |
| `/bug` upload | builds the same local bundle and uploads it to Pi's endpoint through the ported `bug_report_upload`; when no endpoint answers, or no Radius token is available, it reports `UPLOAD_UNAVAILABLE` and offers the zip | POSTs to `pi.dev` with the same body | no dpi server exists to point at |
| `/update` self-update of a managed install | refuses instead of running `npm install -g` on a pi.dev-managed tree | `pi.dev/api/installer/releases` | implementing the installer API |
| `/share` Radius arm | falls through to the gist arm when the gateway is unreachable | `radius` gateway artifacts | a gateway endpoint |
| radius provider catalogue refresh | static baseline for the default gateway; a custom gateway has no models until refresh is wired | gateway `/models` | wiring `refresh_models` for radius |
| OpenRouter catalogue personalisation | lists the full public catalogue | `models/user` per key | a keyed catalogue request |
| telemetry observer | ported schema and `observeModelRequest`; no exporter configured by default | OTLP/metrics exporters | configuring an exporter |

## Measured, accepted differences

| Difference | Evidence | Reason |
| --- | --- | --- |
| The `docs` system-prompt section names the port's own checkout (`/home/malachi/rust-dpi/...`) | `tools/parity/rpc_compare.sh` normalises each side's root | The correct documentation path for the binary that is running; normalised in the harness so the rest of the section is still compared. |
| A compaction card on resume vs a plain info line | fixed in `1fa3fe9`; the card is now constructed | Was a bug, kept here as history of the check. |

## Open, found by the testing pass (docs/TEST-REPORT.md §2)

| Difference | Effect | Where |
| --- | --- | --- |
| `/bug`'s report lists auto-discovered user extensions as `source: "local"` where the original says `"auto"`, and omits the four `builtin:*` rows | metadata only; the local bundle, its screens and the other report fields match | `DefaultResourceLoader::apply_extension_source_info` / `default_source_info_for_path`; built-ins are dropped before loading (F4) |
| The active extension-tool set after a resume differs: the port has the six `pi-goal-x` tools, the original has `subagent_supervisor`; entry counts differ by one | a resumed session's declared/exported tool list differs; needs a `registerTool` activation-policy investigation | F6 in the report; `check-export.sh` reports it as a note |

## Fallbacks that are narrower than the original SDKs

| Area | Port | Original | Effect |
| --- | --- | --- | --- |
| Vertex auth | explicit API key, or a documented `ADC_UNAVAILABLE` failure | `google-auth-library` ADC (gcloud file, `GOOGLE_APPLICATION_CREDENTIALS`, metadata server) | a GCP deployment that relies on ADC cannot authenticate |
| Anthropic workload identity federation | refuses with a message naming the unsupported path | OIDC token exchange | WIF deployments cannot authenticate |
| Bedrock credentials | static keys and the shared credentials file | SSO, assume-role/web-identity, `credential_process`, IMDS/container | those deployments cannot authenticate |
| Bedrock signing | SigV4 without clock-skew correction or a signing-key cache | SDK signer | a skewed clock fails where the SDK retries |
| codemode concurrency | every execution on its own thread; `DPI_CODEMODE_MAX_WORKERS` is not read | a bounded worker pool with a 60 s wait | parallel codemode scripts are not throttled |
| image pipeline | a documented pixel-level reduction for terminal images | the original's exact encoder | image rendering is not byte-identical at the pixel level |

Each of these is a candidate to close; none is silently dropped.

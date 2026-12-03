# dpi-evals port: gaps and deviations

`@dpi/evals` v1.6.1 (`packages/evals`, private CI tooling) is ported into `dpi-evals`.
Nothing is silently dropped; this file records exactly what is **not** ported and why, plus the
intentional Rust-shape deviations. The summary also lives in `src/lib.rs`.

Source modules (`packages/evals/src`): `cli.ts`, `docker.ts`, `harness.ts`, `plan.ts`, `report.ts`.
Tests (`packages/evals/test`): `plan.test.ts`, `report.test.ts`, `comparison.test.ts`,
`harness.test.ts`, `acme-server.test.ts`, `configured-runtime.test.ts`. (The last two test
`packages/evals/evals/*.ts`, not `src`.)

## Hard blocker 1: `vitest-evals` (npm) has no Rust equivalent

`harness.ts` is mostly glue around the **`vitest-evals` v0.15.0** framework (`vitest-evals/harness` +
`@vitest-evals/core`, both pulling `zod` and a Vitest runner). No Rust crate exists. **Not ported,
not faked:**

- `createHarness`, `Harness`, `HarnessContext`, `setArtifact`, `artifacts`, `AbortSignal` threading,
  `attachHarnessRunToError`, `getHarnessRunFromError`, `isHarnessRun`, `vitestEvalsRun`,
  `createFailedHarnessRun`, `ensureRunTrace`, `serializeError`, `createGenAiUsageAttributes`,
  `spans`, `failedSpans`, `normalizeSpanError`, `normalizeSpanAttributes`, trace `id` generation.
- `normalizeHarnessRun`'s **`isHarnessRun` branch** (returning an existing full `HarnessRun` and
  merging `context.artifacts`) and its `createHarness` error-wrapping path. Only
  `SimpleHarnessResult -> HarnessRun` is ported ([`normalize_harness_run`]).
- `normalizeSimpleTraces` / `normalizeSimpleSpan*`; my `normalize_harness_run` does not rebuild
  traces (dpi-evals itself never passes `traces`).
- Vitest-evals `normalizeRecord` / `toJsonValue` operate on **arbitrary JavaScript values**
  (dropping `undefined`/functions, breaking cycles, stringifying `Date`s, recursing unknown
  objects). Rust inputs are already typed `dpi_ai_core::JsonValue`, so `normalize_record` /
  `to_json_value` here are total and cannot encounter `undefined`/cycles; documented, not faked.
- The `messages` transport variants `messagesToTranscriptEvents` *is* ported
  (`messages_to_transcript_events`), matching `@vitest-evals/core` (`contentPartEvents`,
  `toolResultMessageEvent`, `normalizeToolCallArguments`, `jsonTimeFields`, ...).
- `@vitest-evals/core` eval/judge scoring (`avgScore`, `scores`, `thresholdFailed`, `toolCalls`
  produced inside the container by `vitest-evals`). dpi-evals only **reads** these fields.

### `readTaskObservation`'s `@vitest-evals/core` reading

`readTaskObservation` uses `readReportWorkspace` + `readVitestJsonReportFile`. No Rust equivalent,
so `crate::vitest_report` ports the subset used:

- `parseVitestJsonReport` / `VitestJsonReportSchema` / `VitestJsonFileSchema` /
  `VitestJsonAssertionSchema` / `VitestJsonStatusSchema` / `VitestJsonLocationSchema`
  (`.passthrough()`, `.nullable()`, `.default([])`, `OptionalFiniteNumberSchema`, finite checks).
- `readVitestJsonReportFile` (wraps errors as `Failed to read eval result file ...`).
- `collectReportWorkspace` -> `ReportCase`s; **`readEvalTaskMeta`** with `EvalTaskMetaSchema`
  `.strict()`, `EvalMetaSchema`, `HarnessMetaSchema`, `HarnessRunSchema`, `NormalizedSessionSchema`,
  `UsageSummarySchema`, `TimingSummarySchema`, `TranscriptEventSchema`, `NormalizedErrorSchema`,
  `NormalizedTraceSchema`, `NormalizedSpanSchema`, `NormalizedSpanEventSchema`, `ToolCallSchema`,
  synthetic `eval` for harness-only meta. Invalid metadata -> case dropped, as upstream.
- `readReportWorkspace` ported for **exact file paths** (`read_report_workspace_file`). Upstream
  also does glob expansion (`hasGlob`/`expandGlob`), `cwd` resolution, `displayReportSource`,
  `displayFile`, `formatDisplayName`, `tags`, `durationMs`, `location`, `failureMessages` retention,
  `runs` totals, `source`, `schemaVersion` wrapping. `readTaskObservation` reads only
  `fullName`/`status`/`eval`/`harness`, so these are not ported. (dpi-evals' own CLI uses exact
  paths.)

## Hard blocker 2: dpi-coding-agent session construction (pending/excluded there)

`harness.ts`'s `runPiCodingAgent` + `createPiCodingAgentHarness` + `createPiDocumentationEvalHarness`
need, in the Rust `dpi-coding-agent` crate, pieces that are pending/excluded there (not re-implemented
here, per task): `AgentSession`, `CreateAgentSessionOptions`, `createAgentSessionFromServices`,
`createAgentSessionServices`, `ModelRuntime`, `InlineExtension`, `SessionManager`, `getAgentDir`,
`readStoredCredential`, `InMemoryCredentialStore` (the last three **do** exist in this checkout's
`dpi-coding-agent` / `dpi-ai`, and are noted below, but the session wiring that consumes them is not
ported because the harness itself cannot be built without `vitest-evals`). **Not ported, not
faked:**

- `createPiCodingAgentHarness`, `createPiDocumentationEvalHarness`, `DpiCodingAgentHarnessWithOutput`,
  `DocumentationHarnessOptions`, `DocumentationHarnessWithOutput`, `output` callback,
  `DpiCodingAgentHarnessOptions.noTools/tools/customTools` (custom tool injection; `noTools`/`tools`
  types exist as `dpi_coding_agent::core::sdk::NoTools` / `Vec<String>` but are not wired).
- `runPiCodingAgent`, `promptAgent`, `session.reload()`, `session.abort()`, `session.dispose()`,
  `session.getLastAssistantText()`, `session.getSessionStats()`, `session.extensionRunner`, the
  `eval-system-prompt-transform` `InlineExtension`, `transformSystemPrompt` wiring, session snapshot
  artifact reading from `SessionManager.getSessionFile()`, `DPI_SESSION_SNAPSHOT_ARTIFACT` artifact
  emission, `runId`, `attachHarnessRunToError` partial runs, `AggregateError` cleanup composition,
  `forcedSystemPrompt` / `getCurrentSystemPrompt` session reading, `hasPricing` + `estimatedCostUsd`
  from `model.cost`, `model` lookup `ModelRuntime.getModel`, `getAuth`, `setRuntimeApiKey`,
  `readStoredCredential`, `InMemoryCredentialStore`, `dpi eval produced no session file`, sandbox
  credential hiding (`rm auth.json`, `DPI_*` env `auth.source` restoration), `DpiCodingAgentInput`
  `reload` stepping, `signal.throwIfAborted` / abort listener. **Note:** `contentText`,
  `getCurrentSystemPrompt`, `InMemoryCredentialStore`, `readStoredCredential`, `getAgentDir` **do**
  exist in rust-pi (`dpi_ai_core::content_text`, `dpi_ai_core::get_current_system_prompt`,
  `dpi_ai::auth::InMemoryCredentialStore`, `dpi_coding_agent::core::auth_storage::read_stored_credential`,
  `dpi_coding_agent::get_agent_dir`) for a caller wiring this up; the dpi-coding-agent exclusion is
  about `ModelRuntime`/session construction, per the task.
- `enterToolSandbox`, `chownTree`, `protectTransformedModules`, `parseSandboxId`'s POSIX
  `setgroups`/`setgid`/`setuid`, `process.geteuid`, root check, `EACCES`/`ENOENT` recheck. The pure
  `resolveSandboxIdentity` (`DPI_EVAL_SANDBOX_UID`/`DPI_EVAL_SANDBOX_GID`, both-positive-integers,
  both-or-neither) **is** ported; `DPI_EVAL_CONTAINER` check in `createPiDocumentationEvalHarness` is
  not. POSIX sandboxing needs `libc` + `unsafe` + a Vitest transform cache layout.
- `applyIsolatedEnvironment` **is** ported, but as a pure change plan
  (`isolated_environment -> IsolatedEnvironment { remove, set, restores }`), **not** as in-place
  `process.env` mutation + restore closure. Rust 2024 `std::env::set_var`/`remove_var` are `unsafe`
  and this crate `#![deny(unsafe_code)]`; dpi-coding-agent makes the same split for
  `restore_sandbox_env`. `homedir()`/`os.tmpdir()` are caller-provided; `USERPROFILE` is set on all
  platforms (the original always sets it).
- `getAgentDir`, `readStoredCredential`, `InMemoryCredentialStore`, `ModelRuntime`, `SessionManager`,
  `createAgentSession*`, `InlineExtension`, `CreateAgentSessionOptions`, `noTools`/`customTools`
  re-exports. (`DPI_EVAL_*` stripping + isolated `HOME`/`DPI_CODING_AGENT_DIR` are ported in
  `isolated_environment`.)
- `toTranscriptEvents` reads `dpi_agent::AgentMessage`; the original reads `AgentSession.messages`.
  Only `user`/`assistant`/`toolResult` produce events; `system` and custom roles are skipped, as
  upstream. `contentText`, `normalizeRecord`, `toJsonValue` semantics preserved.

## Hard blocker 3: TypeScript eval scripts + Docker assets (not source modules)

- `packages/evals/evals/**` TypeScript eval scripts: `acme-server.ts`, `configured-runtime.ts`,
  `custom-provider.docs.eval.ts`, `documentation-audit.eval.ts`, `extensions.docs.eval.ts`,
  `models.docs.eval.ts`, `openai-provider.docs.eval.ts`, `prompt-templates.docs.eval.ts`,
  `smoke.eval.ts`, `tui.docs.eval.ts`, `STREAM_API_DOCUMENTATION`. They are Vitest evals driving the
  unported harness; **not ported**. (`acme-server.ts` itself is a Node `http` test fixture; its
  tests `acme-server.test.ts` / `configured-runtime.test.ts` target it + `ModelRuntime`, both
  blocked. The Docker command construction it feeds is ported.)
- `packages/evals/docker/**`: `Dockerfile`, `Dockerfile.dockerignore`, `entrypoint.ts`,
  `install-runtime.mjs`. These build **TypeScript** dpi images and run `vitest` inside containers;
  no Rust counterpart. `docker.ts`'s `dockerArgs` references `--file .../docker/Dockerfile`,
  `/repo/node_modules/.vite-temp`, `--project docs`, `--discover`, `vitest.json`, `discovered-tests.json`
  exactly as upstream; a caller must supply a `package_root` that actually contains those.
- `cli.ts`'s `globSync("evals/**/*.docs.eval.ts")`. Ported as a filesystem walk
  (`glob_docs_eval`) producing `evals/**/*.docs.eval.ts` under `package_root`, `/`-separated. No
  `node:glob` dependency; subtle `glob` semantics (dotfiles, `node_modules`, symlinks) are not
  reproduced. `containerPath` `packageRoot` is passed in (the original derives it from
  `import.meta.url`); `packageRoot`/`repositoryRoot` for `buildImages` likewise.
- `npm run eval*`, `vitest.*.config.ts`, package `scripts`. CLI packaging is not ported; `cli.rs`
  exposes `run_eval_cli`. **`run_eval_cli` cannot work against a rust-pi checkout as-is**: it
  needs Docker images + `*.docs.eval.ts` + auth from the TS `packages/evals`. Nothing in it shells
  out except `docker`. `process.exitCode = 1` on blocked pairs is returned to the caller instead.
  `console.log` -> `println!`.

## Rust-shape deviations (no behavior change)

- `applyIsolatedEnvironment` -> pure `IsolatedEnvironment` plan (above). `unknown`-JSON parsing in
  `parseDiscoveredCases` -> `serde_json::Value`; `TypeError` -> `PlanError`. `null` vs absent where
  upstream distinguishes `undefined`/`null` is preserved where it matters (e.g. `avgScore`,
  `eval`/`harness` `null`, `OptionalFiniteNumberSchema`, `NullableFiniteNumberSchema`).
- Numbers: `f64`, output serialized with `dpi_ai_core::JsNumber` (JS `JSON.stringify` text:
  `3` not `3.0`, `1e+21`, `-0`->`0`, non-finite->`null`). `Number.isSafeInteger`,
  `Number.isFinite`, `Number(value)` (JS string->number incl. trim/empty/hex) reimplemented;
  `toFixed` (ECMAScript ties-up, exact-integer rounding, `1e21` fallback, `NaN`/`Infinity`
  passthrough), `toPrecision(15)`, `padStart(10)`, `toString` reimplemented in `js_number`. JS
  `localeCompare` (ICU root collation, printable-ASCII primary order + lowercase-first tiebreak,
  code-point fallback) reimplemented in `locale_compare`, copied from `dpi-tui`. `JSON.stringify`
  keys for `pairKey`/`taskDirectoryName`/identity built once. `styleText("bold")` ->
  unconditional `\x1b[1m...\x1b[22m` (upstream honors TTY/`NO_COLOR`; callers strip ANSI).
- `EvalObservation` outcome is a tagged `EvalOutcome` enum (`scored`+`score`, `unscored`, `skipped`,
  `pending`, `errored`), flattened to the upstream JSON shape on serialize. `EvalMetrics`
  `undefined` -> `None`, omitted when serializing.
- `classifyCaseStatus`, `optionalMetric` (`undefined`->`undefined`, finite non-negative else
  `TypeError`), `validateScore`, `readEvalTaskMeta`/`parse*` produce `Option`/`Result` instead of
  throwing; `readTaskObservation` returns `Result<_, io::Error>` only for session-write failure;
  report-read failures still become `errored`, matching `Promise.all(...).catch(() => undefined)`.
- `persistSession` `mode: 0o600`, directory `mode: 0o700`, artifact `mode` 0o600 session dir
  0o700 as upstream; on non-Unix the `mode` bits are no-ops. `readTaskObservation` async wrapper +
  `read_task_observation_sync`.
- `persistSession` write errors propagate (upstream appends to `cleanupErrors` inside `vitest-evals`
  and fails the run; here it's the `Result`); a missing session artifact is a no-op.
- SHA-256 via `sha2` (workspace), `sha256_hex`. `randomUUID()` v4 via `/dev/urandom` with a
  time-seeded fallback (no `uuid` dependency; not a security boundary); `new Date().toISOString()`
  -> `iso8601_utc_millis` (no `chrono`; UTC `YYYY-MM-DDTHH:MM:SS.mmmZ`).
- `spawnSync` -> `std::process::Command`; `stdio` inherit vs piped; `result.status ?? 1`;
  `result.error` -> `DockerError`. `mkdir {mode}` + `0o700`, `writeFile {mode}` best-effort.
  `existsSync` -> `Path::exists`. `Object.hasOwn` -> `JsonObject::contains_key`. `homedir()` ->
  `HOME`/`USERPROFILE`. `process.getuid/getgid` -> `libc` `getuid`/`getgid` (`#[allow(unsafe_code)]`,
  single `unsafe`, like `dpi-mcp`); non-Unix omits those args. `DPI_CODING_AGENT_DIR` `resolve()`.
- Regex `testName` escaping (`/[.*+?^${}()|[\]\\]/g` -> `\$&`) hand-rolled (no `regex` dependency).
  `String.replaceAll`, `trim`, `startsWith`, `endsWith`, `lastIndexOf`, `slice` semantics
  reimplemented; Unicode/locale edge cases match ASCII expectations of the original tests.

## Not applicable

`@vitest-evals/core` zod issue text, `styleText` color detection, Node `EventEmitter`/`Dirent`
details, `Performance` timing source (`totalMs` is read, not measured here; `startedAt`/`performance.now`
in `runPiCodingAgent` is part of the unported session run), `process.env` `DPI_EVAL_*` clearing inside
`isolated_environment` (plan only).

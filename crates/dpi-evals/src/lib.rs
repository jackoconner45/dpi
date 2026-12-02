//! `dpi-evals`, a pure-Rust port of `@earendil-works/pi-evals` (`packages/evals`, v1.6.1).
//!
//! `packages/evals` is private CI tooling: it runs `*.docs.eval.ts` eval scripts against a Pi coding
//! agent with and without dpi documentation (`without_docs` / `with_docs`), inside Docker containers,
//! and produces a paired comparison report. The original has five source modules; this crate ports
//! everything in them that can be ported faithfully, and states precisely what cannot (see
//! `docs/GAPS.md`).
//!
//! ## What is ported
//!
//!   * `plan.ts` -> [`plan`]: `DOCUMENTATION_VARIANTS`, `DocumentationVariant`, `DiscoveredEvalCase`,
//!     `EvalTask`, `parseDiscoveredCases` -> [`plan::parse_discovered_cases`],
//!     `createTaskPlan` -> [`plan::create_task_plan`].
//!   * `report.ts` -> [`report`]: `DPI_SESSION_SNAPSHOT_ARTIFACT`, `EvalRunIdentity`,
//!     `ExpectedEvalRun`, `EvalObservation`, `PairedMetricSummary`, `EvalSetComparison`,
//!     `BlockedPair`, `OperationalMetricTotal`, `VariantTotals`, `EvalComparisonReport` (schema v3),
//!     `erroredObservation`, `readTaskObservation` (async + `read_task_observation_sync`),
//!     `summarizeEvalObservations`, `formatEvalComparisonReport`, session persistence, JS number
//!     formatting. `@vitest-evals/core` report reading it needs is ported in [`vitest_report`].
//!   * `docker.ts` -> [`docker`]: `BuiltImages`, `DockerContext`, `execute`, `requireSuccess`,
//!     `buildImages`, `requireEvalAuthFile`, `dockerArgs`, `createDockerContext`, `discoverCases`,
//!     `runTask`, `taskDirectoryName`.
//!   * `cli.ts` -> [`cli`]: `parseEvalCli`, `artifactRunId`, `containerPath`, `normalizeDiscoveredFile`,
//!     `compareDiscovery`, protocol construction + SHA-256 `protocolDigest`, `run_eval_cli`.
//!   * `harness.ts` -> [`harness`]: `DpiCodingAgentInput`, `DpiCodingAgentModelSelection`,
//!     `resolveModelSelection`, `applyIsolatedEnvironment` (pure change plan), sandbox identity,
//!     `toTranscriptEvents`, `seedWorkspace`, `verifySystemPrompt`, `resolveDocumentationVariant`,
//!     `excludePiDocumentation`, `DOCUMENTATION_EVAL_TOOLS`, `DPI_SESSION_SNAPSHOT_ARTIFACT`, and the
//!     `vitest-evals` harness contract pieces that are pure: `JsonValue`, `TranscriptEvent`,
//!     `SimpleHarnessResult`, `UsageSummary`, `TimingSummary`, `normalizeRecord`, `toJsonValue`,
//!     `normalizeMetadata`, `normalizeHarnessRun`, `messagesToTranscriptEvents`.
//!
//! dpi-ai equivalents used, not re-ported: `contentText` -> `dpi_ai_core::content_text`,
//! `getCurrentSystemPrompt` -> `dpi_ai_core::get_current_system_prompt`, `InMemoryCredentialStore`
//! -> `dpi_ai::auth::InMemoryCredentialStore`, `readStoredCredential` ->
//! `dpi_coding_agent::core::auth_storage::read_stored_credential`, `getAgentDir` ->
//! `dpi_coding_agent::get_agent_dir`.
//!
//! ## What is NOT ported, and why (nothing silently dropped)
//!
//! `vitest-evals` (the npm package `vitest-evals` + `@vitest-evals/core`, v0.15.0) has **no Rust
//! equivalent**: there is no Rust `createHarness`/`Harness`, no `attachHarnessRunToError`, no
//! `isHarnessRun`, no full-`HarnessRun` normalization passthrough, no `createFailedHarnessRun`, no
//! `ensureRunTrace`, no `normalizeSimpleTraces`, no Vitest runner integration, no eval/judge
//! scoring (`avgScore` comes from `vitest-evals` inside the container). Only its pure data shapes
//! and pure `normalize*`/`messagesToTranscriptEvents` functions are ported. See `docs/GAPS.md`.
//!
//! dpi-coding-agent pieces `harness.ts` needs are pending/excluded in the Rust `dpi-coding-agent`
//! crate and are not re-implemented here: `AgentSession`, `CreateAgentSessionOptions`,
//! `createAgentSessionFromServices`, `createAgentSessionServices`, `ModelRuntime`, `InlineExtension`,
//! `SessionManager`, the `vitest-evals`-wrapping `createPiCodingAgentHarness` /
//! `createPiDocumentationEvalHarness`, `runPiCodingAgent`, `promptAgent`, `enterToolSandbox`
//! (POSIX `setuid`/`setgid`, `chown`, Vitest transform-cache protection), and the `output`
//! callback. `DpiCodingAgentHarnessOptions`' `noTools`/`tools`/`customTools` mapping onto
//! `dpi-coding-agent` tool selection is likewise not wired.
//!
//! `packages/evals/evals/**` (the TypeScript eval scripts, including `acme-server.ts`,
//! `configured-runtime.ts`, `smoke.eval.ts`, the `*.docs.eval.ts` docs evals, `documentation-audit.eval.ts`,
//! `tui.docs.eval.ts`, ...) and `packages/evals/docker/**` (`Dockerfile`, `entrypoint.ts`,
//! `install-runtime.mjs`, `Dockerfile.dockerignore`) are not ported: they are TypeScript/Vitest
//! artifacts of the TS package and drive the unported harness. The Docker *command construction*
//! those scripts feed is ported in [`docker`] / [`cli`]; nothing is silently dropped.
//!
//! ## Deliberate deviations (no behavior change)
//!
//!   * `applyIsolatedEnvironment` returns an [`harness::IsolatedEnvironment`] change plan instead of
//!     mutating `process.env`; Rust 2024 `std::env::set_var`/`remove_var` are `unsafe`. The caller
//!     applies `remove`/`set` and reverses with `restores` (same split as dpi-coding-agent's
//!     `restore_sandbox_env`).
//!   * `resolveSandboxIdentity` reads `std::env`, or [`harness::sandbox_identity_from_parts`].
//!   * `persistSession` write failures propagate; in TS `readTaskObservation` rejects. Session
//!     snapshot writes that would silently fail in TS `cleanupErrors` (the `vitest-evals` harness)
//!     have no home here.
//!   * JS `Number`/`toFixed`/`toPrecision(15)`/`padStart` and `localeCompare` are reimplemented
//!     ([`js_number`], [`locale_compare`]); `JSON.stringify` number text uses `dpi_ai_core::JsNumber`.
//!   * `styleText("bold", ...)` is emitted unconditionally as `\x1b[1m...\x1b[22m` (Node honors
//!     TTY/`NO_COLOR`; callers strip ANSI anyway).
//!   * `readReportWorkspace` ported for exact file paths (`read_report_workspace_file`); the
//!     `@vitest-evals/core` glob expansion / `displayFile` normalization / `runs` totals are not
//!     needed by `readTaskObservation`. `@vitest-evals/core` zod `.strict()` validation is applied
//!     to the metadata fields dpi-evals reads. See `docs/GAPS.md`.
//!   * Docker spawns `docker` with `std::process`; the original uses `spawnSync`. `package_root` /
//!     `repository_root` are passed in (the original derives them from `import.meta.url`).

#![deny(unsafe_code)]

pub mod cli;
pub mod docker;
pub mod harness;
pub mod js_number;
pub mod locale_compare;
pub mod plan;
pub mod report;
pub mod sha;
pub mod vitest_report;

pub use harness::{DpiCodingAgentInput, DpiCodingAgentModelSelection};
pub use plan::{DOCUMENTATION_VARIANTS, DiscoveredEvalCase, DocumentationVariant, EvalTask};
pub use report::{DPI_SESSION_SNAPSHOT_ARTIFACT, EvalObservation, EvalOutcome};

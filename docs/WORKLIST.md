# WORKLIST — the measured gap list

Rewritten 2026-12-02 for the dpi rename. This file supersedes the state columns of
`docs/PACKAGES.md`, `docs/COMPLETENESS.md` and `crates/dpi-coding-agent/docs/REMAINING.md`, which
were measured against earlier checkouts. Nothing below is inherited: each row names the command or
the file that produced it.

Source of truth for parity claims: the Pi checkout at `/home/malachi/pi` and the harnesses under
`tools/`. The port is compared against that checkout, not against a released version.

## 1. Measured baseline

| Check | Command | Result |
| --- | --- | --- |
| build | `cargo build --workspace` | green |
| release | `cargo build --release -p dpi-coding-agent` | green, 48 MB stripped binary |
| tests | `cargo test --workspace --no-fail-fast` | 194 binaries, **0 failed** |
| tests, ported crates | `cargo test --workspace --exclude chord` | green |
| format | `cargo fmt --check` | clean |
| lints | `cargo clippy --workspace --all-targets` | 23 unique warnings, no errors: `chord` 17 (9 × `type_complexity`, 3 × `after_index` loop, 1 × `before_index` loop, 1 × `index` loop, 1 × `let…else`, 1 × `&mut Vec`, 1 × unread field); `dpi-ai` 3 (`MutexGuard` held across `await` in `compat.rs`); `dpi-tui` 3 (2 × `.clone()` on a `Copy` type and 1 × `type_complexity`, all in the render bench) |
| generated tables | `./tools/check-generated.sh` | exit 0, 11 checks |
| oracles | `./tools/verify-oracles.sh` | "every oracle compares" (50 suites, each proven load-bearing) |
| brand | `grep -rn '\bpi\b\|PI_\|\.pi\b' crates --include=*.rs` | only provenance comments, Pi's wire ids (`pi-messages`, `pi-decision`, `pi-virtual`), its URLs (`pi.dev` for OAuth, the changelog, the session viewer and the installed model catalog), third-party package names, and `migration.rs` reading `PI_CODING_AGENT_DIR` to find Pi's profile. Those URLs address Pi's services; there is no dpi service to point at, and they are named here rather than renamed into a lie |
| parity | `tools/parity/compare.sh help model` | IDENTICAL, with the brand normalizer that maps the original's `pi` to `dpi` before diffing. `prompt` differs in the footer's token counts, which is the streaming-usage difference these docs already record, not the rename |

The suite sizes, per crate, from the same run: `dpi-coding-agent` 1,857, `dpi-ai` 837, `dpi-tui` 427,
`chord` 247, `dpi-schema` 94, `dpi-mcp` 153, `dpi-ai-core` 178, `dpi-agent` 26, `dpi-telemetry` 29,
`dpi-codemode` 74, `dpi-env` 96, `dpi-evals` 64, `dpi-tui-marked` 19.

## 2. The four red tests

`chord` is outside this port's scope (`docs/PACKAGES.md` says so, and the crate is not part of the
coding-agent dependency graph). Four of its tests are red, in files this work did not touch:

| Test | What it shows |
| --- | --- |
| `documents::address_source::tests::a_reader_sees_the_committed_value_before_any_frame_is_delivered` | `read()` returns `{"count":{"count":4}}` where the commit set `{"count":4}` |
| `documents::address_source::tests::a_retirement_is_flagged_and_a_recreation_in_the_same_batch_is_one_flagged_replacement` | same value nesting, with the retirement flag |
| `documents::address_source::tests::a_write_over_the_read_value_carries_its_ops_and_one_over_another_base_is_a_root_replacement` | same value nesting, diffed |
| `state::batch::tests::a_counted_derive_reaches_the_adapters_metrics_once_per_instrument` | the in-memory adapter records one measurement per `add`; the test expects an aggregated counter |

Two red tests the port had left in `state/framed.rs` and `state/watchable.rs` are fixed (one failure
report per commit; `delivered_count` after a commit).

## 3. The work that is left, by area

### dpi-ai

Ported 63 / partial 24 / missing 7 of the original's 215 modules. Every chat adapter is reachable.

- **Anthropic workload identity federation** is refused (`anthropic.rs`, detection is a hook).
- **Vertex application default credentials** are absent: no `GOOGLE_APPLICATION_CREDENTIALS`, no
  gcloud file, no metadata server. An API key works.
- **Bedrock credential chain**: SSO, assume-role/web-identity, `credential_process`, IMDS/container
  profiles; the signer has no clock-skew correction or key cache.
- **`x-opencode-session`** is never sent (`apply_auth.rs`).
- **Classifier maps and catalogue filters** are wired for one provider each; the rest are empty.
- **`Models` facade**: five free functions, not the aggregate type; `withEnvApiKey`,
  `registerFauxProvider` and the compat entry points are missing.
- **Codex session sockets** are not closed by `session_resources` unless a host calls it.
- **Telemetry**: ported and called from the facade; the observer is optional.

### dpi-coding-agent

- **`ctx.ui.custom` components** are answered `cancelled`; `/llama` has no manager UI and the game
  extensions close immediately.
- **`/bug` and `/share`** run their upload/gist arm on the render thread with no cancel token.
- **MCP browser sign-in** uses pi-ai's callback server rather than the ported `dpi_mcp::oauth`
  loopback, so it checks no `state` and forwards no `iss`.
- **`/login`** has no argument completer.
- **Two prompt-section gaps**: a tool registered during `session_start` is declared but its snippet
  is missing from `sections.tools`; a `before_agent_start` edit to `systemPromptOptions.sections`
  reaches the runner but not the emitted message.
- **Not ported**: `httpProxy` has no consumer, `markPathIgnoredByCloudSync` is absent, the codemode
  worker pool/`DPI_CODEMODE_MAX_WORKERS` is absent, OpenRouter catalogue personalisation is absent,
  managed self-update refuses instead of calling the installer API.
- **Scenario coverage**: about 24 interactive modules have no TUI scenario (login/logout, trust,
  resume, first-time setup, extension dialogs, branch summary, mermaid).

### Extensions

The loader serves `@dpi/*`, `node:` builtins, `yaml`, `typebox`, `typescript` and a `jiti` shim; it
does not resolve `node_modules`, bare Node builtins, or `.node` addons. Pi-style imports stop
resolving by design. `docs/extensions.md` carries the table.

## 4. Stale claims this pass corrected

- `README.md` was rewritten for dpi: install from the release archive, the migration, the modes, the
  extension surface and the limits.
- `docs/PACKAGES.md`, `docs/COMPLETENESS.md`, `crates/dpi-coding-agent/docs/REMAINING.md`: the
  interactive mode, the CLI, the extension loader and the bundled extensions are ported; the old
  "in progress" state columns predate that.
- `docs/GAPS.md` is regenerated from the source (75 entries across 8 crates).
- The four red `chord` tests above are named rather than left as an unexplained failure; the two the
  port had left red in `state/` are fixed.

## 5. How to work this list

- One writer per file. Assign lanes by file, never by feature.
- Two `cargo test` runs against one `target/` serialise and look like a hang; give a lane its own
  `CARGO_TARGET_DIR`.
- The parity harnesses own tmux socket `parity` and `127.0.0.1:18080`; set `PARITY_SOCKET` and a port
  per lane.
- Regenerate, never hand-edit: `tools/gen-golden.mjs`, `tools/gen-*-tables.mjs`,
  `tools/gen-provider-catalog.mjs`, `tools/brand-fixtures.mjs`, `tools/collect-gaps.py`.
- A `DIFF` under load can be a captured mid-stream frame; re-run the scenario before believing it.

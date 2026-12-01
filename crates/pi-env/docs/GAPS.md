# pi-env port: gaps and deviations

`packages/env` is fully ported. `@earendil-works/pi-durable` is excluded; its `env` contract is re-created in
`src/durable`. Known reductions / differences from the TypeScript original, stated explicitly (nothing is silently
dropped).

## Excluded package

- **pi-durable not ported.** `Result`, `ok`, `err`, `FileError`, `ExecutionError`, `FileKind`, `FileInfo`,
  `FileListing`, `FileListEntry`, `ListFilesOptions`, `ExecutionEnv`, `FileWatcher`, `FileChange`, `WatchTarget`,
  `LineScan`, `TextLine`, `TextLineReader`, `BinaryReader`, `DirReader`, `ShellExecOptions`, `ShellExecResult`,
  `ShellOutputInfo`, `ShellOutputSkip`, `ShellOutputWindow`, `ShellSpillOptions`, `StreamDecoder`, `rangeDecoder`,
  `startsWithBom`, `LineScanner`, `NodeWatchOptions` are re-created in `src/durable` with identical names/semantics.
- **`NodeExecutionEnv` re-created as `LocalNodeExecutionEnv`.** pi-durable is excluded, but `LocalExecutionEnv`
  extends `NodeExecutionEnv`; `src/local` re-creates a local `ExecutionEnv`. `LocalExecutionEnv` delegates to it and
  adds `listFiles` over a daemon. Reductions vs pi-durable `NodeExecutionEnv` (not pi-env exports):
  - `watch` returns `not_supported` (pi-durable's `NodeFileWatcher`, `node-watch.ts`, is not re-created; remote
    watching via `RemoteWatcher`/`RemoteExecutionEnv` is complete).
  - `exec` does not implement `ShellSpillOptions` spill; `spill` is accepted but not honored. Output `window`
    throttling is accepted but not honored. Timeout/`onOutput`/`kill` are implemented.
  - Windows-specific shell selection (Git-for-Windows bash, WSL legacy) is not re-created; Unix `/bin/sh` + `/bin/bash`
    fallback is used. `watch` polling mode etc. n/a.
  - Local `mtimeMs` etc. via `std::fs::Metadata`. `remove` maps Node `rm` semantics approximately.
- **`Context`.** `chord::Context`, not pi-durable's `Context`. `context.abortSignal` → `context.abort_signal()`.
- **`toFileError`.** Not a `packages/env` index export, but ported + tested. `error instanceof FileError → error`
  becomes passthrough; `error instanceof RemoteError` mapping preserved. Rust has no `unknown` error type; pi-env's
  own operations return `RemoteError`/`FileError`, and `to_file_error_unknown` covers arbitrary messages.
  `FileError.cause` is `Option<String>` (underlying message) rather than `Option<Error>`, so `FileError` can be `Clone`.

## Rust-shape deviations (not behavior changes)

- **`Result`.** pi-durable `Result`/`ok`/`err` → `std::result::Result` + `durable::ok`/`durable::err`.
- **`string | Uint8Array`.** `writeFile`/`appendFile` content → `FileContent::{Text,Bytes}`.
- **`string | readonly string[]`.** `exec` command → `ShellCommand::{Shell,Argv}`.
- **Optional fields** `undefined` → `Option`; omitted-vs-`null` JSON distinction where pi-env relies on it is preserved
  (only `Some` fields are sent; pi-env never sends `null` where original omits).
- **`async_trait(?Send)`.** `chord::Context` is `Rc`, not `Send`. `Connection` itself is `Send + Sync`.
- **Callbacks.** `onChange`/`onOutput`/`onEvent`/`onLog`/`onStdout` → `Arc<dyn Fn... + Send + Sync>` (events arrive on
  a background reader task). `onEvent` uses `FnMut`. 
- **`OnOutput` context.** pi-durable `onOutput(text, context, info)`; `chord::Context` is not `Send`, so `&Context`
  cannot be passed through `Connection`'s background dispatch. `OnOutput = Arc<dyn Fn(&str, ShellOutputInfo)...>`.
- **`AbortSignal`.** `Context` cancellation uses `chord::AbortSignal`. `Connection::request` takes a `Send`
  `cancellation::Cancellation` (a re-created `AbortController`/`AbortSignal`, like pi-mcp), bridged from chord via
  `Cancellation::from_chord`. `RequestOptions.signal` → `RequestOptions.cancellation`.
- **Concurrency simplified to identical results.** `READ_DEPTH`/`WRITE_DEPTH` parallel reads/writes in
  `RemoteExecutionEnv` produce the same output as sequential; ported sequentially. Short-read handling preserved.
- **`Promise.withResolvers`/`untilAborted`.** `RemoteProcess::exited`/`RemoteTerminal::exited` read a shared
  `tokio::sync::watch` result; `until_aborted` is a `tokio::select!`.
- **`RemoteWatcher` reconnect.** Event-driven promise chaining → a spawned `tokio::spawn` task + backoff
  `tokio::time::sleep`; `ready`/`change`/`error` events + `overflow` + `failed` + connection-lost reconnect preserved.
- **Lone surrogates.** Rust `String` is always valid UTF-8; `wellFormed` (→U+FFFD) is a no-op.
- **`AbortController`.** `CancellationController` (Send, tokio `watch`), not chord's `AbortController`, for
  `Connection` cancellation + `RemoteProcess::close`/`RemoteTerminal::close`. (`RemoteExecutionEnv` uses chord
  `context.abort_signal`.)
- **Timers.** `setTimeout`/`setInterval` → `tokio::time`. Keepalive ping `PING_INTERVAL`/`SILENCE_LIMIT`,
  `START_TIMEOUT`, `ABORT_GRACE`, reconnect backoff preserved. `close()` teardown is `tokio::spawn`'d.

## ssh / daemon binary

- **Shipped daemon binaries not embedded.** `packages/env/daemon` is a separate Rust crate (NOT `packages/env`, and
  not part of this port's target); it is not built. `packaged_daemon` computes `bin/pi-env-<platform>-<arch>/pi-env`
  under `CARGO_MANIFEST_DIR`, and `local_daemon` picks the host; callers must place the binary there or pass `binary`.
  `deploy_daemon` requires `binary` to exist (`No pi-env daemon...`). `packagedDaemon`'s original `packageRoot`
  (`new URL("..", import.meta.url)`) → `CARGO_MANIFEST_DIR`.
- **`node:path` `posix`/`win32`.** pi-env's `remotePath` needs Node `path.posix`/`path.win32` on a host-independent
  basis. `src/node_path` reproduces Node `resolve`/`join`/`normalize`/`basename`/`dirname`/`isAbsolute`; rare
  exotic win32 UNC / `=C:` per-drive cases are best-effort. `=C:` env fallback in win32 `resolve` reads
  `std::env::var("=C:...")` instead of the daemon-reported `driveCwds` inside `node_path` (`RemoteExecutionEnv`
  itself uses `RemoteInfo.driveCwds` for drive-relative resolution, faithfully).
- **`fileURLToPath`.** `src/file_url` re-creates Node `fileURLToPath(url, {windows})`; on `Err`, original string kept.
  Percent-decoding + drive/UNC handling best-effort.
- **known-hosts serialization.** Original queues per-file changes (`knownHostsChanges`); ported as atomic rename +
  append. `parseHostKeyLine` strictness slightly relaxed (key-type regex simplified). `acceptHostKey` error mapping
  (`HostKeyChangedError` vs invalid-line) simplified. `forgetHostKey`/`acceptHostKey` atomic rename preserved.
- **`scanHostKey`.** `ssh-keygen -lf`; `runSsh` host-key-error regexes `REMOTE HOST IDENTIFICATION HAS CHANGED` /
  `Host key verification failed` / `No .* host key is known` reproduced. `contains_no_host_key_known` approximates.
- **`connectSsh`.** `SshConnectOptions` is `Clone`. `SshFailure` enum (`Ssh`/`HostKeyUnknown`/`HostKeyChanged`).
- **`localDaemon`.** `process.platform`→`std::env::consts::OS`, `process.arch`→`std::env::consts::ARCH`.
- **`NodeExecutionEnv`-style local `exec`.** `RemoteExecutionEnv.exec` (remote, complete incl. `spill`/`window`
  passthrough + `onOutput` + `callback_error` + `shell_unavailable`/`spawn_error`/`timeout`/`aborted` mapping) is
  faithful; `LocalNodeExecutionEnv.exec` (my local re-creation, not a pi-env export) is reduced (no spill).

## `Connection`

- **`Json`.** `Record<string, unknown>` → `serde_json::Map<String, Value>`; `serde_json::Value`.
- **`command`.** `readonly string[] | (()=>Promise<readonly string[]>)` → `CommandSource::{Command, Async}`; async
  failure → `spawn_error`+`lost`, next request retries. `Arc<dyn Fn() -> CommandFuture + Send + Sync>`.
- **reader.** chunked buffer + sync marker `PI-ENV <token>\n`, MAX_FRAME, teardown-on-corrupt; `peek`/`consume`
  collapsed to a `Vec`. `stdin`/`stderr`/`stdout` `tokio`. `child.kill`. No `wellFormed`.
- **teardown `#ready`.** failed start not remembered. `isConnectionLost` → `RemoteError::is_connection_lost` /
  `fields.lost == true`. `RemoteError.fields` `Value`.
- **`close()`.** async teardown `tokio::spawn`. `kill` sends `cancel {mode:"kill"}`.
- **startup stderr.** `withStderr` + `stripVTControlCharacters` re-created (`src/ansi`); C0/C1 stripping; `\r\n`→`\n`;
  `STDERR_TAIL_CHARS`/`LINES`. `stripVTControlCharacters` ANSI regex approximated.
- **`START_TIMEOUT`.** `tokio::time::timeout`. `with_stderr` applied.
- **`session` re-return.** original returns stored `hello` `info`; ported (`Session.info`).

## `RemoteExecutionEnv`

- `Context.abort_signal()` checked at the same points. `#fileOp` resolve→abort→run→(`checkBoth`)→`to_fileError`.
- `#resolve` `~`/`~/`/`~\\`/`file://`/absolute/win32-drive-relative faithful; `info.home`,`info.driveCwds`,`info.cwd`.
- `readFile` reads (known-size / unknown-size / 512KiB / 2GiB cap / `statError` / abort / `StringDecoder`) preserved;
  streaming UTF-8 `StreamDecoder`; reads sequential. **readTextFile UTF-8** uses `String::from_utf8_lossy`; original
  uses `StringDecoder("utf8")` + no BOM drop for `readTextFile`, BOM drop for `openTextLineReader`; preserved.
- `writeFile`/`appendFile` `WRITE_CHUNK` + `keep` + `writeChunk` + close; append `checkBoth`. **Aborted write ordering**
  simplified. 
- `listDir` POSIX byte-sort on `raw ?? name`, `ENOENT`-skip, `toInfo` `other`→invalid; `remotePath`. `readdir` paging.
- `openBinaryReader`/`openTextLineReader`/`openDirReader` + reader traits; `scanLines` → daemon; `scan_from_json`.
- `RemoteTextLineReader` uses `StreamDecoder` (BOM drop) + `LINE_CHUNK`. 
- `listFiles` reuses `listFilesOver`. `createTempDir`/`createTempFile`. `watch`. `exec`.
- `exec` maps `RemoteError.code` (`timeout`/`aborted`/`shell_unavailable`/`spawn_error`/`unknown`), `spillPath`;
  `callback_error`; env merge `shellEnv`+`env`; `inheritEnv`; `shellPath`; `timeoutMs`. **Client-side timeout timer**
  + `stopped()` `timedOut` simplified: relies on daemon `timeoutMs` + `remote.code=="timeout"`; aborted→`aborted`.
  **`window` throttling is passed to the daemon; local `ShellOutputSkip` parsing preserved.**
- `cleanup` kills running (`kill`, not abort).

## `RemoteProcess` / `RemoteTerminal` / `RemoteWatcher`

- `WRITE_CHUNK` 1 MiB; `processWrite`/`processCloseStdin`; `ptyWrite`/`ptyResize`; `ptyForeground`; `pty`; `process`.
- `close()` aborts; `exited` shared; `not_supported` feature checks (`process`; watch always through daemon `watch`).
- `RemoteWatcher` `mode`, `overflow`, `failed`, `permission_denied`, `connection-lost` reconnect + `overflow`,
  `RECONNECT_FIRST/MAX`. `stop`. Throwing callback caught. 
- `RemoteWatchOptions` `mode`→`WatchMode`, `pollIntervalMs`, `maxDirectories` passed through.

## pi-durable contract re-creation notes

- `FileSystem.listFiles` optional → my `ExecutionEnv::list_files` required (returns `not_supported`); pi-env only calls
  it on remote/daemon.
- `LineScanner` constructor throws `RangeError` → `Result<_, LineScanRangeError>`. `endLine = Infinity` → `u64::MAX`.
- `StreamDecoder.decode(bytes?)` → `decode(&[u8])` + `decode_end()`. `rangeDecoder`→`range_decoder`. `startsWithBom`.
  WHATWG UTF-8 (`ignoreBOM`) + `\uFEFF` drop. Invalid UTF-8 → U+FFFD.
- `FileKind`, `FileErrorCode`, `ExecutionErrorCode`, `WatchMode`, `ShellStream`, `FileChange`, `WatchTarget.exclude`.
- `ShellOutputWindow`, `ShellSpillOptions`, `ShellOutputSkip`, `ShellOutputInfo`, `ShellExecResult`, `ShellExecOptions`.
- `getOrThrow`/`getOrUndefined`/`toError`: `getOrThrow`→`Result::unwrap`-style; not separately re-created (documented);
  `toError`→`durable::to_error`.
- `TextLine`, `LineScan`, `DirPage`, `ScanLinesOptions`, `OpenBinaryReaderOptions`, `ReadTextLinesOptions`,
  `CreateDirOptions`, `RemoveOptions`, `CreateTempFileOptions`, `ListFilesOptions`, `FileListing`, `FileListEntry`.

## Verification reductions

- Not run against a real `pi-env` daemon binary (daemon crate excluded/not built); unit + framing + pure-function
  tests only. `docs/protocol.md` semantics implemented from source.

## Ordering

- `RemoteProcess::write`/`RemoteTerminal::write` + `closeStdin`/`resize`/`ptyForeground` are sent through a single
  ordered channel drained by one background task (matching protocol "answered in arrival order; keystrokes and
  protocol messages never swap"), not fire-and-forget `tokio::spawn`.
- `CloseGuard` closes remote read handles on drop (`tokio::spawn`) rather than `await handle.close()`; close is
  best-effort and `close` itself swallows errors, as in pi-durable.

- **`SshConnectOptions`.** Original `interface SshConnectOptions extends SshTarget`. Rust has no inheritance; ported as
  `SshConnectOptions { target: SshTarget, binary, login_shell, on_log }`. `detectPlatform`/`deployDaemon`/`sshArguments`
  take `&SshTarget`. `connectSsh`/`sshConnection` take `SshConnectOptions`.

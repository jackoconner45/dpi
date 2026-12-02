//! `dpi-env`, a pure-Rust port of `@earendil-works/pi-env` (`packages/env`).
//!
//! A `Connection` to a dpi-env daemon speaking wire protocol version 1, a remote `ExecutionEnv`
//! ([`remote_env::RemoteExecutionEnv`]), a local `ExecutionEnv` with `listFiles` through a daemon
//! ([`list_files::LocalExecutionEnv`]), `RemoteProcess`/`openProcess`, `RemoteTerminal`/`openTerminal`,
//! `RemoteWatcher`, `ssh` connection setup, and `NodeExecutionEnv`-style error mapping.
//!
//! ## Excluded pi-durable
//!
//! `@earendil-works/pi-durable` is NOT ported. The minimal pi-durable `env` contract dpi-env needs
//! (`Result`/`ok`/`err`, `FileError`, `ExecutionError`, `FileKind`, `FileInfo`, `FileListing`, `FileListEntry`,
//! `ListFilesOptions`, `ExecutionEnv`, `FileWatcher`, `FileChange`, `WatchTarget`, `LineScan`, `TextLine`,
//! `TextLineReader`, `BinaryReader`, `DirReader`, `ShellExecOptions`, `ShellExecResult`, `ShellOutputInfo`,
//! `ShellOutputSkip`, `ShellOutputWindow`, `ShellSpillOptions`, `StreamDecoder`, `rangeDecoder`, `startsWithBom`,
//! `LineScanner`, `NodeExecutionEnv`) is re-created in [`durable`], mirroring pi-durable's contract. `Context` is
//! `chord::Context`. A local `NodeExecutionEnv` is re-created in [`local::LocalNodeExecutionEnv`]. See `docs/GAPS.md`.
//!
//! ## Ported `packages/env` exports
//!
//! `Connection`, `ConnectionOptions`, `isConnectionLost`, `nodePlatform`, `RemoteError`, `RemoteInfo`, `Reply`,
//! `RequestOptions`, `LocalExecutionEnv`, `LocalExecutionEnvOptions`, `openProcess`, `ProcessOptions`, `RemoteProcess`,
//! `RemoteExecutionEnv`, `RemoteExecutionEnvOptions`, `acceptHostKey`, `connectSsh`, `deployDaemon`, `detectPlatform`,
//! `forgetHostKey`, `HostKeyChangedError`, `HostKeyUnknownError`, `localDaemon`, `packagedDaemon`, `RemotePlatform`,
//! `SshConnectOptions`, `SshError`, `SshTarget`, `scanHostKey`, `sshArguments`, `sshConnection`, `openTerminal`,
//! `RemoteTerminal`, `TerminalForeground`, `TerminalOptions`, `RemoteWatcher`, `RemoteWatchOptions`.
//!
//! ## Async + cancellation
//!
//! Async fns use `async_trait(?Send)` because `chord::Context` is `Rc`-based and not `Send`. `Connection` is
//! `Send + Sync`. `chord::AbortSignal` cancellation maps to `context.abort_signal()`; `Connection::request` takes a
//! [`cancellation::Cancellation`] (a `Send` `AbortSignal`), bridged via [`cancellation::Cancellation::from_chord`].

pub mod ansi;
pub mod cancellation;
pub mod connection;
pub mod durable;
pub mod errors;
pub mod file_url;
pub mod list_files;
pub mod local;
pub mod node_path;
pub mod process;
pub mod remote_env;
pub mod ssh;
pub mod terminal;
pub mod watch;

pub use connection::{
    CommandSource, Connection, ConnectionOptions, Json, RemoteError, RemoteInfo, Reply,
    RequestOptions, is_connection_lost, node_platform,
};
pub use list_files::{LocalExecutionEnv, LocalExecutionEnvOptions, list_files_over};
pub use process::{ProcessOptions, RemoteProcess, open_process};
pub use remote_env::{RemoteExecutionEnv, RemoteExecutionEnvOptions, remote_path};
pub use ssh::{
    HostKeyChangedError, HostKeyUnknownError, RemotePlatform, SshConnectOptions, SshError,
    SshTarget, accept_host_key, connect_ssh, deploy_daemon, detect_platform, forget_host_key,
    local_daemon, packaged_daemon, scan_host_key, ssh_arguments, ssh_connection,
};
pub use terminal::{RemoteTerminal, TerminalForeground, TerminalOptions, open_terminal};
pub use watch::{RemoteWatchOptions, RemoteWatcher};

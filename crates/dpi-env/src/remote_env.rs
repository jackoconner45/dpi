// `RemoteExecutionEnv`, mirroring `packages/env/src/remote-env.ts`.
//
// An `ExecutionEnv` on another machine, reached through a dpi-env daemon. Results match pi-durable's
// `NodeExecutionEnv` running on that machine: the daemon performs the system calls; this applies Node's path, error,
// and result rules. `#resolve` reproduces Node's `resolvePath` on the remote system (`~`, `~/`, `file://`, absolute,
// Windows drive-relative). Concurrency in the original (`READ_DEPTH`/`WRITE_DEPTH`) produces identical results to
// sequential reads/writes here (order preserved, short reads handled identically), so this port is sequential.
//
// `Context` is `chord::Context`; `context.abort_signal()` maps `context.abortSignal`. `#fileOp` wraps every
// operation: resolve, abort check, run, `to_file_error`.

use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use async_trait::async_trait;
use chord::Context;
use serde_json::Value;

use crate::cancellation::Cancellation;
use crate::connection::{Connection, Json, RemoteError, RequestOptions, node_platform};

pub use crate::connection::RemoteInfo;
use crate::durable::StreamDecoder;
use crate::durable::{
    BinaryReader, CreateDirOptions, CreateTempFileOptions, DirPage, DirReader, ExecutionEnv,
    ExecutionError, ExecutionErrorCode, FileContent, FileError, FileErrorCode, FileInfo, FileKind,
    FileListing, FileWatcher, LineScan, ListFilesOptions, OnChange, OpenBinaryReaderOptions,
    ReadTextLinesOptions, RemoveOptions, Result, ScanLinesOptions, ShellCommand, ShellExecOptions,
    ShellExecResult, ShellOutputInfo, ShellOutputSkip, ShellStream, TextLine, TextLineReader,
    WatchTarget, err, ok,
};
use crate::errors::to_file_error;
use crate::file_url::file_url_to_path;
use crate::list_files::list_files_over;
use crate::node_path::{PathDialect, basename, join, resolve};
use crate::watch::{RemoteWatchOptions, RemoteWatcher};

const MAX_TIMEOUT_MS: f64 = 2_147_483_647.0;
const MAX_TIMEOUT_SECONDS: f64 = MAX_TIMEOUT_MS / 1000.0;
const READ_CHUNK: usize = 256 * 1024;
const WRITE_CHUNK: usize = 512 * 1024;
const READ_FILE_CHUNK: usize = 512 * 1024;
const READ_FILE_UNKNOWN_CHUNK: usize = 64 * 1024;
const READ_FILE_MAX: u64 = 2_147_483_647;
const LINE_CHUNK: usize = 64 * 1024;

/// `RemoteExecutionEnvOptions`.
#[derive(Clone)]
pub struct RemoteExecutionEnvOptions {
    /// `Arc<Connection>`.
    pub connection: Arc<Connection>,
    /// The file namespace: equal ids see the same files (`FileSystem.id`), e.g. `dpi-env:<env name>`.
    pub id: String,
    /// Working directory.
    pub cwd: String,
    /// Shell path.
    pub shell_path: Option<String>,
    /// Added to the remote environment of every command that inherits it.
    pub shell_env: Option<std::collections::BTreeMap<String, String>>,
    /// How the daemon watches.
    pub watch: RemoteWatchOptions,
}

/// An `ExecutionEnv` on another machine.
pub struct RemoteExecutionEnv {
    id: String,
    /// Working directory.
    pub cwd: String,
    /// `Arc<Connection>`.
    pub connection: Arc<Connection>,
    shell_path: Option<String>,
    shell_env: Option<std::collections::BTreeMap<String, String>>,
    watch_options: RemoteWatchOptions,
    running: Arc<Mutex<std::collections::HashMap<u64, u64>>>,
}

/// An info record from the daemon.
#[derive(Clone, Debug, Default)]
struct RemoteFileInfo {
    /// Daemon name field (unused; paths derive names locally).
    #[allow(dead_code)]
    name: String,
    kind: String,
    size: u64,
    mtime_sec: i64,
    mtime_nsec: i64,
}

impl RemoteFileInfo {
    fn from_json(v: &Value) -> RemoteFileInfo {
        RemoteFileInfo {
            name: v
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            kind: v
                .get("kind")
                .and_then(Value::as_str)
                .unwrap_or("other")
                .to_string(),
            size: v.get("size").and_then(Value::as_u64).unwrap_or(0),
            mtime_sec: v.get("mtimeSec").and_then(Value::as_i64).unwrap_or(0),
            mtime_nsec: v.get("mtimeNsec").and_then(Value::as_i64).unwrap_or(0),
        }
    }
}

#[derive(Clone, Debug, Default)]
struct RemoteDirEntry {
    name: String,
    raw: Option<Vec<u8>>,
    info: Option<RemoteFileInfo>,
    error: Option<Value>,
}

/// Node's path rules of the remote system.
pub async fn remote_path(connection: &Connection) -> Result<PathDialect, RemoteError> {
    let info = connection.info(None).await?;
    Ok(if node_platform(&info).platform == "win32" {
        PathDialect::Win32
    } else {
        PathDialect::Posix
    })
}

fn to_info(
    path: &str,
    remote: &RemoteFileInfo,
    dialect: PathDialect,
) -> Result<FileInfo, FileError> {
    let kind = match remote.kind.as_str() {
        "file" => FileKind::File,
        "directory" => FileKind::Directory,
        "symlink" => FileKind::Symlink,
        _ => {
            return err(FileError::new(
                FileErrorCode::Invalid,
                "Unsupported file type",
                Some(path.to_string()),
                None,
            ));
        }
    };
    ok(FileInfo {
        name: basename(dialect, path),
        path: path.to_string(),
        kind,
        size: remote.size,
        mtime_ms: remote.mtime_sec as f64 * 1000.0 + remote.mtime_nsec as f64 / 1e6,
    })
}

/// `readRange`, sequential.
async fn read_range<F, Fut>(
    read: F,
    offset: u64,
    length: u64,
    aborted: impl Fn() -> bool,
) -> Result<Option<Vec<u8>>, RemoteError>
where
    F: Fn(u64, usize) -> Fut,
    Fut: std::future::Future<Output = Result<Vec<u8>, RemoteError>>,
{
    let mut out: Vec<u8> = Vec::new();
    let mut total = 0u64;
    let mut next = offset;
    let _ = READ_CHUNK;
    while total < length {
        let size = (length - total).min(READ_CHUNK as u64) as usize;
        let bytes = read(next, size).await?;
        if aborted() {
            return Ok(None);
        }
        if bytes.is_empty() {
            break;
        }
        total += bytes.len() as u64;
        next += bytes.len() as u64;
        out.extend_from_slice(&bytes);
    }
    Ok(Some(out))
}

/// A daemon handle: valid only in the session that opened it.
#[derive(Clone)]
struct Handle {
    env_conn: Arc<Connection>,
    id: u64,
    session: u64,
    path: String,
}

impl Handle {
    async fn request(
        &self,
        op: &str,
        json: Json,
        options: RequestOptions,
    ) -> Result<crate::connection::Reply, RemoteError> {
        let mut json = json;
        json.insert("handle".to_string(), Value::from(self.id));
        let mut options = options;
        options.session = Some(self.session);
        self.env_conn.request(op, json, options).await
    }

    async fn pread(&self, offset: Option<u64>, length: usize) -> Result<Vec<u8>, RemoteError> {
        let mut json = Json::new();
        if let Some(o) = offset {
            json.insert("offset".to_string(), Value::from(o));
        }
        json.insert("length".to_string(), Value::from(length as u64));
        Ok(self
            .request("pread", json, RequestOptions::default())
            .await?
            .payload)
    }

    async fn close(&self) {
        let _ = self
            .request("close", Json::new(), RequestOptions::default())
            .await;
    }
}

impl RemoteExecutionEnv {
    /// Construct.
    pub fn new(options: RemoteExecutionEnvOptions) -> RemoteExecutionEnv {
        RemoteExecutionEnv {
            id: options.id,
            cwd: options.cwd,
            connection: options.connection,
            shell_path: options.shell_path,
            shell_env: options.shell_env,
            watch_options: options.watch,
            running: Arc::new(Mutex::new(std::collections::HashMap::new())),
        }
    }

    /// Node's `resolvePath` on the remote system. Connects first.
    async fn resolve(
        &self,
        path: &str,
        cancellation: Option<&Cancellation>,
    ) -> Result<String, RemoteError> {
        let info = self.connection.info(cancellation).await?;
        let windows = node_platform(&info).platform == "win32";
        let dialect = if windows {
            PathDialect::Win32
        } else {
            PathDialect::Posix
        };
        let mut normalized = path.to_string();
        if normalized == "~" {
            normalized = info.home.clone();
        } else if normalized.starts_with("~/") || (windows && normalized.starts_with("~\\")) {
            normalized = join(dialect, &[&info.home, &normalized[2..]]);
        } else if normalized.starts_with("file://") {
            if let Ok(p) = file_url_to_path(&normalized, windows) {
                normalized = p;
            }
        }
        if crate::node_path::is_absolute(dialect, &normalized) {
            return Ok(resolve(dialect, "", &[&normalized]));
        }
        if windows {
            // drive-relative path on another drive
            if let Some(drive) = win32_drive_prefix(&normalized) {
                if drive.to_lowercase()
                    != self.cwd.chars().take(2).collect::<String>().to_lowercase()
                {
                    let base = info
                        .drive_cwds
                        .get(&drive.to_uppercase())
                        .cloned()
                        .unwrap_or_else(|| info.cwd.clone());
                    let base = if base.chars().take(2).collect::<String>().to_lowercase()
                        != drive.to_lowercase()
                        && base.chars().nth(2) == Some('\\')
                    {
                        format!("{drive}\\")
                    } else {
                        base
                    };
                    return Ok(resolve(PathDialect::Win32, &base, &[&normalized]));
                }
            }
        }
        Ok(resolve(dialect, &self.cwd, &[&normalized]))
    }

    async fn open(&self, resolved: &str, json: Json) -> Result<(Handle, Value), RemoteError> {
        let mut json = json;
        json.insert("path".to_string(), Value::from(resolved.to_string()));
        let reply = self
            .connection
            .request("open", json, RequestOptions::default())
            .await?;
        let handle_id = reply
            .json
            .get("handle")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        Ok((
            Handle {
                env_conn: Arc::clone(&self.connection),
                id: handle_id,
                session: reply.session,
                path: resolved.to_string(),
            },
            reply.json,
        ))
    }

    async fn open_dir(&self, resolved: &str) -> Result<Handle, RemoteError> {
        let mut json = Json::new();
        json.insert("path".to_string(), Value::from(resolved.to_string()));
        let reply = self
            .connection
            .request("opendir", json, RequestOptions::default())
            .await?;
        let handle_id = reply
            .json
            .get("handle")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        Ok(Handle {
            env_conn: Arc::clone(&self.connection),
            id: handle_id,
            session: reply.session,
            path: resolved.to_string(),
        })
    }

    /// Node's `readFile`, with or without UTF-8 decoding, over a file opened like `open(path, "r")`.
    async fn read_file_impl(&self, path: &str, context: &Context) -> Result<Vec<u8>, FileError> {
        let cancellation = context.abort_signal().map(Cancellation::from_chord);
        let resolved = match self.resolve(path, cancellation.as_ref()).await {
            Ok(r) => r,
            Err(e) => return err(to_file_error(&e, Some(path))),
        };
        let aborted_path = resolved.clone();
        let aborted = || context.abort_signal().is_some_and(|s| s.aborted());
        let abort_err = || {
            FileError::new(
                FileErrorCode::Aborted,
                "The operation was aborted",
                Some(aborted_path.clone()),
                None,
            )
        };
        let mut json = Json::new();
        json.insert("mode".to_string(), Value::from("read"));
        let (handle, opened) = self
            .open(&resolved, json)
            .await
            .map_err(|e| to_file_error(&e, Some(&resolved)))?;
        let _guard = CloseGuard(handle.clone());
        if let Some(stat_err) = opened.get("statError") {
            if !stat_err.is_null() {
                return err(to_file_error(
                    &RemoteError::from_fields(stat_err.clone()),
                    Some(&resolved),
                ));
            }
        }
        if aborted() {
            return err(abort_err());
        }
        let stat = opened
            .get("stat")
            .map(RemoteFileInfo::from_json)
            .unwrap_or_default();
        let size = if stat.kind == "file" { stat.size } else { 0 };
        if size > READ_FILE_MAX {
            return err(FileError::new(
                FileErrorCode::Unknown,
                format!("File size ({size}) is greater than 2 GiB"),
                Some(resolved.clone()),
                None,
            ));
        }
        if size == 0 {
            let mut chunks: Vec<u8> = Vec::new();
            loop {
                if aborted() {
                    return err(abort_err());
                }
                let bytes = handle
                    .pread(None, READ_FILE_UNKNOWN_CHUNK)
                    .await
                    .map_err(|e| to_file_error(&e, Some(&resolved)))?;
                if bytes.is_empty() {
                    break;
                }
                chunks.extend_from_slice(&bytes);
            }
            return ok(chunks);
        }
        if size <= READ_FILE_CHUNK as u64 {
            let bytes = handle
                .pread(Some(0), size as usize)
                .await
                .map_err(|e| to_file_error(&e, Some(&resolved)))?;
            return ok(bytes);
        }
        match read_range(
            |at, len| {
                let h = handle.clone();
                async move { h.pread(Some(at), len).await }
            },
            0,
            size,
            aborted,
        )
        .await
        {
            Ok(Some(b)) => ok(b),
            Ok(None) => err(abort_err()),
            Err(e) => err(to_file_error(&e, Some(&resolved))),
        }
    }

    /// Node's `writeFile`/`appendFile`.
    async fn write_impl(
        &self,
        path: &str,
        content: &FileContent,
        append: bool,
        context: &Context,
    ) -> Result<(), FileError> {
        let bytes = content.as_bytes();
        let cancellation = context.abort_signal().map(Cancellation::from_chord);
        let resolved = match self.resolve(path, cancellation.as_ref()).await {
            Ok(r) => r,
            Err(e) => return err(to_file_error(&e, Some(path))),
        };
        if context.abort_signal().is_some_and(|s| s.aborted()) {
            return err(FileError::new(
                FileErrorCode::Aborted,
                "aborted",
                Some(resolved.clone()),
                None,
            ));
        }
        let resolved2 = resolved.clone();
        let first = bytes[..bytes.len().min(WRITE_CHUNK)].to_vec();
        let keep = bytes.len() > WRITE_CHUNK;
        let mut json = Json::new();
        json.insert("path".to_string(), Value::from(resolved.clone()));
        json.insert("append".to_string(), Value::from(append));
        json.insert("keep".to_string(), Value::from(keep));
        let signal_aborted = || !append && context.abort_signal().is_some_and(|s| s.aborted());
        let request = self
            .connection
            .request(
                "write",
                json,
                RequestOptions {
                    payload: Some(first),
                    ..RequestOptions::default()
                },
            )
            .await
            .map_err(|e| to_file_error(&e, Some(&resolved)))?;
        if keep {
            let handle_id = request
                .json
                .get("handle")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let handle = Handle {
                env_conn: Arc::clone(&self.connection),
                id: handle_id,
                session: request.session,
                path: resolved.clone(),
            };
            let mut offset = WRITE_CHUNK;
            let result = async {
                while offset < bytes.len() {
                    if signal_aborted() {
                        return err::<(), _>(FileError::new(
                            FileErrorCode::Aborted,
                            "The operation was aborted",
                            Some(resolved2.clone()),
                            None,
                        ));
                    }
                    let chunk = bytes[offset..(offset + WRITE_CHUNK).min(bytes.len())].to_vec();
                    handle
                        .request(
                            "writeChunk",
                            Json::new(),
                            RequestOptions {
                                payload: Some(chunk),
                                ..RequestOptions::default()
                            },
                        )
                        .await
                        .map_err(|e| to_file_error(&e, Some(&resolved2)))?;
                    offset += WRITE_CHUNK;
                }
                ok::<(), _>(())
            }
            .await;
            handle.close().await;
            result?;
        }
        if append && context.abort_signal().is_some_and(|s| s.aborted()) {
            return err(FileError::new(
                FileErrorCode::Aborted,
                "aborted",
                Some(resolved),
                None,
            ));
        }
        ok(())
    }
}

struct CloseGuard(Handle);

impl Drop for CloseGuard {
    fn drop(&mut self) {
        let handle = self.0.clone();
        tokio::spawn(async move {
            handle.close().await;
        });
    }
}

fn win32_drive_prefix(s: &str) -> Option<String> {
    let b = s.as_bytes();
    if b.len() >= 2
        && b[0].is_ascii_alphabetic()
        && b[1] == b':'
        && (b.len() < 3 || (b[2] != b'\\' && b[2] != b'/'))
    {
        Some(s[0..2].to_string())
    } else {
        None
    }
}

#[async_trait(?Send)]
impl ExecutionEnv for RemoteExecutionEnv {
    fn id(&self) -> &str {
        &self.id
    }
    fn cwd(&self) -> &str {
        &self.cwd
    }

    async fn absolute_path(&self, path: &str, context: &Context) -> Result<String, FileError> {
        let cancellation = context.abort_signal().map(Cancellation::from_chord);
        match self.resolve(path, cancellation.as_ref()).await {
            Ok(r) => ok(r),
            Err(e) => err(to_file_error(&e, Some(path))),
        }
    }

    async fn join_path(&self, parts: &[String], _context: &Context) -> Result<String, FileError> {
        match remote_path(&self.connection).await {
            Ok(dialect) => {
                let refs: Vec<&str> = parts.iter().map(|s| s.as_str()).collect();
                ok(join(dialect, &refs))
            }
            Err(e) => err(to_file_error(&e, None)),
        }
    }

    async fn read_text_file(&self, path: &str, context: &Context) -> Result<String, FileError> {
        match self.read_file_impl(path, context).await {
            Ok(bytes) => ok(String::from_utf8_lossy(&bytes).into_owned()),
            Err(e) => err(e),
        }
    }

    async fn read_binary_file(&self, path: &str, context: &Context) -> Result<Vec<u8>, FileError> {
        self.read_file_impl(path, context).await
    }

    async fn open_binary_reader(
        &self,
        path: &str,
        options: OpenBinaryReaderOptions,
        context: &Context,
    ) -> Result<Box<dyn BinaryReader>, FileError> {
        let cancellation = context.abort_signal().map(Cancellation::from_chord);
        let resolved = match self.resolve(path, cancellation.as_ref()).await {
            Ok(r) => r,
            Err(e) => return err(to_file_error(&e, Some(path))),
        };
        if context.abort_signal().is_some_and(|s| s.aborted()) {
            return err(FileError::new(
                FileErrorCode::Aborted,
                "aborted",
                Some(resolved.clone()),
                None,
            ));
        }
        let mut json = Json::new();
        json.insert("noFollow".to_string(), Value::from(options.no_follow));
        match self.open(&resolved, json).await {
            Ok((handle, _)) => {
                ok(Box::new(RemoteBinaryReader::new(handle)) as Box<dyn BinaryReader>)
            }
            Err(e) => err(to_file_error(&e, Some(&resolved))),
        }
    }

    async fn open_text_line_reader(
        &self,
        path: &str,
        context: &Context,
    ) -> Result<Box<dyn TextLineReader>, FileError> {
        let cancellation = context.abort_signal().map(Cancellation::from_chord);
        let resolved = match self.resolve(path, cancellation.as_ref()).await {
            Ok(r) => r,
            Err(e) => return err(to_file_error(&e, Some(path))),
        };
        if context.abort_signal().is_some_and(|s| s.aborted()) {
            return err(FileError::new(
                FileErrorCode::Aborted,
                "aborted",
                Some(resolved.clone()),
                None,
            ));
        }
        let mut json = Json::new();
        json.insert("mode".to_string(), Value::from("read"));
        match self.open(&resolved, json).await {
            Ok((handle, _)) => {
                ok(Box::new(RemoteTextLineReader::new(handle)) as Box<dyn TextLineReader>)
            }
            Err(e) => err(to_file_error(&e, Some(&resolved))),
        }
    }

    async fn read_text_lines(
        &self,
        path: &str,
        options: ReadTextLinesOptions,
        context: &Context,
    ) -> Result<Vec<String>, FileError> {
        if options.max_lines == Some(0) {
            return ok(Vec::new());
        }
        let opened = self.open_text_line_reader(path, context).await?;
        let mut lines = Vec::new();
        let result = async {
            while options.max_lines.is_none_or(|m| (lines.len() as u64) < m) {
                match opened.read_line(context).await {
                    Ok(Some(line)) => lines.push(line.text),
                    Ok(None) => break,
                    Err(e) => return err::<Vec<String>, _>(e),
                }
            }
            ok(lines)
        }
        .await;
        opened.close(context).await;
        result
    }

    async fn write_file(
        &self,
        path: &str,
        content: FileContent,
        context: &Context,
    ) -> Result<(), FileError> {
        self.write_impl(path, &content, false, context).await
    }

    async fn append_file(
        &self,
        path: &str,
        content: FileContent,
        context: &Context,
    ) -> Result<(), FileError> {
        self.write_impl(path, &content, true, context).await
    }

    async fn truncate_file(
        &self,
        path: &str,
        size: u64,
        context: &Context,
    ) -> Result<(), FileError> {
        let cancellation = context.abort_signal().map(Cancellation::from_chord);
        let resolved = match self.resolve(path, cancellation.as_ref()).await {
            Ok(r) => r,
            Err(e) => return err(to_file_error(&e, Some(path))),
        };
        if context.abort_signal().is_some_and(|s| s.aborted()) {
            return err(FileError::new(
                FileErrorCode::Aborted,
                "aborted",
                Some(resolved.clone()),
                None,
            ));
        }
        let mut json = Json::new();
        json.insert("path".to_string(), Value::from(resolved.clone()));
        json.insert("size".to_string(), Value::from(size));
        let resolved2 = resolved.clone();
        match self
            .connection
            .request("truncate", json, RequestOptions::default())
            .await
        {
            Ok(_) => {
                if context.abort_signal().is_some_and(|s| s.aborted()) {
                    err(FileError::new(
                        FileErrorCode::Aborted,
                        "aborted",
                        Some(resolved2),
                        None,
                    ))
                } else {
                    ok(())
                }
            }
            Err(e) => err(to_file_error(&e, Some(&resolved))),
        }
    }

    async fn flush_file(&self, path: &str, context: &Context) -> Result<(), FileError> {
        let cancellation = context.abort_signal().map(Cancellation::from_chord);
        let resolved = match self.resolve(path, cancellation.as_ref()).await {
            Ok(r) => r,
            Err(e) => return err(to_file_error(&e, Some(path))),
        };
        if context.abort_signal().is_some_and(|s| s.aborted()) {
            return err(FileError::new(
                FileErrorCode::Aborted,
                "aborted",
                Some(resolved.clone()),
                None,
            ));
        }
        let mut json = Json::new();
        json.insert("path".to_string(), Value::from(resolved.clone()));
        let resolved2 = resolved.clone();
        match self
            .connection
            .request("fsync", json, RequestOptions::default())
            .await
        {
            Ok(_) => {
                if context.abort_signal().is_some_and(|s| s.aborted()) {
                    err(FileError::new(
                        FileErrorCode::Aborted,
                        "aborted",
                        Some(resolved2),
                        None,
                    ))
                } else {
                    ok(())
                }
            }
            Err(e) => err(to_file_error(&e, Some(&resolved))),
        }
    }

    async fn rename_file(
        &self,
        source_path: &str,
        destination_path: &str,
        context: &Context,
    ) -> Result<(), FileError> {
        let cancellation = context.abort_signal().map(Cancellation::from_chord);
        let source = match self.resolve(source_path, cancellation.as_ref()).await {
            Ok(s) => s,
            Err(e) => return err(to_file_error(&e, Some(source_path))),
        };
        let destination = match self.resolve(destination_path, cancellation.as_ref()).await {
            Ok(d) => d,
            Err(e) => return err(to_file_error(&e, Some(source_path))),
        };
        if context.abort_signal().is_some_and(|s| s.aborted()) {
            return err(FileError::new(
                FileErrorCode::Aborted,
                "aborted",
                Some(destination.clone()),
                None,
            ));
        }
        let mut json = Json::new();
        json.insert("path".to_string(), Value::from(source.clone()));
        json.insert("to".to_string(), Value::from(destination));
        match self
            .connection
            .request("rename", json, RequestOptions::default())
            .await
        {
            Ok(_) => ok(()),
            Err(e) => err(to_file_error(&e, Some(&source))),
        }
    }

    async fn file_info(&self, path: &str, context: &Context) -> Result<FileInfo, FileError> {
        let cancellation = context.abort_signal().map(Cancellation::from_chord);
        let resolved = match self.resolve(path, cancellation.as_ref()).await {
            Ok(r) => r,
            Err(e) => return err(to_file_error(&e, Some(path))),
        };
        if context.abort_signal().is_some_and(|s| s.aborted()) {
            return err(FileError::new(
                FileErrorCode::Aborted,
                "aborted",
                Some(resolved.clone()),
                None,
            ));
        }
        let dialect = match remote_path(&self.connection).await {
            Ok(d) => d,
            Err(e) => return err(to_file_error(&e, Some(&resolved))),
        };
        let mut json = Json::new();
        json.insert("path".to_string(), Value::from(resolved.clone()));
        match self
            .connection
            .request("lstat", json, RequestOptions::default())
            .await
        {
            Ok(reply) => to_info(&resolved, &RemoteFileInfo::from_json(&reply.json), dialect),
            Err(e) => err(to_file_error(&e, Some(&resolved))),
        }
    }

    async fn list_dir(&self, path: &str, context: &Context) -> Result<Vec<FileInfo>, FileError> {
        let cancellation = context.abort_signal().map(Cancellation::from_chord);
        let resolved = match self.resolve(path, cancellation.as_ref()).await {
            Ok(r) => r,
            Err(e) => return err(to_file_error(&e, Some(path))),
        };
        if context.abort_signal().is_some_and(|s| s.aborted()) {
            return err(FileError::new(
                FileErrorCode::Aborted,
                "aborted",
                Some(resolved.clone()),
                None,
            ));
        }
        let resolved2 = resolved.clone();
        let dialect = match remote_path(&self.connection).await {
            Ok(d) => d,
            Err(e) => return err(to_file_error(&e, Some(&resolved))),
        };
        let handle = match self.open_dir(&resolved).await {
            Ok(h) => h,
            Err(e) => return err(to_file_error(&e, Some(&resolved))),
        };
        let mut entries: Vec<RemoteDirEntry> = Vec::new();
        let collect = async {
            let mut done = false;
            while !done {
                let mut json = Json::new();
                json.insert("max".to_string(), Value::from(1000u64));
                let reply = handle
                    .request("readdir", json, RequestOptions::default())
                    .await
                    .map_err(|e| to_file_error(&e, Some(&resolved2)))?;
                let page: Vec<RemoteDirEntry> = reply
                    .json
                    .get("entries")
                    .and_then(Value::as_array)
                    .map(|a| a.iter().map(parse_dir_entry).collect())
                    .unwrap_or_default();
                entries.extend(page);
                done = reply.json.get("done") == Some(&Value::Bool(true));
            }
            ok::<(), _>(())
        }
        .await;
        handle.close().await;
        collect?;
        // libuv sorts names by their bytes on POSIX; on Windows it keeps the file system's order.
        if dialect == PathDialect::Posix {
            entries.sort_by_key(entry_raw);
        }
        let mut infos = Vec::new();
        for entry in &entries {
            if context.abort_signal().is_some_and(|s| s.aborted()) {
                return err(FileError::new(
                    FileErrorCode::Aborted,
                    "aborted",
                    Some(resolved.clone()),
                    None,
                ));
            }
            let entry_path = resolve(dialect, &resolved, &[&entry.name]);
            if let Some(error) = &entry.error {
                if error.get("code").and_then(Value::as_str) == Some("ENOENT") {
                    continue;
                }
                return err(to_file_error(
                    &RemoteError::from_fields(error.clone()),
                    Some(&entry_path),
                ));
            }
            if let Some(info) = &entry.info {
                if let Ok(fi) = to_info(&entry_path, info, dialect) {
                    infos.push(fi);
                }
            }
        }
        ok(infos)
    }

    async fn list_files(
        &self,
        path: &str,
        options: Option<ListFilesOptions>,
        context: &Context,
    ) -> Result<FileListing, FileError> {
        let cancellation = context.abort_signal().map(Cancellation::from_chord);
        let resolved = match self.resolve(path, cancellation.as_ref()).await {
            Ok(r) => r,
            Err(e) => return err(to_file_error(&e, Some(path))),
        };
        list_files_over(&self.connection, &resolved, options.as_ref(), context).await
    }

    async fn open_dir_reader(
        &self,
        path: &str,
        context: &Context,
    ) -> Result<Box<dyn DirReader>, FileError> {
        let cancellation = context.abort_signal().map(Cancellation::from_chord);
        let resolved = match self.resolve(path, cancellation.as_ref()).await {
            Ok(r) => r,
            Err(e) => return err(to_file_error(&e, Some(path))),
        };
        if context.abort_signal().is_some_and(|s| s.aborted()) {
            return err(FileError::new(
                FileErrorCode::Aborted,
                "aborted",
                Some(resolved.clone()),
                None,
            ));
        }
        match self.open_dir(&resolved).await {
            Ok(handle) => ok(
                Box::new(RemoteDirReader::new(handle, Arc::clone(&self.connection)))
                    as Box<dyn DirReader>,
            ),
            Err(e) => err(to_file_error(&e, Some(&resolved))),
        }
    }

    async fn canonical_path(&self, path: &str, context: &Context) -> Result<String, FileError> {
        let cancellation = context.abort_signal().map(Cancellation::from_chord);
        let resolved = match self.resolve(path, cancellation.as_ref()).await {
            Ok(r) => r,
            Err(e) => return err(to_file_error(&e, Some(path))),
        };
        if context.abort_signal().is_some_and(|s| s.aborted()) {
            return err(FileError::new(
                FileErrorCode::Aborted,
                "aborted",
                Some(resolved.clone()),
                None,
            ));
        }
        let mut json = Json::new();
        json.insert("path".to_string(), Value::from(resolved.clone()));
        match self
            .connection
            .request("realpath", json, RequestOptions::default())
            .await
        {
            Ok(reply) => ok(reply
                .json
                .get("path")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string()),
            Err(e) => err(to_file_error(&e, Some(&resolved))),
        }
    }

    async fn exists(&self, path: &str, context: &Context) -> Result<bool, FileError> {
        match self.file_info(path, context).await {
            Ok(_) => ok(true),
            Err(e) if e.code == FileErrorCode::NotFound => ok(false),
            Err(e) => err(e),
        }
    }

    async fn create_dir(
        &self,
        path: &str,
        options: CreateDirOptions,
        context: &Context,
    ) -> Result<(), FileError> {
        let cancellation = context.abort_signal().map(Cancellation::from_chord);
        let resolved = match self.resolve(path, cancellation.as_ref()).await {
            Ok(r) => r,
            Err(e) => return err(to_file_error(&e, Some(path))),
        };
        if context.abort_signal().is_some_and(|s| s.aborted()) {
            return err(FileError::new(
                FileErrorCode::Aborted,
                "aborted",
                Some(resolved.clone()),
                None,
            ));
        }
        let mut json = Json::new();
        json.insert("path".to_string(), Value::from(resolved.clone()));
        json.insert("recursive".to_string(), Value::from(options.recursive));
        match self
            .connection
            .request("mkdir", json, RequestOptions::default())
            .await
        {
            Ok(_) => ok(()),
            Err(e) => err(to_file_error(&e, Some(&resolved))),
        }
    }

    async fn remove(
        &self,
        path: &str,
        options: RemoveOptions,
        context: &Context,
    ) -> Result<(), FileError> {
        let cancellation = context.abort_signal().map(Cancellation::from_chord);
        let resolved = match self.resolve(path, cancellation.as_ref()).await {
            Ok(r) => r,
            Err(e) => return err(to_file_error(&e, Some(path))),
        };
        if context.abort_signal().is_some_and(|s| s.aborted()) {
            return err(FileError::new(
                FileErrorCode::Aborted,
                "aborted",
                Some(resolved.clone()),
                None,
            ));
        }
        let mut json = Json::new();
        json.insert("path".to_string(), Value::from(resolved.clone()));
        json.insert("recursive".to_string(), Value::from(options.recursive));
        json.insert("force".to_string(), Value::from(options.force));
        match self
            .connection
            .request("rm", json, RequestOptions::default())
            .await
        {
            Ok(_) => ok(()),
            Err(e) => err(to_file_error(&e, Some(&resolved))),
        }
    }

    async fn create_temp_dir(
        &self,
        prefix: Option<&str>,
        context: &Context,
    ) -> Result<String, FileError> {
        if context.abort_signal().is_some_and(|s| s.aborted()) {
            return err(FileError::new(
                FileErrorCode::Aborted,
                "aborted",
                None,
                None,
            ));
        }
        let cancellation = context.abort_signal().map(Cancellation::from_chord);
        let info = match self.connection.info(cancellation.as_ref()).await {
            Ok(i) => i,
            Err(e) => return err(to_file_error(&e, None)),
        };
        let dialect = if node_platform(&info).platform == "win32" {
            PathDialect::Win32
        } else {
            PathDialect::Posix
        };
        let mut json = Json::new();
        json.insert(
            "path".to_string(),
            Value::from(join(dialect, &[&info.tmpdir, prefix.unwrap_or("tmp-")])),
        );
        match self
            .connection
            .request("mkdtemp", json, RequestOptions::default())
            .await
        {
            Ok(reply) => ok(reply
                .json
                .get("path")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string()),
            Err(e) => err(to_file_error(&e, None)),
        }
    }

    async fn create_temp_file(
        &self,
        options: CreateTempFileOptions,
        context: &Context,
    ) -> Result<String, FileError> {
        let dir = self.create_temp_dir(Some("tmp-"), context).await?;
        let dialect = match remote_path(&self.connection).await {
            Ok(d) => d,
            Err(e) => return err(to_file_error(&e, None)),
        };
        let name = format!(
            "{}{}{}",
            options.prefix.unwrap_or_default(),
            uuid_v4(),
            options.suffix.unwrap_or_default()
        );
        let file_path = join(dialect, &[&dir, &name]);
        let mut json = Json::new();
        json.insert("path".to_string(), Value::from(file_path.clone()));
        json.insert("append".to_string(), Value::from(false));
        json.insert("parents".to_string(), Value::from(false));
        match self
            .connection
            .request(
                "write",
                json,
                RequestOptions {
                    payload: Some(Vec::new()),
                    ..RequestOptions::default()
                },
            )
            .await
        {
            Ok(_) => ok(file_path),
            Err(e) => err(to_file_error(&e, Some(&file_path))),
        }
    }

    async fn watch(
        &self,
        targets: &[WatchTarget],
        on_change: OnChange,
        context: &Context,
    ) -> Result<Box<dyn FileWatcher>, FileError> {
        if context.abort_signal().is_some_and(|s| s.aborted()) {
            return err(FileError::new(
                FileErrorCode::Aborted,
                "aborted",
                None,
                None,
            ));
        }
        let cancellation = context.abort_signal().map(Cancellation::from_chord);
        // resolve all targets
        let mut resolved = Vec::new();
        for target in targets {
            let path = match self.resolve(&target.path, cancellation.as_ref()).await {
                Ok(p) => p,
                Err(e) => return err(to_file_error(&e, Some(&target.path))),
            };
            resolved.push(WatchTarget {
                path,
                recursive: target.recursive,
                exclude: target.exclude.clone(),
            });
        }
        if context.abort_signal().is_some_and(|s| s.aborted()) {
            return err(FileError::new(
                FileErrorCode::Aborted,
                "aborted",
                None,
                None,
            ));
        }
        match RemoteWatcher::open(
            Arc::clone(&self.connection),
            resolved,
            on_change,
            self.watch_options.clone(),
        )
        .await
        {
            Ok(w) => {
                if context.abort_signal().is_some_and(|s| s.aborted()) {
                    w.stop(context).await;
                    return err(FileError::new(
                        FileErrorCode::Aborted,
                        "aborted",
                        None,
                        None,
                    ));
                }
                ok(Box::new(w) as Box<dyn FileWatcher>)
            }
            Err(e) => err(to_file_error_file(e)),
        }
    }

    async fn exec(
        &self,
        command: ShellCommand,
        options: Option<ShellExecOptions>,
        context: &Context,
    ) -> Result<ShellExecResult, ExecutionError> {
        remote_exec(self, command, options, context).await
    }

    async fn cleanup(&self, _context: &Context) {
        let running: Vec<(u64, u64)> = self.running.lock().unwrap().drain().collect();
        for (id, session) in running {
            self.connection.kill(id, session).await;
        }
    }
}

fn to_file_error_file(e: FileError) -> FileError {
    e
}

fn entry_raw(entry: &RemoteDirEntry) -> Vec<u8> {
    entry
        .raw
        .clone()
        .unwrap_or_else(|| entry.name.clone().into_bytes())
}

fn parse_dir_entry(v: &Value) -> RemoteDirEntry {
    RemoteDirEntry {
        name: v
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        raw: v.get("raw").and_then(Value::as_array).map(|a| {
            a.iter()
                .filter_map(|x| x.as_u64().map(|n| n as u8))
                .collect()
        }),
        info: v
            .get("info")
            .filter(|i| !i.is_null())
            .map(RemoteFileInfo::from_json),
        error: v.get("error").filter(|e| !e.is_null()).cloned(),
    }
}

fn uuid_v4() -> String {
    use rand::RngCore;
    let mut b = [0u8; 16];
    rand::rng().fill_bytes(&mut b);
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        b[0],
        b[1],
        b[2],
        b[3],
        b[4],
        b[5],
        b[6],
        b[7],
        b[8],
        b[9],
        b[10],
        b[11],
        b[12],
        b[13],
        b[14],
        b[15]
    )
}

// ---------- Remote readers ----------

struct RemoteBinaryReader {
    handle: Handle,
    closed: AtomicBool,
}

impl RemoteBinaryReader {
    fn new(handle: Handle) -> Self {
        RemoteBinaryReader {
            handle,
            closed: AtomicBool::new(false),
        }
    }
    fn closed_result<T>(&self) -> Result<T, FileError> {
        err(FileError::new(
            FileErrorCode::Invalid,
            "Binary reader is closed",
            Some(self.handle.path.clone()),
            None,
        ))
    }
}

#[async_trait(?Send)]
impl BinaryReader for RemoteBinaryReader {
    async fn info(&self, context: &Context) -> Result<FileInfo, FileError> {
        if context.abort_signal().is_some_and(|s| s.aborted()) {
            return err(FileError::new(
                FileErrorCode::Aborted,
                "aborted",
                Some(self.handle.path.clone()),
                None,
            ));
        }
        if self.closed.load(Ordering::SeqCst) {
            return self.closed_result();
        }
        let dialect = match remote_path(&self.handle.env_conn).await {
            Ok(d) => d,
            Err(e) => return err(to_file_error(&e, Some(&self.handle.path))),
        };
        match self
            .handle
            .request("fstat", Json::new(), RequestOptions::default())
            .await
        {
            Ok(reply) => to_info(
                &self.handle.path,
                &RemoteFileInfo::from_json(&reply.json),
                dialect,
            ),
            Err(e) => err(to_file_error(&e, Some(&self.handle.path))),
        }
    }

    async fn read(
        &self,
        offset: u64,
        length: u64,
        context: &Context,
    ) -> Result<Vec<u8>, FileError> {
        if context.abort_signal().is_some_and(|s| s.aborted()) {
            return err(FileError::new(
                FileErrorCode::Aborted,
                "aborted",
                Some(self.handle.path.clone()),
                None,
            ));
        }
        if self.closed.load(Ordering::SeqCst) {
            return self.closed_result();
        }
        let path = self.handle.path.clone();
        let aborted = || context.abort_signal().is_some_and(|s| s.aborted());
        let read = read_range(
            |at, size| {
                let h = self.handle.clone();
                async move { h.pread(Some(at), size).await }
            },
            offset,
            length,
            aborted,
        )
        .await;
        match read {
            Ok(Some(b)) => ok(b),
            Ok(None) => err(FileError::new(
                FileErrorCode::Aborted,
                "aborted",
                Some(path),
                None,
            )),
            Err(e) => err(to_file_error(&e, Some(&path))),
        }
    }

    async fn scan_lines(
        &self,
        options: ScanLinesOptions,
        context: &Context,
    ) -> Result<LineScan, FileError> {
        if context.abort_signal().is_some_and(|s| s.aborted()) {
            return err(FileError::new(
                FileErrorCode::Aborted,
                "aborted",
                Some(self.handle.path.clone()),
                None,
            ));
        }
        if self.closed.load(Ordering::SeqCst) {
            return self.closed_result();
        }
        let mut json = Json::new();
        json.insert("startLine".to_string(), Value::from(options.start_line));
        if let Some(end) = options.end_line {
            json.insert("endLine".to_string(), Value::from(end));
        }
        let req_options = RequestOptions {
            cancellation: context.abort_signal().map(Cancellation::from_chord),
            ..RequestOptions::default()
        };
        match self.handle.request("scanLines", json, req_options).await {
            Ok(reply) => ok(scan_from_json(&reply.json)),
            Err(e) => err(to_file_error(&e, Some(&self.handle.path))),
        }
    }

    async fn close(&self, _context: &Context) {
        if self.closed.swap(true, Ordering::SeqCst) {
            return;
        }
        self.handle.close().await;
    }
}

fn scan_from_json(v: &Value) -> LineScan {
    let n = |k: &str| v.get(k).and_then(Value::as_u64).unwrap_or(0);
    LineScan {
        newlines: n("newlines"),
        start: n("start"),
        end: n("end"),
        first_line_end: n("firstLineEnd"),
        last_line_start: n("lastLineStart"),
        selected_bytes: n("selectedBytes"),
        first_line_bytes: n("firstLineBytes"),
    }
}

struct RemoteDirReader {
    handle: Handle,
    connection: Arc<Connection>,
    done: AtomicBool,
    closed: AtomicBool,
}

impl RemoteDirReader {
    fn new(handle: Handle, connection: Arc<Connection>) -> Self {
        RemoteDirReader {
            handle,
            connection,
            done: AtomicBool::new(false),
            closed: AtomicBool::new(false),
        }
    }
}

#[async_trait(?Send)]
impl DirReader for RemoteDirReader {
    async fn next(&self, max_entries: u64, context: &Context) -> Result<DirPage, FileError> {
        let path = self.handle.path.clone();
        if context.abort_signal().is_some_and(|s| s.aborted()) {
            return err(FileError::new(
                FileErrorCode::Aborted,
                "aborted",
                Some(path.clone()),
                None,
            ));
        }
        if self.closed.load(Ordering::SeqCst) {
            return err(FileError::new(
                FileErrorCode::Invalid,
                "Directory reader is closed",
                Some(path.clone()),
                None,
            ));
        }
        if max_entries == 0 {
            return err(FileError::new(
                FileErrorCode::Invalid,
                "maxEntries must be a positive safe integer",
                Some(path.clone()),
                None,
            ));
        }
        let dialect = match remote_path(&self.connection).await {
            Ok(d) => d,
            Err(e) => return err(to_file_error(&e, Some(&path))),
        };
        let mut entries = Vec::new();
        while !self.done.load(Ordering::SeqCst) && (entries.len() as u64) < max_entries {
            let mut json = Json::new();
            json.insert(
                "max".to_string(),
                Value::from(max_entries - entries.len() as u64),
            );
            let reply = match self
                .handle
                .request("readdir", json, RequestOptions::default())
                .await
            {
                Ok(r) => r,
                Err(e) => return err(to_file_error(&e, Some(&path))),
            };
            if context.abort_signal().is_some_and(|s| s.aborted()) {
                return err(FileError::new(
                    FileErrorCode::Aborted,
                    "aborted",
                    Some(path.clone()),
                    None,
                ));
            }
            let page: Vec<RemoteDirEntry> = reply
                .json
                .get("entries")
                .and_then(Value::as_array)
                .map(|a| a.iter().map(parse_dir_entry).collect())
                .unwrap_or_default();
            for entry in &page {
                let entry_path = resolve(dialect, &path, &[&entry.name]);
                if let Some(error) = &entry.error {
                    if error.get("code").and_then(Value::as_str) == Some("ENOENT") {
                        continue;
                    }
                    return err(to_file_error(
                        &RemoteError::from_fields(error.clone()),
                        Some(&entry_path),
                    ));
                }
                if let Some(info) = &entry.info {
                    if let Ok(fi) = to_info(&entry_path, info, dialect) {
                        entries.push(fi);
                    }
                }
            }
            self.done.store(
                reply.json.get("done") == Some(&Value::Bool(true)),
                Ordering::SeqCst,
            );
        }
        ok(DirPage {
            entries,
            done: self.done.load(Ordering::SeqCst),
        })
    }

    async fn close(&self, _context: &Context) {
        if self.closed.swap(true, Ordering::SeqCst) {
            return;
        }
        self.handle.close().await;
    }
}

/// `NodeTextLineReader`: positional reads of a file opened like `open(path, "r")`.
struct RemoteTextLineReader {
    handle: Handle,
    decoder: std::sync::Mutex<StreamDecoder>,
    offset: AtomicU64,
    buffered: std::sync::Mutex<String>,
    ended: AtomicBool,
    closed: AtomicBool,
}

impl RemoteTextLineReader {
    fn new(handle: Handle) -> Self {
        RemoteTextLineReader {
            handle,
            decoder: std::sync::Mutex::new(StreamDecoder::new()),
            offset: AtomicU64::new(0),
            buffered: std::sync::Mutex::new(String::new()),
            ended: AtomicBool::new(false),
            closed: AtomicBool::new(false),
        }
    }
}

#[async_trait(?Send)]
impl TextLineReader for RemoteTextLineReader {
    async fn read_line(&self, context: &Context) -> Result<Option<TextLine>, FileError> {
        let path = self.handle.path.clone();
        if context.abort_signal().is_some_and(|s| s.aborted()) {
            return err(FileError::new(
                FileErrorCode::Aborted,
                "aborted",
                Some(path.clone()),
                None,
            ));
        }
        if self.closed.load(Ordering::SeqCst) {
            return err(FileError::new(
                FileErrorCode::Invalid,
                "Text line reader is closed",
                Some(path.clone()),
                None,
            ));
        }
        let mut newline = self.buffered.lock().unwrap().find('\n');
        while newline.is_none() && !self.ended.load(Ordering::SeqCst) {
            let offset = self.offset.load(Ordering::SeqCst);
            let bytes = self
                .handle
                .pread(Some(offset), LINE_CHUNK)
                .await
                .map_err(|e| to_file_error(&e, Some(&path)))?;
            if context.abort_signal().is_some_and(|s| s.aborted()) {
                return err(FileError::new(
                    FileErrorCode::Aborted,
                    "aborted",
                    Some(path.clone()),
                    None,
                ));
            }
            self.offset.fetch_add(bytes.len() as u64, Ordering::SeqCst);
            let ended = bytes.is_empty();
            self.ended.store(ended, Ordering::SeqCst);
            let text = {
                let mut d = self.decoder.lock().unwrap();
                if ended {
                    d.decode_end()
                } else {
                    d.decode(&bytes)
                }
            };
            let found = text.find('\n');
            let mut buf = self.buffered.lock().unwrap();
            if let Some(pos) = found {
                newline = Some(buf.len() + pos);
            }
            buf.push_str(&text);
        }
        let mut buf = self.buffered.lock().unwrap();
        if let Some(idx) = newline.or_else(|| buf.find('\n')) {
            let text = buf[..idx].to_string();
            *buf = buf[idx + 1..].to_string();
            return ok(Some(TextLine {
                text,
                terminated: true,
            }));
        }
        if buf.is_empty() {
            return ok(None);
        }
        let text = std::mem::take(&mut *buf);
        ok(Some(TextLine {
            text,
            terminated: false,
        }))
    }

    async fn close(&self, _context: &Context) {
        if self.closed.swap(true, Ordering::SeqCst) {
            return;
        }
        *self.buffered.lock().unwrap() = String::new();
        self.handle.close().await;
    }
}

// ---------- exec ----------

async fn remote_exec(
    env: &RemoteExecutionEnv,
    command: ShellCommand,
    options: Option<ShellExecOptions>,
    context: &Context,
) -> Result<ShellExecResult, ExecutionError> {
    let options = options.unwrap_or_default();
    let controller = crate::cancellation::CancellationController::new();
    let cancellation = controller.cancellation();
    if context.abort_signal().is_some_and(|s| s.aborted()) {
        return err(ExecutionError::new(ExecutionErrorCode::Aborted, "aborted"));
    }
    // bridge context abort -> controller
    if let Some(sig) = context.abort_signal() {
        let target = cancellation.clone();
        sig.add_listener(std::rc::Rc::new(move || target.abort()));
    }
    let timeout = options.timeout;
    if let Some(t) = timeout {
        if !t.is_finite() || t <= 0.0 {
            return err(ExecutionError::new(
                ExecutionErrorCode::Timeout,
                "Invalid timeout: must be a finite number of seconds",
            ));
        }
        if t * 1000.0 > MAX_TIMEOUT_MS {
            return err(ExecutionError::new(
                ExecutionErrorCode::Timeout,
                format!("Invalid timeout: maximum is {MAX_TIMEOUT_SECONDS} seconds"),
            ));
        }
    }
    let inherit_env = options.inherit_env.unwrap_or(true);
    let mut env_map: std::collections::BTreeMap<String, String> = std::collections::BTreeMap::new();
    if inherit_env {
        if let Some(base) = &env.shell_env {
            for (k, v) in base {
                env_map.insert(k.clone(), v.clone());
            }
        }
    }
    if let Some(extra) = &options.env {
        for (k, v) in extra {
            env_map.insert(k.clone(), v.clone());
        }
    }
    let cwd = match &options.cwd {
        Some(c) => match env.resolve(c, Some(&cancellation)).await {
            Ok(r) => r,
            Err(e) => {
                if cancellation.aborted() {
                    return err(ExecutionError::new(ExecutionErrorCode::Aborted, "aborted"));
                }
                return err(ExecutionError::new(
                    ExecutionErrorCode::Unknown,
                    e.message.clone(),
                ));
            }
        },
        None => env.cwd.clone(),
    };
    if cancellation.aborted() {
        return err(ExecutionError::new(ExecutionErrorCode::Aborted, "aborted"));
    }
    let mut json = Json::new();
    match &command {
        ShellCommand::Shell(cmd) => json.insert("command".to_string(), Value::from(cmd.clone())),
        ShellCommand::Argv(argv) => json.insert("argv".to_string(), Value::from(argv.clone())),
    };
    json.insert("cwd".to_string(), Value::from(cwd));
    json.insert(
        "env".to_string(),
        serde_json::to_value(&env_map).unwrap_or(Value::Null),
    );
    json.insert("inheritEnv".to_string(), Value::from(inherit_env));
    if let Some(shell_path) = &env.shell_path {
        json.insert("shellPath".to_string(), Value::from(shell_path.clone()));
    }
    if let Some(t) = timeout {
        json.insert("timeoutMs".to_string(), js_number(t * 1000.0));
    }
    if let Some(spill) = &options.spill {
        json.insert(
            "spill".to_string(),
            serde_json::json!({ "afterBytes": spill.after_bytes, "afterLines": spill.after_lines }),
        );
    }
    if let Some(window) = &options.window {
        json.insert(
            "window".to_string(),
            serde_json::json!({
                "maxBytes": window.max_bytes, "maxLines": window.max_lines,
                "minIntervalMs": window.min_interval_ms, "bytesPerSecond": window.bytes_per_second,
            }),
        );
    }
    let request_slot: Arc<std::sync::Mutex<Option<(u64, u64)>>> =
        Arc::new(std::sync::Mutex::new(None));
    let slot = Arc::clone(&request_slot);
    let callback_error: Arc<std::sync::Mutex<Option<ExecutionError>>> =
        Arc::new(std::sync::Mutex::new(None));
    let callback_error_cb = Arc::clone(&callback_error);
    let controller_cb = cancellation.clone();
    let running = Arc::clone(&env.running);
    let running_cb = Arc::clone(&running);
    let on_output = options.on_output.clone();
    let req_options = RequestOptions {
        cancellation: Some(cancellation.clone()),
        on_start: Some(Box::new(move |id, session| {
            *slot.lock().unwrap() = Some((id, session));
            running_cb.lock().unwrap().insert(id, session);
        })),
        on_event: Some(Box::new(move |event, payload| {
            if event.get("kind").and_then(Value::as_str) != Some("output") {
                return;
            }
            let text = String::from_utf8_lossy(&payload).into_owned();
            if text.is_empty() || on_output.is_none() {
                return;
            }
            let stream = if event.get("stream").and_then(Value::as_str) == Some("stderr") {
                ShellStream::Stderr
            } else {
                ShellStream::Stdout
            };
            let skipped = event.get("skipped").map(|s| ShellOutputSkip {
                bytes: s.get("bytes").and_then(Value::as_u64).unwrap_or(0),
                newlines: s.get("newlines").and_then(Value::as_u64).unwrap_or(0),
                ends_with_newline: s
                    .get("endsWithNewline")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
            });
            let info = ShellOutputInfo { stream, skipped };
            if let Some(cb) = &on_output {
                if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| cb(&text, info)))
                    .is_err()
                {
                    *callback_error_cb.lock().unwrap() = Some(ExecutionError::new(
                        ExecutionErrorCode::CallbackError,
                        "callback_error",
                    ));
                    controller_cb.abort();
                }
            }
        })),
        ..RequestOptions::default()
    };
    let request = env.connection.request("exec", json, req_options).await;
    if let Some((id, session)) = *request_slot.lock().unwrap() {
        running.lock().unwrap().remove(&id);
        let _ = session;
    }
    if let Some(ce) = callback_error.lock().unwrap().clone() {
        return err(ce);
    }
    match request {
        Ok(reply) => ok(ShellExecResult {
            exit_code: reply
                .json
                .get("exitCode")
                .and_then(Value::as_i64)
                .unwrap_or(0) as i32,
            spill_path: reply
                .json
                .get("spillPath")
                .and_then(Value::as_str)
                .map(|s| s.to_string()),
        }),
        Err(remote) => {
            if let Some(ce) = callback_error.lock().unwrap().clone() {
                return err(ce);
            }
            let mut failure = match remote.code.as_str() {
                "timeout" => ExecutionError::new(
                    ExecutionErrorCode::Timeout,
                    format!(
                        "timeout:{}",
                        timeout.map(|t| t.to_string()).unwrap_or_default()
                    ),
                ),
                "aborted" => ExecutionError::new(ExecutionErrorCode::Aborted, "aborted"),
                "shell_unavailable" => ExecutionError::new(
                    ExecutionErrorCode::ShellUnavailable,
                    remote.message.clone(),
                ),
                "spawn_error" => {
                    ExecutionError::new(ExecutionErrorCode::SpawnError, remote.message.clone())
                }
                _ => ExecutionError::new(ExecutionErrorCode::Unknown, remote.message.clone()),
            };
            if let Some(spill) = remote.fields.get("spillPath").and_then(Value::as_str) {
                failure.spill_path = Some(spill.to_string());
            }
            err(failure)
        }
    }
}

/// A JS number as JSON: an integral value is written without a fraction (`5000`, not `5000.0`).
///
/// `JSON.stringify` prints `timeout * 1000` of a whole-second timeout as an integer, and the daemon
/// compares the request byte for byte in the protocol's golden tests; serde_json would print the
/// float form and change the frame.
fn js_number(value: f64) -> Value {
    if value.fract() == 0.0 && value.abs() <= 9_007_199_254_740_992.0 {
        Value::from(value as i64)
    } else {
        Value::from(value)
    }
}

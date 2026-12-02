// `listFilesOver` + `LocalExecutionEnv`, mirroring `packages/env/src/list-files.ts`.
//
// `listFiles` of an absolute path through the daemon: fails with `not_supported` if the daemon does not list files
// (a release before `listFiles`), so callers fall back to their own walk. `LocalExecutionEnv` is `NodeExecutionEnv`
// (here `LocalNodeExecutionEnv`) with `listFiles` through a dpi-env daemon on the same machine; everything else is
// delegated. The connection belongs to the caller, who closes it; several environments may share it.

use std::sync::Arc;

use async_trait::async_trait;
use chord::Context;
use serde_json::Value;

use crate::connection::{Connection, Json};
use crate::durable::{
    BinaryReader, CreateDirOptions, CreateTempFileOptions, DirReader, ExecutionEnv, ExecutionError,
    FileContent, FileError, FileErrorCode, FileInfo, FileKind, FileListEntry, FileListing,
    FileWatcher, ListFilesOptions, OnChange, OpenBinaryReaderOptions, ReadTextLinesOptions,
    RemoveOptions, Result, ShellCommand, ShellExecOptions, ShellExecResult, TextLineReader,
    WatchTarget, err, ok,
};
use crate::errors::{abort_result_ctx, to_file_error};
use crate::local::LocalNodeExecutionEnv;

/// Kind bytes of `listFiles` records: `f`, `d`, `l`.
fn kind_byte(b: u8) -> Option<FileKind> {
    match b {
        b'f' => Some(FileKind::File),
        b'd' => Some(FileKind::Directory),
        b'l' => Some(FileKind::Symlink),
        _ => None,
    }
}

/// `listFiles` of an absolute path through the daemon.
pub async fn list_files_over(
    connection: &Connection,
    path: &str,
    options: Option<&ListFilesOptions>,
    context: &Context,
) -> Result<FileListing, FileError> {
    // non-negative safe integers
    for (key, value) in [
        ("maxEntries", options.and_then(|o| o.max_entries)),
        ("maxBytes", options.and_then(|o| o.max_bytes)),
        ("timeoutMs", options.and_then(|o| o.timeout_ms)),
    ] {
        if let Some(value) = value {
            if value > 9_007_199_254_740_991 {
                return err(FileError::new(
                    FileErrorCode::Invalid,
                    format!("{key} must be a non-negative safe integer"),
                    Some(path.to_string()),
                    None,
                ));
            }
        }
    }
    if let Some(a) = abort_result_ctx::<FileListing>(context, Some(path)) {
        return a;
    }
    let cancellation = context
        .abort_signal()
        .map(crate::cancellation::Cancellation::from_chord);
    // feature check
    let info = match connection.info(cancellation.as_ref()).await {
        Ok(info) => info,
        Err(error) => return err(to_file_error(&error, Some(path))),
    };
    if !info
        .features
        .as_deref()
        .is_some_and(|f| f.iter().any(|s| s == "listFiles"))
    {
        return err(FileError::new(
            FileErrorCode::NotSupported,
            "The dpi-env daemon does not list files; update it",
            Some(path.to_string()),
            None,
        ));
    }
    let mut json = Json::new();
    json.insert("path".to_string(), Value::from(path.to_string()));
    if let Some(h) = options.and_then(|o| o.hidden) {
        json.insert("hidden".to_string(), Value::from(h));
    }
    if let Some(g) = options.and_then(|o| o.gitignore) {
        json.insert("gitignore".to_string(), Value::from(g));
    }
    if let Some(e) = options.and_then(|o| o.exclude.clone()) {
        json.insert("exclude".to_string(), Value::from(e));
    }
    if let Some(v) = options.and_then(|o| o.max_entries) {
        json.insert("maxEntries".to_string(), Value::from(v));
    }
    if let Some(v) = options.and_then(|o| o.max_bytes) {
        json.insert("maxBytes".to_string(), Value::from(v));
    }
    if let Some(v) = options.and_then(|o| o.timeout_ms) {
        json.insert("timeoutMs".to_string(), Value::from(v));
    }
    let request = connection.request(
        "listFiles",
        json,
        crate::connection::RequestOptions {
            cancellation: cancellation.clone(),
            ..Default::default()
        },
    );
    match request.await {
        Ok(reply) => {
            if let Some(a) = abort_result_ctx::<FileListing>(context, Some(path)) {
                return a;
            }
            // Records of a kind byte, the UTF-8 path, and a NUL.
            let bytes = &reply.payload;
            let mut entries = Vec::new();
            let mut start = 0usize;
            while start < bytes.len() {
                let Some(end) = bytes[start..]
                    .iter()
                    .position(|&b| b == 0)
                    .map(|p| p + start)
                else {
                    break;
                };
                if let Some(kind) = kind_byte(bytes[start]) {
                    let path_str = String::from_utf8_lossy(&bytes[start + 1..end]).into_owned();
                    entries.push(FileListEntry {
                        path: path_str,
                        kind,
                    });
                }
                start = end + 1;
            }
            let truncated = reply.json.get("truncated") == Some(&Value::Bool(true));
            ok(FileListing { entries, truncated })
        }
        Err(error) => err(to_file_error(&error, Some(path))),
    }
}

/// `LocalExecutionEnvOptions`.
pub struct LocalExecutionEnvOptions {
    /// `NodeExecutionEnv` working directory.
    pub cwd: String,
    /// Shell path.
    pub shell_path: Option<String>,
    /// Shell env.
    pub shell_env: Option<std::collections::BTreeMap<String, String>>,
    /// A connection to this machine's daemon, `new Connection({ command: [localDaemon()] })`, for `listFiles`.
    pub connection: Arc<Connection>,
}

/// `NodeExecutionEnv` with `listFiles` through a dpi-env daemon on the same machine.
pub struct LocalExecutionEnv {
    base: LocalNodeExecutionEnv,
    connection: Arc<Connection>,
}

impl LocalExecutionEnv {
    /// Construct.
    pub fn new(options: LocalExecutionEnvOptions) -> LocalExecutionEnv {
        LocalExecutionEnv {
            base: LocalNodeExecutionEnv::new(options.cwd, options.shell_path, options.shell_env),
            connection: options.connection,
        }
    }

    /// The underlying local environment.
    pub fn base(&self) -> &LocalNodeExecutionEnv {
        &self.base
    }

    /// The daemon connection.
    pub fn connection(&self) -> &Arc<Connection> {
        &self.connection
    }
}

#[async_trait(?Send)]
impl ExecutionEnv for LocalExecutionEnv {
    fn id(&self) -> &str {
        self.base.id()
    }
    fn cwd(&self) -> &str {
        self.base.cwd()
    }
    async fn absolute_path(&self, path: &str, context: &Context) -> Result<String, FileError> {
        self.base.absolute_path(path, context).await
    }
    async fn join_path(&self, parts: &[String], context: &Context) -> Result<String, FileError> {
        self.base.join_path(parts, context).await
    }
    async fn read_text_file(&self, path: &str, context: &Context) -> Result<String, FileError> {
        self.base.read_text_file(path, context).await
    }
    async fn open_text_line_reader(
        &self,
        path: &str,
        context: &Context,
    ) -> Result<Box<dyn TextLineReader>, FileError> {
        self.base.open_text_line_reader(path, context).await
    }
    async fn read_text_lines(
        &self,
        path: &str,
        options: ReadTextLinesOptions,
        context: &Context,
    ) -> Result<Vec<String>, FileError> {
        self.base.read_text_lines(path, options, context).await
    }
    async fn read_binary_file(&self, path: &str, context: &Context) -> Result<Vec<u8>, FileError> {
        self.base.read_binary_file(path, context).await
    }
    async fn open_binary_reader(
        &self,
        path: &str,
        options: OpenBinaryReaderOptions,
        context: &Context,
    ) -> Result<Box<dyn BinaryReader>, FileError> {
        self.base.open_binary_reader(path, options, context).await
    }
    async fn write_file(
        &self,
        path: &str,
        content: FileContent,
        context: &Context,
    ) -> Result<(), FileError> {
        self.base.write_file(path, content, context).await
    }
    async fn append_file(
        &self,
        path: &str,
        content: FileContent,
        context: &Context,
    ) -> Result<(), FileError> {
        self.base.append_file(path, content, context).await
    }
    async fn truncate_file(
        &self,
        path: &str,
        size: u64,
        context: &Context,
    ) -> Result<(), FileError> {
        self.base.truncate_file(path, size, context).await
    }
    async fn flush_file(&self, path: &str, context: &Context) -> Result<(), FileError> {
        self.base.flush_file(path, context).await
    }
    async fn rename_file(
        &self,
        source_path: &str,
        destination_path: &str,
        context: &Context,
    ) -> Result<(), FileError> {
        self.base
            .rename_file(source_path, destination_path, context)
            .await
    }
    async fn file_info(&self, path: &str, context: &Context) -> Result<FileInfo, FileError> {
        self.base.file_info(path, context).await
    }
    async fn list_dir(&self, path: &str, context: &Context) -> Result<Vec<FileInfo>, FileError> {
        self.base.list_dir(path, context).await
    }
    async fn list_files(
        &self,
        path: &str,
        options: Option<ListFilesOptions>,
        context: &Context,
    ) -> Result<FileListing, FileError> {
        let resolved = self.base.absolute_path(path, context).await?;
        list_files_over(&self.connection, &resolved, options.as_ref(), context).await
    }
    async fn open_dir_reader(
        &self,
        path: &str,
        context: &Context,
    ) -> Result<Box<dyn DirReader>, FileError> {
        self.base.open_dir_reader(path, context).await
    }
    async fn watch(
        &self,
        targets: &[WatchTarget],
        on_change: OnChange,
        context: &Context,
    ) -> Result<Box<dyn FileWatcher>, FileError> {
        self.base.watch(targets, on_change, context).await
    }
    async fn canonical_path(&self, path: &str, context: &Context) -> Result<String, FileError> {
        self.base.canonical_path(path, context).await
    }
    async fn exists(&self, path: &str, context: &Context) -> Result<bool, FileError> {
        self.base.exists(path, context).await
    }
    async fn create_dir(
        &self,
        path: &str,
        options: CreateDirOptions,
        context: &Context,
    ) -> Result<(), FileError> {
        self.base.create_dir(path, options, context).await
    }
    async fn remove(
        &self,
        path: &str,
        options: RemoveOptions,
        context: &Context,
    ) -> Result<(), FileError> {
        self.base.remove(path, options, context).await
    }
    async fn create_temp_dir(
        &self,
        prefix: Option<&str>,
        context: &Context,
    ) -> Result<String, FileError> {
        self.base.create_temp_dir(prefix, context).await
    }
    async fn create_temp_file(
        &self,
        options: CreateTempFileOptions,
        context: &Context,
    ) -> Result<String, FileError> {
        self.base.create_temp_file(options, context).await
    }
    async fn exec(
        &self,
        command: ShellCommand,
        options: Option<ShellExecOptions>,
        context: &Context,
    ) -> Result<ShellExecResult, ExecutionError> {
        self.base.exec(command, options, context).await
    }
    async fn cleanup(&self, context: &Context) {
        self.base.cleanup(context).await;
    }
}

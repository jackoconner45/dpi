// pi-durable `env` data types, mirroring `packages/durable/src/env/index.ts`.
//
// `Context`-taking methods live on the [`ExecutionEnv`] / [`FileWatcher`] / reader traits; here are the plain data
// shapes. JS optional fields (`undefined`) are `Option`, `string | Uint8Array` is [`FileContent`], and `readonly`
// collections are `Vec`.

use std::sync::Arc;

use async_trait::async_trait;
use chord::Context;

use super::error::{ExecutionError, FileError};

/// pi-durable `FileKind`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FileKind {
    /// A regular file.
    File,
    /// A directory.
    Directory,
    /// A symbolic link.
    Symlink,
}

impl FileKind {
    /// The original's string tag.
    pub fn as_str(self) -> &'static str {
        match self {
            FileKind::File => "file",
            FileKind::Directory => "directory",
            FileKind::Symlink => "symlink",
        }
    }
}

/// pi-durable `FileInfo`.
#[derive(Clone, Debug, PartialEq)]
pub struct FileInfo {
    /// Base name.
    pub name: String,
    /// Absolute path.
    pub path: String,
    /// What kind of file.
    pub kind: FileKind,
    /// Size in bytes (0 for directories).
    pub size: u64,
    /// Modification time, milliseconds since the Unix epoch.
    pub mtime_ms: f64,
}

/// pi-durable `TextLine`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TextLine {
    /// The line without its `\n`.
    pub text: String,
    /// Whether a newline ended it.
    pub terminated: bool,
}

/// pi-durable `LineScan`: where lines of a file are, as `BinaryReader::scan_lines` found them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LineScan {
    /// Newline bytes in the whole file; it has `newlines + 1` lines.
    pub newlines: u64,
    /// Byte offset of the start of the first selected line.
    pub start: u64,
    /// Byte offset of the end of the last selected line (without its newline).
    pub end: u64,
    /// Where the first selected line ends: its newline, or end of file.
    pub first_line_end: u64,
    /// Where the last selected line starts.
    pub last_line_start: u64,
    /// UTF-8 byte length of the decoded selection.
    pub selected_bytes: u64,
    /// UTF-8 byte length of the decoded first line.
    pub first_line_bytes: u64,
}

/// pi-durable `WatchTarget`: a file or directory to watch; it may be missing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WatchTarget {
    /// The path.
    pub path: String,
    /// Watch everything below a directory; symbolic links below it are not followed.
    pub recursive: bool,
    /// Entries below `path` neither watched nor reported.
    pub exclude: WatchExclude,
}

impl WatchTarget {
    /// A target on `path` with defaults (non-recursive, nothing excluded).
    pub fn new(path: impl Into<String>) -> WatchTarget {
        WatchTarget {
            path: path.into(),
            recursive: false,
            exclude: WatchExclude::default(),
        }
    }
}

/// `WatchTarget.exclude`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WatchExclude {
    /// Names starting with `.`.
    pub hidden: bool,
    /// These names.
    pub names: Vec<String>,
}

/// pi-durable `FileChange`, tagged by `kind`.
#[derive(Clone, Debug, PartialEq)]
pub enum FileChange {
    /// Something at or below each path may have changed; a directory covers its subtree. Calls may be spurious.
    Paths { paths: Vec<String> },
    /// Coverage was uncertain; rescan everything watched.
    Overflow,
    /// The watcher stopped with `error`; no calls follow.
    Failed { error: FileError },
}

impl FileChange {
    /// `paths`.
    pub fn paths(paths: Vec<String>) -> FileChange {
        FileChange::Paths { paths }
    }
}

/// pi-durable `FileWatcher`.
#[async_trait(?Send)]
pub trait FileWatcher {
    /// `native` (about two-second latency) or `polling` (snapshot comparison).
    fn mode(&self) -> WatchMode;
    /// Stop watching; no `onChange` starts after this resolves. Idempotent.
    async fn stop(&self, context: &Context);
}

/// pi-durable `FileWatcher.mode`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WatchMode {
    /// Changes are reported within about two seconds.
    Native,
    /// The environment compares snapshots.
    Polling,
}

impl WatchMode {
    /// The original's string tag.
    pub fn as_str(self) -> &'static str {
        match self {
            WatchMode::Native => "native",
            WatchMode::Polling => "polling",
        }
    }
}

/// `onChange` callback. `Arc` + `Send + Sync` because events arrive on a background reader task.
pub type OnChange = Arc<dyn Fn(FileChange) + Send + Sync>;

/// pi-durable `ListFilesOptions`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ListFilesOptions {
    /// Include names starting with `.`; default true. `.git` is never listed.
    pub hidden: Option<bool>,
    /// Inside a git work tree, skip what git ignores; default true.
    pub gitignore: Option<bool>,
    /// Names of entries to skip with everything below them.
    pub exclude: Option<Vec<String>>,
    /// Most entries to list; default 50 000.
    pub max_entries: Option<u64>,
    /// Most bytes of the listing; default 4 MiB.
    pub max_bytes: Option<u64>,
    /// Time after which the listing stops; default 10 000 ms.
    pub timeout_ms: Option<u64>,
}

/// pi-durable `FileListEntry`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileListEntry {
    /// Relative to the listed directory, `/`-separated.
    pub path: String,
    /// What kind of file; a symbolic link is listed as such.
    pub kind: FileKind,
}

/// pi-durable `FileListing`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileListing {
    /// Depth first, parents before entries, siblings in byte order.
    pub entries: Vec<FileListEntry>,
    /// A bound in `ListFilesOptions` ended the listing early.
    pub truncated: bool,
}

/// Page returned by `DirReader::next`.
#[derive(Clone, Debug, PartialEq)]
pub struct DirPage {
    /// Entries in file-system order.
    pub entries: Vec<FileInfo>,
    /// End marker; may come with the last entries or empty.
    pub done: bool,
}

/// pi-durable `BinaryReader`: positional reads from one opened regular file.
#[async_trait(?Send)]
pub trait BinaryReader {
    /// Metadata of the opened file.
    async fn info(&self, context: &Context) -> Result<FileInfo, FileError>;
    /// Up to `length` bytes at `offset`; fewer only at end of file.
    async fn read(&self, offset: u64, length: u64, context: &Context)
    -> Result<Vec<u8>, FileError>;
    /// One pass locating lines `[start_line, end_line)`.
    async fn scan_lines(
        &self,
        options: ScanLinesOptions,
        context: &Context,
    ) -> Result<LineScan, FileError>;
    /// Close the reader.
    async fn close(&self, context: &Context);
}

/// `BinaryReader::scan_lines` options.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScanLinesOptions {
    /// 0-based first line.
    pub start_line: u64,
    /// Exclusive end line; absent means to the end.
    pub end_line: Option<u64>,
}

/// pi-durable `TextLineReader`.
#[async_trait(?Send)]
pub trait TextLineReader {
    /// The next line, `None` at end.
    async fn read_line(&self, context: &Context) -> Result<Option<TextLine>, FileError>;
    /// Close the reader.
    async fn close(&self, context: &Context);
}

/// pi-durable `DirReader`: pages of one directory's entries.
#[async_trait(?Send)]
pub trait DirReader {
    /// Up to `max_entries` entries continuing where the previous call stopped.
    async fn next(&self, max_entries: u64, context: &Context) -> Result<DirPage, FileError>;
    /// Close the reader.
    async fn close(&self, context: &Context);
}

/// Content for `write_file` / `append_file`: `string | Uint8Array`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FileContent {
    /// UTF-8 text.
    Text(String),
    /// Raw bytes.
    Bytes(Vec<u8>),
}

impl FileContent {
    /// The bytes to write.
    pub fn as_bytes(&self) -> Vec<u8> {
        match self {
            FileContent::Text(text) => text.clone().into_bytes(),
            FileContent::Bytes(bytes) => bytes.clone(),
        }
    }
}

impl From<String> for FileContent {
    fn from(value: String) -> Self {
        FileContent::Text(value)
    }
}

impl From<&str> for FileContent {
    fn from(value: &str) -> Self {
        FileContent::Text(value.to_string())
    }
}

impl From<Vec<u8>> for FileContent {
    fn from(value: Vec<u8>) -> Self {
        FileContent::Bytes(value)
    }
}

/// `remove` options.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RemoveOptions {
    /// Remove non-empty directories.
    pub recursive: bool,
    /// Ignore missing paths.
    pub force: bool,
}

/// `create_dir` options.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CreateDirOptions {
    /// Create parents; default true.
    pub recursive: bool,
}

/// `create_temp_file` options.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CreateTempFileOptions {
    /// Prefix of the file name.
    pub prefix: Option<String>,
    /// Suffix of the file name.
    pub suffix: Option<String>,
}

/// `open_binary_reader` options.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct OpenBinaryReaderOptions {
    /// A final-component symbolic link fails instead of being followed.
    pub no_follow: bool,
}

/// `read_text_lines` options.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ReadTextLinesOptions {
    /// Stop after this many lines.
    pub max_lines: Option<u64>,
}

/// pi-durable `ShellSpillOptions`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ShellSpillOptions {
    /// Spill once output exceeds this many bytes.
    pub after_bytes: u64,
    /// Spill once output exceeds this many lines.
    pub after_lines: u64,
}

/// pi-durable `ShellExecOptions`.
#[derive(Clone, Default)]
pub struct ShellExecOptions {
    /// Working directory.
    pub cwd: Option<String>,
    /// Added to the environment.
    pub env: Option<std::collections::BTreeMap<String, String>>,
    /// Inherit the base environment; default true.
    pub inherit_env: Option<bool>,
    /// Timeout in seconds.
    pub timeout: Option<f64>,
    /// Every decoded chunk of stdout and stderr as it arrives.
    pub on_output: Option<OnOutput>,
    /// Spill complete output to a temp file past thresholds.
    pub spill: Option<ShellSpillOptions>,
    /// The caller keeps only this tail; output outside it may be omitted.
    pub window: Option<ShellOutputWindow>,
}

/// `ShellExecOptions.onOutput`.
///
/// Deviation: `chord::Context` is `Rc` and not `Send`, and `Connection` dispatches output on a background reader
/// task, so `&Context` cannot be passed through; `onOutput(text, context, info)`'s `context` is omitted.
pub type OnOutput = Arc<dyn Fn(&str, ShellOutputInfo) + Send + Sync>;

/// pi-durable `ShellOutputWindow`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ShellOutputWindow {
    /// UTF-8 bytes kept at the end.
    pub max_bytes: u64,
    /// Lines kept at the end.
    pub max_lines: u64,
    /// Minimum pause between samples.
    pub min_interval_ms: u64,
    /// Pause proportional to size at this rate.
    pub bytes_per_second: u64,
}

/// pi-durable `ShellOutputInfo`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShellOutputInfo {
    /// Which stream.
    pub stream: ShellStream,
    /// Output omitted immediately before this chunk; only with `window`.
    pub skipped: Option<ShellOutputSkip>,
}

/// `ShellOutputInfo.stream`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShellStream {
    /// stdout.
    Stdout,
    /// stderr.
    Stderr,
}

impl ShellStream {
    /// The original's string tag.
    pub fn as_str(self) -> &'static str {
        match self {
            ShellStream::Stdout => "stdout",
            ShellStream::Stderr => "stderr",
        }
    }
}

/// pi-durable `ShellOutputSkip`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ShellOutputSkip {
    /// UTF-8 byte length of omitted text.
    pub bytes: u64,
    /// Newlines in the omitted text.
    pub newlines: u64,
    /// Whether omitted text ends with a newline.
    pub ends_with_newline: bool,
}

/// pi-durable `ShellExecResult`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShellExecResult {
    /// Process exit code.
    pub exit_code: i32,
    /// Temporary file holding complete raw output when spill thresholds were exceeded.
    pub spill_path: Option<String>,
}

/// pi-durable `ExecutionEnv` = `FileSystem` + `Shell`.
#[async_trait(?Send)]
pub trait ExecutionEnv {
    /// The file namespace: equal ids see the same files.
    fn id(&self) -> &str;
    /// The working directory.
    fn cwd(&self) -> &str;

    /// Resolve a path (`~`, `file://`, relative) to an absolute path.
    async fn absolute_path(&self, path: &str, context: &Context) -> Result<String, FileError>;
    /// Join path parts.
    async fn join_path(&self, parts: &[String], context: &Context) -> Result<String, FileError>;
    /// Read a UTF-8 text file.
    async fn read_text_file(&self, path: &str, context: &Context) -> Result<String, FileError>;
    /// Open a strict-LF line reader.
    async fn open_text_line_reader(
        &self,
        path: &str,
        context: &Context,
    ) -> Result<Box<dyn TextLineReader>, FileError>;
    /// Read up to `max_lines` lines.
    async fn read_text_lines(
        &self,
        path: &str,
        options: ReadTextLinesOptions,
        context: &Context,
    ) -> Result<Vec<String>, FileError>;
    /// Read raw bytes.
    async fn read_binary_file(&self, path: &str, context: &Context) -> Result<Vec<u8>, FileError>;
    /// Open a regular file for bounded positional reads.
    async fn open_binary_reader(
        &self,
        path: &str,
        options: OpenBinaryReaderOptions,
        context: &Context,
    ) -> Result<Box<dyn BinaryReader>, FileError>;
    /// Write a file, creating parents.
    async fn write_file(
        &self,
        path: &str,
        content: FileContent,
        context: &Context,
    ) -> Result<(), FileError>;
    /// Append to a file, creating parents.
    async fn append_file(
        &self,
        path: &str,
        content: FileContent,
        context: &Context,
    ) -> Result<(), FileError>;
    /// Truncate or extend to `size` bytes.
    async fn truncate_file(
        &self,
        path: &str,
        size: u64,
        context: &Context,
    ) -> Result<(), FileError>;
    /// Flush file contents and metadata.
    async fn flush_file(&self, path: &str, context: &Context) -> Result<(), FileError>;
    /// Rename.
    async fn rename_file(
        &self,
        source_path: &str,
        destination_path: &str,
        context: &Context,
    ) -> Result<(), FileError>;
    /// Metadata of the path itself (not following a final symlink).
    async fn file_info(&self, path: &str, context: &Context) -> Result<FileInfo, FileError>;
    /// Entries of a directory.
    async fn list_dir(&self, path: &str, context: &Context) -> Result<Vec<FileInfo>, FileError>;
    /// Optional recursive listing; `not_supported` when the environment cannot list right now.
    async fn list_files(
        &self,
        path: &str,
        options: Option<ListFilesOptions>,
        context: &Context,
    ) -> Result<FileListing, FileError>;
    /// Open a directory reader.
    async fn open_dir_reader(
        &self,
        path: &str,
        context: &Context,
    ) -> Result<Box<dyn DirReader>, FileError>;
    /// Watch targets for changes; coverage is established when the watcher exists.
    async fn watch(
        &self,
        targets: &[WatchTarget],
        on_change: OnChange,
        context: &Context,
    ) -> Result<Box<dyn FileWatcher>, FileError>;
    /// Canonical path (symlinks resolved).
    async fn canonical_path(&self, path: &str, context: &Context) -> Result<String, FileError>;
    /// Whether the path exists; `not_found` maps to `false`.
    async fn exists(&self, path: &str, context: &Context) -> Result<bool, FileError>;
    /// Create a directory.
    async fn create_dir(
        &self,
        path: &str,
        options: CreateDirOptions,
        context: &Context,
    ) -> Result<(), FileError>;
    /// Remove a path.
    async fn remove(
        &self,
        path: &str,
        options: RemoveOptions,
        context: &Context,
    ) -> Result<(), FileError>;
    /// Create a temp directory under the system temp dir.
    async fn create_temp_dir(
        &self,
        prefix: Option<&str>,
        context: &Context,
    ) -> Result<String, FileError>;
    /// Create a temp file; returns its path.
    async fn create_temp_file(
        &self,
        options: CreateTempFileOptions,
        context: &Context,
    ) -> Result<String, FileError>;
    /// Run a command; a string runs through the shell, an array runs directly.
    async fn exec(
        &self,
        command: ShellCommand,
        options: Option<ShellExecOptions>,
        context: &Context,
    ) -> Result<ShellExecResult, ExecutionError>;
    /// Kill every command this environment still runs.
    async fn cleanup(&self, context: &Context);
}

/// `exec` command: `string | readonly string[]`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ShellCommand {
    /// Run through the environment's shell.
    Shell(String),
    /// Run `command[0]` directly with the rest as arguments, no shell.
    Argv(Vec<String>),
}

impl From<String> for ShellCommand {
    fn from(value: String) -> Self {
        ShellCommand::Shell(value)
    }
}

impl From<&str> for ShellCommand {
    fn from(value: &str) -> Self {
        ShellCommand::Shell(value.to_string())
    }
}

impl From<Vec<String>> for ShellCommand {
    fn from(value: Vec<String>) -> Self {
        ShellCommand::Argv(value)
    }
}

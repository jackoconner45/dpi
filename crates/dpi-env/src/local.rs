// `LocalNodeExecutionEnv`, the pi-durable `NodeExecutionEnv` local implementation re-created inside dpi-env.
//
// pi-durable is excluded from this port, but `LocalExecutionEnv` (`packages/env`) extends pi-durable's
// `NodeExecutionEnv`. This module re-creates a local `ExecutionEnv` (`node:fs` + `node:child_process`, `id =
// "node:local"`, `resolvePath` with `~`/`file://`, Node-style errno → `FileError` mapping) so `LocalExecutionEnv`
// can wrap it. See `docs/GAPS.md` for reductions vs pi-durable (no local `watch`, no `spill`, no output `window`).
//
// Targets Unix on this workspace's hosts; Windows-specific shell selection is not re-created.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use async_trait::async_trait;
use chord::Context;

use crate::durable::{
    BinaryReader, CreateDirOptions, CreateTempFileOptions, DirPage, DirReader, ExecutionEnv,
    ExecutionError, ExecutionErrorCode, FileContent, FileError, FileErrorCode, FileInfo, FileKind,
    FileListing, FileWatcher, LineScan, ListFilesOptions, OnChange, OpenBinaryReaderOptions,
    ReadTextLinesOptions, RemoveOptions, Result, ScanLinesOptions, ShellCommand, ShellExecOptions,
    ShellExecResult, ShellOutputInfo, ShellStream, TextLine, TextLineReader, WatchTarget, err, ok,
};
use crate::durable::{LineScanner, StreamDecoder};
use crate::file_url::file_url_to_path;
use crate::node_path::{PathDialect, basename, is_absolute, join, resolve};

const BINARY_READ_CHUNK: usize = 1024 * 1024;
const LINE_CHUNK: usize = 64 * 1024;
const MAX_TIMEOUT_MS: f64 = 2_147_483_647.0;

/// pi-durable `NodeExecutionEnv`.
pub struct LocalNodeExecutionEnv {
    /// `node:local`.
    pub id: String,
    /// Working directory.
    pub cwd: String,
    /// Shell path override.
    pub shell_path: Option<String>,
    /// Extra environment for commands.
    pub shell_env: Option<std::collections::BTreeMap<String, String>>,
    active_child_pids: std::sync::Mutex<Vec<u32>>,
}

impl LocalNodeExecutionEnv {
    /// `NodeExecutionEnvOptions`.
    pub fn new(
        cwd: impl Into<String>,
        shell_path: Option<String>,
        shell_env: Option<std::collections::BTreeMap<String, String>>,
    ) -> Self {
        LocalNodeExecutionEnv {
            id: "node:local".to_string(),
            cwd: cwd.into(),
            shell_path,
            shell_env,
            active_child_pids: std::sync::Mutex::new(Vec::new()),
        }
    }
}

fn dialect() -> PathDialect {
    if cfg!(windows) {
        PathDialect::Win32
    } else {
        PathDialect::Posix
    }
}

/// pi-durable `resolvePath`: `~`, `~/`, `file://`, absolute, `resolve(cwd, p)`.
pub fn resolve_path(cwd: &str, path: &str) -> String {
    let mut normalized = path.to_string();
    let home = home_dir();
    if normalized == "~" {
        normalized = home.clone();
    } else if let Some(rest) = normalized.strip_prefix("~/") {
        normalized = join(dialect(), &[&home, rest]);
    } else if normalized.starts_with("file://") {
        if let Ok(p) = file_url_to_path(&normalized, cfg!(windows)) {
            normalized = p;
        }
    }
    if is_absolute(dialect(), &normalized) {
        resolve(dialect(), "", &[&normalized])
    } else {
        resolve(dialect(), cwd, &[&normalized])
    }
}

fn home_dir() -> String {
    std::env::var("HOME")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "/".to_string())
}

/// pi-durable Node errno → `FileError`.
pub fn io_to_file_error(error: &std::io::Error, fallback_path: Option<&str>) -> FileError {
    let path = fallback_path.map(|p| p.to_string());
    let message = error.to_string();
    let code = match error.raw_os_error() {
        Some(libc::ENOENT) => FileErrorCode::NotFound,
        Some(libc::EACCES) | Some(libc::EPERM) => FileErrorCode::PermissionDenied,
        Some(libc::ENOTDIR) => FileErrorCode::NotDirectory,
        Some(libc::EISDIR) => FileErrorCode::IsDirectory,
        Some(libc::EINVAL) => FileErrorCode::Invalid,
        _ => match error.kind() {
            std::io::ErrorKind::NotFound => FileErrorCode::NotFound,
            std::io::ErrorKind::PermissionDenied => FileErrorCode::PermissionDenied,
            std::io::ErrorKind::NotADirectory => FileErrorCode::NotDirectory,
            std::io::ErrorKind::IsADirectory => FileErrorCode::IsDirectory,
            std::io::ErrorKind::InvalidInput | std::io::ErrorKind::InvalidFilename => {
                FileErrorCode::Invalid
            }
            _ => FileErrorCode::Unknown,
        },
    };
    FileError::new(code, message, path, Some(error.to_string()))
}

fn kind_of(meta: &std::fs::Metadata) -> Option<FileKind> {
    let ft = meta.file_type();
    if ft.is_symlink() {
        Some(FileKind::Symlink)
    } else if ft.is_file() {
        Some(FileKind::File)
    } else if ft.is_dir() {
        Some(FileKind::Directory)
    } else {
        None
    }
}

fn mtime_ms(meta: &std::fs::Metadata) -> f64 {
    match meta.modified() {
        Ok(t) => match t.duration_since(std::time::UNIX_EPOCH) {
            Ok(d) => d.as_secs_f64() * 1000.0,
            Err(e) => -(e.duration().as_secs_f64() * 1000.0),
        },
        Err(_) => 0.0,
    }
}

fn file_info_from_meta(path: &str, meta: &std::fs::Metadata) -> Result<FileInfo, FileError> {
    let Some(kind) = kind_of(meta) else {
        return err(FileError::new(
            FileErrorCode::Invalid,
            "Unsupported file type",
            Some(path.to_string()),
            None,
        ));
    };
    ok(FileInfo {
        name: basename(dialect(), path),
        path: path.to_string(),
        kind,
        size: if kind == FileKind::Directory {
            0
        } else {
            meta.len()
        },
        mtime_ms: mtime_ms(meta),
    })
}

fn check_abort<T>(context: &Context, path: Option<&str>) -> Option<Result<T, FileError>> {
    if context.abort_signal().is_some_and(|s| s.aborted()) {
        Some(err(FileError::new(
            FileErrorCode::Aborted,
            "aborted",
            path.map(|p| p.to_string()),
            None,
        )))
    } else {
        None
    }
}

#[async_trait(?Send)]
impl ExecutionEnv for LocalNodeExecutionEnv {
    fn id(&self) -> &str {
        &self.id
    }
    fn cwd(&self) -> &str {
        &self.cwd
    }

    async fn absolute_path(&self, path: &str, _context: &Context) -> Result<String, FileError> {
        ok(resolve_path(&self.cwd, path))
    }

    async fn join_path(&self, parts: &[String], _context: &Context) -> Result<String, FileError> {
        let refs: Vec<&str> = parts.iter().map(|s| s.as_str()).collect();
        ok(join(dialect(), &refs))
    }

    async fn read_text_file(&self, path: &str, context: &Context) -> Result<String, FileError> {
        let resolved = resolve_path(&self.cwd, path);
        if let Some(a) = check_abort::<String>(context, Some(&resolved)) {
            return a;
        }
        match tokio::fs::read_to_string(&resolved).await {
            Ok(s) => ok(s),
            Err(e) => err(io_to_file_error(&e, Some(&resolved))),
        }
    }

    async fn open_text_line_reader(
        &self,
        path: &str,
        context: &Context,
    ) -> Result<Box<dyn TextLineReader>, FileError> {
        let resolved = resolve_path(&self.cwd, path);
        if let Some(a) = check_abort::<Box<dyn TextLineReader>>(context, Some(&resolved)) {
            return a;
        }
        match tokio::fs::File::open(&resolved).await {
            Ok(file) => {
                ok(Box::new(LocalTextLineReader::new(file, resolved)) as Box<dyn TextLineReader>)
            }
            Err(e) => err(io_to_file_error(&e, Some(&resolved))),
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

    async fn read_binary_file(&self, path: &str, context: &Context) -> Result<Vec<u8>, FileError> {
        let resolved = resolve_path(&self.cwd, path);
        if let Some(a) = check_abort::<Vec<u8>>(context, Some(&resolved)) {
            return a;
        }
        match tokio::fs::read(&resolved).await {
            Ok(b) => ok(b),
            Err(e) => err(io_to_file_error(&e, Some(&resolved))),
        }
    }

    async fn open_binary_reader(
        &self,
        path: &str,
        options: OpenBinaryReaderOptions,
        context: &Context,
    ) -> Result<Box<dyn BinaryReader>, FileError> {
        let resolved = resolve_path(&self.cwd, path);
        if let Some(a) = check_abort::<Box<dyn BinaryReader>>(context, Some(&resolved)) {
            return a;
        }
        let no_follow = options.no_follow;
        let mut opts = tokio::fs::OpenOptions::new();
        opts.read(true);
        #[cfg(unix)]
        {
            let flags = libc::O_NONBLOCK | if no_follow { libc::O_NOFOLLOW } else { 0 };
            opts.custom_flags(flags);
        }
        match opts.open(&resolved).await {
            Ok(file) => {
                let meta = match file.metadata().await {
                    Ok(m) => m,
                    Err(e) => return err(io_to_file_error(&e, Some(&resolved))),
                };
                if !meta.is_file() {
                    return err(if meta.is_dir() {
                        FileError::new(
                            FileErrorCode::IsDirectory,
                            "EISDIR: illegal operation on a directory, read",
                            Some(resolved),
                            None,
                        )
                    } else {
                        FileError::new(
                            FileErrorCode::Invalid,
                            "Not a regular file",
                            Some(resolved),
                            None,
                        )
                    });
                }
                ok(Box::new(LocalBinaryReader::new(file, resolved)) as Box<dyn BinaryReader>)
            }
            Err(e) => err(io_to_file_error(&e, Some(&resolved))),
        }
    }

    async fn write_file(
        &self,
        path: &str,
        content: FileContent,
        context: &Context,
    ) -> Result<(), FileError> {
        let resolved = resolve_path(&self.cwd, path);
        if let Some(a) = check_abort::<()>(context, Some(&resolved)) {
            return a;
        }
        if let Some(parent) = Path::new(&resolved).parent() {
            if let Err(e) = tokio::fs::create_dir_all(parent).await {
                return err(io_to_file_error(&e, Some(&resolved)));
            }
        }
        match tokio::fs::write(&resolved, content.as_bytes()).await {
            Ok(()) => ok(()),
            Err(e) => err(io_to_file_error(&e, Some(&resolved))),
        }
    }

    async fn append_file(
        &self,
        path: &str,
        content: FileContent,
        context: &Context,
    ) -> Result<(), FileError> {
        let resolved = resolve_path(&self.cwd, path);
        if let Some(a) = check_abort::<()>(context, Some(&resolved)) {
            return a;
        }
        if let Some(parent) = Path::new(&resolved).parent() {
            if let Err(e) = tokio::fs::create_dir_all(parent).await {
                return err(io_to_file_error(&e, Some(&resolved)));
            }
        }
        let mut opts = tokio::fs::OpenOptions::new();
        opts.append(true).create(true);
        match opts.open(&resolved).await {
            Ok(mut f) => {
                use tokio::io::AsyncWriteExt;
                match f.write_all(&content.as_bytes()).await {
                    Ok(()) => ok(()),
                    Err(e) => err(io_to_file_error(&e, Some(&resolved))),
                }
            }
            Err(e) => err(io_to_file_error(&e, Some(&resolved))),
        }
    }

    async fn truncate_file(
        &self,
        path: &str,
        size: u64,
        context: &Context,
    ) -> Result<(), FileError> {
        let resolved = resolve_path(&self.cwd, path);
        if let Some(a) = check_abort::<()>(context, Some(&resolved)) {
            return a;
        }
        match std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&resolved)
        {
            Ok(f) => match f.set_len(size) {
                Ok(()) => ok(()),
                Err(e) => err(io_to_file_error(&e, Some(&resolved))),
            },
            Err(e) => err(io_to_file_error(&e, Some(&resolved))),
        }
    }

    async fn flush_file(&self, path: &str, context: &Context) -> Result<(), FileError> {
        let resolved = resolve_path(&self.cwd, path);
        if let Some(a) = check_abort::<()>(context, Some(&resolved)) {
            return a;
        }
        match std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&resolved)
        {
            Ok(f) => match f.sync_all() {
                Ok(()) => ok(()),
                Err(e) => err(io_to_file_error(&e, Some(&resolved))),
            },
            Err(e) => err(io_to_file_error(&e, Some(&resolved))),
        }
    }

    async fn rename_file(
        &self,
        source_path: &str,
        destination_path: &str,
        context: &Context,
    ) -> Result<(), FileError> {
        let source = resolve_path(&self.cwd, source_path);
        let destination = resolve_path(&self.cwd, destination_path);
        if let Some(a) = check_abort::<()>(context, Some(&destination)) {
            return a;
        }
        match tokio::fs::rename(&source, &destination).await {
            Ok(()) => ok(()),
            Err(e) => err(io_to_file_error(&e, Some(&source))),
        }
    }

    async fn file_info(&self, path: &str, context: &Context) -> Result<FileInfo, FileError> {
        let resolved = resolve_path(&self.cwd, path);
        if let Some(a) = check_abort::<FileInfo>(context, Some(&resolved)) {
            return a;
        }
        match tokio::fs::symlink_metadata(&resolved).await {
            Ok(meta) => file_info_from_meta(&resolved, &meta),
            Err(e) => err(io_to_file_error(&e, Some(&resolved))),
        }
    }

    async fn list_dir(&self, path: &str, context: &Context) -> Result<Vec<FileInfo>, FileError> {
        let resolved = resolve_path(&self.cwd, path);
        if let Some(a) = check_abort::<Vec<FileInfo>>(context, Some(&resolved)) {
            return a;
        }
        let mut rd = match tokio::fs::read_dir(&resolved).await {
            Ok(rd) => rd,
            Err(e) => return err(io_to_file_error(&e, Some(&resolved))),
        };
        let mut infos = Vec::new();
        while let Ok(Some(entry)) = rd.next_entry().await {
            let name = entry.file_name().to_string_lossy().into_owned();
            let entry_path = resolve(dialect(), &resolved, &[&name]);
            match tokio::fs::symlink_metadata(&entry_path).await {
                Ok(meta) => {
                    if let Ok(info) = file_info_from_meta(&entry_path, &meta) {
                        infos.push(info);
                    }
                }
                Err(e) => {
                    if e.raw_os_error() == Some(libc::ENOENT)
                        || e.kind() == std::io::ErrorKind::NotFound
                    {
                        continue;
                    }
                    return err(io_to_file_error(&e, Some(&entry_path)));
                }
            }
        }
        ok(infos)
    }

    async fn list_files(
        &self,
        _path: &str,
        _options: Option<ListFilesOptions>,
        _context: &Context,
    ) -> Result<FileListing, FileError> {
        err(FileError::simple(
            FileErrorCode::NotSupported,
            "not supported",
        ))
    }

    async fn open_dir_reader(
        &self,
        path: &str,
        context: &Context,
    ) -> Result<Box<dyn DirReader>, FileError> {
        let resolved = resolve_path(&self.cwd, path);
        if let Some(a) = check_abort::<Box<dyn DirReader>>(context, Some(&resolved)) {
            return a;
        }
        let mut names = Vec::new();
        match std::fs::read_dir(&resolved) {
            Ok(rd) => {
                for entry in rd.flatten() {
                    names.push(entry.file_name().to_string_lossy().into_owned());
                }
            }
            Err(e) => return err(io_to_file_error(&e, Some(&resolved))),
        }
        ok(Box::new(LocalDirReader::new(resolved, names)) as Box<dyn DirReader>)
    }

    async fn watch(
        &self,
        _targets: &[WatchTarget],
        _on_change: OnChange,
        _context: &Context,
    ) -> Result<Box<dyn FileWatcher>, FileError> {
        err(FileError::simple(
            FileErrorCode::NotSupported,
            "local watch is not supported; use RemoteExecutionEnv",
        ))
    }

    async fn canonical_path(&self, path: &str, context: &Context) -> Result<String, FileError> {
        let resolved = resolve_path(&self.cwd, path);
        if let Some(a) = check_abort::<String>(context, Some(&resolved)) {
            return a;
        }
        match std::fs::canonicalize(&resolved) {
            Ok(p) => ok(p.to_string_lossy().into_owned()),
            Err(e) => err(io_to_file_error(&e, Some(&resolved))),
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
        let resolved = resolve_path(&self.cwd, path);
        if let Some(a) = check_abort::<()>(context, Some(&resolved)) {
            return a;
        }
        let result = if options.recursive {
            tokio::fs::create_dir_all(&resolved).await
        } else {
            tokio::fs::create_dir(&resolved).await
        };
        match result {
            Ok(()) => ok(()),
            Err(e) => err(io_to_file_error(&e, Some(&resolved))),
        }
    }

    async fn remove(
        &self,
        path: &str,
        options: RemoveOptions,
        context: &Context,
    ) -> Result<(), FileError> {
        let resolved = resolve_path(&self.cwd, path);
        if let Some(a) = check_abort::<()>(context, Some(&resolved)) {
            return a;
        }
        let p = Path::new(&resolved);
        let result = if options.recursive {
            tokio::fs::remove_dir_all(&resolved).await
        } else if p.is_dir() && !p.is_symlink() {
            tokio::fs::remove_dir(&resolved).await
        } else {
            tokio::fs::remove_file(&resolved).await
        };
        match result {
            Ok(()) => ok(()),
            Err(e) if options.force && e.kind() == std::io::ErrorKind::NotFound => ok(()),
            Err(e) => err(io_to_file_error(&e, Some(&resolved))),
        }
    }

    async fn create_temp_dir(
        &self,
        prefix: Option<&str>,
        context: &Context,
    ) -> Result<String, FileError> {
        if let Some(a) = check_abort::<String>(context, None) {
            return a;
        }
        let prefix = prefix.unwrap_or("tmp-");
        let base = std::env::temp_dir();
        for _ in 0..100 {
            let path = base.join(format!("{prefix}{}", random_hex8()));
            match tokio::fs::create_dir(&path).await {
                Ok(()) => return ok(path.to_string_lossy().into_owned()),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return err(io_to_file_error(&e, None)),
            }
        }
        err(FileError::simple(
            FileErrorCode::Unknown,
            "could not create temp dir",
        ))
    }

    async fn create_temp_file(
        &self,
        options: CreateTempFileOptions,
        context: &Context,
    ) -> Result<String, FileError> {
        let dir = self.create_temp_dir(Some("tmp-"), context).await?;
        let name = format!(
            "{}{}{}",
            options.prefix.unwrap_or_default(),
            uuid_v4(),
            options.suffix.unwrap_or_default()
        );
        let path = PathBuf::from(&dir).join(name);
        match tokio::fs::write(&path, b"").await {
            Ok(()) => ok(path.to_string_lossy().into_owned()),
            Err(e) => err(io_to_file_error(&e, Some(&path.to_string_lossy()))),
        }
    }

    async fn exec(
        &self,
        command: ShellCommand,
        options: Option<ShellExecOptions>,
        context: &Context,
    ) -> Result<ShellExecResult, ExecutionError> {
        local_exec(self, command, options, context).await
    }

    async fn cleanup(&self, _context: &Context) {
        let pids: Vec<u32> = std::mem::take(&mut self.active_child_pids.lock().unwrap());
        for pid in pids {
            #[cfg(unix)]
            unsafe {
                libc::kill(pid as i32, libc::SIGKILL);
            }
            let _ = pid;
        }
    }
}

fn random_hex8() -> String {
    use rand::Rng;
    let mut rng = rand::rng();
    (0..8)
        .map(|_| char::from_digit(rng.random_range(0..16), 16).unwrap())
        .collect()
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

async fn local_exec(
    env: &LocalNodeExecutionEnv,
    command: ShellCommand,
    options: Option<ShellExecOptions>,
    context: &Context,
) -> Result<ShellExecResult, ExecutionError> {
    let options = options.unwrap_or_default();
    if context.abort_signal().is_some_and(|s| s.aborted()) {
        return err(ExecutionError::new(ExecutionErrorCode::Aborted, "aborted"));
    }
    if let Some(t) = options.timeout {
        if !t.is_finite() || t <= 0.0 {
            return err(ExecutionError::new(
                ExecutionErrorCode::Timeout,
                "Invalid timeout: must be a finite number of seconds",
            ));
        }
        if t * 1000.0 > MAX_TIMEOUT_MS {
            return err(ExecutionError::new(
                ExecutionErrorCode::Timeout,
                format!(
                    "Invalid timeout: maximum is {} seconds",
                    MAX_TIMEOUT_MS / 1000.0
                ),
            ));
        }
    }
    let cwd = options
        .cwd
        .clone()
        .map(|c| resolve_path(&env.cwd, &c))
        .unwrap_or_else(|| env.cwd.clone());
    let (program, args): (String, Vec<String>) = match command {
        ShellCommand::Shell(cmd) => {
            let shell = env
                .shell_path
                .clone()
                .unwrap_or_else(|| "/bin/sh".to_string());
            (shell, vec!["-c".to_string(), cmd])
        }
        ShellCommand::Argv(argv) => {
            let mut it = argv.into_iter();
            match it.next() {
                None => {
                    return err(ExecutionError::new(
                        ExecutionErrorCode::SpawnError,
                        "Empty argv: no program to run",
                    ));
                }
                Some(prog) => (prog, it.collect()),
            }
        }
    };
    if !Path::new(&cwd).exists() {
        return err(ExecutionError::with_cause(
            ExecutionErrorCode::SpawnError,
            format!("Working directory does not exist: {cwd}\nCannot execute bash commands."),
            "cwd",
        ));
    }
    let mut cmd = tokio::process::Command::new(&program);
    cmd.args(&args)
        .current_dir(&cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let inherit = options.inherit_env.unwrap_or(true);
    let mut full_env: std::collections::BTreeMap<String, String> =
        std::collections::BTreeMap::new();
    if inherit {
        for (k, v) in std::env::vars() {
            full_env.insert(k, v);
        }
        if let Some(base) = &env.shell_env {
            for (k, v) in base {
                full_env.insert(k.clone(), v.clone());
            }
        }
    }
    if let Some(extra) = &options.env {
        for (k, v) in extra {
            full_env.insert(k.clone(), v.clone());
        }
    }
    if !inherit {
        cmd.env_clear();
    }
    for (k, v) in &full_env {
        cmd.env(k, v);
    }
    let child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            return err(ExecutionError::with_cause(
                ExecutionErrorCode::SpawnError,
                e.to_string(),
                e.to_string(),
            ));
        }
    };
    let pid = child.id().unwrap_or(0);
    env.active_child_pids.lock().unwrap().push(pid);
    let output = match child.wait_with_output().await {
        Ok(o) => o,
        Err(e) => {
            return err(ExecutionError::with_cause(
                ExecutionErrorCode::SpawnError,
                e.to_string(),
                e.to_string(),
            ));
        }
    };
    env.active_child_pids.lock().unwrap().retain(|p| *p != pid);
    if let Some(on_output) = &options.on_output {
        let out_text = String::from_utf8_lossy(&output.stdout).into_owned();
        let err_text = String::from_utf8_lossy(&output.stderr).into_owned();
        if !out_text.is_empty() {
            on_output(
                &out_text,
                ShellOutputInfo {
                    stream: ShellStream::Stdout,
                    skipped: None,
                },
            );
        }
        if !err_text.is_empty() {
            on_output(
                &err_text,
                ShellOutputInfo {
                    stream: ShellStream::Stderr,
                    skipped: None,
                },
            );
        }
    }
    let _ = LINE_CHUNK;
    ok(ShellExecResult {
        exit_code: output.status.code().unwrap_or(1),
        spill_path: None,
    })
}

// ---------- Local readers ----------

struct LocalTextLineReader {
    file: tokio::sync::Mutex<tokio::fs::File>,
    path: String,
    decoder: std::sync::Mutex<StreamDecoder>,
    buffered: std::sync::Mutex<String>,
    byte_offset: AtomicU64,
    ended: AtomicBool,
    closed: AtomicBool,
}

impl LocalTextLineReader {
    fn new(file: tokio::fs::File, path: String) -> Self {
        LocalTextLineReader {
            file: tokio::sync::Mutex::new(file),
            path,
            decoder: std::sync::Mutex::new(StreamDecoder::new()),
            buffered: std::sync::Mutex::new(String::new()),
            byte_offset: AtomicU64::new(0),
            ended: AtomicBool::new(false),
            closed: AtomicBool::new(false),
        }
    }
}

#[async_trait(?Send)]
impl TextLineReader for LocalTextLineReader {
    async fn read_line(&self, context: &Context) -> Result<Option<TextLine>, FileError> {
        if context.abort_signal().is_some_and(|s| s.aborted()) {
            return err(FileError::new(
                FileErrorCode::Aborted,
                "aborted",
                Some(self.path.clone()),
                None,
            ));
        }
        if self.closed.load(Ordering::SeqCst) {
            return err(FileError::new(
                FileErrorCode::Invalid,
                "Text line reader is closed",
                Some(self.path.clone()),
                None,
            ));
        }
        let mut newline = self.buffered.lock().unwrap().find('\n');
        while newline.is_none() && !self.ended.load(Ordering::SeqCst) {
            let mut file = self.file.lock().await;
            use tokio::io::{AsyncReadExt, AsyncSeekExt};
            let offset = self.byte_offset.load(Ordering::SeqCst);
            let mut chunk = vec![0u8; LINE_CHUNK];
            let _ = file
                .seek(std::io::SeekFrom::Start(offset))
                .await
                .map_err(|e| io_to_file_error(&e, Some(&self.path)))?;
            let n = file
                .read(&mut chunk)
                .await
                .map_err(|e| io_to_file_error(&e, Some(&self.path)))?;
            drop(file);
            self.byte_offset.fetch_add(n as u64, Ordering::SeqCst);
            let ended = n == 0;
            self.ended.store(ended, Ordering::SeqCst);
            let text = {
                let mut dec = self.decoder.lock().unwrap();
                if ended {
                    dec.decode_end()
                } else {
                    dec.decode(&chunk[..n])
                }
            };
            let found = text.find('\n');
            let mut buf = self.buffered.lock().unwrap();
            if let Some(pos) = found {
                newline = Some(buf.len() + pos);
            }
            buf.push_str(&text);
            if context.abort_signal().is_some_and(|s| s.aborted()) {
                return err(FileError::new(
                    FileErrorCode::Aborted,
                    "aborted",
                    Some(self.path.clone()),
                    None,
                ));
            }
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
        self.closed.store(true, Ordering::SeqCst);
    }
}

struct LocalBinaryReader {
    file: tokio::sync::Mutex<tokio::fs::File>,
    path: String,
    closed: AtomicBool,
}

impl LocalBinaryReader {
    fn new(file: tokio::fs::File, path: String) -> Self {
        LocalBinaryReader {
            file: tokio::sync::Mutex::new(file),
            path,
            closed: AtomicBool::new(false),
        }
    }
}

#[async_trait(?Send)]
impl BinaryReader for LocalBinaryReader {
    async fn info(&self, _context: &Context) -> Result<FileInfo, FileError> {
        if self.closed.load(Ordering::SeqCst) {
            return err(FileError::new(
                FileErrorCode::Invalid,
                "Binary reader is closed",
                Some(self.path.clone()),
                None,
            ));
        }
        let meta = self
            .file
            .lock()
            .await
            .metadata()
            .await
            .map_err(|e| io_to_file_error(&e, Some(&self.path)))?;
        file_info_from_meta(&self.path, &meta)
    }

    async fn read(
        &self,
        offset: u64,
        length: u64,
        context: &Context,
    ) -> Result<Vec<u8>, FileError> {
        if self.closed.load(Ordering::SeqCst) {
            return err(FileError::new(
                FileErrorCode::Invalid,
                "Binary reader is closed",
                Some(self.path.clone()),
                None,
            ));
        }
        let mut out: Vec<u8> = Vec::new();
        let mut total = 0u64;
        let mut file = self.file.lock().await;
        use tokio::io::{AsyncReadExt, AsyncSeekExt};
        while total < length {
            let want = ((length - total).min(BINARY_READ_CHUNK as u64)) as usize;
            let mut buf = vec![0u8; want];
            file.seek(std::io::SeekFrom::Start(offset + total))
                .await
                .map_err(|e| io_to_file_error(&e, Some(&self.path)))?;
            let n = file
                .read(&mut buf)
                .await
                .map_err(|e| io_to_file_error(&e, Some(&self.path)))?;
            if context.abort_signal().is_some_and(|s| s.aborted()) {
                return err(FileError::new(
                    FileErrorCode::Aborted,
                    "aborted",
                    Some(self.path.clone()),
                    None,
                ));
            }
            if n == 0 {
                break;
            }
            buf.truncate(n);
            total += n as u64;
            out.extend_from_slice(&buf);
        }
        ok(out)
    }

    async fn scan_lines(
        &self,
        options: ScanLinesOptions,
        context: &Context,
    ) -> Result<LineScan, FileError> {
        if self.closed.load(Ordering::SeqCst) {
            return err(FileError::new(
                FileErrorCode::Invalid,
                "Binary reader is closed",
                Some(self.path.clone()),
                None,
            ));
        }
        let mut scanner = match LineScanner::new(options.start_line, options.end_line) {
            Ok(s) => s,
            Err(_) => {
                return err(FileError::new(
                    FileErrorCode::Invalid,
                    "Invalid line range",
                    Some(self.path.clone()),
                    None,
                ));
            }
        };
        let mut file = self.file.lock().await;
        use tokio::io::{AsyncReadExt, AsyncSeekExt};
        file.seek(std::io::SeekFrom::Start(0))
            .await
            .map_err(|e| io_to_file_error(&e, Some(&self.path)))?;
        let mut chunk = vec![0u8; 64 * 1024];
        loop {
            let n = file
                .read(&mut chunk)
                .await
                .map_err(|e| io_to_file_error(&e, Some(&self.path)))?;
            if context.abort_signal().is_some_and(|s| s.aborted()) {
                return err(FileError::new(
                    FileErrorCode::Aborted,
                    "aborted",
                    Some(self.path.clone()),
                    None,
                ));
            }
            if n == 0 {
                return ok(scanner.finish());
            }
            scanner.push(&chunk[..n]);
        }
    }

    async fn close(&self, _context: &Context) {
        self.closed.store(true, Ordering::SeqCst);
    }
}

struct LocalDirReader {
    path: String,
    names: Vec<String>,
    index: std::sync::atomic::AtomicUsize,
    done: AtomicBool,
    closed: AtomicBool,
}

impl LocalDirReader {
    fn new(path: String, names: Vec<String>) -> Self {
        LocalDirReader {
            path,
            names,
            index: std::sync::atomic::AtomicUsize::new(0),
            done: AtomicBool::new(false),
            closed: AtomicBool::new(false),
        }
    }
}

#[async_trait(?Send)]
impl DirReader for LocalDirReader {
    async fn next(&self, max_entries: u64, context: &Context) -> Result<DirPage, FileError> {
        if self.closed.load(Ordering::SeqCst) {
            return err(FileError::new(
                FileErrorCode::Invalid,
                "Directory reader is closed",
                Some(self.path.clone()),
                None,
            ));
        }
        if max_entries == 0 {
            return err(FileError::new(
                FileErrorCode::Invalid,
                "maxEntries must be a positive safe integer",
                Some(self.path.clone()),
                None,
            ));
        }
        let mut entries = Vec::new();
        while !self.done.load(Ordering::SeqCst) && (entries.len() as u64) < max_entries {
            let idx = self.index.fetch_add(1, Ordering::SeqCst);
            if idx >= self.names.len() {
                self.done.store(true, Ordering::SeqCst);
                break;
            }
            let name = &self.names[idx];
            let entry_path = resolve(dialect(), &self.path, &[name]);
            match tokio::fs::symlink_metadata(&entry_path).await {
                Ok(meta) => {
                    if let Ok(info) = file_info_from_meta(&entry_path, &meta) {
                        entries.push(info);
                    }
                }
                Err(e)
                    if e.raw_os_error() == Some(libc::ENOENT)
                        || e.kind() == std::io::ErrorKind::NotFound =>
                {
                    continue;
                }
                Err(e) => return err(io_to_file_error(&e, Some(&entry_path))),
            }
            if context.abort_signal().is_some_and(|s| s.aborted()) {
                return err(FileError::new(
                    FileErrorCode::Aborted,
                    "aborted",
                    Some(self.path.clone()),
                    None,
                ));
            }
        }
        ok(DirPage {
            entries,
            done: self.done.load(Ordering::SeqCst),
        })
    }

    async fn close(&self, _context: &Context) {
        self.closed.store(true, Ordering::SeqCst);
    }
}

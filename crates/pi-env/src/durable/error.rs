// `FileError` / `ExecutionError`, mirroring pi-durable `env/index.ts`.
//
// `cause` in the original is an `Error`; here it is the underlying message (a `String`), because Rust error chains
// would force `FileError` to be non-`Clone`. The original `name` field is dropped; `code` is the machine-readable tag.

use std::fmt;

/// pi-durable `FileErrorCode`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FileErrorCode {
    /// The operation was cancelled.
    Aborted,
    /// The path does not exist.
    NotFound,
    /// The process lacks permission.
    PermissionDenied,
    /// A path component is not a directory.
    NotDirectory,
    /// The target is a directory.
    IsDirectory,
    /// An invalid argument or unsupported file kind.
    Invalid,
    /// The environment cannot provide this operation.
    NotSupported,
    /// Any other failure.
    Unknown,
}

impl FileErrorCode {
    /// The original's string tag.
    pub fn as_str(self) -> &'static str {
        match self {
            FileErrorCode::Aborted => "aborted",
            FileErrorCode::NotFound => "not_found",
            FileErrorCode::PermissionDenied => "permission_denied",
            FileErrorCode::NotDirectory => "not_directory",
            FileErrorCode::IsDirectory => "is_directory",
            FileErrorCode::Invalid => "invalid",
            FileErrorCode::NotSupported => "not_supported",
            FileErrorCode::Unknown => "unknown",
        }
    }
}

/// A filesystem failure; expected failures are returned, not thrown.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileError {
    /// The machine-readable tag.
    pub code: FileErrorCode,
    /// Human-readable message.
    pub message: String,
    /// The path involved, when known.
    pub path: Option<String>,
    /// The underlying error's message, when there is one.
    pub cause: Option<String>,
}

impl FileError {
    /// A `FileError` with `code`, `message`, optional `path`, optional `cause` message.
    pub fn new(
        code: FileErrorCode,
        message: impl Into<String>,
        path: Option<String>,
        cause: Option<String>,
    ) -> FileError {
        FileError {
            code,
            message: message.into(),
            path,
            cause,
        }
    }

    /// `FileError` with no path/cause.
    pub fn simple(code: FileErrorCode, message: impl Into<String>) -> FileError {
        FileError::new(code, message, None, None)
    }
}

impl fmt::Display for FileError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for FileError {}

/// pi-durable `ExecutionErrorCode`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ExecutionErrorCode {
    /// The command was cancelled.
    Aborted,
    /// The command exceeded its timeout.
    Timeout,
    /// No shell could be found.
    ShellUnavailable,
    /// The program could not be started.
    SpawnError,
    /// An output callback threw.
    CallbackError,
    /// Any other failure.
    Unknown,
}

impl ExecutionErrorCode {
    /// The original's string tag.
    pub fn as_str(self) -> &'static str {
        match self {
            ExecutionErrorCode::Aborted => "aborted",
            ExecutionErrorCode::Timeout => "timeout",
            ExecutionErrorCode::ShellUnavailable => "shell_unavailable",
            ExecutionErrorCode::SpawnError => "spawn_error",
            ExecutionErrorCode::CallbackError => "callback_error",
            ExecutionErrorCode::Unknown => "unknown",
        }
    }
}

/// A shell execution failure.
#[derive(Clone, Debug)]
pub struct ExecutionError {
    /// The machine-readable tag.
    pub code: ExecutionErrorCode,
    /// Human-readable message.
    pub message: String,
    /// The underlying error's message, when there is one.
    pub cause: Option<String>,
    /// Spill file of a command that timed out or was aborted after its output crossed the spill thresholds.
    pub spill_path: Option<String>,
}

impl ExecutionError {
    /// An `ExecutionError` with `code`, `message`, no cause, no spill.
    pub fn new(code: ExecutionErrorCode, message: impl Into<String>) -> ExecutionError {
        ExecutionError {
            code,
            message: message.into(),
            cause: None,
            spill_path: None,
        }
    }

    /// An `ExecutionError` with an underlying cause message.
    pub fn with_cause(
        code: ExecutionErrorCode,
        message: impl Into<String>,
        cause: impl Into<String>,
    ) -> ExecutionError {
        ExecutionError {
            code,
            message: message.into(),
            cause: Some(cause.into()),
            spill_path: None,
        }
    }
}

impl fmt::Display for ExecutionError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for ExecutionError {}

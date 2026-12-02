// `abortResult` + `toFileError`, mirroring `packages/env/src/errors.ts`.
//
// `toFileError` in the original takes `unknown`. In Rust the error reaching it is a [`RemoteError`] (from
// [`crate::connection::Connection::request`]), a [`FileError`] (returned, kept as-is), or an arbitrary message; the
// Node-style error codes of a `RemoteError` map to `FileError` codes exactly as pi-durable's `NodeExecutionEnv` maps
// Node errno codes. `NodeExecutionEnv`'s own `toFileError` (pi-durable, excluded) is re-created in
// [`crate::local`] for the local environment.

use chord::{AbortSignal, Context};

use crate::connection::RemoteError;
use crate::durable::{FileError, FileErrorCode, Result};

/// dpi-env `abortResult`.
pub fn abort_result<T>(
    signal: Option<&AbortSignal>,
    path: Option<&str>,
) -> Option<Result<T, FileError>> {
    if signal.is_some_and(|s| s.aborted()) {
        Some(Err(FileError::new(
            FileErrorCode::Aborted,
            "aborted",
            path.map(|p| p.to_string()),
            None,
        )))
    } else {
        None
    }
}

/// Context-taking convenience: `abortResult(context.abortSignal, path)`.
pub fn abort_result_ctx<T>(context: &Context, path: Option<&str>) -> Option<Result<T, FileError>> {
    abort_result(context.abort_signal(), path)
}

/// `NodeExecutionEnv`'s mapping of Node error codes to `FileError` codes, for a [`RemoteError`].
pub fn to_file_error(error: &RemoteError, fallback_path: Option<&str>) -> FileError {
    let path = error
        .path
        .clone()
        .or_else(|| fallback_path.map(|p| p.to_string()));
    let code = match error.code.as_str() {
        "aborted" => FileErrorCode::Aborted,
        "ENOENT" => FileErrorCode::NotFound,
        "EACCES" | "EPERM" => FileErrorCode::PermissionDenied,
        "ENOTDIR" => FileErrorCode::NotDirectory,
        "EISDIR" => FileErrorCode::IsDirectory,
        "EINVAL" | "SYMLINK" | "NOT_REGULAR" => FileErrorCode::Invalid,
        _ => FileErrorCode::Unknown,
    };
    FileError::new(
        code,
        error.message.clone(),
        path,
        Some(error.message.clone()),
    )
}

/// `toFileError` for an already-constructed [`FileError`] (returned unchanged).
pub fn to_file_error_passthrough(error: FileError) -> FileError {
    error
}

/// `toFileError` fallback for a non-`RemoteError`, non-`FileError`: `unknown` with `fallback_path`.
pub fn to_file_error_unknown(message: impl Into<String>, fallback_path: Option<&str>) -> FileError {
    FileError::new(
        FileErrorCode::Unknown,
        message.into(),
        fallback_path.map(|p| p.to_string()),
        None,
    )
}

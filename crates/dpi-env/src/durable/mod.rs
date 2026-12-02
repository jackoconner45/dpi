// The minimal pi-durable `env` contract dpi-env needs, re-created inside this crate.
//
// pi-durable (`@earendil-works/pi-durable`) is a separate package and is NOT part of this port. The TypeScript
// `packages/env` imports these types and traits from `@earendil-works/pi-durable/env` and `NodeExecutionEnv` from
// `@earendil-works/pi-durable/env/node`. This module re-creates, with identical names and semantics, only what
// dpi-env uses; it mirrors pi-durable's env contract (`packages/durable/src/env/index.ts`, `decode.ts`,
// `line-scan.ts`, `node.ts`, `node-watch.ts`) so that a caller familiar with pi-durable can read it directly.
//
// Rust mapping decisions:
// * pi-durable's `Result<T, E>` (`{ ok, value }` / `{ ok: false, error }`) is `std::result::Result<T, E>`; the
//   `ok` / `err` helpers re-create pi-durable's same-named constructors.
// * `AbortSignal` cancellation is `chord::Context::abort_signal` (chord's `AbortSignal`), not a dpi-env type.
// * `readonly string[]`, `Uint8Array`, `string | Uint8Array` become `&[String]`, `Vec<u8>` / `&[u8]`, and an
//   enum respectively; JS `undefined` optional fields become `Option`.
// * callbacks are `Arc<dyn Fn(...) + Send + Sync>`, because events are delivered from a background reader task.

pub mod decode;
pub mod error;
pub mod line_scan;
pub mod types;

pub use decode::{StreamDecoder, Utf8Decoder, starts_with_bom};
pub use error::{ExecutionError, ExecutionErrorCode, FileError, FileErrorCode};
pub use line_scan::LineScanner;
pub use types::*;

/// pi-durable's `Result<T, TError>`. Expected failures are returned instead of thrown.
pub type Result<T, E> = std::result::Result<T, E>;

/// pi-durable's `ok`.
pub fn ok<T, E>(value: T) -> Result<T, E> {
    Ok(value)
}

/// pi-durable's `err`.
pub fn err<T, E>(error: E) -> Result<T, E> {
    Err(error)
}

/// pi-durable's `toError`: any value becomes an `Error` with a message.
pub fn to_error(message: impl Into<String>) -> Box<dyn std::error::Error + Send + Sync> {
    message.into().into()
}

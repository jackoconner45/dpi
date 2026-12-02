// The resize worker's contract: one request in, one reply out, ported from
// `utils/image-resize-worker.ts`.
//
// The original's file is a `worker_threads` entry point: it throws when `parentPort` is missing and
// answers a single `message`. A Rust module cannot own a process-level port, so this module keeps the
// contract - a request value in, a [`ResizeImageWorkerResponse`] out - and `utils/image_resize.rs`
// puts it on a thread.
//
// The original validates the incoming message with `isResizeImageWorkerRequest` because a
// `worker_threads` message is an arbitrary structured clone. Here the request is a typed value, so
// that check would be a check of something the compiler already proved; the `Invalid image resize
// worker request` branch has no counterpart.

use crate::utils::image_resize_core::{
    ImageResizeOptions, ResizeImageWorkerResponse, resize_image_in_process,
};

/// One resize request, `ResizeImageWorkerRequest`.
pub struct ResizeImageWorkerRequest {
    /// The bytes to resize.
    pub input_bytes: Vec<u8>,
    /// The MIME type the caller claims for those bytes.
    pub mime_type: String,
    /// Resize overrides; absent fields keep their defaults.
    pub options: Option<ImageResizeOptions>,
}

/// The worker's whole behaviour: resize the request's bytes and answer with the result.
///
/// The reply is always `Result`: the original's `Error` arm comes from a `catch` around a call that
/// cannot throw here. `utils/image_resize.rs` produces `Error` for the failures a thread can have.
#[must_use]
pub fn handle_resize_request(request: ResizeImageWorkerRequest) -> ResizeImageWorkerResponse {
    ResizeImageWorkerResponse::Result(resize_image_in_process(
        &request.input_bytes,
        &request.mime_type,
        request.options.as_ref(),
    ))
}

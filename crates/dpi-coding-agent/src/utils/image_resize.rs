// Resizing on a worker thread, with an in-process fallback, ported from `utils/image-resize.ts`.

use std::sync::mpsc;
use std::thread;

use crate::utils::image_resize_core::{
    ImageResizeOptions, ResizeImageWorkerResponse, ResizedImage, resize_image_in_process,
};
use crate::utils::image_resize_worker::{ResizeImageWorkerRequest, handle_resize_request};

/// `resizeImage`: resize on a worker thread, or on the calling thread when the worker cannot run.
///
/// The original picks a worker specifier for the runtime (a string path under Bun, else a `URL`),
/// starts a `worker_threads` worker and falls back to `resizeImageInProcess` if it reports an error.
/// A Rust thread has no specifier and no worker startup to fail at, so the three attempts are one
/// spawn, and the fallback is the same decision: taken when the spawn fails or the thread ends
/// without a reply.
///
/// The worker exists in the original so the WASM decode, resize and encode do not block the TUI event
/// loop, which the caller `await`s. This call is synchronous - it runs the worker and joins it - so a
/// caller on a paint thread blocks for the duration; the port's convention is that the host owns
/// scheduling (see `docs/PLAN.md` on timers).
#[must_use]
pub fn resize_image(
    input_bytes: &[u8],
    mime_type: &str,
    options: Option<&ImageResizeOptions>,
) -> Option<ResizedImage> {
    match worker_reply(input_bytes, mime_type, options) {
        ResizeImageWorkerResponse::Result(result) => result,
        ResizeImageWorkerResponse::Error(_) => {
            resize_image_in_process(input_bytes, mime_type, options)
        }
    }
}

/// `formatDimensionNote`: the note that maps a model's coordinates back to the original image, or
/// `None` when nothing was resized.
#[must_use]
pub fn format_dimension_note(result: &ResizedImage) -> Option<String> {
    if !result.was_resized {
        return None;
    }

    let scale = result.original_width / result.width;
    Some(format!(
        "[Image: original {}x{}, displayed at {}x{}. Multiply coordinates by {} to map to original image.]",
        result.original_width,
        result.original_height,
        result.width,
        result.height,
        dpi_mcp::js_number::to_fixed(scale, 2)
    ))
}

/// One worker round trip: hand the request to a scoped thread and read its single reply.
///
/// `Error` is the original's `error` and `exit` events - the thread could not be created, or it ended
/// without replying - with a message of the same shape. Nothing reads it: [`resize_image`] falls back
/// to the in-process path exactly as the original's `catch` does.
fn worker_reply(
    input_bytes: &[u8],
    mime_type: &str,
    options: Option<&ImageResizeOptions>,
) -> ResizeImageWorkerResponse {
    let request = ResizeImageWorkerRequest {
        // `toTransferableBytes` copies for the same reason: a transfer detaches the buffer, so the
        // caller's bytes must not be the ones moved. A spawned thread needs owned data, which is
        // that copy.
        input_bytes: input_bytes.to_vec(),
        mime_type: mime_type.to_owned(),
        options: options.cloned(),
    };
    let (sender, receiver) = mpsc::channel();
    thread::scope(|scope| {
        let handle = match thread::Builder::new()
            .name("dpi-image-resize".to_owned())
            .spawn_scoped(scope, move || {
                let _ = sender.send(handle_resize_request(request));
            }) {
            Ok(handle) => handle,
            Err(error) => return ResizeImageWorkerResponse::Error(error.to_string()),
        };
        // The reply is the worker's only output, so a closed channel means it ended without one.
        let reply = receiver.recv().ok();
        if handle.join().is_err() {
            return ResizeImageWorkerResponse::Error(
                "image resize worker panicked while resizing".to_owned(),
            );
        }
        match reply {
            Some(reply) => reply,
            None => ResizeImageWorkerResponse::Error(
                "image resize worker exited without a reply".to_owned(),
            ),
        }
    })
}

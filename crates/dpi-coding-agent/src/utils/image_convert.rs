// PNG conversion for terminals and for formats the provider does not accept, ported from
// `utils/image-convert.ts`.
//
// The original's functions are `async` because `loadPhoton()` is a dynamic `import()`; the backend is
// linked here, so `loadPhoton`'s gate disappears and every function is a plain call. Its `null`
// answers remain: bytes that are not a decodable image.
//
// `ensurePngTranscoder` registers the converter dpi-tui uses on Kitty terminals, which accept PNG
// only. The base64 payload it hands dpi-tui is the same shape as the original's; what dpi-tui does with
// it (the Kitty/iTerm2 sequence) is `dpi-tui`'s `terminal_image` module, already ported.

use std::sync::atomic::{AtomicBool, Ordering};

use dpi_tui::base64::base64_decode;
use dpi_tui::terminal_image::{ImageProtocol, capabilities};
use dpi_tui::{ImageTranscoder, set_image_transcoder};

use crate::utils::exif_orientation::apply_exif_orientation;
use crate::utils::photon::PhotonImage;

/// `convertToPng`'s result: base64 PNG data and its MIME type.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConvertedImage {
    /// Base64 of the PNG bytes.
    pub data: String,
    /// Always `"image/png"`.
    pub mime_type: String,
}

/// `convertImageBytesToPng`: the bytes re-encoded as PNG, or `None` when they are not an image.
#[must_use]
pub fn convert_image_bytes_to_png(bytes: &[u8]) -> Option<Vec<u8>> {
    // Was `await loadPhoton()` and a `null` when it failed. Nothing can fail to load now, so this is
    // the decode path and its `None`.
    encode_png(bytes)
}

/// `convertToPng`: PNG data for terminal display, converting only when the payload is not already
/// PNG.
///
/// A PNG payload is returned untouched, byte for byte: the Kitty protocol only needs the format.
#[must_use]
pub fn convert_to_png(base64_data: &str, mime_type: &str) -> Option<ConvertedImage> {
    if mime_type == "image/png" {
        return Some(ConvertedImage {
            data: base64_data.to_owned(),
            mime_type: mime_type.to_owned(),
        });
    }

    let png_bytes = convert_image_bytes_to_png(&base64_decode(base64_data))?;
    Some(ConvertedImage {
        data: dpi_tui::base64::base64_encode(&png_bytes),
        mime_type: "image/png".to_owned(),
    })
}

/// `loadPngTranscoder`: the synchronous converter dpi-tui renders non-PNG images through, or `None`
/// when no decoder is available.
///
/// `None` cannot happen in this port - the decoder is compiled in - but the original's type allows
/// it, and a caller has to handle it either way.
#[must_use]
pub fn load_png_transcoder() -> Option<ImageTranscoder> {
    Some(Box::new(|base64_data, _mime_type| {
        let png_bytes = encode_png(&base64_decode(base64_data))?;
        Some(dpi_tui::base64::base64_encode(&png_bytes))
    }))
}

/// Whether [`load_png_transcoder`] has been installed, the original's `pngTranscoderRegistered`.
static PNG_TRANSCODER_REGISTERED: AtomicBool = AtomicBool::new(false);

/// `ensurePngTranscoder`: on a Kitty-protocol terminal, register the converter as dpi-tui's image
/// transcoder so non-PNG images render.
///
/// `on_registered` runs after registration, so a caller can re-render images that showed their text
/// fallback. It does not run when the transcoder was already registered, or when the terminal does
/// not speak Kitty.
///
/// The original also skips a second caller that arrives while the first load is still in flight and
/// calls *its* `on_registered` once the load resolves; with no load to wait for, a second call this
/// tick is a second call after registration and returns here.
pub fn ensure_png_transcoder(on_registered: impl FnOnce()) {
    if PNG_TRANSCODER_REGISTERED.load(Ordering::Acquire)
        || capabilities().images != Some(ImageProtocol::Kitty)
    {
        return;
    }

    if let Some(transcoder) = load_png_transcoder() {
        set_image_transcoder(Some(transcoder));
        PNG_TRANSCODER_REGISTERED.store(true, Ordering::Release);
        on_registered();
    }
}

/// `encodePng`: decode, apply the EXIF orientation, and re-encode as PNG.
///
/// `None` is the original's `catch`: bytes that are not an image, or an image that cannot be
/// re-encoded.
fn encode_png(bytes: &[u8]) -> Option<Vec<u8>> {
    let raw_image = PhotonImage::from_bytes(bytes)?;
    apply_exif_orientation(raw_image, bytes).png_bytes()
}

// The image backend the original loads as `@silvia-odwyer/photon-node`, ported from `utils/photon.ts`.
//
// The original's `photon.ts` is not image processing: it patches `fs.readFileSync` so photon's CJS
// entry can find `photon_rs_bg.wasm` next to a Bun-compiled executable, and lazily `import()`s the
// module, caching it. Rust has neither a wasm module to load nor a runtime `import`, so the loader
// half of the file has no counterpart here and `loadPhoton`'s `null` answer - "the module could not
// be loaded" - collapses into the decode failure below, which is where a caller could observe it.
// What is left is the part the rest of the pipeline actually calls, with photon's names so a diff
// against the original reads as a rename: `PhotonImage.new_from_byteslice`, `get_width`,
// `get_height`, `get_raw_pixels`, `new PhotonImage`, `get_bytes`, `get_bytes_jpeg`, `resize` and
// `fliph`/`flipv`.
//
// photon is photon-rs compiled to wasm, and photon-rs is a thin layer over the `image` crate plus
// `imageproc`, which this module calls directly. **The decision is the same - same dimensions, same
// format - and a payload the pipeline never re-encoded is the caller's own bytes, but the bytes of a
// resampled or re-encoded image are this crate's, not photon's**: Lanczos3 here is `image`'s
// implementation of Lanczos3, and the PNG and JPEG encoders pick their own filters and quality
// tables. No oracle in this port compares those pixels, and none may start.
//
// The decoders are the five formats `utils/mime.ts` recognises and the pipeline can be handed: PNG,
// JPEG, GIF, WebP and BMP. BMP is not a provider format - it is decoded so `utils/image-process.ts`
// can convert it to PNG, which the original's own `image-process.test.ts` asserts with a 1x1 BMP.

use image::codecs::jpeg::JpegEncoder;
use image::codecs::png::PngEncoder;
use image::imageops::{self, FilterType};
use image::{DynamicImage, RgbaImage, load_from_memory};

/// An 8-bit RGBA image, `PhotonImage`.
///
/// photon wraps an `RgbaImage`; this keeps the same pixels and dimensions as a flat buffer, because
/// the two operations on raw pixels - the destination buffer of `rotate90` in
/// `utils/exif-orientation.ts` and the strides the mirrors walk - address bytes directly.
pub struct PhotonImage {
    pixels: Vec<u8>,
    width: u32,
    height: u32,
}

impl PhotonImage {
    /// `PhotonImage.new_from_byteslice`: decode PNG, JPEG, GIF, WebP or BMP bytes.
    ///
    /// `None` is the original's failure to decode, which in the wasm build is a Rust panic surfacing
    /// as a thrown JS error; every caller in the original catches it into a `null` result, so the two
    /// are the same outcome. A GIF (or an animated PNG) decodes to its first frame, as photon's
    /// `image`-based loader does.
    #[must_use]
    pub fn from_bytes(bytes: &[u8]) -> Option<Self> {
        let image = load_from_memory(bytes).ok()?.to_rgba8();
        let (width, height) = image.dimensions();
        Some(Self {
            pixels: image.into_raw(),
            width,
            height,
        })
    }

    /// `new photon.PhotonImage(raw_pixels, width, height)`.
    ///
    /// photon traps when the slice length is not `width * height * 4`. The only caller
    /// (`utils/exif-orientation.ts`'s rotation) builds the slice from those same dimensions, so the
    /// check the wasm build performed is satisfied by construction.
    #[must_use]
    pub fn new(pixels: Vec<u8>, width: u32, height: u32) -> Self {
        Self {
            pixels,
            width,
            height,
        }
    }

    /// `get_width`.
    #[must_use]
    pub fn width(&self) -> u32 {
        self.width
    }

    /// `get_height`.
    #[must_use]
    pub fn height(&self) -> u32 {
        self.height
    }

    /// `get_raw_pixels`: RGBA, four bytes per pixel, row-major.
    #[must_use]
    pub fn raw_pixels(&self) -> &[u8] {
        &self.pixels
    }

    /// `get_bytes`: re-encode as PNG.
    ///
    /// `None` where the wasm build panics, which is the failure of the buffer to describe an image
    /// (a resized-to-zero-width candidate) rather than a memory error.
    #[must_use]
    pub fn png_bytes(&self) -> Option<Vec<u8>> {
        let mut bytes = Vec::new();
        DynamicImage::ImageRgba8(self.rgba()?)
            .write_with_encoder(PngEncoder::new(&mut bytes))
            .ok()?;
        Some(bytes)
    }

    /// `get_bytes_jpeg(quality)`: re-encode as JPEG at `quality` (1 to 100).
    ///
    /// Alpha is dropped, as photon's `DynamicImage` conversion does.
    #[must_use]
    pub fn jpeg_bytes(&self, quality: u8) -> Option<Vec<u8>> {
        let mut bytes = Vec::new();
        DynamicImage::ImageRgba8(self.rgba()?)
            .write_with_encoder(JpegEncoder::new_with_quality(&mut bytes, quality))
            .ok()?;
        Some(bytes)
    }

    /// The pixels as an `image` buffer, or `None` when they do not describe one.
    fn rgba(&self) -> Option<RgbaImage> {
        RgbaImage::from_raw(self.width, self.height, self.pixels.clone())
    }
}

/// `photon.resize(image, width, height, SamplingFilter.Lanczos3)`: resample to exactly these
/// dimensions, which the caller has already chosen.
///
/// Lanczos3 is the only filter the original ever asks for, so the filter is not a parameter. A
/// zero width or height resizes to an empty buffer and then fails to encode, which is how the
/// original's wasm trap on a zero limit reaches its caller as a `null` result.
#[must_use]
pub fn resize(image: &PhotonImage, width: u32, height: u32) -> Option<PhotonImage> {
    let resized = imageops::resize(&image.rgba()?, width, height, FilterType::Lanczos3);
    Some(PhotonImage::new(resized.into_raw(), width, height))
}

/// `photon.fliph`: mirror left to right, in place.
pub fn flip_h(image: &mut PhotonImage) {
    let width = image.width as usize;
    for row in image.pixels.chunks_exact_mut(width * 4) {
        for column in 0..width / 2 {
            let left = column * 4;
            let right = (width - 1 - column) * 4;
            for channel in 0..4 {
                row.swap(left + channel, right + channel);
            }
        }
    }
}

/// `photon.flipv`: mirror top to bottom, in place.
pub fn flip_v(image: &mut PhotonImage) {
    let row_bytes = image.width as usize * 4;
    let rows = image.pixels.len() / row_bytes;
    for row in 0..rows / 2 {
        // `split_at_mut` at the row after `row` leaves the top row last in `head` and every row it
        // may be swapped with in `tail`, so the two mutable borrows are disjoint by construction.
        let (head, tail) = image.pixels.split_at_mut((row + 1) * row_bytes);
        let top = &mut head[row * row_bytes..];
        let opposite = rows - 1 - row;
        let bottom = &mut tail[(opposite - (row + 1)) * row_bytes..][..row_bytes];
        top.swap_with_slice(bottom);
    }
}

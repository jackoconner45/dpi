// The resize decision: when an image is resized at all, to which dimensions, and in which format,
// ported from `utils/image-resize-core.ts`.
//
// Everything here that decides anything is the original's: the "already inside every limit" test on
// the *base64* payload size, the two rounding steps that fit the image inside the dimension limits,
// the candidate order (PNG against JPEG at the configured quality, then lower JPEG qualities), the
// 0.75 shrink loop down to 1x1, and the `null` answer when nothing fits.
//
// The pixels of a resized image are not photon's: `utils/photon.ts` describes why. The encoder also
// decides how many bytes a candidate has, so a `maxBytes` that sits between this encoder's size and
// photon's could pick a different candidate; the oracle avoids thresholds that are that close.

use dpi_tui::base64::base64_encode;

use crate::utils::exif_orientation::apply_exif_orientation;
use crate::utils::photon::{self, PhotonImage};

/// Options a caller may pass, `ImageResizeOptions`.
///
/// An absent field keeps its default, as the original's `{ ...DEFAULT_OPTIONS, ...options }` does. A
/// field explicitly set to `null` in a model profile would coerce to `0` there and resize everything;
/// it deserialises to `None` here, which is the default.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ImageResizeOptions {
    /// Maximum width in pixels. Default: 2000.
    pub max_width: Option<f64>,
    /// Maximum height in pixels. Default: 2000.
    pub max_height: Option<f64>,
    /// Maximum base64 payload size in bytes. Default: 4.5MB, below Anthropic's 5MB limit.
    pub max_bytes: Option<f64>,
    /// JPEG quality, 1 to 100. Default: 80.
    pub jpeg_quality: Option<f64>,
}

impl ImageResizeOptions {
    /// A model's resize profile as these options, `model.inputLimits.images.resize`.
    ///
    /// The original passes the profile object straight through, because its model profile and
    /// `ImageResizeOptions` are structurally the same type; here they are two types with the same
    /// four members, and this is the one place the names are mapped.
    #[must_use]
    pub fn from_profile(profile: &dpi_ai_core::ModelImageResizeOptions) -> Self {
        Self {
            max_width: profile.max_width.map(|value| value.get()),
            max_height: profile.max_height.map(|value| value.get()),
            max_bytes: profile.max_bytes.map(|value| value.get()),
            jpeg_quality: profile.jpeg_quality.map(|value| value.get()),
        }
    }
}

/// A resized image, `ResizedImage`.
#[derive(Clone, Debug, PartialEq)]
pub struct ResizedImage {
    /// Base64 of the encoded bytes.
    pub data: String,
    /// The MIME type of those bytes: the input's when nothing was resized, otherwise the format the
    /// decision picked.
    pub mime_type: String,
    /// The decoded image's width, after the EXIF orientation is applied.
    pub original_width: f64,
    /// The decoded image's height, after the EXIF orientation is applied.
    pub original_height: f64,
    /// The width the image is presented at. Equal to `original_width` when `was_resized` is false.
    pub width: f64,
    /// The height the image is presented at. Equal to `original_height` when `was_resized` is false.
    pub height: f64,
    /// Whether the returned bytes were re-encoded.
    pub was_resized: bool,
}

/// `IMAGE_RESIZE_WORKER_RESPONSE_TYPE`: the tag the original puts on every worker reply.
///
/// It exists because a `worker_threads` channel is shared with Node's own messages (`node --watch`
/// posts `{"watch:require": ...}`), so a reply has to be identifiable. The `std::sync::mpsc` channel
/// this port's worker uses delivers only what the worker sent, so nothing reads the tag; it stays as
/// the name of the reply type below.
pub const IMAGE_RESIZE_WORKER_RESPONSE_TYPE: &str = "dpi:image-resize-response";

/// The worker's reply, `ResizeImageWorkerResponse`: a result, or the message of the failure.
pub enum ResizeImageWorkerResponse {
    /// `{ type, result }`. A `None` result is a finished resize that could not fit the limits, not a
    /// failure.
    Result(Option<ResizedImage>),
    /// `{ type, error }`.
    Error(String),
}

// 4.5MB of base64 payload. Provides headroom below Anthropic's 5MB limit.
const DEFAULT_MAX_BYTES: f64 = 4.5 * 1024.0 * 1024.0;

/// `DEFAULT_OPTIONS`.
const DEFAULT_OPTIONS: Resolved = Resolved {
    max_width: 2000.0,
    max_height: 2000.0,
    max_bytes: DEFAULT_MAX_BYTES,
    jpeg_quality: 80.0,
};

/// [`ImageResizeOptions`] with every default filled in.
struct Resolved {
    max_width: f64,
    max_height: f64,
    max_bytes: f64,
    jpeg_quality: f64,
}

impl Resolved {
    fn new(options: Option<&ImageResizeOptions>) -> Self {
        let mut resolved = DEFAULT_OPTIONS;
        if let Some(options) = options {
            resolved.max_width = options.max_width.unwrap_or(resolved.max_width);
            resolved.max_height = options.max_height.unwrap_or(resolved.max_height);
            resolved.max_bytes = options.max_bytes.unwrap_or(resolved.max_bytes);
            resolved.jpeg_quality = options.jpeg_quality.unwrap_or(resolved.jpeg_quality);
        }
        resolved
    }
}

/// One encoded candidate, with the size of its base64 payload.
struct EncodedCandidate {
    data: String,
    encoded_size: f64,
    mime_type: String,
}

/// `resizeImageInProcess`: resize to fit the dimension and payload limits, or `None`.
///
/// `None` covers both of the original's `null` answers: the image could not be decoded or encoded,
/// and no candidate at any dimension fits `maxBytes`. The first is also where the original's "photon
/// is not available" answer lands: the backend is always linked here, so a caller can observe the
/// same absence only as a decode failure.
///
/// The image within every limit is returned as the *input bytes*, re-encoded only when something had
/// to change - which is why that path's base64 is byte-identical to the original's.
#[must_use]
pub fn resize_image_in_process(
    input_bytes: &[u8],
    mime_type: &str,
    options: Option<&ImageResizeOptions>,
) -> Option<ResizedImage> {
    let options = Resolved::new(options);
    let input_base64_size = (input_bytes.len() as f64 / 3.0).ceil() * 4.0;

    let raw_image = PhotonImage::from_bytes(input_bytes)?;
    let image = apply_exif_orientation(raw_image, input_bytes);

    let original_width = f64::from(image.width());
    let original_height = f64::from(image.height());
    let format = mime_type.split('/').nth(1).unwrap_or("png");

    if original_width <= options.max_width
        && original_height <= options.max_height
        && input_base64_size < options.max_bytes
    {
        return Some(ResizedImage {
            data: base64_encode(input_bytes),
            mime_type: if mime_type.is_empty() {
                format!("image/{format}")
            } else {
                mime_type.to_owned()
            },
            original_width,
            original_height,
            width: original_width,
            height: original_height,
            was_resized: false,
        });
    }

    let mut target_width = original_width;
    let mut target_height = original_height;
    if target_width > options.max_width {
        target_height = js_round(target_height * options.max_width / target_width);
        target_width = options.max_width;
    }
    if target_height > options.max_height {
        target_width = js_round(target_width * options.max_height / target_height);
        target_height = options.max_height;
    }

    // `Array.from(new Set([opts.jpegQuality, 85, 70, 55, 40]))`: a repeated quality collapses to its
    // first position. (`Set` treats `NaN` as equal to itself and `f64` does not, so a `NaN` quality
    // would stay in the list; no default or JSON profile carries one.)
    let mut quality_steps: Vec<f64> = Vec::with_capacity(5);
    for quality in [options.jpeg_quality, 85.0, 70.0, 55.0, 40.0] {
        if !quality_steps.contains(&quality) {
            quality_steps.push(quality);
        }
    }

    let mut current_width = target_width;
    let mut current_height = target_height;
    loop {
        let candidates = try_encodings(&image, current_width, current_height, &quality_steps)?;
        let (png, jpeg) = (&candidates[0], &candidates[1]);
        // Prefer the smaller of PNG and JPEG at the configured quality; the lower qualities are only
        // reached when neither fits, which is the fix for a photo being returned as a huge PNG.
        let preferred = if jpeg.encoded_size < png.encoded_size {
            [jpeg, png]
        } else {
            [png, jpeg]
        };
        if let Some(candidate) = preferred
            .into_iter()
            .chain(candidates[2..].iter())
            .find(|candidate| candidate.encoded_size < options.max_bytes)
        {
            return Some(ResizedImage {
                data: candidate.data.clone(),
                mime_type: candidate.mime_type.clone(),
                original_width,
                original_height,
                width: current_width,
                height: current_height,
                was_resized: true,
            });
        }

        if current_width == 1.0 && current_height == 1.0 {
            break;
        }

        let next_width = if current_width == 1.0 {
            1.0
        } else {
            (current_width * 0.75).floor().max(1.0)
        };
        let next_height = if current_height == 1.0 {
            1.0
        } else {
            (current_height * 0.75).floor().max(1.0)
        };
        if next_width == current_width && next_height == current_height {
            break;
        }

        current_width = next_width;
        current_height = next_height;
    }

    None
}

/// `tryEncodings`: the image at these dimensions, encoded once as PNG and once per JPEG quality.
///
/// `None` where the original throws out of `resizeImageInProcess` - a dimension the wasm build cannot
/// resize to, or an encode that fails - which its `catch` turns into a `null` result.
fn try_encodings(
    image: &PhotonImage,
    width: f64,
    height: f64,
    quality_steps: &[f64],
) -> Option<Vec<EncodedCandidate>> {
    let resized = photon::resize(image, to_uint32(width), to_uint32(height))?;
    let mut candidates = vec![encode_candidate(&resized.png_bytes()?, "image/png")];
    for quality in quality_steps {
        candidates.push(encode_candidate(
            &resized.jpeg_bytes(*quality as u8)?,
            "image/jpeg",
        ));
    }
    Some(candidates)
}

/// `encodeCandidate`: the base64 text of `buffer` and its length in bytes.
fn encode_candidate(buffer: &[u8], mime_type: &str) -> EncodedCandidate {
    let data = base64_encode(buffer);
    EncodedCandidate {
        encoded_size: data.len() as f64,
        data,
        mime_type: mime_type.to_owned(),
    }
}

/// `Math.round`: a halfway case rounds towards positive infinity, unlike `f64::round`.
fn js_round(value: f64) -> f64 {
    (value + 0.5).floor()
}

/// What the wasm ABI did to a JS number passed as a `u32`: truncate towards zero.
///
/// Rust's float-to-integer `as` saturates instead of wrapping, so a negative or absurd limit becomes
/// `0` or `u32::MAX` rather than some other dimension. Either way the resize cannot be encoded, which
/// is the `null` the original's wasm trap also produces.
fn to_uint32(value: f64) -> u32 {
    value as u32
}

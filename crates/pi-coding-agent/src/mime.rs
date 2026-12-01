// Sniffing an image's format from its first bytes.
//
// `utils/mime.ts`. A file extension is a claim; the signature is evidence. Each format is accepted
// only when its header is structurally sound, because the model provider rejects an image it cannot
// decode and the caller should learn that before the request, not from the provider's error.

use std::io;
use std::io::Read as _;
use std::path::Path;

/// How many leading bytes identify an image; enough for a BMP header and a PNG's first chunks.
const IMAGE_TYPE_SNIFF_BYTES: usize = 4100;

/// The eight-byte PNG signature.
const PNG_SIGNATURE: [u8; 8] = [0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a];

/// The MIME type of an image whose bytes start with `buffer`, when the format is supported.
///
/// `None` means "not an image the provider accepts", which includes a JPEG that is actually a
/// hierarchical-Lossless stream (SOF3, `0xF7`) and an animated PNG.
#[must_use]
pub fn detect_supported_image_mime_type(buffer: &[u8]) -> Option<&'static str> {
    if starts_with(buffer, &[0xff, 0xd8, 0xff]) {
        return if buffer.get(3) == Some(&0xf7) {
            None
        } else {
            Some("image/jpeg")
        };
    }
    if starts_with(buffer, &PNG_SIGNATURE) {
        return if is_png(buffer) && !is_animated_png(buffer) {
            Some("image/png")
        } else {
            None
        };
    }
    if starts_with_ascii(buffer, 0, "GIF87a") || starts_with_ascii(buffer, 0, "GIF89a") {
        return Some("image/gif");
    }
    if starts_with_ascii(buffer, 0, "RIFF") && starts_with_ascii(buffer, 8, "WEBP") {
        return Some("image/webp");
    }
    if starts_with_ascii(buffer, 0, "BM") && is_bmp(buffer) {
        return Some("image/bmp");
    }
    None
}

/// The MIME type of the image at `file_path`, reading only its header.
///
/// An unreadable file is an error rather than `None`: "not an image" and "could not be read" are
/// different answers, and the original lets the open's rejection surface. The read is one bounded
/// header read, not a stream; `tokio`'s `fs` feature is not enabled for this crate, so the syscall
/// runs on the caller's thread.
pub fn detect_supported_image_mime_type_from_file(
    file_path: &Path,
) -> io::Result<Option<&'static str>> {
    let mut file = std::fs::File::open(file_path)?;
    let mut buffer = vec![0; IMAGE_TYPE_SNIFF_BYTES];
    let bytes_read = file.read(&mut buffer)?;
    Ok(detect_supported_image_mime_type(&buffer[..bytes_read]))
}

/// Whether the PNG signature is followed by a 13-byte IHDR chunk, as every PNG must be.
fn is_png(buffer: &[u8]) -> bool {
    buffer.len() >= 16
        && read_uint32_be(buffer, PNG_SIGNATURE.len()) == 13
        && starts_with_ascii(buffer, 12, "IHDR")
}

/// Whether a PNG carries an `acTL` chunk before its first `IDAT`, which marks an APNG.
fn is_animated_png(buffer: &[u8]) -> bool {
    let mut offset = PNG_SIGNATURE.len();
    while offset + 8 <= buffer.len() {
        let chunk_length = read_uint32_be(buffer, offset);
        let chunk_type_offset = offset + 4;
        if starts_with_ascii(buffer, chunk_type_offset, "acTL") {
            return true;
        }
        if starts_with_ascii(buffer, chunk_type_offset, "IDAT") {
            return false;
        }
        // Length, type, data and CRC: a chunk that does not advance, or that runs past the buffer,
        // ends the scan. The `next <= offset` test is the original's, and it is what keeps a
        // corrupt length from looping.
        let Some(next_offset) = offset
            .checked_add(8)
            .and_then(|value| value.checked_add(chunk_length as usize))
            .and_then(|value| value.checked_add(4))
        else {
            return false;
        };
        if next_offset <= offset || next_offset > buffer.len() {
            return false;
        }
        offset = next_offset;
    }
    false
}

/// Whether a `BM` file has a bitmap header the provider can decode.
fn is_bmp(buffer: &[u8]) -> bool {
    if buffer.len() < 26 {
        return false;
    }
    let declared_file_size = read_uint32_le(buffer, 2);
    let pixel_data_offset = read_uint32_le(buffer, 10);
    let dib_header_size = read_uint32_le(buffer, 14);
    if declared_file_size != 0 && declared_file_size < 26 {
        return false;
    }
    if pixel_data_offset < 14 + dib_header_size {
        return false;
    }
    if declared_file_size != 0 && pixel_data_offset >= declared_file_size {
        return false;
    }

    let (color_planes, bits_per_pixel) = match dib_header_size {
        12 => (read_uint16_le(buffer, 22), read_uint16_le(buffer, 24)),
        40..=124 => {
            if buffer.len() < 30 {
                return false;
            }
            (read_uint16_le(buffer, 26), read_uint16_le(buffer, 28))
        }
        _ => return false,
    };
    color_planes == 1 && matches!(bits_per_pixel, 1 | 4 | 8 | 16 | 24 | 32)
}

/// A little-endian 16-bit field, counting a byte past the end as zero as the original's `?? 0` does.
fn read_uint16_le(buffer: &[u8], offset: usize) -> u16 {
    u16::from(buffer.get(offset).copied().unwrap_or(0))
        + (u16::from(buffer.get(offset + 1).copied().unwrap_or(0)) << 8)
}

/// A big-endian 32-bit field.
fn read_uint32_be(buffer: &[u8], offset: usize) -> u32 {
    u32::from(buffer.get(offset).copied().unwrap_or(0)) * 0x0100_0000
        + (u32::from(buffer.get(offset + 1).copied().unwrap_or(0)) << 16)
        + (u32::from(buffer.get(offset + 2).copied().unwrap_or(0)) << 8)
        + u32::from(buffer.get(offset + 3).copied().unwrap_or(0))
}

/// A little-endian 32-bit field.
fn read_uint32_le(buffer: &[u8], offset: usize) -> u32 {
    u32::from(buffer.get(offset).copied().unwrap_or(0))
        + (u32::from(buffer.get(offset + 1).copied().unwrap_or(0)) << 8)
        + (u32::from(buffer.get(offset + 2).copied().unwrap_or(0)) << 16)
        + u32::from(buffer.get(offset + 3).copied().unwrap_or(0)) * 0x0100_0000
}

/// Whether `buffer` starts with `bytes`.
fn starts_with(buffer: &[u8], bytes: &[u8]) -> bool {
    buffer.len() >= bytes.len() && buffer[..bytes.len()] == *bytes
}

/// Whether `buffer` holds `text` at `offset`, byte for byte.
fn starts_with_ascii(buffer: &[u8], offset: usize, text: &str) -> bool {
    let end = offset + text.len();
    buffer.len() >= end && &buffer[offset..end] == text.as_bytes()
}

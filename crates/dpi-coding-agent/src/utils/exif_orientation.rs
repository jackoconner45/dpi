// The EXIF orientation a JPEG or WebP declares, and the transform that applies it, ported from
// `utils/exif-orientation.ts`.
//
// The original parses the orientation tag out of the file's own bytes: it walks the JPEG marker
// list to an APP1 segment carrying `Exif\0\0`, or the WebP RIFF chunk list to an `EXIF` chunk, and
// then walks that TIFF header's first IFD in either byte order. It does not use an EXIF library, and
// this port does not either: the module is defined by what it does with a truncated or malformed
// buffer, and a library would answer differently on exactly those inputs.
//
// The eight transforms are the original's: 2/3/4 mirror in place, 5/6/7/8 rotate with one of two
// index maps and 5/7 also mirror the rotated image. The rotation and both mirrors are pure
// arithmetic on RGBA bytes, so the oracle compares their output pixel for pixel.

use crate::utils::photon::{self, PhotonImage};

/// `getExifOrientation`: the orientation tag (1 to 8) the bytes declare, or 1 when there is no
/// readable EXIF orientation.
///
/// Public where the original's is module-private, because an integration test is a separate crate
/// and cannot see a private item. The oracle pins the same decision through
/// [`apply_exif_orientation`], whose recorded operation sequence identifies the number.
#[must_use]
pub fn get_exif_orientation(bytes: &[u8]) -> u8 {
    // The original uses `-1` for "no TIFF header found"; an `Option` is the same answer without a
    // sentinel that a caller could mistake for an offset.
    let tiff_start = if bytes.len() >= 2 && bytes[0] == 0xff && bytes[1] == 0xd8 {
        find_jpeg_tiff_offset(bytes)
    } else if bytes.len() >= 12
        && bytes[0] == 0x52
        && bytes[1] == 0x49
        && bytes[2] == 0x46
        && bytes[3] == 0x46
        && bytes[8] == 0x57
        && bytes[9] == 0x45
        && bytes[10] == 0x42
        && bytes[11] == 0x50
    {
        find_webp_tiff_offset(bytes)
    } else {
        None
    };
    match tiff_start {
        Some(tiff_start) => read_orientation_from_tiff(bytes, tiff_start),
        None => 1,
    }
}

/// Applies the declared orientation to `image`, returning the image to use.
///
/// The original mutates the image for 2, 3 and 4 and returns a new one for 5 to 8, leaving the
/// caller to free the old object; ownership makes that automatic here. `original_bytes` is the file
/// the image was decoded from, which is where the tag is read.
#[must_use]
pub fn apply_exif_orientation(image: PhotonImage, original_bytes: &[u8]) -> PhotonImage {
    match get_exif_orientation(original_bytes) {
        1 => image,
        2 => {
            let mut flipped = image;
            photon::flip_h(&mut flipped);
            flipped
        }
        3 => {
            let mut flipped = image;
            photon::flip_h(&mut flipped);
            photon::flip_v(&mut flipped);
            flipped
        }
        4 => {
            let mut flipped = image;
            photon::flip_v(&mut flipped);
            flipped
        }
        5 => {
            let mut rotated =
                rotate90(&image, |x, y, _width, height| x * height + (height - 1 - y));
            photon::flip_h(&mut rotated);
            rotated
        }
        6 => rotate90(&image, |x, y, _width, height| x * height + (height - 1 - y)),
        7 => {
            let mut rotated = rotate90(&image, |x, y, width, height| (width - 1 - x) * height + y);
            photon::flip_h(&mut rotated);
            rotated
        }
        8 => rotate90(&image, |x, y, width, height| (width - 1 - x) * height + y),
        _ => image,
    }
}

/// `rotate90`: copies every pixel to the index `destination_index` names and swaps the axes.
///
/// The destination holds the same number of bytes as the source, so a rotated image is `height`
/// wide and `width` tall.
fn rotate90(
    image: &PhotonImage,
    destination_index: impl Fn(usize, usize, usize, usize) -> usize,
) -> PhotonImage {
    let width = image.width() as usize;
    let height = image.height() as usize;
    let source = image.raw_pixels();
    let mut destination = vec![0u8; source.len()];
    for y in 0..height {
        for x in 0..width {
            let from = (y * width + x) * 4;
            let to = destination_index(x, y, width, height) * 4;
            destination[to..to + 4].copy_from_slice(&source[from..from + 4]);
        }
    }
    PhotonImage::new(destination, image.height(), image.width())
}

/// `readOrientationFromTiff`: the orientation tag of the first IFD, or 1.
///
/// Every read is a JS `Uint8Array` index, where an out-of-range position yields `undefined` and the
/// bit operations then treat it as zero; [`byte_at`] does the same, so a truncated or nonsensical
/// header runs into zeros and the tag is not found, exactly as in the original.
fn read_orientation_from_tiff(bytes: &[u8], tiff_start: usize) -> u8 {
    let tiff_start = tiff_start as i64;
    if tiff_start + 8 > bytes.len() as i64 {
        return 1;
    }
    let little_endian =
        ((byte_at(bytes, tiff_start) << 8) | byte_at(bytes, tiff_start + 1)) == 0x4949;

    let ifd_start = tiff_start + read32(bytes, tiff_start + 4, little_endian);
    if ifd_start + 2 > bytes.len() as i64 {
        return 1;
    }

    let entry_count = read16(bytes, ifd_start, little_endian);
    for index in 0..entry_count {
        let entry = ifd_start + 2 + i64::from(index) * 12;
        if entry + 12 > bytes.len() as i64 {
            return 1;
        }
        if read16(bytes, entry, little_endian) == 0x0112 {
            let value = read16(bytes, entry + 8, little_endian);
            return if (1..=8).contains(&value) {
                value as u8
            } else {
                1
            };
        }
    }
    1
}

/// `findJpegTiffOffset`: the offset of the TIFF header inside an APP1 `Exif` segment, or `None`.
fn find_jpeg_tiff_offset(bytes: &[u8]) -> Option<usize> {
    let length = bytes.len() as i64;
    let mut offset: i64 = 2;
    while offset < length - 1 {
        if byte_at(bytes, offset) != 0xff {
            return None;
        }
        let marker = byte_at(bytes, offset + 1);
        // A marker may be preceded by any number of `0xFF` fill bytes.
        if marker == 0xff {
            offset += 1;
            continue;
        }
        if marker == 0xe1 {
            if offset + 4 >= length {
                return None;
            }
            let segment_start = offset + 4;
            if segment_start + 6 > length {
                return None;
            }
            // An APP1 segment may hold XMP instead; only one whose payload starts with `Exif\0\0`
            // carries a TIFF header, and the search continues past the others.
            if has_exif_header(bytes, segment_start) {
                return Some((segment_start + 6) as usize);
            }
        }
        if offset + 4 > length {
            return None;
        }
        let segment_length = (byte_at(bytes, offset + 2) << 8) | byte_at(bytes, offset + 3);
        offset += 2 + i64::from(segment_length);
    }
    None
}

/// `findWebpTiffOffset`: the offset of the TIFF header inside the `EXIF` RIFF chunk, or `None`.
///
/// The original reads the chunk size as a signed 32-bit JS number, so a size with the top bit set
/// makes its `offset = dataStart + chunkSize + chunkSize % 2` step land back on the same chunk and
/// spin forever. This reads the size as unsigned, which walks past such a chunk and ends the walk
/// with `None`; a hang is not a behaviour worth reproducing, and no encoder emits that size.
fn find_webp_tiff_offset(bytes: &[u8]) -> Option<usize> {
    // A RIFF chunk id is four bytes in file order, read here as one number so the comparison reads
    // as the `chunkId === "EXIF"` it ports.
    const EXIF_CHUNK_ID: u32 = u32::from_be_bytes(*b"EXIF");
    let length = bytes.len() as i64;
    let mut offset: i64 = 12;
    while offset + 8 <= length {
        let chunk_id = (byte_at(bytes, offset) << 24)
            | (byte_at(bytes, offset + 1) << 16)
            | (byte_at(bytes, offset + 2) << 8)
            | byte_at(bytes, offset + 3);
        let chunk_size = i64::from(
            byte_at(bytes, offset + 4)
                | (byte_at(bytes, offset + 5) << 8)
                | (byte_at(bytes, offset + 6) << 16)
                | (byte_at(bytes, offset + 7) << 24),
        );
        let data_start = offset + 8;

        if chunk_id == EXIF_CHUNK_ID {
            if data_start + chunk_size > length {
                return None;
            }
            // Some writers prefix the TIFF header with `Exif\0\0` inside the chunk.
            let tiff_start = if chunk_size >= 6 && has_exif_header(bytes, data_start) {
                data_start + 6
            } else {
                data_start
            };
            return Some(tiff_start as usize);
        }

        // RIFF chunks are padded to an even size.
        offset = data_start + chunk_size + chunk_size % 2;
    }
    None
}

/// `hasExifHeader`: whether `offset` starts the `Exif\0\0` payload marker.
fn has_exif_header(bytes: &[u8], offset: i64) -> bool {
    byte_at(bytes, offset) == 0x45
        && byte_at(bytes, offset + 1) == 0x78
        && byte_at(bytes, offset + 2) == 0x69
        && byte_at(bytes, offset + 3) == 0x66
        && byte_at(bytes, offset + 4) == 0x00
        && byte_at(bytes, offset + 5) == 0x00
}

/// One byte, or zero when the position is outside the buffer: a JS `Uint8Array` index yields
/// `undefined` there and `undefined << 8` is zero.
fn byte_at(bytes: &[u8], position: i64) -> u32 {
    usize::try_from(position)
        .ok()
        .and_then(|index| bytes.get(index))
        .map_or(0, |byte| u32::from(*byte))
}

/// `read16`: two bytes in the header's byte order.
fn read16(bytes: &[u8], position: i64, little_endian: bool) -> u32 {
    if little_endian {
        byte_at(bytes, position) | (byte_at(bytes, position + 1) << 8)
    } else {
        (byte_at(bytes, position) << 8) | byte_at(bytes, position + 1)
    }
}

/// `read32`: four bytes in the header's byte order.
///
/// The little-endian form in the original is built with `|`, so it is a *signed* 32-bit number and a
/// top bit set makes it negative; the big-endian form ends with `>>> 0` and is unsigned. Both matter
/// only as an IFD offset, where a negative value points before the buffer and every later read is
/// zero, so the walk finds no tag.
fn read32(bytes: &[u8], position: i64, little_endian: bool) -> i64 {
    if little_endian {
        i64::from(
            byte_at(bytes, position) as i32
                | (byte_at(bytes, position + 1) as i32) << 8
                | (byte_at(bytes, position + 2) as i32) << 16
                | (byte_at(bytes, position + 3) as i32) << 24,
        )
    } else {
        i64::from(
            (byte_at(bytes, position) << 24)
                | (byte_at(bytes, position + 1) << 16)
                | (byte_at(bytes, position + 2) << 8)
                | byte_at(bytes, position + 3),
        )
    }
}

// The small ZIP archive a bug report is shared as.
//
// `utils/zip.ts` writes an archive from scratch rather than through a library, and the layout is
// what matters: a local header and a central-directory entry per file, then the end record. This is
// the same writer, byte for byte, including the UTF-8 name flag and the DOS timestamp fields.
//
// ## Deviations, and why
//
//   * **Compression is a stored-block DEFLATE stream.** The original calls `zlib.deflateRawSync`,
//     which this crate cannot reach (no compression crate is in its dependency set) and whose output
//     is not reproducible in any case: it depends on the zlib version's LZ77 and Huffman decisions.
//     Entries therefore keep method 8 and carry a valid DEFLATE stream made of stored blocks, so
//     every unzip tool reads the archive and gets the same bytes back; only the archive's size
//     differs. Writing method 0 (uncompressed) instead would change the method field, which is a
//     larger lie than a bigger file.
//   * **The DOS timestamp is UTC.** The original reads `new Date()`'s local fields. The crate has no
//     timezone database (and `timings` already puts the clock in the caller's hands), so
//     [`DosDateTime::utc`] converts the supplied instant as UTC. Both stamps are 1980-based, so the
//     only observable difference is which local hour a file appears to carry.
//   * **Writing is synchronous.** The original returns `fs/promises.writeFile`'s promise; tokio's
//     `fs` feature is not in this crate's dependency set, so the call is a blocking
//     [`std::fs::write`]. An archive is a few hundred kilobytes, written once, off no hot path.

use std::path::Path;

/// One file in the archive.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ZipEntry {
    /// The entry name, as a path inside the archive.
    pub name: String,
    /// The entry's bytes.
    pub data: ZipEntryData,
}

/// An entry's bytes: text is written as its UTF-8 encoding.
///
/// The original's `string | Uint8Array` is a union for the same reason: a bug report holds both JSON
/// text and a session's raw bytes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ZipEntryData {
    /// Text, encoded as UTF-8.
    Text(String),
    /// Bytes, written as they are.
    Bytes(Vec<u8>),
}

impl ZipEntryData {
    /// The bytes the entry stores.
    #[must_use]
    pub fn bytes(&self) -> &[u8] {
        match self {
            ZipEntryData::Text(text) => text.as_bytes(),
            ZipEntryData::Bytes(bytes) => bytes,
        }
    }
}

impl ZipEntry {
    /// A text entry.
    #[must_use]
    pub fn text(name: impl Into<String>, text: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            data: ZipEntryData::Text(text.into()),
        }
    }

    /// A binary entry.
    #[must_use]
    pub fn bytes(name: impl Into<String>, bytes: Vec<u8>) -> Self {
        Self {
            name: name.into(),
            data: ZipEntryData::Bytes(bytes),
        }
    }
}

/// A file's modification stamp in the MS-DOS form a ZIP header carries.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DosDateTime {
    /// The time field: hours, minutes and half-seconds.
    pub time: u16,
    /// The date field: year since 1980, month and day.
    pub day: u16,
}

impl DosDateTime {
    /// The stamp for a whole number of seconds since the Unix epoch, in UTC.
    ///
    /// Dates before 1980 clamp to 1980, as the original's `Math.max(1980, ...)` does: the DOS date
    /// field has no representation for them.
    #[must_use]
    pub fn utc(unix_seconds: i64) -> Self {
        let days = unix_seconds.div_euclid(86_400);
        let seconds_of_day = unix_seconds.rem_euclid(86_400);
        let (year, month, day) = civil_from_days(days);
        let hours = seconds_of_day / 3600;
        let minutes = (seconds_of_day % 3600) / 60;
        let seconds = seconds_of_day % 60;
        Self {
            time: ((hours << 11) | (minutes << 5) | (seconds >> 1)) as u16,
            day: (((year.max(1980) - 1980) as u16) << 9) | ((month as u16) << 5) | day as u16,
        }
    }
}

/// The year, month and day of a count of days since 1970-01-01 (Howard Hinnant's civil algorithm).
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let shifted = days + 719_468;
    let era = shifted.div_euclid(146_097);
    let day_of_era = shifted.rem_euclid(146_097) as u64;
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let year = year_of_era as i64 + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_index = (5 * day_of_year + 2) / 153;
    let day = (day_of_year - (153 * month_index + 2) / 5 + 1) as u32;
    let month = if month_index < 10 {
        month_index + 3
    } else {
        month_index - 9
    } as u32;
    (if month <= 2 { year + 1 } else { year }, month, day)
}

/// Writes an archive and returns its bytes.
#[must_use]
pub fn create_zip_archive(entries: &[ZipEntry], modified: DosDateTime) -> Vec<u8> {
    let mut files: Vec<u8> = Vec::new();
    let mut directory: Vec<u8> = Vec::new();
    let mut offset = 0u32;

    for entry in entries {
        let name = entry.name.as_bytes();
        let data = entry.data.bytes();
        let compressed = deflate_stored(data);
        let checksum = crc32(data);

        let mut local = Vec::with_capacity(30);
        push_u32(&mut local, 0x0403_4b50);
        push_u16(&mut local, 20);
        push_u16(&mut local, 0x0800);
        push_u16(&mut local, 8);
        push_u16(&mut local, modified.time);
        push_u16(&mut local, modified.day);
        push_u32(&mut local, checksum);
        push_u32(&mut local, len_u32(compressed.len()));
        push_u32(&mut local, len_u32(data.len()));
        push_u16(&mut local, len_u16(name.len()));
        // No extra field.
        push_u16(&mut local, 0);

        let mut central = Vec::with_capacity(46);
        push_u32(&mut central, 0x0201_4b50);
        push_u16(&mut central, 20);
        push_u16(&mut central, 20);
        push_u16(&mut central, 0x0800);
        push_u16(&mut central, 8);
        push_u16(&mut central, modified.time);
        push_u16(&mut central, modified.day);
        push_u32(&mut central, checksum);
        push_u32(&mut central, len_u32(compressed.len()));
        push_u32(&mut central, len_u32(data.len()));
        push_u16(&mut central, len_u16(name.len()));
        // Extra length, comment length, disk number, internal and external attributes are all zero,
        // which the padding supplies; the local header's offset comes last.
        central.resize(42, 0);
        push_u32(&mut central, offset);

        files.extend_from_slice(&local);
        files.extend_from_slice(name);
        files.extend_from_slice(&compressed);
        directory.extend_from_slice(&central);
        directory.extend_from_slice(name);
        offset += len_u32(local.len() + name.len() + compressed.len());
    }

    let mut end = Vec::with_capacity(22);
    push_u32(&mut end, 0x0605_4b50);
    push_u16(&mut end, 0);
    push_u16(&mut end, 0);
    push_u16(&mut end, len_u16(entries.len()));
    push_u16(&mut end, len_u16(entries.len()));
    push_u32(&mut end, len_u32(directory.len()));
    push_u32(&mut end, offset);
    push_u16(&mut end, 0);

    let mut archive = files;
    archive.extend_from_slice(&directory);
    archive.extend_from_slice(&end);
    archive
}

/// Writes an archive to a file.
///
/// # Errors
///
/// Any failure to create or write the file.
pub fn write_zip_archive(
    path: &Path,
    entries: &[ZipEntry],
    modified: DosDateTime,
) -> std::io::Result<()> {
    std::fs::write(path, create_zip_archive(entries, modified))
}

/// A raw DEFLATE stream of stored blocks: valid, uncompressed, and independent of any zlib version.
///
/// Each block is a one-byte header (final flag and block type 00), the 16-bit length, its complement,
/// and the bytes. A stream over 65535 bytes needs several blocks, the last one marked final.
fn deflate_stored(data: &[u8]) -> Vec<u8> {
    if data.is_empty() {
        return vec![0x01, 0x00, 0x00, 0xff, 0xff];
    }
    let mut out = Vec::with_capacity(data.len() + (data.len() / 65_535 + 1) * 5);
    let mut chunks = data.chunks(65_535).peekable();
    while let Some(chunk) = chunks.next() {
        out.push(if chunks.peek().is_none() { 0x01 } else { 0x00 });
        let length = chunk.len() as u16;
        out.extend_from_slice(&length.to_le_bytes());
        out.extend_from_slice(&(!length).to_le_bytes());
        out.extend_from_slice(chunk);
    }
    out
}

/// The CRC-32 a ZIP entry carries, over the uncompressed bytes.
#[must_use]
pub fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xffff_ffffu32;
    for byte in data {
        let index = ((crc ^ u32::from(*byte)) & 0xff) as usize;
        crc = (crc >> 8) ^ CRC32_TABLE[index];
    }
    !crc
}

/// The CRC-32 table for the reflected polynomial `0xedb88320`, built at compile time.
const CRC32_TABLE: [u32; 256] = {
    let mut table = [0u32; 256];
    let mut index = 0usize;
    while index < 256 {
        let mut crc = index as u32;
        let mut bit = 0;
        while bit < 8 {
            crc = if crc & 1 == 1 {
                (crc >> 1) ^ 0xedb8_8320
            } else {
                crc >> 1
            };
            bit += 1;
        }
        table[index] = crc;
        index += 1;
    }
    table
};

/// A 16-bit little-endian field.
fn push_u16(out: &mut Vec<u8>, value: u16) {
    out.extend_from_slice(&value.to_le_bytes());
}

/// A 32-bit little-endian field.
fn push_u32(out: &mut Vec<u8>, value: u32) {
    out.extend_from_slice(&value.to_le_bytes());
}

/// A length as the 32-bit field the header holds.
///
/// The original's `Buffer.writeUInt32LE` throws above 4 GiB; saturating is the same refusal without a
/// panic the caller cannot act on, and a bug report is far below the limit.
fn len_u32(value: usize) -> u32 {
    u32::try_from(value).unwrap_or(u32::MAX)
}

/// A length as the 16-bit field the header holds, for names and entry counts.
fn len_u16(value: usize) -> u16 {
    u16::try_from(value).unwrap_or(u16::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc32_matches_the_standard_check_value() {
        assert_eq!(crc32(b"123456789"), 0xcbf4_3926);
        assert_eq!(crc32(b""), 0);
    }

    #[test]
    fn stored_deflate_is_a_single_final_block_for_short_input() {
        let stream = deflate_stored(b"abc");
        assert_eq!(stream, vec![0x01, 3, 0, 0xfc, 0xff, b'a', b'b', b'c']);
    }

    #[test]
    fn a_long_entry_uses_several_blocks() {
        const TOTAL: usize = 70_000;
        const FIRST_BLOCK: usize = 65_535;
        let data = vec![7u8; TOTAL];
        let stream = deflate_stored(&data);
        // Two blocks: the largest DEFLATE block, then the remainder, the last one final.
        assert_eq!(stream[0], 0x00);
        assert_eq!(&stream[1..3], &(FIRST_BLOCK as u16).to_le_bytes());
        // The second header starts right after the first block's payload.
        let second = 5 + FIRST_BLOCK;
        assert_eq!(stream[second], 0x01);
        assert_eq!(
            &stream[second + 1..second + 3],
            &((TOTAL - FIRST_BLOCK) as u16).to_le_bytes()
        );
        assert_eq!(stream.len(), TOTAL + 10);
    }

    #[test]
    fn the_dos_stamp_uses_the_1980_base() {
        // 2026-11-27T10:30:42Z.
        let stamp = DosDateTime::utc(1_795_775_442);
        let day = stamp.day;
        assert_eq!(day >> 9, 2026 - 1980);
        assert_eq!((day >> 5) & 0xf, 11);
        assert_eq!(day & 0x1f, 27);
        let time = stamp.time;
        assert_eq!(time >> 11, 10);
        assert_eq!((time >> 5) & 0x3f, 30);
        assert_eq!((time & 0x1f) * 2, 42);
    }

    /// A minimal reader for the archive this module writes, used to check it parses back.
    struct Entry {
        name: String,
        data: Vec<u8>,
        checksum: u32,
    }

    fn read_archive(bytes: &[u8]) -> Vec<Entry> {
        let mut entries = Vec::new();
        let mut cursor = 0usize;
        loop {
            let signature = u32::from_le_bytes(bytes[cursor..cursor + 4].try_into().unwrap());
            if signature != 0x0403_4b50 {
                break;
            }
            let checksum = u32::from_le_bytes(bytes[cursor + 14..cursor + 18].try_into().unwrap());
            let compressed_len =
                u32::from_le_bytes(bytes[cursor + 18..cursor + 22].try_into().unwrap()) as usize;
            let name_len =
                u16::from_le_bytes(bytes[cursor + 26..cursor + 28].try_into().unwrap()) as usize;
            let name = String::from_utf8(bytes[cursor + 30..cursor + 30 + name_len].to_vec())
                .expect("a UTF-8 name");
            let data_start = cursor + 30 + name_len;
            // The stored-block stream: header byte, length, complement, bytes.
            assert_eq!(bytes[data_start], 0x01);
            let stored_len =
                u16::from_le_bytes(bytes[data_start + 1..data_start + 3].try_into().unwrap())
                    as usize;
            let data = bytes[data_start + 5..data_start + 5 + stored_len].to_vec();
            assert_eq!(compressed_len, stored_len + 5);
            entries.push(Entry {
                name,
                data,
                checksum,
            });
            cursor = data_start + compressed_len;
        }
        entries
    }

    #[test]
    fn an_archive_round_trips_entries_and_checksums() {
        let entries = vec![
            ZipEntry::text("report.json", "{\n  \"version\": \"1\"\n}\n"),
            ZipEntry::bytes("session.jsonl", b"{\"type\":\"message\"}\n".to_vec()),
        ];
        let archive = create_zip_archive(&entries, DosDateTime::utc(1_796_000_000));
        let read = read_archive(&archive);
        assert_eq!(read.len(), 2);
        for (entry, original) in read.iter().zip(&entries) {
            assert_eq!(entry.name, original.name);
            assert_eq!(entry.data, original.data.bytes());
            assert_eq!(entry.checksum, crc32(original.data.bytes()));
        }
        // The end record is the last 22 bytes and counts both entries.
        let end = &archive[archive.len() - 22..];
        assert_eq!(&end[..4], &0x0605_4b50u32.to_le_bytes());
        assert_eq!(u16::from_le_bytes(end[8..10].try_into().unwrap()), 2);
    }
}

// The `application/vnd.amazon.eventstream` framing a ConverseStream reply arrives in.
//
// The original never sees this layer: `@aws-sdk/client-bedrock-runtime` decodes it, and the adapter
// loops over the SDK's decoded items. A Rust port has no SDK, so the codec is part of the port, and
// it is reproduced from `@smithy/core/event-streams` - the module the SDK actually runs - rather than
// from the AWS prose: the same prelude, the same header encodings, the same two CRC-32 checks with
// the same error text, and the same rule for reassembling a frame that a socket split.
//
// The checksum is the GZIP polynomial (CRC-32, reflected `0xedb88320`), which is what
// `@smithy/core/checksum`'s `Crc32` and the AWS event-stream specification both use - not the
// Castagnoli polynomial, despite what the workspace manifest's comment says. `crc32fast` computes
// exactly this, and its `Hasher` continues across the prelude and the body, which is how the SDK
// produces the second checksum.
//
// One frame:
//
// ```text
// total length   u32          big endian, whole frame including both checksums
// headers length u32
// prelude CRC    u32          CRC-32 of the first 8 bytes
// headers                    1-byte name length, name, 1-byte value tag, value
// body
// message CRC    u32          CRC-32 of everything before it except the prelude CRC
// ```
//
// The reassembly rule is the part a naive decoder gets wrong: the 4-byte length itself can be split,
// so the decoder buffers bytes and only commits once a whole frame is present. A chunk stream that
// ends mid-frame is an error, not a short read.

use dpi_ai_core::json::JsonValue;

/// The checksum of the two prelude lengths.
const PRELUDE_LENGTH: usize = 8;

/// A trailing checksum's width.
const CHECKSUM_LENGTH: usize = 4;

/// The smallest legal frame: both lengths, the prelude checksum, no headers, no body, the message
/// checksum.
const MINIMUM_MESSAGE_LENGTH: usize = PRELUDE_LENGTH + 2 * CHECKSUM_LENGTH;

/// One frame header's value, typed by the tag byte the frame carries.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HeaderValue {
    /// Tag 0 and 1.
    Bool(bool),
    /// Tag 2.
    Byte(i8),
    /// Tag 3.
    Short(i16),
    /// Tag 4.
    Integer(i32),
    /// Tag 5.
    Long(i64),
    /// Tag 6.
    Bytes(Vec<u8>),
    /// Tag 7.
    Text(String),
    /// Tag 8, milliseconds since the epoch.
    Timestamp(i64),
    /// Tag 9.
    Uuid([u8; 16]),
}

impl HeaderValue {
    /// The text of a string header, or `None` when it is another type.
    #[must_use]
    pub fn as_text(&self) -> Option<&str> {
        match self {
            Self::Text(text) => Some(text),
            _ => None,
        }
    }

    /// The bytes of a blob header, or `None` when it is another type.
    #[must_use]
    pub fn as_bytes(&self) -> Option<&[u8]> {
        match self {
            Self::Bytes(bytes) => Some(bytes),
            _ => None,
        }
    }

    /// An integer header as an `i64`, or `None` when it is another type.
    #[must_use]
    pub fn as_integer(&self) -> Option<i64> {
        match self {
            Self::Byte(value) => Some(i64::from(*value)),
            Self::Short(value) => Some(i64::from(*value)),
            Self::Integer(value) => Some(i64::from(*value)),
            Self::Long(value) | Self::Timestamp(value) => Some(*value),
            _ => None,
        }
    }
}

/// One decoded frame: its headers in wire order and its body.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Frame {
    /// Header name and value, in the order the frame carried them.
    pub headers: Vec<(String, HeaderValue)>,
    /// The body bytes, which a ConverseStream frame holds JSON in.
    pub body: Vec<u8>,
}

impl Frame {
    /// One header value by name.
    #[must_use]
    pub fn header(&self, name: &str) -> Option<&HeaderValue> {
        self.headers
            .iter()
            .find(|(candidate, _)| candidate == name)
            .map(|(_, value)| value)
    }

    /// A string header by name.
    #[must_use]
    pub fn text(&self, name: &str) -> Option<&str> {
        self.header(name).and_then(HeaderValue::as_text)
    }

    /// The body parsed as JSON, which is what every ConverseStream frame carries.
    ///
    /// The decode is the caller's trust boundary: a frame's body is wire input, so a parse failure is
    /// reported rather than assumed away.
    pub fn json(&self) -> Result<JsonValue, String> {
        let text = std::str::from_utf8(&self.body)
            .map_err(|error| format!("event body is not UTF-8: {error}"))?;
        JsonValue::parse(text).map_err(|error| format!("event body is not JSON: {error}"))
    }
}

/// Why a frame could not be decoded: the codec's own failures, with its own text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FrameError {
    /// The stream ended while a frame was still missing bytes.
    Truncated,
    /// A frame shorter than the two lengths and two checksums.
    TooShort,
    /// The length in the prelude disagrees with the bytes the frame occupies.
    LengthMismatch,
    /// The prelude checksum, and the one the bytes produce.
    PreludeChecksum {
        /// What the frame said.
        expected: u32,
        /// What the bytes produce.
        calculated: u32,
    },
    /// The message checksum, and the one the bytes produce.
    MessageChecksum {
        /// What the frame said.
        expected: u32,
        /// What the bytes produce.
        calculated: u32,
    },
    /// A header value tag that is not one of the ten.
    UnrecognizedHeaderType(u8),
    /// A header name or value that is not UTF-8.
    BadHeaderText,
}

impl std::fmt::Display for FrameError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Truncated => formatter.write_str("Truncated event message received."),
            Self::TooShort => formatter.write_str(
                "Provided message too short to accommodate event stream message overhead",
            ),
            Self::LengthMismatch => formatter
                .write_str("Reported message length does not match received message length"),
            Self::PreludeChecksum {
                expected,
                calculated,
            } => write!(
                formatter,
                "The prelude checksum specified in the message ({expected}) does not match the calculated CRC32 checksum ({calculated})"
            ),
            Self::MessageChecksum {
                expected,
                calculated,
            } => write!(
                formatter,
                "The message checksum ({calculated}) did not match the expected value of {expected}"
            ),
            Self::UnrecognizedHeaderType(tag) => {
                write!(formatter, "Unrecognized header type tag: {tag}")
            }
            Self::BadHeaderText => formatter.write_str("event frame header is not UTF-8"),
        }
    }
}

impl std::error::Error for FrameError {}

/// The reassembling decoder: bytes in, whole frames out.
///
/// A socket hands over whatever arrived, so a frame arrives in pieces and one chunk can hold several
/// frames. The buffer keeps the tail that is not yet a whole frame, and [`Self::finish`] is what
/// turns a leftover tail into the codec's `Truncated event message received.`.
#[derive(Clone, Debug, Default)]
pub struct EventStreamDecoder {
    buffer: Vec<u8>,
}

impl EventStreamDecoder {
    /// An empty decoder.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds the bytes of one chunk.
    pub fn push(&mut self, chunk: &[u8]) {
        self.buffer.extend_from_slice(chunk);
    }

    /// The next complete frame, `None` when the buffer holds only a partial one.
    pub fn next_frame(&mut self) -> Result<Option<Frame>, FrameError> {
        // The total length is the first four bytes; until they are here there is nothing to size.
        let Some(length_bytes) = self.buffer.get(..4) else {
            return Ok(None);
        };
        let total = u32::from_be_bytes([
            length_bytes[0],
            length_bytes[1],
            length_bytes[2],
            length_bytes[3],
        ]) as usize;
        if self.buffer.len() < total {
            return Ok(None);
        }
        // A frame that fails to decode ends the stream, so the bytes are dropped rather than retried:
        // the SDK's chunked reader throws out of its iterator for the same reason.
        let frame = match decode_frame(&self.buffer[..total]) {
            Ok(frame) => frame,
            Err(error) => {
                self.buffer.clear();
                return Err(error);
            }
        };
        self.buffer.drain(..total);
        Ok(Some(frame))
    }

    /// Ends the stream, reporting a frame that never completed.
    pub fn finish(&self) -> Result<(), FrameError> {
        if self.buffer.is_empty() {
            Ok(())
        } else {
            Err(FrameError::Truncated)
        }
    }
}

/// `splitMessage`: lengths, both checksums, then headers and body.
fn decode_frame(bytes: &[u8]) -> Result<Frame, FrameError> {
    if bytes.len() < MINIMUM_MESSAGE_LENGTH {
        return Err(FrameError::TooShort);
    }
    let total = read_u32(bytes, 0);
    if total as usize != bytes.len() {
        return Err(FrameError::LengthMismatch);
    }
    let headers_length = read_u32(bytes, 4) as usize;
    let expected_prelude = read_u32(bytes, 8);
    let expected_message = read_u32(bytes, bytes.len() - CHECKSUM_LENGTH);

    // The message checksum resumes from the prelude checksum's state, so one hasher covers both
    // ranges: two independent CRCs would agree with the SDK on the prelude and disagree on the body.
    let mut hasher = crc32fast::Hasher::new();
    hasher.update(&bytes[..PRELUDE_LENGTH]);
    let prelude_crc = hasher.clone().finalize();
    if prelude_crc != expected_prelude {
        return Err(FrameError::PreludeChecksum {
            expected: expected_prelude,
            calculated: prelude_crc,
        });
    }
    hasher.update(&bytes[PRELUDE_LENGTH..bytes.len() - CHECKSUM_LENGTH]);
    let message_crc = hasher.finalize();
    if message_crc != expected_message {
        return Err(FrameError::MessageChecksum {
            expected: expected_message,
            calculated: message_crc,
        });
    }

    let headers_start = PRELUDE_LENGTH + CHECKSUM_LENGTH;
    let headers_end = headers_start + headers_length;
    if headers_end > bytes.len() - CHECKSUM_LENGTH {
        return Err(FrameError::LengthMismatch);
    }
    Ok(Frame {
        headers: decode_headers(&bytes[headers_start..headers_end])?,
        body: bytes[headers_end..bytes.len() - CHECKSUM_LENGTH].to_vec(),
    })
}

/// `HeaderMarshaller.parse`: name length, name, tag, value.
fn decode_headers(bytes: &[u8]) -> Result<Vec<(String, HeaderValue)>, FrameError> {
    let mut cursor = Cursor { bytes, position: 0 };
    let mut headers = Vec::new();
    while cursor.position < bytes.len() {
        let name_length = usize::from(cursor.byte()?);
        let name = cursor.take(name_length)?;
        let name = std::str::from_utf8(name)
            .map_err(|_| FrameError::BadHeaderText)?
            .to_string();
        let tag = cursor.byte()?;
        let value = decode_header_value(tag, &mut cursor)?;
        headers.push((name, value));
    }
    Ok(headers)
}

/// A bounds-checked reader, because a frame is wire input and a truncated header must be an error
/// rather than a panic.
struct Cursor<'a> {
    bytes: &'a [u8],
    position: usize,
}

impl<'a> Cursor<'a> {
    fn byte(&mut self) -> Result<u8, FrameError> {
        let byte = *self
            .bytes
            .get(self.position)
            .ok_or(FrameError::BadHeaderText)?;
        self.position += 1;
        Ok(byte)
    }

    fn take(&mut self, length: usize) -> Result<&'a [u8], FrameError> {
        let slice = self
            .bytes
            .get(self.position..self.position + length)
            .ok_or(FrameError::BadHeaderText)?;
        self.position += length;
        Ok(slice)
    }

    fn u16(&mut self) -> Result<u16, FrameError> {
        let bytes = self.take(2)?;
        Ok(u16::from_be_bytes([bytes[0], bytes[1]]))
    }
}

/// One header value, by its tag byte.
fn decode_header_value(tag: u8, cursor: &mut Cursor<'_>) -> Result<HeaderValue, FrameError> {
    Ok(match tag {
        0 => HeaderValue::Bool(true),
        1 => HeaderValue::Bool(false),
        2 => HeaderValue::Byte(cursor.byte()? as i8),
        3 => HeaderValue::Short(cursor.u16()? as i16),
        4 => {
            let bytes = cursor.take(4)?;
            HeaderValue::Integer(i32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
        }
        5 => {
            let bytes = cursor.take(8)?;
            let mut value = [0u8; 8];
            value.copy_from_slice(bytes);
            HeaderValue::Long(i64::from_be_bytes(value))
        }
        6 => {
            let length = usize::from(cursor.u16()?);
            let bytes = cursor.take(length)?;
            HeaderValue::Bytes(bytes.to_vec())
        }
        7 => {
            let length = usize::from(cursor.u16()?);
            let bytes = cursor.take(length)?;
            HeaderValue::Text(
                std::str::from_utf8(bytes)
                    .map_err(|_| FrameError::BadHeaderText)?
                    .to_string(),
            )
        }
        8 => {
            let bytes = cursor.take(8)?;
            let mut value = [0u8; 8];
            value.copy_from_slice(bytes);
            HeaderValue::Timestamp(i64::from_be_bytes(value))
        }
        9 => {
            let bytes = cursor.take(16)?;
            let mut uuid = [0u8; 16];
            uuid.copy_from_slice(bytes);
            HeaderValue::Uuid(uuid)
        }
        other => return Err(FrameError::UnrecognizedHeaderType(other)),
    })
}

fn read_u32(bytes: &[u8], offset: usize) -> u32 {
    u32::from_be_bytes([
        bytes[offset],
        bytes[offset + 1],
        bytes[offset + 2],
        bytes[offset + 3],
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A prelude whose length fields are consistent but whose checksum is wrong: the two lengths and
    /// a checksum of zero, which no frame's bytes produce.
    fn corrupt_prelude() -> Vec<u8> {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&24u32.to_be_bytes());
        bytes.extend_from_slice(&0u32.to_be_bytes());
        bytes.extend_from_slice(&0u32.to_be_bytes());
        bytes.extend_from_slice(&[0u8; 8]);
        bytes.extend_from_slice(&0u32.to_be_bytes());
        bytes
    }

    /// The CRC-32 check value every implementation publishes: `123456789` is `0xCBF43926`.
    #[test]
    fn the_checksum_matches_the_published_check_value() {
        let mut hasher = crc32fast::Hasher::new();
        hasher.update(b"123456789");
        assert_eq!(hasher.finalize(), 0xCBF4_3926);
    }

    #[test]
    fn an_empty_stream_holds_no_frame() {
        let mut decoder = EventStreamDecoder::new();
        assert_eq!(decoder.next_frame(), Ok(None));
        assert_eq!(decoder.finish(), Ok(()));
    }

    #[test]
    fn a_partial_frame_waits_and_a_split_tail_is_truncation() {
        let bytes = corrupt_prelude();
        let mut decoder = EventStreamDecoder::new();
        decoder.push(&bytes[..3]);
        assert_eq!(decoder.next_frame(), Ok(None));
        decoder.push(&bytes[3..9]);
        assert_eq!(decoder.next_frame(), Ok(None));
        decoder.push(&bytes[9..]);
        // The bytes are complete now, so the checksum failure is what surfaces.
        assert!(matches!(
            decoder.next_frame(),
            Err(FrameError::PreludeChecksum { .. })
        ));
        assert_eq!(decoder.finish(), Ok(()));
    }

    #[test]
    fn a_tail_that_never_completes_is_truncated() {
        let bytes = corrupt_prelude();
        let mut decoder = EventStreamDecoder::new();
        decoder.push(&bytes[..12]);
        assert_eq!(decoder.next_frame(), Ok(None));
        assert_eq!(decoder.finish(), Err(FrameError::Truncated));
        assert_eq!(
            FrameError::Truncated.to_string(),
            "Truncated event message received."
        );
    }

    #[test]
    fn a_message_shorter_than_the_overhead_is_reported() {
        let mut decoder = EventStreamDecoder::new();
        decoder.push(&8u32.to_be_bytes());
        decoder.push(&[0u8; 4]);
        assert_eq!(decoder.next_frame(), Err(FrameError::TooShort));
    }

    #[test]
    fn an_unknown_header_tag_names_the_tag() {
        // A minimal frame: 16 bytes of prelude and checksums, zero header length, no body.
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&16u32.to_be_bytes());
        bytes.extend_from_slice(&0u32.to_be_bytes());
        let mut hasher = crc32fast::Hasher::new();
        hasher.update(&bytes);
        let prelude = hasher.clone().finalize();
        bytes.extend_from_slice(&prelude.to_be_bytes());
        hasher.update(&prelude.to_be_bytes());
        let message = hasher.finalize();
        bytes.extend_from_slice(&message.to_be_bytes());
        let mut decoder = EventStreamDecoder::new();
        decoder.push(&bytes);
        let frame = decoder.next_frame().expect("a frame").expect("complete");
        assert!(frame.headers.is_empty());
        assert!(frame.body.is_empty());
        assert_eq!(
            FrameError::UnrecognizedHeaderType(11).to_string(),
            "Unrecognized header type tag: 11"
        );
    }
}

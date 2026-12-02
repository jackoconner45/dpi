// Base64 for the one payload Bedrock carries as text: an encrypted reasoning blob.
//
// `api/bedrock-converse-stream.ts` uses `atob`/`btoa` for it in both directions: the stream's
// `redactedContent` arrives as bytes and is stored as base64 in `thinkingSignature`, and a replayed
// block is decoded back to bytes for `reasoningContent.redactedContent`. Image content needs no
// codec here: `ImageContent.data` arrives already base64-encoded and the request body carries it
// unchanged.
//
// The workspace's `base64` crate is not a dependency of this crate (it is `dpi-mcp`'s and
// `dpi-tui`'s), and this is the standard alphabet with padding, so it is written out rather than
// pulled in: two functions, no dependency, and the error behaviour `atob` has.

/// The standard alphabet, padded.
const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// `btoa`: the padded standard-alphabet encoding of `bytes`.
#[must_use]
pub fn encode(bytes: &[u8]) -> String {
    let mut text = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let triple = (u32::from(chunk[0]) << 16)
            | (u32::from(*chunk.get(1).unwrap_or(&0)) << 8)
            | u32::from(*chunk.get(2).unwrap_or(&0));
        text.push(char::from(ALPHABET[(triple >> 18) as usize & 0x3f]));
        text.push(char::from(ALPHABET[(triple >> 12) as usize & 0x3f]));
        text.push(if chunk.len() > 1 {
            char::from(ALPHABET[(triple >> 6) as usize & 0x3f])
        } else {
            '='
        });
        text.push(if chunk.len() > 2 {
            char::from(ALPHABET[triple as usize & 0x3f])
        } else {
            '='
        });
    }
    text
}

/// `atob`: the bytes of a padded standard-alphabet string, or `None` where `atob` throws.
///
/// `atob` ignores ASCII whitespace and rejects any other character outside the alphabet, which is
/// what makes the original's `decodeRedactedContent` drop a hand-edited signature instead of failing
/// the request.
#[must_use]
pub fn decode(text: &str) -> Option<Vec<u8>> {
    let mut bytes = Vec::with_capacity(text.len() / 4 * 3);
    let mut accumulator = 0u32;
    let mut bits = 0u32;
    let mut padding = 0usize;
    for byte in text.bytes() {
        if byte.is_ascii_whitespace() {
            continue;
        }
        if byte == b'=' {
            padding += 1;
            continue;
        }
        let index = ALPHABET.iter().position(|candidate| *candidate == byte)?;
        accumulator = (accumulator << 6) | index as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            bytes.push((accumulator >> bits) as u8);
        }
    }
    // A single leftover character is not a decodable group, and padding beyond two characters cannot
    // be produced by an encoder.
    if bits >= 6 || padding > 2 {
        return None;
    }
    Some(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_padding_length_round_trips() {
        for bytes in [
            Vec::new(),
            vec![0u8],
            vec![1, 2],
            vec![1, 2, 3],
            vec![0xff; 7],
        ] {
            assert_eq!(decode(&encode(&bytes)).as_deref(), Some(bytes.as_slice()));
        }
    }

    #[test]
    fn the_recorded_reasoning_payload_decodes_to_its_bytes() {
        // The first redacted-reasoning case in `bedrock.json`.
        assert_eq!(
            decode("AQIDBAUG").as_deref(),
            Some([1u8, 2, 3, 4, 5, 6].as_slice())
        );
        assert_eq!(encode(&[1, 2, 3, 4, 5, 6]), "AQIDBAUG");
    }

    #[test]
    fn whitespace_is_ignored_and_a_bad_character_is_not() {
        assert_eq!(
            decode("AQID\r\nBAUG").as_deref(),
            Some([1u8, 2, 3, 4, 5, 6].as_slice())
        );
        assert_eq!(decode("not base64!"), None);
        assert_eq!(decode("A"), None);
        assert_eq!(decode("AA==="), None);
    }
}

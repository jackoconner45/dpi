// Base64, matching `Buffer#toString("base64")` and `Buffer.from(text, "base64")`.
//
// Both OSC protocols base64 their free-form text because the escape sequence payload cannot carry it
// raw. Standard alphabet with padding, as Node produces.
//
// Decoding follows what Node's `Buffer.from(text, "base64")` does rather than the RFC: it skips any
// character outside the alphabet (and stops at the first `=`), takes the two URL-safe substitutions
// `-` and `_` for `+` and `/`, ignores a trailing partial group, and reads each character as its
// low byte, so text that was never base64 yields a shorter prefix instead of an error. The port
// depends on that leniency, not on a strict decoder: the iTerm2 encoder derives its `size=` field
// from the decoded length, and the header parsers read dimensions out of whatever a caller passes.

const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// The six-bit value of a byte, or `None` when the byte is not part of the alphabet.
fn sextet(byte: u8) -> Option<u8> {
    Some(match byte {
        b'A'..=b'Z' => byte - b'A',
        b'a'..=b'z' => byte - b'a' + 26,
        b'0'..=b'9' => byte - b'0' + 52,
        // Node accepts the URL-safe letters wherever it accepts their standard counterparts.
        b'+' | b'-' => 62,
        b'/' | b'_' => 63,
        _ => return None,
    })
}

/// Standard base64 with padding: three bytes become four characters, a short final group is padded.
pub fn base64_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let first = chunk[0];
        let second = chunk.get(1).copied().unwrap_or(0);
        let third = chunk.get(2).copied().unwrap_or(0);
        // Six bits per output character, most significant first, across the 24-bit group.
        let group = ((first as u32) << 16) | ((second as u32) << 8) | third as u32;
        let characters = [
            ALPHABET[(group >> 18) as usize & 0x3f],
            ALPHABET[(group >> 12) as usize & 0x3f],
            ALPHABET[(group >> 6) as usize & 0x3f],
            ALPHABET[group as usize & 0x3f],
        ];
        // A one-byte group yields two characters, a two-byte group three; the rest is padding.
        for character in characters.iter().take(chunk.len() + 1) {
            out.push(*character as char);
        }
        for _ in chunk.len() + 1..4 {
            out.push('=');
        }
    }
    out
}

/// The bytes `Buffer.from(text, "base64")` yields: lenient, as described above.
pub fn base64_decode(text: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(text.len() / 4 * 3);
    // The bits of the incomplete group, right-aligned.
    let mut group = 0u32;
    let mut bits = 0u32;
    // Node reads each UTF-16 code unit's low byte, so a non-Latin-1 character contributes that byte
    // (and an astral character its two surrogates' bytes, which is why one ending in a surrogate
    // whose low byte is `=` truncates the payload).
    'units: for unit in text.encode_utf16() {
        let byte = (unit & 0xff) as u8;
        if byte == b'=' {
            break 'units;
        }
        let Some(value) = sextet(byte) else {
            continue;
        };
        group = (group << 6) | u32::from(value);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((group >> bits) as u8);
            group &= (1 << bits) - 1;
        }
    }
    out
}

/// The length `Buffer.byteLength(text, "base64")` reports.
///
/// `Buffer.byteLength` does not decode: for a base64 encoding it is Node's `base64ByteLength`,
/// `(units - padding) * 3 >>> 2` over the string's UTF-16 code units, where padding strips one or
/// two trailing `=`. Every well-formed payload the port passes is a multiple of four characters,
/// where that equals the decoded length; the difference only shows on malformed input, and the
/// iTerm2 encoder's `size=` field has to agree byte for byte.
pub fn base64_byte_length(text: &str) -> usize {
    let mut units = 0usize;
    let mut padding = 0usize;
    for character in text.chars() {
        units += character.len_utf16();
        // Only a trailing run of `=` counts: any other character resets it.
        padding = if character == '=' { padding + 1 } else { 0 };
    }
    let bytes = units - padding.min(2);
    (bytes * 3) >> 2
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn padding_matches_the_standard_alphabet() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"foob"), "Zm9vYg==");
        assert_eq!(base64_encode(b"fooba"), "Zm9vYmE=");
        assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");
    }

    #[test]
    fn non_ascii_is_encoded_as_utf8() {
        assert_eq!(base64_encode("日".as_bytes()), "5pel");
    }

    #[test]
    fn decoding_is_lenient_like_node() {
        assert_eq!(base64_decode(""), b"");
        assert_eq!(base64_decode("YQ=="), b"a");
        assert_eq!(base64_decode("YQ"), b"a");
        assert_eq!(base64_decode("YQ="), b"a");
        assert_eq!(base64_decode("Y"), b"");
        // A `=` ends the payload, even mid-group.
        assert_eq!(base64_decode("YWI=Z"), b"ab");
        // Unknown characters are skipped rather than rejected, and URL-safe letters are accepted.
        assert_eq!(base64_decode("Y!Q=="), b"a");
        assert_eq!(base64_decode("Y-Q=="), b"c\xe4");
        assert_eq!(base64_decode("Y_Q=="), b"c\xf4");
        assert_eq!(base64_decode("Y Q = ="), b"a");
        // Only the low byte of a UTF-16 unit counts, which is what Node reads.
        assert_eq!(base64_decode("ĀYQ=="), b"a");
        // An astral character's first surrogate ends in `=` (0xD83D), so the payload stops there.
        assert_eq!(base64_decode("😀YQ=="), b"");
        assert_eq!(base64_decode("ŁYQ=="), b"\x01\x84");
    }

    #[test]
    fn byte_length_matches_the_decoder_for_well_formed_input() {
        for text in [
            "", "YQ==", "YQvy", "Zm9vYg==", "AAAA", "AAAAAAAA", "ŁYQ==", "5pel",
        ] {
            assert_eq!(
                base64_byte_length(text),
                base64_decode(text).len(),
                "{text:?}"
            );
        }
        // Node counts UTF-16 units, not payload bytes, so the two disagree on malformed input.
        assert_eq!(base64_byte_length("YQ==="), 2);
        assert_eq!(base64_byte_length("😀AAAA"), 4);
    }
}

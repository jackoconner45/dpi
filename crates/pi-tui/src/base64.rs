// Base64 encoding, matching `Buffer#toString("base64")`.
//
// Both OSC protocols base64 their free-form text because the escape sequence payload cannot carry it
// raw. Standard alphabet with padding, as Node produces.

/// Standard base64 with padding: three bytes become four characters, a short final group is padded.
pub fn base64_encode(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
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
}

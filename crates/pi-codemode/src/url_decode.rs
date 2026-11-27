// `decodeURIComponent`, for JSON Pointer segments in schema `$ref`s.
//
// `resolveSchemaRef` decodes each pointer segment before unescaping `~1`/`~0`, and a malformed
// percent escape names nothing rather than throwing: schemas arrive from tools and MCP servers, so
// a bad reference must not fail the caller. That is why this returns `None` instead of an error.

/// `decodeURIComponent(text)`, or `None` when the text is not valid percent-encoded UTF-8.
pub fn decode(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        if bytes[at] != b'%' {
            out.push(bytes[at]);
            at += 1;
            continue;
        }
        // `%XX` with two hexadecimal digits, uppercase or lowercase.
        let high = hex(*bytes.get(at + 1)?)?;
        let low = hex(*bytes.get(at + 2)?)?;
        out.push((high << 4) | low);
        at += 3;
    }
    std::string::String::from_utf8(out).ok()
}

fn hex(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percent_escapes_decode_as_utf8() {
        assert_eq!(decode("e%20f").as_deref(), Some("e f"));
        assert_eq!(decode("a%2Fb").as_deref(), Some("a/b"));
        assert_eq!(decode("%E6%97%A5").as_deref(), Some("日"));
        assert_eq!(decode("plain").as_deref(), Some("plain"));
    }

    #[test]
    fn malformed_escapes_decode_to_nothing() {
        assert_eq!(decode("%E0%A4%A"), None);
        assert_eq!(decode("%zz"), None);
        assert_eq!(decode("%2"), None);
        // A lone continuation byte is not UTF-8.
        assert_eq!(decode("%80"), None);
    }
}

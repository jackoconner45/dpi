// Streaming UTF-8 decoding matching `new TextDecoder("utf-8", { ignoreBOM: true })`, plus the pi-durable
// `StreamDecoder` (which drops a leading byte-order mark itself) and `startsWithBom`.
//
// `TextDecoder` with `ignoreBOM: true` does not strip a leading U+FEFF, so pi-durable's `StreamDecoder` removes one
// itself at the stream's start; [`StreamDecoder`] does the same. A WHATWG-conformant UTF-8 state machine holds back an
// incomplete character at a chunk boundary and replaces invalid bytes with U+FFFD exactly as `TextDecoder` does.

/// pi-durable `rangeDecoder`: a streaming UTF-8 decoder that does not drop a byte-order mark.
pub fn range_decoder() -> Utf8Decoder {
    Utf8Decoder::new()
}

/// pi-durable `startsWithBom`.
pub fn starts_with_bom(first_bytes: &[u8]) -> bool {
    first_bytes.first() == Some(&0xef)
        && first_bytes.get(1) == Some(&0xbb)
        && first_bytes.get(2) == Some(&0xbf)
}

const REPLACEMENT: char = '\u{FFFD}';

/// A WHATWG UTF-8 streaming decoder.
#[derive(Clone, Debug, Default)]
pub struct Utf8Decoder {
    bytes_seen: u8,
    bytes_needed: u8,
    code_point: u32,
    lower_boundary: u8,
    upper_boundary: u8,
}

impl Utf8Decoder {
    /// A fresh decoder.
    pub fn new() -> Utf8Decoder {
        Utf8Decoder {
            bytes_seen: 0,
            bytes_needed: 0,
            code_point: 0,
            lower_boundary: 0x80,
            upper_boundary: 0xbf,
        }
    }

    /// Feed `bytes`, returning text; holds back an incomplete trailing character.
    pub fn push(&mut self, bytes: &[u8], output: &mut String) {
        for &byte in bytes {
            self.step(byte, output);
        }
    }

    /// End of stream: flush, emitting U+FFFD for a truncated character.
    pub fn end(&mut self, output: &mut String) {
        if self.bytes_needed != 0 {
            output.push(REPLACEMENT);
            self.reset();
        }
    }

    fn reset(&mut self) {
        self.bytes_seen = 0;
        self.bytes_needed = 0;
        self.code_point = 0;
        self.lower_boundary = 0x80;
        self.upper_boundary = 0xbf;
    }

    fn step(&mut self, byte: u8, output: &mut String) {
        if self.bytes_needed == 0 {
            match byte {
                0x00..=0x7f => output.push(byte as char),
                0xc2..=0xdf => {
                    self.bytes_needed = 1;
                    self.code_point = (byte & 0x1f) as u32;
                }
                0xe0..=0xef => {
                    self.bytes_needed = 2;
                    self.code_point = (byte & 0x0f) as u32;
                    if byte == 0xe0 {
                        self.lower_boundary = 0xa0;
                    }
                    if byte == 0xed {
                        self.upper_boundary = 0x9f;
                    }
                }
                0xf0..=0xf4 => {
                    self.bytes_needed = 3;
                    self.code_point = (byte & 0x07) as u32;
                    if byte == 0xf0 {
                        self.lower_boundary = 0x90;
                    }
                    if byte == 0xf4 {
                        self.upper_boundary = 0x8f;
                    }
                }
                _ => output.push(REPLACEMENT),
            }
            return;
        }
        if byte < self.lower_boundary || byte > self.upper_boundary {
            self.reset();
            output.push(REPLACEMENT);
            self.step(byte, output);
            return;
        }
        self.lower_boundary = 0x80;
        self.upper_boundary = 0xbf;
        self.code_point = (self.code_point << 6) | (byte & 0x3f) as u32;
        self.bytes_seen += 1;
        if self.bytes_seen == self.bytes_needed {
            let ch = char::from_u32(self.code_point).unwrap_or(REPLACEMENT);
            output.push(ch);
            self.reset();
        }
    }
}

/// pi-durable `StreamDecoder`: decodes one stream chunk by chunk exactly like decoding all of it at once, dropping a
/// leading U+FEFF byte-order mark.
#[derive(Clone, Debug, Default)]
pub struct StreamDecoder {
    decoder: Utf8Decoder,
    started: bool,
}

impl StreamDecoder {
    /// A fresh decoder.
    pub fn new() -> StreamDecoder {
        StreamDecoder {
            decoder: Utf8Decoder::new(),
            started: false,
        }
    }

    /// Text for `bytes`, holding back an incomplete character.
    pub fn decode(&mut self, bytes: &[u8]) -> String {
        let mut text = String::new();
        self.decoder.push(bytes, &mut text);
        self.take_started(text)
    }

    /// End of stream.
    pub fn decode_end(&mut self) -> String {
        let mut text = String::new();
        self.decoder.end(&mut text);
        self.take_started(text)
    }

    fn take_started(&mut self, text: String) -> String {
        if self.started || text.is_empty() {
            return text;
        }
        self.started = true;
        // U+FEFF encodes only as EF BB BF, so a leading U+FEFF is exactly a byte-order mark at the stream's start.
        match text.strip_prefix('\u{feff}') {
            Some(stripped) => stripped.to_string(),
            None => text,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn streaming_decode_matches_whole() {
        let bytes = "héllo → 🦀".as_bytes();
        let whole = String::from_utf8_lossy(bytes).into_owned();
        let mut d = Utf8Decoder::new();
        let mut out = String::new();
        for byte in bytes {
            d.push(std::slice::from_ref(byte), &mut out);
        }
        d.end(&mut out);
        assert_eq!(out, whole);
    }

    #[test]
    fn incomplete_held_back() {
        let mut d = Utf8Decoder::new();
        let mut out = String::new();
        let s = "é".as_bytes(); // 0xC3 0xA9
        d.push(&s[..1], &mut out);
        assert_eq!(out, "");
        d.push(&s[1..], &mut out);
        assert_eq!(out, "é");
    }

    #[test]
    fn invalid_replaced() {
        let mut out = String::new();
        Utf8Decoder::new().push(&[0xff, 0x41], &mut out);
        assert_eq!(out, "\u{fffd}A");
    }

    #[test]
    fn stream_decoder_drops_leading_bom() {
        let mut d = StreamDecoder::new();
        assert_eq!(d.decode("\u{feff}x".as_bytes()), "x");
    }
}

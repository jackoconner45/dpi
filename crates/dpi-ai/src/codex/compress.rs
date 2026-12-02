// The zstd request body: `compressRequestBodyZstd` in `api/openai-codex-responses.ts`.
//
// The Codex backend accepts a zstd-compressed body on the SSE endpoint, which is what the official
// Codex client sends. `zlib.zstdCompressSync` there is loaded through `process.getBuiltinModule`, so
// a browser build has none and sends the plain JSON; this crate always has a compressor, so the
// fallback here covers only the original's other reason for returning `null`, a compression error.
//
// The level is part of the decision, not a tuning knob: level 3 is what the original sends, and a
// different level would produce different bytes for the same body.

/// `REQUEST_COMPRESSION_ZSTD_LEVEL`: the level the official client compresses at.
pub const REQUEST_COMPRESSION_ZSTD_LEVEL: i32 = 3;

/// `compressRequestBodyZstd`: the compressed bytes, or `None` to send the JSON instead.
#[must_use]
pub fn compress_request_body_zstd(body_json: &str) -> Option<Vec<u8>> {
    zstd::stream::encode_all(body_json.as_bytes(), REQUEST_COMPRESSION_ZSTD_LEVEL).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_body_round_trips_through_the_compressed_form() {
        let body = r#"{"model":"gpt-5.1-codex","store":false,"stream":true}"#;
        let compressed = compress_request_body_zstd(body).expect("compressed");
        assert_ne!(compressed, body.as_bytes(), "the bytes are not the text");
        let decompressed = zstd::stream::decode_all(&compressed[..]).expect("decompressed");
        assert_eq!(decompressed, body.as_bytes());
    }

    #[test]
    fn the_frame_starts_with_the_zstd_magic() {
        let compressed = compress_request_body_zstd("{}").expect("compressed");
        assert_eq!(&compressed[..4], &[0x28, 0xb5, 0x2f, 0xfd]);
    }
}

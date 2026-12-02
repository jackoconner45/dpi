// AWS Signature Version 4 as `@smithy/signature-v4` computes it for a Bedrock ConverseStream call.
//
// The original signs through the AWS SDK, so the signature is not something the adapter code shows:
// it is produced by middleware between the serialiser and the transport, and it is part of the
// request a server sees. This module reproduces it from the SDK's own `SignatureV4.signRequest`:
//
//   * `x-amz-date` is added first, then the session token (when the credentials carry one), then
//     `x-amz-content-sha256` with the SHA-256 of the body, then `authorization` - in that order,
//     because a header list is a record and the order it is written in is observable.
//   * The canonical request lists every header except the always-unsignable set (and `proxy-*`/
//     `sec-*`), sorted by name, each value trimmed and its whitespace runs collapsed to one space.
//   * The canonical path is URI-encoded once more than the serializer encoded it: the SDK re-encodes
//     the path it was handed, which is why a model id containing `:` signs as `%253A`.
//   * The credential scope is `<short date>/<region>/bedrock/aws4_request`; the signing key is the
//     four-step HMAC chain over the secret, the date, the region and `bedrock`.
//
// SHA-256 and HMAC-SHA256 are written out here for the same reason [`super::base64`] is: the
// manifest of this crate has no hash dependency, and a signature is forty lines of arithmetic.
//
// Two SDK behaviours are deliberately not reproduced, both of them state the SDK keeps across
// requests rather than anything this adapter sets:
//
//   * **Clock-skew correction.** The SDK adjusts its signing date from a response's `Date` header and
//     retries a skew rejection. The port signs with the caller's clock, so a badly skewed host fails
//     with the provider's message instead of being corrected.
//   * **The signing-key cache.** `getSigningKey` memoises the derived key in a module-level map. The
//     port derives it per request; the derivation is four HMACs.

use crate::bedrock::credentials::Credentials;

/// The algorithm name in the `authorization` header.
const ALGORITHM: &str = "AWS4-HMAC-SHA256";

/// The scope's last component.
const KEY_TYPE: &str = "aws4_request";

/// The service name the credential scope names, which is Bedrock's signing name (not the client id).
pub const SIGNING_SERVICE: &str = "bedrock";

/// The `x-amz-date` header.
const AMZ_DATE_HEADER: &str = "x-amz-date";

/// The payload hash header.
const SHA256_HEADER: &str = "x-amz-content-sha256";

/// The session-token header.
const TOKEN_HEADER: &str = "x-amz-security-token";

/// The signature header.
const AUTH_HEADER: &str = "authorization";

/// `ALWAYS_UNSIGNABLE_HEADERS`: names the SDK never includes in the canonical request.
const ALWAYS_UNSIGNABLE: &[&str] = &[
    "authorization",
    "cache-control",
    "connection",
    "expect",
    "from",
    "keep-alive",
    "max-forwards",
    "pragma",
    "referer",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
    "user-agent",
    "x-amzn-trace-id",
];

/// The request as it stands before signing, which is what the canonical request is built from.
pub struct SignableRequest<'a> {
    /// `"POST"`.
    pub method: &'a str,
    /// The percent-encoded path the serialiser wrote, without the query.
    pub path: &'a str,
    /// The query parameters, as name/value pairs. Always empty for this operation.
    pub query: &'a [(String, String)],
    /// The headers in wire order. Names may repeat and their case is whatever the caller wrote.
    pub headers: &'a [(String, String)],
}

/// What signing produced: the headers to append, and the strings they were computed from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SignedRequest {
    /// The canonical request, as the signer built it.
    pub canonical_request: String,
    /// The string-to-sign, its SHA-256 replaced by the credential scope line.
    pub string_to_sign: String,
    /// The signature, hex, as `authorization` carries it.
    pub signature: String,
    /// The headers the signer appends, in order: `x-amz-date`, the session token when there is one,
    /// `x-amz-content-sha256`, and `authorization`.
    pub headers: Vec<(String, String)>,
}

/// `SignatureV4.signRequest` for a request whose body is already serialised.
///
/// `now_ms` is the signing time, from the caller's clock: the original reads `new Date()` inside the
/// SDK, and the port takes it as data so a recorded signature is reproducible.
#[must_use]
pub fn sign(
    request: &SignableRequest<'_>,
    credentials: &Credentials,
    region: &str,
    body: &str,
    now_ms: f64,
) -> SignedRequest {
    let (long_date, short_date) = format_date(now_ms);
    let scope = format!("{short_date}/{region}/{SIGNING_SERVICE}/{KEY_TYPE}");
    let payload_hash = to_hex(&sha256(body.as_bytes()));

    // The canonical headers include the three headers the signer adds, so they are part of the set
    // the signature covers as well as of the request.
    let mut signed: Vec<(String, String)> = request
        .headers
        .iter()
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect();
    signed.push((AMZ_DATE_HEADER.to_string(), long_date.clone()));
    if let Some(token) = credentials.session_token.clone() {
        signed.push((TOKEN_HEADER.to_string(), token));
    }
    signed.push((SHA256_HEADER.to_string(), payload_hash.clone()));

    let canonical_headers = canonical_headers(&signed);
    let canonical_request = format!(
        "{}\n{}\n{}\n{}\n\n{}\n{}",
        request.method,
        canonical_path(request.path),
        canonical_query(request.query),
        canonical_headers.text,
        canonical_headers.names,
        payload_hash,
    );
    let string_to_sign = format!(
        "{ALGORITHM}\n{long_date}\n{scope}\n{}",
        to_hex(&sha256(canonical_request.as_bytes()))
    );
    let signing_key = signing_key(credentials, &short_date, region, SIGNING_SERVICE);
    let signature = to_hex(&hmac_sha256(&signing_key, string_to_sign.as_bytes()));

    let mut headers = vec![(AMZ_DATE_HEADER.to_string(), long_date)];
    if let Some(token) = credentials.session_token.clone() {
        headers.push((TOKEN_HEADER.to_string(), token));
    }
    headers.push((SHA256_HEADER.to_string(), payload_hash));
    headers.push((
        AUTH_HEADER.to_string(),
        format!(
            "{ALGORITHM} Credential={}/{scope}, SignedHeaders={}, Signature={signature}",
            credentials.access_key_id, canonical_headers.names
        ),
    ));

    SignedRequest {
        canonical_request,
        string_to_sign,
        signature,
        headers,
    }
}

/// The canonical header block and the `SignedHeaders` list, which both come from one sorted pass.
struct CanonicalHeaders {
    /// `name:value` lines, one per signed header, sorted by name.
    text: String,
    /// The names, `;`-joined.
    names: String,
}

/// `getCanonicalHeaders`: the signed set, sorted, with values trimmed and whitespace collapsed.
fn canonical_headers(headers: &[(String, String)]) -> CanonicalHeaders {
    // Sorted by the name as written, then lowercased, which is what the SDK's
    // `Object.keys(headers).sort()` followed by `toLowerCase()` does. A duplicate name after
    // lowercasing keeps its first position and its last value, like the object the SDK builds.
    let mut entries: Vec<(String, String)> = Vec::new();
    let mut sorted: Vec<&(String, String)> = headers.iter().collect();
    sorted.sort_by(|left, right| left.0.cmp(&right.0));
    for (name, value) in sorted {
        let name = name.to_lowercase();
        if is_unsignable(&name) {
            continue;
        }
        let value = collapse_whitespace(value);
        match entries.iter_mut().find(|(candidate, _)| *candidate == name) {
            Some((_, existing)) => *existing = value,
            None => entries.push((name, value)),
        }
    }
    let names = entries
        .iter()
        .map(|(name, _)| name.as_str())
        .collect::<Vec<_>>()
        .join(";");
    let text = entries
        .iter()
        .map(|(name, value)| format!("{name}:{value}"))
        .collect::<Vec<_>>()
        .join("\n");
    CanonicalHeaders { text, names }
}

/// Whether a header is outside the signed set: the SDK's list plus the `proxy-` and `sec-` prefixes.
fn is_unsignable(lowercase_name: &str) -> bool {
    ALWAYS_UNSIGNABLE.contains(&lowercase_name)
        || lowercase_name.starts_with("proxy-")
        || lowercase_name.starts_with("sec-")
}

/// `getCanonicalPath`: the path's segments normalised, then URI-encoded once more than it arrived.
///
/// The double encoding is the SigV4 rule, not an accident: the serializer encoded the path once, and
/// the canonical form encodes each segment again, so a `:` in a model id signs as `%253A`.
fn canonical_path(path: &str) -> String {
    let mut segments: Vec<&str> = Vec::new();
    for segment in path.split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                segments.pop();
            }
            other => segments.push(other),
        }
    }
    let trailing = path.ends_with('/') && !segments.is_empty();
    let normalized = format!(
        "{}{}{}",
        if path.starts_with('/') { "/" } else { "" },
        segments.join("/"),
        if trailing { "/" } else { "" }
    );
    escape_uri(&normalized).replace("%2F", "/")
}

/// `getCanonicalQuery`: name-sorted `name=value` pairs, both escaped.
///
/// This operation sends no query parameters, so the empty string is what a request signs; the
/// function is here because a caller that presigns or adds a parameter must still match.
fn canonical_query(query: &[(String, String)]) -> String {
    let mut encoded: Vec<(String, String)> = query
        .iter()
        .filter(|(name, _)| name.to_lowercase() != "x-amz-signature")
        .map(|(name, value)| (escape_uri(name), escape_uri(value)))
        .collect();
    encoded.sort();
    encoded
        .into_iter()
        .map(|(name, value)| format!("{name}={value}"))
        .collect::<Vec<_>>()
        .join("&")
}

/// `escapeUri`: `encodeURIComponent` plus the five characters it leaves alone and this does not.
fn escape_uri(text: &str) -> String {
    let mut encoded = String::with_capacity(text.len());
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            encoded.push(char::from(byte));
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    encoded
}

/// `value.trim().replace(/\s+/g, " ")`, with JavaScript's whitespace set.
fn collapse_whitespace(value: &str) -> String {
    let value = crate::js::trim(value);
    let mut collapsed = String::with_capacity(value.len());
    let mut in_space = false;
    for character in value.chars() {
        if character.is_whitespace() {
            if !in_space {
                collapsed.push(' ');
                in_space = true;
            }
        } else {
            collapsed.push(character);
            in_space = false;
        }
    }
    collapsed
}

/// `formatDate`: the ISO-8601 instant with `-` and `:` removed, and its short form.
fn format_date(now_ms: f64) -> (String, String) {
    let seconds = (now_ms / 1000.0).floor().max(0.0);
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let seconds = seconds as u64;
    let days = (seconds / 86_400) as i64;
    let second_of_day = seconds % 86_400;
    let (year, month, day) = civil_from_days(days);
    let long = format!(
        "{year:04}{month:02}{day:02}T{:02}{:02}{:02}Z",
        second_of_day / 3600,
        (second_of_day / 60) % 60,
        second_of_day % 60
    );
    let short = long[..8].to_string();
    (long, short)
}

/// Days since 1970-01-01 as a civil date, Howard Hinnant's `civil_from_days`.
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let day_of_era = z - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_position = (5 * day_of_year + 2) / 153;
    let day = (day_of_year - (153 * month_position + 2) / 5 + 1) as u32;
    let month = if month_position < 10 {
        month_position + 3
    } else {
        month_position - 9
    } as u32;
    (if month <= 2 { year + 1 } else { year }, month, day)
}

/// The four-step signing key, `getSigningKey`.
fn signing_key(
    credentials: &Credentials,
    short_date: &str,
    region: &str,
    service: &str,
) -> [u8; 32] {
    let initial = format!("AWS4{}", credentials.secret_access_key);
    let date_key = hmac_sha256(initial.as_bytes(), short_date.as_bytes());
    let region_key = hmac_sha256(&date_key, region.as_bytes());
    let service_key = hmac_sha256(&region_key, service.as_bytes());
    hmac_sha256(&service_key, KEY_TYPE.as_bytes())
}

/// Lowercase hex, `toHex`.
fn to_hex(bytes: &[u8]) -> String {
    let mut text = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        text.push_str(&format!("{byte:02x}"));
    }
    text
}

/// The SHA-256 round constants.
const SHA256_K: [u32; 64] = [
    0x428a_2f98,
    0x7137_4491,
    0xb5c0_fbcf,
    0xe9b5_dba5,
    0x3956_c25b,
    0x59f1_11f1,
    0x923f_82a4,
    0xab1c_5ed5,
    0xd807_aa98,
    0x1283_5b01,
    0x2431_85be,
    0x550c_7dc3,
    0x72be_5d74,
    0x80de_b1fe,
    0x9bdc_06a7,
    0xc19b_f174,
    0xe49b_69c1,
    0xefbe_4786,
    0x0fc1_9dc6,
    0x240c_a1cc,
    0x2de9_2c6f,
    0x4a74_84aa,
    0x5cb0_a9dc,
    0x76f9_88da,
    0x983e_5152,
    0xa831_c66d,
    0xb003_27c8,
    0xbf59_7fc7,
    0xc6e0_0bf3,
    0xd5a7_9147,
    0x06ca_6351,
    0x1429_2967,
    0x27b7_0a85,
    0x2e1b_2138,
    0x4d2c_6dfc,
    0x5338_0d13,
    0x650a_7354,
    0x766a_0abb,
    0x81c2_c92e,
    0x9272_2c85,
    0xa2bf_e8a1,
    0xa81a_664b,
    0xc24b_8b70,
    0xc76c_51a3,
    0xd192_e819,
    0xd699_0624,
    0xf40e_3585,
    0x106a_a070,
    0x19a4_c116,
    0x1e37_6c08,
    0x2748_774c,
    0x34b0_bcb5,
    0x391c_0cb3,
    0x4ed8_aa4a,
    0x5b9c_ca4f,
    0x682e_6ff3,
    0x748f_82ee,
    0x78a5_636f,
    0x84c8_7814,
    0x8cc7_0208,
    0x90be_fffa,
    0xa450_6ceb,
    0xbef9_a3f7,
    0xc671_78f2,
];

/// SHA-256 of `data`.
fn sha256(data: &[u8]) -> [u8; 32] {
    let mut state: [u32; 8] = [
        0x6a09_e667,
        0xbb67_ae85,
        0x3c6e_f372,
        0xa54f_f53a,
        0x510e_527f,
        0x9b05_688c,
        0x1f83_d9ab,
        0x5be0_cd19,
    ];
    let bits = (data.len() as u64) * 8;
    let mut padded = data.to_vec();
    padded.push(0x80);
    while padded.len() % 64 != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bits.to_be_bytes());

    for block in padded.chunks(64) {
        let mut words = [0u32; 64];
        for (index, word) in block.chunks(4).enumerate() {
            words[index] = u32::from_be_bytes([word[0], word[1], word[2], word[3]]);
        }
        for index in 16..64 {
            let s0 = words[index - 15].rotate_right(7)
                ^ words[index - 15].rotate_right(18)
                ^ (words[index - 15] >> 3);
            let s1 = words[index - 2].rotate_right(17)
                ^ words[index - 2].rotate_right(19)
                ^ (words[index - 2] >> 10);
            words[index] = words[index - 16]
                .wrapping_add(s0)
                .wrapping_add(words[index - 7])
                .wrapping_add(s1);
        }
        let mut working = state;
        for index in 0..64 {
            let s1 = working[4].rotate_right(6)
                ^ working[4].rotate_right(11)
                ^ working[4].rotate_right(25);
            let choice = (working[4] & working[5]) ^ (!working[4] & working[6]);
            let temp1 = working[7]
                .wrapping_add(s1)
                .wrapping_add(choice)
                .wrapping_add(SHA256_K[index])
                .wrapping_add(words[index]);
            let s0 = working[0].rotate_right(2)
                ^ working[0].rotate_right(13)
                ^ working[0].rotate_right(22);
            let majority =
                (working[0] & working[1]) ^ (working[0] & working[2]) ^ (working[1] & working[2]);
            let temp2 = s0.wrapping_add(majority);
            working[7] = working[6];
            working[6] = working[5];
            working[5] = working[4];
            working[4] = working[3].wrapping_add(temp1);
            working[3] = working[2];
            working[2] = working[1];
            working[1] = working[0];
            working[0] = temp1.wrapping_add(temp2);
        }
        for (slot, value) in state.iter_mut().zip(working) {
            *slot = slot.wrapping_add(value);
        }
    }

    let mut digest = [0u8; 32];
    for (index, word) in state.iter().enumerate() {
        digest[index * 4..index * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    digest
}

/// HMAC-SHA256 of `data` under `key`.
fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    let mut block = [0u8; 64];
    if key.len() > 64 {
        block[..32].copy_from_slice(&sha256(key));
    } else {
        block[..key.len()].copy_from_slice(key);
    }
    let mut inner = Vec::with_capacity(64 + data.len());
    inner.extend(block.iter().map(|byte| byte ^ 0x36));
    inner.extend_from_slice(data);
    let inner_hash = sha256(&inner);
    let mut outer = Vec::with_capacity(64 + 32);
    outer.extend(block.iter().map(|byte| byte ^ 0x5c));
    outer.extend_from_slice(&inner_hash);
    sha256(&outer)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn credentials() -> Credentials {
        Credentials {
            access_key_id: "AKIDEXAMPLE".to_string(),
            secret_access_key: "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY".to_string(),
            session_token: None,
        }
    }

    #[test]
    fn sha256_matches_the_published_digests() {
        assert_eq!(
            to_hex(&sha256(b"")),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            to_hex(&sha256(b"abc")),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn hmac_sha256_matches_rfc_4231_case_1() {
        // RFC 4231 test case 1: key 0x0b * 20, data "Hi There".
        let key = [0x0bu8; 20];
        assert_eq!(
            to_hex(&hmac_sha256(&key, b"Hi There")),
            "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"
        );
    }

    /// AWS's published "deriving the signing key" example, from *Signature Version 4 signing
    /// process* (the secret `wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY`, date `20150830`, region
    /// `us-east-1`, service `iam`). It is the one vector that pins all four HMAC steps.
    #[test]
    fn the_published_signing_key_derivation_matches() {
        let credentials = credentials();
        let key = signing_key(&credentials, "20150830", "us-east-1", "iam");
        assert_eq!(
            to_hex(&key),
            "c4afb1cc5771d871763a393e44b703571b55cc28424d1a5e86da6ed3c154a4b9"
        );
    }

    /// And the same chain for Bedrock's own service name, which is what a request signs with. The value
    /// is not published: it is derived here by the crate's HMAC and pinned so a change to the service
    /// name or the chain cannot pass unnoticed, and the request oracle pins the signature itself.
    #[test]
    fn the_bedrock_signing_key_is_the_same_chain_with_bedrocks_service_name() {
        let credentials = credentials();
        let bedrock = signing_key(&credentials, "20150830", "us-east-1", SIGNING_SERVICE);
        let iam = signing_key(&credentials, "20150830", "us-east-1", "iam");
        assert_ne!(bedrock, iam, "the service name must reach the chain");
        assert_eq!(
            to_hex(&bedrock),
            "90e694a0eeb93605dc6a1e798b98fe0e790776a911d2494317b06246c599ba53"
        );
    }

    #[test]
    fn the_algorithm_name_is_the_header_target() {
        assert_eq!(ALGORITHM, "AWS4-HMAC-SHA256");
        assert_eq!(SIGNING_SERVICE, "bedrock");
    }

    #[test]
    fn a_date_formats_as_the_sdk_writes_it() {
        // 2024-11-07T17:20:00Z, the instant `bedrock.json` was recorded at.
        assert_eq!(
            format_date(1_731_000_000_000.0),
            ("20241107T172000Z".to_string(), "20241107".to_string())
        );
        assert_eq!(
            format_date(0.0),
            ("19700101T000000Z".to_string(), "19700101".to_string())
        );
    }

    #[test]
    fn the_canonical_path_encodes_a_model_id_twice() {
        assert_eq!(
            canonical_path("/model/us.anthropic.claude-sonnet-4-5-20250929-v1%3A0/converse-stream"),
            "/model/us.anthropic.claude-sonnet-4-5-20250929-v1%253A0/converse-stream"
        );
        assert_eq!(canonical_path("/"), "/");
        // `f("".split("/")).join("/")` is `""`, so an empty path stays empty rather than becoming "/".
        assert_eq!(canonical_path(""), "");
        assert_eq!(canonical_path("/a/./b/../c/"), "/a/c/");
    }

    #[test]
    fn whitespace_in_a_header_value_collapses() {
        assert_eq!(collapse_whitespace("  a \t b\n c  "), "a b c");
        assert_eq!(collapse_whitespace("none"), "none");
        assert_eq!(collapse_whitespace("   "), "");
    }

    #[test]
    fn the_signed_set_excludes_the_sdk_list_and_the_prefixes() {
        let headers = vec![
            ("content-type".to_string(), "application/json".to_string()),
            ("host".to_string(), "example.com".to_string()),
            ("user-agent".to_string(), "dpi/1.6.1".to_string()),
            (
                "x-amz-user-agent".to_string(),
                "aws-sdk-js/3.1126.0".to_string(),
            ),
            ("proxy-authorization".to_string(), "x".to_string()),
            ("sec-fetch-mode".to_string(), "cors".to_string()),
            ("accept".to_string(), "application/json".to_string()),
        ];
        let canonical = canonical_headers(&headers);
        assert_eq!(canonical.names, "accept;content-type;host;x-amz-user-agent");
    }
}

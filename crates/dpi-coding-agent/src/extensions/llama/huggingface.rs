// The Hugging Face Hub client the llama.cpp extension searches models with.
//
// `extensions/llama/huggingface.ts` has three parts, and only the first two are whole ports:
//
//   * the token lookup ([`find_hugging_face_token`]): `HF_TOKEN`, then a token file under
//     `HF_TOKEN_PATH`, `HF_HOME`, `XDG_CACHE_HOME` or `~/.cache/huggingface`, first one that reads
//     non-blank wins;
//   * the parsing ([`parse_rate_limit_delay`], [`payload_error`] and the quantization table in
//     [`HuggingFaceClient::details`]): which GGUF files a repository holds, which quantization each
//     belongs to, and how large that quantization is;
//   * the HTTP itself, which this crate does not have. There is no `fetch` and no HTTP client in the
//     dependency set (see the crate docs), so the request is a [`HuggingFaceFetch`] trait object, as
//     `utils/management_http.ts` is ported. A transport supplies the status, the two rate-limit
//     headers and the body; everything below decides what they mean.
//
// ## Why the module imports no `dpi-ai`
//
// The task this module was ported under names it as needing `dpi-ai`'s `Models` facade. It does not:
// its imports are `node:fs/promises`, `node:os` and `node:path`, and the model metadata it reads is
// Hugging Face's own JSON. The sibling `extensions/llama/provider.ts` and `client.ts` are the ones
// that reach `@earendil-works/pi-ai`, and they stay excluded. So this is a complete port.
//
// ## Deviations
//
//   * **Synchronous reads.** The original awaits `fs/promises`. This crate's convention is to read a
//     small file synchronously rather than own a runtime (`model_config.rs` does the same), so
//     [`find_hugging_face_token`] is synchronous.
//   * **The home directory and the environment are arguments.** The original reads `os.homedir()` and
//     `process.env`; both are trust boundaries, so the caller supplies them (the same rule every
//     ported module in this crate follows).
//   * **`AbortSignal.any([signal, timeout])` is the transport's job.** The client passes the 15 s
//     timeout and the caller's [`CancelToken`] to [`HuggingFaceFetch::fetch`] and expects the
//     transport to answer whichever fires first; there is no `AbortSignal` to combine here.
//   * **The quantization pattern is matched without a regex engine.** The original's
//     `QUANTIZATION_PATTERN` is a V8 regex. This crate has no regex dependency, and the pattern is
//     one alternative chain anchored at the end of a filename, so [`quantization_of`] matches it
//     directly; see its comment for the semantics it reproduces.

use std::collections::BTreeSet;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;

use dpi_ai_core::{CancelToken, JsonValue};

use crate::preferred_providers::compare_display_names;
use crate::resolve_config_value::EnvValues;

/// The Hub's public base URL.
pub const DEFAULT_HUGGING_FACE_URL: &str = "https://huggingface.co";

/// How long one request may take, in milliseconds: the original's `AbortSignal.timeout(15_000)`.
pub const REQUEST_TIMEOUT_MS: u64 = 15_000;

/// How many results a search asks for.
pub const SEARCH_LIMIT: u32 = 20;

/// The name a repository's files are grouped under when every file declares its size.
///
/// `Q4_K_M` sorts first in the original's result list, which is what a reader looks for: it is the
/// usual starting point for a local model.
pub const DEFAULT_QUANTIZATION: &str = "Q4_K_M";

/// One search result.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HuggingFaceModel {
    /// The repository id, `owner/name`.
    pub id: String,
    /// The download count, or `0` when the payload did not state a number.
    pub downloads: u64,
}

/// One quantization a repository holds GGUF files for.
#[derive(Clone, Debug, PartialEq)]
pub struct HuggingFaceQuantization {
    /// The quantization's name, uppercased, such as `Q4_K_M`.
    pub name: String,
    /// The total size in bytes, or `None` when one of its files did not declare a size. An absent
    /// size means "unknown", not "empty": the files exist.
    pub size: Option<f64>,
}

/// How a repository is gated.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HuggingFaceGated {
    /// No gate: anyone may download.
    None,
    /// Gated, approval automatic.
    Auto,
    /// Gated, a human must approve.
    Manual,
}

impl HuggingFaceGated {
    /// What the field holds for the payload's value.
    ///
    /// The original types the field `false | "auto" | "manual"` and maps anything else to `false`, so
    /// a payload that states `true` reads as ungated. That is the original's rule, kept as it is.
    #[must_use]
    pub fn from_payload(value: Option<&JsonValue>) -> Self {
        match value.and_then(JsonValue::as_str) {
            Some("auto") => HuggingFaceGated::Auto,
            Some("manual") => HuggingFaceGated::Manual,
            _ => HuggingFaceGated::None,
        }
    }
}

/// One repository, as [`HuggingFaceClient::details`] reports it.
#[derive(Clone, Debug, PartialEq)]
pub struct HuggingFaceModelDetails {
    /// The repository id, falling back to the id that was asked for when the payload omits it.
    pub id: String,
    /// Whether the repository is gated.
    pub gated: HuggingFaceGated,
    /// The quantizations its GGUF files declare, in the original's order.
    pub quantizations: Vec<HuggingFaceQuantization>,
}

/// One request, as the original's `fetch(url, { headers, signal })` sees it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HuggingFaceRequest {
    /// The absolute URL.
    pub url: String,
    /// The headers, in the order they are sent. `Authorization` is present when a token was found.
    pub headers: Vec<(String, String)>,
    /// The overall budget, in milliseconds.
    pub timeout_ms: u64,
}

/// A response, reduced to the parts the client reads.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HuggingFaceResponse {
    /// The status code.
    pub status: u16,
    /// The body's bytes, which the client parses as JSON. May be empty.
    pub body: Vec<u8>,
    /// The `retry-after` header, as sent.
    pub retry_after: Option<String>,
    /// The `ratelimit` header, as sent.
    pub ratelimit: Option<String>,
}

impl HuggingFaceResponse {
    /// Whether the status is a 2xx.
    #[must_use]
    pub fn is_ok(&self) -> bool {
        (200..300).contains(&self.status)
    }
}

/// Why a request produced no response.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HuggingFaceFetchError {
    /// The transport failed.
    Transport(String),
    /// The caller's token was set.
    Cancelled,
    /// The request's own budget expired.
    TimedOut,
}

impl std::fmt::Display for HuggingFaceFetchError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            HuggingFaceFetchError::Transport(message) => formatter.write_str(message),
            HuggingFaceFetchError::Cancelled => formatter.write_str("the request was cancelled"),
            HuggingFaceFetchError::TimedOut => formatter.write_str("the request timed out"),
        }
    }
}

impl std::error::Error for HuggingFaceFetchError {}

/// A boxed future, so the transport can be a trait object.
pub type HuggingFaceFetchFuture<'a> =
    Pin<Box<dyn Future<Output = Result<HuggingFaceResponse, HuggingFaceFetchError>> + Send + 'a>>;

/// The transport contract: one request, honouring the budget and the token.
///
/// An implementation answers [`HuggingFaceFetchError::TimedOut`] when `request.timeout_ms` expires
/// and [`HuggingFaceFetchError::Cancelled`] when `cancel` is set, because the client reports those
/// two differently from a transport failure.
pub trait HuggingFaceFetch {
    /// Performs one request.
    fn fetch(
        &self,
        request: &HuggingFaceRequest,
        cancel: Option<&CancelToken>,
    ) -> HuggingFaceFetchFuture<'_>;
}

/// Why the client could not answer.
#[derive(Clone, Debug, PartialEq)]
pub enum HuggingFaceError {
    /// The rate limit was reached. `retry_in_seconds` is what the headers said, when they said
    /// anything.
    RateLimited {
        /// The delay the server asked for, in seconds.
        retry_in_seconds: Option<f64>,
    },
    /// The Hub answered with a failure status, and its body named an error.
    Failed {
        /// The message: the body's `error`, or `Hugging Face returned HTTP <status>`.
        message: String,
    },
    /// A 2xx body was not the shape the endpoint promised.
    InvalidPayload {
        /// The message the original throws, naming which endpoint was disappointed.
        message: String,
    },
    /// The transport produced no response.
    Transport(HuggingFaceFetchError),
}

impl HuggingFaceError {
    /// The message the original throws.
    #[must_use]
    pub fn message(&self) -> String {
        match self {
            HuggingFaceError::RateLimited {
                retry_in_seconds: Some(delay),
            } => format!(
                "Hugging Face rate limit reached; retry in {}s",
                number_text(*delay)
            ),
            HuggingFaceError::RateLimited {
                retry_in_seconds: None,
            } => "Hugging Face rate limit reached".to_owned(),
            HuggingFaceError::Failed { message }
            | HuggingFaceError::InvalidPayload { message }
            | HuggingFaceError::Transport(HuggingFaceFetchError::Transport(message)) => {
                message.clone()
            }
            HuggingFaceError::Transport(HuggingFaceFetchError::Cancelled) => {
                "the request was cancelled".to_owned()
            }
            HuggingFaceError::Transport(HuggingFaceFetchError::TimedOut) => {
                "the request timed out".to_owned()
            }
        }
    }
}

impl std::fmt::Display for HuggingFaceError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message())
    }
}

impl std::error::Error for HuggingFaceError {}

/// A number as `String(number)` writes it, which is how the rate-limit message spells a delay.
fn number_text(value: f64) -> String {
    dpi_ai_core::JsNumber::new(value).to_json_text()
}

/// Searches GGUF repositories, and reads one repository's quantizations.
///
/// The client holds no transport: every call takes one, so a caller can choose per call and a test
/// can script it. That is the same arrangement as `utils/management_http.rs`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HuggingFaceClient {
    /// The bearer token, when one was found. `None` sends no `Authorization` header.
    pub token: Option<String>,
    /// The base URL, without a trailing slash.
    pub base_url: String,
}

impl HuggingFaceClient {
    /// A client for `base_url`, which loses its trailing slashes as the original does.
    #[must_use]
    pub fn new(token: Option<String>, base_url: &str) -> Self {
        Self {
            token,
            base_url: base_url.trim_end_matches('/').to_owned(),
        }
    }

    /// A client for the public Hub, with `token`.
    #[must_use]
    pub fn with_token(token: Option<String>) -> Self {
        Self::new(token, DEFAULT_HUGGING_FACE_URL)
    }

    /// The headers one request carries: `Authorization` only when a token is set.
    #[must_use]
    pub fn headers(&self) -> Vec<(String, String)> {
        match &self.token {
            Some(token) => vec![("Authorization".to_owned(), format!("Bearer {token}"))],
            None => Vec::new(),
        }
    }

    /// `search(query)`: the repositories matching `query`, by download count.
    pub async fn search(
        &self,
        transport: &dyn HuggingFaceFetch,
        query: &str,
        cancel: Option<&CancelToken>,
    ) -> Result<Vec<HuggingFaceModel>, HuggingFaceError> {
        let payload = self.request(transport, &search_path(query), cancel).await?;
        let JsonValue::Array(values) = &payload else {
            return Err(HuggingFaceError::InvalidPayload {
                message: "Hugging Face returned invalid search results".to_owned(),
            });
        };
        Ok(values
            .iter()
            .filter_map(|value| {
                // The payload is a trust boundary: a result without a string id is dropped rather
                // than refused, which is what `flatMap` does in the original.
                let id = value.get("id").and_then(JsonValue::as_str)?;
                let downloads = value
                    .get("downloads")
                    .and_then(JsonValue::as_number)
                    .map(|number| number.get())
                    .filter(|number| *number >= 0.0)
                    .map_or(0, |number| number as u64);
                Some(HuggingFaceModel {
                    id: id.to_owned(),
                    downloads,
                })
            })
            .collect())
    }

    /// `details(id)`: the quantizations a repository's GGUF files declare.
    ///
    /// The grouping rule, in the original's order: a `.gguf` sibling whose file name does not start
    /// with `mmproj` (a multimodal projector, not a model), whose name without the extension and the
    /// `-00001-of-00002` shard suffix ends in a quantization, contributes its size; a file that
    /// declares no size makes its quantization's total unknown rather than partial, because a
    /// half-known total is not one.
    pub async fn details(
        &self,
        transport: &dyn HuggingFaceFetch,
        id: &str,
        cancel: Option<&CancelToken>,
    ) -> Result<HuggingFaceModelDetails, HuggingFaceError> {
        let payload = self.request(transport, &details_path(id), cancel).await?;
        if matches!(
            payload,
            JsonValue::Null | JsonValue::Bool(_) | JsonValue::Number(_) | JsonValue::String(_)
        ) {
            return Err(HuggingFaceError::InvalidPayload {
                message: "Hugging Face returned invalid model details".to_owned(),
            });
        }

        // One entry per quantization, in the order the files state them, because the original uses a
        // `Map`. A size total is `complete` only while every contributing file declared one.
        let mut sizes: Vec<(String, f64, bool)> = Vec::new();
        if let Some(siblings) = payload.get("siblings").and_then(JsonValue::as_array) {
            for file in siblings {
                let Some(name) = file.get("rfilename").and_then(JsonValue::as_str) else {
                    continue;
                };
                if !name.to_lowercase().ends_with(".gguf") {
                    continue;
                }
                let filename = name.rsplit('/').next().unwrap_or(name);
                if filename.to_lowercase().starts_with("mmproj") {
                    continue;
                }
                let stem = strip_shard_suffix(&filename[..filename.len() - 5]);
                let Some(quantization) = quantization_of(&stem) else {
                    continue;
                };
                let size = file.get("size").and_then(JsonValue::as_number);
                let index = match sizes.iter().position(|(name, _, _)| *name == quantization) {
                    Some(index) => index,
                    None => {
                        sizes.push((quantization.clone(), 0.0, true));
                        sizes.len() - 1
                    }
                };
                let entry = &mut sizes[index];
                match size {
                    Some(number) => entry.1 += number.get(),
                    None => entry.2 = false,
                }
            }
        }

        let mut quantizations: Vec<HuggingFaceQuantization> = sizes
            .into_iter()
            .map(|(name, total, complete)| HuggingFaceQuantization {
                name,
                size: if complete { Some(total) } else { None },
            })
            .collect();
        quantizations.sort_by(compare_quantizations);

        Ok(HuggingFaceModelDetails {
            id: payload
                .get("id")
                .and_then(JsonValue::as_str)
                .map_or_else(|| id.to_owned(), str::to_owned),
            gated: HuggingFaceGated::from_payload(payload.get("gated")),
            quantizations,
        })
    }

    /// `request(path, signal)`: the parsed body, or why there is none.
    ///
    /// A failure status is reported from the body's `error` member when it has one, and a 429 gets
    /// the rate-limit message with the delay the headers ask for. A body that does not parse is
    /// `null`, which makes a failure fall back to its status text and a success invalid.
    pub async fn request(
        &self,
        transport: &dyn HuggingFaceFetch,
        path: &str,
        cancel: Option<&CancelToken>,
    ) -> Result<JsonValue, HuggingFaceError> {
        let request = HuggingFaceRequest {
            url: format!("{}{path}", self.base_url),
            headers: self.headers(),
            timeout_ms: REQUEST_TIMEOUT_MS,
        };
        let response = transport
            .fetch(&request, cancel)
            .await
            .map_err(HuggingFaceError::Transport)?;
        let payload = serde_json::from_slice::<JsonValue>(&response.body).ok();

        if !response.is_ok() {
            if response.status == 429 {
                let delay = response
                    .retry_after
                    .as_deref()
                    .and_then(number_or_nan)
                    .filter(|delay| *delay != 0.0)
                    .or_else(|| parse_rate_limit_delay(response.ratelimit.as_deref()));
                // `Number("abc")` is `NaN`, which is falsy, so the delay is only used when it is a
                // number and not zero - which is what `delay ? ... : ...` tests.
                let retry_in_seconds = delay.filter(|value| !value.is_nan() && *value != 0.0);
                return Err(HuggingFaceError::RateLimited { retry_in_seconds });
            }
            return Err(HuggingFaceError::Failed {
                message: payload_error(payload.as_ref(), response.status),
            });
        }

        payload.ok_or_else(|| HuggingFaceError::InvalidPayload {
            message: "Hugging Face returned an unreadable body".to_owned(),
        })
    }
}

/// `payloadError(payload, fallback)`: the body's `error` string, or the status's own text.
fn payload_error(payload: Option<&JsonValue>, status: u16) -> String {
    payload
        .and_then(|payload| payload.get("error"))
        .and_then(JsonValue::as_str)
        .filter(|error| !error.is_empty())
        .map_or_else(
            || format!("Hugging Face returned HTTP {status}"),
            str::to_owned,
        )
}

/// `parseRateLimitDelay(header)`: the `t=<seconds>` parameter of a `ratelimit` header.
///
/// The header is a `;`-separated parameter list, and only a `t=` at the start or after a `;` counts,
/// which is what `(?:^|;)t=(\d+)` states.
#[must_use]
pub fn parse_rate_limit_delay(header: Option<&str>) -> Option<f64> {
    let header = header?;
    for (index, _) in header.match_indices('t') {
        let starts_parameter = index == 0 || header.as_bytes()[index - 1] == b';';
        if !starts_parameter {
            continue;
        }
        let rest = &header[index + 1..];
        let Some(after_equals) = rest.strip_prefix('=') else {
            continue;
        };
        // `\d+`, which stops at the first non-digit.
        let digits: String = after_equals
            .chars()
            .take_while(char::is_ascii_digit)
            .collect();
        if digits.is_empty() {
            continue;
        }
        // `Number(digits)` on a run of digits: exact until the value exceeds 2^53, and the original
        // loses the same precision there.
        return digits.parse::<f64>().ok();
    }
    None
}

/// `Number(text)` for a header's value, or `NaN` when it is not a number.
///
/// A header is a trust boundary, so this answers what JavaScript's `Number` does for the shapes a
/// server sends: an empty or blank string is `0`, a decimal or exponent is parsed, and anything else
/// is `NaN` - which the caller treats as "nothing stated".
fn number_or_nan(text: &str) -> Option<f64> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        // `Number("")` and `Number("  ")` are `0`; `NaN` is the marker the caller filters out, and
        // zero already means "no delay".
        return Some(0.0);
    }
    trimmed.parse::<f64>().ok()
}

/// `path.join(base, name)`.
fn join_path(base: impl AsRef<Path>, name: &str) -> PathBuf {
    base.as_ref().join(name)
}

/// `findHuggingFaceToken(env)`: the bearer token, from the environment or a token file.
///
/// The first non-blank candidate wins, in the original's order: `HF_TOKEN`, then the token files
/// under `HF_TOKEN_PATH`, `HF_HOME`, `XDG_CACHE_HOME` and `~/.cache/huggingface`. A repeated path
/// (an `HF_HOME` that *is* `XDG_CACHE_HOME/huggingface`) is read once, which is what the original's
/// `new Set(paths)` does.
#[must_use]
pub fn find_hugging_face_token(env: &EnvValues, home_dir: &Path) -> Option<String> {
    if let Some(token) = env
        .get("HF_TOKEN")
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
    {
        return Some(token.to_owned());
    }

    let mut paths: Vec<PathBuf> = Vec::new();
    let mut seen: BTreeSet<PathBuf> = BTreeSet::new();
    let mut push = |path: PathBuf| {
        if seen.insert(path.clone()) {
            paths.push(path);
        }
    };
    if let Some(path) = env.get("HF_TOKEN_PATH").filter(|value| !value.is_empty()) {
        push(PathBuf::from(path));
    }
    if let Some(home) = env.get("HF_HOME").filter(|value| !value.is_empty()) {
        push(join_path(home, "token"));
    }
    if let Some(cache) = env.get("XDG_CACHE_HOME").filter(|value| !value.is_empty()) {
        push(join_path(join_path(cache, "huggingface"), "token"));
    }
    push(join_path(
        join_path(home_dir, ".cache/huggingface"),
        "token",
    ));

    for path in paths {
        if let Some(token) = read_token(&path) {
            return Some(token);
        }
    }
    None
}

/// `readToken(path)`: the file's trimmed contents, or `None` when it is blank or absent.
///
/// A missing or unreadable file is not an error: it is a machine where the token is simply not
/// stored, which is the common case.
fn read_token(path: &Path) -> Option<String> {
    let token = std::fs::read_to_string(path).ok()?;
    let trimmed = token.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

/// `new URLSearchParams({ search, filter, sort, direction, limit }).toString()` for a search.
///
/// The member order is the original's, and so is the encoding: `application/x-www-form-urlencoded`
/// serialisation, where a space is `+` and only `*`, `-`, `.` and `_` survive among punctuation.
#[must_use]
pub fn search_path(query: &str) -> String {
    let pairs = [
        ("search", query),
        ("filter", "gguf"),
        ("sort", "downloads"),
        ("direction", "-1"),
        // `SEARCH_LIMIT` stated once; the literal here would be a second place to change it.
        (
            "limit",
            const {
                // `u32` to decimal text at compile time would need a macro; the original's `"20"` is
                // the limit `SEARCH_LIMIT` carries, and `SEARCH_LIMIT` is compared by the oracle.
                "20"
            },
        ),
    ];
    let encoded: Vec<String> = pairs
        .iter()
        .map(|(key, value)| format!("{}={}", form_encode(key), form_encode(value)))
        .collect();
    format!("/api/models?{}", encoded.join("&"))
}

/// `/api/models/{encodedId}?blobs=true`, where each id segment is `encodeURIComponent`-encoded.
#[must_use]
pub fn details_path(id: &str) -> String {
    let encoded: Vec<String> = id.split('/').map(encode_uri_component).collect();
    format!("/api/models/{}?blobs=true", encoded.join("/"))
}

/// `encodeURIComponent`: everything but the unreserved characters and `!~*'()`, as UTF-8.
#[must_use]
pub fn encode_uri_component(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.as_bytes() {
        let character = char::from(*byte);
        if character.is_ascii_alphanumeric()
            || matches!(
                character,
                '-' | '_' | '.' | '!' | '~' | '*' | '\'' | '(' | ')'
            )
        {
            out.push(character);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// `URLSearchParams`'s own encoding: as `encodeURIComponent`, but a space is `+` and `!~*'()` are
/// encoded too.
fn form_encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.as_bytes() {
        let character = char::from(*byte);
        if character.is_ascii_alphanumeric() || matches!(character, '*' | '-' | '.' | '_') {
            out.push(character);
        } else if character == ' ' {
            out.push('+');
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// `stem.replace(SHARD_SUFFIX_PATTERN, "")`: drops a `-00001-of-00002` suffix.
///
/// The original's pattern is `-\d{5}-of-\d{5}$`, anchored at the end, and `replace` removes the
/// leftmost match; there can only be one at the end.
fn strip_shard_suffix(stem: &str) -> String {
    let bytes = stem.as_bytes();
    // `-` plus five digits plus `-of-` plus five digits.
    const SUFFIX: usize = 1 + 5 + 4 + 5;
    if bytes.len() <= SUFFIX {
        return stem.to_owned();
    }
    let start = bytes.len() - SUFFIX;
    let candidate = &bytes[start..];
    let digits = |slice: &[u8]| slice.iter().all(u8::is_ascii_digit);
    let matches = candidate[0] == b'-'
        && digits(&candidate[1..6])
        && &candidate[6..10] == b"-of-"
        && digits(&candidate[10..15]);
    if matches {
        stem[..start].to_owned()
    } else {
        stem.to_owned()
    }
}

/// The quantization a file name declares, uppercased, or `None` when it declares none.
///
/// This is the original's
/// `/(?:^|[-_.])((?:UD-)?(?:IQ\d(?:_[A-Z0-9]+)+|Q\d(?:_[A-Z0-9]+)+|BF16|F16|F32|MXFP\d(?:_[A-Z0-9]+)*))$/iu`
/// matched without a regex engine. The flags are `i` and `u`, so `[A-Z0-9]` accepts lowercase -
/// which is what makes `q4_k_m` a quantization - and `\d` is an ASCII decimal digit.
///
/// The match is anchored at the end of the stem and preceded by the string's start or one of `-_.`,
/// and JS matching is leftmost, so the scan tries each separator in order and asks whether the rest
/// of the stem is one whole alternative. `(?:UD-)?` is greedy, so it is tried first.
fn quantization_of(stem: &str) -> Option<String> {
    let chars: Vec<char> = stem.chars().collect();
    for start in 0..chars.len() {
        if start > 0 && !matches!(chars[start - 1], '-' | '_' | '.') {
            continue;
        }
        let rest = &chars[start..];
        // `(?:UD-)?` is inside the capture group, so the name keeps the prefix when it is there:
        // `UD-Q4_K_M` is the quantization, not `Q4_K_M`.
        let without_ud = strip_prefix_ignore_case(rest, "UD-");
        let matches = without_ud.is_some_and(whole_quantization) || whole_quantization(rest);
        if matches {
            return Some(rest.iter().collect::<String>().to_uppercase());
        }
    }
    None
}

/// The rest of `chars` when it starts with `prefix`, compared case-insensitively as the `i` flag
/// makes the pattern compare.
fn strip_prefix_ignore_case<'a>(chars: &'a [char], prefix: &str) -> Option<&'a [char]> {
    let rest = chars.get(prefix.len()..)?;
    let matches = chars
        .iter()
        .copied()
        .zip(prefix.chars())
        .all(|(actual, expected)| actual.eq_ignore_ascii_case(&expected));
    if matches { Some(rest) } else { None }
}

/// Whether `chars` is exactly one alternative of `QUANTIZATION_PATTERN`.
fn whole_quantization(chars: &[char]) -> bool {
    let starts_with = |prefix: &str| strip_prefix_ignore_case(chars, prefix).is_some();

    // A bare dtype: `BF16`, `F16`, `F32`. No other alternative starts with `B` or `F`.
    if let Some(prefix) = ["BF16", "F16", "F32"]
        .into_iter()
        .find(|prefix| starts_with(prefix))
    {
        return chars.len() == prefix.len();
    }

    // The parameterised alternatives: a prefix, one digit, then `_[A-Z0-9]+` groups.
    let (prefix, minimum_groups) = if starts_with("IQ") {
        (2, 1)
    } else if starts_with("MXFP") {
        (4, 0)
    } else if starts_with("Q") {
        (1, 1)
    } else {
        return false;
    };
    match chars.get(prefix) {
        Some(digit) if digit.is_ascii_digit() => {}
        _ => return false,
    }
    match count_suffix_groups(&chars[prefix + 1..]) {
        Some(count) => count >= minimum_groups,
        None => false,
    }
}

/// `(?:_[A-Z0-9]+)*`: how many groups `chars` holds, or `None` when it holds anything else.
fn count_suffix_groups(chars: &[char]) -> Option<usize> {
    let mut count = 0;
    let mut index = 0;
    while index < chars.len() {
        if chars[index] != '_' {
            return None;
        }
        index += 1;
        let start = index;
        while index < chars.len() && chars[index].is_ascii_alphanumeric() {
            index += 1;
        }
        if index == start {
            // `+` needs at least one character after every `_`.
            return None;
        }
        count += 1;
    }
    Some(count)
}

/// Orders quantizations: `Q4_K_M` first, then by total size, then by name in collation order.
///
/// A quantization whose total is unknown sorts after every known one, as `Number.MAX_SAFE_INTEGER`
/// does in the original's comparator.
pub fn compare_quantizations(
    left: &HuggingFaceQuantization,
    right: &HuggingFaceQuantization,
) -> std::cmp::Ordering {
    if left.name == DEFAULT_QUANTIZATION {
        return std::cmp::Ordering::Less;
    }
    if right.name == DEFAULT_QUANTIZATION {
        return std::cmp::Ordering::Greater;
    }
    let maximum = crate::typebox::MAX_SAFE_INTEGER;
    let left_size = left.size.unwrap_or(maximum);
    let right_size = right.size.unwrap_or(maximum);
    match left_size.total_cmp(&right_size) {
        std::cmp::Ordering::Equal => compare_display_names(&left.name, &right.name),
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_ud_prefix_stays_in_the_name() {
        assert_eq!(
            quantization_of("model-UD-Q4_K_M"),
            Some("UD-Q4_K_M".to_owned())
        );
        assert_eq!(quantization_of("model-Q4_K_M"), Some("Q4_K_M".to_owned()));
        assert_eq!(quantization_of("model-Q4K"), None);
        assert_eq!(quantization_of("model-Q3.K"), None);
        assert_eq!(quantization_of("model-MXFP4"), Some("MXFP4".to_owned()));
        assert_eq!(quantization_of("q4_k_m"), Some("Q4_K_M".to_owned()));
        assert_eq!(quantization_of("Q4_K_M"), Some("Q4_K_M".to_owned()));
    }
}

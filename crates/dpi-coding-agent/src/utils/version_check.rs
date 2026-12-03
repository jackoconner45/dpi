// Version comparison and the failure text for the update check.
//
// `utils/version-check.ts` compares the running version with the latest published one. The
// comparison is node-semver's `valid` + `compare` in strict mode, so this module carries a strict
// semver parser and precedence rule instead of a hand-rolled "compare three numbers" shortcut: the
// original answers `undefined` for anything that is not a full `major.minor.patch[-pre][+build]`,
// and that answer decides whether the caller falls back to a plain text comparison.
//
// ## What is not ported, and why
//
// `getLatestPiRelease` issues one HTTPS request to a release endpoint through
// `dpi_ai::http::HttpClient`; `getLatestPiVersion` is the same answer's version string. The request's
// own rules are the original's `fetchWithRetry`: `DPI_OFFLINE` answers without asking, a non-2xx
// status is "no answer" without a retry, and only a transport failure is retried.
//
// `formatVersionCheckError` takes an `unknown` JavaScript error and reads `.message`, `.cause` and
// an `AggregateError`'s `.errors`. The port takes that extracted information as typed input
// ([`VersionCheckError`]); the trust boundary is the transport error, and extracting a message and
// errno codes from it is the caller's job there.

use std::collections::HashSet;

/// The default timeout the update check uses, in milliseconds.
pub const DEFAULT_VERSION_CHECK_TIMEOUT_MS: u64 = 10_000;

/// `node-semver`'s `MAX_LENGTH`: longer version strings are rejected before parsing.
const MAX_LENGTH: usize = 256;

/// `Number.MAX_SAFE_INTEGER`, above which node-semver refuses a version component.
const MAX_SAFE_INTEGER: u64 = 9_007_199_254_740_991;

/// The release the update check reports.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LatestDpiRelease {
    /// The published version.
    pub version: String,
    /// The package that holds it, when the response names one.
    pub package_name: Option<String>,
    /// A note to show beside the version, when the response carries one.
    pub note: Option<String>,
}

/// One cause in a transport error's `cause` chain, as `formatVersionCheckError` reads it.
///
/// A cause is an object; the function reads a string `code` off it and, failing a code, an `Error`
/// message. Both are optional because either may be absent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VersionCheckCause {
    /// The errno code, when the cause carries a string `code`.
    pub code: Option<String>,
    /// The cause's message, when it is an error with one.
    pub message: Option<String>,
}

/// A transport failure, in the shape `formatVersionCheckError` inspects.
///
/// `message` is the root message the original computes: `error.message` when it is non-empty, else
/// `String(error)`. Extracting it from a thrown value is the caller's side of the trust boundary;
/// what this module does with it is the original's formatting.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VersionCheckError {
    /// The top-level message.
    pub message: String,
    /// The causes: `error.cause`, or an `AggregateError`'s `.errors`. Flattened by the caller, since
    /// both reach the formatter as a list.
    pub causes: Vec<VersionCheckCause>,
}

/// The failure text: the root message plus the cause's errno codes or, failing those, its message.
///
/// Codes win over messages because they identify the failure ("ENOTFOUND" says more than
/// "getaddrinfo ENOTFOUND"), and duplicates are collapsed in first-seen order, as the original's
/// `new Set(codes)` does.
#[must_use]
pub fn format_version_check_error(error: &VersionCheckError) -> String {
    let codes: Vec<&str> = {
        let mut seen = HashSet::new();
        error
            .causes
            .iter()
            .filter_map(|cause| cause.code.as_deref())
            .filter(|code| seen.insert(*code))
            .collect()
    };
    if !codes.is_empty() {
        return format!("{} ({})", error.message, codes.join(", "));
    }
    match error
        .causes
        .iter()
        .find_map(|cause| cause.message.as_deref().filter(|text| !text.is_empty()))
    {
        Some(message) => format!("{} (cause: {message})", error.message),
        None => error.message.clone(),
    }
}

/// A parsed version, with node-semver's strict grammar and precedence.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Semver {
    major: u64,
    minor: u64,
    patch: u64,
    prerelease: Vec<Identifier>,
}

/// One prerelease identifier: a number, or letters and hyphens.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Identifier {
    /// All digits, compared as a number.
    Numeric(u64),
    /// Anything else, compared as text.
    Text(String),
}

impl Semver {
    /// The version's text without build metadata, which is how node-semver prints it.
    #[must_use]
    pub fn to_version_string(&self) -> String {
        let mut text = format!("{}.{}.{}", self.major, self.minor, self.patch);
        if !self.prerelease.is_empty() {
            let joined: Vec<String> = self.prerelease.iter().map(Identifier::text).collect();
            text.push('-');
            text.push_str(&joined.join("."));
        }
        text
    }
}

impl Identifier {
    /// The identifier as it appears in a version string.
    fn text(&self) -> String {
        match self {
            Identifier::Numeric(value) => value.to_string(),
            Identifier::Text(text) => text.clone(),
        }
    }

    /// The identifier's place in the precedence order: numbers before text, numbers by value, text
    /// by ASCII.
    fn cmp_precedence(&self, other: &Identifier) -> std::cmp::Ordering {
        use std::cmp::Ordering;
        match (self, other) {
            (Identifier::Numeric(left), Identifier::Numeric(right)) => left.cmp(right),
            (Identifier::Numeric(_), Identifier::Text(_)) => Ordering::Less,
            (Identifier::Text(_), Identifier::Numeric(_)) => Ordering::Greater,
            (Identifier::Text(left), Identifier::Text(right)) => left.cmp(right),
        }
    }
}

/// Parses a strict semver version, as node-semver's `valid` accepts one.
///
/// The grammar is the semver 2.0.0 one with the `v` prefix semver's own regex allows: three
/// dot-separated numbers without leading zeros, an optional `-prerelease`, an optional `+build`.
/// Build metadata is parsed and dropped, because it takes no part in precedence and node-semver's
/// `valid` does not print it.
#[must_use]
pub fn parse_semver(version: &str) -> Option<Semver> {
    let text = version.trim();
    // `version.length > MAX_LENGTH` is checked before trimming in the original; after trimming it
    // is the same string for any input that can parse.
    if text.len() > MAX_LENGTH {
        return None;
    }
    let text = text.strip_prefix('v').unwrap_or(text);

    let (rest, build) = match text.split_once('+') {
        Some((rest, build)) => (rest, Some(build)),
        None => (text, None),
    };
    let (rest, prerelease) = match rest.split_once('-') {
        Some((rest, prerelease)) => (rest, Some(prerelease)),
        None => (rest, None),
    };

    let mut parts = rest.split('.');
    let major = parse_numeric_identifier(parts.next()?)?;
    let minor = parse_numeric_identifier(parts.next()?)?;
    let patch = parse_numeric_identifier(parts.next()?)?;
    if parts.next().is_some() {
        return None;
    }

    let prerelease = match prerelease {
        Some(text) => {
            let mut identifiers = Vec::new();
            for identifier in text.split('.') {
                identifiers.push(parse_prerelease_identifier(identifier)?);
            }
            identifiers
        }
        None => Vec::new(),
    };

    if let Some(build) = build {
        for identifier in build.split('.') {
            if identifier.is_empty()
                || !identifier
                    .chars()
                    .all(|character| character.is_ascii_alphanumeric() || character == '-')
            {
                return None;
            }
        }
    }

    Some(Semver {
        major,
        minor,
        patch,
        prerelease,
    })
}

/// `0|[1-9]\d*`, bounded by `Number.MAX_SAFE_INTEGER`.
fn parse_numeric_identifier(text: &str) -> Option<u64> {
    if text.is_empty() || !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    if text.len() > 1 && text.starts_with('0') {
        return None;
    }
    let value: u64 = text.parse().ok()?;
    (value <= MAX_SAFE_INTEGER).then_some(value)
}

/// `(?:\d*[a-zA-Z-][a-zA-Z0-9-]*)|(?:0|[1-9]\d*)`.
fn parse_prerelease_identifier(text: &str) -> Option<Identifier> {
    if text.is_empty() {
        return None;
    }
    let all_digits = text.bytes().all(|byte| byte.is_ascii_digit());
    if all_digits {
        return parse_numeric_identifier(text).map(Identifier::Numeric);
    }
    let mut characters = text.chars();
    let mut seen_letter_or_hyphen = false;
    for character in characters.by_ref() {
        let allowed = character.is_ascii_alphanumeric() || character == '-';
        if !allowed {
            return None;
        }
        if !character.is_ascii_digit() {
            seen_letter_or_hyphen = true;
            break;
        }
    }
    // The letter or hyphen has to come before any character the loop above has not seen yet, which
    // it has by construction; the rest only needs the allowed set.
    if !seen_letter_or_hyphen {
        return None;
    }
    if !characters.all(|character| character.is_ascii_alphanumeric() || character == '-') {
        return None;
    }
    Some(Identifier::Text(text.to_owned()))
}

/// node-semver's precedence rule, as a three-way comparison.
#[must_use]
pub fn compare_semver(left: &Semver, right: &Semver) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    match left.major.cmp(&right.major) {
        Ordering::Equal => {}
        other => return other,
    }
    match left.minor.cmp(&right.minor) {
        Ordering::Equal => {}
        other => return other,
    }
    match left.patch.cmp(&right.patch) {
        Ordering::Equal => {}
        other => return other,
    }
    match (left.prerelease.is_empty(), right.prerelease.is_empty()) {
        (true, true) => return Ordering::Equal,
        // A version with a prerelease precedes the release itself.
        (false, true) => return Ordering::Less,
        (true, false) => return Ordering::Greater,
        (false, false) => {}
    }
    for (left, right) in left.prerelease.iter().zip(right.prerelease.iter()) {
        match left.cmp_precedence(right) {
            Ordering::Equal => {}
            other => return other,
        }
    }
    left.prerelease.len().cmp(&right.prerelease.len())
}

/// `comparePackageVersions`: `None` when either side is not a valid version.
#[must_use]
pub fn compare_package_versions(left: &str, right: &str) -> Option<i32> {
    let left = parse_semver(left.trim())?;
    let right = parse_semver(right.trim())?;
    Some(match compare_semver(&left, &right) {
        std::cmp::Ordering::Less => -1,
        std::cmp::Ordering::Equal => 0,
        std::cmp::Ordering::Greater => 1,
    })
}

/// `isNewerPackageVersion`: a version comparison when both sides parse, a text comparison when they
/// do not.
///
/// The fallback matters: a locally built `1.7.0-beta.2026` is not a valid semver under the strict
/// grammar if it carries a date-style prerelease with a leading zero, and the check still has to
/// answer something sensible.
#[must_use]
pub fn is_newer_package_version(candidate: &str, current: &str) -> bool {
    match compare_package_versions(candidate, current) {
        Some(comparison) => comparison > 0,
        None => candidate.trim() != current.trim(),
    }
}

/// Where the update check asks for the latest release.
/// dpi has no update service of its own; the check reads this repository's latest GitHub release.
pub const LATEST_VERSION_URL: &str =
    "https://api.github.com/repos/jackoconner45/dpi/releases/latest";

/// How [`get_latest_dpi_release`] makes its request.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LatestReleaseOptions {
    /// The deadline for one attempt, in milliseconds; `None` uses
    /// [`DEFAULT_VERSION_CHECK_TIMEOUT_MS`].
    pub timeout_ms: Option<u64>,
    /// Whether a transport failure is retried twice, the original's `maxRetries: 2`.
    pub retry: bool,
}

/// One attempt's outcome, which decides whether the caller retries.
enum ReleaseAttempt {
    /// A response: the body, whether or not the status was 2xx.
    Answered { ok: bool, body: String },
    /// The request never produced a response.
    Failed,
}

/// `getLatestPiRelease`: the latest published release, or `None` when the endpoint gives no answer.
///
/// `DPI_OFFLINE` answers `None` without a request, a non-2xx status is `None` with no retry, and only
/// a transport failure is retried - the original's `fetchWithRetry(..., { maxRetries })` rules.
pub async fn get_latest_dpi_release(
    client: &dyn dpi_ai::http::HttpClient,
    current_version: &str,
    options: LatestReleaseOptions,
) -> Option<LatestDpiRelease> {
    latest_release(
        client,
        current_version,
        options,
        std::env::var_os("DPI_OFFLINE").is_some(),
    )
    .await
}

/// The lookup with the offline decision taken by the caller, which a test can make without the
/// process's environment.
async fn latest_release(
    client: &dyn dpi_ai::http::HttpClient,
    current_version: &str,
    options: LatestReleaseOptions,
    offline: bool,
) -> Option<LatestDpiRelease> {
    if offline {
        return None;
    }
    let attempts = if options.retry { 3 } else { 1 };
    for attempt in 0..attempts {
        match fetch_latest_release(client, current_version, options.timeout_ms).await {
            ReleaseAttempt::Answered { ok: false, .. } => return None,
            ReleaseAttempt::Answered { body, .. } => return parse_latest_release(&body),
            ReleaseAttempt::Failed if attempt + 1 < attempts => {}
            ReleaseAttempt::Failed => return None,
        }
    }
    None
}

/// `getLatestPiVersion`: the release's version string alone.
pub async fn get_latest_pi_version(
    client: &dyn dpi_ai::http::HttpClient,
    current_version: &str,
    options: LatestReleaseOptions,
) -> Option<String> {
    get_latest_dpi_release(client, current_version, options)
        .await
        .map(|release| release.version)
}

/// One request to [`LATEST_VERSION_URL`], with the original's headers and deadline.
async fn fetch_latest_release(
    client: &dyn dpi_ai::http::HttpClient,
    current_version: &str,
    timeout_ms: Option<u64>,
) -> ReleaseAttempt {
    let mut headers = dpi_ai_core::json::OrderedMap::default();
    headers.insert("accept", "application/json".to_owned());
    headers.insert(
        "user-agent",
        crate::utils::dpi_user_agent::get_dpi_user_agent(current_version, None),
    );
    let request = dpi_ai::http::HttpRequest {
        url: LATEST_VERSION_URL.to_owned(),
        method: "GET".to_owned(),
        headers,
        body: String::new(),
        body_bytes: None,
        timeout: Some(std::time::Duration::from_millis(
            timeout_ms.unwrap_or(DEFAULT_VERSION_CHECK_TIMEOUT_MS),
        )),
        cancel: None,
    };
    let Ok(response) = client.send(request).await else {
        return ReleaseAttempt::Failed;
    };
    let ok = response.is_ok();
    let mut stream = response.body;
    let mut bytes = Vec::new();
    while let Some(chunk) = stream.recv().await {
        match chunk {
            Ok(chunk) => bytes.extend(chunk),
            // A body that breaks mid-stream is "no answer" rather than a retry: the status arrived.
            Err(_) => {
                return ReleaseAttempt::Answered {
                    ok: false,
                    body: String::new(),
                };
            }
        }
    }
    ReleaseAttempt::Answered {
        ok,
        body: String::from_utf8_lossy(&bytes).into_owned(),
    }
}

/// Validates a latest-version response body, the half of `getLatestPiRelease` that does not need a
/// network.
///
/// Two shapes are accepted: dpi's own `{ "version": string, "packageName"?: string, "note"?: string }`
/// and a GitHub release `{ "tag_name": "vX.Y.Z", ... }`. A version that is missing, not a string or
/// blank means "no answer", and the optional members are trimmed and dropped when blank.
#[must_use]
pub fn parse_latest_release(body: &str) -> Option<LatestDpiRelease> {
    let value: serde_json::Value = serde_json::from_str(body).ok()?;
    let github = value.get("tag_name").and_then(serde_json::Value::as_str);
    let version = match github {
        Some(tag) => tag.trim().trim_start_matches('v'),
        None => value.get("version")?.as_str()?.trim(),
    };
    if version.is_empty() {
        return None;
    }
    let optional_text = |key: &str| {
        value
            .get(key)
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(str::to_owned)
    };
    Some(LatestDpiRelease {
        version: version.to_owned(),
        // A GitHub release names no package; the binary in it is dpi's own.
        package_name: optional_text("packageName")
            .or_else(|| github.map(|_| "@dpi/coding-agent".to_owned())),
        note: optional_text("note"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// A client that answers from a script: each call takes the next reply, or fails when none is left.
    struct Scripted {
        replies: Mutex<Vec<ScriptReply>>,
        calls: AtomicUsize,
    }

    enum ScriptReply {
        Status(u16, String),
        Transport,
    }

    impl Scripted {
        fn new(replies: Vec<ScriptReply>) -> Self {
            Self {
                replies: Mutex::new(replies),
                calls: AtomicUsize::new(0),
            }
        }

        fn calls(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }
    }

    #[async_trait::async_trait]
    impl dpi_ai::http::HttpClient for Scripted {
        async fn send(
            &self,
            _request: dpi_ai::http::HttpRequest,
        ) -> Result<dpi_ai::http::HttpResponse, dpi_ai::http::HttpError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let reply = self.replies.lock().expect("script lock").remove(0);
            match reply {
                ScriptReply::Transport => Err(dpi_ai::http::HttpError::Transport(
                    "connection refused".to_owned(),
                )),
                ScriptReply::Status(status, body) => {
                    let (sender, body_stream) = tokio::sync::mpsc::channel(1);
                    let _ = sender.send(Ok(body.into_bytes())).await;
                    drop(sender);
                    Ok(dpi_ai::http::HttpResponse {
                        status,
                        status_text: String::new(),
                        headers: dpi_ai::headers::Headers::default(),
                        body: body_stream,
                    })
                }
            }
        }
    }

    #[tokio::test]
    async fn a_release_body_becomes_the_release() {
        let client = Scripted::new(vec![ScriptReply::Status(
            200,
            r#"{"version":" 1.6.2 ","packageName":"dpi","note":"security fix"}"#.to_owned(),
        )]);
        let release = latest_release(&client, "1.6.1", LatestReleaseOptions::default(), false)
            .await
            .expect("a release");
        assert_eq!(release.version, "1.6.2");
        assert_eq!(release.package_name.as_deref(), Some("dpi"));
        assert_eq!(release.note.as_deref(), Some("security fix"));
    }

    /// A non-2xx answer is "no answer" and is not retried, which is `if (!response.ok) return undefined`.
    #[tokio::test]
    async fn a_refused_status_is_no_answer_and_is_not_retried() {
        let client = Scripted::new(vec![ScriptReply::Status(404, String::new())]);
        let release = latest_release(
            &client,
            "1.6.1",
            LatestReleaseOptions {
                timeout_ms: None,
                retry: true,
            },
            false,
        )
        .await;
        assert!(release.is_none());
        assert_eq!(client.calls(), 1);
    }

    /// Only a transport failure is retried, and the retry budget is the original's `maxRetries: 2`.
    #[tokio::test]
    async fn a_transport_failure_is_retried_twice() {
        let client = Scripted::new(vec![
            ScriptReply::Transport,
            ScriptReply::Transport,
            ScriptReply::Status(200, r#"{"version":"2.0.0"}"#.to_owned()),
        ]);
        let release = latest_release(
            &client,
            "1.6.1",
            LatestReleaseOptions {
                timeout_ms: None,
                retry: true,
            },
            false,
        )
        .await
        .expect("the third attempt answers");
        assert_eq!(release.version, "2.0.0");
        assert_eq!(client.calls(), 3);
    }

    /// Without the retry flag one attempt is all there is.
    #[tokio::test]
    async fn one_attempt_without_the_retry_flag() {
        let client = Scripted::new(vec![ScriptReply::Transport]);
        assert!(
            latest_release(&client, "1.6.1", LatestReleaseOptions::default(), false)
                .await
                .is_none()
        );
        assert_eq!(client.calls(), 1);
    }

    /// `DPI_OFFLINE` answers without asking, so no request is made.
    #[tokio::test]
    async fn offline_makes_no_request() {
        let client = Scripted::new(vec![ScriptReply::Status(
            200,
            r#"{"version":"9.0.0"}"#.to_owned(),
        )]);
        assert!(
            latest_release(&client, "1.6.1", LatestReleaseOptions::default(), true)
                .await
                .is_none()
        );
        assert_eq!(client.calls(), 0);
    }

    #[test]
    fn a_missing_patch_is_not_a_version() {
        assert!(parse_semver("1.2").is_none());
        assert!(parse_semver("1.2.3.4").is_none());
        assert!(parse_semver("01.2.3").is_none());
        assert!(parse_semver("v1.2.3").is_some());
    }

    #[test]
    fn build_metadata_is_dropped_from_the_version_text() {
        assert_eq!(
            parse_semver("1.2.3+build.5").map(|version| version.to_version_string()),
            Some("1.2.3".to_owned())
        );
    }

    #[test]
    fn a_prerelease_precedes_its_release() {
        assert_eq!(compare_package_versions("1.2.3-rc.1", "1.2.3"), Some(-1));
        assert_eq!(
            compare_package_versions("1.2.3-alpha", "1.2.3-beta"),
            Some(-1)
        );
        assert_eq!(
            compare_package_versions("1.2.3-alpha.1", "1.2.3-alpha"),
            Some(1)
        );
        assert_eq!(compare_package_versions("1.2.3-1", "1.2.3-alpha"), Some(-1));
    }

    #[test]
    fn an_invalid_version_falls_back_to_text() {
        assert_eq!(compare_package_versions("nonsense", "1.0.0"), None);
        assert!(is_newer_package_version("2.0.0", "1.0.0"));
        assert!(is_newer_package_version("build-b", "build-a"));
        assert!(!is_newer_package_version("1.0.0", "1.0.0"));
    }

    #[test]
    fn error_codes_win_over_messages_and_repeat_once() {
        let error = VersionCheckError {
            message: "fetch failed".to_owned(),
            causes: vec![
                VersionCheckCause {
                    code: Some("ENOTFOUND".to_owned()),
                    message: Some("getaddrinfo ENOTFOUND".to_owned()),
                },
                VersionCheckCause {
                    code: Some("ENOTFOUND".to_owned()),
                    message: None,
                },
                VersionCheckCause {
                    code: None,
                    message: Some("ignored".to_owned()),
                },
            ],
        };
        assert_eq!(
            format_version_check_error(&error),
            "fetch failed (ENOTFOUND)"
        );
    }

    #[test]
    fn a_cause_message_is_used_when_no_code_is_present() {
        let error = VersionCheckError {
            message: "fetch failed".to_owned(),
            causes: vec![VersionCheckCause {
                code: None,
                message: Some("socket hang up".to_owned()),
            }],
        };
        assert_eq!(
            format_version_check_error(&error),
            "fetch failed (cause: socket hang up)"
        );
    }

    #[test]
    fn a_release_body_is_trimmed_and_blank_members_dropped() {
        let release = parse_latest_release(
            r#"{"version":" 1.6.2 ","packageName":"@dpi/coding-agent","note":"  "}"#,
        )
        .expect("a version is present");
        assert_eq!(release.version, "1.6.2");
        assert_eq!(release.package_name.as_deref(), Some("@dpi/coding-agent"));
        assert_eq!(release.note, None);
        assert_eq!(parse_latest_release(r#"{"version":"  "}"#), None);
    }
}

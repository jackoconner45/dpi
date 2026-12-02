// What a bug report may carry: the redaction, the file bundle, and the archive's name.
//
// `core/bug-report.ts` builds a report from a live session: the environment, the model and provider,
// the extension list, the settings, the failed assistant turns and, optionally, the transcript. Most
// of that needs modules this crate does not carry (the model runtime, the session manager, the
// extension registry, compaction's summarizer), so this port is the part that is both self-contained
// and security-relevant: what must never leave the machine.
//
// Ported: [`is_sensitive_key`], [`redact_url`], [`redact_json_value`], [`bug_report_files`],
// [`bug_report_archive_file_name`] and [`write_bug_report_archive`], plus the two constants the
// transcript and the schema are keyed by.
//
// Not ported, and why:
//
//   * `collectBugReportMetadata` and `collectBugReportDiagnostics` read a live session - its model,
//     settings, extensions, crash log and transcript. Every one of those types exists in this crate
//     now (`core::model_runtime`, `settings_manager`, `core::extensions`, `core::crash_log`,
//     `session_manager`), so what is missing is the assembly over a session handle, which no caller
//     does yet: `/bug` in the interactive host is not mounted (`docs/REMAINING.md`).
//   * `generateBugReportSummary` asks the session's model for a report through `completeSummarization`
//     and the `StreamFn` boundary; the transport exists (`cli::session_builder::provider_stream`), the
//     call does not.
//   * `writeBugReportArchive` is here, but its compression is a stored-block DEFLATE stream; see
//     `zip.rs` for that deviation.

use std::path::Path;

use dpi_ai_core::json_pretty::to_json_pretty_text;
use dpi_ai_core::{JsonObject, JsonValue};
use url::Url;

use crate::utils::zip::{DosDateTime, ZipEntry, write_zip_archive};

/// The custom transcript entry type a bug report is recorded under.
pub const BUG_REPORT_CUSTOM_ENTRY_TYPE: &str = "dpi.bug-report";

/// The metadata schema version this port writes.
pub const BUG_REPORT_SCHEMA_VERSION: u32 = 1;

/// What replaces a secret.
pub const REDACTED: &str = "<redacted>";

/// One file of a report bundle.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BugReportFile {
    /// The file's name in the archive and the upload.
    pub name: String,
    /// The `Content-Type` an upload would send.
    pub content_type: &'static str,
    /// The file's text.
    pub data: String,
}

/// The parts of a report that are shared by the archive and the upload.
///
/// `metadata` and `diagnostics` are already-built JSON documents: their construction needs the
/// unported collectors named in the module docs, and keeping them as values means the file layout
/// and the redaction can be ported without those types.
#[derive(Clone, Debug, PartialEq)]
pub struct BugReportBundle {
    /// `report.json`'s content.
    pub metadata: JsonValue,
    /// `diagnostics.json`'s content.
    pub diagnostics: JsonValue,
    /// The transcript, when the user shared it.
    pub session_jsonl: Option<String>,
    /// The model-written summary, when the transcript was not shared.
    pub summary: Option<String>,
}

/// Whether a settings key names something that must not leave the machine.
///
/// The original's regex is `(?:^|[-_])(api[-_]?key|secret|token|password|passwd|credential|
/// authorization|cookie)(?:$|[-_])`, case-insensitive, applied to the key with `camelCase` split into
/// `snake_case` first - so `apiKey`, `api_key` and `api-key` are all recognised, and so is a segment
/// of a longer `x-api-key-header`.
#[must_use]
pub fn is_sensitive_key(key: &str) -> bool {
    let snake = split_camel_case(key);
    let lowered = snake.to_ascii_lowercase();
    let bytes = lowered.as_bytes();

    for start in 0..bytes.len() {
        if start > 0 && bytes[start - 1] != b'-' && bytes[start - 1] != b'_' {
            continue;
        }
        for token in [
            "secret",
            "token",
            "password",
            "passwd",
            "credential",
            "authorization",
            "cookie",
        ] {
            if let Some(end) = match_token(bytes, start, token)
                && is_boundary(bytes, end)
            {
                return true;
            }
        }
        // `api[-_]?key`: the api key's three spellings.
        if let Some(mut end) = match_token(bytes, start, "api") {
            if bytes.get(end) == Some(&b'_') || bytes.get(end) == Some(&b'-') {
                end += 1;
            }
            if let Some(end) = match_token(bytes, end, "key")
                && is_boundary(bytes, end)
            {
                return true;
            }
        }
    }
    false
}

/// `key.replace(/([a-z0-9])([A-Z])/g, "$1_$2")`.
fn split_camel_case(key: &str) -> String {
    let mut out = String::with_capacity(key.len() + 4);
    let mut previous: Option<char> = None;
    for character in key.chars() {
        if let Some(previous) = previous
            && (previous.is_ascii_lowercase() || previous.is_ascii_digit())
            && character.is_ascii_uppercase()
        {
            out.push('_');
        }
        out.push(character);
        previous = Some(character);
    }
    out
}

/// Matches a lowercase token at `start`, returning the index just past it.
fn match_token(bytes: &[u8], start: usize, token: &str) -> Option<usize> {
    let token = token.as_bytes();
    let end = start.checked_add(token.len())?;
    (bytes.get(start..end)? == token).then_some(end)
}

/// Whether the token ends the key or is followed by another separator.
fn is_boundary(bytes: &[u8], index: usize) -> bool {
    match bytes.get(index) {
        None => true,
        Some(byte) => *byte == b'-' || *byte == b'_',
    }
}

/// Strips credentials and secret-looking query parameters from a URL.
///
/// A nested scheme (`git+https:https://...`, which a proxy setting may carry) is unwrapped first and
/// its inner URL redacted; anything that does not parse is returned unchanged, because a string that
/// is not a URL cannot be a URL with credentials in it.
#[must_use]
pub fn redact_url(value: &str) -> String {
    if let Some((scheme, rest)) = nested_scheme(value) {
        return format!("{scheme}{}", redact_url(rest));
    }

    let Ok(mut url) = Url::parse(value) else {
        return value.to_owned();
    };

    let mut changed = false;
    if !url.username().is_empty() || url.password().is_some_and(|password| !password.is_empty()) {
        let _ = url.set_username("");
        let _ = url.set_password(None);
        changed = true;
    }

    let pairs: Vec<(String, String)> = url
        .query_pairs()
        .map(|(key, value)| (key.into_owned(), value.into_owned()))
        .collect();
    if pairs.iter().any(|(key, _)| is_sensitive_key(key)) {
        let mut rebuilt: Vec<(String, String)> = Vec::with_capacity(pairs.len());
        let mut seen: Vec<&str> = Vec::new();
        for (key, value) in &pairs {
            if is_sensitive_key(key) {
                if seen.contains(&key.as_str()) {
                    // `URLSearchParams.set` collapses duplicates.
                    continue;
                }
                seen.push(key);
                rebuilt.push((key.clone(), REDACTED.to_owned()));
            } else {
                rebuilt.push((key.clone(), value.clone()));
            }
        }
        url.query_pairs_mut().clear().extend_pairs(rebuilt);
        changed = true;
    }

    if changed {
        url.to_string()
    } else {
        value.to_owned()
    }
}

/// The scheme of a `scheme:scheme://...` value, and the part after it.
fn nested_scheme(value: &str) -> Option<(&str, &str)> {
    let colon = value.find(':')?;
    if !is_scheme(&value[..colon]) {
        return None;
    }
    let rest = &value[colon + 1..];
    let inner_colon = rest.find(':')?;
    if !is_scheme(&rest[..inner_colon]) || !rest[inner_colon + 1..].starts_with("//") {
        return None;
    }
    Some((&value[..=colon], rest))
}

/// `[a-z][a-z0-9+.-]*`, already lowercased by the caller's parse.
fn is_scheme(text: &str) -> bool {
    let mut characters = text.chars();
    match characters.next() {
        Some(first) if first.is_ascii_alphabetic() => {}
        _ => return false,
    }
    characters
        .all(|character| character.is_ascii_alphanumeric() || matches!(character, '+' | '.' | '-'))
}

/// Copies a JSON value, replacing credentials wherever they appear.
///
/// Object keys are checked as well as values, because a settings document may hold
/// `{"apiKey": "..."}`; strings anywhere else are passed through [`redact_url`], since a base URL may
/// carry its own credentials.
#[must_use]
pub fn redact_json_value(value: &JsonValue) -> JsonValue {
    match value {
        JsonValue::Object(object) => {
            let mut out = JsonObject::new();
            for (key, child) in object.iter_in_property_order() {
                if !child.is_null() && is_sensitive_key(key) {
                    out.insert(key, REDACTED);
                } else {
                    out.insert(key, redact_json_value(child));
                }
            }
            JsonValue::Object(out)
        }
        JsonValue::Array(items) => JsonValue::Array(items.iter().map(redact_json_value).collect()),
        JsonValue::String(text) => JsonValue::String(redact_url(text)),
        other => other.clone(),
    }
}

/// The files a report is shared as, in the original's order.
#[must_use]
pub fn bug_report_files(bundle: &BugReportBundle) -> Vec<BugReportFile> {
    let mut files = vec![
        BugReportFile {
            name: "report.json".to_owned(),
            content_type: "application/json",
            data: format!("{}\n", to_json_pretty_text(&bundle.metadata)),
        },
        BugReportFile {
            name: "diagnostics.json".to_owned(),
            content_type: "application/json",
            data: format!("{}\n", to_json_pretty_text(&bundle.diagnostics)),
        },
    ];
    if let Some(session) = &bundle.session_jsonl {
        files.push(BugReportFile {
            name: "session.jsonl".to_owned(),
            content_type: "application/x-ndjson",
            data: session.clone(),
        });
    }
    if let Some(summary) = &bundle.summary {
        files.push(BugReportFile {
            name: "summary.md".to_owned(),
            content_type: "text/markdown",
            data: if summary.ends_with('\n') {
                summary.clone()
            } else {
                format!("{summary}\n")
            },
        });
    }
    files
}

/// The archive's file name for a report id.
#[must_use]
pub fn bug_report_archive_file_name(id: &str) -> String {
    format!("dpi-bug-report-{id}.zip")
}

/// Writes a report's archive.
///
/// # Errors
///
/// Any failure to create or write the file.
pub fn write_bug_report_archive(
    bundle: &BugReportBundle,
    path: &Path,
    modified: DosDateTime,
) -> std::io::Result<()> {
    let entries: Vec<ZipEntry> = bug_report_files(bundle)
        .into_iter()
        .map(|file| ZipEntry::text(file.name, file.data))
        .collect();
    write_zip_archive(path, &entries, modified)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_three_spellings_of_an_api_key_are_recognised() {
        assert!(is_sensitive_key("apiKey"));
        assert!(is_sensitive_key("api_key"));
        assert!(is_sensitive_key("api-key"));
        assert!(is_sensitive_key("x-api-key-header"));
        assert!(is_sensitive_key("OPENAI_API_KEY"));
    }

    #[test]
    fn ordinary_keys_are_not_secrets() {
        assert!(!is_sensitive_key("name"));
        assert!(!is_sensitive_key("tokenizer"));
        assert!(!is_sensitive_key("api"));
        assert!(!is_sensitive_key("monkey"));
    }

    #[test]
    fn credentials_leave_the_url() {
        assert_eq!(
            redact_url("https://user:secret@example.com/path"),
            "https://example.com/path"
        );
        assert_eq!(
            redact_url("https://example.com/x?api_key=abc&foo=1"),
            "https://example.com/x?api_key=%3Credacted%3E&foo=1"
        );
    }

    #[test]
    fn an_untouched_url_is_returned_verbatim() {
        // Not re-serialized: the original returns the input when nothing changed.
        let url = "https://example.com/a%20b?x=1&x=2";
        assert_eq!(redact_url(url), url);
    }

    #[test]
    fn a_nested_scheme_is_unwrapped() {
        assert_eq!(
            redact_url("proxy:https://user:pw@example.com/x"),
            "proxy:https://example.com/x"
        );
    }

    #[test]
    fn json_values_are_redacted_at_every_depth() {
        let value = JsonValue::parse(
            r#"{"settings":{"apiKey":"sk","baseUrl":"https://u:p@h/x"},"list":["https://h/?token=t"],"keep":3}"#,
        )
        .expect("valid JSON");
        let redacted = redact_json_value(&value);
        let text = redacted.to_json_text();
        assert!(!text.contains("sk"), "{text}");
        assert!(!text.contains("u:p"), "{text}");
        assert!(!text.contains("token=t"), "{text}");
        assert!(text.contains("<redacted>"), "{text}");
        assert!(text.contains("\"keep\":3"), "{text}");
    }

    #[test]
    fn the_bundle_lists_report_then_summary() {
        let bundle = BugReportBundle {
            metadata: JsonValue::parse(r#"{"schemaVersion":1}"#).expect("JSON"),
            diagnostics: JsonValue::parse(r#"{}"#).expect("JSON"),
            session_jsonl: None,
            summary: Some("## What went wrong".to_owned()),
        };
        let files = bug_report_files(&bundle);
        let names: Vec<&str> = files.iter().map(|file| file.name.as_str()).collect();
        assert_eq!(names, ["report.json", "diagnostics.json", "summary.md"]);
        assert_eq!(files[0].data, "{\n  \"schemaVersion\": 1\n}\n");
        assert_eq!(files[2].data, "## What went wrong\n");
        assert_eq!(
            bug_report_archive_file_name("0192f0"),
            "dpi-bug-report-0192f0.zip"
        );
    }
}

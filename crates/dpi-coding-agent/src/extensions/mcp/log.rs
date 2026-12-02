// The log MCP servers write with `notifications/message`, appended to `mcp.log`.
//
// `extensions/mcp/log.ts`. Several pi processes may log to the same file, so every message is one
// append, and the file is rotated to `mcp.log.1` once it passes [`MAX_LOG_BYTES`].
//
// ## Why the timestamp is an argument
//
// The original's `formatMcpLogMessage` takes a `Date` that defaults to `new Date()`, and the class
// calls it with the default. This crate's convention is that a clock belongs to the host, so
// [`format_mcp_log_message`] takes milliseconds since the epoch and [`McpServerLog::write`] takes the
// instant it writes at. A test then asserts an exact line instead of pinning the process's clock.
//
// ## Object key order
//
// A message's `data` object is logged with the key order the [`JsonValue`] holds. A notification
// arrives through dpi-mcp, whose params are `serde_json` values, and this workspace's `serde_json`
// maps sort keys; a server that sends `{"b":1,"a":2}` is therefore logged as `{"a":2,"b":1}`. The
// alternative is `preserve_order` on the workspace's `serde_json`, which changes another crate's
// byte-exact fixtures, so the deviation stands and is stated here.
//
// ## Why errors are swallowed
//
// Logging is best effort in the original: a full disk or a read-only directory must not fail a tool
// call. Every write result here is dropped for the same reason, and [`McpServerLog`] keeps its cached
// size only when the write succeeded.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use dpi_ai_core::JsonValue;

/// The size at which the log is rotated.
pub const MAX_LOG_BYTES: u64 = 5 * 1024 * 1024;

/// One `notifications/message` from `server` as a log line, with continuation lines indented.
///
/// `params` is the notification's `params`, which the protocol types as an object; a value that is
/// not an object is logged as the message's `data`, which is what the original does with one.
///
/// `now_ms` is milliseconds since the epoch, and the line's timestamp is its ISO 8601 form.
#[must_use]
pub fn format_mcp_log_message(server: &str, params: &JsonValue, now_ms: i64) -> String {
    let message = match params.as_object() {
        Some(object) => object.clone(),
        None => {
            let mut object = dpi_ai_core::JsonObject::new();
            object.insert("data", params.clone());
            object
        }
    };
    let level = message
        .get("level")
        .and_then(JsonValue::as_str)
        .unwrap_or("info");
    let logger = match message.get("logger").and_then(JsonValue::as_str) {
        Some(logger) if !logger.is_empty() => format!(" {logger}:"),
        _ => String::new(),
    };
    // A message with no `data` logs the literal `undefined`: `String(undefined)` is what
    // `JSON.stringify(undefined) ?? String(undefined)` produces, and it is what a reader of the log
    // would otherwise have to guess.
    let text = match message.get("data") {
        Some(data) => indent_continuation_lines(&format_data(data)),
        None => "undefined".to_string(),
    };
    format!(
        "{} [{server}] {level}{logger} {text}\n",
        iso_timestamp(now_ms)
    )
}

/// `text.replace(/\r?\n/g, "\n    ")`: every line break, and the four spaces after it.
///
/// One pass, not two: replacing `\r\n` and then `\n` would indent the newlines the first replacement
/// just wrote.
fn indent_continuation_lines(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(index) = rest.find('\n') {
        let line = &rest[..index];
        out.push_str(line.strip_suffix('\r').unwrap_or(line));
        out.push_str("\n    ");
        rest = &rest[index + 1..];
    }
    out.push_str(rest);
    out
}

/// `String(data)` for a string, `JSON.stringify(data)` for anything else.
fn format_data(data: &JsonValue) -> String {
    match data {
        JsonValue::String(text) => text.clone(),
        other => other.to_json_text(),
    }
}

/// The ISO 8601 form of a millisecond timestamp, as `Date.prototype.toISOString` writes it.
///
/// `YYYY-MM-DDTHH:mm:ss.sssZ`, in UTC. A negative instant is before 1970 and stays valid; a year above
/// 9999 is written with the sign and six digits, which is what the ECMAScript form specifies and what
/// the original would produce, since it calls the engine's `toISOString`.
#[must_use]
pub fn iso_timestamp(now_ms: i64) -> String {
    // Euclidean division keeps the day and the time of day in the same sign for an instant before
    // 1970, where truncating division would round both toward zero and shift the time by a day.
    let days = now_ms.div_euclid(86_400_000);
    let millis_of_day = now_ms.rem_euclid(86_400_000);
    let (year, month, day) = civil_from_days(days);
    let hour = millis_of_day / 3_600_000;
    let minute = millis_of_day % 3_600_000 / 60_000;
    let second = millis_of_day % 60_000 / 1000;
    let millisecond = millis_of_day % 1000;
    let year_text = if (0..=9999).contains(&year) {
        format!("{year:04}")
    } else {
        format!("{}{:06}", if year < 0 { '-' } else { '+' }, year.abs())
    };
    format!("{year_text}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{millisecond:03}Z")
}

/// The proleptic-Gregorian date of a count of days since 1970-01-01.
///
/// Howard Hinnant's `civil_from_days`, which is exact for every year the format can print.
fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let shifted = days + 719_468;
    let era = shifted.div_euclid(146_097);
    let day_of_era = shifted.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_index = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_index + 2) / 5 + 1;
    let month = if month_index < 10 {
        month_index + 3
    } else {
        month_index - 9
    };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

/// Appends server log messages to one file.
///
/// Several processes may write to the same file, so each message is one append of one line. The
/// cached size is behind a mutex because the original keeps it in an instance field, and a caller may
/// share one log across tasks.
#[derive(Debug)]
pub struct McpServerLog {
    /// The file the messages are appended to.
    pub path: PathBuf,
    size: Mutex<Option<u64>>,
}

impl McpServerLog {
    /// A log at `path`.
    #[must_use]
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            size: Mutex::new(None),
        }
    }

    /// Appends one `notifications/message` from `server`, written at `now_ms`.
    ///
    /// A write error is ignored: logging must not break a tool.
    pub fn write(&self, server: &str, params: &JsonValue, now_ms: i64) {
        let line = format_mcp_log_message(server, params, now_ms);
        let mut size = self.size.lock().expect("mcp log size lock");
        if size.is_none() {
            if let Some(parent) = self.path.parent() {
                let _ = fs::create_dir_all(parent);
            }
            *size = Some(self.current_size());
        }
        if size.is_some_and(|current| current > MAX_LOG_BYTES) {
            // Another process may have rotated the file already, so the size is read again before
            // renaming: without that check a second process would rotate a fresh file away.
            if self.current_size() > MAX_LOG_BYTES {
                let _ = fs::rename(&self.path, rotated_path(&self.path));
            }
            *size = Some(self.current_size());
        }
        let appended = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
            .and_then(|mut file| file.write_all(line.as_bytes()));
        if appended.is_ok() {
            let current = size.unwrap_or(0);
            *size = Some(current + line.len() as u64);
        }
    }

    /// The file's size now, or zero when it cannot be read.
    fn current_size(&self) -> u64 {
        fs::metadata(&self.path).map(|meta| meta.len()).unwrap_or(0)
    }
}

/// The path a full log is rotated to: its own name with `.1` appended.
fn rotated_path(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(".1");
    PathBuf::from(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn params(text: &str) -> JsonValue {
        JsonValue::parse(text).expect("valid JSON")
    }

    #[test]
    fn a_line_carries_the_timestamp_the_server_and_the_level() {
        assert_eq!(
            format_mcp_log_message(
                "docs",
                &params(r#"{"level":"warning","logger":"fetcher","data":"took long"}"#),
                0
            ),
            "1970-01-01T00:00:00.000Z [docs] warning fetcher: took long\n"
        );
    }

    #[test]
    fn a_missing_level_is_info_and_a_missing_logger_is_absent() {
        assert_eq!(
            format_mcp_log_message("s", &params(r#"{"data":{"a":1}}"#), 1_731_000_000_000),
            "2024-11-07T17:20:00.000Z [s] info {\"a\":1}\n"
        );
    }

    #[test]
    fn continuation_lines_are_indented_and_crlf_is_one_break() {
        assert_eq!(
            format_mcp_log_message("s", &params(r#"{"data":"a\nb"}"#), 0),
            "1970-01-01T00:00:00.000Z [s] info a\n    b\n"
        );
        assert_eq!(
            format_mcp_log_message("s", &params(r#"{"data":"a\r\nb"}"#), 0),
            "1970-01-01T00:00:00.000Z [s] info a\n    b\n"
        );
    }

    #[test]
    fn a_non_object_params_is_logged_as_data() {
        assert_eq!(
            format_mcp_log_message("s", &params(r#""just text""#), 0),
            "1970-01-01T00:00:00.000Z [s] info just text\n"
        );
    }

    #[test]
    fn timestamps_are_the_iso_form_including_before_the_epoch() {
        assert_eq!(iso_timestamp(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(iso_timestamp(1_731_000_000_000), "2024-11-07T17:20:00.000Z");
        assert_eq!(iso_timestamp(-1), "1969-12-31T23:59:59.999Z");
        assert_eq!(iso_timestamp(1_709_164_800_000), "2024-02-29T00:00:00.000Z");
        assert_eq!(
            iso_timestamp(253_402_300_799_999),
            "9999-12-31T23:59:59.999Z"
        );
        // The ECMAScript expanded form: a sign and six year digits.
        assert_eq!(
            iso_timestamp(253_402_300_800_000),
            "+010000-01-01T00:00:00.000Z"
        );
    }

    #[test]
    fn a_full_log_is_rotated_and_the_next_message_starts_a_new_file() {
        let dir = std::env::temp_dir().join(format!("dpi-mcp-log-{}", std::process::id()));
        let path = dir.join("mcp.log");
        let log = McpServerLog::new(&path);
        log.write("s", &params(r#"{"data":"one"}"#), 0);
        assert!(fs::read_to_string(&path).expect("written").contains("one"));
        // Pretend the file grew past the limit; the cached size is what rotation reads first.
        fs::write(&path, vec![b'x'; (MAX_LOG_BYTES + 1) as usize]).expect("padded");
        let log_again = McpServerLog::new(&path);
        log_again.write("s", &params(r#"{"data":"two"}"#), 0);
        assert!(rotated_path(&path).exists(), "the full file was rotated");
        let current = fs::read_to_string(&path).expect("a new file");
        assert!(current.contains("two"));
        assert!(!current.contains("one"));
        let _ = fs::remove_dir_all(&dir);
    }
}

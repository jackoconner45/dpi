// Chord's one error type, ChordError, with its codes and reasons; and PluginError, what a plugin throws
// to give its callers a code of its own. The code and reason table is the link protocol's.
//
// The original's `ChordError` is one class with a `code` and a `reason`, and a conditional type makes
// the pairing check at compile time: `invalid` requires a reason, `contract_mismatch` may carry only
// `updating`, and a code with no reasons cannot carry one. A Rust type can express that directly, so
// [`ChordError`] is a tagged union over the code, and a pairing the wire refuses cannot be built:
//
// ```
// # use chord::data::{ChordError, ChordErrorKind, InvalidReason};
// let error = ChordError::invalid(InvalidReason::Args, "args/x: expected string", None);
// assert_eq!(error.code(), "invalid");
// ```
//
// The wire form is [`ChordError::to_json`] and [`ChordError::from_json`]. `from_json` checks the
// envelope only - a known code, a reason allowed for it, a string message, no other keys - which is the
// original's rule for an error rebuilt from a link.

use std::fmt;
use std::rc::Rc;

use dpi_schema::Value as JsonValue;
use dpi_schema::json::stringify;

/// The link protocol's version, announced in `hello` (design §22).
///
/// A peer of another version is refused at its hello. Changing a message, a wire format or the error
/// table below bumps it.
pub const PROTOCOL_VERSION: u32 = 2;

/// The reason an `invalid` error carries. `invalid` is the one code that requires one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum InvalidReason {
    /// A method's arguments failed their schema.
    Args,
    /// A get's params failed the contract's schema.
    Params,
    /// A call names a member the bound version has not.
    Member,
    /// An address's params failed its host kind's schema, or a `hostAddress` placed elsewhere.
    HostAddress,
    /// A transaction or a `watch` was started inside another's commit step.
    Reentrant,
    /// A read happened after a bulk write, which changes what a transaction's reads see.
    ReadAfterBulk,
    /// A dependency cycle was found during activation.
    Cycle,
}

impl InvalidReason {
    /// The reason as the wire spells it.
    pub fn as_str(self) -> &'static str {
        match self {
            InvalidReason::Args => "args",
            InvalidReason::Params => "params",
            InvalidReason::Member => "member",
            InvalidReason::HostAddress => "host_address",
            InvalidReason::Reentrant => "reentrant",
            InvalidReason::ReadAfterBulk => "read_after_bulk",
            InvalidReason::Cycle => "cycle",
        }
    }

    /// The reason a wire string names, if it names one.
    pub fn from_wire(text: &str) -> Option<InvalidReason> {
        Some(match text {
            "args" => InvalidReason::Args,
            "params" => InvalidReason::Params,
            "member" => InvalidReason::Member,
            "host_address" => InvalidReason::HostAddress,
            "reentrant" => InvalidReason::Reentrant,
            "read_after_bulk" => InvalidReason::ReadAfterBulk,
            "cycle" => InvalidReason::Cycle,
            _ => return None,
        })
    }
}

/// The reason a `contract_mismatch` error carries, when it has one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ContractMismatchReason {
    /// The name is served, but not at a version this consumer can bind: another host's reload heals it.
    Updating,
}

impl ContractMismatchReason {
    /// The reason as the wire spells it.
    pub fn as_str(self) -> &'static str {
        match self {
            ContractMismatchReason::Updating => "updating",
        }
    }

    /// The reason a wire string names, if it names one.
    pub fn from_wire(text: &str) -> Option<ContractMismatchReason> {
        match text {
            "updating" => Some(ContractMismatchReason::Updating),
            _ => None,
        }
    }
}

/// The reason a `forbidden` error carries, when it has one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ForbiddenReason {
    /// The caller's authority was revoked: a reason of its own, so a UI can say "access revoked".
    Revoked,
}

impl ForbiddenReason {
    /// The reason as the wire spells it.
    pub fn as_str(self) -> &'static str {
        match self {
            ForbiddenReason::Revoked => "revoked",
        }
    }

    /// The reason a wire string names, if it names one.
    pub fn from_wire(text: &str) -> Option<ForbiddenReason> {
        match text {
            "revoked" => Some(ForbiddenReason::Revoked),
            _ => None,
        }
    }
}

/// The reason a `released` error carries, when it has one. A holder's own release carries none.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ReleasedReason {
    /// The object ended.
    Ended,
    /// Its host, store or native closed.
    Closed,
    /// It was used after the call or run it belonged to had settled.
    Settled,
    /// An old handle was used after a migration.
    Version,
    /// A transaction was cut at the seal.
    Discarded,
}

impl ReleasedReason {
    /// The reason as the wire spells it.
    pub fn as_str(self) -> &'static str {
        match self {
            ReleasedReason::Ended => "ended",
            ReleasedReason::Closed => "closed",
            ReleasedReason::Settled => "settled",
            ReleasedReason::Version => "version",
            ReleasedReason::Discarded => "discarded",
        }
    }

    /// The reason a wire string names, if it names one.
    pub fn from_wire(text: &str) -> Option<ReleasedReason> {
        Some(match text {
            "ended" => ReleasedReason::Ended,
            "closed" => ReleasedReason::Closed,
            "settled" => ReleasedReason::Settled,
            "version" => ReleasedReason::Version,
            "discarded" => ReleasedReason::Discarded,
            _ => return None,
        })
    }
}

/// The reason a `too_large` error carries, when it has one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TooLargeReason {
    /// One part of a message was past the link's limit; the hold or call it belongs to fails.
    Part,
}

impl TooLargeReason {
    /// The reason as the wire spells it.
    pub fn as_str(self) -> &'static str {
        match self {
            TooLargeReason::Part => "part",
        }
    }

    /// The reason a wire string names, if it names one.
    pub fn from_wire(text: &str) -> Option<TooLargeReason> {
        match text {
            "part" => Some(TooLargeReason::Part),
            _ => None,
        }
    }
}

/// The reason an `unavailable` error carries, when it has one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum UnavailableReason {
    /// Another transaction holds the object's line.
    Locked,
    /// A call waited for its reference to load, and its park deadline ran out.
    ParkTimeout,
    /// A job's concurrency limit is reached.
    Busy,
    /// The store stopped; a reopen is the app's.
    StorageFailed,
    /// A registry no plugin serves here.
    Undeclared,
    /// Waiting for a dependency refused for its version: another host's reload heals it.
    Version,
    /// Old work waiting on its own drain during a reload.
    ReloadCycle,
}

impl UnavailableReason {
    /// The reason as the wire spells it.
    pub fn as_str(self) -> &'static str {
        match self {
            UnavailableReason::Locked => "locked",
            UnavailableReason::ParkTimeout => "park_timeout",
            UnavailableReason::Busy => "busy",
            UnavailableReason::StorageFailed => "storage_failed",
            UnavailableReason::Undeclared => "undeclared",
            UnavailableReason::Version => "version",
            UnavailableReason::ReloadCycle => "reload_cycle",
        }
    }

    /// The reason a wire string names, if it names one.
    pub fn from_wire(text: &str) -> Option<UnavailableReason> {
        Some(match text {
            "locked" => UnavailableReason::Locked,
            "park_timeout" => UnavailableReason::ParkTimeout,
            "busy" => UnavailableReason::Busy,
            "storage_failed" => UnavailableReason::StorageFailed,
            "undeclared" => UnavailableReason::Undeclared,
            "version" => UnavailableReason::Version,
            "reload_cycle" => UnavailableReason::ReloadCycle,
            _ => return None,
        })
    }
}

/// One code of the error table, with its reason where it has one.
///
/// The variants are the original's `CHORD_ERROR_REASONS` table, one variant per code and reason, so a
/// reason a code does not allow cannot be carried. `gone`, `not_ready` and `aborted` have no variants
/// of their own: they are the lone variant of their code, in [`ChordError`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ChordErrorKind {
    /// The caller's input failed a check.
    Invalid(InvalidReason),
    /// The name is served, but at a version or with a fingerprint this consumer does not fit.
    ContractMismatch(Option<ContractMismatchReason>),
    /// A principal, an `authorize` or an admission refused the caller.
    Forbidden(Option<ForbiddenReason>),
    /// The object a hold names has ended.
    Gone,
    /// A reference, a document or a context is not usable yet.
    NotReady,
    /// The thing that was used has ended, closed, settled, migrated or been discarded.
    Released(Option<ReleasedReason>),
    /// A part of a message was past the link's limit.
    TooLarge(Option<TooLargeReason>),
    /// Nothing serves what the request names, or it is busy, locked or storage has failed.
    Unavailable(Option<UnavailableReason>),
    /// The caller cancelled.
    Aborted,
}

impl ChordErrorKind {
    /// The code as the wire spells it.
    pub fn code(&self) -> &'static str {
        match self {
            ChordErrorKind::Invalid(_) => "invalid",
            ChordErrorKind::ContractMismatch(_) => "contract_mismatch",
            ChordErrorKind::Forbidden(_) => "forbidden",
            ChordErrorKind::Gone => "gone",
            ChordErrorKind::NotReady => "not_ready",
            ChordErrorKind::Released(_) => "released",
            ChordErrorKind::TooLarge(_) => "too_large",
            ChordErrorKind::Unavailable(_) => "unavailable",
            ChordErrorKind::Aborted => "aborted",
        }
    }

    /// The reason as the wire spells it, if this kind has one.
    pub fn reason(&self) -> Option<&'static str> {
        match self {
            ChordErrorKind::Invalid(reason) => Some(reason.as_str()),
            ChordErrorKind::ContractMismatch(reason) => reason.map(ContractMismatchReason::as_str),
            ChordErrorKind::Forbidden(reason) => reason.map(ForbiddenReason::as_str),
            ChordErrorKind::Released(reason) => reason.map(ReleasedReason::as_str),
            ChordErrorKind::TooLarge(reason) => reason.map(TooLargeReason::as_str),
            ChordErrorKind::Unavailable(reason) => reason.map(UnavailableReason::as_str),
            ChordErrorKind::Gone | ChordErrorKind::NotReady | ChordErrorKind::Aborted => None,
        }
    }
}

/// A Chord failure: a code, its reason where the code has one, a message and optional JSON details.
///
/// The original's `ChordError` also carries a stack and a cause, and neither crosses a link. Here a
/// cause is not kept either: a caller that needs one wraps it in its own type, and an error built for
/// the wire has nothing to keep. That is what the original's `stackless` constructor is for, and here
/// every constructor is that one.
#[derive(Clone, Debug, PartialEq)]
#[allow(clippy::derive_partial_eq_without_eq)]
pub struct ChordError {
    kind: ChordErrorKind,
    message: String,
    details: Option<Rc<JsonValue>>,
}

impl ChordError {
    /// An error from its parts.
    pub fn new(
        kind: ChordErrorKind,
        message: impl Into<String>,
        details: Option<JsonValue>,
    ) -> ChordError {
        ChordError {
            kind,
            message: message.into(),
            details: details.map(Rc::new),
        }
    }

    /// An `invalid` error with its reason: what a plugin throws for arguments or params it refuses.
    pub fn invalid(
        reason: InvalidReason,
        message: impl Into<String>,
        details: Option<JsonValue>,
    ) -> ChordError {
        ChordError::new(ChordErrorKind::Invalid(reason), message, details)
    }

    /// A `forbidden` error without a reason: what a plugin or an `authorize` throws for a refused
    /// principal (`revoked` is Chord's own).
    pub fn forbidden(message: impl Into<String>, details: Option<JsonValue>) -> ChordError {
        ChordError::new(ChordErrorKind::Forbidden(None), message, details)
    }

    /// An `unavailable` error without a reason: a request the host cannot answer now.
    pub fn unavailable(message: impl Into<String>) -> ChordError {
        ChordError::new(ChordErrorKind::Unavailable(None), message, None)
    }

    /// An `aborted` error: the caller cancelled.
    pub fn aborted(message: impl Into<String>) -> ChordError {
        ChordError::new(ChordErrorKind::Aborted, message, None)
    }

    /// The code, as the wire spells it.
    pub fn code(&self) -> &'static str {
        self.kind.code()
    }

    /// The reason, as the wire spells it, if this error has one.
    pub fn reason(&self) -> Option<&'static str> {
        self.kind.reason()
    }

    /// The code and its reason.
    pub fn kind(&self) -> &ChordErrorKind {
        &self.kind
    }

    /// The message.
    pub fn message(&self) -> &str {
        &self.message
    }

    /// The JSON details, kept by reference.
    pub fn details(&self) -> Option<&JsonValue> {
        self.details.as_deref()
    }

    /// The wire form: `{ code, reason?, message, details? }`, with absent fields left out.
    ///
    /// Stack and cause never cross a link, which is why the original's `toJSON` omits them.
    pub fn to_json(&self) -> JsonValue {
        let mut entries: Vec<(Rc<str>, JsonValue)> =
            vec![(Rc::from("code"), JsonValue::string(self.kind.code()))];
        if let Some(reason) = self.kind.reason() {
            entries.push((Rc::from("reason"), JsonValue::string(reason)));
        }
        entries.push((
            Rc::from("message"),
            JsonValue::string(self.message.as_str()),
        ));
        if let Some(details) = &self.details {
            entries.push((Rc::from("details"), (**details).clone()));
        }
        JsonValue::object(entries)
    }

    /// Rebuilds an error from a link. Checks the envelope only: a known code, a reason allowed for it
    /// (`invalid` requires one), a string message, no other keys. `details` is kept by reference.
    ///
    /// `Err` is a protocol error: a malformed envelope, which the original reports by throwing a plain
    /// `Error` whose message names the problem.
    pub fn from_json(raw: &JsonValue) -> Result<ChordError, String> {
        let object = match raw {
            JsonValue::Object(object) => object,
            _ => return Err("Invalid ChordError JSON: not an object".into()),
        };
        for (key, _) in object.iter() {
            if !matches!(&**key, "code" | "reason" | "message" | "details") {
                return Err(format!("Invalid ChordError JSON: unknown key \"{key}\""));
            }
        }
        let code = object.get("code").and_then(JsonValue::as_str);
        let Some(code) = code else {
            return Err("Invalid ChordError JSON: unknown code".into());
        };
        let reason: Option<&str> = match object.get("reason") {
            Some(JsonValue::String(text)) => Some(text),
            Some(_) => {
                return Err(format!(
                    "Invalid ChordError JSON: reason not allowed for {code}"
                ));
            }
            None => None,
        };
        let message = match object.get("message") {
            Some(JsonValue::String(text)) => (**text).to_string(),
            _ => return Err("Invalid ChordError JSON: message is not a string".into()),
        };
        let details = object.get("details").cloned();
        let kind = parse_kind(code, reason)?;
        Ok(ChordError::new(kind, message, details))
    }
}

/// The kind a wire code and reason name, or why they do not pair.
fn parse_kind(code: &str, reason: Option<&str>) -> Result<ChordErrorKind, String> {
    let refused = || format!("Invalid ChordError JSON: reason not allowed for {code}");
    let with = |allowed: Option<&str>, want: &str| match reason {
        None => Ok(false),
        Some(text) if text == want && allowed.is_some() => Ok(true),
        Some(_) => Err(refused()),
    };
    let no_reason = |kind: ChordErrorKind| match reason {
        None => Ok(kind),
        Some(_) => Err(refused()),
    };
    match code {
        "invalid" => match reason.and_then(InvalidReason::from_wire) {
            Some(reason) => Ok(ChordErrorKind::Invalid(reason)),
            None => Err(refused()),
        },
        "contract_mismatch" => {
            if with(Some("updating"), "updating")? {
                Ok(ChordErrorKind::ContractMismatch(Some(
                    ContractMismatchReason::Updating,
                )))
            } else {
                Ok(ChordErrorKind::ContractMismatch(None))
            }
        }
        "forbidden" => {
            if with(Some("revoked"), "revoked")? {
                Ok(ChordErrorKind::Forbidden(Some(ForbiddenReason::Revoked)))
            } else {
                Ok(ChordErrorKind::Forbidden(None))
            }
        }
        "gone" => no_reason(ChordErrorKind::Gone),
        "not_ready" => no_reason(ChordErrorKind::NotReady),
        "released" => match reason {
            None => Ok(ChordErrorKind::Released(None)),
            Some(text) => ReleasedReason::from_wire(text)
                .map(|reason| ChordErrorKind::Released(Some(reason)))
                .ok_or_else(refused),
        },
        "too_large" => {
            if with(Some("part"), "part")? {
                Ok(ChordErrorKind::TooLarge(Some(TooLargeReason::Part)))
            } else {
                Ok(ChordErrorKind::TooLarge(None))
            }
        }
        "unavailable" => match reason {
            None => Ok(ChordErrorKind::Unavailable(None)),
            Some(text) => UnavailableReason::from_wire(text)
                .map(|reason| ChordErrorKind::Unavailable(Some(reason)))
                .ok_or_else(refused),
        },
        "aborted" => no_reason(ChordErrorKind::Aborted),
        _ => Err("Invalid ChordError JSON: unknown code".into()),
    }
}

impl fmt::Display for ChordError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for ChordError {}

/// Whether `error` is a ChordError, optionally with `code`.
///
/// The original's `isChordError(error, code?)`. A code names the error's kind without its reason, so
/// `is_chord_error(&error, "forbidden")` is true of a revoked and a plain denial alike.
pub fn is_chord_error(error: &ChordError, code: Option<&str>) -> bool {
    code.is_none_or(|code| error.code() == code)
}

/// `error` itself when it is a ChordError, otherwise an `unavailable` error naming `label`.
///
/// The original keeps the original value as its cause; here the cause's message is the only part the
/// error can carry, so an error type that is not a `ChordError` is named by its `Display`.
pub fn as_chord_error<E: fmt::Display>(error: E, label: &str) -> ChordError {
    ChordError::unavailable(format!("{label}: {error}"))
}

/// An error a plugin throws for its callers: its own code, a message and JSON details.
///
/// Only these cross a link (never a stack or a cause), and a plugin error never uses a Chord code.
#[derive(Clone, Debug, PartialEq)]
#[allow(clippy::derive_partial_eq_without_eq)]
pub struct PluginError {
    /// The plugin's own code.
    pub code: String,
    /// The message its caller sees.
    pub message: String,
    /// JSON details, by reference.
    pub details: Option<Rc<JsonValue>>,
}

impl PluginError {
    /// An error with a plugin's own code.
    pub fn new(
        code: impl Into<String>,
        message: impl Into<String>,
        details: Option<JsonValue>,
    ) -> PluginError {
        PluginError {
            code: code.into(),
            message: message.into(),
            details: details.map(Rc::new),
        }
    }
}

impl fmt::Display for PluginError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for PluginError {}

/// An `invalid` error with the given reason: a plugin throws it for arguments or params it refuses.
pub fn invalid(
    reason: InvalidReason,
    message: impl Into<String>,
    details: Option<JsonValue>,
) -> ChordError {
    ChordError::invalid(reason, message, details)
}

/// A `forbidden` error without a reason: what a plugin or an `authorize` throws for a refused principal.
pub fn forbidden(message: impl Into<String>, details: Option<JsonValue>) -> ChordError {
    ChordError::forbidden(message, details)
}

/// A stringify of the wire form, for a test that pins field order.
#[doc(hidden)]
pub fn wire_text(error: &ChordError) -> String {
    stringify(&error.to_json())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pins_the_error_table() {
        // Every code with the reasons it may carry (design §5, "Errors"). A change here is a link
        // protocol change, so the test pins the table rather than comparing it with itself.
        let table = [
            (
                "invalid",
                &[
                    "args",
                    "params",
                    "member",
                    "host_address",
                    "reentrant",
                    "read_after_bulk",
                    "cycle",
                ][..],
            ),
            ("contract_mismatch", &["updating"][..]),
            ("forbidden", &["revoked"][..]),
            ("gone", &[][..]),
            ("not_ready", &[][..]),
            (
                "released",
                &["ended", "closed", "settled", "version", "discarded"][..],
            ),
            ("too_large", &["part"][..]),
            (
                "unavailable",
                &[
                    "locked",
                    "park_timeout",
                    "busy",
                    "storage_failed",
                    "undeclared",
                    "version",
                    "reload_cycle",
                ][..],
            ),
            ("aborted", &[][..]),
        ];
        // Each reason of every code parses to its kind and prints back, which is the round trip the
        // wire needs.
        for (code, reasons) in table {
            if reasons.is_empty() {
                let json = JsonValue::object([
                    (Rc::from("code"), JsonValue::string(code)),
                    (Rc::from("message"), JsonValue::string("m")),
                ]);
                let error = ChordError::from_json(&json).expect("a code with no reason");
                assert_eq!(error.code(), code);
                assert_eq!(error.reason(), None);
                continue;
            }
            for reason in reasons {
                let json = JsonValue::object([
                    (Rc::from("code"), JsonValue::string(code)),
                    (Rc::from("reason"), JsonValue::string(*reason)),
                    (Rc::from("message"), JsonValue::string("m")),
                ]);
                let error = ChordError::from_json(&json).expect("a known reason");
                assert_eq!(error.code(), code);
                assert_eq!(error.reason(), Some(*reason));
            }
        }
        assert_eq!(PROTOCOL_VERSION, 2);
    }

    #[test]
    fn refuses_invalid_without_a_reason_and_a_reason_it_cannot_carry() {
        let no_reason = JsonValue::object([
            (Rc::from("code"), JsonValue::string("invalid")),
            (Rc::from("message"), JsonValue::string("m")),
        ]);
        assert!(ChordError::from_json(&no_reason).is_err());
        let wrong = JsonValue::object([
            (Rc::from("code"), JsonValue::string("gone")),
            (Rc::from("reason"), JsonValue::string("args")),
            (Rc::from("message"), JsonValue::string("m")),
        ]);
        assert!(ChordError::from_json(&wrong).is_err());
        let unknown = JsonValue::object([
            (Rc::from("code"), JsonValue::string("nope")),
            (Rc::from("message"), JsonValue::string("m")),
        ]);
        assert!(ChordError::from_json(&unknown).is_err());
        let extra = JsonValue::object([
            (Rc::from("code"), JsonValue::string("gone")),
            (Rc::from("message"), JsonValue::string("m")),
            (Rc::from("stack"), JsonValue::string("s")),
        ]);
        assert!(ChordError::from_json(&extra).is_err());
    }

    #[test]
    fn writes_the_wire_envelope_in_order() {
        let error = ChordError::invalid(InvalidReason::Args, "args/x: expected string", None);
        assert_eq!(
            wire_text(&error),
            r#"{"code":"invalid","reason":"args","message":"args/x: expected string"}"#
        );
        let released = ChordError::new(ChordErrorKind::Released(None), "released", None);
        assert_eq!(
            wire_text(&released),
            r#"{"code":"released","message":"released"}"#
        );
    }

    #[test]
    fn details_survive_a_round_trip() {
        let details = JsonValue::object([(Rc::from("message"), JsonValue::string("nope"))]);
        let error = ChordError::new(
            ChordErrorKind::Forbidden(None),
            "forbidden",
            Some(details.clone()),
        );
        let rebuilt = ChordError::from_json(&error.to_json()).expect("its own envelope");
        assert_eq!(rebuilt, error);
        assert_eq!(rebuilt.details(), Some(&details));
    }
}

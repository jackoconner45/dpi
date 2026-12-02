// Failure causes: why an object or a request is failed, and the one `waiting` message a parked
// dependent shows.
//
// The kind comes from the failing stage, never from the error code (design §6, "Failed"):
//
// * `transient` - the object's own effect failed (an open, a follow): it is retried with a backoff.
// * `broken` - its own code, a cycle or authority: only a trigger retries it.
// * `waiting` - not its fault: no provider, no fitting version, a dependency that failed. Woken by an
//   event, never by a timer.
// * `denied` - an admission refused the caller: woken by the decision.
//
// [`waiting_for`] builds the `waiting` cause of a dependent parked on `blocker`, whose message is
// always `waiting for <blocker>: <root cause>`. The fixed shape is what makes a ring of waiting
// attempts settle after one round: each message names the root cause past every `waiting for ...: `,
// so two attempts passing the cause round reach the same text.

use crate::data::errors::{ChordError, as_chord_error};

/// Why an object, or a request, is failed; the kind comes from the failing stage, never from the error
/// code.
#[derive(Clone, Debug, PartialEq)]
// A cause holds a `ChordError`, whose details are plain JSON: `PartialEq`, not `Eq`.
#[allow(clippy::derive_partial_eq_without_eq)]
pub enum FailureCause {
    /// The object's own effect failed: retried with a backoff per identity.
    Transient(ChordError),
    /// Its own code, a cycle or an authority: retried by a trigger only.
    Broken(ChordError),
    /// Not its fault: no provider, no fitting version, a dependency that failed.
    Waiting(ChordError),
    /// Its admission, a dependency's or a route's refused the caller: no backoff, woken by the decision.
    Denied(ChordError),
}

impl FailureCause {
    /// The cause's error.
    pub fn error(&self) -> &ChordError {
        match self {
            FailureCause::Transient(error)
            | FailureCause::Broken(error)
            | FailureCause::Waiting(error)
            | FailureCause::Denied(error) => error,
        }
    }

    /// The kind, as the wire spells it: `transient`, `broken`, `waiting` or `denied`.
    pub fn kind(&self) -> &'static str {
        match self {
            FailureCause::Transient(_) => "transient",
            FailureCause::Broken(_) => "broken",
            FailureCause::Waiting(_) => "waiting",
            FailureCause::Denied(_) => "denied",
        }
    }

    /// Whether a temporary failure backs off into a retry: only `transient` does.
    pub fn backs_off(&self) -> bool {
        matches!(self, FailureCause::Transient(_))
    }

    /// The wire form: `{ kind, error }`, the error as [`ChordError::to_json`] writes it.
    pub fn to_json(&self) -> dpi_schema::Value {
        dpi_schema::Value::object([
            (
                std::rc::Rc::from("kind"),
                dpi_schema::Value::string(self.kind()),
            ),
            (std::rc::Rc::from("error"), self.error().to_json()),
        ])
    }
}

/// A value thrown by an open: broken when it came from [`broken`], transient otherwise.
///
/// The original's `broken(cause)` wraps a value so an `open` can say "this configuration is wrong,
/// do not retry". Here it is a distinct error type, and [`open_failure`] reads it.
#[derive(Debug)]
pub struct BrokenOpen {
    /// The value that was marked broken: its message is all the failure carries.
    pub cause: String,
}

/// Marks an open's failure as broken (bad configuration): `throw broken(error)`.
pub fn broken<E: std::fmt::Display>(cause: E) -> BrokenOpen {
    BrokenOpen {
        cause: cause.to_string(),
    }
}

impl std::fmt::Display for BrokenOpen {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.cause)
    }
}

impl std::error::Error for BrokenOpen {}

/// The cause of a value thrown by an open: broken when it is a [`BrokenOpen`], transient otherwise.
pub fn open_failure(thrown: Box<dyn std::error::Error>, label: &str) -> FailureCause {
    match thrown.downcast::<BrokenOpen>() {
        Ok(broken) => FailureCause::Broken(as_chord_error(broken, label)),
        Err(error) => FailureCause::Transient(as_chord_error(error, label)),
    }
}

/// The longest message a `waiting` cause of a dependent carries: telemetry's rule for error messages.
const MESSAGE_LIMIT: usize = 500;

/// How a dependent's message names its blocker: the nearest one first.
const PREFIX: &str = "waiting for ";

/// The separator after a blocker's label.
const SEPARATOR: &str = ": ";

/// The marker of a clipped label or root.
const CLIPPED: &str = "…";

/// The most of the 500 characters the root cause takes when both are long: the nearest blocker keeps
/// the rest.
const ROOT_LIMIT: usize = 320;

/// The `waiting` cause of a dependent parked on `blocker`, which failed with `error`.
///
/// Its message is always `waiting for <blocker>: <root cause>`, the root found through any
/// `waiting for ...: ` of `error`'s message, so a ring of waiting attempts passing causes round
/// reaches the same message after one round; within 500 characters, the label clipped first, the root
/// only past its share. `error` is its cause.
pub fn waiting_for(blocker: &str, error: &ChordError) -> FailureCause {
    let mut root = root_message(error.message());
    let mut label = blocker.to_string();
    let room = MESSAGE_LIMIT - PREFIX.len() - SEPARATOR.len();
    if label.chars().count() + root.chars().count() > room {
        let root_room = ROOT_LIMIT.max(room.saturating_sub(label.chars().count()));
        if root.chars().count() > root_room {
            root = clipped(&root, root_room);
        }
        if label.chars().count() + root.chars().count() > room {
            label = clipped(&label, room.saturating_sub(root.chars().count()));
        }
    }
    let message = format!("{PREFIX}{label}{SEPARATOR}{root}");
    // A version refusal, here or along the chain, keeps its reason: it heals with another host's
    // reload.
    let version = error.code() == "contract_mismatch"
        || (error.code() == "unavailable" && error.reason() == Some("version"));
    let kind = if version {
        crate::data::errors::ChordErrorKind::Unavailable(Some(
            crate::data::errors::UnavailableReason::Version,
        ))
    } else {
        crate::data::errors::ChordErrorKind::Unavailable(None)
    };
    FailureCause::Waiting(ChordError::new(kind, message, None))
}

/// `text` within `length` characters, clipped with `…` when longer.
fn clipped(text: &str, length: usize) -> String {
    if text.chars().count() <= length {
        return text.to_string();
    }
    let kept: String = text.chars().take(length.saturating_sub(1)).collect();
    format!("{kept}{CLIPPED}")
}

/// The root cause in a `waiting for X: root` message: past every leading `waiting for ...: `.
fn root_message(message: &str) -> String {
    let mut rest = message;
    while let Some(after_prefix) = rest.strip_prefix(PREFIX) {
        let Some(end) = after_prefix.find(SEPARATOR) else {
            break;
        };
        rest = &after_prefix[end + SEPARATOR.len()..];
    }
    rest.to_string()
}

/// Whether two failure causes say the same: kind, code, reason, message and details.
///
/// A wake compares causes by value, and a denial's message for the person (design §15 §2) is one of
/// the fields that matters.
pub fn same_cause(a: &FailureCause, b: &FailureCause) -> bool {
    let left = a.error();
    let right = b.error();
    a.kind() == b.kind()
        && left.code() == right.code()
        && left.reason() == right.reason()
        && left.message() == right.message()
        && same_details(left.details(), right.details())
}

/// Details are rare and small (JSON): compared only when there are some, and never by hashing text.
fn same_details(left: Option<&dpi_schema::Value>, right: Option<&dpi_schema::Value>) -> bool {
    match (left, right) {
        (None, None) => true,
        (Some(left), Some(right)) => left == right,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::data::errors::{ChordErrorKind, UnavailableReason};

    #[test]
    fn a_waiting_cause_names_its_blocker_and_the_root_cause() {
        let inner = ChordError::new(ChordErrorKind::Gone, "Notes{1}: the object ended", None);
        let cause = waiting_for("Catalog{}", &inner);
        assert_eq!(cause.kind(), "waiting");
        assert_eq!(
            cause.error().message(),
            "waiting for Catalog{}: Notes{1}: the object ended"
        );
    }

    #[test]
    fn the_root_cause_is_found_past_every_waiting_message() {
        let root = ChordError::unavailable("no provider");
        let middle = waiting_for("B", &root);
        let outer = waiting_for("A", middle.error());
        assert_eq!(outer.error().message(), "waiting for A: no provider");
    }

    #[test]
    fn a_version_refusal_keeps_its_reason_through_the_chain() {
        let refused = ChordError::new(
            ChordErrorKind::ContractMismatch(Some(
                crate::data::errors::ContractMismatchReason::Updating,
            )),
            "Notes v2 is not accepted",
            None,
        );
        let cause = waiting_for("Notes{}", &refused);
        assert_eq!(cause.error().code(), "unavailable");
        assert_eq!(cause.error().reason(), Some("version"));
    }

    #[test]
    fn a_long_message_stays_within_five_hundred_characters() {
        let blocker = "x".repeat(400);
        let error = ChordError::unavailable("y".repeat(400));
        let cause = waiting_for(&blocker, &error);
        assert!(cause.error().message().chars().count() <= MESSAGE_LIMIT);
        let message = cause.error().message();
        assert!(message.starts_with("waiting for x"));
        assert!(message.contains('…'));
    }

    #[test]
    fn causes_compare_by_kind_code_reason_message_and_details() {
        let first = waiting_for("A", &ChordError::unavailable("no provider"));
        let second = waiting_for("A", &ChordError::unavailable("no provider"));
        assert!(same_cause(&first, &second));
        let other = waiting_for("A", &ChordError::unavailable("another provider"));
        assert!(!same_cause(&first, &other));
        let broken = FailureCause::Broken(ChordError::unavailable("no provider"));
        assert!(!same_cause(&first, &broken));
    }

    #[test]
    fn a_broken_open_is_broken_and_another_throw_is_transient() {
        let broken = open_failure(Box::new(broken("bad config")), "opening");
        assert_eq!(broken.kind(), "broken");
        let transient = open_failure(Box::new(std::io::Error::other("disk")), "opening");
        assert_eq!(transient.kind(), "transient");
        assert_eq!(transient.error().code(), "unavailable");
        assert_eq!(transient.error().message(), "opening: disk");
    }

    #[test]
    fn a_waiting_cause_does_not_back_off() {
        let cause = waiting_for("A", &ChordError::unavailable("no provider"));
        assert!(!cause.backs_off());
        assert!(FailureCause::Transient(ChordError::unavailable("x")).backs_off());
    }

    #[test]
    fn a_present_reason_is_named() {
        let cause = FailureCause::Transient(ChordError::unavailable("x"));
        assert_eq!(
            cause
                .to_json()
                .get("kind")
                .and_then(dpi_schema::Value::as_str),
            Some("transient")
        );
        let reason = UnavailableReason::Version.as_str();
        assert_eq!(reason, "version");
    }
}

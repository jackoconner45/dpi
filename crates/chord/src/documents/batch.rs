// The batch: one commit's adoptions, then one frame per changed address, then nothing until the next
// commit.
//
// The original is `src/state/batch.ts` (one per host). This is the subset the documents layer needs:
// the reentrancy flag and the list of changed addresses. What the state slice adds on top (derives
// marked dirty, framed links' flushes, deferred changes) is not here.
//
// The one structural difference: the original's batch holds the changed *sources* and calls
// `deliver()` on each. A Rust source is a field of the slot that owns it, so the batch records the
// address it changed by name and key and the documents layer delivers it. The rule the original
// keeps is unchanged: an address is listed once per commit, in the order it first changed, and its
// frame is delivered after every adoption of the commit ran.

use std::cell::{Cell, RefCell};

use crate::data::{ChordError, InvalidReason};
use crate::documents::error::DocumentError;

/// One document address a commit changed: the definition's name and the document's key (`""` for a
/// singleton).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct AddressId {
    /// The definition's name.
    pub name: String,
    /// The document's key; empty for a singleton.
    pub key: String,
}

impl AddressId {
    /// The address of `name`'s document at `key`.
    pub fn new(name: impl Into<String>, key: impl Into<String>) -> AddressId {
        AddressId {
            name: name.into(),
            key: key.into(),
        }
    }
}

/// A commit's reentrancy flag and the addresses it changed.
#[derive(Default)]
pub struct Batch {
    running: Cell<bool>,
    changed: RefCell<Vec<AddressId>>,
}

impl Batch {
    /// An idle batch.
    pub fn new() -> Batch {
        Batch::default()
    }

    /// Whether a commit's adoption runs now: a change made inside it lands in this batch.
    pub fn running(&self) -> bool {
        self.running.get()
    }

    /// Throws `invalid/reentrant` inside a commit: `operation` may not run during adoptions.
    pub fn assert_outside(&self, operation: &str) -> Result<(), DocumentError> {
        if !self.running.get() {
            return Ok(());
        }
        Err(DocumentError::from(ChordError::invalid(
            InvalidReason::Reentrant,
            format!("{operation} inside a commit or a derive compute"),
            None,
        )))
    }

    /// Runs `work` with reentrant calls refused; nests.
    pub fn run<T>(&self, work: impl FnOnce() -> T) -> T {
        let outer = self.running.replace(true);
        let result = work();
        self.running.set(outer);
        result
    }

    /// Lists `address` as changed by the current commit, once.
    pub fn changed(&self, address: AddressId) {
        let mut changed = self.changed.borrow_mut();
        if !changed.contains(&address) {
            changed.push(address);
        }
    }

    /// Takes the addresses the current commit changed, in the order they first changed.
    pub fn take_changed(&self) -> Vec<AddressId> {
        std::mem::take(&mut *self.changed.borrow_mut())
    }

    /// Drops every listed address, as a failed delivery does.
    pub fn clear(&self) {
        self.changed.borrow_mut().clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_address_is_listed_once_in_the_order_it_first_changed() {
        let batch = Batch::new();
        batch.changed(AddressId::new("a", ""));
        batch.changed(AddressId::new("b", "k"));
        batch.changed(AddressId::new("a", ""));
        assert_eq!(
            batch.take_changed(),
            vec![AddressId::new("a", ""), AddressId::new("b", "k")]
        );
        // Taken, so a second commit starts empty.
        assert!(batch.take_changed().is_empty());
    }

    #[test]
    fn a_call_inside_a_commit_is_refused_as_reentrant_and_nests() {
        let batch = Batch::new();
        assert!(batch.assert_outside("tx").is_ok());
        batch.run(|| {
            let error = batch.assert_outside("tx").expect_err("reentrant");
            assert_eq!(error.code(), Some("invalid"));
            assert_eq!(error.reason(), Some("reentrant"));
            // Nested commits are allowed: a change inside an adoption lands in this batch.
            batch.run(|| assert!(batch.assert_outside("watch").is_err()));
        });
        assert!(batch.assert_outside("tx").is_ok());
        assert!(!batch.running());
    }
}

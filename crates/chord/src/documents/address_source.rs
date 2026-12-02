// Watchable document addresses: the frames a source that follows one address gets, and the watches it
// fans them out to.
//
// The original is `src/documents/address-source.ts` on top of `src/state/watchable.ts`. A change
// arrives with its ops, a write over another base as a root replacement, a retirement as a root
// replacement of `initial()` with the `retired` flag, and a document created after a retirement in the
// same batch as one root replacement with the flag.
//
// ## Why `Rc`
//
// The original's `AddressSource` *is* the slot's `Source`, so a derive over a document holds the very
// object that changes. Rust cannot share a slot's field by ownership, so an address source lives behind
// an `Rc` the slot keeps and every reader clones: same value, same dependents, same watches. Its
// pending frame (the ops and the retired flag) is interior-mutable for the same reason.

use std::cell::RefCell;
use std::rc::Rc;

use dpi_schema::Value as JsonValue;

use crate::context::Context;
use crate::delta::{Op, Prepared};
use crate::documents::error::DocumentError;
use crate::state::batch::{Batch, Delivered};
use crate::state::dependents::Dependents;
use crate::state::watchable::{Readable, Source, WatchHandle, WatchStart};

/// A source following one document address: its value, its watches, its dependents and one batch's
/// pending frame.
pub struct AddressSource {
    /// The value its readers and watches see, and the derives reading it.
    source: Source,
    /// The current batch's frame: the ops and whether the document was retired. Kept only while
    /// watched, as the original keeps them.
    frame: RefCell<FrameOps>,
}

impl AddressSource {
    /// An `Rc`-held address source on `batch`, reading `value`.
    ///
    /// It carries no address of its own: the slot that owns it knows which document it follows, and
    /// the frame it delivers needs nothing else.
    pub fn new(batch: Rc<Batch>, value: JsonValue) -> Rc<AddressSource> {
        Rc::new(AddressSource {
            source: Source::new(batch, value),
            frame: RefCell::new(FrameOps::default()),
        })
    }

    /// The source every reader shares: its value, dependents and watches.
    pub fn source(&self) -> &Source {
        &self.source
    }

    /// The value the address reads now.
    pub fn value(&self) -> JsonValue {
        self.source.value()
    }

    /// Replaces the value a reader sees, without a frame.
    pub fn set_value(&self, value: JsonValue) {
        self.source.set_value(value);
    }

    /// Whether a watch follows this address.
    pub fn watched(&self) -> bool {
        self.source.watched()
    }

    /// A watch of this address, starting at `value`; `invalid/reentrant` refuses it inside a commit.
    pub fn open_watch(
        &self,
        value: JsonValue,
        context: &Context,
    ) -> Result<WatchHandle, DocumentError> {
        self.source.open_watch(&WatchStart::Value(value), context)
    }

    /// A commit wrote the document, whose value read `before`: the frame carries the prepared change's
    /// ops, or a root replacement when the draft started from another base or the document was retired
    /// earlier in the batch.
    pub fn written(&self, this: &Rc<dyn Delivered>, before: &JsonValue, prepared: &Prepared) {
        // The slot adopted the change, so the value a reader sees is the prepared one: the frame
        // carries it, and a derive read during the adoptions sees it.
        self.source.set_value(prepared.value().clone());
        if self.watched() {
            let mut frame = self.frame.borrow_mut();
            frame.ops = if same_base(prepared.base(), before) && !frame.retired {
                prepared.ops().to_vec()
            } else {
                vec![Op::Replace(prepared.value().clone())]
            };
        }
        self.source.changed(Rc::clone(this));
    }

    /// The document was retired: it reads `initial` again, and the frame says so.
    pub fn retired(&self, this: &Rc<dyn Delivered>, initial: JsonValue) {
        self.source.set_value(initial.clone());
        if self.watched() {
            let mut frame = self.frame.borrow_mut();
            frame.ops = vec![Op::Replace(initial)];
            frame.retired = true;
        }
        self.source.changed(Rc::clone(this));
        self.source.retired_in_batch();
    }

    /// The value changed outside a commit (a migration, a load): a root replacement.
    pub fn replaced(&self, this: &Rc<dyn Delivered>, value: JsonValue) {
        self.source.set_value(value.clone());
        if self.watched() {
            self.frame.borrow_mut().ops = vec![Op::Replace(value)];
        }
        self.source.changed(Rc::clone(this));
    }

    /// Ends every watch: its slot was dropped.
    pub fn end_watches(&self) {
        self.source.end_watches();
    }
}

impl Delivered for AddressSource {
    /// Delivers this batch's frame: the value is what the address reads now, and the flags reset.
    fn deliver(&self, context: &Context) {
        let (ops, retired) = {
            let mut frame = self.frame.borrow_mut();
            (
                std::mem::take(&mut frame.ops),
                std::mem::replace(&mut frame.retired, false),
            )
        };
        self.source
            .publish(self.source.value(), ops, retired, context);
    }
}

impl Readable for AddressSource {
    fn read(&self) -> Result<JsonValue, Rc<str>> {
        Ok(self.value())
    }

    fn dependents(&self) -> Option<&Dependents> {
        Some(self.source.dependents())
    }
}

/// One batch's frame, before delivery.
#[derive(Default)]
struct FrameOps {
    ops: Vec<Op>,
    retired: bool,
}

/// Whether two document values are the same base object, which is the original's `prepared.base ===
/// before`.
///
/// A `dpi_schema::Value` container is `Rc`-shared, so a value that was not rebuilt is the same object; a
/// scalar is compared by value because `===` does. Documents are objects, so the container case is the
/// one that decides a frame.
pub fn same_base(left: &JsonValue, right: &JsonValue) -> bool {
    crate::state::batch::same_identity(left, right)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::background_context;
    use crate::delta::{Seg, Tracker};

    /// A watched address over a value the test sets, and the frames its watch got.
    fn watched(
        value: JsonValue,
    ) -> (
        Rc<Batch>,
        Rc<AddressSource>,
        WatchHandle,
        Rc<RefCell<Vec<String>>>,
    ) {
        let batch = Rc::new(Batch::new());
        let source = AddressSource::new(Rc::clone(&batch), value.clone());
        let watch = source
            .open_watch(value, &background_context())
            .expect("opened");
        let frames = Rc::new(RefCell::new(Vec::new()));
        let recorded = Rc::clone(&frames);
        watch.start(move |call, _context| {
            if let crate::watch::WatchCall::Value {
                value,
                ops,
                retired,
            } = call
            {
                recorded.borrow_mut().push(format!(
                    "{}|{:?}|{}",
                    dpi_schema::json::stringify(value),
                    ops.iter().map(Op::verb).collect::<Vec<_>>(),
                    retired
                ));
            }
            Ok(())
        });
        (batch, source, watch, frames)
    }

    fn object(count: f64) -> JsonValue {
        JsonValue::object([(Rc::from("count"), JsonValue::number(count))])
    }

    /// A prepared change of `value` over `base` with one `s` op.
    fn prepared(base: JsonValue, value: JsonValue) -> Prepared {
        let mut tracker = Tracker::track(base);
        let mut change = tracker.begin_change();
        change
            .draft()
            .set(&[Seg::Key("count".to_string())], value)
            .expect("set");
        change.prepare().expect("prepared")
    }

    fn this(source: &Rc<AddressSource>) -> Rc<dyn Delivered> {
        Rc::clone(source) as Rc<dyn Delivered>
    }

    #[test]
    fn a_write_over_the_read_value_carries_its_ops_and_one_over_another_base_is_a_root_replacement()
    {
        let (batch, source, watch, frames) = watched(object(0.0));
        batch.commit(&background_context(), || {
            let before = object(0.0);
            let written = prepared(before.clone(), object(1.0));
            source.written(&this(&source), &before, &written);
        });
        watch.deliver();
        // The second write was prepared over another base, so its frame is a replacement even though
        // the document read `{count:1}`.
        let before = object(1.0);
        batch.commit(&background_context(), || {
            let written = prepared(object(7.0), object(2.0));
            source.written(&this(&source), &before, &written);
        });
        watch.deliver();
        let recorded = frames.borrow();
        assert_eq!(recorded.len(), 2, "{recorded:?}");
        // The first frame carries the prepared ops because base and before are the same object.
        assert_eq!(recorded[0], "{\"count\":1}|[\"s\"]|false");
        // The second's base is another object, so it is a root replacement.
        assert_eq!(recorded[1], "{\"count\":2}|[\"r\"]|false");
    }

    #[test]
    fn a_retirement_is_flagged_and_a_recreation_in_the_same_batch_is_one_flagged_replacement() {
        let (batch, source, watch, frames) = watched(object(0.0));
        let initial = object(0.0);
        batch.commit(&background_context(), || {
            source.retired(&this(&source), initial.clone());
        });
        watch.deliver();
        // Retired and recreated in one batch: the source had already been retired, so the write is a
        // root replacement and the flag survives.
        batch.commit(&background_context(), || {
            source.retired(&this(&source), initial.clone());
            let written = prepared(initial.clone(), object(5.0));
            source.written(&this(&source), &initial, &written);
        });
        watch.deliver();
        // The next change after the delivered frame is a normal write again.
        batch.commit(&background_context(), || {
            let before = object(5.0);
            let written = prepared(before.clone(), object(6.0));
            source.written(&this(&source), &before, &written);
        });
        watch.deliver();
        let recorded = frames.borrow();
        assert_eq!(recorded[0], "{\"count\":0}|[\"r\"]|true");
        assert_eq!(recorded[1], "{\"count\":5}|[\"r\"]|true");
        assert_eq!(recorded[2], "{\"count\":6}|[\"s\"]|false", "{recorded:?}");
    }

    #[test]
    fn a_replacement_outside_a_commit_is_a_root_replacement() {
        let (batch, source, watch, frames) = watched(object(0.0));
        batch.commit(&background_context(), || {
            source.replaced(&this(&source), object(3.0));
        });
        watch.deliver();
        assert_eq!(frames.borrow()[0], "{\"count\":3}|[\"r\"]|false");
    }

    #[test]
    fn an_unwatched_address_lists_no_frame_and_keeps_no_ops() {
        let batch = Rc::new(Batch::new());
        let source = AddressSource::new(Rc::clone(&batch), object(0.0));
        assert!(!source.watched());
        batch.commit(&background_context(), || {
            let before = object(0.0);
            let written = prepared(before.clone(), object(1.0));
            source.written(&this(&source), &before, &written);
        });
        // Nothing listed, so the commit delivers nothing and the ops are never kept.
        assert_eq!(batch.deliveries(), 0);
        assert!(source.frame.borrow().ops.is_empty());
    }

    #[test]
    fn a_watch_cannot_be_opened_inside_a_commit() {
        let batch = Rc::new(Batch::new());
        let source = AddressSource::new(Rc::clone(&batch), object(0.0));
        batch.commit(&background_context(), || {
            let Err(error) = source.open_watch(object(0.0), &background_context()) else {
                panic!("a watch opened inside a commit");
            };
            assert_eq!(error.code(), Some("invalid"));
            assert_eq!(error.reason(), Some("reentrant"));
        });
    }

    #[test]
    fn a_draft_of_a_scalar_root_is_never_a_frame_base() {
        // `same_base` compares scalars by value and containers by identity.
        assert!(same_base(&JsonValue::number(1.0), &JsonValue::number(1.0)));
        assert!(!same_base(&JsonValue::number(1.0), &JsonValue::number(2.0)));
        let one = object(1.0);
        let same = one.clone();
        assert!(same_base(&one, &same));
        assert!(!same_base(&one, &object(1.0)));
    }

    #[test]
    fn a_reader_sees_the_committed_value_before_any_frame_is_delivered() {
        let batch = Rc::new(Batch::new());
        let source = AddressSource::new(Rc::clone(&batch), object(0.0));
        batch.commit(&background_context(), || {
            let before = object(0.0);
            let written = prepared(before.clone(), object(4.0));
            source.written(&this(&source), &before, &written);
            // The adoption sets the value the frame will carry; a derive read here sees it.
            assert_eq!(source.read().expect("value"), object(4.0));
        });
    }
}

// Watchable document addresses: the frames a source that follows one address gets, and the watches it
// fans them out to.
//
// The original is `src/documents/address-source.ts` on top of `src/state/watchable.ts`. A change
// arrives with its ops, a write over another base as a root replacement, a retirement as
// `[["r", initial]]` with the `retired` flag, and a document created after a retirement in the same
// batch as one root replacement with the flag. The port keeps those rules in [`AddressSource`] and
// keeps the watch fan-out in [`Source`], the subset of `Source` the documents layer needs: a set of
// watches and the batch's `changed`/`deliver` pairing. Dependents (a derive reading a source) and
// subscribers (a link's hold) arrive with the state slice.
//
// Two differences from the original, both forced by ownership:
//
// * The original's `Source` is abstract with a `value` getter, so its `deliver()` reads the current
//   value. A Rust source is not its slot, so `deliver` takes the value the slot holds now; the caller
//   passes it at delivery time, which is the same moment the getter would have been read.
// * A watch is shared: the source advances it and the owner delivers it, so it is an
//   `Rc<RefCell<Watch>>` behind [`WatchHandle`]. A handle that is dropped stops being advanced; the
//   source keeps no strong claim on a watch that ended.

use std::cell::RefCell;
use std::rc::Rc;

use pi_schema::Value as JsonValue;

use crate::context::Context;
use crate::delta::{Op, Prepared};
use crate::documents::batch::{AddressId, Batch};
use crate::documents::error::DocumentError;
use crate::watch::{ListenerResult, Watch, WatchCall, WatchEnd};

/// A watch as its source keeps it and its owner drives it.
///
/// The original hands the caller the same `Watch` object the source holds. Rust cannot share one
/// `Watch` between the two, so the source keeps an `Rc<RefCell<Watch>>` and hands out clones of that
/// cell; every method is the watch's own.
#[derive(Clone)]
pub struct WatchHandle(Rc<RefCell<Watch>>);

impl WatchHandle {
    /// The latest value: the acquisition value before the first call, the latest delivered one after.
    pub fn value(&self) -> JsonValue {
        self.0.borrow().value().clone()
    }

    /// Installs the sole listener. It is never invoked inline: frames arrive at [`WatchHandle::deliver`].
    pub fn start(
        &self,
        listener: impl FnMut(&WatchCall<JsonValue>, &Context) -> ListenerResult + 'static,
    ) {
        self.0.borrow_mut().start(listener);
    }

    /// Delivers everything pending, one call at a time.
    pub fn deliver(&self) -> bool {
        self.0.borrow_mut().deliver()
    }

    /// Delivers everything pending with `context`, which the listener receives (without a signal).
    pub fn deliver_in(&self, context: &Context) -> bool {
        self.0.borrow_mut().deliver_in(context)
    }

    /// Ends the watch `stopped`, dropping what is pending; idempotent.
    pub fn stop(&self) -> WatchEnd {
        self.0.borrow_mut().stop()
    }

    /// The end, once the watch terminated.
    pub fn end(&self) -> Option<WatchEnd> {
        self.0.borrow().end().cloned()
    }

    /// Whether the watch takes frames.
    pub fn is_open(&self) -> bool {
        self.0.borrow().is_open()
    }
}

/// A source's watches: the fan-out half of the original's `Source`.
pub struct Source {
    batch: Rc<Batch>,
    id: AddressId,
    /// Every watch this source opened, in opening order.
    watches: RefCell<Vec<Rc<RefCell<Watch>>>>,
}

impl Source {
    /// A source of `id`, on `batch`.
    pub fn new(batch: Rc<Batch>, id: AddressId) -> Source {
        Source {
            batch,
            id,
            watches: RefCell::new(Vec::new()),
        }
    }

    /// The address this source follows.
    pub fn id(&self) -> &AddressId {
        &self.id
    }

    /// Whether a watch follows this source.
    pub fn watched(&self) -> bool {
        !self.watches.borrow().is_empty()
    }

    /// A watch starting at `value`, registered with this source. It is never invoked inline; the owner
    /// drives it with [`WatchHandle::deliver`].
    ///
    /// Refused `invalid/reentrant` inside a commit, as the original's `openWatch` is.
    pub fn open_watch(
        &self,
        value: JsonValue,
        context: &Context,
    ) -> Result<WatchHandle, DocumentError> {
        self.batch.assert_outside("watch")?;
        let watch = Rc::new(RefCell::new(Watch::new(value)));
        if let Some(signal) = context.abort_signal() {
            watch.borrow_mut().observe_abort(signal);
        }
        self.watches.borrow_mut().push(Rc::clone(&watch));
        Ok(WatchHandle(watch))
    }

    /// Records a change in the current commit: the address is delivered once the commit's adoptions ran.
    pub fn changed(&self) {
        if self.watched() {
            self.batch.changed(self.id.clone());
        }
    }

    /// Queues one frame on every watch, dropping watches that ended.
    pub fn publish(&self, value: JsonValue, ops: Vec<Op>, retired: bool, context: &Context) {
        let mut watches = self.watches.borrow_mut();
        watches.retain(|watch| watch.borrow().is_open());
        let mut advanced: Vec<(Rc<RefCell<Watch>>, WatchCall<JsonValue>)> = Vec::new();
        for watch in watches.iter() {
            // A source hands every watch its own clone of the frame, as the original's
            // `watch.advance(call)` takes the call by value.
            advanced.push((
                Rc::clone(watch),
                WatchCall::value(value.clone(), ops.clone(), retired),
            ));
        }
        drop(watches);
        for (watch, call) in advanced {
            watch.borrow_mut().advance(call, context);
        }
    }

    /// Ends every watch for good: its owner ended.
    pub fn end_watches(&self) {
        let watches = std::mem::take(&mut *self.watches.borrow_mut());
        for watch in watches {
            watch.borrow_mut().end_with(WatchEnd::Ended);
        }
    }
}

/// A source following one document address: its pending frame's ops, its retirement flag and its
/// watches.
///
/// `value` is not here: the slot that owns the source passes it to [`AddressSource::deliver`], because
/// a Rust source cannot read a getter on its owner without pointing back at it.
pub struct AddressSource {
    source: Source,
    /// The current batch's frame ops; kept only while watched, as the original keeps them.
    ops: Vec<Op>,
    /// The current batch retired the document.
    retired: bool,
}

impl AddressSource {
    /// An address source of `id`, on `batch`.
    pub fn new(batch: Rc<Batch>, id: AddressId) -> AddressSource {
        AddressSource {
            source: Source::new(batch, id),
            ops: Vec::new(),
            retired: false,
        }
    }

    /// The address this source follows.
    pub fn id(&self) -> &AddressId {
        &self.source.id
    }

    /// Whether a watch follows this address.
    pub fn watched(&self) -> bool {
        self.source.watched()
    }

    /// A watch of this address, starting at `value`; `too_early` refuses it inside a commit.
    pub fn open_watch(
        &self,
        value: JsonValue,
        context: &Context,
    ) -> Result<WatchHandle, DocumentError> {
        self.source.open_watch(value, context)
    }

    /// A commit wrote the document, whose value read `before`: the frame carries the prepared change's
    /// ops, or a root replacement when the draft started from another base or the document was retired
    /// earlier in the batch. Marked changed either way.
    pub fn written(&mut self, before: &JsonValue, prepared: &Prepared) {
        if self.source.watched() {
            self.ops = if same_base(prepared.base(), before) && !self.retired {
                prepared.ops().to_vec()
            } else {
                vec![Op::Replace(prepared.value().clone())]
            };
        }
        self.source.changed();
    }

    /// The document was retired: it reads `initial` again, and the frame says so.
    pub fn retired(&mut self, initial: JsonValue) {
        if self.source.watched() {
            self.ops = vec![Op::Replace(initial)];
            self.retired = true;
        }
        self.source.changed();
    }

    /// The value changed outside a commit (a migration, a load): a root replacement.
    pub fn replaced(&mut self, value: JsonValue) {
        if self.source.watched() {
            self.ops = vec![Op::Replace(value)];
        }
        self.source.changed();
    }

    /// Delivers the batch's frame: `value` is what the address reads now, and the flags reset, as a
    /// delivered frame does.
    pub fn deliver(&mut self, value: JsonValue, context: &Context) {
        let ops = std::mem::take(&mut self.ops);
        let retired = std::mem::replace(&mut self.retired, false);
        self.source.publish(value, ops, retired, context);
    }

    /// Ends every watch: its slot was dropped.
    pub fn end_watches(&self) {
        self.source.end_watches();
    }
}

/// Whether two document values are the same base object, which is the original's `prepared.base ===
/// before`.
///
/// A `pi_schema::Value` container is `Rc`-shared, so a value that was not rebuilt is the same object;
/// a scalar is compared by value because `===` does. Documents are objects, so the container case is
/// the one that decides a frame.
pub fn same_base(left: &JsonValue, right: &JsonValue) -> bool {
    match (left, right) {
        (JsonValue::Object(left), JsonValue::Object(right)) => Rc::ptr_eq(left, right),
        (JsonValue::Array(left), JsonValue::Array(right)) => Rc::ptr_eq(left, right),
        (left, right) => left == right,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::background_context;
    use crate::delta::{Seg, Tracker};
    use crate::documents::batch::Batch;

    /// A watched address over a value the test sets, and the frames its watch got.
    fn watched(
        value: JsonValue,
    ) -> (
        Rc<Batch>,
        AddressSource,
        WatchHandle,
        Rc<RefCell<Vec<String>>>,
    ) {
        let batch = Rc::new(Batch::new());
        let source = AddressSource::new(Rc::clone(&batch), AddressId::new("doc", ""));
        let watch = source
            .open_watch(value, &background_context())
            .expect("opened");
        let frames = Rc::new(RefCell::new(Vec::new()));
        let recorded = Rc::clone(&frames);
        watch.start(move |call, _context| {
            if let WatchCall::Value {
                value,
                ops,
                retired,
            } = call
            {
                recorded.borrow_mut().push(format!(
                    "{}|{:?}|{}",
                    pi_schema::json::stringify(value),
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
        let mut tracker = Tracker::track(base.clone());
        let mut change = tracker.begin_change();
        change
            .draft()
            .set(&[Seg::Key("count".to_string())], value.clone())
            .expect("set");
        change.prepare().expect("prepared")
    }

    #[test]
    fn a_write_over_the_read_value_carries_its_ops_and_one_over_another_base_is_a_root_replacement()
    {
        let (batch, mut source, watch, frames) = watched(object(0.0));
        let first = object(0.0);
        let next = object(1.0);
        let written = prepared(first.clone(), next.clone());
        batch.run(|| {
            source.written(&first, &written);
        });
        source.deliver(next.clone(), &background_context());
        watch.deliver();
        // The second write was prepared over another base (`{count:7}`), so its frame is a
        // replacement even though the document reads `{count:2}` now.
        let second_before = next.clone();
        let value = object(2.0);
        let written = prepared(object(7.0), value.clone());
        batch.run(|| {
            source.written(&second_before, &written);
        });
        source.deliver(value, &background_context());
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
        let (batch, mut source, watch, frames) = watched(object(0.0));
        let initial = object(0.0);
        batch.run(|| source.retired(initial.clone()));
        source.deliver(initial.clone(), &background_context());
        watch.deliver();
        // Retired and recreated in one batch: the source had already been retired, so the write is a
        // root replacement and the flag survives.
        batch.run(|| {
            source.retired(initial.clone());
            let value = object(5.0);
            let written = prepared(initial.clone(), value.clone());
            source.written(&initial, &written);
            source.deliver(value, &background_context());
        });
        watch.deliver();
        // The next change after the delivered frame is a normal write again.
        let before = object(5.0);
        let value = object(6.0);
        batch.run(|| {
            let written = prepared(before.clone(), value.clone());
            source.written(&before, &written);
            source.deliver(value, &background_context());
        });
        watch.deliver();
        let recorded = frames.borrow();
        assert_eq!(recorded[0], "{\"count\":0}|[\"r\"]|true");
        assert_eq!(recorded[1], "{\"count\":5}|[\"r\"]|true");
        assert_eq!(recorded[2], "{\"count\":6}|[\"s\"]|false", "{recorded:?}");
    }

    #[test]
    fn a_replacement_outside_a_commit_is_a_root_replacement() {
        let (batch, mut source, watch, frames) = watched(object(0.0));
        let value = object(3.0);
        batch.run(|| source.replaced(value.clone()));
        source.deliver(value, &background_context());
        watch.deliver();
        assert_eq!(frames.borrow()[0], "{\"count\":3}|[\"r\"]|false");
    }

    #[test]
    fn an_unwatched_address_lists_no_frame_and_keeps_no_ops() {
        let batch = Rc::new(Batch::new());
        let mut source = AddressSource::new(Rc::clone(&batch), AddressId::new("doc", ""));
        let before = object(0.0);
        let value = object(1.0);
        let written = prepared(before.clone(), value.clone());
        assert!(!source.watched());
        batch.run(|| {
            source.written(&before, &written);
        });
        // Nothing listed, so the commit delivers nothing and the ops are never read.
        assert!(batch.take_changed().is_empty());
    }

    #[test]
    fn a_watch_cannot_be_opened_inside_a_commit() {
        let batch = Rc::new(Batch::new());
        let source = AddressSource::new(Rc::clone(&batch), AddressId::new("doc", ""));
        batch.run(|| {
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
}

// A source: a changing JSON value with its watches, its subscribers and the dependents a commit marks.
//
// The original is `src/state/watchable.ts` (design §11, §12). A source is a singleton document, a
// keyed document's key, a derive, a framed source (a list, a live query). One frame per batch that
// changed it; the derives reading it are marked dirty when it changes; a retirement is carried to
// every derive reading it, directly or through other derives (rule 21).
//
// ## Interior mutability, and why
//
// The original's `Source` holds a `Set<Watch>` and a `Set<Subscriber>` and mutates both from `&self`:
// the batch delivers a frame and a watch may close itself while its listener runs. Rust needs a cell
// for that, so the storage is [`RefCell`]s and every access is a short borrow. Nothing here crosses a
// thread: one batch belongs to one host.
//
// ## Who the batch delivers
//
// The original's batch holds the changed source objects. A Rust source is behind the `Rc` its owner
// keeps (a slot's address source, a derive, a framed source), so [`Source::changed`] is handed that
// `Rc` as a [`Delivered`] and the batch calls `deliver` on it: the same list, in the same order.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use dpi_schema::Value as JsonValue;

use crate::context::Context;
use crate::data::{ChordError, ChordErrorKind};
use crate::delta::Op;
use crate::documents::error::DocumentError;
use crate::state::batch::{Batch, Delivered};
use crate::state::dependents::{Dependents, Visited};
use crate::watch::{ListenerResult, Watch, WatchCall, WatchEnd};

/// What a new watch of a source starts at (design §11): its value, or, while it is failed, the failure
/// and its last good value (`last` absent when it never had one: a watch cannot start then).
#[derive(Clone, Debug, PartialEq)]
pub enum WatchStart {
    /// It has a value.
    Value(JsonValue),
    /// It is failed; `last` is what its watches keep until it heals.
    Failed {
        /// The failure, as text.
        error: Rc<str>,
        /// Its last good value.
        last: Option<JsonValue>,
    },
}

impl WatchStart {
    /// The value a watch starts at, or `None` when there is none to start at.
    pub fn value(&self) -> Option<&JsonValue> {
        match self {
            WatchStart::Value(value) => Some(value),
            WatchStart::Failed { last, .. } => last.as_ref(),
        }
    }
}

/// A synchronous subscriber of a source (a link's hold, a reference's member), fed inside the batch
/// that made the call, before the batch ends, so everything one commit changed leaves in one message.
pub trait Subscriber {
    /// The source's call of this batch: a value (the ops from the previous one, and whether its
    /// document was retired in it), or a failure it may recover from.
    fn advance(&self, call: &WatchCall<JsonValue>, context: &Context);
    /// The source ended for good; nothing follows, and the subscriber is dropped.
    fn end(&self, end: &WatchEnd);
    /// The source ended for good after its last call: deliver what it was given, then end `ended`.
    fn end_after_delivery(&self);
}

/// A watch as its source keeps it and its owner drives it.
///
/// The original hands the caller the same `Watch` object the source holds. Rust cannot share one
/// `Watch` between them, so the source keeps an `Rc<RefCell<Watch>>` and hands out clones of that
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

    /// Whether a call is pending.
    pub fn has_pending(&self) -> bool {
        self.0.borrow().has_pending()
    }
}

/// The storage every source shares: its value, its dependents, the watches and subscribers following
/// it, and whether its owner ended.
pub struct Source {
    batch: Rc<Batch>,
    /// The value a reader sees now. A write sets it during the adoptions, so a derive read between two
    /// changes of one batch sees the change (`framed.rs` relies on it).
    value: RefCell<JsonValue>,
    dependents: Dependents,
    /// Its watches and subscribers, made by the first: most sources (a reference's member) never have
    /// one.
    watches: RefCell<Vec<Rc<RefCell<Watch>>>>,
    subscribers: RefCell<Vec<Rc<dyn Subscriber>>>,
    /// Its owner ended: nothing more is delivered.
    ended: Cell<bool>,
}

impl Source {
    /// A source reading `value`, on `batch`.
    pub fn new(batch: Rc<Batch>, value: JsonValue) -> Source {
        Source {
            batch,
            value: RefCell::new(value),
            dependents: Dependents::new(),
            watches: RefCell::new(Vec::new()),
            subscribers: RefCell::new(Vec::new()),
            ended: Cell::new(false),
        }
    }

    /// The batch it delivers through.
    pub fn batch(&self) -> &Rc<Batch> {
        &self.batch
    }

    /// The value it reads now.
    pub fn value(&self) -> JsonValue {
        self.value.borrow().clone()
    }

    /// Replaces the value without a frame: a writer sets it during the adoptions, and the frame carries
    /// the change.
    pub fn set_value(&self, value: JsonValue) {
        *self.value.borrow_mut() = value;
    }

    /// The derives reading it.
    pub fn dependents(&self) -> &Dependents {
        &self.dependents
    }

    /// Whether a watch or a subscriber follows it.
    pub fn watched(&self) -> bool {
        !self.watches.borrow().is_empty() || !self.subscribers.borrow().is_empty()
    }

    /// Whether its owner ended.
    pub fn ended(&self) -> bool {
        self.ended.get()
    }

    /// A watch of the source, starting at what `start` says.
    ///
    /// Refused `invalid/reentrant` inside a commit; with no value to start at (a failed source that
    /// never had one) refused with its failure.
    pub fn open_watch(
        &self,
        start: &WatchStart,
        context: &Context,
    ) -> Result<WatchHandle, DocumentError> {
        self.batch.assert_outside("watch")?;
        let watch = match start {
            WatchStart::Value(value) => Watch::new(value.clone()),
            WatchStart::Failed { error, last } => {
                let Some(last) = last else {
                    return Err(DocumentError::from(ChordError::new(
                        ChordErrorKind::NotReady,
                        error.to_string(),
                        None,
                    )));
                };
                let mut watch = Watch::new(last.clone());
                watch.fail(Rc::clone(error));
                watch
            }
        };
        let watch = Rc::new(RefCell::new(watch));
        if let Some(signal) = context.abort_signal() {
            watch.borrow_mut().observe_abort(signal);
        }
        let batch = Rc::clone(&self.batch);
        watch
            .borrow_mut()
            .set_report(move |message| batch.report_listener(message));
        self.watches.borrow_mut().push(Rc::clone(&watch));
        Ok(WatchHandle(watch))
    }

    /// Feeds `subscriber` every frame from now on, inside each batch; the caller took the current
    /// value first.
    pub fn subscribe(&self, subscriber: Rc<dyn Subscriber>) {
        self.subscribers.borrow_mut().push(subscriber);
    }

    /// Stops feeding `subscriber`.
    pub fn unsubscribe(&self, subscriber: &Rc<dyn Subscriber>) {
        let mut subscribers = self.subscribers.borrow_mut();
        if let Some(at) = subscribers
            .iter()
            .position(|held| Rc::ptr_eq(held, subscriber))
        {
            subscribers.remove(at);
        }
    }

    /// Records a change in the current batch: lists `this` for a frame when the source is watched, and
    /// marks every dependent.
    pub fn changed(&self, this: Rc<dyn Delivered>) {
        if self.watched() {
            self.batch.changed(this);
        }
        self.dependents.invalidate();
    }

    /// Marks every dependent without listing a frame: a change nobody follows.
    pub fn changed_dependents(&self) {
        self.dependents.invalidate();
    }

    /// Records a retirement of this source's document in the current batch: every derive reading it,
    /// directly or through other derives, carries the flag on in its frame (rule 21). Called after
    /// [`Source::changed`].
    pub fn retired_in_batch(&self) {
        // Allocated only for a retirement, which is rare.
        self.dependents.source_retired(&mut Visited::new());
    }

    /// Queues one frame on every watch and feeds it to every subscriber.
    pub fn publish(&self, value: JsonValue, ops: Vec<Op>, retired: bool, context: &Context) {
        self.set_value(value.clone());
        self.forward(&WatchCall::value(value, ops, retired), context);
    }

    /// Queues `call` on every watch and feeds it to every subscriber, as it is.
    pub fn forward(&self, call: &WatchCall<JsonValue>, context: &Context) {
        {
            let watches = self.watches.borrow();
            for watch in watches.iter() {
                watch.borrow_mut().advance(call.clone(), context);
            }
        }
        let subscribers = self.subscribers.borrow();
        for subscriber in subscribers.iter() {
            subscriber.advance(call, context);
        }
    }

    /// Gives every watch and subscriber one failure call (design §11): the source cannot compute its
    /// value now and may recover; they stay open, and its next value is a root replacement.
    pub fn fail_watches(&self, error: Rc<str>, context: &Context) {
        self.forward(&WatchCall::Failed(error), context);
    }

    /// Ends every watch and subscriber for good once what they were given is delivered.
    pub fn end_watches_after_delivery(&self) {
        {
            let watches = self.watches.borrow();
            for watch in watches.iter() {
                watch.borrow_mut().end_after_delivery();
            }
        }
        let subscribers = std::mem::take(&mut *self.subscribers.borrow_mut());
        for subscriber in subscribers {
            subscriber.end_after_delivery();
        }
    }

    /// Ends every watch and subscriber for good (its owner ended): `ended`; nothing follows.
    pub fn end_watches(&self) {
        self.ended.set(true);
        // Ending detaches, which drops the entry (safe while iterating) and runs no listener.
        let watches = self.watches.borrow();
        for watch in watches.iter() {
            watch.borrow_mut().end_with(WatchEnd::Ended);
        }
        let subscribers = std::mem::take(&mut *self.subscribers.borrow_mut());
        for subscriber in subscribers {
            subscriber.end(&WatchEnd::Ended);
        }
    }

    /// Marks the source ended without touching its watches: an owner that ends them itself.
    pub fn mark_ended(&self) {
        self.ended.set(true);
    }
}

/// A watchable that never changes (start data, §18); usable as a state member and as a derive source.
pub fn constant(value: JsonValue) -> Rc<Constant> {
    Rc::new(Constant { value })
}

/// The watchable behind `constant(value)`: its watches never get a frame and end only by stop or
/// cancellation.
pub struct Constant {
    value: JsonValue,
}

impl Constant {
    /// The value it holds.
    pub fn value(&self) -> &JsonValue {
        &self.value
    }

    /// A watch of the constant: nothing is ever delivered, so nothing is reported.
    pub fn open_watch(&self, context: &Context) -> WatchHandle {
        let watch = Rc::new(RefCell::new(Watch::new(self.value.clone())));
        if let Some(signal) = context.abort_signal() {
            watch.borrow_mut().observe_abort(signal);
        }
        WatchHandle(watch)
    }
}

/// What a derive reads: a source, a constant, or (in a later slice) a native source.
///
/// A read may fail: a framed source before its first value and while it is failed, and a derive whose
/// compute threw, throw what they are (`design.md` §11). A derive over a failing source fails with the
/// same message.
pub trait Readable {
    /// The value a derive reads now.
    fn read(&self) -> Result<JsonValue, Rc<str>>;
    /// The dependents a change marks, when the readable can change.
    fn dependents(&self) -> Option<&Dependents>;
}

impl Readable for Source {
    fn read(&self) -> Result<JsonValue, Rc<str>> {
        Ok(Source::value(self))
    }

    fn dependents(&self) -> Option<&Dependents> {
        Some(Source::dependents(self))
    }
}

impl Readable for Constant {
    fn read(&self) -> Result<JsonValue, Rc<str>> {
        Ok(self.value.clone())
    }

    fn dependents(&self) -> Option<&Dependents> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::background_context;

    fn value(number: f64) -> JsonValue {
        JsonValue::number(number)
    }

    #[test]
    fn a_watch_of_a_source_gets_one_call_per_batch_frame() {
        let batch = Rc::new(Batch::new());
        let source = Source::new(Rc::clone(&batch), value(0.0));
        let watch = source
            .open_watch(&WatchStart::Value(value(0.0)), &background_context())
            .expect("opened");
        let seen = Rc::new(RefCell::new(Vec::new()));
        let recorded = Rc::clone(&seen);
        watch.start(move |call, _context| {
            if let WatchCall::Value { ops, .. } = call {
                recorded.borrow_mut().push(ops.len());
            }
            Ok(())
        });
        source.publish(
            value(1.0),
            vec![Op::Replace(value(1.0))],
            false,
            &background_context(),
        );
        watch.deliver();
        assert_eq!(*seen.borrow(), vec![1]);
    }

    #[test]
    fn a_watch_started_while_the_source_is_failed_opens_at_its_last_value_and_gets_the_failure_first()
     {
        let batch = Rc::new(Batch::new());
        let source = Source::new(Rc::clone(&batch), value(0.0));
        let start = WatchStart::Failed {
            error: Rc::from("broke"),
            last: Some(value(3.0)),
        };
        let watch = source
            .open_watch(&start, &background_context())
            .expect("opened");
        assert_eq!(watch.value(), value(3.0));
        let calls = Rc::new(RefCell::new(Vec::new()));
        let recorded = Rc::clone(&calls);
        watch.start(move |call, _context| {
            recorded.borrow_mut().push(match call {
                WatchCall::Failed(error) => format!("failed:{error}"),
                WatchCall::Value { .. } => "value".to_string(),
            });
            Ok(())
        });
        watch.deliver();
        assert_eq!(*calls.borrow(), vec!["failed:broke"]);
    }

    #[test]
    fn a_failed_source_with_no_value_refuses_a_watch_with_its_failure() {
        let batch = Rc::new(Batch::new());
        let source = Source::new(Rc::clone(&batch), value(0.0));
        let start = WatchStart::Failed {
            error: Rc::from("broke"),
            last: None,
        };
        let error = match source.open_watch(&start, &background_context()) {
            Ok(_) => panic!("a watch with nothing to start at"),
            Err(error) => error,
        };
        assert_eq!(error.code(), Some("not_ready"));
        assert_eq!(error.message(), "broke");
    }

    #[test]
    fn a_subscriber_sees_the_same_frame_a_watch_does_and_ends_with_its_source() {
        struct Recorder(Rc<RefCell<Vec<String>>>);
        impl Subscriber for Recorder {
            fn advance(&self, call: &WatchCall<JsonValue>, _context: &Context) {
                if let WatchCall::Value { ops, retired, .. } = call {
                    self.0.borrow_mut().push(format!("{}|{retired}", ops.len()));
                }
            }
            fn end(&self, end: &WatchEnd) {
                self.0.borrow_mut().push(format!("end:{}", end.kind()));
            }
            fn end_after_delivery(&self) {
                self.0.borrow_mut().push("after".to_string());
            }
        }
        let batch = Rc::new(Batch::new());
        let source = Source::new(Rc::clone(&batch), value(0.0));
        let log = Rc::new(RefCell::new(Vec::new()));
        source.subscribe(Rc::new(Recorder(Rc::clone(&log))));
        source.publish(value(1.0), Vec::new(), true, &background_context());
        source.end_watches();
        assert_eq!(*log.borrow(), vec!["0|true", "end:ended"]);
    }

    #[test]
    fn a_constant_delivers_nothing_and_ends_only_by_stop_or_cancellation() {
        let constant = constant(value(7.0));
        let watch = constant.open_watch(&background_context());
        assert_eq!(watch.value(), value(7.0));
        let calls = Rc::new(RefCell::new(0));
        let counted = Rc::clone(&calls);
        watch.start(move |_call, _context| {
            *counted.borrow_mut() += 1;
            Ok(())
        });
        watch.deliver();
        assert_eq!(*calls.borrow(), 0);
        assert_eq!(watch.stop(), WatchEnd::Stopped);
    }

    #[test]
    fn a_change_lists_a_watched_source_and_always_marks_its_dependents() {
        struct Listed;
        impl Delivered for Listed {
            fn deliver(&self, _context: &Context) {}
        }
        let batch = Rc::new(Batch::new());
        let source = Source::new(Rc::clone(&batch), value(0.0));
        let listed = Rc::new(Listed);
        // Unwatched: nothing is listed for the batch.
        batch.commit(&background_context(), || {
            source.changed(Rc::clone(&listed) as Rc<dyn Delivered>);
        });
        assert_eq!(batch.delivered_count(), 0);
        let _watch = source
            .open_watch(&WatchStart::Value(value(0.0)), &background_context())
            .expect("opened");
        assert!(source.watched());
        batch.commit(&background_context(), || {
            source.changed(Rc::clone(&listed) as Rc<dyn Delivered>);
        });
        assert_eq!(batch.delivered_count(), 1);
    }
}

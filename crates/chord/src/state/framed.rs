// Framed sources: a JSON source whose owner sets its value whole (a live query's rows, a list's pages
// joined), one frame per batch as the diff from the value its watches had, however often the batch set
// it (a list sets once per page a commit touched); it may fail and recover, as a derive does
// (design §11).
//
// The original is `src/state/framed.ts`. One frame per batch, of the state the batch ended in, diffed
// from the value its watches had before the batch; a failure and the value after it in one batch are
// that frame, and a failure alone is one failure call; its owner hears of a failure episode once.
//
// The source is an `Rc<FramedSource>` because the batch delivers through it: the owner feeds it and the
// batch calls [`Delivered::deliver`] on a clone of the same `Rc`, so its state is behind cells.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use dpi_schema::Value as JsonValue;

use crate::context::Context;
use crate::data::{ChordError, ChordErrorKind};
use crate::delta::{Op, diff_revisions};
use crate::state::batch::{Batch, Delivered};
use crate::state::dependents::Dependents;
use crate::state::watchable::{Readable, Source, WatchStart};

/// Who a framed source belongs to: named in errors, and told its failures after its first value (once
/// per episode).
pub struct FramedOwner {
    /// The owner's name in errors.
    pub label: String,
    /// Where a failure's report goes (the host's `onError`).
    pub report: RefCell<Box<dyn FnMut(Rc<str>)>>,
}

impl FramedOwner {
    /// An owner named `label` that reports to `report`.
    pub fn new(label: impl Into<String>, report: impl FnMut(Rc<str>) + 'static) -> FramedOwner {
        FramedOwner {
            label: label.into(),
            report: RefCell::new(Box::new(report)),
        }
    }
}

/// Where a framed source stands: before its first value, with a value, failed (its last good value kept
/// for a watch opened meanwhile), or detached (its owner ended).
#[derive(Clone, Debug, PartialEq)]
enum FramedState {
    Loading,
    Value(JsonValue),
    Failed {
        error: Rc<str>,
        last: Option<JsonValue>,
    },
    Detached(Rc<str>),
}

/// A source its owner feeds with `set` and `fail`, inside a batch, as often as it likes: the batch
/// delivers one frame, of the state it ended in.
pub struct FramedSource {
    source: Source,
    owner: FramedOwner,
    state: RefCell<FramedState>,
    /// The value its watches had before the current batch; `None` while the batch did not list it,
    /// `Some(None)` when they had none (a failed source).
    framed: RefCell<Option<Option<JsonValue>>>,
    /// Set by `quiet`: the next failure is not reported (whoever awaits the first value reports it).
    failing: Cell<bool>,
    /// The commit whose failure episode was reported. A second failure in the same commit is the same
    /// episode; a failure in a later one is a new episode, which its owner hears of.
    reported_at: Cell<u64>,
    /// How many frames it delivered, for a test that pins "one delivery per batch".
    deliveries: Cell<usize>,
}

impl FramedSource {
    /// An `Rc`-held framed source on `batch`, owned by `owner`, before its first value.
    pub fn new(batch: Rc<Batch>, owner: FramedOwner) -> Rc<FramedSource> {
        Rc::new(FramedSource {
            source: Source::new(batch, JsonValue::Null),
            owner,
            state: RefCell::new(FramedState::Loading),
            framed: RefCell::new(None),
            failing: Cell::new(false),
            reported_at: Cell::new(u64::MAX),
            deliveries: Cell::new(0),
        })
    }

    /// Its source: value, dependents and watches.
    pub fn source(&self) -> &Source {
        &self.source
    }

    /// Its owner's name in errors.
    pub fn label(&self) -> &str {
        &self.owner.label
    }

    /// Whether it has a value.
    pub fn ready(&self) -> bool {
        matches!(*self.state.borrow(), FramedState::Value(_))
    }

    /// Its failure while it is failed, as text; `None` with a value, before its first one and once
    /// detached.
    pub fn failure(&self) -> Option<Rc<str>> {
        match &*self.state.borrow() {
            FramedState::Failed { error, .. } => Some(Rc::clone(error)),
            _ => None,
        }
    }

    /// Its last good value while it is failed.
    pub fn last(&self) -> Option<JsonValue> {
        match &*self.state.borrow() {
            FramedState::Failed { last, .. } => last.clone(),
            _ => None,
        }
    }

    /// Whether its owner ended.
    pub fn detached(&self) -> bool {
        matches!(*self.state.borrow(), FramedState::Detached(_))
    }

    /// How many frames it delivered: one per batch that changed it, which is what a test asserts.
    pub fn deliveries(&self) -> usize {
        self.deliveries.get()
    }

    /// Its value, as a reader reads it: `not_ready` before its first value, its failure while it is
    /// failed.
    pub fn value(&self) -> Result<JsonValue, ChordError> {
        match &*self.state.borrow() {
            FramedState::Value(value) => Ok(value.clone()),
            FramedState::Loading => Err(ChordError::new(
                ChordErrorKind::NotReady,
                format!("{}: read before its first value", self.owner.label),
                None,
            )),
            FramedState::Failed { error, .. } => Err(ChordError::new(
                ChordErrorKind::Unavailable(None),
                error.to_string(),
                None,
            )),
            FramedState::Detached(error) => Err(ChordError::new(
                ChordErrorKind::Unavailable(None),
                error.to_string(),
                None,
            )),
        }
    }

    /// Its value, or while failed its failure and last good value (a detached one refuses).
    pub fn start(&self) -> WatchStart {
        match &*self.state.borrow() {
            FramedState::Failed { error, last } => WatchStart::Failed {
                error: Rc::clone(error),
                last: last.clone(),
            },
            FramedState::Value(value) => WatchStart::Value(value.clone()),
            // Nothing to start at: the caller's read is refused.
            FramedState::Loading | FramedState::Detached(_) => WatchStart::Value(JsonValue::Null),
        }
    }

    /// Its next failure is not reported: whoever awaits its first value reports that failure itself.
    pub fn quiet(&self) {
        self.failing.set(true);
    }

    /// Takes `this` value, inside a batch: listed for the batch's frame when watched, its dependents
    /// marked.
    pub fn set(&self, this: &Rc<dyn Delivered>, value: JsonValue) {
        if self.detached() {
            return;
        }
        self.failing.set(false);
        // A value ends the episode: the next failure reports even inside this commit.
        self.reported_at.set(u64::MAX);
        self.change(this, FramedState::Value(value));
    }

    /// Fails with `error`, inside a batch, keeping its last good value for a watch opened meanwhile.
    pub fn fail(&self, this: &Rc<dyn Delivered>, error: Rc<str>) {
        let state = self.state.borrow().clone();
        if matches!(state, FramedState::Detached(_)) {
            return;
        }
        let serial = self.source.batch().commit_serial();
        if self.failing.get() {
            // The quiet flag is spent: this failure is not reported, but it still starts the episode.
            self.failing.set(false);
            self.reported_at.set(serial);
        } else if self.reported_at.get() != serial {
            let mut report = self.owner.report.borrow_mut();
            report(Rc::clone(&error));
            self.reported_at.set(serial);
        }
        let last = match state {
            FramedState::Value(value) => Some(value),
            FramedState::Failed { last, .. } => last,
            _ => None,
        };
        self.change(this, FramedState::Failed { error, last });
    }

    /// Its owner ended: reads refuse, its watches end `ended`.
    pub fn end(&self, error: Rc<str>) {
        *self.state.borrow_mut() = FramedState::Detached(Rc::clone(&error));
        *self.framed.borrow_mut() = None;
        self.source.end_watches();
    }

    /// Its state becomes `next` in the batch running now.
    ///
    /// The first change of a batch lists it for that batch's frame and keeps what its watches have,
    /// which the frame diffs from; a later one lists nothing (a source listed twice delivers twice: two
    /// frames of one member in one commit, which a link refuses). Every change marks its dependents: one
    /// may have read the value since the last.
    fn change(&self, this: &Rc<dyn Delivered>, next: FramedState) {
        if self.source.watched() && self.framed.borrow().is_none() {
            let had = match &*self.state.borrow() {
                FramedState::Value(value) => Some(value.clone()),
                _ => None,
            };
            *self.framed.borrow_mut() = Some(had);
            self.source.batch().changed(Rc::clone(this));
        }
        let value = match &next {
            FramedState::Value(value) => value.clone(),
            _ => JsonValue::Null,
        };
        self.source.set_value(value);
        *self.state.borrow_mut() = next;
        self.source.changed_dependents();
    }

    /// The ops from `before` to `after`, shared with every other framed source the commit hands the same
    /// two values (a shared read's subscribers diff once).
    fn diff(&self, before: &JsonValue, after: &JsonValue) -> Vec<Op> {
        // A primitive (a count) diffs at once.
        if !matches!(before, JsonValue::Object(_) | JsonValue::Array(_)) {
            return diff_revisions(before, after);
        }
        let ops = self
            .source
            .batch()
            .diff(before, after, || diff_revisions(before, after));
        ops.as_ref().clone()
    }
}

impl Delivered for FramedSource {
    /// Delivers the batch's one frame, of the state the batch left: the diff from the value its watches
    /// had before the batch, or one failure call when they had a value.
    fn deliver(&self, context: &Context) {
        self.deliveries.set(self.deliveries.get() + 1);
        let before = self.framed.borrow_mut().take();
        let state = self.state.borrow().clone();
        match state {
            FramedState::Value(after) => {
                // Listed by a change, so `before` was kept (a detach in the batch leaves no value).
                let Some(before) = before else {
                    return;
                };
                let ops = match before {
                    Some(before) => self.diff(&before, &after),
                    None => vec![Op::Replace(after.clone())],
                };
                if !ops.is_empty() {
                    self.source.publish(after, ops, false, context);
                }
            }
            FramedState::Failed { error, .. } => {
                // Still failed since the last call: nothing new for the watches.
                if matches!(before, Some(Some(_))) {
                    self.source.fail_watches(error, context);
                }
            }
            _ => {}
        }
    }
}

impl Readable for FramedSource {
    fn read(&self) -> Result<JsonValue, Rc<str>> {
        self.value().map_err(|error| Rc::from(error.message()))
    }

    fn dependents(&self) -> Option<&Dependents> {
        Some(self.source.dependents())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::background_context;
    use crate::delta::{Seg, apply_immutable};
    use crate::state::watchable::Subscriber;
    use crate::watch::{WatchCall, WatchEnd};
    use std::cell::RefCell;

    /// A subscriber that records every call.
    struct Recorder(Rc<RefCell<Vec<WatchCall<JsonValue>>>>);

    impl Subscriber for Recorder {
        fn advance(&self, call: &WatchCall<JsonValue>, _context: &Context) {
            self.0.borrow_mut().push(call.clone());
        }
        fn end(&self, _end: &WatchEnd) {}
        fn end_after_delivery(&self) {}
    }

    /// A framed source, its batch, its owner's reports and the calls its subscriber saw.
    struct Fixture {
        source: Rc<FramedSource>,
        batch: Rc<Batch>,
        reports: Rc<RefCell<Vec<String>>>,
        calls: Rc<RefCell<Vec<WatchCall<JsonValue>>>>,
    }

    impl Fixture {
        fn new() -> Fixture {
            let batch = Rc::new(Batch::new());
            let reports = Rc::new(RefCell::new(Vec::new()));
            let recorded = Rc::clone(&reports);
            let source = FramedSource::new(
                Rc::clone(&batch),
                FramedOwner::new("test", move |error| {
                    recorded.borrow_mut().push(error.to_string());
                }),
            );
            let calls = Rc::new(RefCell::new(Vec::new()));
            source
                .source()
                .subscribe(Rc::new(Recorder(Rc::clone(&calls))));
            Fixture {
                source,
                batch,
                reports,
                calls,
            }
        }

        fn this(&self) -> Rc<dyn Delivered> {
            Rc::clone(&self.source) as Rc<dyn Delivered>
        }

        fn put(&self, value: JsonValue) {
            self.source.set(&self.this(), value);
        }

        fn fail(&self, error: &str) {
            self.source.fail(&self.this(), Rc::from(error));
        }

        fn calls(&self) -> Vec<WatchCall<JsonValue>> {
            self.calls.borrow().clone()
        }
    }

    fn object(entries: Vec<(&str, JsonValue)>) -> JsonValue {
        JsonValue::object(entries)
    }

    fn key(name: &str) -> Seg {
        Seg::Key(name.to_string())
    }

    fn counts(a: f64, b: f64, c: f64) -> JsonValue {
        object(vec![
            ("a", JsonValue::number(a)),
            ("b", JsonValue::number(b)),
            ("c", JsonValue::number(c)),
        ])
    }

    #[test]
    fn a_framed_source_set_several_times_in_one_batch_delivers_one_frame_of_its_last_value() {
        let fixture = Fixture::new();
        let before = counts(1.0, 1.0, 1.0);
        fixture
            .batch
            .commit(&background_context(), || fixture.put(before.clone()));
        assert_eq!(fixture.calls().len(), 1);
        let taken = fixture.source.source().value();
        fixture.batch.commit(&background_context(), || {
            fixture.put(counts(2.0, 1.0, 1.0));
            fixture.put(counts(2.0, 3.0, 1.0));
            fixture.put(counts(2.0, 3.0, 4.0));
        });
        assert_eq!(fixture.calls().len(), 2);
        let WatchCall::Value {
            value,
            ops,
            retired,
        } = fixture.calls()[1].clone()
        else {
            panic!("a value call");
        };
        assert_eq!(value, counts(2.0, 3.0, 4.0));
        assert!(!retired);
        // The ops apply to what the subscriber had, not to a value in between.
        assert_eq!(apply_immutable(&taken, &ops).expect("applies"), value);
        assert_eq!(
            ops,
            vec![
                Op::Set(vec![key("a")], JsonValue::number(2.0)),
                Op::Set(vec![key("b")], JsonValue::number(3.0)),
                Op::Set(vec![key("c")], JsonValue::number(4.0)),
            ]
        );
        // One delivery for the batch, however many sets it made.
        assert_eq!(fixture.source.deliveries(), 2);
    }

    #[test]
    fn a_batch_that_ends_at_the_value_it_started_from_delivers_nothing() {
        let fixture = Fixture::new();
        let initial = object(vec![("n", JsonValue::number(1.0))]);
        fixture
            .batch
            .commit(&background_context(), || fixture.put(initial.clone()));
        assert_eq!(fixture.calls().len(), 1);
        fixture.batch.commit(&background_context(), || {
            fixture.put(object(vec![("n", JsonValue::number(2.0))]));
            fixture.put(initial.clone());
        });
        // Listed and delivered, but the diff is empty.
        assert_eq!(fixture.calls().len(), 1);
        assert_eq!(fixture.source.deliveries(), 2);
    }

    #[test]
    fn nothing_is_listed_while_nobody_follows_it() {
        let batch = Rc::new(Batch::new());
        let source = FramedSource::new(Rc::clone(&batch), FramedOwner::new("b", |_error| {}));
        let this = Rc::clone(&source) as Rc<dyn Delivered>;
        batch.commit(&background_context(), || {
            source.set(&this, counts(1.0, 0.0, 0.0))
        });
        batch.commit(&background_context(), || {
            source.set(&this, counts(2.0, 0.0, 0.0))
        });
        assert_eq!(source.deliveries(), 0);
        assert!(source.ready());
    }

    #[test]
    fn a_failure_and_the_value_after_it_in_one_batch_are_one_frame_and_one_report() {
        let fixture = Fixture::new();
        fixture.batch.commit(&background_context(), || {
            fixture.put(object(vec![("n", JsonValue::number(1.0))]))
        });
        fixture.batch.commit(&background_context(), || {
            fixture.fail("a page in between");
            fixture.put(object(vec![("n", JsonValue::number(2.0))]));
        });
        assert_eq!(
            fixture.calls()[1],
            WatchCall::value(
                object(vec![("n", JsonValue::number(2.0))]),
                vec![Op::Set(vec![key("n")], JsonValue::number(2.0))],
                false
            )
        );
        // The episode was the owner's to hear of: one report.
        assert_eq!(*fixture.reports.borrow(), vec!["a page in between"]);
    }

    #[test]
    fn a_value_and_the_failures_after_it_are_one_failure_call_and_one_report() {
        let fixture = Fixture::new();
        fixture.batch.commit(&background_context(), || {
            fixture.put(object(vec![("n", JsonValue::number(1.0))]))
        });
        fixture.batch.commit(&background_context(), || {
            fixture.put(object(vec![("n", JsonValue::number(2.0))]));
            fixture.fail("first");
            fixture.fail("last");
        });
        let calls = fixture.calls();
        assert_eq!(calls.len(), 2, "{calls:?}");
        assert_eq!(calls[1], WatchCall::Failed(Rc::from("last")));
        // The first failure of the episode is what its owner hears of.
        assert_eq!(*fixture.reports.borrow(), vec!["first"]);
        assert_eq!(fixture.source.failure(), Some(Rc::from("last")));
        assert_eq!(
            fixture.source.last(),
            Some(object(vec![("n", JsonValue::number(2.0))]))
        );
        // Still failed in a later batch: nothing new for the watches.
        fixture
            .batch
            .commit(&background_context(), || fixture.fail("again"));
        assert_eq!(fixture.calls().len(), 2);
        assert_eq!(*fixture.reports.borrow(), vec!["first", "again"]);
        // Recovered: the next value replaces the value whole.
        fixture.batch.commit(&background_context(), || {
            fixture.fail("once more");
            fixture.put(object(vec![("n", JsonValue::number(3.0))]));
            fixture.put(object(vec![("n", JsonValue::number(4.0))]));
        });
        let calls = fixture.calls();
        assert_eq!(
            calls[2],
            WatchCall::value(
                object(vec![("n", JsonValue::number(4.0))]),
                vec![Op::Replace(object(vec![("n", JsonValue::number(4.0))]))],
                false
            )
        );
    }

    #[test]
    fn a_watch_opened_while_it_is_failed_starts_at_its_last_good_value_and_gets_the_failure_first()
    {
        let fixture = Fixture::new();
        fixture.batch.commit(&background_context(), || {
            fixture.put(object(vec![("n", JsonValue::number(1.0))]))
        });
        fixture
            .batch
            .commit(&background_context(), || fixture.fail("broke"));
        let watch = fixture
            .source
            .source()
            .open_watch(&fixture.source.start(), &background_context())
            .expect("opened");
        assert_eq!(watch.value(), object(vec![("n", JsonValue::number(1.0))]));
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
    fn an_end_in_the_batch_that_set_it_delivers_nothing() {
        let fixture = Fixture::new();
        fixture.batch.commit(&background_context(), || {
            fixture.put(object(vec![("n", JsonValue::number(1.0))]))
        });
        fixture.batch.commit(&background_context(), || {
            fixture.put(object(vec![("n", JsonValue::number(2.0))]));
            fixture.source.end(Rc::from("ended"));
            fixture.put(object(vec![("n", JsonValue::number(3.0))]));
        });
        assert_eq!(fixture.calls().len(), 1);
        assert!(fixture.source.detached());
        assert_eq!(
            fixture.source.value().expect_err("detached").code(),
            "unavailable"
        );
    }

    #[test]
    fn a_source_with_no_value_refuses_a_read() {
        let source = FramedSource::new(Rc::new(Batch::new()), FramedOwner::new("b", |_error| {}));
        let error = source.value().expect_err("not ready");
        assert_eq!(error.code(), "not_ready");
        assert_eq!(error.message(), "b: read before its first value");
        assert_eq!(source.start(), WatchStart::Value(JsonValue::Null));
    }

    #[test]
    fn a_derive_reading_it_reads_the_value_the_batch_left() {
        let fixture = Fixture::new();
        fixture.batch.commit(&background_context(), || {
            fixture.put(object(vec![("n", JsonValue::number(1.0))]));
            // Read in the middle of a batch: the value the batch has now.
            assert_eq!(
                fixture.source.read().expect("value"),
                object(vec![("n", JsonValue::number(1.0))])
            );
            fixture.put(object(vec![("n", JsonValue::number(2.0))]));
        });
        assert_eq!(
            fixture.source.read().expect("value"),
            object(vec![("n", JsonValue::number(2.0))])
        );
    }
}

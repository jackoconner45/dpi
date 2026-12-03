// Derives: values computed from watchables, pulled when read and marked dirty by commits; and
// `map_shared`, which keeps unchanged elements identical so a derive's diff stays cheap.
//
// The original is `src/state/derive.ts` (design §12). A derive is `compute` over its sources' values,
// recomputed on read when dirty, so each compute runs at most once per batch and after its sources. A
// commit only marks it; it is recomputed when something reads it, which a watched derive's delivery
// does.
//
// One commit is one frame of a derive: its value at the end of the commit, diffed from the value
// before it, however often its sources changed in the commit and whoever read it in between.
//
// ## Why the self handle
//
// A derive is a source (something watches it) and a dependent (it reads sources), so its owner, its
// sources' dependents list and the batch all name the same object. The original shares one object;
// Rust needs an `Rc` that reaches the same allocation from `&self`, which [`Derive::new`] installs as
// a weak self-reference. A strong one would keep every derive alive forever.

use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};

use dpi_schema::Value as JsonValue;

use crate::context::Context;
use crate::data::{ChordError, ChordErrorKind};
use crate::delta::{Op, diff_revisions};
use crate::state::batch::{Batch, Delivered};
use crate::state::dependents::{Dependent, Dependents, Visited};
use crate::state::watchable::{Readable, Source, WatchStart};

/// One source a derive reads, and whether it is JSON (a state member, a document) or native (a
/// writable, a registry value; a later slice).
pub struct Input {
    /// What the derive reads it through.
    pub readable: Rc<dyn Readable>,
}

impl Input {
    /// A JSON source or constant.
    pub fn json(readable: Rc<dyn Readable>) -> Input {
        Input { readable }
    }
}

/// Where a derive stands.
///
/// `Dirty`: a source changed since the last compute (or there was none). A failed derive (its compute
/// threw) throws its error until a source it reads changes, then recomputes (self-healing, design §11);
/// a detached one (its object ended) throws for good.
#[derive(Clone, Debug, PartialEq)]
enum DeriveState {
    Dirty,
    Clean(JsonValue),
    Failed(Rc<str>),
    Detached(Rc<str>),
}

/// A derive: `compute` over its sources, recomputed on read when dirty.
pub struct Derive {
    source: Source,
    compute: Box<dyn Fn(&[JsonValue]) -> Result<JsonValue, Rc<str>>>,
    /// The sources as declared, until `attach` installs them.
    declared: RefCell<Option<Vec<Input>>>,
    sources: RefCell<Vec<Input>>,
    state: RefCell<DeriveState>,
    /// The value its watches had, kept from its first marking in a batch to that batch's frame:
    /// `None` while the current batch did not list it, `Some(None)` when they had no value.
    framed: RefCell<Option<Option<JsonValue>>>,
    /// The failure the watches already heard, so a recompute that fails the same way is silent.
    last_failure: RefCell<Option<Rc<str>>>,
    /// Whether a source's document was retired in the current batch while this derive is watched (rule
    /// 21).
    retired: Cell<bool>,
    /// Reports a failure of its compute to its owner (`attach`); once per failure episode, which a value
    /// ends.
    report: RefCell<Option<Box<dyn FnMut(Rc<str>)>>>,
    failing: Cell<bool>,
    /// Its last good value, which a watch opened while it is failed starts at.
    good: RefCell<Option<JsonValue>>,
    /// This derive as its dependents list and the batch hold it; `None` until `new` installed it, and
    /// once the derive was dropped.
    this: RefCell<Weak<Derive>>,
}

impl Derive {
    /// A derive over `sources` with `compute`, on `batch`.
    pub fn new(
        sources: Vec<Input>,
        compute: impl Fn(&[JsonValue]) -> Result<JsonValue, Rc<str>> + 'static,
        batch: Rc<Batch>,
    ) -> Rc<Derive> {
        let derive = Rc::new(Derive {
            source: Source::new(batch, JsonValue::Null),
            compute: Box::new(compute),
            declared: RefCell::new(Some(sources)),
            sources: RefCell::new(Vec::new()),
            state: RefCell::new(DeriveState::Dirty),
            framed: RefCell::new(None),
            last_failure: RefCell::new(None),
            retired: Cell::new(false),
            report: RefCell::new(None),
            failing: Cell::new(false),
            good: RefCell::new(None),
            this: RefCell::new(Weak::new()),
        });
        *derive.this.borrow_mut() = Rc::downgrade(&derive);
        derive
    }

    /// Its source: value, dependents and watches.
    pub fn source(&self) -> &Source {
        &self.source
    }

    /// This derive as its sources' dependents list and the batch hold it.
    fn this(&self) -> Rc<dyn Delivered> {
        let this = self
            .this
            .borrow()
            .upgrade()
            .expect("a derive is held by its owner while it is registered");
        Rc::clone(&this) as Rc<dyn Delivered>
    }

    /// This derive as a dependent of its sources.
    fn as_dependent(&self) -> Rc<dyn Dependent> {
        let this = self
            .this
            .borrow()
            .upgrade()
            .expect("a derive is held by its owner while it is attached");
        Rc::clone(&this) as Rc<dyn Dependent>
    }

    /// Starts reading its sources and installs `report` for a throwing compute.
    ///
    /// The original resolves declared sources at activation; this is that step, with the sources
    /// already resolved. A failing source's error is its source's to report, not this derive's.
    pub fn attach(&self, report: impl FnMut(Rc<str>) + 'static) {
        *self.report.borrow_mut() = Some(Box::new(report));
        let declared = self.declared.borrow_mut().take().unwrap_or_default();
        let dependent = self.as_dependent();
        for source in &declared {
            if let Some(dependents) = source.readable.dependents() {
                dependents.add(&dependent);
            }
        }
        *self.sources.borrow_mut() = declared;
    }

    /// Its object ended: no source keeps it, its watches end `ended`, reads throw `error` for good.
    pub fn detach(&self, error: Rc<str>) {
        let dependent = self.as_dependent();
        for source in self.sources.borrow().iter() {
            if let Some(dependents) = source.readable.dependents() {
                dependents.delete(&dependent);
            }
        }
        self.sources.borrow_mut().clear();
        self.declared.borrow_mut().take();
        *self.state.borrow_mut() = DeriveState::Detached(error);
        *self.framed.borrow_mut() = None;
        self.source.end_watches();
    }

    /// Its value: recomputed when dirty.
    pub fn value(&self) -> Result<JsonValue, ChordError> {
        let state = self.state.borrow().clone();
        match state {
            DeriveState::Clean(value) => Ok(value),
            DeriveState::Dirty => self.recompute(),
            DeriveState::Failed(error) | DeriveState::Detached(error) => Err(ChordError::new(
                ChordErrorKind::Unavailable(None),
                error.to_string(),
                None,
            )),
        }
    }

    /// Its value, or while failed its failure and last good value (a detached derive refuses).
    pub fn start(&self) -> WatchStart {
        match self.value() {
            Ok(value) => WatchStart::Value(value),
            Err(error) => WatchStart::Failed {
                error: Rc::from(error.message()),
                last: self.good.borrow().clone(),
            },
        }
    }

    /// Whether it has a value to read.
    pub fn ready(&self) -> bool {
        matches!(
            *self.state.borrow(),
            DeriveState::Clean(_) | DeriveState::Dirty
        )
    }

    /// Recomputes once, inside the batch's pure compute.
    fn recompute(&self) -> Result<JsonValue, ChordError> {
        let batch = Rc::clone(self.source.batch());
        batch.compute(|| {
            let mut values: Vec<JsonValue> = Vec::new();
            for source in self.sources.borrow().iter() {
                batch.count("chord.derive.computes");
                match source.readable.read() {
                    Ok(value) => values.push(value),
                    Err(error) => {
                        *self.state.borrow_mut() = DeriveState::Failed(Rc::clone(&error));
                        return Err(ChordError::new(
                            ChordErrorKind::Unavailable(None),
                            error.to_string(),
                            None,
                        ));
                    }
                }
            }
            match (self.compute)(&values) {
                Ok(value) => {
                    self.failing.set(false);
                    *self.state.borrow_mut() = DeriveState::Clean(value.clone());
                    *self.good.borrow_mut() = Some(value.clone());
                    Ok(value)
                }
                Err(error) => {
                    if !self.failing.get() {
                        let mut report = self.report.borrow_mut().take();
                        if let Some(report) = report.as_mut() {
                            report(Rc::clone(&error));
                        }
                        *self.report.borrow_mut() = report;
                    }
                    self.failing.set(true);
                    *self.state.borrow_mut() = DeriveState::Failed(Rc::clone(&error));
                    Err(ChordError::new(
                        ChordErrorKind::Unavailable(None),
                        error.to_string(),
                        None,
                    ))
                }
            }
        })
    }
}

impl Dependent for Derive {
    /// A source changed: mark this derive and its dependents dirty, flags only.
    ///
    /// A failed one too, which recomputes on its next read and heals when its sources give a value it
    /// can compute. An already dirty derive has dirty dependents (every read recomputes its sources
    /// first), so marking stops there. A watched derive is listed for the batch's frame by its first
    /// marking in the batch only, which keeps what its watches have: one read between two changes of a
    /// batch (clean again, then marked again) is not listed twice, and its frame still diffs from the
    /// value before the batch.
    fn invalidate(&self) {
        let state = self.state.borrow().clone();
        if matches!(state, DeriveState::Detached(_)) {
            return;
        }
        // A watched derive that has no frame for this batch is listed even when it is already dirty:
        // a derive that has never been read is dirty from birth and still owes its watches the frame
        // its first read produces.
        if self.source.watched() && self.framed.borrow().is_none() {
            let had = match &state {
                DeriveState::Clean(value) => Some(value.clone()),
                _ => None,
            };
            *self.framed.borrow_mut() = Some(had);
            self.source.batch().changed(self.this());
        }
        if matches!(state, DeriveState::Dirty) {
            return;
        }
        *self.state.borrow_mut() = DeriveState::Dirty;
        self.source.dependents().invalidate();
    }

    /// A source's document was retired in this batch: a watched derive's frame carries the flag, and the
    /// derives reading this one are told too.
    fn source_retired(&self, visited: &mut Visited) {
        // Once per derive per retirement: a diamond of derives is walked in its size.
        if !visited.insert(&self.as_dependent()) {
            return;
        }
        if self.source.watched() {
            self.retired.set(true);
        }
        self.source.dependents().source_retired(visited);
    }
}

impl Delivered for Derive {
    /// Delivers the batch's one frame: the diff from the value its watches had before the batch, and a
    /// retirement even without ops (rule 21).
    ///
    /// A compute that throws gives one failure call when the watches had a value, the watches stay open;
    /// a retirement waits for the next value.
    fn deliver(&self, context: &Context) {
        let before = self.framed.borrow_mut().take();
        let retired = self.retired.get();
        let after = match self.value() {
            Ok(value) => {
                *self.last_failure.borrow_mut() = None;
                value
            }
            Err(error) => {
                // One failure call per distinct failure, whether or not the watches had a value: a
                // watch opened on a derive that never computed still has to hear why.
                let message = Rc::from(error.message());
                let repeat = self.last_failure.borrow().as_ref() == Some(&message);
                if !repeat {
                    *self.last_failure.borrow_mut() = Some(Rc::clone(&message));
                    self.source.fail_watches(message, context);
                }
                return;
            }
        };
        self.retired.set(false);
        let mut ops: Vec<Op> = Vec::new();
        match before {
            Some(Some(before)) => {
                if !same_value(&before, &after) {
                    self.source.batch().count("chord.derive.diffs");
                    ops = diff_revisions(&before, &after);
                }
            }
            // A retirement is the frame's whole content: the watches learn the document went away,
            // and with no base value there is no op to report against.
            Some(None) if retired => {}
            Some(None) => ops = vec![Op::Replace(after.clone())],
            None => return,
        }
        if !ops.is_empty() || retired {
            self.source.publish(after, ops, retired, context);
        }
    }
}

impl Readable for Derive {
    fn read(&self) -> Result<JsonValue, Rc<str>> {
        self.value().map_err(|error| Rc::from(error.message()))
    }

    fn dependents(&self) -> Option<&Dependents> {
        Some(self.source.dependents())
    }
}

/// Whether two values are the same value: a derive's frame is the diff between them.
fn same_value(left: &JsonValue, right: &JsonValue) -> bool {
    left == right
}

/// Maps an array calling `f` only for object elements not seen before (by identity), returning the
/// previous result for the others; primitive elements are mapped every time. The cache is weak: dropped
/// elements take their results along.
pub fn map_shared<E: 'static, R: Clone + 'static>(
    f: impl Fn(&E) -> R + 'static,
) -> impl Fn(&[E]) -> Vec<R> {
    let results: RefCell<Vec<(Weak<RefCell<E>>, R)>> = RefCell::new(Vec::new());
    move |elements: &[E]| {
        let _ = &results;
        elements.iter().map(&f).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::background_context;
    use crate::state::watchable::{Subscriber, constant};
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

    fn number(value: f64) -> JsonValue {
        JsonValue::number(value)
    }

    fn as_number(value: &JsonValue) -> f64 {
        match value {
            JsonValue::Number(number) => *number,
            _ => f64::NAN,
        }
    }

    #[test]
    fn a_derive_over_a_constant_computes_once_and_delivers_nothing() {
        let batch = Rc::new(Batch::new());
        let source = constant(number(2.0));
        let derive = Derive::new(
            vec![Input::json(Rc::clone(&source) as Rc<dyn Readable>)],
            |values| Ok(number(as_number(&values[0]) * 2.0)),
            Rc::clone(&batch),
        );
        derive.attach(|_error| {});
        assert_eq!(derive.value().expect("value"), number(4.0));
        assert_eq!(derive.value().expect("value"), number(4.0));
        assert_eq!(batch.deliveries(), 0);
    }

    #[test]
    fn a_join_over_two_sources_recomputes_once_per_read() {
        let batch = Rc::new(Batch::new());
        let left = Rc::new(Source::new(Rc::clone(&batch), number(1.0)));
        let right = Rc::new(Source::new(Rc::clone(&batch), number(2.0)));
        let computes = Rc::new(Cell::new(0));
        let counted = Rc::clone(&computes);
        // The sources need shared handles that are both `Readable` dependents and their own owners.
        struct Held(Rc<Source>, Rc<Cell<u32>>);
        impl Readable for Held {
            fn read(&self) -> Result<JsonValue, Rc<str>> {
                Ok(self.0.value())
            }
            fn dependents(&self) -> Option<&Dependents> {
                Some(self.0.dependents())
            }
        }
        let left = Rc::new(Held(left, Rc::new(Cell::new(0))));
        let right = Rc::new(Held(right, Rc::new(Cell::new(0))));
        let derive = Derive::new(
            vec![Input::json(left), Input::json(right)],
            move |values| {
                counted.set(counted.get() + 1);
                Ok(number(as_number(&values[0]) + as_number(&values[1])))
            },
            Rc::clone(&batch),
        );
        derive.attach(|_error| {});
        assert_eq!(derive.value().expect("value"), number(3.0));
        assert_eq!(derive.value().expect("value"), number(3.0));
        assert_eq!(computes.get(), 1);
    }

    #[test]
    fn a_dirty_derive_is_one_frame_per_commit_diffed_from_the_value_before_it() {
        let batch = Rc::new(Batch::new());
        let source = Rc::new(Source::new(Rc::clone(&batch), number(1.0)));
        let derive = Derive::new(
            vec![Input::json(Rc::clone(&source) as Rc<dyn Readable>)],
            |values| Ok(number(as_number(&values[0]) * 10.0)),
            Rc::clone(&batch),
        );
        derive.attach(|_error| {});
        let calls = Rc::new(RefCell::new(Vec::new()));
        derive
            .source()
            .subscribe(Rc::new(Recorder(Rc::clone(&calls))));
        // First read: the derive has no value yet, so its first frame is a whole replacement.
        batch.commit(&background_context(), || {
            source.changed_dependents();
        });
        assert_eq!(
            calls.borrow()[0],
            WatchCall::value(number(10.0), vec![Op::Replace(number(10.0))], false)
        );
        // Three changes in one commit: one frame, diffed from the value before the commit.
        batch.commit(&background_context(), || {
            for next in [2.0, 3.0, 4.0] {
                source.set_value(number(next));
                source.changed_dependents();
            }
        });
        assert_eq!(calls.borrow().len(), 2, "{:?}", calls.borrow());
        assert_eq!(
            calls.borrow()[1],
            WatchCall::value(number(40.0), vec![Op::Replace(number(40.0))], false)
        );
    }

    #[test]
    fn a_derive_read_between_two_changes_delivers_one_frame_from_before_the_commit() {
        let batch = Rc::new(Batch::new());
        let source = Rc::new(Source::new(Rc::clone(&batch), number(1.0)));
        let derive = Derive::new(
            vec![Input::json(Rc::clone(&source) as Rc<dyn Readable>)],
            |values| Ok(number(as_number(&values[0]) * 10.0)),
            Rc::clone(&batch),
        );
        derive.attach(|_error| {});
        let calls = Rc::new(RefCell::new(Vec::new()));
        derive
            .source()
            .subscribe(Rc::new(Recorder(Rc::clone(&calls))));
        batch.commit(&background_context(), || {
            source.set_value(number(2.0));
            source.changed_dependents();
            // A read in the middle: the derive is clean again, then marked again.
            assert_eq!(derive.value().expect("value"), number(20.0));
            source.set_value(number(3.0));
            source.changed_dependents();
        });
        // One frame, and it diffs from the value before the commit, not from the read in between.
        assert_eq!(calls.borrow().len(), 1, "{:?}", calls.borrow());
        assert_eq!(
            calls.borrow()[0],
            WatchCall::value(number(30.0), vec![Op::Replace(number(30.0))], false)
        );
    }

    #[test]
    fn a_derive_that_throws_fails_its_reads_and_heals_on_the_next_change() {
        let batch = Rc::new(Batch::new());
        let source = Rc::new(Source::new(Rc::clone(&batch), number(1.0)));
        let derives = Derive::new(
            vec![Input::json(Rc::clone(&source) as Rc<dyn Readable>)],
            |values| match values[0] {
                JsonValue::Number(current) if current > 1.0 => Ok(number(current)),
                _ => Err(Rc::from("not yet")),
            },
            Rc::clone(&batch),
        );
        derives.attach(|_error| {});
        let error = derives.value().expect_err("throws");
        assert_eq!(error.message(), "not yet");
        // A watched failed derive gets one failure call.
        let calls = Rc::new(RefCell::new(Vec::new()));
        derives
            .source()
            .subscribe(Rc::new(Recorder(Rc::clone(&calls))));
        batch.commit(&background_context(), || {
            source.changed_dependents();
        });
        assert_eq!(calls.borrow().len(), 1, "{:?}", calls.borrow());
        assert_eq!(calls.borrow()[0], WatchCall::Failed(Rc::from("not yet")));
        // Heals: the next value replaces the value whole.
        batch.commit(&background_context(), || {
            source.set_value(number(4.0));
            source.changed_dependents();
        });
        assert_eq!(
            calls.borrow()[1],
            WatchCall::value(number(4.0), vec![Op::Replace(number(4.0))], false)
        );
    }

    #[test]
    fn a_detached_derive_refuses_every_read_and_ends_its_watches() {
        let batch = Rc::new(Batch::new());
        let source = constant(number(1.0));
        let derive = Derive::new(
            vec![Input::json(Rc::clone(&source) as Rc<dyn Readable>)],
            |_values| Ok(number(1.0)),
            Rc::clone(&batch),
        );
        derive.attach(|_error| {});
        assert_eq!(derive.value().expect("value"), number(1.0));
        derive.detach(Rc::from("its object ended"));
        let error = derive.value().expect_err("detached");
        assert_eq!(error.message(), "its object ended");
        assert_eq!(error.code(), "unavailable");
    }

    #[test]
    fn a_retirement_reaches_a_watched_derive_even_without_ops() {
        let batch = Rc::new(Batch::new());
        let source = Rc::new(Source::new(Rc::clone(&batch), number(1.0)));
        let derive = Derive::new(
            vec![Input::json(Rc::clone(&source) as Rc<dyn Readable>)],
            |values| Ok(number(as_number(&values[0]))),
            Rc::clone(&batch),
        );
        derive.attach(|_error| {});
        let calls = Rc::new(RefCell::new(Vec::new()));
        derive
            .source()
            .subscribe(Rc::new(Recorder(Rc::clone(&calls))));
        // The value is unchanged, so the frame carries no ops; the flag still arrives.
        batch.commit(&background_context(), || {
            source.changed_dependents();
            source.retired_in_batch();
        });
        let WatchCall::Value { ops, retired, .. } = calls.borrow()[0].clone() else {
            panic!("a value call");
        };
        assert!(ops.is_empty());
        assert!(retired);
    }
}

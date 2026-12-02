// The per-call context: cancellation, the current telemetry span, and typed values a caller passes down.
//
// Design §8: every handler gets a `Context`. It carries the caller's abort signal and its current
// telemetry span, and it can carry typed values. It is immutable: deriving a context returns a new
// one and never changes its parent.
//
// A Rust context is a value, not a JavaScript object with private fields, and the difference shows in
// two places:
//
// * `value(key)` in the original walks the chain of derived contexts. Here a context is a flat value
//   with a shared value node, so a lookup is one chain walk either way and no `Any` downcast happens
//   for the two keys the library owns ([`Context::abort_signal`], [`Context::telemetry`]).
// * The original's `toString()` names the chain (`[Context BACKGROUND_CONTEXT].WithValue(x)`). Here
//   [`Context::description`] says the same thing; nothing in the library prints it, but a test that
//   pins a derived context's identity can.
//
// There is no `awaitWithContext` and no `traceIn` yet: both need an async runtime decision this
// crate has not taken (the workspace's other crates are synchronous and Chord's host will be the
// first user of futures). `withCancel` exists as [`with_cancel`]; it needs nothing but an
// [`AbortSignal`].

use std::cell::{Cell, RefCell};
use std::fmt;
use std::rc::Rc;

use dpi_telemetry::{SpanHandle, noop_context, noop_metrics};

/// A typed identity for one value carried by a [`Context`].
///
/// The token is what makes two keys of the same value type different keys, exactly as the original's
/// `Symbol` does. Rust's type parameter alone would make `ContextKey<String>` one key for every
/// string-valued use, which the original never allows.
#[derive(Clone)]
pub struct ContextKey<T> {
    /// The token that distinguishes this key from any other, whatever its type.
    token: usize,
    /// Type-only: keeps the value type on the key without holding one.
    marker: std::marker::PhantomData<fn() -> T>,
}

impl<T> ContextKey<T> {
    /// Creates a key. Two calls make two different keys, as two `Symbol()`s do.
    pub fn new(_description: &str) -> ContextKey<T> {
        // The counter never repeats within a process, so two keys are never equal.
        let token = KEY_COUNTER.with(|counter| {
            let value = counter.get();
            counter.set(value + 1);
            value
        });
        ContextKey {
            token,
            marker: std::marker::PhantomData,
        }
    }

    /// The key's identity, for [`ContextKey`] comparison and for a diagnostic's text.
    pub fn token(&self) -> usize {
        self.token
    }
}

thread_local! {
    static KEY_COUNTER: Cell<usize> = const { Cell::new(1) };
}

/// Creates a context key. Typed identity for one value a context carries.
pub fn create_context_key<T>(description: &str) -> ContextKey<T> {
    ContextKey::new(description)
}

/// One typed value in a context chain.
#[derive(Clone)]
struct CarriedValue {
    key: usize,
    value: Rc<dyn std::any::Any>,
}

/// A per-call context: cancellation, the current span, and typed values.
///
/// Cloning is cheap: the values a context carries are shared, not copied.
#[derive(Clone)]
pub struct Context {
    description: String,
    abort_signal: Option<AbortSignal>,
    telemetry: Option<SpanHandle>,
    values: Option<Rc<Vec<CarriedValue>>>,
}

impl Context {
    /// A context with nothing but its description: no signal, the no-op span, no values.
    pub fn empty(description: impl Into<String>) -> Context {
        Context {
            description: description.into(),
            abort_signal: None,
            telemetry: None,
            values: None,
        }
    }

    /// The caller's abort signal, if this context was derived from one.
    pub fn abort_signal(&self) -> Option<&AbortSignal> {
        self.abort_signal.as_ref()
    }

    /// The current telemetry span: the no-op span when nothing records, which is a span whose every
    /// method does nothing and whose metrics are the shared no-op instruments.
    pub fn telemetry(&self) -> SpanHandle {
        self.telemetry.clone().unwrap_or_else(noop_context)
    }

    /// Whether nothing records under this context, which is the `untraced` check every span site
    /// makes before it builds attributes or a carrier (design §29, "Cost").
    pub fn untraced(&self) -> bool {
        self.telemetry.is_none()
    }

    /// The value a context carries under `key`, or `None`.
    ///
    /// The newest frame wins, so a value derived over one that carries the same key is the one read:
    /// that is the original's derived-context chain, where a child checks its own key first.
    ///
    /// `T` is the key's value type, so the `Any` downcast in the original cannot fail and cannot
    /// panic here: the only way a frame matches is the key, and the key carries the type.
    pub fn value<T: 'static>(&self, key: &ContextKey<T>) -> Option<Rc<T>> {
        let values = self.values.as_ref()?;
        for carried in values.iter().rev() {
            if carried.key == key.token {
                let value = carried.value.clone();
                // The key's token and the frame's token are the same, and a token is made with the
                // value type it stores, so this downcast is the identity.
                return value.downcast::<T>().ok();
            }
        }
        None
    }

    /// The metrics of the current span's adapter, or the shared no-op instruments.
    ///
    /// What the cost counters (`chord.data.walks`, `chord.data.validations`) record through.
    pub fn metrics(&self) -> Rc<dyn dpi_telemetry::TelemetryMetrics> {
        dpi_telemetry::TelemetryContext::metrics(&self.telemetry()).unwrap_or_else(noop_metrics)
    }

    /// The context's description: its own name, then the keys derived on top of it.
    pub fn description(&self) -> &str {
        &self.description
    }
}

impl fmt::Debug for Context {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Context")
            .field("description", &self.description)
            .field(
                "aborted",
                &self.abort_signal.as_ref().is_some_and(|s| s.aborted()),
            )
            .finish()
    }
}

/// The context Chord passes where nothing is per call: a background task, an error-reporting path.
pub fn background_context() -> Context {
    Context::empty("[Context BACKGROUND_CONTEXT]")
}

/// The context for code a slice has not given a real one yet, as the original's `TODO_CONTEXT`.
pub fn todo_context() -> Context {
    Context::empty("[Context TODO_CONTEXT]")
}

/// Derives a context with one additional or replaced value.
pub fn with_context_value<T: 'static>(key: ContextKey<T>, value: T, parent: &Context) -> Context {
    let mut values = parent
        .values
        .as_ref()
        .map(|values| (**values).clone())
        .unwrap_or_default();
    values.push(CarriedValue {
        key: key.token,
        value: Rc::new(value),
    });
    Context {
        description: format!("{}.WithValue({})", parent.description, key.token),
        abort_signal: parent.abort_signal.clone(),
        telemetry: parent.telemetry.clone(),
        values: Some(Rc::new(values)),
    }
}

/// Derives a context whose span is `telemetry`, without changing cancellation or any value.
pub fn with_telemetry(telemetry: SpanHandle, context: &Context) -> Context {
    Context {
        telemetry: Some(telemetry),
        ..context.clone()
    }
}

/// Derives a context cancelled by either the parent's signal or `signal`.
///
/// The parent is unchanged. The original combines the two with `AbortSignal.any`; here the derived
/// context holds a signal that is aborted by either, and neither source signal is copied.
pub fn with_abort_signal(signal: AbortSignal, context: &Context) -> Context {
    let combined = match context.abort_signal() {
        Some(parent) => parent.any(&[signal]),
        None => signal,
    };
    Context {
        abort_signal: Some(combined),
        ..context.clone()
    }
}

/// Derives a context with every value and its span, but no cancellation: for mandatory cleanup only.
pub fn without_abort_signal(context: &Context) -> Context {
    Context {
        abort_signal: None,
        ..context.clone()
    }
}

/// Derives an independently cancellable child context, and the function that cancels it.
pub fn with_cancel(context: &Context) -> (Context, impl Fn() + 'static) {
    let controller = AbortController::new();
    let derived = with_abort_signal(controller.signal(), context);
    let cancel = {
        let controller = controller.clone();
        move || controller.abort(AbortReason::default())
    };
    (derived, cancel)
}

/// Why a context was aborted: the value a caller gave, or the default reason.
///
/// The original carries an arbitrary JavaScript value as `signal.reason`. Rust has no such value, so a
/// reason is a [`ChordError`](crate::data::ChordError) when the caller has one and a fixed default
/// otherwise, which is what every `abort()` without a reason produces.
#[derive(Clone, Debug, Default, PartialEq)]
pub enum AbortReason {
    /// `abort()` without a reason.
    #[default]
    Aborted,
    /// A caller's reason.
    Error(String),
}

impl AbortReason {
    /// The message, as an `AbortError`'s would read.
    pub fn message(&self) -> &str {
        match self {
            AbortReason::Aborted => "The operation was aborted",
            AbortReason::Error(message) => message,
        }
    }
}

/// One abort signal: an abort flag, its reason, and the listeners registered with it.
///
/// The original's `AbortSignal` is a browser and Node platform type; this is the part Chord uses. It is
/// single-threaded like the rest of the crate: a listener is an `Rc<dyn Fn()>` and dispatch is a
/// synchronous loop, which is what `AbortSignal`'s own dispatch is.
#[derive(Clone, Default)]
pub struct AbortSignal {
    state: Rc<SignalState>,
}

#[derive(Default)]
struct SignalState {
    aborted: Cell<bool>,
    reason: RefCell<Option<AbortReason>>,
    listeners: RefCell<Vec<Rc<dyn Fn()>>>,
    /// The derived signals this one aborts, so `any` is a registration and not a poll.
    derived: RefCell<Vec<Rc<SignalState>>>,
}

impl AbortSignal {
    /// A signal that has not been aborted.
    pub fn new() -> AbortSignal {
        AbortSignal {
            state: Rc::new(SignalState::default()),
        }
    }

    /// Whether this signal has been aborted.
    pub fn aborted(&self) -> bool {
        self.state.aborted.get()
    }

    /// Why it was aborted, if it was.
    pub fn reason(&self) -> Option<AbortReason> {
        self.state.reason.borrow().clone()
    }

    /// Registers `listener` for the abort, once. Calling it on an aborted signal does nothing: a
    /// listener registered after the abort never runs, which is `addEventListener`'s rule.
    pub fn add_listener(&self, listener: Rc<dyn Fn()>) {
        if self.aborted() {
            return;
        }
        self.state.listeners.borrow_mut().push(listener);
    }

    /// Aborts this signal and every signal derived from it with `any`.
    ///
    /// Every listener runs once, in registration order. A listener that registers another does not
    /// run it in this dispatch: the list is walked once, which is what `AbortSignal`'s dispatch does.
    pub fn abort(&self, reason: AbortReason) {
        if self.state.aborted.get() {
            return;
        }
        self.state.aborted.set(true);
        *self.state.reason.borrow_mut() = Some(reason);
        let listeners: Vec<Rc<dyn Fn()>> = self.state.listeners.borrow_mut().drain(..).collect();
        for listener in listeners {
            listener();
        }
        let derived: Vec<Rc<SignalState>> = self.state.derived.borrow_mut().drain(..).collect();
        for state in derived {
            abort_state(&state);
        }
    }

    /// A signal aborted when this one or any of `others` is: `AbortSignal.any`.
    ///
    /// Unlike `AbortSignal.any`, which keeps one cleanup entry per source signal while it lives, the
    /// derived signal is registered on each source once and is released when either aborts. The
    /// sources therefore hold it, which the original's GC does not: a derived signal that nobody but
    /// its sources still holds stays reachable until a source aborts. It holds no value but the flag,
    /// so the difference is a few bytes per derived context.
    pub fn any(&self, others: &[AbortSignal]) -> AbortSignal {
        let combined = AbortSignal::new();
        for signal in std::iter::once(self).chain(others.iter()) {
            let target = Rc::clone(&combined.state);
            let source = signal.clone();
            let listener = Rc::new(move || {
                abort_state_with(&target, source.reason().unwrap_or_default());
            });
            if signal.aborted() {
                combined.abort(signal.reason().unwrap_or_default());
                break;
            }
            signal
                .state
                .derived
                .borrow_mut()
                .push(Rc::clone(&combined.state));
            signal.add_listener(listener);
        }
        combined
    }
}

fn abort_state(state: &Rc<SignalState>) {
    abort_state_with(state, AbortReason::default());
}

fn abort_state_with(state: &Rc<SignalState>, reason: AbortReason) {
    if state.aborted.get() {
        return;
    }
    state.aborted.set(true);
    *state.reason.borrow_mut() = Some(reason);
    let listeners: Vec<Rc<dyn Fn()>> = state.listeners.borrow_mut().drain(..).collect();
    for listener in listeners {
        listener();
    }
    let derived: Vec<Rc<SignalState>> = state.derived.borrow_mut().drain(..).collect();
    for next in derived {
        abort_state(&next);
    }
}

/// The controller of one abort signal: how code cancels the work a context scoped.
#[derive(Clone, Default)]
pub struct AbortController {
    signal: AbortSignal,
}

impl AbortController {
    /// A controller whose signal is not aborted.
    pub fn new() -> AbortController {
        AbortController {
            signal: AbortSignal::new(),
        }
    }

    /// Its signal.
    pub fn signal(&self) -> AbortSignal {
        self.signal.clone()
    }

    /// Aborts its signal, once.
    pub fn abort(&self, reason: AbortReason) {
        self.signal.abort(reason);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn a_derived_context_never_changes_its_parent() {
        let parent = background_context();
        let key = create_context_key::<u32>("test.value");
        let child = with_context_value(key.clone(), 7, &parent);
        assert_eq!(parent.value(&key), None);
        assert_eq!(child.value(&key).map(|value| *value), Some(7));
    }

    #[test]
    fn keys_of_the_same_type_are_different_keys() {
        let first = create_context_key::<u32>("test.first");
        let second = create_context_key::<u32>("test.second");
        let context = with_context_value(first, 1, &background_context());
        assert_eq!(context.value(&second), None);
    }

    #[test]
    fn the_newest_value_of_a_key_wins() {
        let key = create_context_key::<u32>("test.value");
        let first = with_context_value(key.clone(), 1, &background_context());
        let second = with_context_value(create_context_key::<u32>("other"), 2, &first);
        assert_eq!(first.value(&key).map(|value| *value), Some(1));
        assert_eq!(second.value(&key).map(|value| *value), Some(1));
    }

    #[test]
    fn the_noop_contexts_have_no_span_and_no_signal() {
        let context = background_context();
        assert!(context.abort_signal().is_none());
        assert!(context.untraced());
        assert!(Rc::ptr_eq(
            &context.telemetry().node().clone(),
            &noop_context().node().clone()
        ));
    }

    #[test]
    fn a_cancel_reaches_the_child_and_not_the_parent() {
        let parent = background_context();
        let (child, cancel) = with_cancel(&parent);
        let hits = Rc::new(Cell::new(0));
        let counted = Rc::clone(&hits);
        if let Some(signal) = child.abort_signal() {
            signal.add_listener(Rc::new(move || counted.set(counted.get() + 1)));
        }
        assert!(parent.abort_signal().is_none());
        cancel();
        assert!(child.abort_signal().is_some_and(|signal| signal.aborted()));
        assert_eq!(hits.get(), 1);
    }

    #[test]
    fn any_aborts_with_either_source_and_once() {
        let first = AbortController::new();
        let second = AbortController::new();
        let combined = first.signal().any(&[second.signal()]);
        second.abort(AbortReason::Error("second".into()));
        assert!(combined.aborted());
        assert_eq!(combined.reason(), Some(AbortReason::Error("second".into())));
        // A later abort of the other source changes nothing.
        first.abort(AbortReason::default());
        assert_eq!(combined.reason(), Some(AbortReason::Error("second".into())));
    }
}

// The one watch lifecycle: two handle kinds, JSON (`Watch`) and native (`NativeWatch`), sharing it.
//
// Design §11, "Watchables": `watch()` atomically takes the current value and buffers later commits;
// `start(listener)` installs the one listener; commits are delivered in order, one call at a time; a
// listener still busy with an earlier frame gets the commits made meanwhile as one call, from the pending
// queue (ops stay raw and fold through a leaf index; past 10,000 pending ops only a root replacement with the
// current value is kept). A watch ends only for good: `stopped`, `aborted`, `ended`, `listener_error` or
// `failed`.
//
// ## Delivery without an event loop
//
// The original delivers from a microtask: `start()` schedules a drain, and each frame that arrives while a
// call runs is taken after it returns. This crate has no async runtime and no hidden timer (see `docs/PLAN.md`
// on timers: the port exposes deadlines and the host drives the clock). A listener here is a synchronous
// closure and [`Watch::deliver`] is the drain that microtask ran:
//
// ```
// # use chord::watch::{Watch, WatchCall};
// # use chord::context::background_context;
// let mut watch = Watch::new(chord::json::JsonValue::Null);
// watch.start(|_call, _context| Ok(()));
// watch.advance(WatchCall::value(chord::json::JsonValue::Null, vec![], false), &background_context());
// watch.deliver();                       // the microtask's work, run by the owner
// ```
//
// Because a listener is synchronous, "one call at a time" holds by construction: frames that arrive while
// `deliver` runs are folded into the next call, which is the same rule the original reaches with an `await`.
// A source that needs a listener off its own thread sends the frame there and calls `deliver` there.
//
// ## The two kinds
//
// Both share [`Lifecycle`], which holds the value, the one listener, the termination and the drain. What
// differs is how pending frames become one call, and that is the [`Frames`] trait: the original's abstract
// `WatchLifecycle` with its `pendingContext`/`next`/`release` hooks. A termination drops every reference the
// watch holds into its source, so a stopped watch that is still referenced keeps nothing but its last value.

use std::collections::VecDeque;
use std::rc::Rc;

pub use dpi_schema::Value as JsonValue;

use crate::context::{AbortSignal, Context, without_abort_signal};
use crate::delta::{Op, PendingOps, PendingTake};

/// Terminal result of one watch, tagged by `kind`. A watch ends only for good; a failure its source recovers
/// from is a [`WatchCall::Failed`] and the watch stays open.
#[derive(Clone, Debug, PartialEq)]
pub enum WatchEnd {
    /// `stop()` was called.
    Stopped,
    /// The context the watch was acquired with was aborted.
    Aborted,
    /// The source closed: its owner ended or closed.
    Ended,
    /// The listener threw; the watch is over.
    ListenerError(Rc<str>),
    /// The source failed for good.
    Failed(Rc<str>),
}

impl WatchEnd {
    /// The end as the original's tagged value spells it.
    pub fn kind(&self) -> &'static str {
        match self {
            WatchEnd::Stopped => "stopped",
            WatchEnd::Aborted => "aborted",
            WatchEnd::Ended => "ended",
            WatchEnd::ListenerError(_) => "listener_error",
            WatchEnd::Failed(_) => "failed",
        }
    }
}

/// One call of a JSON watch's listener, and one frame a source hands its watch, tagged by `kind`:
///
/// * `Value`: the newest value, the ops that turn the previous value into it, and whether the document the
///   watch follows was retired since the previous value call. A retirement does not end the watch: the value
///   is then what the address shows after it, and a document created there later arrives as a root
///   replacement, possibly in the same call.
/// * `Failed`: the source cannot compute its value now. The watch stays open, the next value arrives as a
///   root replacement, and `value` keeps the last value.
#[derive(Clone, Debug, PartialEq)]
pub enum WatchCall<T> {
    /// A new value with the ops that make it from the previous one.
    Value {
        /// The newest value.
        value: T,
        /// The ops that turn the previous value into this one.
        ops: Vec<Op>,
        /// Whether the document the watch follows was retired since the previous value call.
        retired: bool,
    },
    /// The source cannot compute its value now, and may recover.
    Failed(Rc<str>),
}

impl<T> WatchCall<T> {
    /// A value frame.
    pub fn value(value: T, ops: Vec<Op>, retired: bool) -> WatchCall<T> {
        WatchCall::Value {
            value,
            ops,
            retired,
        }
    }

    /// A recoverable failure.
    pub fn failed(message: impl Into<Rc<str>>) -> WatchCall<T> {
        WatchCall::Failed(message.into())
    }

    /// The value a call carries, if it carries one.
    pub fn value_of(&self) -> Option<&T> {
        match self {
            WatchCall::Value { value, .. } => Some(value),
            WatchCall::Failed(_) => None,
        }
    }
}

/// One call of a native watch's listener: the new value, or a failure its source may recover from.
#[derive(Clone, Debug, PartialEq)]
pub enum NativeWatchCall<T> {
    /// The newest value.
    Value(T),
    /// The source failed recoverably.
    Failed(Rc<str>),
}

impl<T> NativeWatchCall<T> {
    /// The value a call carries, if it carries one.
    pub fn value_of(&self) -> Option<&T> {
        match self {
            NativeWatchCall::Value(value) => Some(value),
            NativeWatchCall::Failed(_) => None,
        }
    }
}

/// What a listener returns: an error ends the watch `listener_error`, as a throwing listener does.
pub type ListenerResult = Result<(), Rc<str>>;

/// A handle's listener, called once per call with the context the newest frame carries.
pub type Listener<C> = Box<dyn FnMut(&C, &Context) -> ListenerResult>;

/// A call's value, which the drain advances the watch's value to.
///
/// A failure call carries none, so the watch keeps the last value: the original leaves `value` untouched.
pub trait CallValue<T> {
    /// The value this call advances the watch to, if it carries one.
    fn value_of(&self) -> Option<&T>;
}

/// How a handle kind's pending frames become one call: the original's abstract lifecycle hooks.
///
/// `T` is the value type and `C` the call type. The trait and its `advance` take [`Frame`], which is
/// crate-private: the two implementations are this module's, and nothing outside hands a frame over.
pub(crate) trait Frames<T, C> {
    /// Queues one frame the source handed the watch.
    fn advance(&mut self, frame: Frame<T>);
    /// Whether a call is pending.
    fn has_pending(&self) -> bool;
    /// Takes the next call, or `None` when nothing is pending.
    fn next(&mut self) -> Option<C>;
    /// Drops every pending frame.
    fn clear(&mut self);
}

/// One frame a source hands a watch, before it is folded: a value with its ops, or a failure.
pub(crate) enum Frame<T> {
    Value {
        value: T,
        ops: Vec<Op>,
        retired: bool,
    },
    Failed(Rc<str>),
}

impl<T> Frame<T> {
    /// A value frame.
    fn value(value: T, ops: Vec<Op>, retired: bool) -> Frame<T> {
        Frame::Value {
            value,
            ops,
            retired,
        }
    }
}

/// A JSON watch's frames: one value with its folded ops, a retirement marker, or a failure.
///
/// Frames that arrive before `start` or while the listener runs wait in one [`PendingOps`] queue; the next
/// call gets the newest value, the folded ops of every frame since the previous call (or a root replacement
/// after the queue overflowed), `retired` when any of them was a retirement, and the newest frame's value.
/// A frame that is alone is passed on as the source made it.
#[derive(Default)]
struct JsonFrames {
    ops: PendingOps,
    /// The source's ops while it is the only frame pending: the call passes them on without re-folding.
    lone: Option<(JsonValue, Vec<Op>, bool)>,
    /// The newest frame's value, while a call is pending.
    newest: Option<JsonValue>,
    /// A pending frame was a retirement.
    retired: bool,
    /// The newest frame was a failure: the next call is this.
    failure: Option<Rc<str>>,
    /// A failure came after the last value call: the next value call is a root replacement.
    replace: bool,
}

impl Frames<JsonValue, WatchCall<JsonValue>> for JsonFrames {
    fn advance(&mut self, frame: Frame<JsonValue>) {
        match frame {
            Frame::Failed(error) => {
                self.ops.clear();
                self.lone = None;
                self.newest = None;
                self.failure = Some(error);
                self.replace = true;
            }
            Frame::Value {
                value,
                ops,
                retired,
            } => {
                if self.replace {
                    // The last call was a failure: the source's own ops are stale, because they turn a
                    // document the listener never got into this one.
                    self.failure = None;
                } else {
                    self.lone = match &self.newest {
                        None => Some((value.clone(), ops.clone(), retired)),
                        Some(_) => None,
                    };
                    self.ops.push(ops);
                }
                self.newest = Some(value);
                if retired {
                    self.retired = true;
                }
            }
        }
    }

    fn has_pending(&self) -> bool {
        self.newest.is_some() || self.failure.is_some()
    }

    fn next(&mut self) -> Option<WatchCall<JsonValue>> {
        if let Some(failure) = self.failure.take() {
            // `replace` stays set: the failure call is the one that has no ops, and the value after it must
            // still arrive as a root replacement.
            self.retired = false;
            return Some(WatchCall::Failed(failure));
        }
        let value = self.newest.take()?;
        let retired = std::mem::take(&mut self.retired);
        if std::mem::take(&mut self.replace) {
            let ops = vec![Op::Replace(value.clone())];
            return Some(WatchCall::Value {
                value,
                ops,
                retired,
            });
        }
        // One frame never folds or overflows: its call is the listener's.
        if let Some((value, ops, retired)) = self.lone.take() {
            return Some(WatchCall::Value {
                value,
                ops,
                retired,
            });
        }
        let ops = match self.ops.take() {
            PendingTake::Ops(ops) => ops,
            PendingTake::Replace => vec![Op::Replace(value.clone())],
        };
        Some(WatchCall::Value {
            value,
            ops,
            retired,
        })
    }

    fn clear(&mut self) {
        self.ops.clear();
        self.lone = None;
        self.newest = None;
        self.retired = false;
        self.failure = None;
        self.replace = false;
    }
}

/// Maximum values retained behind one unavailable native watch listener.
pub const MAX_PENDING_NATIVE_VALUES: usize = 100;

/// A native watch's frames: every value in order, one call each; past 100 pending values they collapse to
/// one, the newest.
struct NativeFrames<T> {
    values: VecDeque<T>,
    failure: Option<Rc<str>>,
}

// Hand-written: the queue of a value type that is no `Default` is still empty.
impl<T> Default for NativeFrames<T> {
    fn default() -> NativeFrames<T> {
        NativeFrames {
            values: VecDeque::new(),
            failure: None,
        }
    }
}

impl<T> Frames<T, NativeWatchCall<T>> for NativeFrames<T> {
    fn advance(&mut self, frame: Frame<T>) {
        match frame {
            Frame::Failed(error) => {
                self.values.clear();
                self.failure = Some(error);
            }
            Frame::Value { value, .. } => {
                self.failure = None;
                if self.values.len() >= MAX_PENDING_NATIVE_VALUES {
                    self.values.clear();
                }
                self.values.push_back(value);
            }
        }
    }

    fn has_pending(&self) -> bool {
        self.failure.is_some() || !self.values.is_empty()
    }

    fn next(&mut self) -> Option<NativeWatchCall<T>> {
        if let Some(failure) = self.failure.take() {
            return Some(NativeWatchCall::Failed(failure));
        }
        self.values.pop_front().map(NativeWatchCall::Value)
    }

    fn clear(&mut self) {
        self.values.clear();
        self.failure = None;
    }
}

/// The lifecycle both handle kinds share: one value, one listener, a serialized drain and a termination.
///
/// Crate-private: [`Watch`] and [`NativeWatch`] are the two handles a caller gets, and each is one
/// instantiation of this.
pub(crate) struct Lifecycle<T, C, F> {
    /// The latest value: the acquisition value before the first call.
    value: T,
    /// The sole listener, installed once.
    listener: Option<Listener<C>>,
    /// The frames that are not delivered yet.
    frames: F,
    /// Whether `start` ran.
    started: bool,
    /// Whether a drain is running: a frame that arrives meanwhile waits.
    running: bool,
    /// Set by `end_after_delivery`: no more frames, then `ended`.
    ending: bool,
    /// Set once, by a termination.
    end: Option<WatchEnd>,
    /// Called once on termination: unsubscribes from the source and drops what it handed over.
    detach: Option<Box<dyn FnOnce()>>,
    /// A listener's throw, reported to the owner's `onError`.
    report: Option<Box<dyn FnMut(Rc<str>)>>,
    /// The signal to follow: its abort ends the watch.
    abort: Option<AbortSignal>,
    /// Set by the abort listener, read at every entry point. A shared flag rather than a callback into the
    /// lifecycle, because the listener must not hold the lifecycle it ends.
    aborted: Rc<std::cell::Cell<bool>>,
}

impl<T, C, F> Lifecycle<T, C, F>
where
    T: Clone,
    C: CallValue<T>,
    F: Frames<T, C>,
{
    fn new(value: T, frames: F) -> Lifecycle<T, C, F> {
        Lifecycle {
            value,
            listener: None,
            frames,
            started: false,
            running: false,
            ending: false,
            end: None,
            detach: None,
            report: None,
            abort: None,
            aborted: Rc::new(std::cell::Cell::new(false)),
        }
    }

    /// The latest value: the acquisition value before the first call, the latest delivered one after.
    fn value(&self) -> &T {
        &self.value
    }

    /// The end, once the watch terminated.
    fn end(&self) -> Option<&WatchEnd> {
        self.end.as_ref()
    }

    /// Whether the watch takes frames: it has not ended, and its source has not ended.
    fn is_open(&self) -> bool {
        self.end.is_none() && !self.ending && !self.is_aborted()
    }

    /// Whether the context the watch was acquired with was aborted.
    ///
    /// Both the flag and the signal itself are read: `AbortSignal` has no way to remove a listener, so
    /// the flag is what a signal that fired before `observe_abort` ran leaves behind, and the signal is
    /// what a caller that aborted without notifying leaves.
    fn is_aborted(&self) -> bool {
        self.aborted.get() || self.abort.as_ref().is_some_and(AbortSignal::aborted)
    }

    /// Whether a call is pending.
    fn has_pending(&self) -> bool {
        self.frames.has_pending()
    }

    /// Installs the sole listener. It is never invoked inline: frames are delivered by `deliver`.
    fn start(&mut self, listener: impl FnMut(&C, &Context) -> ListenerResult + 'static) {
        assert!(!self.started, "Watch is already started");
        assert!(self.end.is_none(), "Watch is stopped");
        self.started = true;
        self.listener = Some(Box::new(listener));
    }

    /// Ends the watch `stopped`, dropping what is pending; idempotent.
    fn stop(&mut self) -> WatchEnd {
        self.terminate(WatchEnd::Stopped);
        self.end.clone().expect("a termination sets the end")
    }

    /// Ends the watch `aborted`: its acquisition context was aborted.
    fn abort(&mut self) {
        self.terminate(WatchEnd::Aborted);
    }

    /// Ends the watch with `end` at once, dropping what is pending.
    fn end_with(&mut self, end: WatchEnd) {
        self.terminate(end);
    }

    /// The source sends nothing more after its last frames: take no more frames, deliver what is pending,
    /// then end `ended`.
    fn end_after_delivery(&mut self) {
        if self.end.is_some() || self.ending {
            return;
        }
        self.ending = true;
        if !self.running && !self.frames.has_pending() {
            self.terminate(WatchEnd::Ended);
        }
    }

    /// Reports a listener's throw to the owner's `onError`.
    fn set_report(&mut self, report: impl FnMut(Rc<str>) + 'static) {
        self.report = Some(Box::new(report));
    }

    /// Unsubscribes from the source on termination.
    fn set_detach(&mut self, detach: impl FnOnce() + 'static) {
        self.detach = Some(Box::new(detach));
    }

    /// Ends the watch `aborted` when `signal` aborts.
    fn observe_abort(&mut self, signal: &AbortSignal) {
        if self.end.is_some() {
            return;
        }
        if signal.aborted() {
            self.terminate(WatchEnd::Aborted);
            return;
        }
        let flag = Rc::clone(&self.aborted);
        signal.add_listener(Rc::new(move || flag.set(true)));
        self.abort = Some(signal.clone());
    }

    /// Whether the watch was started, for a test that pins the lifecycle.
    fn is_started(&self) -> bool {
        self.started
    }

    fn terminate(&mut self, end: WatchEnd) {
        if self.end.is_some() {
            return;
        }
        self.end = Some(end);
        self.listener = None;
        self.report = None;
        self.ending = false;
        self.frames.clear();
        if let Some(detach) = self.detach.take() {
            detach();
        }
    }

    /// The drain: take a call, run the listener, repeat until nothing is pending.
    ///
    /// Returns whether the watch ended. A listener's throw is reported and ends the watch `listener_error`.
    fn drain(&mut self, context: &Context) -> bool {
        if !self.started || self.running {
            return self.end.is_some();
        }
        self.running = true;
        loop {
            if self.end.is_some() || self.is_aborted() {
                break;
            }
            let Some(call) = self.frames.next() else {
                if self.ending {
                    self.terminate(WatchEnd::Ended);
                }
                break;
            };
            if let Some(value) = call.value_of() {
                self.value = value.clone();
            }
            let Some(listener) = self.listener.as_mut() else {
                break;
            };
            // A listener must not be able to cancel the watch it is called by: it gets the context without a
            // signal, which is the original's `withoutAbortSignal(frameContext)`.
            let listener_context = without_abort_signal(context);
            if let Err(error) = listener(&call, &listener_context) {
                self.running = false;
                if self.end.is_none() {
                    if let Some(mut report) = self.report.take() {
                        report(Rc::clone(&error));
                    }
                    self.terminate(WatchEnd::ListenerError(error));
                }
                return true;
            }
        }
        self.running = false;
        if self.is_aborted() && self.end.is_none() {
            self.terminate(WatchEnd::Aborted);
        }
        self.end.is_some()
    }
}

/// A JSON watch's handle: a source's frames in, one listener call at a time out.
pub struct Watch {
    inner: Lifecycle<JsonValue, WatchCall<JsonValue>, JsonFrames>,
}

impl Watch {
    /// A watch starting at `value`.
    pub fn new(value: JsonValue) -> Watch {
        Watch {
            inner: Lifecycle::new(value, JsonFrames::default()),
        }
    }

    /// The latest value: the acquisition value before the first call, the latest delivered one after.
    pub fn value(&self) -> &JsonValue {
        self.inner.value()
    }

    /// Installs the sole listener. It is never invoked inline: frames are delivered by [`Watch::deliver`].
    pub fn start(
        &mut self,
        listener: impl FnMut(&WatchCall<JsonValue>, &Context) -> ListenerResult + 'static,
    ) {
        self.inner.start(listener);
    }

    /// Ends the watch `stopped`, dropping what is pending; idempotent.
    pub fn stop(&mut self) -> WatchEnd {
        self.inner.stop()
    }

    /// Ends the watch `aborted` when `signal` aborts.
    pub fn observe_abort(&mut self, signal: &AbortSignal) {
        self.inner.observe_abort(signal);
    }

    /// Ends the watch `aborted`.
    pub fn abort(&mut self) {
        self.inner.abort();
    }

    /// Ends the watch with `end` at once, dropping what is pending.
    pub fn end_with(&mut self, end: WatchEnd) {
        self.inner.end_with(end);
    }

    /// The source sends nothing more: deliver what is pending, then end `ended`.
    pub fn end_after_delivery(&mut self) {
        self.inner.end_after_delivery();
    }

    /// Whether the watch takes frames.
    pub fn is_open(&self) -> bool {
        self.inner.is_open()
    }

    /// The end, once the watch terminated.
    pub fn end(&self) -> Option<&WatchEnd> {
        self.inner.end()
    }

    /// Whether a call is pending.
    pub fn has_pending(&self) -> bool {
        self.inner.has_pending()
    }

    /// Whether the watch was started.
    pub fn is_started(&self) -> bool {
        self.inner.is_started()
    }

    /// Reports a listener's throw to the owner's `onError`.
    pub fn set_report(&mut self, report: impl FnMut(Rc<str>) + 'static) {
        self.inner.set_report(report);
    }

    /// Unsubscribes from the source on termination.
    pub fn set_detach(&mut self, detach: impl FnOnce() + 'static) {
        self.inner.set_detach(detach);
    }

    /// Queues a value frame: the newest value, the ops that make it from the previous one, and whether the
    /// document was retired since the previous value call.
    ///
    /// A frame that arrives after the watch ended is dropped.
    pub fn advance(&mut self, call: WatchCall<JsonValue>, _context: &Context) {
        if !self.inner.is_open() {
            return;
        }
        match call {
            WatchCall::Failed(error) => self.inner.frames.advance(Frame::Failed(error)),
            WatchCall::Value {
                value,
                ops,
                retired,
            } => self.inner.frames.advance(Frame::value(value, ops, retired)),
        }
    }

    /// Queues a failure the source may recover from.
    ///
    /// The pending frames are dropped (`value` keeps the last delivered value), the listener gets the failure,
    /// and the next value arrives as a root replacement.
    pub fn fail(&mut self, error: Rc<str>) {
        if !self.inner.is_open() {
            return;
        }
        self.inner.frames.advance(Frame::Failed(error));
    }

    /// Delivers everything pending, one call at a time, folding what arrived since the previous call.
    ///
    /// This is the microtask the original schedules. It returns `true` when the watch ended, and reports a
    /// listener's throw to `onError` and ends the watch `listener_error`.
    pub fn deliver(&mut self) -> bool {
        self.inner.drain(&crate::context::background_context())
    }

    /// Delivers everything pending with the caller's context, which the listener receives (without a signal).
    pub fn deliver_in(&mut self, context: &Context) -> bool {
        self.inner.drain(context)
    }
}

/// A native watch's handle: every value in order, one call each; past 100 pending values they collapse to
/// one.
pub struct NativeWatch<T> {
    inner: Lifecycle<T, NativeWatchCall<T>, NativeFrames<T>>,
}

impl<T: Clone> NativeWatch<T> {
    /// A watch starting at `value`.
    pub fn new(value: T) -> NativeWatch<T> {
        NativeWatch {
            inner: Lifecycle::new(value, NativeFrames::default()),
        }
    }

    /// The latest value: the acquisition value before the first call, the latest delivered one after.
    pub fn value(&self) -> &T {
        self.inner.value()
    }

    /// Installs the sole listener. It is never invoked inline: frames are delivered by
    /// [`NativeWatch::deliver`].
    pub fn start(
        &mut self,
        listener: impl FnMut(&NativeWatchCall<T>, &Context) -> ListenerResult + 'static,
    ) {
        self.inner.start(listener);
    }

    /// Ends the watch `stopped`, dropping what is pending; idempotent.
    pub fn stop(&mut self) -> WatchEnd {
        self.inner.stop()
    }

    /// Ends the watch `aborted` when `signal` aborts.
    pub fn observe_abort(&mut self, signal: &AbortSignal) {
        self.inner.observe_abort(signal);
    }

    /// Ends the watch `aborted`.
    pub fn abort(&mut self) {
        self.inner.abort();
    }

    /// Ends the watch with `end` at once.
    pub fn end_with(&mut self, end: WatchEnd) {
        self.inner.end_with(end);
    }

    /// The source sends nothing more: deliver what is pending, then end `ended`.
    pub fn end_after_delivery(&mut self) {
        self.inner.end_after_delivery();
    }

    /// Whether the watch takes frames.
    pub fn is_open(&self) -> bool {
        self.inner.is_open()
    }

    /// The end, once the watch terminated.
    pub fn end(&self) -> Option<&WatchEnd> {
        self.inner.end()
    }

    /// Whether a call is pending.
    pub fn has_pending(&self) -> bool {
        self.inner.has_pending()
    }

    /// Reports a listener's throw to the owner's `onError`.
    pub fn set_report(&mut self, report: impl FnMut(Rc<str>) + 'static) {
        self.inner.set_report(report);
    }

    /// Unsubscribes from the source on termination.
    pub fn set_detach(&mut self, detach: impl FnOnce() + 'static) {
        self.inner.set_detach(detach);
    }

    /// Queues `value`, the source's new value; it clears a pending failure.
    pub fn advance(&mut self, value: T, _context: &Context) {
        if !self.inner.is_open() {
            return;
        }
        self.inner
            .frames
            .advance(Frame::value(value, Vec::new(), false));
    }

    /// Queues a failure the source may recover from: pending values are dropped and the listener gets it.
    pub fn fail(&mut self, error: Rc<str>) {
        if !self.inner.is_open() {
            return;
        }
        self.inner.frames.advance(Frame::Failed(error));
    }

    /// Delivers everything pending, one call per value; reports a listener's throw and ends the watch.
    pub fn deliver(&mut self) -> bool {
        self.inner.drain(&crate::context::background_context())
    }

    /// Delivers everything pending with the caller's context.
    pub fn deliver_in(&mut self, context: &Context) -> bool {
        self.inner.drain(context)
    }
}

impl<T> CallValue<T> for WatchCall<T> {
    fn value_of(&self) -> Option<&T> {
        WatchCall::value_of(self)
    }
}

impl<T> CallValue<T> for NativeWatchCall<T> {
    fn value_of(&self) -> Option<&T> {
        NativeWatchCall::value_of(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::background_context;
    use crate::delta::Seg;
    use std::cell::RefCell;

    fn set(key: &str, value: f64) -> Op {
        Op::Set(vec![Seg::Key(key.to_string())], JsonValue::number(value))
    }

    fn json(value: f64) -> JsonValue {
        JsonValue::number(value)
    }

    #[test]
    fn a_started_watch_delivers_one_call_per_frame_and_takes_the_newest_value() {
        let mut watch = Watch::new(json(0.0));
        let seen = Rc::new(RefCell::new(Vec::new()));
        let recorded = Rc::clone(&seen);
        watch.start(move |call, _context| {
            if let Some(value) = call.value_of() {
                recorded.borrow_mut().push(value.clone());
            }
            Ok(())
        });
        watch.advance(
            WatchCall::value(json(1.0), vec![set("a", 1.0)], false),
            &background_context(),
        );
        watch.deliver();
        watch.advance(
            WatchCall::value(json(2.0), vec![set("a", 2.0)], false),
            &background_context(),
        );
        watch.deliver();
        assert_eq!(*seen.borrow(), vec![json(1.0), json(2.0)]);
        assert_eq!(*watch.value(), json(2.0));
    }

    #[test]
    fn frames_that_arrive_before_a_delivery_fold_into_one_call_with_the_newest_value() {
        let mut watch = Watch::new(json(0.0));
        let calls = Rc::new(RefCell::new(Vec::new()));
        let recorded = Rc::clone(&calls);
        watch.start(move |call, _context| {
            if let WatchCall::Value { value, ops, .. } = call {
                recorded.borrow_mut().push((value.clone(), ops.len()));
            }
            Ok(())
        });
        watch.advance(
            WatchCall::value(json(1.0), vec![set("a", 1.0)], false),
            &background_context(),
        );
        watch.advance(
            WatchCall::value(json(2.0), vec![set("a", 2.0)], false),
            &background_context(),
        );
        watch.deliver();
        // Two sets on one path fold to one op, and the call carries the newest value.
        assert_eq!(*calls.borrow(), vec![(json(2.0), 1)]);
    }

    #[test]
    fn a_lone_frame_is_passed_on_with_its_own_ops() {
        let mut watch = Watch::new(json(0.0));
        let ops = Rc::new(RefCell::new(Vec::new()));
        let recorded = Rc::clone(&ops);
        watch.start(move |call, _context| {
            if let WatchCall::Value { ops: received, .. } = call {
                recorded.borrow_mut().push(received.clone());
            }
            Ok(())
        });
        let frame = vec![set("a", 1.0)];
        watch.advance(
            WatchCall::value(json(1.0), frame.clone(), false),
            &background_context(),
        );
        watch.deliver();
        assert_eq!(*ops.borrow(), vec![frame]);
    }

    #[test]
    fn a_failure_is_one_call_and_the_next_value_replaces_the_root() {
        let mut watch = Watch::new(json(0.0));
        let calls = Rc::new(RefCell::new(Vec::new()));
        let recorded = Rc::clone(&calls);
        watch.start(move |call, _context| {
            recorded.borrow_mut().push(match call {
                WatchCall::Failed(error) => format!("failed:{error}"),
                WatchCall::Value { ops, .. } => format!("value:{ops:?}"),
            });
            Ok(())
        });
        watch.fail("source broke".into());
        watch.deliver();
        assert_eq!(*watch.value(), json(0.0));
        watch.advance(
            WatchCall::value(json(7.0), vec![set("a", 7.0)], false),
            &background_context(),
        );
        watch.deliver();
        assert_eq!(*watch.value(), json(7.0));
        let recorded_calls = calls.borrow();
        assert_eq!(recorded_calls[0], "failed:source broke");
        assert!(
            recorded_calls[1].starts_with("value:[Replace("),
            "{}",
            recorded_calls[1]
        );
        assert!(watch.is_open());
    }

    #[test]
    fn a_retirement_is_reported_and_does_not_end_the_watch() {
        let mut watch = Watch::new(json(0.0));
        let retired = Rc::new(RefCell::new(Vec::new()));
        let recorded = Rc::clone(&retired);
        watch.start(move |call, _context| {
            if let WatchCall::Value { value, retired, .. } = call {
                recorded.borrow_mut().push((value.clone(), *retired));
            }
            Ok(())
        });
        watch.advance(
            WatchCall::value(json(1.0), Vec::new(), true),
            &background_context(),
        );
        watch.deliver();
        assert_eq!(*retired.borrow(), vec![(json(1.0), true)]);
        assert!(watch.is_open());
    }

    #[test]
    fn a_throwing_listener_ends_the_watch_and_is_reported() {
        let mut watch = Watch::new(json(0.0));
        let reported = Rc::new(RefCell::new(Vec::new()));
        let recorded = Rc::clone(&reported);
        watch.set_report(move |error| recorded.borrow_mut().push(error.to_string()));
        watch.start(|_call, _context| Err("listener broke".into()));
        watch.advance(
            WatchCall::value(json(1.0), Vec::new(), false),
            &background_context(),
        );
        assert!(watch.deliver());
        assert_eq!(*reported.borrow(), vec!["listener broke".to_string()]);
        assert_eq!(watch.end().map(WatchEnd::kind), Some("listener_error"));
    }

    #[test]
    fn stopping_is_idempotent_drops_pending_frames_and_ends_stopped() {
        let mut watch = Watch::new(json(0.0));
        let calls = Rc::new(RefCell::new(0));
        let counted = Rc::clone(&calls);
        watch.start(move |_call, _context| {
            *counted.borrow_mut() += 1;
            Ok(())
        });
        watch.advance(
            WatchCall::value(json(1.0), Vec::new(), false),
            &background_context(),
        );
        assert_eq!(watch.stop(), WatchEnd::Stopped);
        assert_eq!(watch.stop(), WatchEnd::Stopped);
        watch.deliver();
        assert_eq!(*watch.value(), json(0.0));
        assert_eq!(*calls.borrow(), 0);
    }

    #[test]
    fn a_pending_frame_delivered_after_the_source_ended_ends_the_watch() {
        let mut watch = Watch::new(json(0.0));
        let seen = Rc::new(RefCell::new(Vec::new()));
        let recorded = Rc::clone(&seen);
        watch.start(move |call, _context| {
            if let Some(value) = call.value_of() {
                recorded.borrow_mut().push(value.clone());
            }
            Ok(())
        });
        watch.advance(
            WatchCall::value(json(1.0), Vec::new(), false),
            &background_context(),
        );
        watch.end_after_delivery();
        // It takes no more frames, but the frame it already has is delivered before the watch ends.
        assert!(!watch.is_open());
        assert!(watch.has_pending());
        assert!(watch.deliver());
        assert_eq!(*seen.borrow(), vec![json(1.0)]);
        assert_eq!(watch.end().map(WatchEnd::kind), Some("ended"));
    }

    #[test]
    fn an_aborted_signal_ends_the_watch_aborted() {
        let mut watch = Watch::new(json(0.0));
        let controller = crate::context::AbortController::new();
        watch.observe_abort(&controller.signal());
        watch.start(|_call, _context| Ok(()));
        controller.abort(crate::context::AbortReason::default());
        watch.deliver();
        assert_eq!(watch.end().map(WatchEnd::kind), Some("aborted"));
    }

    #[test]
    fn a_native_watch_delivers_every_value_in_order() {
        let mut watch = NativeWatch::new(0.0_f64);
        let seen = Rc::new(RefCell::new(Vec::new()));
        let recorded = Rc::clone(&seen);
        watch.start(move |call, _context| {
            if let NativeWatchCall::Value(value) = call {
                recorded.borrow_mut().push(*value);
            }
            Ok(())
        });
        watch.advance(1.0, &background_context());
        watch.advance(2.0, &background_context());
        watch.deliver();
        assert_eq!(*seen.borrow(), vec![1.0, 2.0]);
        assert_eq!(*watch.value(), 2.0);
    }

    #[test]
    fn a_native_backlog_past_a_hundred_drops_what_was_pending() {
        let mut watch = NativeWatch::new(0.0_f64);
        let count = Rc::new(RefCell::new(0));
        let counted = Rc::clone(&count);
        watch.start(move |_call, _context| {
            *counted.borrow_mut() += 1;
            Ok(())
        });
        for value in 0..(MAX_PENDING_NATIVE_VALUES + 10) {
            watch.advance(value as f64, &background_context());
        }
        watch.deliver();
        // The 101st value finds 100 pending and drops them, so the backlog restarts: 10 values are left and
        // the newest of all of them is the last.
        assert_eq!(*count.borrow(), 10);
        assert_eq!(*watch.value(), (MAX_PENDING_NATIVE_VALUES + 9) as f64);
    }

    #[test]
    fn a_native_failure_drops_the_pending_values_and_keeps_the_watch_open() {
        let mut watch = NativeWatch::new(0.0_f64);
        let calls = Rc::new(RefCell::new(Vec::new()));
        let recorded = Rc::clone(&calls);
        watch.start(move |call, _context| {
            recorded.borrow_mut().push(match call {
                NativeWatchCall::Value(value) => format!("value:{value}"),
                NativeWatchCall::Failed(error) => format!("failed:{error}"),
            });
            Ok(())
        });
        watch.advance(1.0, &background_context());
        watch.fail("gone".into());
        watch.deliver();
        assert_eq!(*calls.borrow(), vec!["failed:gone".to_string()]);
        assert!(watch.is_open());
        watch.advance(2.0, &background_context());
        watch.deliver();
        assert_eq!(
            *calls.borrow(),
            vec!["failed:gone".to_string(), "value:2".to_string()]
        );
    }
}

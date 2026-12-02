// One QuickJS VM running one script, on its own OS thread.
//
// This is the original's `runtime/vm.ts`: it evaluates the prelude, hands it the single host
// bridge, runs the script as an async function body, drives the promise job queue, and reports
// calls, output and the final result.
//
// Why a thread rather than the caller: QuickJS is an interpreter with no preemption. A script such
// as `while (true) {}` holds whatever thread it runs on until the engine's interrupt handler fires,
// so running it on a tokio worker would stall unrelated tasks. The original reaches the same
// conclusion - it runs each VM in a worker thread and terminates that worker. Here the thread is
// created per execution, the host owns the deadline, and stopping means "raise the interrupt flag
// and wait for the thread to exit". The interpreter also checks between promise jobs, which is what
// stops `while (true) await null`.
//
// The two sides talk over channels carrying [`VmToHost`] and [`HostToVm`]. The interpreter blocks on
// the incoming channel whenever the script waits for a tool result and the job queue is empty, which
// is exactly when nothing else can happen: there are no timers, no I/O and no ambient microtasks.
//
// ## How an async host call suspends and resumes
//
// The script's `await tools.echo(x)` awaits a promise the prelude creates; its executor calls the
// bridge, which reports [`VmToHost::Call`] and returns, and awaiting parks the script as a promise
// job. `drain` runs the queue to empty, so the script is parked on that pending promise, and the
// interpreter blocks on the incoming channel. The host answers with [`HostToVm::Result`]; the
// interpreter calls the prelude's `settle(id, ok, payload)`, which resolves or rejects the pending
// promise, and drains again, so the script resumes from its `await`. That is the original's
// `deliver()` -> `settle()` -> `drain()` with a blocking receive in place of the worker channel, so
// `await`, `Promise.all` over several tools, and a rejection caught by `try`/`catch` behave
// identically.
//
// A script that awaits a promise nothing can settle is detected the way the original detects it: the
// queue empties with no call pending, and the prelude's `stalled()` check turns that into the error
// the model reads.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::Duration;

use rquickjs::context::EvalOptions;
use rquickjs::convert::Coerced;
use rquickjs::function::Opt;
use rquickjs::{Context, Ctx, Function, Object, Runtime, Value};
use tokio::sync::mpsc::UnboundedSender;

use crate::error::{ExecutionError, error_head, format_stack};
use crate::limits::{MAX_STACK_SIZE, SCRIPT_FILENAME};
use crate::message::{CallTarget, Done, HostToVm, VmStart, VmToHost};
use crate::output::OutputItem;

/// How the VM is told to stop, polled by the engine's interrupt handler on the interpreter thread.
///
/// The host sets this when the execution already has an outcome: the deadline expired, the caller
/// aborted, or the script finished while a call was still in flight. The handler turns it into an
/// uncatchable error, so a `while (true) {}` ends at its next interrupt poll.
#[derive(Debug, Default)]
pub(crate) struct Interrupts {
    stop: AtomicBool,
}

impl Interrupts {
    /// Requests a stop.
    pub fn request_stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
    }

    /// Whether a stop was requested.
    pub fn interrupted(&self) -> bool {
        self.stop.load(Ordering::SeqCst)
    }
}

/// Everything one interpreter thread needs.
pub(crate) struct VmThread {
    /// The script, tools, globals, store snapshot and heap limit.
    pub start: VmStart,
    /// Reports to the host. Unbounded because the host must never block the interpreter.
    pub to_host: UnboundedSender<VmToHost>,
    /// Answers from the host. Blocking, because an idle interpreter wants to block.
    pub from_host: Receiver<HostToVm>,
    /// Stop requests, polled inside the engine.
    pub interrupts: Arc<Interrupts>,
    /// How often an idle VM re-checks the stop flag while it waits for a tool result.
    pub poll_interval: Duration,
}

/// Runs one script on the current thread. Every failure is reported through the channel, so a caller
/// never sees a panic from inside the interpreter.
pub(crate) fn run(vm: VmThread) {
    let VmThread {
        start,
        to_host,
        from_host,
        interrupts,
        poll_interval,
    } = vm;

    let runtime = match Runtime::new() {
        Ok(runtime) => runtime,
        Err(error) => {
            let _ = to_host.send(VmToHost::Crash(format!("Failed to create the VM: {error}")));
            return;
        }
    };
    runtime.set_max_stack_size(MAX_STACK_SIZE);
    if let Some(limit) = start.memory_limit {
        runtime.set_memory_limit(limit);
    }
    {
        let interrupts = Arc::clone(&interrupts);
        runtime.set_interrupt_handler(Some(Box::new(move || interrupts.interrupted())));
    }

    let context = match Context::full(&runtime) {
        Ok(context) => context,
        Err(error) => {
            let _ = to_host.send(VmToHost::Crash(format!("Failed to create the VM: {error}")));
            return;
        }
    };
    context.with(|ctx| {
        if let Err(message) = interpret(
            &ctx,
            &start,
            &to_host,
            &from_host,
            &interrupts,
            poll_interval,
        ) {
            let _ = to_host.send(VmToHost::Crash(message));
        }
    });
    // Dropping the context and runtime frees the heap. Every execution builds its own, so a script
    // that leaves globals behind, a pending promise, or a half-finished microtask checkpoint cannot
    // be observed by the next one.
}

/// What the interpreter is waiting for.
enum Wake {
    /// The host answered a call.
    Result {
        id: u64,
        ok: bool,
        payload: Option<String>,
    },
    /// The execution is over.
    Stop,
}

fn interpret(
    ctx: &Ctx<'_>,
    start: &VmStart,
    to_host: &UnboundedSender<VmToHost>,
    from_host: &Receiver<HostToVm>,
    interrupts: &Interrupts,
    poll_interval: Duration,
) -> Result<(), String> {
    let finished = Arc::new(AtomicBool::new(false));
    // How many calls the script has started and the host has not answered yet. The prelude keeps the
    // same count in its `pending` map; having it here lets the drain skip asking the prelude whether
    // the script is stalled whenever the answer is already known to be "no".
    let outstanding = Arc::new(AtomicUsize::new(0));
    let bridge = install_bridge(ctx, to_host, &finished, &outstanding)?;
    let api = evaluate_prelude(ctx, start, &bridge)?;
    let settle: Function = api.get("settle").map_err(|error| error.to_string())?;
    let run_script: Function = api.get("run").map_err(|error| error.to_string())?;
    let stalled: Function = api.get("stalled").map_err(|error| error.to_string())?;

    // The wrapper shares its first line with the script, so a frame reports the script's own line
    // number: the same shape as the original's `(async (tools, console) => {${code}\n})`, evaluated
    // under the filename `codemode.js`. `strict` is off because the original's scripts rely on
    // sloppy-mode semantics: `with` is legal, and an undeclared assignment creates a global.
    let mut options = EvalOptions::default();
    options.strict = false;
    options.filename = Some(SCRIPT_FILENAME.to_string());
    let source = format!("(async (tools, console) => {{{}\n}})", start.code);
    let function: Function = match ctx.eval_with_options(source, options) {
        Ok(function) => function,
        Err(_) => {
            // A compile failure is a script error with the same `{ name, message, stack }` shape as a
            // thrown one, because a model reads it the same way.
            let value = ctx.catch();
            let _ = to_host.send(VmToHost::Done(Done::Error(describe_error(ctx, &value))));
            return Ok(());
        }
    };

    // `run` calls the script and reports its completion through the prelude's own `done`, including
    // a synchronous throw and a rejected promise.
    if run_script.call::<_, ()>((function,)).is_err() {
        let value = ctx.catch();
        let _ = to_host.send(VmToHost::Done(Done::Error(describe_error(ctx, &value))));
        return Ok(());
    }

    loop {
        if let Err(message) = drain(ctx, &stalled, &finished, &outstanding, interrupts) {
            let _ = to_host.send(VmToHost::Crash(message));
            return Ok(());
        }
        if finished.load(Ordering::SeqCst) || interrupts.interrupted() {
            return Ok(());
        }
        match wait_for_host(from_host, interrupts, poll_interval) {
            Wake::Result { id, ok, payload } => {
                if let Err(message) = settle_call(ctx, &settle, &outstanding, id, ok, payload) {
                    let _ = to_host.send(VmToHost::Crash(message));
                    return Ok(());
                }
            }
            Wake::Stop => return Ok(()),
        }
    }
}

/// Blocks until the host answers, the execution is stopped, or the host goes away.
///
/// A timeout only re-checks the stop flags: the host signals a stop through the interrupt handler,
/// which is what ends a spinning script, so this bounds how late an idle VM notices and nothing else.
fn wait_for_host(
    from_host: &Receiver<HostToVm>,
    interrupts: &Interrupts,
    poll_interval: Duration,
) -> Wake {
    loop {
        match from_host.recv_timeout(poll_interval) {
            Ok(HostToVm::Result { id, ok, payload }) => return Wake::Result { id, ok, payload },
            Ok(HostToVm::Stop) => return Wake::Stop,
            Err(RecvTimeoutError::Timeout) => {
                if interrupts.interrupted() {
                    return Wake::Stop;
                }
            }
            // The host dropped its end: the execution is over.
            Err(RecvTimeoutError::Disconnected) => return Wake::Stop,
        }
    }
}

/// Installs `__codemodeBridge`, the one function the prelude can call.
///
/// It takes primitives only: `kind` selects what to report and the payload fields are strings the
/// prelude has already serialized. Nothing structured crosses here, which is why a script that
/// patched a built-in cannot corrupt the shape of a message - only the text inside one, which the
/// host validates and reports as a broken bridge.
fn install_bridge<'js>(
    ctx: &Ctx<'js>,
    to_host: &UnboundedSender<VmToHost>,
    finished: &Arc<AtomicBool>,
    outstanding: &Arc<AtomicUsize>,
) -> Result<Function<'js>, String> {
    let sender = to_host.clone();
    let done = Arc::clone(finished);
    let in_flight = Arc::clone(outstanding);
    let bridge = Function::new(
        ctx.clone(),
        move |kind: String,
              a: Opt<Coerced<String>>,
              b: Opt<Coerced<String>>,
              c: Opt<Coerced<String>>| {
            // The bridge owns the arguments it is given, so each string moves into the message
            // instead of being cloned out of a borrowed `Option` (three copies per tool call).
            let a = a.0.map(|inner| inner.0);
            let b = b.0.map(|inner| inner.0);
            let c = c.0.map(|inner| inner.0);
            let text = |value: Option<String>| value.unwrap_or_default();
            let message = match kind.as_str() {
                "call" | "global" => match (a, b) {
                    (Some(id), Some(name)) => VmToHost::Call {
                        id: id.parse::<u64>().unwrap_or(0),
                        target: if kind == "call" {
                            CallTarget::Tool
                        } else {
                            CallTarget::Global
                        },
                        name,
                        args: c.filter(|args| args != "undefined"),
                    },
                    _ => VmToHost::Crash("the bridge received an incomplete call".to_string()),
                },
                "output" => {
                    let kind = text(a);
                    let data = text(b);
                    VmToHost::Output(match kind.as_str() {
                        "image" => OutputItem::image(data, text(c)),
                        "console" => OutputItem::console(data),
                        _ => OutputItem::text(data),
                    })
                }
                "done" => {
                    // `a` is the ok flag, `b` the payload or the error text, `c` the store writes.
                    if a.as_deref() == Some("true") {
                        VmToHost::Done(Done::Value {
                            value: b.filter(|value| value != "undefined"),
                            writes: c.unwrap_or_else(|| "[]".to_string()),
                        })
                    } else {
                        VmToHost::Done(Done::Error(text(b)))
                    }
                }
                _ => VmToHost::Crash(format!("the bridge received unknown kind {kind:?}")),
            };
            if matches!(message, VmToHost::Done(_)) {
                done.store(true, Ordering::SeqCst);
            }
            if matches!(message, VmToHost::Call { .. }) {
                in_flight.fetch_add(1, Ordering::SeqCst);
            }
            let _ = sender.send(message);
        },
    )
    .map_err(|error| format!("Failed to install the bridge: {error}"))?;
    ctx.globals()
        .set("__codemodeBridge", bridge.clone())
        .map_err(|error| format!("Failed to install the bridge: {error}"))?;
    Ok(bridge)
}

/// Evaluates the prelude and returns the object it evaluates to.
///
/// The tables go in as JSON text, never as structured values: the prelude parses them itself, so a
/// script cannot observe a host-created object graph and the host cannot be handed one back.
fn evaluate_prelude<'js>(
    ctx: &Ctx<'js>,
    start: &VmStart,
    bridge: &Function<'js>,
) -> Result<Object<'js>, String> {
    // Compiled once per process (and cached across processes): the VM still runs the prelude's
    // lockdown, but does not parse its source again.
    let factory = crate::bytecode::factory(ctx)?;
    let tools = serde_json::to_string(&start.tools).expect("the tool table serializes");
    let globals = serde_json::to_string(&start.globals).expect("the global table serializes");
    factory
        .call::<_, Object>((bridge.clone(), tools, globals, store_snapshot(&start.store)))
        .map_err(|error| format!("Failed to initialize the prelude: {error}"))
}

/// The `load()` snapshot as the prelude's `storeJson` expects it: `{ key: jsonText }`.
///
/// The values stay text because the prelude parses them with its own captured `JSON.parse`, which is
/// how `load` returns a copy whose mutation does not write back into the store.
fn store_snapshot(store: &[(String, String)]) -> String {
    let object: serde_json::Map<String, serde_json::Value> = store
        .iter()
        .map(|(key, json)| (key.clone(), serde_json::Value::String(json.clone())))
        .collect();
    serde_json::to_string(&object).expect("the store snapshot serializes")
}

/// Runs queued promise jobs, then fails a script that waits on nothing that can ever resume it.
///
/// One job per `execute_pending_job`, in batches between interrupt checks: `while (true) await null`
/// queues a job that executes a few opcodes and returns, so the engine's opcode-counted polling would
/// take a long time to notice. Checking every [`JOBS_PER_POLL`] jobs ends that loop like any other.
fn drain(
    ctx: &Ctx<'_>,
    stalled: &Function<'_>,
    finished: &AtomicBool,
    outstanding: &AtomicUsize,
    interrupts: &Interrupts,
) -> Result<(), String> {
    const JOBS_PER_POLL: u64 = 50;
    let mut jobs: u64 = 0;
    while ctx.execute_pending_job() {
        jobs += 1;
        if jobs % JOBS_PER_POLL == 0 && interrupts.interrupted() {
            return Ok(());
        }
    }
    // `stalled()` reports the "waits on a promise that can never settle" error, and its first two
    // tests are `finished || pending.size > 0` - the same two facts the host already holds. Asking
    // the prelude only when those do not answer saves one call into the VM per tool round trip,
    // which is the common case in a script that makes many calls.
    if finished.load(Ordering::SeqCst) || outstanding.load(Ordering::SeqCst) > 0 {
        return Ok(());
    }
    stalled
        .call::<_, bool>(())
        .map(|_| ())
        .map_err(|_| "the prelude's stalled check failed".to_string())
}

/// Hands the prelude a tool result.
fn settle_call(
    ctx: &Ctx<'_>,
    settle: &Function<'_>,
    outstanding: &AtomicUsize,
    id: u64,
    ok: bool,
    payload: Option<String>,
) -> Result<(), String> {
    match settle.call::<_, ()>((id, ok, payload, Option::<String>::None)) {
        Ok(()) => {
            outstanding.fetch_sub(1, Ordering::SeqCst);
            Ok(())
        }
        Err(_) => {
            let value = ctx.catch();
            Err(format!(
                "the prelude failed to settle a call: {}",
                describe_error(ctx, &value)
            ))
        }
    }
}

/// `{ name, message, stack }` JSON for a raised value, for the paths the prelude cannot describe.
///
/// Those are a compile failure and anything the engine raises outside the script's own call: both
/// give a QuickJS error with the same fields, so the text matches what a model reads for a throw.
fn describe_error<'js>(ctx: &Ctx<'js>, value: &Value<'js>) -> String {
    let Some(object) = value.as_object() else {
        let text = value
            .as_string()
            .and_then(|text| text.to_string().ok())
            .or_else(|| {
                ctx.json_stringify(value.clone())
                    .ok()
                    .flatten()
                    .and_then(|text| text.to_string().ok())
            })
            .unwrap_or_else(|| "The script threw a value that cannot be described".to_string());
        return serde_json::json!({ "message": text }).to_string();
    };
    let name: String = object
        .get::<_, Coerced<String>>("name")
        .map(|coerced| coerced.0)
        .unwrap_or_else(|_| "Error".to_string());
    let message: String = object
        .get::<_, Coerced<String>>("message")
        .map(|coerced| coerced.0)
        .unwrap_or_default();
    let stack: Option<String> = object
        .get::<_, Option<Coerced<String>>>("stack")
        .ok()
        .flatten()
        .map(|coerced| coerced.0);
    let head = error_head(&name, &message);
    let text = match stack {
        Some(stack) => format_stack(&head, &stack),
        None => head,
    };
    serde_json::json!({ "name": name, "message": message, "stack": text }).to_string()
}

/// The `script` error a `Done::Error` payload describes, or a bridge error when it does not decode.
///
/// The payload is produced inside the VM, so it is a trust boundary: a script that replaced
/// `JSON.stringify` before the prelude captured it could make it nonsense, and the original reports
/// that as a broken bridge rather than as a script error.
pub(crate) fn parse_script_error(json: &str) -> ExecutionError {
    #[derive(serde::Deserialize)]
    struct Payload {
        #[serde(default)]
        name: Option<String>,
        message: String,
        #[serde(default)]
        stack: Option<String>,
    }
    match serde_json::from_str::<Payload>(json) {
        Ok(payload) => ExecutionError::script(payload.name, payload.message, payload.stack),
        Err(_) => ExecutionError::bridge("script error is malformed"),
    }
}

/// The store writes a `Done::Value` payload describes: `[["key","json"],["key"]]`.
pub(crate) fn parse_store_writes(json: &str) -> Result<crate::output::StoreWrites, ExecutionError> {
    let entries: serde_json::Value = serde_json::from_str(json)
        .map_err(|_| ExecutionError::bridge("store writes are not valid JSON"))?;
    let serde_json::Value::Array(entries) = entries else {
        return Err(ExecutionError::bridge("store writes are not an array"));
    };
    let mut writes = crate::output::StoreWrites::default();
    for entry in entries {
        let serde_json::Value::Array(parts) = entry else {
            return Err(ExecutionError::bridge(
                "store writes contain a malformed entry",
            ));
        };
        match parts.as_slice() {
            [serde_json::Value::String(key)] => writes.delete.push(key.clone()),
            [
                serde_json::Value::String(key),
                serde_json::Value::String(json),
            ] => {
                let value: serde_json::Value = serde_json::from_str(json).map_err(|_| {
                    ExecutionError::bridge(&format!(
                        "store value for {} is not valid JSON",
                        serde_json::to_string(key).expect("a string serializes")
                    ))
                })?;
                writes.set.insert(key.clone(), value);
            }
            _ => {
                return Err(ExecutionError::bridge(
                    "store writes contain a malformed entry",
                ));
            }
        }
    }
    Ok(writes)
}

/// The return value a `Done::Value` payload describes.
pub(crate) fn parse_value(json: &str) -> Result<serde_json::Value, ExecutionError> {
    serde_json::from_str(json).map_err(|_| ExecutionError::bridge("return value is not valid JSON"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_store_write_payload_decodes_sets_and_deletes() {
        let writes = parse_store_writes(r#"[["k","{\"a\":1}"],["old"]]"#).expect("writes");
        assert_eq!(writes.delete, vec!["old".to_string()]);
        assert_eq!(writes.set["k"], serde_json::json!({"a": 1}));
    }

    #[test]
    fn malformed_store_writes_are_a_broken_bridge() {
        for payload in ["null", "[1]", r#"[["k","{"]]"#] {
            let error = parse_store_writes(payload).expect_err(payload);
            assert_eq!(error.kind, crate::error::ErrorKind::Sandbox);
        }
    }

    #[test]
    fn a_script_error_payload_decodes_or_fails_as_the_bridge() {
        let error = parse_script_error(
            r#"{"name":"TypeError","message":"boom","stack":"TypeError: boom"}"#,
        );
        assert_eq!(error.name.as_deref(), Some("TypeError"));
        assert_eq!(error.message, "boom");
        assert_eq!(
            parse_script_error("5").kind,
            crate::error::ErrorKind::Sandbox
        );
        assert_eq!(
            parse_script_error("{}").kind,
            crate::error::ErrorKind::Sandbox
        );
    }
}

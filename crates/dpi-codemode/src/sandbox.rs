// The sandbox: the tool table, the defaults, and the life of one execution.
//
// This is the original's `CodemodeSandboxBase` plus its `Execution` class. The host owns everything
// the script must not influence: the tool table, call records, output, the deadline, the caller's
// abort, and the decoding of what the VM reports. Only where the VM runs differs, and here it always
// runs on its own OS thread (see `vm.rs` for why).
//
// Lifecycle of one execution:
// 1. Validate the tool and global tables, arm the deadline and the abort watch, and start the
//    interpreter thread with the store snapshot and heap limit.
// 2. Messages arrive on a channel. Calls run as tokio tasks, so `Promise.all` over several tools
//    overlaps the way it does in the original; their results go back to the interpreter.
// 3. The first terminal event wins: `done`, a crash, the deadline, or an abort. `finish()` cancels
//    pending calls, asks the interpreter to stop, and builds the result.
//
// The two directions use different channels because the two sides have different needs. The
// interpreter blocks on a `std::sync::mpsc` receiver, which is exactly what an idle VM wants; the
// host receives on a tokio unbounded channel, so `run` can `select!` over a message, the deadline and
// the abort without polling, and a script that prints in a loop is drained at full speed.

use std::collections::{BTreeMap, HashMap};

use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::Value;
type FromVm = tokio::sync::mpsc::UnboundedReceiver<VmToHost>;

use crate::cancel::{CancelToken, Canceller};
use crate::error::{ErrorKind, ExecutionError};
use crate::limits::{DEFAULT_TIMEOUT_MS, INTERPRETER_STACK_BYTES};
use crate::message::{CallTarget, Done, HostToVm, VmGlobal, VmStart, VmToHost, VmTool};
use crate::output::{CallRecord, CallStatus, OutputItem};
use crate::result::ExecutionResult;
use crate::tool::{Tool, ToolContext, ToolError};
use crate::vm::{Interrupts, parse_script_error, parse_store_writes, parse_value};
use crate::{identifier, vm};

/// How often the host re-checks for messages it has not been woken for.
/// How long a finished execution waits for its interpreter thread to exit.
///
/// A script stopped mid-run leaves the engine at its next interrupt poll, which is immediate for a
/// loop and at worst one host poll (20 ms) for a parked VM. A script inside an engine operation that
/// does not poll interrupts cannot be stopped at all - the original terminates its worker, a thread
/// cannot be killed - so this bounds the caller's wait and the thread is left to finish on its own.
const JOIN_TIMEOUT: Duration = Duration::from_secs(2);

/// What to run, and how.
#[derive(Clone, Debug, Default)]
pub struct ExecuteOptions {
    /// Aborts the execution: in-flight tools are cancelled and the result is `kind: "aborted"`.
    pub signal: Option<CancelToken>,
    /// Overrides the sandbox default for this execution.
    pub timeout_ms: Option<u64>,
    /// Values the script reads with `load(key)`.
    pub store: BTreeMap<String, Value>,
}

/// A registered tool or global, with the name it is registered under.
struct Registered {
    tool: Arc<dyn Tool>,
    name: String,
}

/// Runs model-written JavaScript where the only capability is calling registered tools.
///
/// Each execution gets a fresh QuickJS runtime on its own thread, so nothing a script leaves behind -
/// a patched built-in, a global, a pending promise - can be observed by the next one. The sandbox
/// itself only holds the tool table and the defaults.
///
/// # Async and why tokio
///
/// A tool is async and its result has to reach the interpreter while the interpreter is parked, so
/// the host side needs a runtime. tokio is the workspace's, and this crate uses its `sync`, `time`
/// and `rt` primitives without ever starting a runtime of its own: a caller enters one
/// (`#[tokio::main]`, or `Runtime::new()`) before calling [`Sandbox::execute`].
pub struct Sandbox {
    /// Registration order: `ALL_TOOLS`, `Object.keys(tools)` and the rendered declarations all see
    /// the table in this order, and a script that lists tools depends on it being the caller's.
    tools: Vec<Registered>,
    globals: Vec<Registered>,
    timeout_ms: u64,
    memory_limit: Option<usize>,
}

impl std::fmt::Debug for Sandbox {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Sandbox")
            .field(
                "tools",
                &self
                    .tools
                    .iter()
                    .map(|entry| &entry.name)
                    .collect::<Vec<&String>>(),
            )
            .field(
                "globals",
                &self
                    .globals
                    .iter()
                    .map(|entry| &entry.name)
                    .collect::<Vec<&String>>(),
            )
            .field("timeout_ms", &self.timeout_ms)
            .field("memory_limit", &self.memory_limit)
            .finish()
    }
}

impl Default for Sandbox {
    fn default() -> Self {
        Self::new()
    }
}

impl Sandbox {
    /// A sandbox with no tools and the original's defaults: a 300 s deadline and no heap limit.
    pub fn new() -> Self {
        Self {
            tools: Vec::new(),
            globals: Vec::new(),
            timeout_ms: DEFAULT_TIMEOUT_MS,
            memory_limit: None,
        }
    }

    /// The default deadline per execution, in milliseconds.
    pub fn with_timeout_ms(mut self, timeout_ms: u64) -> Self {
        self.timeout_ms = timeout_ms;
        self
    }

    /// Caps the VM's heap. Allocations past it fail inside the script as
    /// `InternalError: out of memory`, which the script can catch.
    pub fn with_memory_limit(mut self, bytes: usize) -> Self {
        self.memory_limit = Some(bytes);
        self
    }

    /// Registers a tool, rejecting a duplicate name.
    ///
    /// The original's `registerTool` throws for a duplicate, because a silently replaced tool changes
    /// what a modal-written script does between runs. The `Result` is that rejection.
    pub fn register_tool(&mut self, tool: impl Tool + 'static) -> Result<(), String> {
        let name = tool.name().to_string();
        if self.tools.iter().any(|entry| entry.name == name) {
            return Err(format!("Tool \"{name}\" is already registered"));
        }
        self.tools.push(Registered {
            tool: Arc::new(tool),
            name,
        });
        Ok(())
    }

    /// Removes a tool, reporting whether it was there.
    pub fn unregister_tool(&mut self, name: &str) -> bool {
        let before = self.tools.len();
        self.tools.retain(|entry| entry.name != name);
        self.tools.len() != before
    }

    /// Registers a global: a top-level function that is not recorded in `result.calls`.
    ///
    /// A name is an identifier or `namespace.member`; the built-in globals are reserved.
    pub fn register_global(&mut self, global: impl Tool + 'static) -> Result<(), String> {
        let name = global.name().to_string();
        let mut names: Vec<String> = self
            .globals
            .iter()
            .map(|entry| entry.name.clone())
            .collect();
        names.push(name.clone());
        check_globals(&names)?;
        self.globals.push(Registered {
            tool: Arc::new(global),
            name,
        });
        Ok(())
    }

    /// The registered tools, in registration order.
    pub fn tools(&self) -> Vec<&dyn Tool> {
        self.tools.iter().map(|entry| entry.tool.as_ref()).collect()
    }

    /// The registered globals, in registration order.
    pub fn globals(&self) -> Vec<&dyn Tool> {
        self.globals
            .iter()
            .map(|entry| entry.tool.as_ref())
            .collect()
    }

    /// Runs `code` as the body of an async function: `return` and top-level `await` work.
    ///
    /// Script failures come back as [`ExecutionResult::Err`], never as `Err`. `Err` means the tool or
    /// global table cannot be offered to a script at all - an invalid global name, or two tools whose
    /// identifiers collide - which is a caller programming error.
    pub async fn execute(
        &self,
        code: impl Into<String>,
        options: ExecuteOptions,
    ) -> Result<ExecutionResult, String> {
        let tools = Arc::new(self.handlers(&self.tools));
        let globals = Arc::new(self.handlers(&self.globals));
        let start = VmStart {
            code: code.into(),
            tools: self.tool_table(),
            globals: self.global_table()?,
            memory_limit: self.memory_limit,
            store: serialize_store(&options.store)?,
        };
        let execution = Execution {
            start,
            tools,
            globals,
            timeout_ms: options.timeout_ms.unwrap_or(self.timeout_ms),
            signal: options.signal,
            interrupts: Arc::new(Interrupts::default()),
            output: Arc::new(Mutex::new(Vec::new())),
            calls: Arc::new(Mutex::new(Vec::new())),
            pending: Arc::new(Mutex::new(HashMap::new())),
            to_vm: None,
            from_vm: None,
            thread: None,
            stopped: false,
        };
        Ok(execution.run().await)
    }

    /// The declarations a model reads, rendered from the registered tools and globals.
    pub fn declarations(&self) -> String {
        crate::declarations::render_declarations(&crate::declarations::DeclarationSet {
            tools: self
                .tools()
                .iter()
                .map(|tool| declaration_of(*tool))
                .collect(),
            globals: self
                .globals()
                .iter()
                .map(|tool| declaration_of(*tool))
                .collect(),
        })
    }

    /// The name-to-handler map a running execution needs. Lookup by name is what a call carries.
    fn handlers(&self, table: &[Registered]) -> HashMap<String, Arc<dyn Tool>> {
        table
            .iter()
            .map(|entry| (entry.name.clone(), Arc::clone(&entry.tool)))
            .collect()
    }

    /// The tool table as the VM sees it.
    ///
    /// Two names may normalize to one identifier (`my-tool` and `my_tool` both become `my_tool`); the
    /// prelude keeps the first for `tools.<identifier>` and lists one `ALL_TOOLS` entry, which is what
    /// the original does. Both remain reachable as `tools["<name>"]`.
    fn tool_table(&self) -> Vec<VmTool> {
        self.tools
            .iter()
            .map(|entry| VmTool {
                name: entry.name.clone(),
                js_name: identifier::to_identifier(&entry.name),
                description: entry.tool.description().unwrap_or("").to_string(),
            })
            .collect()
    }

    fn global_table(&self) -> Result<Vec<VmGlobal>, String> {
        let names: Vec<String> = self
            .globals
            .iter()
            .map(|entry| entry.name.clone())
            .collect();
        check_globals(&names)?;
        Ok(self
            .globals
            .iter()
            .map(|entry| VmGlobal {
                name: entry.name.clone(),
                spread: entry.tool.spread(),
            })
            .collect())
    }
}

fn declaration_of(tool: &dyn Tool) -> crate::declarations::Declaration {
    crate::declarations::Declaration {
        name: tool.name().to_string(),
        description: tool.description().map(str::to_string),
        input_schema: tool.input_schema(),
        output_schema: tool.output_schema(),
        signature: tool.signature().map(str::to_string),
    }
}

/// The names a global may take: identifiers or `namespace.member`, not shadowing a built-in global
/// and not colliding with another global or with a namespace.
fn check_globals(names: &[String]) -> Result<(), String> {
    const RESERVED: [&str; 9] = [
        "tools",
        "ALL_TOOLS",
        "console",
        "text",
        "image",
        "exit",
        "globalThis",
        "store",
        "load",
    ];
    let mut seen: Vec<String> = Vec::new();
    let mut namespaces: Vec<String> = Vec::new();
    for name in names {
        let parts: Vec<&str> = name.split('.').collect();
        if parts.len() > 2
            || !parts.iter().all(|part| identifier::is_identifier(part))
            || RESERVED.contains(&parts[0])
        {
            return Err(format!("Invalid global name \"{name}\""));
        }
        if seen.contains(name) {
            return Err(format!("Global \"{name}\" is already registered"));
        }
        if parts.len() == 2 {
            namespaces.push(parts[0].to_string());
        }
        seen.push(name.clone());
    }
    for namespace in namespaces {
        if seen.contains(&namespace) {
            return Err(format!(
                "Global \"{namespace}\" conflicts with the namespace \"{namespace}\""
            ));
        }
    }
    Ok(())
}

/// The `load()` snapshot as JSON text per key, which is what the VM keeps.
fn serialize_store(store: &BTreeMap<String, Value>) -> Result<Vec<(String, String)>, String> {
    let mut serialized = Vec::with_capacity(store.len());
    for (key, value) in store {
        let json = serde_json::to_string(value).map_err(|error| error.to_string())?;
        serialized.push((key.clone(), json));
    }
    Ok(serialized)
}

/// One pending call: where its record lives and how to cancel it.
struct PendingCall {
    /// Index in `calls`, for a tool; `None` for a global.
    record: Option<usize>,
    started_at: Instant,
    canceller: Canceller,
}

/// The state of one execution.
struct Execution {
    start: VmStart,
    /// Name to handler, for the two maps a call is resolved against. Lookup order is never read
    /// (`ALL_TOOLS` order comes from the sandbox's vectors), so these are hashed rather than sorted.
    tools: Arc<HashMap<String, Arc<dyn Tool>>>,
    globals: Arc<HashMap<String, Arc<dyn Tool>>>,
    timeout_ms: u64,
    signal: Option<CancelToken>,
    interrupts: Arc<Interrupts>,
    output: Arc<Mutex<Vec<OutputItem>>>,
    calls: Arc<Mutex<Vec<CallRecord>>>,
    /// Keyed by the call id the VM assigned. A hash map because this is looked up and removed on
    /// every tool call and its order is never read.
    pending: Arc<Mutex<HashMap<u64, PendingCall>>>,
    to_vm: Option<Sender<HostToVm>>,
    from_vm: Option<FromVm>,
    thread: Option<std::thread::JoinHandle<()>>,
    stopped: bool,
}

impl Execution {
    async fn run(mut self) -> ExecutionResult {
        if let Some(signal) = self.signal.clone() {
            if signal.is_cancelled() {
                return self.finish_err(ExecutionError::aborted(
                    signal
                        .reason()
                        .unwrap_or_else(|| "Execution aborted".to_string()),
                ));
            }
        }
        let (to_vm, from_host) = std::sync::mpsc::channel();
        let (to_host, from_vm) = tokio::sync::mpsc::unbounded_channel();
        self.to_vm = Some(to_vm);
        self.from_vm = Some(from_vm);

        let thread = vm::VmThread {
            start: self.start.clone(),
            to_host,
            from_host,
            interrupts: Arc::clone(&self.interrupts),
            poll_interval: Duration::from_millis(20),
        };
        self.thread = Some(
            std::thread::Builder::new()
                .name("dpi-codemode-vm".to_string())
                .stack_size(INTERPRETER_STACK_BYTES)
                .spawn(move || vm::run(thread))
                .expect("the interpreter thread starts"),
        );

        let deadline = tokio::time::Instant::now() + Duration::from_millis(self.timeout_ms);
        let mut from_vm = self.from_vm.take().expect("set above");
        let signal = self.signal.clone();
        // The deadline and the abort are the same two events for every iteration, so their futures
        // are built once and polled across iterations. Rebuilding them inside `select!` registered and
        // dropped a timer entry (and cloned the token) on every message, which a script that makes
        // many tool calls pays once per call.
        let expired = tokio::time::sleep_until(deadline);
        let aborted = async {
            match signal.clone() {
                Some(signal) => signal.cancelled().await,
                None => std::future::pending().await,
            }
        };
        tokio::pin!(expired);
        tokio::pin!(aborted);
        let result = loop {
            // A tool call and the deadline are independent events, so the loop waits for whichever
            // comes first instead of polling. `recv` is unbounded, so a script that prints in a loop
            // is drained at full speed: the interpreter never blocks on output.
            let message = tokio::select! {
                message = from_vm.recv() => message,
                _ = &mut expired => {
                    break self.finish_err(ExecutionError::timeout(self.timeout_ms));
                }
                _ = &mut aborted => {
                    let reason = self
                        .signal
                        .as_ref()
                        .and_then(CancelToken::reason)
                        .unwrap_or_else(|| "Execution aborted".to_string());
                    break self.finish_err(ExecutionError::aborted(reason));
                }
            };
            match message {
                None => {
                    // The interpreter dropped its sender without a `done`: report a sandbox failure
                    // rather than hanging on a result that cannot arrive.
                    break self.finish_err(ExecutionError::new(
                        ErrorKind::Sandbox,
                        "The VM stopped before the script settled",
                    ));
                }
                Some(message) => {
                    if let Some(result) = self.handle(message) {
                        break result;
                    }
                }
            }
        };
        // The result waits for the interpreter, as the original's `finish()` waits for
        // `channel.stop()`: a caller must not see a result while a VM is still touching the tool
        // table. Unlike a terminated worker, a thread cannot be killed, so the wait is bounded and a
        // thread that ignores its interrupt is detached rather than hanging the caller.
        self.stop();
        self.join().await;
        result
    }

    /// Waits for the interpreter thread to exit, up to [`JOIN_TIMEOUT`].
    async fn join(&mut self) {
        let Some(thread) = self.thread.take() else {
            return;
        };
        let joined = tokio::task::spawn_blocking(move || thread.join());
        if tokio::time::timeout(JOIN_TIMEOUT, joined).await.is_err() {
            // The script is inside an engine call that does not poll interrupts. The execution
            // already has its result, so this only declines to wait for the thread.
        }
    }

    /// Handles one message from the interpreter, returning a result when it is terminal.
    fn handle(&mut self, message: VmToHost) -> Option<ExecutionResult> {
        match message {
            VmToHost::Output(item) => {
                self.output
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(item);
                None
            }
            VmToHost::Call {
                id,
                target,
                name,
                args,
            } => {
                self.start_call(id, target, name, args);
                None
            }
            VmToHost::Crash(message) => {
                Some(self.finish_err(ExecutionError::new(ErrorKind::Sandbox, message)))
            }
            VmToHost::Done(done) => Some(self.finish_done(done)),
        }
    }

    /// Records the call and spawns the tool.
    ///
    /// A tool runs as its own task so several calls overlap, which is what the original's
    /// message-driven host gets for free. `tokio::spawn` needs a `'static` future, so everything the
    /// task touches is an `Arc`.
    fn start_call(&mut self, id: u64, target: CallTarget, name: String, args: Option<String>) {
        let record = match target {
            CallTarget::Tool => {
                let mut calls = self
                    .calls
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                calls.push(CallRecord {
                    name: name.clone(),
                    status: CallStatus::Cancelled,
                    duration_ms: 0.0,
                });
                Some(calls.len() - 1)
            }
            CallTarget::Global => None,
        };
        let canceller = Canceller::new();
        self.pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(
                id,
                PendingCall {
                    record,
                    started_at: Instant::now(),
                    canceller: canceller.clone(),
                },
            );
        let tool = match target {
            CallTarget::Tool => self.tools.get(&name).cloned(),
            CallTarget::Global => self.globals.get(&name).cloned(),
        };
        let reply = self.to_vm.clone().expect("the channel is set in run()");
        let pending = Arc::clone(&self.pending);
        let calls = Arc::clone(&self.calls);
        tokio::spawn(async move {
            let outcome = match tool {
                None => Err(ToolError::new(format!(
                    "Unknown {} \"{name}\"",
                    match target {
                        CallTarget::Tool => "tool",
                        CallTarget::Global => "global",
                    }
                ))),
                Some(tool) => {
                    // The prelude produced this text with the engine's own `JSON.stringify`; a
                    // value it could not serialize never reaches here, so a parse failure is
                    // reported as the text itself rather than as a decoding error.
                    let parsed =
                        args.map(|json| serde_json::from_str(&json).unwrap_or(Value::String(json)));
                    tool.execute(
                        parsed,
                        ToolContext {
                            signal: canceller.token(),
                        },
                    )
                    .await
                }
            };
            let entry = pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(&id);
            // No entry means `finish()` already cancelled it: the record keeps `cancelled` and the
            // interpreter has been told to stop, so there is nothing to answer.
            let Some(entry) = entry else { return };
            if let Some(index) = entry.record {
                let mut records = calls
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                records[index].status = if outcome.is_ok() {
                    CallStatus::Ok
                } else {
                    CallStatus::Error
                };
                records[index].duration_ms = entry.started_at.elapsed().as_secs_f64() * 1000.0;
            }
            let message = match outcome {
                Ok(value) => HostToVm::Result {
                    id,
                    ok: true,
                    // `None` is the script's `undefined`, which the prelude resolves the call with.
                    payload: value.map(|value| {
                        serde_json::to_string(&value).unwrap_or_else(|_| "null".to_string())
                    }),
                },
                Err(error) => HostToVm::Result {
                    id,
                    ok: false,
                    payload: Some(error.message),
                },
            };
            let _ = reply.send(message);
        });
    }

    fn finish_done(&mut self, done: Done) -> ExecutionResult {
        match done {
            Done::Error(json) => {
                let error = parse_script_error(&json);
                self.finish_err(error)
            }
            Done::Value { value, writes } => {
                let decoded = value
                    .as_deref()
                    .map_or(Ok(None), |json| parse_value(json).map(Some))
                    .and_then(|value| Ok((value, parse_store_writes(&writes)?)));
                match decoded {
                    Ok((value, store_writes)) => {
                        self.stop();
                        ExecutionResult::Ok {
                            value,
                            output: self.take_output(),
                            calls: self.take_calls(),
                            store_writes,
                        }
                    }
                    Err(error) => self.finish_err(error),
                }
            }
        }
    }

    fn finish_err(&mut self, error: ExecutionError) -> ExecutionResult {
        self.stop();
        ExecutionResult::Err {
            error,
            output: self.take_output(),
            calls: self.take_calls(),
        }
    }

    /// Marks the execution finished, cancels pending calls and asks the interpreter to stop.
    ///
    /// An in-flight call keeps its `cancelled` record and gets the elapsed time up to the moment the
    /// script ended, which is what the original reports for an unawaited call.
    fn stop(&mut self) {
        if self.stopped {
            return;
        }
        self.stopped = true;
        self.interrupts.request_stop();
        let pending = std::mem::take(
            &mut *self
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        let mut calls = self
            .calls
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for (_, entry) in pending {
            entry.canceller.cancel("The script finished");
            if let Some(index) = entry.record {
                calls[index].duration_ms = entry.started_at.elapsed().as_secs_f64() * 1000.0;
            }
        }
        drop(calls);
        if let Some(to_vm) = &self.to_vm {
            let _ = to_vm.send(HostToVm::Stop);
        }
    }

    fn take_output(&self) -> Vec<OutputItem> {
        std::mem::take(
            &mut *self
                .output
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
    }

    fn take_calls(&self) -> Vec<CallRecord> {
        std::mem::take(
            &mut *self
                .calls
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
    }
}

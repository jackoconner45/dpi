// The messages the interpreter thread and the host exchange.
//
// One direction only: the VM reports, the host answers. Nothing else crosses, so a script cannot
// reach the host except through the functions the bridge registers, and the host never has to trust
// a structured value: arguments and results travel as JSON text and are decoded on the side that
// owns the value.
//
// This is the original's `protocol.ts` with the transport removed. There, the two sides are a
// worker thread and its parent and the messages are structured-cloned; here they are an OS thread
// and a tokio task over channels, and the payloads are the same strings.

use crate::output::OutputItem;

/// Which kind of script-visible function a call names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CallTarget {
    /// `tools.<name>`; recorded in `result.calls`.
    Tool,
    /// A top-level global; not recorded.
    Global,
}

/// How a script ended, as the bridge reports it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Done {
    /// The script returned or called `exit()`. `writes` is the prelude's JSON array of store writes.
    Value {
        /// The return value as JSON text, or `None` for `undefined`.
        value: Option<String>,
        /// `[["key","json"],["key"]]`, the prelude's own serialization.
        writes: String,
    },
    /// The script threw. `error` is `{ name, message, stack }` as JSON text.
    Error(String),
}

/// A message from the interpreter thread to the host.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum VmToHost {
    /// The script called a tool or a global; `args` is JSON text, or `None` for `undefined`.
    Call {
        id: u64,
        target: CallTarget,
        name: String,
        args: Option<String>,
    },
    /// The script printed or attached something.
    Output(OutputItem),
    /// The script ended.
    Done(Done),
    /// The VM failed outside the script's control, for example a stack overflow the engine could not
    /// turn into an exception, or a payload the bridge could not build.
    Crash(String),
}

/// A message from the host to the interpreter thread.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum HostToVm {
    /// Settle call `id`: the JSON result, or the error message a rejection carries.
    Result {
        id: u64,
        ok: bool,
        payload: Option<String>,
    },
    /// Stop the VM. Sent when the execution already has its outcome; the interpreter returns at its
    /// next check.
    Stop,
}

/// One tool as the VM sees it.
#[derive(Clone, Debug, serde::Serialize)]
pub(crate) struct VmTool {
    /// The registered name, also reachable as `tools["<name>"]`.
    pub name: String,
    /// The identifier the script uses: `tools.<js_name>`.
    #[serde(rename = "jsName")]
    pub js_name: String,
    /// Listed in `ALL_TOOLS`.
    pub description: String,
}

/// One global as the VM sees it.
#[derive(Clone, Debug, serde::Serialize)]
pub(crate) struct VmGlobal {
    /// The name, possibly `namespace.member`.
    pub name: String,
    /// Whether `execute` receives all call arguments as an array.
    pub spread: bool,
}

/// Everything the VM needs to run one script.
#[derive(Clone, Debug)]
pub(crate) struct VmStart {
    /// The script: the body of an async function.
    pub code: String,
    /// Tools, in registration order (`ALL_TOOLS` order).
    pub tools: Vec<VmTool>,
    /// Globals, in registration order.
    pub globals: Vec<VmGlobal>,
    /// Heap limit in bytes, or `None` for the engine's default.
    pub memory_limit: Option<usize>,
    /// The `load()` snapshot: key to JSON text.
    pub store: Vec<(String, String)>,
}

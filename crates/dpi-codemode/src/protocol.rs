// The VM/host message protocol: `runtime/protocol.ts`, transport removed.
//
// The two sides are an interpreter thread and a tokio task over channels here, not a worker
// thread and its parent over `postMessage`. The payloads are the same strings: the interpreter
// passes arguments and results into and out of the engine as JSON text and never builds
// structured values itself, so neither side has to trust a structured value.
//
// The host validates what the VM reports (`isWorkerToHostMessage` / `isHostToWorkerMessage` in
// the original): malformed messages still reach the host, which fails the execution as a broken
// bridge. The report shapes below are the wire shapes the `RemoteCodemodeSandbox` exchange and
// the deterministic `started`/`idle`/`fingerprint` handshake use.

use serde::{Deserialize, Serialize};

use crate::output::OutputItem;

/// Which kind of script-visible function a call names.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CallTarget {
    /// `tools.<name>`; recorded in `result.calls`.
    Tool,
    /// A top-level global; not recorded.
    Global,
}

/// How a script ended, as the bridge reports it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "ok")]
pub enum Done {
    /// The script returned or called `exit()`.
    #[serde(rename = "true")]
    Value {
        /// The return value as JSON text, or `None` for `undefined`.
        value: Option<String>,
        /// `[[\"key\",\"json\"],[\"key\"]]`, the prelude's own serialization of `store()` writes.
        writes: String,
        /// Deterministic mode: the result the VM was processing when the script finished
        /// (0: its first run) and the calls issued by then.
        #[serde(skip_serializing_if = "Option::is_none", default)]
        during: Option<DatzDuring>,
    },
    /// The script threw. `error` is `{ name, message, stack }` as JSON text.
    #[serde(rename = "false")]
    Error {
        /// JSON-encoded `{ name?, message, stack? }` of the error the script threw.
        error: String,
        /// Deterministic mode: as for the value case.
        #[serde(skip_serializing_if = "Option::is_none", default)]
        during: Option<DatzDuring>,
    },
}

/// Deterministic mode's `during`: which result the VM was processing and how many calls it had
/// issued when the script finished.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DatzDuring {
    /// The sequence number of the result being processed (0: the script's first run).
    pub seq: usize,
    /// Calls issued by then, in total.
    pub issued: usize,
}

/// A message from the interpreter to the host.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum WorkerToHostMessage {
    /// The script called a tool or a global; `args` is JSON text, or `None` for `undefined`.
    Call {
        /// The call id the host's answer settles.
        id: u64,
        /// Which kind of script-visible function the call names.
        target: CallTarget,
        /// The registered name.
        name: String,
        /// JSON text of the arguments, or `None` for `undefined`.
        args: Option<String>,
    },
    /// The script printed or attached something.
    Output {
        /// The printed item.
        item: OutputItem,
    },
    /// The script ended.
    Done(Done),
    /// The VM failed outside the script's control, for example a wasm trap.
    Crash {
        /// What failed.
        message: String,
    },
    /// Deterministic mode, before the script runs: what the VM is, so a replay can refuse a
    /// different one.
    Started {
        /// The VM fingerprint: engine and prelude versions, stack, heap and budget.
        fingerprint: String,
    },
    /// Deterministic mode, after the script waits again: having processed result `seq` (0: the
    /// script's first run), it has issued `issued` calls in total.
    Idle {
        /// Results processed so far.
        seq: usize,
        /// Calls issued in total.
        issued: usize,
    },
}

/// A message from the host to the interpreter.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum HostToWorkerMessage {
    /// Settle call `id`: the JSON result when `ok`, otherwise the error message.
    Result {
        /// The call the answer settles.
        id: u64,
        /// Whether the call succeeded.
        ok: bool,
        /// The JSON result when `ok`, otherwise the error message.
        payload: Option<String>,
        /// Deterministic mode: result number from 1, in the order the VM applies them.
        #[serde(skip_serializing_if = "Option::is_none", default)]
        seq: Option<u64>,
        /// Deterministic mode: what the VM's clock reads while it processes this result.
        #[serde(skip_serializing_if = "Option::is_none", default)]
        now: Option<i64>,
        /// Deterministic mode, `ok: false`: a JSON object whose properties the script's
        /// `Error` gets.
        #[serde(skip_serializing_if = "Option::is_none", default)]
        properties: Option<String>,
    },
}

/// Whether `value` decodes as a [`WorkerToHostMessage`].
#[must_use]
pub fn is_worker_to_host_message(value: &serde_json::Value) -> bool {
    value
        .get("type")
        .and_then(serde_json::Value::as_str)
        .is_some_and(|kind| {
            matches!(
                kind,
                "call" | "output" | "done" | "crash" | "started" | "idle"
            )
        })
}

/// Whether `value` decodes as a [`HostToWorkerMessage`].
#[must_use]
pub fn is_host_to_worker_message(value: &serde_json::Value) -> bool {
    value.get("type").and_then(serde_json::Value::as_str) == Some("result")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn call_round_trips_through_json_text() {
        let message = WorkerToHostMessage::Call {
            id: 7,
            target: CallTarget::Tool,
            name: "read".to_string(),
            args: Some("{\"path\":\"a\"}".to_string()),
        };
        let text = serde_json::to_string(&message).expect("serializes");
        let back: WorkerToHostMessage = serde_json::from_str(&text).expect("decodes");
        assert_eq!(back, message);
        assert!(is_worker_to_host_message(
            &serde_json::from_str(&text).expect("json")
        ));
    }

    #[test]
    fn only_a_result_counts_as_host_to_worker() {
        let result = serde_json::json!({"type": "result", "id": 1, "ok": true});
        let output = serde_json::json!({"type": "output"});
        assert!(is_host_to_worker_message(&result));
        assert!(!is_host_to_worker_message(&output));
        assert!(!is_worker_to_host_message(&result));
    }
}

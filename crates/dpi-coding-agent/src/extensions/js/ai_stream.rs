// `@earendil-works/pi-ai`'s `stream`/`streamSimple`/`complete`/`completeSimple`, host side.
//
// ## Why this exists
//
// The compat entry points are api dispatch: `stream(model, context, options)` looks up the
// implementation registered for `model.api` and runs it. A provider extension written against them
// - `dpi-commandcode-provider` is one - registers its provider's `streamSimple` with the host and
// then calls them from inside it, with the model's api rewritten to the wire it wants. The host
// holds every one of those wire implementations in Rust, so the call comes back here rather than
// starting a second SSE implementation in JavaScript.
//
// ## Two ways across, and why both are kept
//
//   * `__host.aiStream(request)` is the buffered body: one request descends, one answer ascends
//     with every event the adapter produced. It is the contract a host call has, and it stays as
//     the fallback for a renderer or a caller that cannot consume a stream incrementally.
//   * `__host.aiStreamStart(request)` / `aiStreamPoll(id)` is the incremental one. The adapter runs
//     on its own thread and each event is queued for that id the moment the adapter yields it; the
//     extension's pump polls what is ready and pushes it into its own
//     `AssistantMessageEventStream`. The extension's `streamSimple` therefore sees the events *as
//     they arrive* and its per-chunk code runs per chunk. Nothing about the event sequence or its
//     payloads changes - they are the adapter's own, byte-for-byte, because a consumer such as
//     `dpi-commandcode-provider` parses them (`event.type === "done"`, `event.error.errorMessage`).
//
// The poll protocol is deliberately pull-shaped: the extension's thread is single-threaded and
// already runs a pump between QuickJS jobs (the one `child_process.spawn` and `fs.watch` use), so
// polling there needs no new event loop and no callback re-entering the VM.
//
// Nothing here interprets the model or the options: `ModelAccess::stream`/`stream_with` do, and the
// refusal they report (an unknown api, a malformed context) is what the extension throws.
//
// ## What is not carried
//
// A JavaScript option the boundary cannot hold - `options.fetch`, an `AbortSignal` - is dropped by
// `JSON.stringify` before the call. The request therefore goes through the host's own client, which
// is what an extension cannot replace here; a caller that needs its own `fetch` (the commandcode
// extension normalises non-standard responses frames that way) gets the adapter's request instead.

use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use serde_json::{Value as Json, json};

use crate::core::extensions::model_access::ModelAccess;

/// The parsed request one of the two entry points carries.
struct Request {
    simple: bool,
    model: Json,
    context: Json,
    options: Option<Json>,
}

impl Request {
    fn parse(text: &str) -> Result<Self, String> {
        let request: Json = serde_json::from_str(text)
            .map_err(|error| format!("aiStream: the request was not JSON: {error}"))?;
        // Absent `kind` is the simple member: that is the one a provider extension registers and the
        // one `streamSimple` names.
        Ok(Self {
            simple: request.get("kind").and_then(Json::as_str) != Some("full"),
            model: request.get("model").cloned().unwrap_or(Json::Null),
            context: request.get("context").cloned().unwrap_or(Json::Null),
            options: request
                .get("options")
                .cloned()
                .filter(|value| !value.is_null()),
        })
    }
}

/// The buffered `__host.aiStream` answer: `{ ok, value: { events, result } }` or `{ ok: false, message }`.
///
/// The request is `{ "kind": "simple" | "full", "model": {...}, "context": {...}, "options": {...} }`,
/// which is the original's `streamSimple(model, context, options)` with the entry point named.
#[must_use]
pub(crate) fn stream(access: &dyn ModelAccess, request: &str) -> String {
    let request = match Request::parse(request) {
        Ok(request) => request,
        Err(message) => return failure(&message),
    };
    match access.stream(
        request.simple,
        &request.model,
        &request.context,
        request.options,
    ) {
        Ok(answer) => json!({ "ok": true, "value": answer }).to_string(),
        Err(message) => failure(&message),
    }
}

/// How many events one poll hands over. A poll is a host call on the extension's thread, so a long
/// burst is taken in bounded slices: the pump runs a job queue between polls either way, and a huge
/// slice would only delay the extension's own transformation of the first chunk.
const POLL_LIMIT: usize = 512;

/// One stream the adapter thread is producing.
struct PendingStream {
    /// Events the adapter has yielded and the extension has not polled yet.
    events: VecDeque<Json>,
    /// Set by the adapter thread when it has nothing more to produce.
    done: bool,
    /// The adapter's refusal, when it failed before or during the stream.
    error: Option<String>,
    /// The terminal message, when the adapter carried one.
    result: Json,
    /// When the adapter thread finished, so an abandoned stream can be swept.
    finished_at: Option<std::time::Instant>,
}

/// The live streams, keyed by the id `aiStreamStart` answered.
struct Store {
    next: AtomicU64,
    streams: Mutex<BTreeMap<u64, PendingStream>>,
}

fn store() -> &'static Store {
    static STORE: OnceLock<Store> = OnceLock::new();
    STORE.get_or_init(|| Store {
        next: AtomicU64::new(1),
        streams: Mutex::new(BTreeMap::new()),
    })
}

impl Store {
    fn push(&self, id: u64, event: Json) {
        let mut streams = self
            .streams
            .lock()
            .expect("the ai stream store is never poisoned");
        // A stream the extension released (an abort, a dropped consumer) is gone; its adapter thread
        // may still be running, and its later events are simply dropped.
        if let Some(pending) = streams.get_mut(&id) {
            pending.events.push_back(event);
        }
    }

    fn finish(&self, id: u64, result: Result<Json, String>) {
        let mut streams = self
            .streams
            .lock()
            .expect("the ai stream store is never poisoned");
        let Some(pending) = streams.get_mut(&id) else {
            return;
        };
        pending.done = true;
        pending.finished_at = Some(std::time::Instant::now());
        match result {
            Ok(message) => pending.result = message,
            Err(message) => {
                pending.error = Some(message);
                pending.result = Json::Null;
            }
        }
    }
}

/// `__host.aiStreamStart(request)`: starts the adapter on its own thread and answers
/// `{ ok, value: id }`.
///
/// The thread is the point. A host call made from the extension's thread cannot block until the
/// adapter finishes if the extension is to see the events incrementally, so the request is handed to
/// a thread and this answers an id at once.
#[must_use]
pub(crate) fn start(access: Arc<dyn ModelAccess>, request: &str) -> String {
    let request = match Request::parse(request) {
        Ok(request) => request,
        Err(message) => return failure(&message),
    };
    let id = store().next.fetch_add(1, Ordering::SeqCst);
    {
        let mut streams = store()
            .streams
            .lock()
            .expect("the ai stream store is never poisoned");
        // A stream the extension stopped consuming (an abort, a dropped renderer) is finished here
        // but never polled again. Sweeping those keeps the store bounded without needing a finalizer
        // in the VM; a live stream is never touched.
        streams.retain(|_, pending| {
            pending
                .finished_at
                .is_none_or(|at| at.elapsed() < std::time::Duration::from_secs(60))
        });
        streams.insert(
            id,
            PendingStream {
                events: VecDeque::new(),
                done: false,
                error: None,
                result: Json::Null,
                finished_at: None,
            },
        );
    }
    let spawned = std::thread::Builder::new()
        .name("dpi-ai-stream".to_owned())
        .spawn(move || {
            let mut sink = |event: Json| store().push(id, event);
            let outcome = access.stream_with(
                request.simple,
                &request.model,
                &request.context,
                request.options,
                &mut sink,
            );
            store().finish(id, outcome);
        });
    match spawned {
        Ok(_) => json!({ "ok": true, "value": id }).to_string(),
        Err(error) => {
            store()
                .streams
                .lock()
                .expect("the ai stream store is never poisoned")
                .remove(&id);
            failure(&format!("the ai stream thread could not start: {error}"))
        }
    }
}

/// `__host.aiStreamPoll(id)`: the events ready now, plus whether the stream has ended.
///
/// The answer is `{ ok, value: { events, done, error, result } }`. A `done` stream is removed, so
/// polling it again reports the absence rather than replaying it.
#[must_use]
pub(crate) fn poll(id: u64) -> String {
    let mut streams = store()
        .streams
        .lock()
        .expect("the ai stream store is never poisoned");
    let Some(pending) = streams.get_mut(&id) else {
        return failure(&format!("aiStreamPoll: no live stream {id}"));
    };
    let mut events = Vec::new();
    while events.len() < POLL_LIMIT {
        match pending.events.pop_front() {
            Some(event) => events.push(event),
            None => break,
        }
    }
    let done = pending.done;
    let error = pending.error.clone();
    let result = pending.result.clone();
    if done {
        streams.remove(&id);
    }
    json!({
        "ok": true,
        "value": { "events": events, "done": done, "error": error, "result": result },
    })
    .to_string()
}

/// `__host.aiStreamEnd(id)`: releases a stream the extension stopped consuming.
#[must_use]
pub(crate) fn end(id: u64) -> String {
    store()
        .streams
        .lock()
        .expect("the ai stream store is never poisoned")
        .remove(&id);
    json!({ "ok": true, "value": Json::Null }).to_string()
}

/// The `__host.modelFind` answer: the catalog model, or `null` when the id is not in the catalog.
#[must_use]
pub(crate) fn find(access: &dyn ModelAccess, provider: &str, id: &str) -> String {
    match access.find(provider, id) {
        Some(model) => json!({ "ok": true, "value": model }).to_string(),
        None => json!({ "ok": true, "value": Json::Null }).to_string(),
    }
}

/// The `__host.modelList` answer: the runtime's chat catalog, optionally for one provider.
#[must_use]
pub(crate) fn models(access: &dyn ModelAccess, provider: Option<&str>) -> String {
    let provider = provider.filter(|provider| !provider.is_empty());
    json!({ "ok": true, "value": access.models(provider) }).to_string()
}

/// The envelope a refusal is reported in, matching the one the prelude unwraps.
fn failure(message: &str) -> String {
    json!({ "ok": false, "message": message }).to_string()
}

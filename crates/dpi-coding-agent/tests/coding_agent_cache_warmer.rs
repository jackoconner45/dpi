// Oracle: the prompt cache warmer against the original's recorded runs.
//
// Every expectation in `tests/fixtures/coding_agent_cache_warmer.json` was recorded by
// `tools/suites/coding_agent_cache_warmer.mjs`, which drives the real `core/cache-warmer.ts` with a
// clock and a timer queue of its own. Nothing here is a hand-written expectation.
//
// The suite records 21 scenarios and, after every step, the whole observable state: the status object,
// the rendered one-line status, every refresh request with the options it carried, every decision
// event an extension saw, every usage entry appended, every warmed note, and every timer delay armed.
// This test replays each scenario against the port with a fake clock, a fake timer queue, a scripted
// streamer and a recording session, and compares the same seven things.
//
// Four details make the comparison exact rather than convenient:
//
//   * **Money is compared as `String(number)` text.** `serde_json`'s default number reader is not
//     correctly rounded, so `0.051750000000000004` becomes `0.05175`; parsing the recorded text with
//     `str::parse` keeps the comparison bit-exact.
//   * **The timer queue is the same queue.** `advance` moves the clock and fires each due timer at its
//     own due time; `jump` moves the clock without firing; `fire` fires everything now. That is how a
//     late timer is simulated, which is the only way to reach the deadline-missed stop.
//   * **A fired timer is detached, as `setTimeout(() => void this.refresh(run))` is.** Each callback's
//     future is polled once per step rather than awaited, so a stream that never answers cannot hang
//     the test - and the `replaced-while-refreshing` scenario can release it only afterwards, which
//     is the one case that proves a replaced run records nothing.
//   * **The status object's numbers are the recorded text.** A status carries the decision's exact
//     doubles, so the port's `format!` of each must equal the recorded `String(number)`.

use std::collections::BTreeMap;
use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Waker};

use async_trait::async_trait;
use dpi_agent::{AgentMessage, Clock};
use dpi_ai::cache_warming::{CacheWarmingAction, CacheWarmingDecision, CacheWarmingPhase};
use dpi_ai_core::{
    Api, AssistantMessage, CancelToken, Context as AiContext, Extra, JsNumber, Model, RequestHooks,
    SimpleStreamOptions, StopReason, Usage, UsageCost,
};
use dpi_coding_agent::core::agent_session::seams::SessionEntry;
use dpi_coding_agent::core::cache_warmer::{
    CacheWarmRequest, CacheWarmSession, CacheWarmStreamer, CacheWarmer, CacheWarmerFuture,
    CacheWarmerScheduler, CacheWarmerTimer, CacheWarmerTimerHandle, CacheWarmingMode,
    CacheWarmingState, CacheWarmingStatus, DecideFn, WarmUsageEntry, format_cache_warming_status,
    format_cache_warming_usage,
};
use serde_json::Value;

fn fixture() -> Value {
    let path =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/coding_agent_cache_warmer.json");
    let text = std::fs::read_to_string(&path)
        .expect("run tools/gen-golden.mjs coding_agent_cache_warmer to create the fixture");
    serde_json::from_str(&text).expect("the fixture is JSON")
}

/// A recorded monetary figure, parsed from the shortest text that round-trips it.
fn money(value: &Value) -> f64 {
    value
        .as_str()
        .unwrap_or_else(|| panic!("a recorded number is a decimal string, got {value}"))
        .parse()
        .expect("a recorded number is a float")
}

/// A model, read through its text so a member this port does not name stays in `extra`.
fn model(value: &Value) -> Model {
    serde_json::from_str(&value.to_string()).expect("a recorded model is a Model")
}

/// `String(number)`: the text a recorded double round-trips through.
fn number_text(value: f64) -> String {
    format!("{value}")
}

/// The fake clock: one shared reading the test and the warmer both see.
#[derive(Clone, Debug)]
struct TestClock {
    now: Arc<Mutex<f64>>,
}

impl TestClock {
    fn new(start: f64) -> Self {
        Self {
            now: Arc::new(Mutex::new(start)),
        }
    }

    fn get(&self) -> f64 {
        *self
            .now
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn set(&self, value: f64) {
        *self
            .now
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = value;
    }
}

impl Clock for TestClock {
    fn now_epoch_ms(&self) -> JsNumber {
        JsNumber::new(self.get())
    }

    fn now_monotonic_ms(&self) -> f64 {
        self.get()
    }
}

/// One armed timer.
struct Armed {
    id: u64,
    due_at: f64,
    callback: Arc<dyn Fn() -> CacheWarmerFuture + Send + Sync>,
    cleared: bool,
}

/// A fired callback's future, polled once per step.
struct Detached {
    future: Pin<Box<dyn Future<Output = ()> + Send>>,
    done: bool,
}

/// The fake `setTimeout`/`clearTimeout` queue.
struct TestScheduler {
    timers: Arc<Mutex<Vec<Armed>>>,
    detached: Arc<Mutex<Vec<Detached>>>,
    armed: Arc<Mutex<Vec<(f64, f64)>>>,
    clock: TestClock,
    next_id: Arc<Mutex<u64>>,
}

impl TestScheduler {
    fn new(clock: TestClock) -> Self {
        Self {
            timers: Arc::new(Mutex::new(Vec::new())),
            detached: Arc::new(Mutex::new(Vec::new())),
            armed: Arc::new(Mutex::new(Vec::new())),
            clock,
            next_id: Arc::new(Mutex::new(1)),
        }
    }

    /// The delays armed so far, as `(delay_ms, due_at)`, in arming order.
    fn armed(&self) -> Vec<(f64, f64)> {
        self.armed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Fires every timer due at or before the clock, each at its own due time.
    fn fire_due(&self) {
        loop {
            let next = {
                let timers = self
                    .timers
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                timers
                    .iter()
                    .filter(|timer| !timer.cleared && timer.due_at <= self.clock.get())
                    .min_by(|a, b| a.due_at.total_cmp(&b.due_at))
                    .map(|timer| timer.id)
            };
            let Some(id) = next else {
                return;
            };
            self.fire(id);
        }
    }

    /// Fires every live timer now, whatever its due time: a timer that ran late.
    fn fire_late(&self) {
        let ids: Vec<u64> = self
            .timers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .filter(|timer| !timer.cleared)
            .map(|timer| timer.id)
            .collect();
        for id in ids {
            self.fire(id);
        }
    }

    /// Removes one timer, moves the clock to its due time and detaches its callback.
    fn fire(&self, id: u64) {
        let armed = {
            let mut timers = self
                .timers
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            timers
                .iter()
                .position(|timer| timer.id == id)
                .map(|position| timers.remove(position))
        };
        let Some(timer) = armed else {
            return;
        };
        self.clock.set(self.clock.get().max(timer.due_at));
        self.detached
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(Detached {
                future: (timer.callback)(),
                done: false,
            });
    }

    /// Polls every live detached refresh once, dropping the finished ones.
    ///
    /// One poll takes a refresh as far as it can go: every await inside it is ready except the
    /// stream, which is why a single pass per step reproduces the macrotask turn the original gets.
    fn drain(&self) {
        // The no-op waker is right here: every detached refresh is polled again by the next step
        // anyway, which is what a macrotask turn does for a detached promise.
        let waker = Waker::noop();
        let mut context = Context::from_waker(waker);
        let mut detached = self
            .detached
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for task in detached.iter_mut() {
            if task.done {
                continue;
            }
            if task.future.as_mut().poll(&mut context).is_ready() {
                task.done = true;
            }
        }
        detached.retain(|task| !task.done);
    }
}

struct TestTimer {
    id: u64,
    timers: Arc<Mutex<Vec<Armed>>>,
}

impl CacheWarmerTimer for TestTimer {
    fn clear(&self) {
        let mut timers = self
            .timers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(timer) = timers.iter_mut().find(|timer| timer.id == self.id) {
            timer.cleared = true;
        }
    }
}

impl CacheWarmerScheduler for TestScheduler {
    fn schedule(
        &self,
        delay_ms: f64,
        callback: Arc<dyn Fn() -> CacheWarmerFuture + Send + Sync>,
    ) -> CacheWarmerTimerHandle {
        let id = {
            let mut next_id = self
                .next_id
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let id = *next_id;
            *next_id += 1;
            id
        };
        let due_at = self.clock.get() + delay_ms.max(0.0);
        self.armed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push((delay_ms, due_at));
        self.timers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(Armed {
                id,
                due_at,
                callback,
                cleared: false,
            });
        Arc::new(TestTimer {
            id,
            timers: Arc::clone(&self.timers),
        })
    }
}

/// One refresh request, as the fixture records it.
#[derive(Clone, Debug)]
struct RecordedCall {
    model: String,
    max_tokens: Option<f64>,
    max_retries: Option<f64>,
    disable_continuation: Option<bool>,
    reasoning: Option<String>,
    session_id: Option<String>,
    cancel: CancelToken,
}

/// One appended usage entry, as recorded: `(kind, provider, model, total cost, note)`.
type UsageRecord = (String, String, String, f64, Option<String>);

/// One decision event an extension handler saw: `(warm cost, miss cost, continuation, action)`.
type EventRecord = (f64, f64, f64, String);

/// What the scripted streamer does with the next request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StreamResult {
    Length,
    Error,
    Pending,
}

/// The scripted model runtime: records each request and answers what the scenario asked for.
struct TestStreamer {
    calls: Mutex<Vec<RecordedCall>>,
    result: StreamResult,
    release: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
    gate: Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
}

impl TestStreamer {
    fn new(result: StreamResult) -> Self {
        let (release, gate) = if result == StreamResult::Pending {
            let (sender, receiver) = tokio::sync::oneshot::channel();
            (Some(sender), Some(receiver))
        } else {
            (None, None)
        };
        Self {
            calls: Mutex::new(Vec::new()),
            result,
            release: Mutex::new(release),
            gate: Mutex::new(gate),
        }
    }

    fn calls(&self) -> Vec<RecordedCall> {
        self.calls
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn release(&self) {
        if let Some(sender) = self
            .release
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        {
            let _ = sender.send(());
        }
    }
}

#[async_trait]
impl CacheWarmStreamer for TestStreamer {
    async fn stream_simple(
        &self,
        model: &Model,
        _context: &AiContext,
        options: &SimpleStreamOptions,
        hooks: &RequestHooks,
    ) -> Result<AssistantMessage, String> {
        self.calls
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(RecordedCall {
                model: model.id.clone(),
                max_tokens: options.max_tokens.map(JsNumber::get),
                max_retries: options.max_retries.map(JsNumber::get),
                disable_continuation: options.disable_continuation,
                reasoning: options
                    .reasoning
                    .map(|level| format!("{level:?}").to_lowercase()),
                session_id: options.session_id.clone(),
                cancel: hooks.cancel.clone().unwrap_or_default(),
            });
        if self.result == StreamResult::Pending {
            let receiver = self
                .gate
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take();
            if let Some(receiver) = receiver {
                let _ = receiver.await;
            }
        }
        Ok(AssistantMessage {
            usage: Usage {
                input: JsNumber::new(0.0),
                output: JsNumber::new(1.0),
                cache_read: JsNumber::new(100.0),
                cache_write: JsNumber::new(0.0),
                cache_write1h: None,
                reasoning: None,
                total_tokens: JsNumber::new(101.0),
                cost: UsageCost {
                    input: JsNumber::new(0.0),
                    output: JsNumber::new(0.0),
                    cache_read: JsNumber::new(0.01),
                    cache_write: JsNumber::new(0.0),
                    total: JsNumber::new(0.01),
                    total_from_provider: None,
                    extra: Extra::new(),
                },
                extra: Extra::new(),
            },
            stop_reason: if self.result == StreamResult::Error {
                StopReason::Error
            } else {
                StopReason::Length
            },
            ..AssistantMessage::pending(
                model.api.clone(),
                model.provider.clone(),
                model.id.clone(),
                JsNumber::new(0.0),
            )
        })
    }
}

/// The recording session: a branch with one assistant message and an append log.
struct TestSession {
    prompt_tokens: f64,
    usage: Mutex<Vec<UsageRecord>>,
}

impl TestSession {
    fn new(prompt_tokens: f64) -> Self {
        Self {
            prompt_tokens,
            usage: Mutex::new(Vec::new()),
        }
    }

    fn usage(&self) -> Vec<UsageRecord> {
        self.usage
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}

impl CacheWarmSession for TestSession {
    fn branch(&self) -> Vec<SessionEntry> {
        let message = AssistantMessage {
            usage: Usage {
                input: JsNumber::new(0.0),
                output: JsNumber::new(10.0),
                cache_read: JsNumber::new(self.prompt_tokens),
                cache_write: JsNumber::new(0.0),
                cache_write1h: None,
                reasoning: None,
                total_tokens: JsNumber::new(self.prompt_tokens + 10.0),
                cost: UsageCost::default(),
                extra: Extra::new(),
            },
            ..AssistantMessage::pending(
                Api::from("anthropic-messages"),
                dpi_ai_core::ProviderId::from("anthropic"),
                "claude-opus-4-6",
                JsNumber::new(0.0),
            )
        };
        vec![SessionEntry::Message {
            id: "a".to_owned(),
            message: AgentMessage::assistant(message),
        }]
    }

    fn append_usage(
        &self,
        kind: &str,
        provider: &str,
        model: &str,
        usage: &Usage,
        note: Option<&str>,
    ) -> WarmUsageEntry {
        let total_cost = usage.cost.total.get();
        self.usage
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push((
                kind.to_owned(),
                provider.to_owned(),
                model.to_owned(),
                total_cost,
                note.map(str::to_owned),
            ));
        WarmUsageEntry {
            id: "entry".to_owned(),
            total_cost,
            note: note.map(str::to_owned),
        }
    }
}

/// The status object as the suite records it.
fn serialize_status(status: &CacheWarmingStatus) -> Value {
    let decision = status.decision.map(|decision| {
        let mut object = serde_json::Map::new();
        object.insert("phase".into(), Value::from(decision.phase.as_str()));
        object.insert(
            "warmCost".into(),
            Value::from(number_text(decision.warm_cost)),
        );
        object.insert(
            "missCost".into(),
            Value::from(number_text(decision.miss_cost)),
        );
        object.insert(
            "continuationProbability".into(),
            Value::from(number_text(decision.continuation_probability)),
        );
        object.insert(
            "expectedSavings".into(),
            Value::from(number_text(decision.expected_savings)),
        );
        object.insert(
            "economicsAvailable".into(),
            Value::from(decision.economics_available),
        );
        object.insert("action".into(), Value::from(decision.action.as_str()));
        Value::Object(object)
    });
    let mut object = serde_json::Map::new();
    object.insert("state".into(), Value::from(status.state.as_str()));
    object.insert(
        "reason".into(),
        status.reason.clone().map_or(Value::Null, Value::from),
    );
    object.insert(
        "nextWarmAt".into(),
        status
            .next_warm_at
            .map_or(Value::Null, |value| Value::from(number_text(value))),
    );
    object.insert("decision".into(), decision.unwrap_or(Value::Null));
    // `extensionOverride?: boolean`: absent unless a run exists or a stop carried one.
    object.insert(
        "extensionOverride".into(),
        if status.decision.is_some() || status.extension_override {
            Value::from(status.extension_override)
        } else {
            Value::Null
        },
    );
    Value::Object(object)
}

/// One step's observation, as the fixture records it.
struct Observation<'a> {
    step: &'a str,
    status: &'a CacheWarmingStatus,
    now: f64,
    calls: &'a [RecordedCall],
    events: &'a [EventRecord],
    usage: &'a [UsageRecord],
    warmed: &'a [Option<String>],
    armed: &'a [(f64, f64)],
}

impl Observation<'_> {
    fn to_json(&self) -> Value {
        let mut object = serde_json::Map::new();
        object.insert("step".into(), Value::from(self.step));
        object.insert("status".into(), serialize_status(self.status));
        object.insert(
            "rendered".into(),
            Value::from(format_cache_warming_status(self.status, self.now)),
        );
        object.insert(
            "calls".into(),
            Value::Array(
                self.calls
                    .iter()
                    .map(|call| {
                        let mut entry = serde_json::Map::new();
                        entry.insert("model".into(), Value::from(call.model.clone()));
                        entry.insert(
                            "maxTokens".into(),
                            call.max_tokens
                                .map_or(Value::Null, |value| Value::from(number_text(value))),
                        );
                        entry.insert(
                            "maxRetries".into(),
                            call.max_retries
                                .map_or(Value::Null, |value| Value::from(number_text(value))),
                        );
                        entry.insert(
                            "disableContinuation".into(),
                            call.disable_continuation.map_or(Value::Null, Value::from),
                        );
                        entry.insert(
                            "reasoning".into(),
                            call.reasoning.clone().map_or(Value::Null, Value::from),
                        );
                        entry.insert(
                            "sessionId".into(),
                            call.session_id.clone().map_or(Value::Null, Value::from),
                        );
                        entry.insert("aborted".into(), Value::from(call.cancel.is_cancelled()));
                        Value::Object(entry)
                    })
                    .collect(),
            ),
        );
        object.insert(
            "events".into(),
            Value::Array(
                self.events
                    .iter()
                    .map(|(warm_cost, miss_cost, probability, action)| {
                        let mut event = serde_json::Map::new();
                        event.insert("type".into(), Value::from("cache_warming_decision"));
                        event.insert("warmCost".into(), Value::from(number_text(*warm_cost)));
                        event.insert("missCost".into(), Value::from(number_text(*miss_cost)));
                        event.insert(
                            "continuationProbability".into(),
                            Value::from(number_text(*probability)),
                        );
                        event.insert("action".into(), Value::from(action.clone()));
                        Value::Object(event)
                    })
                    .collect(),
            ),
        );
        object.insert(
            "usage".into(),
            Value::Array(
                self.usage
                    .iter()
                    .map(|(kind, provider, model, cost, note)| {
                        let mut entry = serde_json::Map::new();
                        entry.insert("kind".into(), Value::from(kind.clone()));
                        entry.insert("provider".into(), Value::from(provider.clone()));
                        entry.insert("model".into(), Value::from(model.clone()));
                        entry.insert("cost".into(), Value::from(number_text(*cost)));
                        entry.insert("note".into(), note.clone().map_or(Value::Null, Value::from));
                        Value::Object(entry)
                    })
                    .collect(),
            ),
        );
        object.insert(
            "warmed".into(),
            Value::Array(
                self.warmed
                    .iter()
                    .map(|note| note.clone().map_or(Value::Null, Value::from))
                    .collect(),
            ),
        );
        object.insert(
            "armed".into(),
            Value::Array(
                self.armed
                    .iter()
                    .map(|(delay, due_at)| {
                        let mut timer = serde_json::Map::new();
                        timer.insert("delayMs".into(), Value::from(number_text(*delay)));
                        timer.insert("dueAt".into(), Value::from(number_text(*due_at)));
                        Value::Object(timer)
                    })
                    .collect(),
            ),
        );
        Value::Object(object)
    }
}

/// The model objects the scenarios used, keyed by their suite name.
fn models(data: &Value) -> BTreeMap<String, Model> {
    data["models"]
        .as_object()
        .expect("the model table")
        .iter()
        .map(|(name, value)| (name.clone(), model(value)))
        .collect()
}

/// The simple options a scenario's request carries, from the recorded object.
fn request_options(value: &Value) -> SimpleStreamOptions {
    serde_json::from_str(&value.to_string()).expect("recorded options are SimpleStreamOptions")
}

#[test]
fn every_scenario_replays_like_the_original() {
    let data = fixture();
    let models = models(&data);
    let scenarios = data["scenarios"].as_array().expect("scenarios");
    assert_eq!(scenarios.len(), 21, "the scenario corpus is complete");

    for scenario in scenarios {
        let name = scenario["name"].as_str().expect("a scenario name");
        let config = &scenario["config"];
        let mode = match config["mode"].as_str().expect("a mode") {
            "off" => CacheWarmingMode::Off,
            "streaming" => CacheWarmingMode::Streaming,
            "idle" => CacheWarmingMode::Idle,
            other => panic!("{name}: unknown mode {other}"),
        };
        let model_name = config["model"].as_str().expect("a model name");
        let request_model = models
            .get(model_name)
            .unwrap_or_else(|| panic!("{name}: unknown model {model_name}"))
            .clone();
        let options = request_options(&config["options"]);
        let decide_kind = config["decide"].as_str().expect("a decide kind").to_owned();
        let result_kind = match config["result"].as_str().expect("a result kind") {
            "length" => StreamResult::Length,
            "error" => StreamResult::Error,
            "pending" => StreamResult::Pending,
            other => panic!("{name}: unknown result {other}"),
        };
        let late_now = config["lateNow"].as_f64().unwrap_or(0.0);

        let clock = TestClock::new(config["startMs"].as_f64().unwrap_or(0.0));
        let scheduler = Arc::new(TestScheduler::new(clock.clone()));
        let streamer = Arc::new(TestStreamer::new(result_kind));
        let session = Arc::new(TestSession::new(
            config["promptTokens"].as_f64().expect("prompt tokens"),
        ));
        let events: Arc<Mutex<Vec<EventRecord>>> = Arc::new(Mutex::new(Vec::new()));
        let warmed: Arc<Mutex<Vec<Option<String>>>> = Arc::new(Mutex::new(Vec::new()));
        let current: Arc<Mutex<bool>> = Arc::new(Mutex::new(true));
        let scenario_mode: Arc<Mutex<CacheWarmingMode>> = Arc::new(Mutex::new(mode));

        // The suite always installs a handler so it can record the event, and `"pass"` makes that
        // handler dpi's own answer - the same decision the port's [`keep_decision`] takes, recorded.
        let decide: DecideFn = {
            let events = Arc::clone(&events);
            let clock = clock.clone();
            Arc::new(move |event| {
                events
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push((
                        event.warm_cost,
                        event.miss_cost,
                        event.continuation_probability,
                        event.action.as_str().to_owned(),
                    ));
                let kind = decide_kind.clone();
                let clock = clock.clone();
                Box::pin(async move {
                    match kind.as_str() {
                        "pass" => Ok(event.action),
                        "warm" => Ok(CacheWarmingAction::Warm),
                        "stop" => Ok(CacheWarmingAction::Stop),
                        "throw" => Err("extension failed".to_owned()),
                        "late-warm" => {
                            // The extension answers after the deadline has passed.
                            clock.set(late_now);
                            Ok(CacheWarmingAction::Warm)
                        }
                        other => panic!("unknown decide kind {other}"),
                    }
                })
            })
        };

        let warmer = CacheWarmer::new(
            streamer.clone() as Arc<dyn CacheWarmStreamer>,
            session.clone() as Arc<dyn CacheWarmSession>,
            {
                let scenario_mode = Arc::clone(&scenario_mode);
                Arc::new(move || {
                    *scenario_mode
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                })
            },
            decide,
            Arc::new(clock.clone()),
            scheduler.clone() as Arc<dyn CacheWarmerScheduler>,
        );
        let warmed_for_callback = Arc::clone(&warmed);
        warmer.set_on_warmed(Some(Arc::new(move |entry: &WarmUsageEntry| {
            warmed_for_callback
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(entry.note.clone());
        })));

        let observations = scenario["observations"].as_array().expect("observations");
        let steps = scenario["steps"].as_array().expect("steps");
        assert_eq!(
            observations.len(),
            steps.len(),
            "{name}: one observation per step"
        );

        for (index, step) in steps.iter().enumerate() {
            let op = step["op"].as_str().expect("a step op");
            match op {
                "start" => {
                    let request = CacheWarmRequest {
                        model: request_model.clone(),
                        context: AiContext::default(),
                        options: options.clone(),
                        hooks: RequestHooks::default(),
                    };
                    let current = Arc::clone(&current);
                    warmer.start(
                        request,
                        Arc::new(move || {
                            *current
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                        }),
                    );
                }
                "advance" => {
                    let ms = step["ms"].as_f64().expect("a step duration");
                    clock.set(clock.get() + ms);
                    scheduler.fire_due();
                }
                "jump" => {
                    let ms = step["ms"].as_f64().expect("a step duration");
                    clock.set(clock.get() + ms);
                }
                "fire" => scheduler.fire_late(),
                "settle" => warmer.on_agent_settled(),
                "mode" => {
                    let value = step["value"].as_str().expect("a mode value");
                    *scenario_mode
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) =
                        CacheWarmingMode::parse(value).expect("a known mode");
                }
                "modeChange" => warmer.on_mode_changed(),
                "current" => {
                    *current
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) =
                        step["value"].as_bool().expect("a current flag");
                }
                "cancel" => warmer.cancel(),
                "release" => streamer.release(),
                other => panic!("{name}: unknown step {other}"),
            }
            scheduler.drain();
            let status = warmer.status();
            let observation = Observation {
                step: op,
                status: &status,
                now: clock.get(),
                calls: &streamer.calls(),
                events: &events
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone(),
                usage: &session.usage(),
                warmed: &warmed
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone(),
                armed: &scheduler.armed(),
            };
            assert_eq!(
                observation.to_json(),
                observations[index],
                "{name}: step {index} ({op}) diverged"
            );
        }
    }
}

#[test]
fn the_rendered_statuses_match_the_original() {
    let data = fixture();
    let cases = data["statuses"].as_array().expect("status cases");
    assert_eq!(cases.len(), 150, "the status corpus is complete");
    let mut states: BTreeMap<&'static str, usize> = BTreeMap::new();
    let mut overridden = 0usize;
    for case in cases {
        let status = &case["status"];
        let mut parsed = CacheWarmingStatus {
            state: match status["state"].as_str().expect("a state") {
                "inactive" => CacheWarmingState::Inactive,
                "scheduled" => CacheWarmingState::Scheduled,
                "refreshing" => CacheWarmingState::Refreshing,
                other => panic!("unknown state {other}"),
            },
            reason: status["reason"].as_str().map(str::to_owned),
            next_warm_at: status["nextWarmAt"].as_f64(),
            decision: None,
            extension_override: status["extensionOverride"].as_bool().unwrap_or(false),
        };
        if let Some(decision) = status.get("decision").filter(|value| !value.is_null()) {
            parsed.decision = Some(CacheWarmingDecision {
                phase: match decision["phase"].as_str().expect("a phase") {
                    "streaming" => CacheWarmingPhase::Streaming,
                    "idle" => CacheWarmingPhase::Idle,
                    other => panic!("unknown phase {other}"),
                },
                warm_cost: decision["warmCost"].as_f64().expect("warmCost"),
                miss_cost: decision["missCost"].as_f64().expect("missCost"),
                continuation_probability: decision["continuationProbability"]
                    .as_f64()
                    .expect("probability"),
                expected_savings: decision["expectedSavings"]
                    .as_f64()
                    .expect("expectedSavings"),
                economics_available: decision["economicsAvailable"]
                    .as_bool()
                    .expect("economicsAvailable"),
                action: match decision["action"].as_str().expect("an action") {
                    "warm" => CacheWarmingAction::Warm,
                    "stop" => CacheWarmingAction::Stop,
                    other => panic!("unknown action {other}"),
                },
            });
        }
        if parsed.extension_override {
            overridden += 1;
        }
        let now = case["now"].as_f64().expect("now");
        assert_eq!(
            format_cache_warming_status(&parsed, now),
            case["rendered"].as_str().expect("a rendering"),
            "formatCacheWarmingStatus({})",
            case["name"].as_str().expect("a case name")
        );
        *states.entry(parsed.state.as_str()).or_insert(0usize) += 1;
    }
    // Every state and both override readings have to appear, or the corpus does not discriminate.
    assert_eq!(states.len(), 3, "all three states are covered");
    assert!(overridden > 0, "the override form is covered");
}

#[test]
fn the_rendered_usage_lines_match_the_original() {
    let data = fixture();
    let cases = data["usage"].as_array().expect("usage cases");
    assert_eq!(cases.len(), 33, "the usage corpus is complete");
    let mut notes = 0usize;
    let mut rounded = 0usize;
    for case in cases {
        let cost = money(&case["cost"]);
        let note = case["note"].as_str();
        if note.is_some() {
            notes += 1;
        }
        let rendered = format_cache_warming_usage(cost, note);
        if rendered
            .split('.')
            .nth(1)
            .is_some_and(|tail| tail.len() < 6)
        {
            rounded += 1;
        }
        assert_eq!(
            rendered,
            case["rendered"].as_str().expect("a rendering"),
            "formatCacheWarmingUsage({cost}, {note:?})"
        );
    }
    assert!(notes > 0, "the note form is covered");
    // A cost whose `toFixed(6)` tail is all zeros is the case the original's regex shortens; without
    // one the trimming rule would not be exercised.
    assert!(rounded > 0, "the trailing-zero trimming is covered");
}

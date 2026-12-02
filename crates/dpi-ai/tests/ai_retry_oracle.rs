// Oracle for `utils/retry.ts`'s agent-level retry and `utils/uuid.ts`'s id generator.
//
// `tools/suites/ai_retry.mjs` runs the real TypeScript and records three things:
//
//   * `retryDelay`: the delay text `retryDelayMs` produces for a policy and an attempt.
//   * `retryLoop`: for each scripted scenario, the ordered callback trace, the delays reported, the
//     number of attempts, the message returned and any rejection.
//   * `uuidv7`: for each scripted sequence of calls, the ids and the two error messages.
//
// The loop's `produce` and `sleep` are the two seams, exactly as in the port: a scripted producer
// supplies the messages, and a scripted sleeper performs the cancellation the original would have
// received from a timer. That is what lets the abort-during-backoff case be asserted instead of
// waited for.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use serde_json::Value;

use dpi_ai::agent_loop_helpers::is_retryable_assistant_error;
use dpi_ai::assistant_retry::{RetryCallbacks, RetryPolicy, retry_assistant_call, retry_delay_ms};
use dpi_ai::retry::Sleeper;
use dpi_ai::uuid::{MAX_UUID_V7_TIMESTAMP, UuidV7};
use dpi_ai_core::{AssistantMessage, CancelToken, JsNumber};

fn fixture() -> Value {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/ai_retry.json");
    let text =
        std::fs::read_to_string(path).unwrap_or_else(|error| panic!("read fixture: {error}"));
    serde_json::from_str(&text).unwrap_or_else(|error| panic!("parse fixture: {error}"))
}

fn cases<'a>(data: &'a Value, group: &str) -> &'a Vec<Value> {
    data[group]
        .as_array()
        .unwrap_or_else(|| panic!("fixture group {group}"))
}

fn text<'a>(value: &'a Value, key: &str) -> &'a str {
    value[key]
        .as_str()
        .unwrap_or_else(|| panic!("{key} is not text: {}", value[key]))
}

fn message(case: &Value, value: &Value) -> AssistantMessage {
    serde_json::from_value(value.clone()).unwrap_or_else(|error| {
        panic!(
            "case {}: message does not deserialise: {error}",
            text(case, "name")
        )
    })
}

/// `String(number)`, which is the text the original's traces carry.
fn number_text(value: f64) -> String {
    JsNumber::new(value).to_json_text()
}

// ---------------------------------------------------------------------------------------------
// retryDelayMs
// ---------------------------------------------------------------------------------------------

#[test]
fn retry_delay_matches_the_original() {
    let data = fixture();
    for case in cases(&data, "retryDelay") {
        let name = text(case, "name");
        let input = &case["input"];
        // The fixture stores `NaN` as `null`, because JSON has no NaN: a null base delay is the NaN
        // case, and the original's `Number.isSafeInteger(NaN)` is false so the cap is the answer.
        let base_delay_ms = input["baseDelayMs"].as_f64().unwrap_or(f64::NAN);
        let max_agent_delay_ms = input["maxAgentDelayMs"].as_f64();
        let attempt = input["attempt"].as_u64().expect("attempt") as u32;
        let policy = RetryPolicy {
            enabled: true,
            max_retries: 0.0,
            base_delay_ms,
            max_agent_delay_ms,
        };
        assert_eq!(
            number_text(retry_delay_ms(&policy, attempt)),
            text(case, "expected"),
            "case {name}"
        );
    }
}

// ---------------------------------------------------------------------------------------------
// retryAssistantCall
// ---------------------------------------------------------------------------------------------

/// When the request is cancelled, mirroring the suite's abort trigger.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Abort {
    /// Nothing is cancelled.
    Never,
    /// The signal is already aborted before the loop starts.
    Before,
    /// Cancelled while the backoff sleep waits, so the sleeper reports the cancellation itself.
    DuringSleep,
    /// Cancelled from that retry's `onRetryScheduled`, before its sleep begins.
    AtRetry(u32),
}

impl Abort {
    fn from_fixture(value: &Value) -> Self {
        match value {
            Value::Null => Self::Never,
            Value::String(text) if text == "before" => Self::Before,
            Value::String(text) if text == "sleep" => Self::DuringSleep,
            Value::Number(number) => Self::AtRetry(number.as_u64().expect("retry number") as u32),
            other => panic!("unknown abort trigger {other}"),
        }
    }
}

/// Records what the loop asked to sleep, and performs the cancellation the original's timer would.
struct ScriptedSleeper {
    token: CancelToken,
    abort: Abort,
    delays: Mutex<Vec<f64>>,
}

#[async_trait::async_trait]
impl Sleeper for ScriptedSleeper {
    async fn sleep(&self, delay_ms: f64, cancel: Option<&CancelToken>) -> Result<(), ()> {
        // A cancellation during the sleep: signal it and report it, exactly as the abort listener
        // rejects the original's sleep.
        if self.abort == Abort::DuringSleep {
            self.token.cancel();
            return Err(());
        }
        if cancel.is_some_and(CancelToken::is_cancelled) {
            return Err(());
        }
        self.delays.lock().expect("not poisoned").push(delay_ms);
        Ok(())
    }
}

/// Records the callback trace in the textual shape the fixture stores.
struct Recorder {
    token: CancelToken,
    abort: Abort,
    trace: Mutex<Vec<String>>,
    delays: Mutex<Vec<String>>,
}

#[async_trait::async_trait]
impl RetryCallbacks for Recorder {
    async fn on_retry_scheduled(
        &self,
        attempt: u32,
        max_attempts: f64,
        delay_ms: f64,
        error_message: &str,
    ) {
        let delay = number_text(delay_ms);
        self.delays
            .lock()
            .expect("not poisoned")
            .push(delay.clone());
        self.trace.lock().expect("not poisoned").push(format!(
            "scheduled {attempt}/{} delay={delay} error={error_message}",
            number_text(max_attempts)
        ));
        if self.abort == Abort::AtRetry(attempt) {
            self.token.cancel();
        }
    }

    async fn on_retry_attempt_start(&self) {
        self.trace
            .lock()
            .expect("not poisoned")
            .push("attempt-start".to_string());
    }

    async fn on_retry_finished(&self, success: bool, attempt: u32, final_error: Option<&str>) {
        self.trace.lock().expect("not poisoned").push(format!(
            "finished success={success} attempt={attempt} error={}",
            final_error.unwrap_or("<none>")
        ));
    }
}

#[tokio::test]
async fn retry_loop_matches_the_original() {
    let data = fixture();
    for case in cases(&data, "retryLoop") {
        let name = text(case, "name");
        let input = &case["input"];

        let policy: Option<RetryPolicy> = match &input["policy"] {
            Value::Null => None,
            value => Some(RetryPolicy {
                enabled: value["enabled"].as_bool().expect("enabled"),
                max_retries: value["maxRetries"].as_f64().expect("maxRetries"),
                base_delay_ms: value["baseDelayMs"].as_f64().expect("baseDelayMs"),
                max_agent_delay_ms: value["maxAgentDelayMs"].as_f64(),
            }),
        };

        let script: VecDeque<AssistantMessage> = input["script"]
            .as_array()
            .expect("script")
            .iter()
            .map(|entry| {
                message(
                    case,
                    &serde_json::from_str(entry.as_str().expect("script text"))
                        .expect("script json"),
                )
            })
            .collect();
        let throws = input["throws"].as_bool().expect("throws");
        let abort = Abort::from_fixture(&input["abort"]);

        let token = CancelToken::new();
        if abort == Abort::Before {
            token.cancel();
        }
        let recorder = Arc::new(Recorder {
            token: token.clone(),
            abort,
            trace: Mutex::new(Vec::new()),
            delays: Mutex::new(Vec::new()),
        });
        let sleeper = ScriptedSleeper {
            token: token.clone(),
            abort,
            delays: Mutex::new(Vec::new()),
        };

        // The suite clamps to its last entry, so a scenario whose loop runs longer than its script
        // keeps producing the final message; that is how `exhausted` and `capped_delay` read.
        let last = script.back().cloned().expect("a script");
        let mut remaining = script;
        let mut attempts = 0usize;
        let produce = || {
            let next = remaining.pop_front().unwrap_or_else(|| last.clone());
            attempts += 1;
            // `produce_throws` rejects on its second attempt, after the retry callbacks fired.
            let rejection = (throws && attempts == 2).then(|| "produce failed".to_string());
            let produced = next.clone();
            async move { rejection.map_or(Ok(produced), Err) }
        };

        let result = retry_assistant_call(
            produce,
            policy.as_ref(),
            Some(&token),
            Some(recorder.as_ref() as &dyn RetryCallbacks),
            &sleeper,
        )
        .await;

        let expected = &case["expected"];
        let trace: Vec<String> = serde_json::from_str(text(expected, "trace")).expect("trace");
        assert_eq!(
            *recorder.trace.lock().expect("not poisoned"),
            trace,
            "case {name}: callback trace"
        );
        let delays: Vec<String> = serde_json::from_str(text(expected, "delays")).expect("delays");
        assert_eq!(
            *recorder.delays.lock().expect("not poisoned"),
            delays,
            "case {name}: delays"
        );
        assert_eq!(
            attempts,
            expected["attempts"].as_u64().expect("attempts") as usize,
            "case {name}: attempts"
        );
        // The sleeper must be asked for the delays the callbacks reported, in the same order, for
        // every scenario in which the loop actually waited.
        if abort == Abort::Never {
            let slept = sleeper.delays.lock().expect("not poisoned").clone();
            let reported: Vec<f64> = delays
                .iter()
                .map(|text| text.parse().expect("delay"))
                .collect();
            assert_eq!(slept, reported, "case {name}: sleeper delays");
        }

        match (result, &expected["threw"]) {
            (Ok(message), Value::Null) => {
                let recorded: Value = serde_json::from_str(text(expected, "result"))
                    .expect("the fixture's result is JSON");
                assert_eq!(
                    serde_json::to_value(&message).expect("message serialises"),
                    recorded,
                    "case {name}: result"
                );
            }
            (Err(error), Value::String(threw)) => {
                assert_eq!(error, *threw, "case {name}: rejection")
            }
            (result, threw) => panic!("case {name}: outcome {result:?} does not match {threw}"),
        }
    }
}

/// The classifier the loop consults, over a corpus of texts some provider actually produces.
///
/// The corpus is the point: the original's two patterns are regular expressions with lookarounds and
/// optional characters, so a phrase list gets most of them right and the interesting cases wrong (a
/// status code inside a longer number, a bare "provider unavailable", a quota phrase that also says
/// "rate limit"). Every verdict here is the original's.
#[test]
fn the_error_classifier_matches_the_original() {
    let data = fixture();
    for case in cases(&data, "retryClassification") {
        let name = text(case, "name");
        let input = case["input"]["text"].as_str().expect("text");
        let message = error_message(input);
        let expected = text(case, "expected") == "true";
        assert_eq!(
            is_retryable_assistant_error(&message),
            expected,
            "case {name}"
        );
    }
}

/// A minimal assistant error message, which is what the classifier reads.
fn error_message(error: &str) -> AssistantMessage {
    let mut message = AssistantMessage::pending(
        dpi_ai_core::Api::from("faux"),
        dpi_ai_core::ProviderId::from("faux"),
        "faux",
        JsNumber::new(0.0),
    );
    message.stop_reason = dpi_ai_core::StopReason::Error;
    message.error_message = Some(error.to_string());
    message
}

// ---------------------------------------------------------------------------------------------
// uuidv7
// ---------------------------------------------------------------------------------------------

#[test]
fn uuidv7_matches_the_original() {
    let data = fixture();
    for case in cases(&data, "uuidv7") {
        let name = text(case, "name");
        let expected: Vec<Value> =
            serde_json::from_str(text(case, "expected")).expect("the fixture's ids are JSON");
        let steps = case["input"]["steps"].as_array().expect("steps");
        assert_eq!(steps.len(), expected.len(), "case {name}: step count");

        let mut generator = UuidV7::new();
        for (index, (step, expected)) in steps.iter().zip(&expected).enumerate() {
            let mut random = [0u8; 16];
            let bytes = step["random"].as_array().expect("random bytes");
            for (target, byte) in random.iter_mut().zip(bytes) {
                *target = byte.as_u64().expect("a byte") as u8;
            }
            let now = step["now"].as_f64().expect("now");
            // `at` is text so that an argument which is not a number survives: `"NaN"`,
            // `"Infinity"` and a fractional value are all refused by the range check, and they are
            // recorded as the text JavaScript's `String(number)` writes.
            let at = match &step["at"] {
                Value::Null => None,
                Value::String(text) => Some(parse_number(text)),
                // The suite records `String(number)`, and `1731000000000` is a safe integer that
                // serde may still hand back as a number when the text round-trips.
                Value::Number(number) => number.as_f64(),
                other => panic!("case {name}: step {index}: at {other}"),
            };
            let result = match at {
                Some(at) => generator.generate_at(at, random),
                None => generator.generate(now, random),
            };
            match (result, &expected["id"]) {
                (Ok(id), Value::String(recorded)) => {
                    assert_eq!(id, *recorded, "case {name}: step {index}")
                }
                (Err(error), Value::Null) => {
                    // A recorded `{"error": …}` step carries the original's `RangeError` class and
                    // message; the port has one error type per case, so the message is the contract.
                    let recorded = expected["error"].as_str().unwrap_or_else(|| {
                        panic!("case {name}: step {index} is neither an id nor an error")
                    });
                    let message = recorded
                        .strip_prefix("RangeError: ")
                        .unwrap_or_else(|| panic!("case {name}: step {index} is not a RangeError"));
                    assert_eq!(error.to_string(), message, "case {name}: step {index}");
                }
                (result, recorded) => {
                    panic!("case {name}: step {index}: {result:?} does not match {recorded}")
                }
            }
        }
    }
}

/// A number from the text `String(number)` writes, including the three JavaScript spells no JSON
/// number can hold.
fn parse_number(text: &str) -> f64 {
    match text {
        "NaN" => f64::NAN,
        "Infinity" => f64::INFINITY,
        "-Infinity" => f64::NEG_INFINITY,
        other => other
            .parse()
            .unwrap_or_else(|error| panic!("{other:?} is not a number: {error}")),
    }
}

/// The two error texts, pinned by the fixture's own record of them and the documented maximum.
#[test]
fn the_uuid_errors_are_the_originals() {
    assert_eq!(
        dpi_ai::uuid::UuidV7Error::TimestampOutOfRange.to_string(),
        format!(
            "UUIDv7 timestamp must be an integer between 0 and {}",
            MAX_UUID_V7_TIMESTAMP as u64
        )
    );
    assert_eq!(
        dpi_ai::uuid::UuidV7Error::SequenceExhausted.to_string(),
        "UUIDv7 generator sequence exhausted"
    );
}

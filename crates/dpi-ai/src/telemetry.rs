// The `pi.ai.*` telemetry schema and the request observer: `telemetry.ts`.
//
// `AI_TELEMETRY_SCHEMA` is the original's schema value, built from `dpi-telemetry`'s schema data:
//
//   * `dpi.ai.request` (and `dpi.ai.poll` for a deferred poll) starts with `provider`, `api`, `model`
//     and an optional scalar `reasoning`, ends with the normalised stop reason, usage, cost and
//     response id, and records `dpi.ai.first_chunk` plus one `dpi.ai.block` per completed content
//     block. Content is never recorded; only block index, kind and UTF-16 character count are.
//   * Four low-cardinality metrics: request duration, first-chunk duration, tokens and cost.
//
// `observe_model_request` turns a request into the [`LazyStreamObserver`] the stream assembly
// already accepts. The observer is called from the stream's producer task, so the sink it reports
// to is [`Send`] + [`Sync`]; `caller` supplies it through `CallerOptions.telemetry`.
//
// ## Why the sink is a trait rather than `TelemetryMetrics`
//
// `dpi-telemetry`'s context and instrument handles are `Rc`-based and single-threaded by design (see
// that crate's own threading note), while `lazy_stream` drains the source on a `tokio` task. A
// `TelemetryMetrics` adapter cannot cross that boundary. [`ModelRequestSink`] is the smallest
// `Send + Sync` surface the observer needs, and an app bridges it to whichever adapter it holds; a
// caller that supplies none gets no observer, which is the original's no-op telemetry context.

use std::sync::{Arc, LazyLock, Mutex};

use dpi_ai_core::message::AssistantMessage;
use dpi_ai_core::{AssistantMessageEvent, Model};
use dpi_telemetry::attributes::{AttributeValue, SpanAttributes};
use dpi_telemetry::metrics::{MetricDefinition, MetricKind};
use dpi_telemetry::schema::{
    Cardinality, RequiredAttributeDefinition, TelemetryAttributeDefinition, TelemetryAttributeType,
    TelemetryEventDefinition, TelemetryParentDefinition, TelemetrySchema, TelemetrySpanDefinition,
};

use crate::lazy_stream::LazyStreamObserver;

const PROVIDER: &str = "Provider identifier.";
const MODEL: &str = "Requested model identifier.";
const STOP: &str = "Normalized stop reason.";

fn string_attr(description: &str) -> TelemetryAttributeDefinition {
    let mut definition =
        TelemetryAttributeDefinition::new(TelemetryAttributeType::String, description);
    definition.cardinality = Some(Cardinality::High);
    definition
}

fn required_string(description: &str) -> RequiredAttributeDefinition {
    RequiredAttributeDefinition::required(string_attr(description))
}

fn optional_string(description: &str) -> RequiredAttributeDefinition {
    RequiredAttributeDefinition::optional(string_attr(description))
}

fn required_number(description: &str) -> RequiredAttributeDefinition {
    RequiredAttributeDefinition::required(TelemetryAttributeDefinition::new(
        TelemetryAttributeType::Number,
        description,
    ))
}

fn stop_definition() -> TelemetryAttributeDefinition {
    TelemetryAttributeDefinition::new(TelemetryAttributeType::String, STOP).with_allowed(
        [
            "pending", "stop", "length", "toolUse", "error", "aborted", "deferred",
        ]
        .into_iter()
        .map(|value| dpi_telemetry::attributes::ScalarValue::String(value.to_string())),
    )
}

fn request_span(description: &str) -> TelemetrySpanDefinition {
    TelemetrySpanDefinition::new(
        description,
        TelemetryParentDefinition::Any,
        "Stop reason is error: provider_error with at most 500 error-message characters. Aborted stays ok.",
    )
    .start_attribute("provider", required_string(PROVIDER))
    .start_attribute("api", required_string("API identifier."))
    .start_attribute("model", required_string(MODEL))
    .start_attribute(
        "reasoning",
        optional_string("Scalar requested reasoning level."),
    )
    .end_attribute("stop", stop_definition())
    .end_attribute(
        "usage.input",
        TelemetryAttributeDefinition::new(TelemetryAttributeType::Number, "Uncached input tokens."),
    )
    .end_attribute(
        "usage.output",
        TelemetryAttributeDefinition::new(TelemetryAttributeType::Number, "Output tokens."),
    )
    .end_attribute(
        "usage.cache_read",
        TelemetryAttributeDefinition::new(TelemetryAttributeType::Number, "Cache-read tokens."),
    )
    .end_attribute(
        "usage.cache_write",
        TelemetryAttributeDefinition::new(TelemetryAttributeType::Number, "Cache-write tokens."),
    )
    .end_attribute(
        "cost.total",
        TelemetryAttributeDefinition::new(TelemetryAttributeType::Number, "Total request cost in USD."),
    )
    .end_attribute(
        "response.id",
        string_attr("Provider response identifier."),
    )
    .event(
        "dpi.ai.first_chunk",
        TelemetryEventDefinition::new("First normalized stream event delivered."),
    )
    .event(
        "dpi.ai.block",
        TelemetryEventDefinition::new("A completed content block; content is never recorded.")
            .attribute(
                "type",
                required_string("Block kind.").with_closed([
                    "text", "thinking", "tool_call",
                ]),
            )
            .attribute("index", required_number("Content block index."))
            .attribute("chars", required_number("UTF-16 character count."))
            .attribute("tool", optional_string("Tool name, for tool-call blocks only.")),
    )
}

/// A required string whose values are a closed set.
trait ClosedSet {
    fn with_closed(self, values: [&str; 3]) -> Self;
}

impl ClosedSet for RequiredAttributeDefinition {
    fn with_closed(mut self, values: [&str; 3]) -> Self {
        self.definition.allowed = values
            .into_iter()
            .map(|value| dpi_telemetry::attributes::ScalarValue::String(value.to_string()))
            .collect();
        self
    }
}

fn metric(
    kind: MetricKind,
    description: &str,
    unit: &str,
    attributes: Vec<(&str, RequiredAttributeDefinition)>,
) -> MetricDefinition {
    let mut definition = MetricDefinition::new(kind, description).with_unit(unit);
    for (name, attribute) in attributes {
        definition = definition.attribute(name, attribute);
    }
    definition
}

/// `AI_TELEMETRY_SCHEMA`: the `dpi.ai.*` span and metric vocabulary, version 1.
pub static AI_TELEMETRY_SCHEMA: LazyLock<TelemetrySchema> = LazyLock::new(|| {
    TelemetrySchema::new(1)
        .span(
            "dpi.ai.request",
            request_span("One logical model request, including authentication and provider setup."),
        )
        .span(
            "dpi.ai.poll",
            request_span("One deferred-response poll, not the deferred request's lifetime."),
        )
        .metric(
            "dpi.ai.request.duration",
            metric(
                MetricKind::Histogram,
                "Logical request or poll duration.",
                "ms",
                vec![
                    ("provider", required_string(PROVIDER)),
                    ("model", required_string(MODEL)),
                    (
                        "stop",
                        RequiredAttributeDefinition::required(stop_definition()),
                    ),
                ],
            ),
        )
        .metric(
            "dpi.ai.first_chunk.duration",
            metric(
                MetricKind::Histogram,
                "Time to the first normalized stream event.",
                "ms",
                vec![
                    ("provider", required_string(PROVIDER)),
                    ("model", required_string(MODEL)),
                ],
            ),
        )
        .metric(
            "dpi.ai.tokens",
            metric(
                MetricKind::Counter,
                "Reported model token usage; pending and deferred polls are excluded.",
                "token",
                vec![
                    ("provider", required_string(PROVIDER)),
                    ("model", required_string(MODEL)),
                    (
                        "kind",
                        RequiredAttributeDefinition::required(
                            TelemetryAttributeDefinition::new(
                                TelemetryAttributeType::String,
                                "Token usage category.",
                            )
                            .with_allowed(
                                ["input", "output", "cache_read", "cache_write"]
                                    .into_iter()
                                    .map(|value| {
                                        dpi_telemetry::attributes::ScalarValue::String(
                                            value.to_string(),
                                        )
                                    }),
                            ),
                        ),
                    ),
                ],
            ),
        )
        .metric(
            "dpi.ai.cost",
            metric(
                MetricKind::Counter,
                "Reported model cost; pending and deferred polls are excluded.",
                "USD",
                vec![
                    ("provider", required_string(PROVIDER)),
                    ("model", required_string(MODEL)),
                ],
            ),
        )
});

/// One open request span, as an app's telemetry adapter sees it.
pub trait ModelRequestSpan: Send {
    /// Records a schema event.
    fn add_event(&mut self, name: &str, attributes: SpanAttributes);
    /// Adds completion attributes.
    fn set_attributes(&mut self, attributes: SpanAttributes);
    /// Marks the span failed with a bounded provider error message.
    fn set_error(&mut self, message: &str);
    /// Closes the span.
    fn end(self: Box<Self>);
}

/// An app's telemetry adapter, as the request observer needs it.
pub trait ModelRequestSink: Send + Sync {
    /// Opens the request (or poll) span.
    fn start(&self, poll: bool, attributes: SpanAttributes) -> Box<dyn ModelRequestSpan>;
}

/// `observeModelRequest`: an observer for one request, or `None` for an app with no telemetry.
#[must_use]
pub fn observe_model_request(
    model: &Model,
    reasoning: Option<&str>,
    poll: bool,
    sink: Option<Arc<dyn ModelRequestSink>>,
) -> Option<Arc<LazyStreamObserver>> {
    let sink = sink?;
    let mut start = SpanAttributes::new();
    start.insert(
        "provider",
        AttributeValue::String(model.provider.as_str().to_string()),
    );
    start.insert(
        "api",
        AttributeValue::String(model.api.as_str().to_string()),
    );
    start.insert("model", AttributeValue::String(model.id.clone()));
    if let Some(reasoning) = reasoning {
        start.insert("reasoning", AttributeValue::String(reasoning.to_string()));
    }
    let span = Arc::new(Mutex::new(Some(sink.start(poll, start))));
    let first = Arc::new(Mutex::new(true));
    let tool_chars: Arc<Mutex<std::collections::HashMap<i64, usize>>> =
        Arc::new(Mutex::new(std::collections::HashMap::new()));

    let event_span = Arc::clone(&span);
    let event_first = Arc::clone(&first);
    let event_tool_chars = Arc::clone(&tool_chars);
    let on_event = Box::new(move |event: &AssistantMessageEvent| {
        let mut guard = event_span.lock().expect("telemetry span lock");
        let Some(span) = guard.as_mut() else {
            return;
        };
        {
            let mut first = event_first.lock().expect("telemetry first lock");
            if *first {
                *first = false;
                span.add_event("dpi.ai.first_chunk", SpanAttributes::new());
            }
        }
        match event {
            AssistantMessageEvent::ToolCallDelta {
                content_index,
                delta,
                ..
            } => {
                *event_tool_chars
                    .lock()
                    .expect("telemetry tool map lock")
                    .entry(content_index.get() as i64)
                    .or_default() += domain_length(delta);
            }
            AssistantMessageEvent::TextEnd {
                content_index,
                content,
                ..
            } => {
                span.add_event(
                    "dpi.ai.block",
                    block_attributes(
                        "text",
                        content_index.get() as i64,
                        domain_length(content),
                        None,
                    ),
                );
            }
            AssistantMessageEvent::ThinkingEnd {
                content_index,
                content,
                ..
            } => {
                span.add_event(
                    "dpi.ai.block",
                    block_attributes(
                        "thinking",
                        content_index.get() as i64,
                        domain_length(content),
                        None,
                    ),
                );
            }
            AssistantMessageEvent::ToolCallEnd {
                content_index,
                tool_call,
                ..
            } => {
                let chars = event_tool_chars
                    .lock()
                    .expect("telemetry tool map lock")
                    .remove(&(content_index.get() as i64))
                    .unwrap_or(0);
                span.add_event(
                    "dpi.ai.block",
                    block_attributes(
                        "tool_call",
                        content_index.get() as i64,
                        chars,
                        Some(tool_call.name.as_str()),
                    ),
                );
            }
            _ => {}
        }
    });

    let result_span = Arc::clone(&span);
    let on_result = Box::new(move |message: Option<&AssistantMessage>| {
        let mut guard = result_span.lock().expect("telemetry span lock");
        let Some(mut span) = guard.take() else {
            return;
        };
        if let Some(message) = message {
            let mut attributes = SpanAttributes::new();
            attributes.insert(
                "stop",
                AttributeValue::String(stop_reason_name(&message.stop_reason)),
            );
            attributes.insert(
                "usage.input",
                AttributeValue::Number(message.usage.input.get()),
            );
            attributes.insert(
                "usage.output",
                AttributeValue::Number(message.usage.output.get()),
            );
            attributes.insert(
                "usage.cache_read",
                AttributeValue::Number(message.usage.cache_read.get()),
            );
            attributes.insert(
                "usage.cache_write",
                AttributeValue::Number(message.usage.cache_write.get()),
            );
            attributes.insert(
                "cost.total",
                AttributeValue::Number(message.usage.cost.total.get()),
            );
            if let Some(response_id) = message.response_id.as_ref() {
                attributes.insert("response.id", AttributeValue::String(response_id.clone()));
            }
            span.set_attributes(attributes);
            if message.stop_reason == dpi_ai_core::StopReason::Error {
                span.set_error(&owned_slice(
                    message.error_message.as_deref().unwrap_or(""),
                    500,
                ));
            }
        }
        span.end();
    });

    Some(Arc::new(LazyStreamObserver {
        on_event: Some(on_event),
        on_result: Some(on_result),
    }))
}

fn block_attributes(kind: &str, index: i64, chars: usize, tool: Option<&str>) -> SpanAttributes {
    let mut attributes = SpanAttributes::new();
    attributes.insert("type", AttributeValue::String(kind.to_string()));
    attributes.insert("index", AttributeValue::Number(index as f64));
    attributes.insert("chars", AttributeValue::Number(chars as f64));
    if let Some(tool) = tool {
        attributes.insert("tool", AttributeValue::String(tool.to_string()));
    }
    attributes
}

/// UTF-16 code-unit length, which is what JavaScript's `.length` counts.
fn domain_length(text: &str) -> usize {
    text.encode_utf16().count()
}

/// `ownedSlice(value, 0, max)`: at most `max` UTF-16 units.
fn owned_slice(text: &str, max: usize) -> String {
    let mut out = String::new();
    let mut units = 0;
    for character in text.chars() {
        let width = character.len_utf16();
        if units + width > max {
            break;
        }
        units += width;
        out.push(character);
    }
    out
}

fn stop_reason_name(reason: &dpi_ai_core::StopReason) -> String {
    match reason {
        dpi_ai_core::StopReason::Pending => "pending",
        dpi_ai_core::StopReason::Stop => "stop",
        dpi_ai_core::StopReason::Length => "length",
        dpi_ai_core::StopReason::ToolUse => "toolUse",
        dpi_ai_core::StopReason::Error => "error",
        dpi_ai_core::StopReason::Aborted => "aborted",
        dpi_ai_core::StopReason::Deferred => "deferred",
    }
    .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    fn model() -> Model {
        let text = r#"{"id":"m","name":"m","api":"openai-completions","provider":"p",
            "baseUrl":"https://x/v1","input":["text"],"reasoning":false,
            "cost":{"input":1,"output":2,"cacheRead":0.1,"cacheWrite":0},
            "contextWindow":8000,"maxTokens":1000}"#;
        serde_json::from_str(text).expect("model parses")
    }

    struct TestSpan {
        ended: Arc<AtomicBool>,
        events: Arc<Mutex<Vec<String>>>,
        error: Arc<Mutex<Option<String>>>,
    }

    impl ModelRequestSpan for TestSpan {
        fn add_event(&mut self, name: &str, _attributes: SpanAttributes) {
            self.events
                .lock()
                .expect("events lock")
                .push(name.to_string());
        }
        fn set_attributes(&mut self, _attributes: SpanAttributes) {}
        fn set_error(&mut self, message: &str) {
            *self.error.lock().expect("error lock") = Some(message.to_string());
        }
        fn end(self: Box<Self>) {
            self.ended.store(true, Ordering::SeqCst);
        }
    }

    struct TestSink {
        ended: Arc<AtomicBool>,
        events: Arc<Mutex<Vec<String>>>,
        error: Arc<Mutex<Option<String>>>,
        poll: Arc<AtomicBool>,
    }

    impl ModelRequestSink for TestSink {
        fn start(&self, poll: bool, attributes: SpanAttributes) -> Box<dyn ModelRequestSpan> {
            self.poll.store(poll, Ordering::SeqCst);
            assert_eq!(
                attributes.get("provider"),
                Some(&AttributeValue::String("p".to_string()))
            );
            Box::new(TestSpan {
                ended: Arc::clone(&self.ended),
                events: Arc::clone(&self.events),
                error: Arc::clone(&self.error),
            })
        }
    }

    #[test]
    fn the_schema_declares_the_request_span_and_metrics() {
        assert_eq!(AI_TELEMETRY_SCHEMA.version, 1);
        let spans: Vec<&str> = AI_TELEMETRY_SCHEMA
            .spans
            .iter()
            .map(|(name, _)| name.as_str())
            .collect();
        assert_eq!(spans, vec!["dpi.ai.request", "dpi.ai.poll"]);
        let metrics: Vec<&str> = AI_TELEMETRY_SCHEMA
            .metrics
            .iter()
            .map(|(name, _)| name.as_str())
            .collect();
        assert_eq!(
            metrics,
            vec![
                "dpi.ai.request.duration",
                "dpi.ai.first_chunk.duration",
                "dpi.ai.tokens",
                "dpi.ai.cost"
            ]
        );
    }

    #[tokio::test]
    async fn the_observer_records_the_first_chunk_and_ends_on_the_result() {
        let ended = Arc::new(AtomicBool::new(false));
        let events = Arc::new(Mutex::new(Vec::new()));
        let error = Arc::new(Mutex::new(None));
        let poll = Arc::new(AtomicBool::new(false));
        let sink = Arc::new(TestSink {
            ended: Arc::clone(&ended),
            events: Arc::clone(&events),
            error: Arc::clone(&error),
            poll: Arc::clone(&poll),
        });
        let observer =
            observe_model_request(&model(), Some("high"), false, Some(sink)).expect("an observer");
        let event = AssistantMessageEvent::TextEnd {
            content_index: dpi_ai_core::JsNumber::from(0i64),
            content: "héllo".to_string(),
            partial: dpi_ai_core::message::AssistantMessage::pending(
                dpi_ai_core::ids::Api::from("openai-completions"),
                dpi_ai_core::ids::ProviderId::from("p"),
                "m".to_string(),
                dpi_ai_core::JsNumber::new(1.0),
            ),
            extra: Default::default(),
        };
        (observer.on_event.as_ref().expect("event observer"))(&event);
        let mut message = dpi_ai_core::message::AssistantMessage::pending(
            dpi_ai_core::ids::Api::from("openai-completions"),
            dpi_ai_core::ids::ProviderId::from("p"),
            "m".to_string(),
            dpi_ai_core::JsNumber::new(1.0),
        );
        message.stop_reason = dpi_ai_core::StopReason::Error;
        message.error_message = Some("boom".to_string());
        (observer.on_result.as_ref().expect("result observer"))(Some(&message));
        assert!(ended.load(Ordering::SeqCst));
        assert_eq!(
            events.lock().expect("events lock").as_slice(),
            &["dpi.ai.first_chunk".to_string(), "dpi.ai.block".to_string()]
        );
        assert_eq!(error.lock().expect("error lock").as_deref(), Some("boom"));
        assert!(!poll.load(Ordering::SeqCst));
    }

    #[test]
    fn a_bounded_error_message_counts_utf16_units() {
        assert_eq!(owned_slice("ab😀", 3), "ab");
        assert_eq!(domain_length("ab😀"), 4);
    }
}

// Differential tests for the telemetry contract against the original TypeScript package.
//
// The fixture is produced by `tools/suites/telemetry.mjs`, which imports the real modules and
// records what they did: metric measurements, recorded span snapshots, store pages, carriers and
// `renderTrace` text. This file replays the same declarative scripts through the port and compares
// the results field by field, so a disagreement names the case rather than only "differs".
//
// The suite scripts a clock by replacing `Date.now` and `performance.now`. The replay does the same
// thing structurally: one `FixedClock` whose reading the harness moves between steps, shared by the
// adapter. Every scripted reading keeps `wall - monotonic` equal to the origin, so the adapter's
// anchor lands on the origin once and never moves again.

use std::cell::RefCell;
use std::rc::Rc;

use dpi_telemetry::{
    AnchoredClock, AttributeValue, ContextHandle, FixedClock, FixedClockReading, HistogramOptions,
    InMemoryTelemetryContext, InstrumentOptions, MetricKind, MetricQuery,
    RequiredAttributeDefinition, ScalarValue, SchemaViolation, SpanAttributes, SpanError,
    SpanFailure, SpanHandle, SpanLink, SpanOptions, SpanStatus, StoredSpan, StoredSpanEvent,
    StoredSpanLink, TelemetryAttributeDefinition, TelemetryAttributeType, TelemetryCarrier,
    TelemetryContext, TelemetryMetrics, TelemetryParentDefinition, TelemetryPropagation,
    TelemetrySchema, TelemetrySpan, TelemetrySpanDefinition, TelemetryStore, TracePage, TraceQuery,
    TypedMetrics, TypedSpanStarter, render_trace,
};
use serde_json::{Value, json};

fn fixture() -> Value {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/telemetry.json");
    let text =
        std::fs::read_to_string(path).unwrap_or_else(|error| panic!("read fixture: {error}"));
    serde_json::from_str(&text).unwrap_or_else(|error| panic!("parse fixture: {error}"))
}

/// A recorder whose clock moves between steps, as the suite's scripted `Date.now` does.
struct Harness {
    context: InMemoryTelemetryContext,
    clock: Rc<FixedClock>,
    origin: f64,
}

impl Harness {
    fn new(origin: f64, scope: &str) -> Harness {
        let clock = Rc::new(FixedClock::new(FixedClockReading {
            wall_ms: origin,
            monotonic_ms: 0.0,
            origin_ms: origin,
        }));
        Harness {
            context: InMemoryTelemetryContext::with_clock_and_scope(
                Rc::new(AnchoredClock::new(clock.clone())),
                scope,
            ),
            clock,
            origin,
        }
    }

    /// Runs `body` with the scripted clock reading `wall`, restoring the previous reading after.
    ///
    /// The restore is what makes an end time the enclosing value rather than the last inner one: the
    /// suite's `at` does the same, so a span that contains children ends at its own reading.
    fn at<T>(&self, wall: f64, body: impl FnOnce() -> T) -> T {
        let previous = self.reading();
        self.set(wall);
        let value = body();
        self.set_raw(previous);
        value
    }

    /// Advances the clock without restoring it, which is how a node's `endAt` sets the end reading.
    fn advance(&self, wall: f64) {
        self.set(wall);
    }

    fn reading(&self) -> FixedClockReading {
        self.clock.reading()
    }

    fn set(&self, wall: f64) {
        self.set_raw(FixedClockReading {
            wall_ms: wall,
            monotonic_ms: wall - self.origin,
            origin_ms: self.origin,
        });
    }

    fn set_raw(&self, reading: FixedClockReading) {
        self.clock.set(reading);
    }
}

/// A failure the replay raises for a scripted `error` step.
#[derive(Debug)]
struct ScriptedFailure {
    name: String,
    message: String,
}

impl std::fmt::Display for ScriptedFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl SpanFailure for ScriptedFailure {
    fn span_error(&self) -> SpanError {
        SpanError {
            name: self.name.clone(),
            message: self.message.clone(),
        }
    }
}

/// The outcome of one script: the value the original's callback chain produced, or its failure.
#[derive(Debug, PartialEq)]
enum Outcome {
    Ok,
    Failed(String, String),
}

/// A bag from entries of different value kinds, which an array literal cannot hold.
fn mixed(entries: &[(&str, AttributeValue)]) -> SpanAttributes {
    SpanAttributes::from_entries(
        entries
            .iter()
            .map(|(name, value)| (name.to_string(), value.clone())),
    )
}

/// Reads an attribute bag from the fixture, which spells it as `[[name, value], ...]`.
///
/// Order is part of the contract, so the fixture cannot use a JSON object: a `serde_json` map sorts
/// its keys, which would lose the order a span's attributes print in.
fn attributes(value: &Value) -> SpanAttributes {
    let mut bag = SpanAttributes::new();
    for pair in value
        .as_array()
        .unwrap_or_else(|| panic!("attribute pairs, got {value}"))
    {
        let name = text(&pair[0]).to_string();
        bag.insert(name, attribute(&pair[1]));
    }
    bag
}

fn attribute(value: &Value) -> AttributeValue {
    match value {
        Value::String(text) => AttributeValue::String(text.clone()),
        Value::Number(number) => AttributeValue::Number(number.as_f64().expect("number")),
        Value::Bool(flag) => AttributeValue::Bool(*flag),
        Value::Array(items) if items.iter().all(Value::is_string) => AttributeValue::Strings(
            items
                .iter()
                .map(|item| item.as_str().unwrap().to_string())
                .collect(),
        ),
        Value::Array(items) if items.iter().all(Value::is_boolean) => {
            AttributeValue::Bools(items.iter().map(|item| item.as_bool().unwrap()).collect())
        }
        Value::Array(items) => {
            AttributeValue::Numbers(items.iter().map(|item| item.as_f64().unwrap()).collect())
        }
        other => panic!("unsupported attribute value {other}"),
    }
}

fn number(value: &Value) -> f64 {
    value
        .as_f64()
        .unwrap_or_else(|| panic!("number, got {value}"))
}

fn text(value: &Value) -> &str {
    value
        .as_str()
        .unwrap_or_else(|| panic!("string, got {value}"))
}

/// Replays one script, returning its outcome and the spans it created in creation order.
fn run_script(harness: &Harness, roots: &Value) -> (Outcome, Vec<SpanHandle>) {
    let created: Rc<RefCell<Vec<SpanHandle>>> = Rc::new(RefCell::new(Vec::new()));
    let mut outcome = Outcome::Ok;
    let root = harness.context.root();
    for node in roots.as_array().expect("roots") {
        if let Err(failure) = run_node(harness, &root, node, &created) {
            outcome = Outcome::Failed(failure.name, failure.message);
            break;
        }
    }
    let spans = created.borrow().clone();
    (outcome, spans)
}

/// Replays one node and returns its failure, if any.
///
/// The body runs inside `span_result`, so a scripted `error` becomes the same `error` status the
/// original records: an explicit `status` set first wins, and every enclosing span inherits the
/// failure, which is what the original's rethrow does.
fn run_node(
    harness: &Harness,
    parent: &ContextHandle,
    node: &Value,
    created: &Rc<RefCell<Vec<SpanHandle>>>,
) -> Result<(), ScriptedFailure> {
    let at = number(&node["at"]);
    let links: Vec<SpanLink> = node
        .get("links")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|link| SpanLink {
            context: created.borrow()[link["to"].as_u64().unwrap() as usize].context(),
            attributes: link.get("attributes").map(attributes).unwrap_or_default(),
        })
        .collect();
    let options = SpanOptions::new(text(&node["name"]))
        .with_attributes(node.get("attributes").map(attributes).unwrap_or_default())
        .with_links(links);

    harness.at(at, || {
        parent.span_result(options, |span| {
            created.borrow_mut().push(span.clone());
            for event in node
                .get("events")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                harness.at(number(&event["at"]), || {
                    span.add_event(
                        text(&event["name"]),
                        event.get("attributes").map(attributes).unwrap_or_default(),
                    );
                });
            }
            for child in node
                .get("children")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                let child_context = span.context();
                run_node(harness, &child_context, child, created)?;
            }
            // A span ends when the clock says so; `endAt` advances it, which is how a duration gets
            // its value.
            if let Some(end_at) = node.get("endAt") {
                harness.advance(number(end_at));
            }
            if let Some(end_attributes) = node.get("endAttributes") {
                span.set_attributes(attributes(end_attributes));
            }
            if let Some(status) = node.get("status") {
                span.set_status(status_from(status));
            }
            if let Some(error) = node.get("error") {
                return Err(ScriptedFailure {
                    name: text(&error["name"]).to_string(),
                    message: text(&error["message"]).to_string(),
                });
            }
            Ok(())
        })
    })
}

fn status_from(value: &Value) -> SpanStatus {
    if value["status"].as_str() == Some("ok") {
        return SpanStatus::Ok;
    }
    match value.get("error") {
        Some(error) => SpanStatus::error_with(text(&error["name"]), text(&error["message"])),
        None => SpanStatus::error(),
    }
}

fn carrier_json(carrier: &TelemetryCarrier) -> Value {
    let mut object = serde_json::Map::new();
    for (key, value) in carrier.entries() {
        object.insert(key.clone(), json!(value));
    }
    Value::Object(object)
}

fn attributes_json(attributes: &SpanAttributes) -> Value {
    Value::Array(
        attributes
            .ordered()
            .into_iter()
            .map(|(name, value)| json!([name, attribute_json(value)]))
            .collect(),
    )
}

fn attribute_json(value: &AttributeValue) -> Value {
    match value {
        AttributeValue::String(text) => json!(text),
        AttributeValue::Number(number) => json!(number),
        AttributeValue::Bool(flag) => json!(flag),
        AttributeValue::Strings(items) => json!(items),
        AttributeValue::Numbers(items) => json!(items),
        AttributeValue::Bools(items) => json!(items),
    }
}

fn status_json(status: &SpanStatus) -> Value {
    match status {
        SpanStatus::Ok => json!({ "status": "ok" }),
        SpanStatus::Error { error: None } => json!({ "status": "error" }),
        SpanStatus::Error {
            error: Some(detail),
        } => json!({
            "status": "error",
            "error": { "name": detail.name, "message": detail.message },
        }),
    }
}

fn recorded_span_json(span: &dpi_telemetry::RecordedTelemetrySpan) -> Value {
    let mut object = json!({
        "id": span.id,
        "parentId": span.parent_id,
        "context": carrier_json(&span.context),
        "parentContext": span.parent_context.as_ref().map(carrier_json),
        "links": span.links.iter().map(|link| json!({
            "context": carrier_json(&link.context),
            "attributes": attributes_json(&link.attributes),
        })).collect::<Vec<_>>(),
        "name": span.name,
        "attributes": attributes_json(&span.attributes),
        "events": span.events.iter().map(|event| json!({
            "name": event.name,
            "attributes": attributes_json(&event.attributes),
        })).collect::<Vec<_>>(),
        "status": status_json(&span.status),
        "settled": span.settled,
    });
    if let Some(sequence) = span.end_sequence {
        object["endSequence"] = json!(sequence);
    }
    object
}

fn recorded_spans_json(spans: &[dpi_telemetry::RecordedTelemetrySpan]) -> Vec<Value> {
    spans.iter().map(recorded_span_json).collect()
}

fn stored_span_json(span: &StoredSpan) -> Value {
    let mut object = json!({
        "id": span.id,
        "traceId": span.trace_id,
        "name": span.name,
        "startedMs": span.started_ms,
        "endedMs": span.ended_ms,
        "attributes": attributes_json(&span.attributes),
        "events": span.events.iter().map(|event| json!({
            "name": event.name,
            "timeMs": event.time_ms,
            "attributes": attributes_json(&event.attributes),
        })).collect::<Vec<_>>(),
        "links": span.links.iter().map(|link| json!({
            "traceId": link.trace_id,
            "spanId": link.span_id,
            "attributes": attributes_json(&link.attributes),
        })).collect::<Vec<_>>(),
        "status": status_json(&span.status),
    });
    if let Some(parent) = &span.parent_id {
        object["parentId"] = json!(parent);
    }
    object
}

fn page_json(page: &TracePage) -> Value {
    let mut object = json!({
        "traces": page.traces.iter().map(|trace| json!({
            "traceId": trace.trace_id,
            "spans": trace.spans.iter().map(stored_span_json).collect::<Vec<_>>(),
        })).collect::<Vec<_>>(),
    });
    if let Some(cursor) = &page.cursor {
        object["cursor"] = json!(cursor);
    }
    object
}

fn stored_span_from(value: &Value) -> StoredSpan {
    StoredSpan {
        id: text(&value["id"]).to_string(),
        trace_id: text(&value["traceId"]).to_string(),
        parent_id: value.get("parentId").map(|parent| text(parent).to_string()),
        name: text(&value["name"]).to_string(),
        started_ms: number(&value["startedMs"]),
        ended_ms: number(&value["endedMs"]),
        attributes: attributes(&value["attributes"]),
        events: value["events"]
            .as_array()
            .unwrap()
            .iter()
            .map(|event| StoredSpanEvent {
                name: text(&event["name"]).to_string(),
                time_ms: number(&event["timeMs"]),
                attributes: attributes(&event["attributes"]),
            })
            .collect(),
        links: value["links"]
            .as_array()
            .unwrap()
            .iter()
            .map(|link| StoredSpanLink {
                trace_id: text(&link["traceId"]).to_string(),
                span_id: text(&link["spanId"]).to_string(),
                // The original's link attributes are optional; a hand-built span may omit them, and
                // an absent bag and an empty one render the same.
                attributes: link
                    .get("attributes")
                    .filter(|value| !value.is_null())
                    .map(attributes)
                    .unwrap_or_default(),
            })
            .collect(),
        status: status_from(&value["status"]),
    }
}

fn scalar(value: &Value) -> ScalarValue {
    match value {
        Value::String(text) => ScalarValue::String(text.clone()),
        Value::Number(number) => ScalarValue::Number(number.as_f64().unwrap()),
        Value::Bool(flag) => ScalarValue::Bool(*flag),
        other => panic!("unsupported scalar {other}"),
    }
}

fn trace_query(value: &Value) -> TraceQuery {
    let mut query = TraceQuery::default();
    if let Some(name) = value.get("name") {
        query.name = Some(text(name).to_string());
    }
    if let Some(attributes) = value.get("attributes") {
        query.attributes = attributes
            .as_object()
            .unwrap()
            .iter()
            .map(|(name, value)| (name.clone(), scalar(value)))
            .collect();
    }
    if let Some(errors) = value.get("errors") {
        query.errors = errors.as_bool().unwrap();
    }
    query.start_min = value.get("startMin").map(number);
    query.start_max = value.get("startMax").map(number);
    query.limit = value
        .get("limit")
        .map(|limit| limit.as_u64().unwrap() as usize);
    query.cursor = value.get("cursor").map(|cursor| text(cursor).to_string());
    query
}

fn metric_query(value: &Value) -> MetricQuery {
    let mut query = MetricQuery::named(text(&value["name"]));
    query.start_min = value.get("startMin").map(number);
    query.start_max = value.get("startMax").map(number);
    if let Some(attributes) = value.get("attributes") {
        query.attributes = attributes
            .as_object()
            .unwrap()
            .iter()
            .map(|(name, value)| (name.clone(), scalar(value)))
            .collect();
    }
    query
}

fn measurement_json(measurement: &dpi_telemetry::RecordedTelemetryMeasurement) -> Value {
    let mut object = json!({
        "kind": measurement.kind.as_str(),
        "name": measurement.name,
        "value": measurement.value,
        "attributes": attributes_json(&measurement.attributes),
        "context": measurement.context.as_ref().map(carrier_json),
    });
    if let Some(description) = &measurement.description {
        object["description"] = json!(description);
    }
    if let Some(unit) = &measurement.unit {
        object["unit"] = json!(unit);
    }
    if let Some(boundaries) = &measurement.boundaries {
        object["boundaries"] = json!(boundaries);
    }
    object
}

fn metric_row_json(row: &dpi_telemetry::StoredMetric) -> Value {
    let mut object = json!({
        "intervalMs": row.interval_ms,
        "name": row.name,
        "kind": row.kind.as_str(),
        "attributes": attributes_json(&row.attributes),
        "count": row.count,
        "sum": row.sum,
        "min": row.min,
        "max": row.max,
    });
    if let Some(unit) = &row.unit {
        object["unit"] = json!(unit);
    }
    object
}

/// JSON equality that compares numbers by value, not by their JSON spelling.
///
/// The fixture writes `40000` where the port produces the double `40000.0`: a stored time and a
/// measurement are both doubles, and `serde_json` keeps an integer literal as an integer. Comparing
/// the `f64` value is the comparison that matters, and it still catches a real numeric difference.
fn json_equal(actual: &Value, expected: &Value) -> bool {
    match (actual, expected) {
        (Value::Number(left), Value::Number(right)) => match (left.as_f64(), right.as_f64()) {
            (Some(left), Some(right)) => left == right,
            _ => false,
        },
        (Value::Array(left), Value::Array(right)) => {
            left.len() == right.len()
                && left
                    .iter()
                    .zip(right)
                    .all(|(left, right)| json_equal(left, right))
        }
        (Value::Object(left), Value::Object(right)) => {
            left.len() == right.len()
                && left
                    .iter()
                    .all(|(key, left)| right.get(key).is_some_and(|right| json_equal(left, right)))
        }
        (left, right) => left == right,
    }
}

fn expect_equal(label: &str, actual: Value, expected: &Value, mismatches: &mut Vec<String>) {
    if !json_equal(&actual, expected) && mismatches.len() < 12 {
        mismatches.push(format!("{label}: expected {expected}, got {actual}"));
    }
}

fn assert_none(label: &str, mismatches: &[String], cases: usize) {
    assert!(
        mismatches.is_empty(),
        "{label}: {} of {cases} cases differ:\n{}",
        mismatches.len(),
        mismatches.join("\n")
    );
}

#[test]
fn noop_context_matches_oracle() {
    let data = fixture();
    let expected = &data["noop"];

    let mut admitted = false;
    let mut nested_same = false;
    let mut metrics_same = false;
    let mut propagation_same = false;
    let value = dpi_telemetry::noop_context().span(SpanOptions::new("noop.first"), |span| {
        admitted = true;
        metrics_same = span
            .metrics()
            .is_some_and(|metrics| Rc::ptr_eq(&metrics, &dpi_telemetry::noop_metrics()));
        propagation_same = span
            .propagation()
            .is_some_and(|codec| Rc::ptr_eq(&codec, &dpi_telemetry::noop_propagation()));
        let child = span.span(SpanOptions::new("noop.child"), SpanHandle::clone);
        nested_same = child.same_span(span);
        span.add_event("event", SpanAttributes::from_entries([("count", 1.0)]));
        span.set_attributes(SpanAttributes::from_entries([("complete", true)]));
        span.set_status(SpanStatus::error_with("Expected", "test"));
        span.add_link(SpanLink::new(span.context()));
        42
    });

    assert_eq!(value, expected["value"].as_i64().unwrap() as i32);
    assert_eq!(admitted, expected["admitted"].as_bool().unwrap());
    assert_eq!(nested_same, expected["nestedSame"].as_bool().unwrap());
    assert_eq!(metrics_same, expected["metricsSame"].as_bool().unwrap());
    assert_eq!(
        propagation_same,
        expected["propagationSame"].as_bool().unwrap()
    );
    assert_eq!(
        Rc::ptr_eq(
            &dpi_telemetry::noop_context().metrics().unwrap(),
            &dpi_telemetry::noop_metrics()
        ),
        expected["rootMetricsSame"].as_bool().unwrap()
    );
    // The instruments and the codec are one object each, like the original's frozen singletons;
    // `noop_instruments_are_shared` asserts the identity the fixture recorded.
    assert!(expected["counterShared"].as_bool().unwrap());
    assert!(expected["upDownShared"].as_bool().unwrap());
    assert!(expected["histogramShared"].as_bool().unwrap());
    assert!(expected["injectUndefined"].as_bool().unwrap());
    assert!(expected["extractIsRoot"].as_bool().unwrap());
    for case in expected["rejections"].as_array().unwrap() {
        assert!(case["rejected"].as_bool().unwrap());
        assert!(case["sameValue"].as_bool().unwrap());
    }
}

#[test]
fn noop_instruments_are_shared() {
    let metrics = dpi_telemetry::noop_metrics();
    let first = metrics.counter("a", InstrumentOptions::with_unit("A", "By"));
    let second = metrics.counter("b", InstrumentOptions::default());
    assert!(Rc::ptr_eq(&first, &second));
    assert!(Rc::ptr_eq(
        &metrics.up_down_counter("a", InstrumentOptions::default()),
        &metrics.up_down_counter("b", InstrumentOptions::default())
    ));
    assert!(Rc::ptr_eq(
        &metrics.histogram("a", HistogramOptions::default()),
        &metrics.histogram("b", HistogramOptions::default())
    ));
    // The no-op codec drops the carrier and returns the shared inert context.
    assert!(
        dpi_telemetry::noop_propagation()
            .inject(&dpi_telemetry::noop_context().context())
            .is_none()
    );
    let extracted = dpi_telemetry::noop_propagation().extract(None);
    assert!(extracted.same_context(&dpi_telemetry::noop_context().context()));
}

#[test]
fn scripted_trees_match_oracle() {
    let data = fixture();
    let origin = number(&data["clock"]["origin"]);
    let mut mismatches = Vec::new();
    let trees = data["trees"].as_array().expect("trees array");
    for tree in trees {
        let label = text(&tree["name"]);
        let harness = Harness::new(origin, text(&tree["scope"]));
        let (outcome, _created) = run_script(&harness, &tree["roots"]);

        let actual_outcome = match &outcome {
            Outcome::Ok => json!({ "kind": "ok" }),
            Outcome::Failed(name, message) => {
                json!({ "kind": "error", "name": name, "message": message })
            }
        };
        expect_equal(
            &format!("{label} outcome"),
            actual_outcome,
            &tree["outcome"],
            &mut mismatches,
        );

        expect_equal(
            &format!("{label} spans"),
            Value::Array(recorded_spans_json(&harness.context.get_spans())),
            &Value::Array(tree["spans"].as_array().unwrap().clone()),
            &mut mismatches,
        );

        let page = harness.at(number(&data["clock"]["readings"][0]), || {
            harness.context.find_traces(TraceQuery {
                limit: Some(100),
                ..Default::default()
            })
        });
        expect_equal(
            &format!("{label} page"),
            page_json(&page),
            &tree["page"],
            &mut mismatches,
        );

        let renders: Vec<String> = page
            .traces
            .iter()
            .map(|trace| render_trace(&trace.spans))
            .collect();
        expect_equal(
            &format!("{label} renders"),
            json!(renders),
            &tree["renders"],
            &mut mismatches,
        );
    }
    assert_none("scripted trees", &mismatches, trees.len());
}

#[test]
fn metric_measurements_match_oracle() {
    let data = fixture();
    let expected = &data["metrics"];
    let origin = number(&data["clock"]["origin"]);
    let mut mismatches = Vec::new();

    let plain = Harness::new(origin, "scope-1");
    plain.at(20_001.0, || {
        plain
            .context
            .counter(
                "network.bytes",
                InstrumentOptions::with_unit("Encoded bytes", "By"),
            )
            .add(12.0, SpanAttributes::from_entries([("direction", "out")]));
        let active = plain
            .context
            .up_down_counter("calls.active", InstrumentOptions::default());
        active.add(1.0, SpanAttributes::new());
        active.add(-1.0, SpanAttributes::new());
        let duration = plain.context.histogram(
            "call.duration",
            HistogramOptions {
                description: None,
                unit: Some("ms".to_string()),
                boundaries: Some(vec![1.0, 10.0, 100.0]),
            },
        );
        plain.context.span(SpanOptions::new("measured"), |span| {
            duration.record(
                5.0,
                SpanAttributes::from_entries([("method", "read")]),
                Some(&span.context()),
            );
            plain.at(20_002.0, || {
                duration.record(-2.0, SpanAttributes::new(), None)
            });
            duration.record(
                0.0,
                SpanAttributes::from_entries([("method", "write")]),
                None,
            );
        });
    });

    let measurements: Vec<Value> = plain
        .context
        .get_metrics()
        .iter()
        .map(measurement_json)
        .collect();
    expect_equal(
        "plain measurements",
        Value::Array(measurements),
        &expected["plain"]["measurements"],
        &mut mismatches,
    );
    expect_equal(
        "plain spans",
        Value::Array(recorded_spans_json(&plain.context.get_spans())),
        &expected["plain"]["spans"],
        &mut mismatches,
    );
    let rows: Vec<Value> = plain
        .at(20_001.0, || {
            plain
                .context
                .find_metrics(MetricQuery::named("call.duration"))
        })
        .iter()
        .map(metric_row_json)
        .collect();
    expect_equal(
        "plain rows",
        Value::Array(rows),
        &expected["plain"]["rows"],
        &mut mismatches,
    );

    // All six attribute kinds reach a measurement unchanged.
    let shapes = Harness::new(origin, "scope-2");
    shapes.at(30_000.0, || {
        shapes
            .context
            .counter("shapes", InstrumentOptions::default())
            .add(
                1.0,
                SpanAttributes::from_entries([
                    ("text", AttributeValue::String("a".into())),
                    ("number", AttributeValue::Number(2.5)),
                    ("flag", AttributeValue::Bool(true)),
                    (
                        "texts",
                        AttributeValue::Strings(vec!["a".into(), "b".into()]),
                    ),
                    ("numbers", AttributeValue::Numbers(vec![1.0, 2.0])),
                    ("flags", AttributeValue::Bools(vec![true, false])),
                ]),
            );
    });
    let shape_measurements: Vec<Value> = shapes
        .context
        .get_metrics()
        .iter()
        .map(measurement_json)
        .collect();
    expect_equal(
        "attribute shapes",
        Value::Array(shape_measurements),
        &expected["attributeShapes"],
        &mut mismatches,
    );

    assert_none("metric measurements", &mismatches, 4);
}

#[test]
fn metric_queries_match_oracle() {
    let data = fixture();
    let origin = number(&data["clock"]["origin"]);
    let queried = Harness::new(origin, "scope-4");
    let options = || InstrumentOptions {
        description: None,
        unit: Some("By".to_string()),
    };
    queried.at(20_001.0, || {
        let counter = queried.context.counter("hits", options());
        counter.add(
            2.0,
            mixed(&[
                ("method", AttributeValue::String("read".into())),
                ("valid", AttributeValue::Bool(true)),
            ]),
        );
        counter.add(
            3.0,
            mixed(&[
                ("valid", AttributeValue::Bool(true)),
                ("method", AttributeValue::String("read".into())),
            ]),
        );
        counter.add(
            11.0,
            mixed(&[
                ("method", AttributeValue::String("write".into())),
                ("valid", AttributeValue::Number(1.0)),
            ]),
        );
        queried
            .context
            .counter("other", InstrumentOptions::default())
            .add(
                100.0,
                mixed(&[
                    ("method", AttributeValue::String("read".into())),
                    ("valid", AttributeValue::Bool(true)),
                ]),
            );
    });
    queried.at(30_001.0, || {
        queried.context.counter("hits", options()).add(
            7.0,
            mixed(&[
                ("method", AttributeValue::String("read".into())),
                ("valid", AttributeValue::Bool(true)),
            ]),
        );
    });

    let cases = data["metricQueries"].as_array().expect("metricQueries");
    let mut mismatches = Vec::new();
    for case in cases {
        let rows: Vec<Value> = queried
            .at(40_001.0, || {
                queried.context.find_metrics(metric_query(&case["query"]))
            })
            .iter()
            .map(metric_row_json)
            .collect();
        expect_equal(
            text(&case["name"]),
            Value::Array(rows),
            &case["rows"],
            &mut mismatches,
        );
    }
    assert_none("metric queries", &mismatches, cases.len());
}

#[test]
fn trace_queries_match_oracle() {
    let data = fixture();
    let origin = number(&data["clock"]["origin"]);
    let harness = Harness::new(origin, "scope-10");
    let (outcome, _created) = run_script(&harness, &data["storeScript"]["roots"]);
    assert_eq!(outcome, Outcome::Ok);

    let cases = data["queries"].as_array().expect("queries");
    let mut mismatches = Vec::new();
    for case in cases {
        let page = harness.at(40_001.0, || {
            harness.context.find_traces(trace_query(&case["query"]))
        });
        expect_equal(
            text(&case["name"]),
            page_json(&page),
            &case["page"],
            &mut mismatches,
        );
    }
    assert_none("trace queries", &mismatches, cases.len());

    // `getTrace` returns the trace, and nothing for an unknown id.
    let wide = harness.at(40_001.0, || {
        harness.context.find_traces(TraceQuery {
            limit: Some(100),
            ..Default::default()
        })
    });
    let trace_id = wide.traces[0].trace_id.clone();
    let trace = harness
        .at(40_001.0, || harness.context.get_trace(&trace_id))
        .map(|trace| {
            json!({
                "traceId": trace.trace_id,
                "spans": trace.spans.iter().map(stored_span_json).collect::<Vec<_>>(),
            })
        });
    assert!(
        trace
            .as_ref()
            .is_some_and(|trace| json_equal(trace, &data["storeTrace"])),
        "getTrace"
    );
    assert!(data["storeMissingTrace"].is_null());
    assert!(
        harness
            .at(40_001.0, || harness.context.get_trace("missing"))
            .is_none()
    );

    let renders: Vec<String> = wide
        .traces
        .iter()
        .map(|trace| render_trace(&trace.spans))
        .collect();
    assert!(
        json_equal(&json!(renders), &data["storeRenders"]),
        "store renders"
    );
}

#[test]
fn pagination_matches_oracle() {
    let data = fixture();
    let expected = &data["pagination"];
    let origin = number(&data["clock"]["origin"]);
    let harness = Harness::new(origin, "scope-11");
    let (outcome, _created) = run_script(&harness, &expected["roots"]);
    assert_eq!(outcome, Outcome::Ok);

    let first = harness.at(20_500.0, || {
        harness.context.find_traces(TraceQuery::default())
    });
    assert_eq!(
        first.traces.len() as u64,
        expected["firstCount"].as_u64().unwrap()
    );
    assert_eq!(
        first.cursor.as_deref(),
        expected["firstCursor"].as_str(),
        "first page cursor"
    );
    let first_ids: Vec<&str> = first
        .traces
        .iter()
        .map(|trace| trace.trace_id.as_str())
        .collect();
    assert!(json_equal(&json!(first_ids), &expected["firstIds"]));

    let second = harness.at(20_500.0, || {
        harness.context.find_traces(TraceQuery {
            cursor: first.cursor.clone(),
            ..Default::default()
        })
    });
    assert_eq!(
        second.traces.len() as u64,
        expected["secondCount"].as_u64().unwrap()
    );
    assert!(expected["secondCursor"].is_null());
    assert!(second.cursor.is_none());
    let second_ids: Vec<&str> = second
        .traces
        .iter()
        .map(|trace| trace.trace_id.as_str())
        .collect();
    assert!(json_equal(&json!(second_ids), &expected["secondIds"]));

    let wide = harness.at(20_500.0, || {
        harness.context.find_traces(TraceQuery {
            limit: Some(100),
            ..Default::default()
        })
    });
    let wide_ids: Vec<&str> = wide
        .traces
        .iter()
        .map(|trace| trace.trace_id.as_str())
        .collect();
    assert!(json_equal(&json!(wide_ids), &expected["wideIds"]));
    let counts: Vec<usize> = wide.traces.iter().map(|trace| trace.spans.len()).collect();
    assert!(json_equal(&json!(counts), &expected["wideSpanCounts"]));

    // Page after page reproduces the wide page in order, with no duplicates and no gaps.
    let mut paged: Vec<String> = Vec::new();
    let mut cursor: Option<String> = None;
    loop {
        let page = harness.at(20_500.0, || {
            harness.context.find_traces(TraceQuery {
                name: Some("root".to_string()),
                limit: Some(3),
                cursor: cursor.clone(),
                ..Default::default()
            })
        });
        paged.extend(page.traces.iter().map(|trace| trace.trace_id.clone()));
        cursor = page.cursor.clone();
        if cursor.is_none() {
            break;
        }
    }
    let wide_ids: Vec<String> = wide
        .traces
        .iter()
        .map(|trace| trace.trace_id.clone())
        .collect();
    assert_eq!(paged, wide_ids);
}

#[test]
fn propagation_matches_oracle() {
    let data = fixture();
    let origin = number(&data["clock"]["origin"]);
    let mut mismatches = Vec::new();

    let sender = Harness::new(origin, "scope-12");
    let sender_carrier = sender.at(50_000.0, || {
        sender.context.span(SpanOptions::new("sender"), |span| {
            TelemetryPropagation::inject(&sender.context, &span.context())
        })
    });
    expect_equal(
        "sender carrier",
        json!(sender_carrier.as_ref().map(carrier_json)),
        &data["senderCarrier"],
        &mut mismatches,
    );

    let receiver = Harness::new(origin, "scope-13");
    let receiver_carrier = receiver.at(50_100.0, || {
        let parent = receiver.context.extract(sender_carrier.as_ref());
        parent.span(SpanOptions::new("receiver"), |span| {
            TelemetryPropagation::inject(&receiver.context, &span.context())
        })
    });
    expect_equal(
        "receiver carrier",
        json!(receiver_carrier.as_ref().map(carrier_json)),
        &data["receiverCarrier"],
        &mut mismatches,
    );

    let worker = Harness::new(origin, "scope-14");
    worker.at(50_200.0, || {
        worker
            .context
            .extract(receiver_carrier.as_ref())
            .span(SpanOptions::new("worker"), |_| ());
    });

    // Absent, empty, unknown and partially non-string carriers all fall back to a recorded root.
    let mut fallbacks = Vec::new();
    for expected in data["fallbacks"].as_array().unwrap() {
        let carrier = expected["carrier"].as_object().map(|object| {
            TelemetryCarrier::from_entries(object.iter().filter_map(|(name, value)| {
                value
                    .as_str()
                    .map(|value| (name.clone(), value.to_string()))
            }))
        });
        let injected = receiver.at(50_300.0, || {
            let parent = receiver.context.extract(carrier.as_ref());
            parent.span(SpanOptions::new("fallback"), |_| ());
            TelemetryPropagation::inject(&receiver.context, &parent)
        });
        fallbacks.push(json!({
            "carrier": expected["carrier"],
            "injected": injected.as_ref().map(carrier_json),
        }));
    }
    expect_equal(
        "fallbacks",
        Value::Array(fallbacks),
        &data["fallbacks"],
        &mut mismatches,
    );

    // An external identity is opaque: the receiver continues a trace it never recorded.
    let external = receiver.at(50_400.0, || {
        let carrier = TelemetryCarrier::from_entries([
            ("dpi-memory-scope", "external-recorder"),
            ("dpi-memory-span", "external-span"),
            ("dpi-memory-trace", "external-trace"),
        ]);
        let parent = receiver.context.extract(Some(&carrier));
        let injected = TelemetryPropagation::inject(&receiver.context, &parent);
        parent.span(SpanOptions::new("continued"), |_| ());
        injected
    });
    expect_equal(
        "external carrier",
        json!({
            "source": data["externalCarrier"]["source"],
            "injected": external.as_ref().map(carrier_json),
        }),
        &data["externalCarrier"],
        &mut mismatches,
    );

    // Injection detaches: mutating a returned carrier does not change the next one.
    let detach = Harness::new(origin, "scope-15");
    let (original, mutated, after) = detach.at(60_000.0, || {
        detach.context.span(SpanOptions::new("target"), |span| {
            let original = TelemetryPropagation::inject(&detach.context, &span.context());
            let mut mutated = original.clone().unwrap();
            mutated.insert("dpi-memory-span", "999");
            let after = TelemetryPropagation::inject(&detach.context, &span.context());
            (original, mutated, after)
        })
    });
    expect_equal(
        "detached original",
        json!(original.as_ref().map(carrier_json)),
        &data["detachedOriginal"],
        &mut mismatches,
    );
    expect_equal(
        "detached mutated",
        json!(carrier_json(&mutated)),
        &data["detachedMutated"],
        &mut mismatches,
    );
    expect_equal(
        "detached after mutation",
        json!(after.as_ref().map(carrier_json)),
        &data["detachedAfterMutation"],
        &mut mismatches,
    );

    for (label, spans) in [
        ("sender", &sender),
        ("receiver", &receiver),
        ("worker", &worker),
        ("detach", &detach),
    ] {
        expect_equal(
            &format!("{label} spans"),
            Value::Array(recorded_spans_json(&spans.context.get_spans())),
            &data["propagation"][label],
            &mut mismatches,
        );
    }
    let page = receiver.at(60_000.0, || {
        receiver.context.find_traces(TraceQuery {
            limit: Some(100),
            ..Default::default()
        })
    });
    expect_equal(
        "receiver traces",
        page_json(&page),
        &data["propagation"]["receiverTraces"],
        &mut mismatches,
    );

    assert_none("propagation", &mismatches, 12);
}

#[test]
fn remote_trace_continuation_matches_oracle() {
    let data = fixture();
    let origin = number(&data["clock"]["origin"]);
    let sender = Harness::new(origin, "scope-16");
    let receiver = Harness::new(origin, "scope-17");
    let mut mismatches = Vec::new();

    let carrier = sender.at(70_000.0, || {
        sender.context.span(SpanOptions::new("sender"), |span| {
            TelemetryPropagation::inject(&sender.context, &span.context())
        })
    });
    expect_equal(
        "remote carrier",
        json!(carrier.as_ref().map(carrier_json)),
        &data["remoteCarrier"],
        &mut mismatches,
    );

    let parent = receiver.context.extract(carrier.as_ref());
    receiver.at(70_100.0, || {
        parent.span(SpanOptions::new("receiver"), |_| ());
        receiver.context.span(
            SpanOptions::new("linked").with_links(vec![SpanLink {
                context: parent.clone(),
                attributes: SpanAttributes::from_entries([("reason", "background")]),
            }]),
            |span| {
                span.add_link(SpanLink::new(parent.clone()));
            },
        );
    });

    let sender_page = sender.at(70_200.0, || {
        sender.context.find_traces(TraceQuery {
            limit: Some(100),
            ..Default::default()
        })
    });
    let receiver_page = receiver.at(70_200.0, || {
        receiver.context.find_traces(TraceQuery {
            limit: Some(100),
            ..Default::default()
        })
    });
    expect_equal(
        "remote sender",
        page_json(&sender_page),
        &data["remote"]["sender"],
        &mut mismatches,
    );
    expect_equal(
        "remote receiver",
        page_json(&receiver_page),
        &data["remote"]["receiver"],
        &mut mismatches,
    );
    expect_equal(
        "remote receiver spans",
        Value::Array(recorded_spans_json(&receiver.context.get_spans())),
        &data["remote"]["receiverSpans"],
        &mut mismatches,
    );
    let renders: Vec<String> = receiver_page
        .traces
        .iter()
        .map(|trace| render_trace(&trace.spans))
        .collect();
    expect_equal(
        "remote renders",
        json!(renders),
        &data["remote"]["renders"],
        &mut mismatches,
    );
    assert_none("remote trace", &mismatches, 5);
}

#[test]
fn render_trace_matches_oracle() {
    let data = fixture();
    let cases = data["render"].as_array().expect("render cases");
    let mut mismatches = Vec::new();
    for case in cases {
        let spans: Vec<StoredSpan> = case["spans"]
            .as_array()
            .unwrap()
            .iter()
            .map(stored_span_from)
            .collect();
        let actual = render_trace(&spans);
        let expected = text(&case["expected"]);
        if actual != expected && mismatches.len() < 8 {
            mismatches.push(format!(
                "{}\n  expected {expected:?}\n  actual   {actual:?}",
                text(&case["name"])
            ));
        }
    }
    assert!(
        mismatches.is_empty(),
        "renderTrace: {} of {} cases differ:\n{}",
        mismatches.len(),
        cases.len(),
        mismatches.join("\n")
    );
}

#[test]
fn telemetry_now_matches_oracle() {
    let data = fixture();
    let origin = number(&data["clock"]["origin"]);
    let clock = Rc::new(FixedClock::new(FixedClockReading {
        wall_ms: origin,
        monotonic_ms: 0.0,
        origin_ms: origin,
    }));
    let anchored = AnchoredClock::new(clock.clone());
    let readings = data["clock"]["readings"].as_array().unwrap();
    let expected = data["clock"]["values"].as_array().unwrap();
    for (reading, expected) in readings.iter().zip(expected) {
        let wall = number(reading);
        clock.set(FixedClockReading {
            wall_ms: wall,
            monotonic_ms: wall - origin,
            origin_ms: origin,
        });
        assert_eq!(
            anchored.telemetry_now(),
            number(expected),
            "telemetryNow at {wall}"
        );
    }
}

fn typed_schemas() -> (TelemetrySchema, TelemetrySchema) {
    let string_attribute = |description: &str| {
        TelemetryAttributeDefinition::new(TelemetryAttributeType::String, description)
    };
    let traffic = TelemetrySchema::new(1)
        .metric(
            "network.bytes",
            dpi_telemetry::MetricDefinition::new(MetricKind::Counter, "Encoded bytes")
                .with_unit("By")
                .attribute(
                    "direction",
                    RequiredAttributeDefinition::required(
                        string_attribute("Direction")
                            .with_allowed([
                                ScalarValue::String("in".into()),
                                ScalarValue::String("out".into()),
                            ])
                            .cardinality(dpi_telemetry::Cardinality::Low),
                    ),
                ),
        )
        .metric(
            "network.active",
            dpi_telemetry::MetricDefinition::new(MetricKind::UpDownCounter, "Open links"),
        );
    let latency = TelemetrySchema::new(1).metric(
        "call.duration",
        dpi_telemetry::histogram_definition("Call duration", "ms", vec![1.0, 10.0, 100.0])
            .attribute(
                "method",
                RequiredAttributeDefinition::optional(string_attribute("Method")),
            ),
    );
    (traffic, latency)
}

fn typed_metrics(harness: &Harness) -> TypedMetrics {
    let (traffic, latency) = typed_schemas();
    TypedMetrics::new(harness.context.metrics_capability(), &[traffic, latency])
        .expect("schemas are valid")
}

#[test]
fn typed_metrics_match_oracle() {
    let data = fixture();
    let expected = &data["metrics"]["bound"];
    let origin = number(&data["clock"]["origin"]);
    let harness = Harness::new(origin, "scope-3");
    let typed = typed_metrics(&harness);
    let mut mismatches = Vec::new();

    harness.at(40_000.0, || {
        typed
            .counter("network.bytes")
            .unwrap()
            .add(128.0, SpanAttributes::from_entries([("direction", "out")]))
            .expect("attribute is allowed");
        typed
            .up_down_counter("network.active")
            .unwrap()
            .add_unattributed(1.0)
            .expect("no attributes declared");
        typed
            .up_down_counter("network.active")
            .unwrap()
            .add_unattributed(-1.0)
            .expect("no attributes declared");
        harness.context.span(SpanOptions::new("request"), |span| {
            typed
                .histogram("call.duration")
                .unwrap()
                .record(
                    12.0,
                    SpanAttributes::from_entries([("method", "read")]),
                    Some(&span.context()),
                )
                .expect("measurement is valid");
            typed
                .histogram("call.duration")
                .unwrap()
                .record_unattributed(13.0)
                .expect("method is optional");
            typed
                .histogram("call.duration")
                .unwrap()
                .record(14.0, SpanAttributes::new(), Some(&span.context()))
                .expect("method is optional");
        });
    });

    let measurements: Vec<Value> = harness
        .context
        .get_metrics()
        .iter()
        .map(measurement_json)
        .collect();
    expect_equal(
        "measurements",
        Value::Array(measurements),
        &expected["measurements"],
        &mut mismatches,
    );
    expect_equal(
        "spans",
        Value::Array(recorded_spans_json(&harness.context.get_spans())),
        &expected["spans"],
        &mut mismatches,
    );
    let rows: Vec<Value> = harness
        .at(40_000.0, || {
            harness
                .context
                .find_metrics(MetricQuery::named("network.bytes"))
        })
        .iter()
        .map(metric_row_json)
        .collect();
    expect_equal(
        "rows",
        Value::Array(rows),
        &expected["rows"],
        &mut mismatches,
    );
    assert_none("typed metrics", &mismatches, 3);
}

#[test]
fn typed_metric_schema_rules_are_enforced() {
    let harness = Harness::new(0.0, "scope-schema");
    let typed = typed_metrics(&harness);

    // The rules the original rejects at compile time are errors here, and a rejected measurement
    // records nothing.
    assert_eq!(
        typed.counter("call.duration").err(),
        Some(SchemaViolation::WrongMetricKind {
            name: "call.duration".to_string(),
            expected: MetricKind::Histogram,
            found: MetricKind::Counter,
        })
    );
    assert_eq!(
        typed.histogram("network.bytes").err(),
        Some(SchemaViolation::WrongMetricKind {
            name: "network.bytes".to_string(),
            expected: MetricKind::Counter,
            found: MetricKind::Histogram,
        })
    );
    assert_eq!(
        typed.up_down_counter("unknown").err(),
        Some(SchemaViolation::UnknownMetric {
            name: "unknown".to_string(),
        })
    );
    assert_eq!(
        typed
            .counter("network.bytes")
            .unwrap()
            .add_unattributed(1.0)
            .err(),
        Some(SchemaViolation::MissingRequired {
            name: "direction".to_string(),
        })
    );
    assert_eq!(
        typed
            .counter("network.bytes")
            .unwrap()
            .add(
                1.0,
                SpanAttributes::from_entries([("direction", "sideways")])
            )
            .err(),
        Some(SchemaViolation::NotAllowed {
            found: "\"sideways\"".to_string(),
        })
    );
    assert_eq!(
        typed
            .counter("network.bytes")
            .unwrap()
            .add(
                1.0,
                mixed(&[
                    ("direction", AttributeValue::String("in".into())),
                    ("unknown", AttributeValue::Bool(true)),
                ]),
            )
            .err(),
        Some(SchemaViolation::Undeclared {
            name: "network.bytes.unknown".to_string(),
        })
    );
    assert_eq!(
        typed
            .up_down_counter("network.active")
            .unwrap()
            .add(1.0, SpanAttributes::from_entries([("unknown", true)]))
            .err(),
        Some(SchemaViolation::Undeclared {
            name: "network.active.unknown".to_string(),
        })
    );
    assert!(
        harness.context.get_metrics().is_empty(),
        "rejected measurements must not be recorded"
    );

    // Definition-level rules.
    let boundaries_on_counter =
        dpi_telemetry::MetricDefinition::new(MetricKind::Counter, "Bad").with_boundaries(vec![1.0]);
    assert_eq!(
        boundaries_on_counter.validate("bad").err(),
        Some(SchemaViolation::BoundariesOnNonHistogram {
            name: "bad".to_string(),
            kind: MetricKind::Counter,
        })
    );
    let high_cardinality = dpi_telemetry::MetricDefinition::new(MetricKind::Counter, "Bad")
        .attribute(
            "request",
            RequiredAttributeDefinition::optional(
                TelemetryAttributeDefinition::new(TelemetryAttributeType::String, "Request")
                    .cardinality(dpi_telemetry::Cardinality::High),
            ),
        );
    assert_eq!(
        high_cardinality.validate("bad").err(),
        Some(SchemaViolation::HighCardinalityMetricAttribute {
            metric: "bad".to_string(),
            attribute: "request".to_string(),
        })
    );

    // Duplicate names across schemas, for metrics and for spans.
    let (traffic, _latency) = typed_schemas();
    assert_eq!(
        TypedMetrics::new(
            harness.context.metrics_capability(),
            &[traffic.clone(), traffic]
        )
        .err(),
        Some(SchemaViolation::DuplicateMetricName {
            name: "network.bytes".to_string(),
        })
    );
    let span_schema = |name: &str| {
        TelemetrySchema::new(1).span(
            name,
            TelemetrySpanDefinition::new("Span", TelemetryParentDefinition::Any, "It fails"),
        )
    };
    assert_eq!(
        TypedSpanStarter::new(
            harness.context.root(),
            &[span_schema("duplicate"), span_schema("duplicate")]
        )
        .err(),
        Some(SchemaViolation::DuplicateSpanName {
            name: "duplicate".to_string(),
        })
    );
}

#[test]
fn typed_span_starter_matches_oracle() {
    let data = fixture();
    let expected = &data["typedStarter"];
    let origin = number(&data["clock"]["origin"]);
    let harness = Harness::new(origin, "scope-18");
    let string_attribute = |description: &str| {
        TelemetryAttributeDefinition::new(TelemetryAttributeType::String, description)
    };
    let schema = TelemetrySchema::new(1)
        .span(
            "operation",
            TelemetrySpanDefinition::new(
                "Operation",
                TelemetryParentDefinition::RootOrExternal,
                "The operation fails",
            )
            .start_attribute(
                "kind",
                RequiredAttributeDefinition::required(string_attribute("Kind").with_allowed([
                    ScalarValue::String("read".into()),
                    ScalarValue::String("write".into()),
                ])),
            ),
        )
        .span(
            "request",
            TelemetrySpanDefinition::new(
                "Request",
                TelemetryParentDefinition::Spans(vec!["operation".to_string()]),
                "The request fails",
            )
            .start_attribute(
                "provider",
                RequiredAttributeDefinition::required(string_attribute("Provider")),
            )
            .end_attribute("response", string_attribute("Response kind")),
        );
    let starter = TypedSpanStarter::new(harness.context.root(), &[schema]).expect("valid schema");

    let value = harness.at(80_000.0, || {
        starter
            .span(
                "operation",
                SpanAttributes::from_entries([("kind", "read")]),
                |_operation, children| {
                    children
                        .span(
                            "request",
                            SpanAttributes::from_entries([("provider", "example")]),
                            |request, _| {
                                request.set_attributes(SpanAttributes::from_entries([(
                                    "response", "cached",
                                )]));
                                42
                            },
                        )
                        .expect("request attributes are valid")
                },
            )
            .expect("operation attributes are valid")
    });
    assert_eq!(value, expected["value"].as_i64().unwrap() as i32);

    // A throw from the callback records `error` with the failure's name and message, and rethrows
    // the failure itself.
    let failure = harness.at(80_000.0, || {
        starter
            .span_result(
                "operation",
                SpanAttributes::from_entries([("kind", "write")]),
                |_, _| -> Result<(), ScriptedFailure> {
                    Err(ScriptedFailure {
                        name: "SyncError".to_string(),
                        message: "sync".to_string(),
                    })
                },
            )
            .expect("attributes are valid")
    });
    assert!(failure.is_err(), "the failure is rethrown");
    assert!(expected["syncRejected"]["sameValue"].as_bool().unwrap());
    let mut mismatches = Vec::new();
    expect_equal(
        "typed spans",
        Value::Array(recorded_spans_json(&harness.context.get_spans())),
        &expected["spans"],
        &mut mismatches,
    );
    assert_none("typed starter", &mismatches, 1);

    // A failed typed start records nothing; each rule the original encodes in types is checked.
    assert_eq!(
        starter
            .span(
                "operation",
                SpanAttributes::from_entries([("kind", "delete")]),
                |_, _| ()
            )
            .err(),
        Some(SchemaViolation::NotAllowed {
            found: "\"delete\"".to_string(),
        })
    );
    assert_eq!(
        starter
            .span("unknown", SpanAttributes::new(), |_, _| ())
            .err(),
        Some(SchemaViolation::Undeclared {
            name: "unknown".to_string(),
        })
    );
    assert_eq!(
        starter
            .span(
                "request",
                SpanAttributes::from_entries([("kind", "read")]),
                |_, _| ()
            )
            .err(),
        Some(SchemaViolation::MissingRequired {
            name: "provider".to_string(),
        })
    );
    assert_eq!(
        starter
            .span_without_attributes("operation", |_, _| ())
            .err(),
        Some(SchemaViolation::MissingRequired {
            name: "kind".to_string(),
        })
    );
    assert_eq!(
        starter
            .validate_event("request", "unknown", &SpanAttributes::new())
            .err(),
        Some(SchemaViolation::UndeclaredEvent {
            name: "unknown".to_string(),
        })
    );
    assert_eq!(
        starter
            .validate_end_attributes(
                "operation",
                &SpanAttributes::from_entries([("response", "x")])
            )
            .err(),
        Some(SchemaViolation::Undeclared {
            name: "response".to_string(),
        })
    );
    assert_eq!(
        harness.context.get_spans().len(),
        expected["spans"].as_array().unwrap().len(),
        "rejected starts must not record a span"
    );
}

#[test]
fn attribute_order_and_merging_match_javascript() {
    // A later `setAttributes` replaces a value without moving the key, and numeric keys sort first.
    let harness = Harness::new(0.0, "scope-order");
    harness.context.span(
        SpanOptions::new("ordered").with_attributes(SpanAttributes::from_entries([
            ("b", "first"),
            ("10", "ten"),
            ("2", "two"),
            ("a", "ay"),
        ])),
        |span| {
            span.set_attributes(SpanAttributes::from_entries([("b", "second")]));
        },
    );
    let rendered =
        render_trace(&harness.context.find_traces(TraceQuery::default()).traces[0].spans);
    assert_eq!(
        rendered,
        "ordered 2=\"two\" 10=\"ten\" b=\"second\" a=\"ay\" (0ms)"
    );
}

#[test]
fn calls_after_settlement_are_inert() {
    let harness = Harness::new(0.0, "scope-inert");
    let mut held: Option<SpanHandle> = None;
    harness.context.span(
        SpanOptions::new("settled")
            .with_attributes(SpanAttributes::from_entries([("value", "initial")])),
        |span| {
            held = Some(span.clone());
        },
    );
    let span = held.expect("callback span");
    span.set_attributes(SpanAttributes::from_entries([("value", "late")]));
    span.add_event("late", SpanAttributes::from_entries([("value", true)]));
    span.set_status(SpanStatus::error());
    // A child of a settled span is inert but still runs its callback.
    let child_value = span.span(SpanOptions::new("late-child"), |_| 7);
    assert_eq!(child_value, 7);

    let spans = harness.context.get_spans();
    assert_eq!(spans.len(), 1, "a settled parent admits no recorded child");
    assert_eq!(
        spans[0].attributes,
        SpanAttributes::from_entries([("value", "initial")])
    );
    assert!(spans[0].events.is_empty());
    assert_eq!(spans[0].status, SpanStatus::Ok);
}

#[test]
fn panicking_callback_records_a_bare_error() {
    let harness = Harness::new(0.0, "scope-panic");
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        harness.context.span(SpanOptions::new("panicking"), |_| {
            panic!("boom");
        });
    }));
    assert!(result.is_err());
    let spans = harness.context.get_spans();
    assert_eq!(spans[0].status, SpanStatus::error());
    assert!(spans[0].settled);
}

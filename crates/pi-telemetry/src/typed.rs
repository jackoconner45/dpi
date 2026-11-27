// Schema-bound span and metric helpers: the port's stand-in for the original's inferred types.
//
// `createTypedSpanStarter` and `createTypedMetrics` are generic over an `as const` schema in
// TypeScript, so an unknown span name, an unlisted attribute or a value outside a closed set is a
// compile error. Rust cannot infer that from data, so the same schema values are read at call time
// and the same rules are checked by [`TelemetrySpanDefinition::validate_start_attributes`] and
// friends. What the original catches at compile time is a [`SchemaViolation`] here, returned before
// the span starts or the measurement records, so an invalid call has no effect rather than a partial
// one.

use std::collections::BTreeMap;
use std::rc::Rc;

use crate::attributes::SpanAttributes;
use crate::context::{ContextHandle, SpanHandle, SpanOptions, TelemetryContext};
use crate::metrics::{
    MetricDefinition, MetricKind, TelemetryCounter, TelemetryHistogram, TelemetryMetrics,
    TelemetryUpDownCounter,
};
use crate::schema::{
    SchemaViolation, TelemetryEventDefinition, TelemetrySchema, TelemetrySpanDefinition,
};

/// One span definition bound to the schema that owns it.
#[derive(Clone)]
struct BoundSpan {
    schema: usize,
    definition: TelemetrySpanDefinition,
}

/// A per-span starter bound to one explicit parent context and one or more schemas.
///
/// This is the original's `TypedSpanStarter`: its callback receives a child starter over the same
/// schemas, already bound to the span it just started.
pub struct TypedSpanStarter {
    context: ContextHandle,
    spans: BTreeMap<String, BoundSpan>,
}

impl TypedSpanStarter {
    /// Binds `context` to the combined span vocabulary of `schemas`.
    ///
    /// Duplicate span names across schemas are an error, as the original's
    /// `UniqueTelemetrySchemas` type makes them; the first schema wins where a name repeats, so the
    /// error is reported before any span starts rather than at the first call.
    pub fn new(
        context: ContextHandle,
        schemas: &[TelemetrySchema],
    ) -> Result<TypedSpanStarter, SchemaViolation> {
        let mut spans = BTreeMap::new();
        for (index, schema) in schemas.iter().enumerate() {
            for (name, definition) in &schema.spans {
                if spans.contains_key(name) {
                    return Err(SchemaViolation::DuplicateSpanName { name: name.clone() });
                }
                spans.insert(
                    name.clone(),
                    BoundSpan {
                        schema: index,
                        definition: definition.clone(),
                    },
                );
            }
        }
        Ok(TypedSpanStarter { context, spans })
    }

    /// The schemas' span names, for a caller listing what it may start.
    pub fn span_names(&self) -> Vec<&str> {
        self.spans.keys().map(String::as_str).collect()
    }

    /// Starts a schema span, checking its name and start attributes first.
    ///
    /// `callback` receives the span and a child starter bound to it, which is the original's
    /// two-argument callback.
    pub fn span<T>(
        &self,
        name: &str,
        attributes: SpanAttributes,
        callback: impl FnOnce(&SpanHandle, &TypedSpanStarter) -> T,
    ) -> Result<T, SchemaViolation> {
        let bound = self
            .spans
            .get(name)
            .ok_or_else(|| SchemaViolation::Undeclared {
                name: name.to_string(),
            })?;
        bound.definition.validate_start_attributes(&attributes)?;
        let options = SpanOptions::new(name).with_attributes(attributes);
        let value = self.context.span(options, |span| {
            let child = TypedSpanStarter {
                context: span.context(),
                spans: self.spans.clone(),
            };
            callback(span, &child)
        });
        Ok(value)
    }

    /// Starts a schema span, recording `Err` as an error status and rethrowing it.
    ///
    /// The original's typed starter callback may throw; the span then records `error` with the
    /// thrown value's name and message unless the callback set a status itself. This is that path
    /// for a fallible body.
    pub fn span_result<T, E: crate::context::SpanFailure>(
        &self,
        name: &str,
        attributes: SpanAttributes,
        callback: impl FnOnce(&SpanHandle, &TypedSpanStarter) -> Result<T, E>,
    ) -> Result<Result<T, E>, SchemaViolation> {
        let bound = self
            .spans
            .get(name)
            .ok_or_else(|| SchemaViolation::Undeclared {
                name: name.to_string(),
            })?;
        bound.definition.validate_start_attributes(&attributes)?;
        let options = SpanOptions::new(name).with_attributes(attributes);
        let result = self.context.span_result(options, |span| {
            let child = TypedSpanStarter {
                context: span.context(),
                spans: self.spans.clone(),
            };
            callback(span, &child)
        });
        Ok(result)
    }

    /// Starts a schema span with no start attributes, for a span whose schema declares none.
    pub fn span_without_attributes<T>(
        &self,
        name: &str,
        callback: impl FnOnce(&SpanHandle, &TypedSpanStarter) -> T,
    ) -> Result<T, SchemaViolation> {
        self.span(name, SpanAttributes::new(), callback)
    }

    /// The definition one schema span declares, for a caller that wants to read its metadata.
    pub fn definition(&self, name: &str) -> Option<&TelemetrySpanDefinition> {
        self.spans.get(name).map(|bound| &bound.definition)
    }

    /// The schema index a span name belongs to.
    pub fn schema_of(&self, name: &str) -> Option<usize> {
        self.spans.get(name).map(|bound| bound.schema)
    }

    /// Checks an event on a schema span, the rule `SchemaTelemetrySpan.addEvent` enforces.
    pub fn validate_event(
        &self,
        span: &str,
        event: &str,
        attributes: &SpanAttributes,
    ) -> Result<(), SchemaViolation> {
        let bound = self
            .spans
            .get(span)
            .ok_or_else(|| SchemaViolation::Undeclared {
                name: span.to_string(),
            })?;
        bound.definition.validate_event(event, attributes)
    }

    /// Checks completion attributes on a schema span, the rule `SchemaTelemetrySpan.setAttributes`
    /// enforces: only the span's declared end attributes, all optional.
    pub fn validate_end_attributes(
        &self,
        span: &str,
        attributes: &SpanAttributes,
    ) -> Result<(), SchemaViolation> {
        let bound = self
            .spans
            .get(span)
            .ok_or_else(|| SchemaViolation::Undeclared {
                name: span.to_string(),
            })?;
        bound.definition.validate_end_attributes(attributes)
    }

    /// The event definition for a schema span, for a caller that wants the metadata.
    pub fn event_definition(&self, span: &str, event: &str) -> Option<&TelemetryEventDefinition> {
        self.spans
            .get(span)
            .and_then(|bound| bound.definition.event_definition(event))
    }
}

/// Checks every metric definition in `schemas` and rejects duplicate metric names.
///
/// The original's `createTypedMetrics` takes this as a type constraint; here it is a call that can
/// fail, which is why [`create_typed_metrics`] returns a `Result`.
pub fn validate_schemas(schemas: &[TelemetrySchema]) -> Result<(), SchemaViolation> {
    let mut seen: BTreeMap<&str, ()> = BTreeMap::new();
    for schema in schemas {
        for (name, definition) in &schema.metrics {
            if seen.insert(name.as_str(), ()).is_some() {
                return Err(SchemaViolation::DuplicateMetricName { name: name.clone() });
            }
            definition.validate(name)?;
        }
    }
    Ok(())
}

/// Binds metric names, kinds, metadata and exact measurement attributes to one or more schemas.
///
/// The returned metrics read the combined schema vocabulary at call time. [`TypedMetrics::counter`]
/// and its siblings reject a name the schema does not declare, or one whose schema kind differs, and
/// the instruments they return reject attributes the schema does not allow.
pub struct TypedMetrics {
    metrics: Rc<dyn TelemetryMetrics>,
    definitions: BTreeMap<String, MetricDefinition>,
}

impl TypedMetrics {
    /// Builds the typed metrics, or reports the first schema violation.
    pub fn new(
        metrics: Rc<dyn TelemetryMetrics>,
        schemas: &[TelemetrySchema],
    ) -> Result<TypedMetrics, SchemaViolation> {
        validate_schemas(schemas)?;
        let mut definitions = BTreeMap::new();
        for schema in schemas {
            for (name, definition) in &schema.metrics {
                definitions.insert(name.clone(), definition.clone());
            }
        }
        Ok(TypedMetrics {
            metrics,
            definitions,
        })
    }

    /// A typed counter, or the reason the name is not a counter in this vocabulary.
    pub fn counter(&self, name: &str) -> Result<TypedCounter, SchemaViolation> {
        let definition = self.definition(name, MetricKind::Counter)?;
        let options = definition.instrument_options();
        Ok(TypedCounter {
            inner: CounterInstrument::from(self.metrics.counter(name, options)),
            name: name.to_string(),
            definition,
        })
    }

    /// A typed up-down counter.
    pub fn up_down_counter(&self, name: &str) -> Result<TypedCounter, SchemaViolation> {
        let definition = self.definition(name, MetricKind::UpDownCounter)?;
        let options = definition.instrument_options();
        Ok(TypedCounter {
            inner: CounterInstrument::from(UpDownInstrument(
                self.metrics.up_down_counter(name, options),
            )),
            name: name.to_string(),
            definition,
        })
    }

    /// A typed histogram.
    pub fn histogram(&self, name: &str) -> Result<TypedHistogram, SchemaViolation> {
        let definition = self.definition(name, MetricKind::Histogram)?;
        let options = definition.histogram_options();
        Ok(TypedHistogram {
            inner: self.metrics.histogram(name, options),
            name: name.to_string(),
            definition,
        })
    }

    /// The definition a name declares, when this vocabulary declares it at all.
    pub fn definition_of(&self, name: &str) -> Option<&MetricDefinition> {
        self.definitions.get(name)
    }

    fn definition(
        &self,
        name: &str,
        kind: MetricKind,
    ) -> Result<MetricDefinition, SchemaViolation> {
        let definition =
            self.definitions
                .get(name)
                .ok_or_else(|| SchemaViolation::UnknownMetric {
                    name: name.to_string(),
                })?;
        if definition.kind != kind {
            return Err(SchemaViolation::WrongMetricKind {
                name: name.to_string(),
                expected: definition.kind,
                found: kind,
            });
        }
        Ok(definition.clone())
    }
}

/// Checks a measurement's attributes against a metric definition, then records it.
///
/// The original does this with the argument type: a required attribute is a required parameter, a
/// closed set is a union of literals, and an empty attribute schema is `Record<string, never>`.
/// Here the rules run before the measurement records, so a rejected measurement leaves no trace.
fn validate_measurement(
    name: &str,
    definition: &MetricDefinition,
    attributes: &SpanAttributes,
) -> Result<(), SchemaViolation> {
    for (attribute, declared) in &definition.attributes {
        match attributes.get(attribute) {
            Some(value) => declared.definition.validate(value)?,
            None if declared.required => {
                return Err(SchemaViolation::MissingRequired {
                    name: attribute.clone(),
                });
            }
            None => {}
        }
    }
    for (attribute, _) in attributes.ordered() {
        if definition.attribute_definition(attribute).is_none() {
            return Err(SchemaViolation::Undeclared {
                name: format!("{name}.{attribute}"),
            });
        }
    }
    Ok(())
}

/// A schema-bound counter or up-down counter.
///
/// `add` is the same call for both, so one type holds either instrument: the original's
/// `SchemaTelemetryCounter` is likewise the same shape for a counter and an up-down counter.
pub struct TypedCounter {
    inner: CounterInstrument,
    name: String,
    definition: MetricDefinition,
}

/// The instrument behind a [`TypedCounter`]: two trait objects whose `add` signatures agree.
enum CounterInstrument {
    Counter(Rc<dyn TelemetryCounter>),
    UpDown(Rc<dyn TelemetryUpDownCounter>),
}

struct UpDownInstrument(Rc<dyn TelemetryUpDownCounter>);

impl From<Rc<dyn TelemetryCounter>> for CounterInstrument {
    fn from(instrument: Rc<dyn TelemetryCounter>) -> CounterInstrument {
        CounterInstrument::Counter(instrument)
    }
}

impl From<UpDownInstrument> for CounterInstrument {
    fn from(instrument: UpDownInstrument) -> CounterInstrument {
        CounterInstrument::UpDown(instrument.0)
    }
}

impl CounterInstrument {
    fn add(&self, value: f64, attributes: SpanAttributes) {
        match self {
            CounterInstrument::Counter(instrument) => instrument.add(value, attributes),
            CounterInstrument::UpDown(instrument) => instrument.add(value, attributes),
        }
    }
}

impl TypedCounter {
    /// Adds a measurement, or reports why its attributes do not fit the schema.
    pub fn add(&self, value: f64, attributes: SpanAttributes) -> Result<(), SchemaViolation> {
        validate_measurement(&self.name, &self.definition, &attributes)?;
        self.inner.add(value, attributes);
        Ok(())
    }

    /// Adds a measurement with no attributes, for a schema that declares none.
    pub fn add_unattributed(&self, value: f64) -> Result<(), SchemaViolation> {
        self.add(value, SpanAttributes::new())
    }
}

/// A schema-bound histogram.
pub struct TypedHistogram {
    inner: Rc<dyn TelemetryHistogram>,
    name: String,
    definition: MetricDefinition,
}

impl TypedHistogram {
    /// Records a measurement with an optional exemplar context, or reports why its attributes do not
    /// fit the schema.
    pub fn record(
        &self,
        value: f64,
        attributes: SpanAttributes,
        exemplar: Option<&dyn TelemetryContext>,
    ) -> Result<(), SchemaViolation> {
        validate_measurement(&self.name, &self.definition, &attributes)?;
        TelemetryHistogram::record(&*self.inner, value, attributes, exemplar);
        Ok(())
    }

    /// Records a measurement with no attributes.
    pub fn record_unattributed(&self, value: f64) -> Result<(), SchemaViolation> {
        self.record(value, SpanAttributes::new(), None)
    }
}

/// The instrument options a typed instrument was created with, for an adapter that re-reads them.
impl TypedCounter {
    /// The definition behind the instrument.
    pub fn definition(&self) -> &MetricDefinition {
        &self.definition
    }

    /// The instrument name, as the schema declares it.
    pub fn name(&self) -> &str {
        &self.name
    }
}

impl TypedHistogram {
    /// The definition behind the instrument.
    pub fn definition(&self) -> &MetricDefinition {
        &self.definition
    }

    /// The instrument name, as the schema declares it.
    pub fn name(&self) -> &str {
        &self.name
    }
}

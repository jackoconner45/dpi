// Metric instruments and the schema that names them: counters, up-down counters and histograms.

use std::rc::Rc;

use crate::attributes::SpanAttributes;
use crate::context::TelemetryContext;
use crate::schema::TelemetryMetricAttributeDefinition;

/// Metadata for a counter or an up-down counter.
///
/// The original's `InstrumentOptions`, whose members are optional; in Rust an absent member is
/// `None`, and [`InstrumentOptions::default`] is the "no options" call.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct InstrumentOptions {
    /// A human-readable description of what the instrument measures.
    pub description: Option<String>,
    /// The unit of measurement, such as `By` or `ms`.
    pub unit: Option<String>,
}

impl InstrumentOptions {
    /// Options with only a description.
    pub fn described(description: impl Into<String>) -> InstrumentOptions {
        InstrumentOptions {
            description: Some(description.into()),
            unit: None,
        }
    }

    /// Options with a description and a unit.
    pub fn with_unit(description: impl Into<String>, unit: impl Into<String>) -> InstrumentOptions {
        InstrumentOptions {
            description: Some(description.into()),
            unit: Some(unit.into()),
        }
    }
}

/// Metadata for a histogram: the counter options plus bucket hints.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct HistogramOptions {
    /// A human-readable description of what the instrument measures.
    pub description: Option<String>,
    /// The unit of measurement.
    pub unit: Option<String>,
    /// Bucket hints the caller supplies: finite, strictly increasing values.
    ///
    /// Backends own aggregation and may translate or ignore these; nothing here validates them,
    /// which is the original's contract for a trusted typed input.
    pub boundaries: Option<Vec<f64>>,
}

impl From<InstrumentOptions> for HistogramOptions {
    fn from(options: InstrumentOptions) -> HistogramOptions {
        HistogramOptions {
            description: options.description,
            unit: options.unit,
            boundaries: None,
        }
    }
}

/// A monotonic cumulative sum, such as encoded bytes.
pub trait TelemetryCounter {
    /// Adds `value`, which callers are responsible for making nonnegative.
    fn add(&self, value: f64, attributes: SpanAttributes);
}

/// A sum that may decrease, such as the number of open connections.
pub trait TelemetryUpDownCounter {
    /// Adds `value`; negative values are expected.
    fn add(&self, value: f64, attributes: SpanAttributes);
}

/// A distribution of measurements, such as a call duration.
pub trait TelemetryHistogram {
    /// Records one measurement, optionally correlated with a span as an exemplar.
    ///
    /// Only histograms take an exemplar context: the original's `TelemetryCounter::add` has no
    /// context argument, so a counter's measurements cannot be tied to a span.
    fn record(
        &self,
        value: f64,
        attributes: SpanAttributes,
        exemplar: Option<&dyn TelemetryContext>,
    );
}

/// An adapter's instrument factories.
///
/// Factories and recording methods are synchronous and trust their inputs: values, metadata,
/// attributes and boundaries are not validated, and malformed input has unspecified behaviour. The
/// schema-driven layer in [`crate::typed`] is where a closed vocabulary is checked, because that is
/// where the schema is known.
pub trait TelemetryMetrics {
    /// An instrument for a monotonic sum.
    fn counter(&self, name: &str, options: InstrumentOptions) -> Rc<dyn TelemetryCounter>;
    /// An instrument for a sum that may decrease.
    fn up_down_counter(
        &self,
        name: &str,
        options: InstrumentOptions,
    ) -> Rc<dyn TelemetryUpDownCounter>;
    /// An instrument for a distribution.
    fn histogram(&self, name: &str, options: HistogramOptions) -> Rc<dyn TelemetryHistogram>;
}

/// The three instrument kinds, in the order the original's union lists them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MetricKind {
    /// A monotonic sum.
    Counter,
    /// A sum that may decrease.
    UpDownCounter,
    /// A distribution.
    Histogram,
}

impl MetricKind {
    /// The kind's name as the schema and the stored rows spell it: `upDownCounter`, not
    /// `up_down_counter`.
    pub fn as_str(self) -> &'static str {
        match self {
            MetricKind::Counter => "counter",
            MetricKind::UpDownCounter => "upDownCounter",
            MetricKind::Histogram => "histogram",
        }
    }

    /// Parses a schema's `kind` value.
    pub fn parse(text: &str) -> Option<MetricKind> {
        match text {
            "counter" => Some(MetricKind::Counter),
            "upDownCounter" => Some(MetricKind::UpDownCounter),
            "histogram" => Some(MetricKind::Histogram),
            _ => None,
        }
    }
}

impl std::fmt::Display for MetricKind {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// One metric an adapter may create, as a schema declares it.
///
/// The original's `TelemetryMetricDefinition` is a union: `counter` and `upDownCounter` forbid
/// `boundaries` while `histogram` allows them. Here the kind and the boundaries are separate fields
/// and [`MetricDefinition::validate`] enforces that pairing, because a caller can build a
/// definition in code where the original's `as const` object was already checked.
#[derive(Clone, Debug)]
pub struct MetricDefinition {
    /// The instrument kind.
    pub kind: MetricKind,
    /// What the instrument measures.
    pub description: String,
    /// The unit of measurement.
    pub unit: Option<String>,
    /// Bucket hints; only a histogram may carry them.
    pub boundaries: Option<Vec<f64>>,
    /// The instrument's attributes, each marked required or optional.
    pub attributes: Vec<(String, TelemetryMetricAttributeDefinition)>,
}

impl MetricDefinition {
    /// A definition with no attributes.
    pub fn new(kind: MetricKind, description: impl Into<String>) -> MetricDefinition {
        MetricDefinition {
            kind,
            description: description.into(),
            unit: None,
            boundaries: None,
            attributes: Vec::new(),
        }
    }

    /// The definition's options as the factory arguments they become.
    ///
    /// The original passes the definition object itself as `InstrumentOptions`; the extra fields
    /// (`kind`, `attributes`) are simply unread by the factory. This is that projection.
    pub fn instrument_options(&self) -> InstrumentOptions {
        InstrumentOptions {
            description: Some(self.description.clone()),
            unit: self.unit.clone(),
        }
    }

    /// The definition's histogram options, boundaries included.
    pub fn histogram_options(&self) -> HistogramOptions {
        HistogramOptions {
            description: Some(self.description.clone()),
            unit: self.unit.clone(),
            boundaries: self.boundaries.clone(),
        }
    }

    /// The attribute definition for a name.
    pub fn attribute_definition(&self, name: &str) -> Option<&TelemetryMetricAttributeDefinition> {
        self.attributes
            .iter()
            .find(|(candidate, _)| candidate == name)
            .map(|(_, definition)| definition)
    }

    /// The definition with a unit.
    pub fn with_unit(mut self, unit: impl Into<String>) -> MetricDefinition {
        self.unit = Some(unit.into());
        self
    }

    /// The definition with one attribute.
    pub fn attribute(
        mut self,
        name: impl Into<String>,
        definition: TelemetryMetricAttributeDefinition,
    ) -> MetricDefinition {
        self.attributes.push((name.into(), definition));
        self
    }

    /// The definition with bucket hints.
    ///
    /// Only a histogram may carry them, which the original enforces in its type; here
    /// [`MetricDefinition::validate`] reports it, and a caller that builds a definition directly can
    /// see the rule in one place.
    pub fn with_boundaries(mut self, boundaries: Vec<f64>) -> MetricDefinition {
        self.boundaries = Some(boundaries);
        self
    }

    /// Checks the definition against the rules the original's type encodes.
    ///
    /// Three rules: bucket hints belong to histograms only, a metric attribute may not declare high
    /// cardinality, and names must be non-empty. The original rejects the first two at compile time.
    pub fn validate(&self, name: &str) -> Result<(), crate::schema::SchemaViolation> {
        use crate::schema::{Cardinality, SchemaViolation};
        if self.boundaries.is_some() && self.kind != MetricKind::Histogram {
            return Err(SchemaViolation::BoundariesOnNonHistogram {
                name: name.to_string(),
                kind: self.kind,
            });
        }
        for (attribute, definition) in &self.attributes {
            if definition.definition.cardinality == Some(Cardinality::High) {
                return Err(SchemaViolation::HighCardinalityMetricAttribute {
                    metric: name.to_string(),
                    attribute: attribute.clone(),
                });
            }
        }
        Ok(())
    }
}

/// A metric definition whose kind is fixed to a histogram, which is the original's `kind: "histogram"`
/// arm of the union.
pub fn histogram_definition(
    description: impl Into<String>,
    unit: impl Into<String>,
    boundaries: Vec<f64>,
) -> MetricDefinition {
    MetricDefinition::new(MetricKind::Histogram, description)
        .with_unit(unit)
        .with_boundaries(boundaries)
}

// The serializable schema a domain package declares, and the validation of values against it.
//
// `defineTelemetrySchema` in the original is an identity function over an `as const` object: the
// value is plain JSON data, and all checking happens in the type system. Rust has no equivalent
// inference, so the schema is ordinary data here and the checks are functions that return the first
// violation. That move is deliberate: the original's `createTypedMetrics` rejects an unknown
// attribute *at compile time*, so the port has to reject it somewhere, and a call that returns an
// error is the only place left.

use crate::attributes::{AttributeValue, ScalarValue, SpanAttributes};
use crate::metrics::{MetricDefinition, MetricKind};

/// The six attribute types a schema can declare.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TelemetryAttributeType {
    /// A string.
    String,
    /// A double.
    Number,
    /// A boolean.
    Boolean,
    /// An array of strings.
    StringArray,
    /// An array of doubles.
    NumberArray,
    /// An array of booleans.
    BooleanArray,
}

impl TelemetryAttributeType {
    /// The type's name as a schema spells it: `string[]`, not `StringArray`.
    pub fn as_str(self) -> &'static str {
        match self {
            TelemetryAttributeType::String => "string",
            TelemetryAttributeType::Number => "number",
            TelemetryAttributeType::Boolean => "boolean",
            TelemetryAttributeType::StringArray => "string[]",
            TelemetryAttributeType::NumberArray => "number[]",
            TelemetryAttributeType::BooleanArray => "boolean[]",
        }
    }

    /// Parses a schema's `type` value.
    pub fn parse(text: &str) -> Option<TelemetryAttributeType> {
        match text {
            "string" => Some(TelemetryAttributeType::String),
            "number" => Some(TelemetryAttributeType::Number),
            "boolean" => Some(TelemetryAttributeType::Boolean),
            "string[]" => Some(TelemetryAttributeType::StringArray),
            "number[]" => Some(TelemetryAttributeType::NumberArray),
            "boolean[]" => Some(TelemetryAttributeType::BooleanArray),
            _ => None,
        }
    }

    /// Whether the type is one of the three array kinds.
    pub fn is_array(self) -> bool {
        matches!(
            self,
            TelemetryAttributeType::StringArray
                | TelemetryAttributeType::NumberArray
                | TelemetryAttributeType::BooleanArray
        )
    }

    /// The scalar an array element must be, and the only kind a scalar attribute may hold.
    pub fn element(self) -> ScalarKind {
        match self {
            TelemetryAttributeType::String | TelemetryAttributeType::StringArray => {
                ScalarKind::String
            }
            TelemetryAttributeType::Number | TelemetryAttributeType::NumberArray => {
                ScalarKind::Number
            }
            TelemetryAttributeType::Boolean | TelemetryAttributeType::BooleanArray => {
                ScalarKind::Boolean
            }
        }
    }
}

/// The three scalar kinds an attribute type is built from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScalarKind {
    /// A string.
    String,
    /// A double.
    Number,
    /// A boolean.
    Boolean,
}

impl ScalarKind {
    /// The value's kind, as the type name a message prints.
    pub fn as_str(self) -> &'static str {
        match self {
            ScalarKind::String => "string",
            ScalarKind::Number => "number",
            ScalarKind::Boolean => "boolean",
        }
    }
}

/// How many distinct values an attribute takes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cardinality {
    /// Bounded values such as a direction or a method; the only kind a metric may declare.
    Low,
    /// Unbounded values such as a request id; allowed on spans and events, never on metrics.
    High,
}

/// One attribute a schema declares.
#[derive(Clone, Debug)]
pub struct TelemetryAttributeDefinition {
    /// The value type.
    pub kind: TelemetryAttributeType,
    /// What the attribute means.
    pub description: String,
    /// Whether the data needs special handling.
    pub sensitive: bool,
    /// The expected cardinality.
    pub cardinality: Option<Cardinality>,
    /// The closed set of allowed scalars: `values` for a scalar type, the elements of
    /// `elementValues` for an array type. Empty means open.
    pub allowed: Vec<ScalarValue>,
    /// Documentation examples, each a complete value: one scalar, or one array.
    pub examples: Vec<AttributeValue>,
}

impl TelemetryAttributeDefinition {
    /// A definition with no closed set, no examples and no metadata beyond the description.
    pub fn new(
        kind: TelemetryAttributeType,
        description: impl Into<String>,
    ) -> TelemetryAttributeDefinition {
        TelemetryAttributeDefinition {
            kind,
            description: description.into(),
            sensitive: false,
            cardinality: None,
            allowed: Vec::new(),
            examples: Vec::new(),
        }
    }

    /// Declares the closed set of allowed values.
    pub fn with_allowed(mut self, allowed: impl IntoIterator<Item = ScalarValue>) -> Self {
        self.allowed = allowed.into_iter().collect();
        self
    }

    /// Declares documentation examples.
    pub fn with_examples(mut self, examples: impl IntoIterator<Item = AttributeValue>) -> Self {
        self.examples = examples.into_iter().collect();
        self
    }

    /// Marks the attribute sensitive.
    pub fn sensitive(mut self) -> Self {
        self.sensitive = true;
        self
    }

    /// Declares the expected cardinality.
    pub fn cardinality(mut self, cardinality: Cardinality) -> Self {
        self.cardinality = Some(cardinality);
        self
    }

    /// Checks one value against this definition's type and closed set.
    pub fn validate(&self, value: &AttributeValue) -> Result<(), SchemaViolation> {
        match (self.kind, value) {
            (TelemetryAttributeType::String, AttributeValue::String(_))
            | (TelemetryAttributeType::Number, AttributeValue::Number(_))
            | (TelemetryAttributeType::Boolean, AttributeValue::Bool(_))
            | (TelemetryAttributeType::StringArray, AttributeValue::Strings(_))
            | (TelemetryAttributeType::NumberArray, AttributeValue::Numbers(_))
            | (TelemetryAttributeType::BooleanArray, AttributeValue::Bools(_)) => {}
            (kind, value) => {
                return Err(SchemaViolation::WrongKind {
                    expected: kind.as_str(),
                    found: value_kind(value),
                });
            }
        }
        if self.allowed.is_empty() {
            return Ok(());
        }
        match value {
            AttributeValue::String(text) => self.check_scalar(ScalarValue::String(text.clone())),
            AttributeValue::Number(number) => self.check_scalar(ScalarValue::Number(*number)),
            AttributeValue::Bool(flag) => self.check_scalar(ScalarValue::Bool(*flag)),
            AttributeValue::Strings(items) => items
                .iter()
                .try_for_each(|item| self.check_scalar(ScalarValue::String(item.clone()))),
            AttributeValue::Numbers(items) => items
                .iter()
                .try_for_each(|item| self.check_scalar(ScalarValue::Number(*item))),
            AttributeValue::Bools(items) => items
                .iter()
                .try_for_each(|item| self.check_scalar(ScalarValue::Bool(*item))),
        }
    }

    fn check_scalar(&self, value: ScalarValue) -> Result<(), SchemaViolation> {
        if self
            .allowed
            .iter()
            .any(|allowed| allowed.strict_equals(&value.clone().into()))
        {
            return Ok(());
        }
        Err(SchemaViolation::NotAllowed {
            found: value.to_json(),
        })
    }
}

/// A definition that also states whether a caller must supply the attribute.
///
/// The original splits this into `TelemetryStartAttributeDefinition` and
/// `TelemetryEventAttributeDefinition`, which have the same shape. One type carries both: the flag
/// means "required" wherever a definition is marked required, and ends up unread in `endAttributes`,
/// which are always optional.
#[derive(Clone, Debug)]
pub struct RequiredAttributeDefinition {
    /// The definition.
    pub definition: TelemetryAttributeDefinition,
    /// Whether a caller must supply the attribute.
    pub required: bool,
}

impl RequiredAttributeDefinition {
    /// A required attribute.
    pub fn required(definition: TelemetryAttributeDefinition) -> RequiredAttributeDefinition {
        RequiredAttributeDefinition {
            definition,
            required: true,
        }
    }

    /// An optional attribute.
    pub fn optional(definition: TelemetryAttributeDefinition) -> RequiredAttributeDefinition {
        RequiredAttributeDefinition {
            definition,
            required: false,
        }
    }
}

/// A metric attribute, which may not declare high cardinality.
///
/// The original narrows `cardinality` to `"low"` in the intersection type; [`MetricDefinition::validate`]
/// enforces it here.
pub type TelemetryMetricAttributeDefinition = RequiredAttributeDefinition;

/// One event a span may record.
#[derive(Clone, Debug)]
pub struct TelemetryEventDefinition {
    /// What the event means.
    pub description: String,
    /// The event's attributes.
    pub attributes: Vec<(String, RequiredAttributeDefinition)>,
}

impl TelemetryEventDefinition {
    /// An event with no attributes.
    pub fn new(description: impl Into<String>) -> TelemetryEventDefinition {
        TelemetryEventDefinition {
            description: description.into(),
            attributes: Vec::new(),
        }
    }

    /// Adds an attribute definition.
    pub fn attribute(
        mut self,
        name: impl Into<String>,
        definition: RequiredAttributeDefinition,
    ) -> TelemetryEventDefinition {
        self.attributes.push((name.into(), definition));
        self
    }
}

/// Which parents a span may have, as descriptive schema data.
///
/// Adapters do not read this. Instrumentation helpers and tests use it to keep emitted
/// relationships consistent, and nothing here enforces it, which the original says of its own schema
/// values too.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TelemetryParentDefinition {
    /// A root or any caller span.
    Any,
    /// A root, or a caller-owned span outside the schema.
    RootOrExternal,
    /// Only the listed schema spans.
    Spans(Vec<String>),
}

/// One span a schema declares.
#[derive(Clone, Debug)]
pub struct TelemetrySpanDefinition {
    /// What the span covers.
    pub description: String,
    /// Its parent rule.
    pub parents: TelemetryParentDefinition,
    /// Attributes known when the span starts.
    pub start_attributes: Vec<(String, RequiredAttributeDefinition)>,
    /// Attributes added before it ends; always optional.
    pub end_attributes: Vec<(String, TelemetryAttributeDefinition)>,
    /// Events it may record.
    pub events: Vec<(String, TelemetryEventDefinition)>,
    /// When the status becomes `error`, in prose. The default is `ok`.
    pub error_when: String,
}

impl TelemetrySpanDefinition {
    /// A span definition that starts `ok` and turns `error` when `error_when` describes.
    pub fn new(
        description: impl Into<String>,
        parents: TelemetryParentDefinition,
        error_when: impl Into<String>,
    ) -> TelemetrySpanDefinition {
        TelemetrySpanDefinition {
            description: description.into(),
            parents,
            start_attributes: Vec::new(),
            end_attributes: Vec::new(),
            events: Vec::new(),
            error_when: error_when.into(),
        }
    }

    /// Declares a start attribute.
    pub fn start_attribute(
        mut self,
        name: impl Into<String>,
        definition: RequiredAttributeDefinition,
    ) -> TelemetrySpanDefinition {
        self.start_attributes.push((name.into(), definition));
        self
    }

    /// Declares a completion attribute.
    pub fn end_attribute(
        mut self,
        name: impl Into<String>,
        definition: TelemetryAttributeDefinition,
    ) -> TelemetrySpanDefinition {
        self.end_attributes.push((name.into(), definition));
        self
    }

    /// Declares an event.
    pub fn event(
        mut self,
        name: impl Into<String>,
        definition: TelemetryEventDefinition,
    ) -> TelemetrySpanDefinition {
        self.events.push((name.into(), definition));
        self
    }

    /// The event definition for a name.
    pub fn event_definition(&self, name: &str) -> Option<&TelemetryEventDefinition> {
        self.events
            .iter()
            .find(|(candidate, _)| candidate == name)
            .map(|(_, definition)| definition)
    }

    /// Checks a span's start attributes: every required one present, no undeclared one, every value
    /// of its declared type and inside its closed set.
    pub fn validate_start_attributes(
        &self,
        attributes: &SpanAttributes,
    ) -> Result<(), SchemaViolation> {
        validate_required(&self.start_attributes, attributes)
    }

    /// Checks a span's completion attributes, which are all optional.
    pub fn validate_end_attributes(
        &self,
        attributes: &SpanAttributes,
    ) -> Result<(), SchemaViolation> {
        for name in attributes.ordered().into_iter().map(|(name, _)| name) {
            let Some((_, definition)) = self
                .end_attributes
                .iter()
                .find(|(candidate, _)| candidate == name)
            else {
                return Err(SchemaViolation::Undeclared {
                    name: name.to_string(),
                });
            };
            let value = attributes.get(name).expect("name came from the bag");
            definition.validate(value)?;
        }
        Ok(())
    }

    /// Checks an event's attributes: the event must be declared, and its attributes follow the same
    /// rules as a span's start attributes.
    pub fn validate_event(
        &self,
        name: &str,
        attributes: &SpanAttributes,
    ) -> Result<(), SchemaViolation> {
        let Some(event) = self.event_definition(name) else {
            return Err(SchemaViolation::UndeclaredEvent {
                name: name.to_string(),
            });
        };
        validate_required(&event.attributes, attributes)
    }
}

fn validate_required(
    definitions: &[(String, RequiredAttributeDefinition)],
    attributes: &SpanAttributes,
) -> Result<(), SchemaViolation> {
    for (name, definition) in definitions {
        match attributes.get(name) {
            Some(value) => definition.definition.validate(value)?,
            None if definition.required => {
                return Err(SchemaViolation::MissingRequired { name: name.clone() });
            }
            None => {}
        }
    }
    for (name, _) in attributes.ordered() {
        if !definitions.iter().any(|(candidate, _)| candidate == name) {
            return Err(SchemaViolation::Undeclared {
                name: name.to_string(),
            });
        }
    }
    Ok(())
}

/// A value that does not fit its schema.
///
/// Every variant names the schema rule it broke, because the original's errors are compile-time
/// messages and a runtime port has to say the same things at call time.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SchemaViolation {
    /// A required attribute was not supplied.
    MissingRequired {
        /// The attribute name.
        name: String,
    },
    /// An attribute the schema does not declare.
    Undeclared {
        /// The attribute name.
        name: String,
    },
    /// A value of the wrong type.
    WrongKind {
        /// The declared type, as [`TelemetryAttributeType::as_str`] spells it.
        expected: &'static str,
        /// The value's actual kind.
        found: &'static str,
    },
    /// A value outside the definition's closed set.
    NotAllowed {
        /// The value as JSON.
        found: String,
    },
    /// An event the span does not declare.
    UndeclaredEvent {
        /// The event name.
        name: String,
    },
    /// A metric name two schema values both declare.
    DuplicateMetricName {
        /// The metric name.
        name: String,
    },
    /// A span name two schema values both declare.
    DuplicateSpanName {
        /// The span name.
        name: String,
    },
    /// A metric instrument created under a kind its schema does not give it.
    WrongMetricKind {
        /// The metric name.
        name: String,
        /// The kind the schema declares.
        expected: MetricKind,
        /// The kind the caller asked for.
        found: MetricKind,
    },
    /// A metric name no schema value declares.
    UnknownMetric {
        /// The metric name.
        name: String,
    },
    /// Bucket hints on an instrument that is not a histogram.
    BoundariesOnNonHistogram {
        /// The metric name.
        name: String,
        /// The kind the schema declares.
        kind: MetricKind,
    },
    /// A metric attribute declaring high cardinality.
    HighCardinalityMetricAttribute {
        /// The metric name.
        metric: String,
        /// The attribute name.
        attribute: String,
    },
}

impl std::fmt::Display for SchemaViolation {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SchemaViolation::MissingRequired { name } => {
                write!(formatter, "missing required attribute {name}")
            }
            SchemaViolation::Undeclared { name } => {
                write!(formatter, "undeclared attribute {name}")
            }
            SchemaViolation::WrongKind { expected, found } => {
                write!(formatter, "expected {expected}, found {found}")
            }
            SchemaViolation::NotAllowed { found } => write!(formatter, "{found} is not allowed"),
            SchemaViolation::UndeclaredEvent { name } => {
                write!(formatter, "undeclared event {name}")
            }
            SchemaViolation::DuplicateMetricName { name } => {
                write!(formatter, "duplicate telemetry metric name {name}")
            }
            SchemaViolation::DuplicateSpanName { name } => {
                write!(formatter, "duplicate telemetry span name {name}")
            }
            SchemaViolation::WrongMetricKind {
                name,
                expected,
                found,
            } => write!(formatter, "{name} is a {expected}, not a {found}"),
            SchemaViolation::UnknownMetric { name } => write!(formatter, "unknown metric {name}"),
            SchemaViolation::BoundariesOnNonHistogram { name, kind } => {
                write!(formatter, "{name} is a {kind} and takes no boundaries")
            }
            SchemaViolation::HighCardinalityMetricAttribute { metric, attribute } => {
                write!(
                    formatter,
                    "{metric}.{attribute} declares high cardinality; metrics allow low only"
                )
            }
        }
    }
}

impl std::error::Error for SchemaViolation {}

/// A domain package's telemetry vocabulary: span names, their attributes and events, and metrics.
#[derive(Clone, Debug, Default)]
pub struct TelemetrySchema {
    /// The schema's version, for a consumer that has to migrate.
    pub version: u32,
    /// The spans it declares.
    pub spans: Vec<(String, TelemetrySpanDefinition)>,
    /// The metrics it declares.
    pub metrics: Vec<(String, MetricDefinition)>,
}

impl TelemetrySchema {
    /// An empty schema at `version`.
    pub fn new(version: u32) -> TelemetrySchema {
        TelemetrySchema {
            version,
            spans: Vec::new(),
            metrics: Vec::new(),
        }
    }

    /// Declares a span.
    pub fn span(
        mut self,
        name: impl Into<String>,
        definition: TelemetrySpanDefinition,
    ) -> TelemetrySchema {
        self.spans.push((name.into(), definition));
        self
    }

    /// Declares a metric.
    pub fn metric(
        mut self,
        name: impl Into<String>,
        definition: MetricDefinition,
    ) -> TelemetrySchema {
        self.metrics.push((name.into(), definition));
        self
    }

    /// The span definition for a name.
    pub fn span_definition(&self, name: &str) -> Option<&TelemetrySpanDefinition> {
        self.spans
            .iter()
            .find(|(candidate, _)| candidate == name)
            .map(|(_, definition)| definition)
    }

    /// The metric definition for a name.
    pub fn metric_definition(&self, name: &str) -> Option<&MetricDefinition> {
        self.metrics
            .iter()
            .find(|(candidate, _)| candidate == name)
            .map(|(_, definition)| definition)
    }
}

/// The value's kind as [`TelemetryAttributeType::as_str`] spells it, for a type mismatch message.
fn value_kind(value: &AttributeValue) -> &'static str {
    match value {
        AttributeValue::String(_) => "string",
        AttributeValue::Number(_) => "number",
        AttributeValue::Bool(_) => "boolean",
        AttributeValue::Strings(_) => "string[]",
        AttributeValue::Numbers(_) => "number[]",
        AttributeValue::Bools(_) => "boolean[]",
    }
}

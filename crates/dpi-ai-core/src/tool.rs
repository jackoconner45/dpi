// Tool declarations: what the model may call.
//
// `Tool` carries a JSON Schema for its arguments. The original types `parameters` as any object and
// documents three producers (dpi-schema builders, TypeBox, a plain JSON Schema); the schema is data
// the provider sends verbatim, so it is a [`JsonObject`] here rather than a modelled type. Keeping
// it as a JSON object also preserves key order and number text inside the schema.

use serde::{Deserialize, Serialize};

use crate::extra::Extra;
use crate::json::JsonObject;

/// A tool the model may call.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Tool {
    /// The tool's name.
    pub name: String,
    /// What the tool does, shown to the model.
    pub description: String,
    /// JSON Schema of the arguments.
    pub parameters: JsonObject,
    /// Optional provider-side constrained sampling.
    ///
    /// `false | ConstrainedSamplingConfig`: `false` and an absent field both mean "not constrained",
    /// but they are distinct values on the wire and in stored declarations, so both are kept.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub constrained_sampling: Option<ConstrainedSampling>,
    /// Fields this crate does not name, retained for round-tripping.
    #[serde(flatten)]
    pub extra: Extra,
}

impl Tool {
    /// A declaration with no constrained sampling.
    #[must_use]
    pub fn new(
        name: impl Into<String>,
        description: impl Into<String>,
        parameters: JsonObject,
    ) -> Self {
        Self {
            name: name.into(),
            description: description.into(),
            parameters,
            constrained_sampling: None,
            extra: Extra::new(),
        }
    }
}

/// `constrainedSampling`: `false | ConstrainedSamplingConfig`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ConstrainedSampling {
    /// Explicitly disabled.
    Disabled(bool),
    /// A constraint the provider should apply.
    Config(ConstrainedSamplingConfig),
}

/// A provider-side constrained sampling config for a tool.
///
/// The `json_schema` form roughly maps to `strict` in APIs that implement it through
/// json-schema-constrained sampling; the `grammar` form carries provider-specific encodings of the
/// same intended language.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ConstrainedSamplingConfig {
    /// JSON-schema constrained sampling.
    #[serde(rename = "json_schema")]
    JsonSchema {
        /// `"prefer"` asks, `"require"` demands.
        strict: SchemaStrictness,
        /// Fields this crate does not name, retained for round-tripping.
        #[serde(flatten)]
        extra: Extra,
    },
    /// Grammar-constrained sampling.
    Grammar {
        /// One encoding per supported grammar format.
        variants: GrammarVariants,
        /// Fields this crate does not name, retained for round-tripping.
        #[serde(flatten)]
        extra: Extra,
    },
}

/// `strict` of a [`ConstrainedSamplingConfig::JsonSchema`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SchemaStrictness {
    /// Ask for strict sampling.
    Prefer,
    /// Demand strict sampling.
    Require,
}

/// `GrammarVariants`: `Partial<Record<GrammarFormat, string>>`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct GrammarVariants {
    /// The openai_lark grammar, if given.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub openai_lark: Option<String>,
    /// The openai_regex grammar, if given.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub openai_regex: Option<String>,
    /// Fields this crate does not name, retained for round-tripping.
    #[serde(flatten)]
    pub extra: Extra,
}

/// `GrammarFormat`: the encodings `GrammarVariants` can hold.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum GrammarFormat {
    /// `"openai_lark"`.
    #[serde(rename = "openai_lark")]
    OpenAiLark,
    /// `"openai_regex"`.
    #[serde(rename = "openai_regex")]
    OpenAiRegex,
}

/// A tool removed from the set, `ToolReference`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolReference {
    /// The tool's name.
    pub name: String,
    /// Fields this crate does not name, retained for round-tripping.
    #[serde(flatten)]
    pub extra: Extra,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn schema() -> JsonObject {
        let mut properties = JsonObject::new();
        properties.insert("path", serde_json::json!({"type": "string"}));
        let mut schema = JsonObject::new();
        schema.insert("type", "object");
        schema.insert("properties", properties);
        schema.insert("required", serde_json::json!(["path"]));
        schema
    }

    #[test]
    fn a_tool_declaration_keeps_the_schema_verbatim() {
        let tool = Tool::new("read", "Read a file", schema());
        assert_eq!(
            serde_json::to_string(&tool).unwrap(),
            r#"{"name":"read","description":"Read a file","parameters":{"type":"object","properties":{"path":{"type":"string"}},"required":["path"]}}"#
        );
    }

    #[test]
    fn constrained_sampling_distinguishes_false_from_a_config() {
        let disabled: ConstrainedSampling = serde_json::from_str("false").unwrap();
        assert_eq!(disabled, ConstrainedSampling::Disabled(false));
        let grammar: ConstrainedSampling =
            serde_json::from_str(r#"{"type":"grammar","variants":{"openai_lark":"start: x"}}"#)
                .unwrap();
        assert_eq!(
            serde_json::to_string(&grammar).unwrap(),
            r#"{"type":"grammar","variants":{"openai_lark":"start: x"}}"#
        );
        let schema_config: ConstrainedSampling =
            serde_json::from_str(r#"{"type":"json_schema","strict":"require"}"#).unwrap();
        assert_eq!(
            serde_json::to_string(&schema_config).unwrap(),
            r#"{"type":"json_schema","strict":"require"}"#
        );
    }

    #[test]
    fn grammar_variants_omit_absent_formats() {
        let variants = GrammarVariants {
            openai_regex: Some("[a-z]+".to_string()),
            ..GrammarVariants::default()
        };
        assert_eq!(
            serde_json::to_string(&variants).unwrap(),
            r#"{"openai_regex":"[a-z]+"}"#
        );
    }

    #[test]
    fn ordered_map_is_usable_for_named_sections() {
        // `SystemMessage.sections` is `Record<string, string | null>`: an ordered map of options.
        let mut sections: crate::json::OrderedMap<Option<String>> = crate::json::OrderedMap::new();
        sections.insert("rules", Some("be brief".to_string()));
        sections.insert("gone", None);
        assert_eq!(
            serde_json::to_string(&sections).unwrap(),
            r#"{"rules":"be brief","gone":null}"#
        );
    }
}

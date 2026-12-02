// dpi-ai's model configuration schemas, as the schema values `models.json` is checked against.
//
// `core/dpi-ai-schemas.ts` does one thing: it re-exports `@earendil-works/pi-ai`'s model schemas
// through `Type.Unsafe`, so a document written for `ModelsConfigSchema` can be typed as
// `Static<typeof ModelCostSchema>` and checked by the same schema. Nothing in it is a rule of its
// own; the rules are `providers/model-schema.ts`'s.
//
// The port keeps the shape [`crate::settings_schema`] uses: each schema is a value
// ([`model_cost_schema`] and friends), and [`crate::typebox`] checks a document against it with
// TypeBox's keyword set. The Rust types those schemas describe already exist in `dpi_ai_core`
// (`ModelCost`, `ModelInputLimits`, `ModelPromptCache`, `ModelThinkingLevel`, `ThinkingLevelMap`),
// so a caller that validates a document builds those structs rather than a second copy of it.
//
// ## The one deviation: `ProviderCompatSchema`
//
// `providers/compat-schema.ts` is a 742-line superset: every API's compat fields merged into one
// open object, each with its own default and description. `dpi-ai-core` models `Model.compat` as an
// open `JsonObject`, because Rust cannot select a compat shape from the `api` string (see that
// crate's `model.rs` docs), and [`crate::model_config`] already checks that subtree as "an object;
// its members are not checked here". [`provider_compat_schema`] is therefore the open object the
// original states, without the member descriptions. A wrongly typed compat member is accepted at
// load time and reported when a request is built, which is the behaviour `model_config.rs`
// documents.

use dpi_ai_core::JsonValue;

use crate::typebox::{self, Property, Schema, optional, required};

/// `MODEL_THINKING_LEVELS`: `"off"` plus every reasoning level, in the order `ModelThinkingLevel`
/// states them.
///
/// Written out rather than derived because a `Schema::enumeration` needs `&'static str` values at
/// build time; [`model_thinking_level_schema`] and `dpi_ai_core::ModelThinkingLevel`'s `serde`
/// renames are what the oracle compares separately, so a divergence fails a test rather than
/// silently loading a document into a level the type cannot hold.
pub const MODEL_THINKING_LEVELS: [&str; 7] =
    ["off", "minimal", "low", "medium", "high", "xhigh", "max"];

/// `MODEL_INPUT_MODALITIES`, in the order `ModelInputModality` states them.
pub const MODEL_INPUT_MODALITIES: [&str; 2] = ["text", "image"];

/// `ProviderCompatSchema`: every API's compat fields in one open object.
///
/// See the module docs for why this is not the original's 742-line superset, and why it is open:
/// a compat member is a provider-specific override, so a newer member must load rather than be
/// rejected.
#[must_use]
pub fn provider_compat_schema() -> Schema {
    Schema::open_object(Vec::new()).described("Provider and model compatibility overrides.")
}

/// `ModelCostSchema`: the four rates every model entry states, plus optional request-wide tiers.
#[must_use]
pub fn model_cost_schema() -> Schema {
    Schema::object(cost_properties(true))
}

/// `PartialModelCostSchema`: `ModelCostSchema` with every field optional, for a model override that
/// changes some of the rates.
///
/// The original builds it by deleting the schema's `required` member
/// (`withoutRequired(ModelCostJsonSchema)`), which is exactly "the same members, none required".
#[must_use]
pub fn partial_model_cost_schema() -> Schema {
    Schema::object(cost_properties(false))
}

/// `ModelInputLimitsSchema`: provider request limits and the image preprocessing metadata.
#[must_use]
pub fn model_input_limits_schema() -> Schema {
    Schema::object(vec![
        optional(
            "maxRequestBytes",
            Schema::integer()
                .minimum(1.0)
                .described("Maximum serialized provider request size in bytes."),
        ),
        optional("images", model_image_input_limits_schema()),
    ])
}

/// `ModelPromptCacheSchema`: best-effort cache lifetime per retention tier, in seconds.
#[must_use]
pub fn model_prompt_cache_schema() -> Schema {
    Schema::object(vec![
        optional("short", Schema::number().exclusive_minimum(0.0)),
        optional("long", Schema::number().exclusive_minimum(0.0)),
    ])
    .described(
        "Best-effort prompt cache lifetime in seconds for the short and long retention tiers. dpi warms only tiers with a known lifetime.",
    )
}

/// `ModelThinkingLevelSchema`: the accepted levels as a string `enum`.
#[must_use]
pub fn model_thinking_level_schema() -> Schema {
    Schema::enumeration(MODEL_THINKING_LEVELS.to_vec())
}

/// `ModelInputModalitySchema`: `["text", "image"]` as a string `enum`.
#[must_use]
pub fn model_input_modality_schema() -> Schema {
    Schema::enumeration(MODEL_INPUT_MODALITIES.to_vec())
}

/// `ThinkingLevelMapSchema`: the provider value sent for each level, `null` to hide it.
#[must_use]
pub fn thinking_level_map_schema() -> Schema {
    Schema::object(
        MODEL_THINKING_LEVELS
            .iter()
            .map(|level| optional(level, Schema::union(vec![Schema::string(), Schema::null()])))
            .collect(),
    )
    .described(
        "Provider value sent for each thinking level. A string is sent to the provider; null hides the level. Levels left out use the provider's default value for off through high; xhigh and max are opt-in and only offered when mapped to a string.",
    )
}

/// The schema as `JSON.stringify` writes it.
///
/// These schemas are dpi-schema's, not TypeBox's, so an object's `properties` is written before its
/// `required` (see [`typebox::MemberOrder`]). Reading them through
/// [`typebox::to_json_schema_ordered`] with [`MemberOrder::PropertiesFirst`] reproduces the
/// original's bytes; [`typebox::to_json_schema`] would write `required` first and differ.
#[must_use]
pub fn to_json_schema(schema: &Schema) -> JsonValue {
    typebox::to_json_schema_ordered(schema, typebox::MemberOrder::PropertiesFirst)
}

/// `Compile(schema).Check(value)`, for a caller that needs only the verdict.
///
/// `crate::typebox::check` is the engine; this exists because every caller of a schema here asks
/// that one question, and the schema modules read better with it in scope.
#[must_use]
pub fn check(schema: &Schema, value: &JsonValue) -> bool {
    typebox::check(schema, value)
}

/// `ModelImageInputLimitsSchema`, which only [`model_input_limits_schema`] uses.
fn model_image_input_limits_schema() -> Schema {
    Schema::object(vec![
        optional(
            "resize",
            Schema::object(vec![
                optional("maxWidth", Schema::integer().minimum(1.0)),
                optional("maxHeight", Schema::integer().minimum(1.0)),
                optional(
                    "maxBytes",
                    Schema::integer()
                        .minimum(1.0)
                        .described("Maximum base64-encoded payload size in bytes."),
                ),
                optional("jpegQuality", Schema::integer().minimum(1.0).maximum(100.0)),
            ])
            .described(
                "Cache-safe resize profile applied before a new image enters conversation history.",
            ),
        ),
        optional(
            "maxPerMessage",
            Schema::integer()
                .minimum(1.0)
                .described("Maximum images accepted in one provider message."),
        ),
        optional(
            "maxPerRequest",
            Schema::integer()
                .minimum(1.0)
                .described("Maximum images accepted across one provider request."),
        ),
    ])
}

/// The cost entry's members: four rates, then `tiers`; `required_rates` decides which of them an
/// entry must state, which is the whole difference between the full and the partial schema.
fn cost_properties(required_rates: bool) -> Vec<Property> {
    let rate = |name: &'static str, description: &'static str| {
        let schema = Schema::number().described(description);
        if required_rates {
            required(name, schema)
        } else {
            optional(name, schema)
        }
    };
    vec![
        rate("input", "Input cost in USD per million tokens."),
        rate("output", "Output cost in USD per million tokens."),
        rate("cacheRead", "Cache-read cost in USD per million tokens."),
        rate("cacheWrite", "Cache-write cost in USD per million tokens."),
        optional(
            "tiers",
            Schema::array(Schema::object(vec![
                required(
                    "inputTokensAbove",
                    Schema::number().described(
                        "Use this tier when total request input exceeds this token count.",
                    ),
                ),
                required(
                    "input",
                    Schema::number().described("Input cost in USD per million tokens."),
                ),
                required(
                    "output",
                    Schema::number().described("Output cost in USD per million tokens."),
                ),
                required(
                    "cacheRead",
                    Schema::number().described("Cache-read cost in USD per million tokens."),
                ),
                required(
                    "cacheWrite",
                    Schema::number().described("Cache-write cost in USD per million tokens."),
                ),
            ]))
            .described(
                "Request-wide pricing tiers. The highest matching input threshold applies to the full request.",
            ),
        ),
    ]
}

#[cfg(test)]
mod tests {
    use dpi_ai_core::{ModelInputModality, ModelThinkingLevel};

    use super::*;

    fn value(text: &str) -> JsonValue {
        JsonValue::parse(text).expect("the test text is JSON")
    }

    #[test]
    fn a_cost_entry_needs_all_four_rates() {
        assert!(check(
            &model_cost_schema(),
            &value(r#"{"input":1,"output":2,"cacheRead":0,"cacheWrite":0}"#)
        ));
        assert!(!check(
            &model_cost_schema(),
            &value(r#"{"input":1,"output":2,"cacheRead":0}"#)
        ));
        // A tier is a closed object with all five of its members.
        assert!(check(
            &model_cost_schema(),
            &value(
                r#"{"input":1,"output":2,"cacheRead":0,"cacheWrite":0,"tiers":[{"inputTokensAbove":3,"input":1,"output":2,"cacheRead":0,"cacheWrite":0}]}"#
            )
        ));
        assert!(!check(
            &model_cost_schema(),
            &value(
                r#"{"input":1,"output":2,"cacheRead":0,"cacheWrite":0,"tiers":[{"input":1,"output":2,"cacheRead":0,"cacheWrite":0}]}"#
            )
        ));
    }

    #[test]
    fn a_partial_cost_override_may_state_only_the_rate_it_changes() {
        assert!(check(
            &partial_model_cost_schema(),
            &value(r#"{"input":3}"#)
        ));
        assert!(check(&partial_model_cost_schema(), &value("{}")));
        assert!(!check(
            &partial_model_cost_schema(),
            &value(r#"{"input":"3"}"#)
        ));
    }

    #[test]
    fn the_thinking_level_map_accepts_a_string_null_or_absence_per_level() {
        let schema = thinking_level_map_schema();
        assert!(check(
            &schema,
            &value(r#"{"off":"none","max":null,"low":"low"}"#)
        ));
        assert!(!check(&schema, &value(r#"{"off":3}"#)));
    }

    #[test]
    fn the_levels_and_modalities_are_the_core_types_wire_spellings() {
        // `dpi_ai_core`'s own `serde` renames are the contract; if one of these two tables drifted,
        // a document would validate into a value the type cannot hold.
        let levels: Vec<String> = [
            ModelThinkingLevel::Off,
            ModelThinkingLevel::Minimal,
            ModelThinkingLevel::Low,
            ModelThinkingLevel::Medium,
            ModelThinkingLevel::High,
            ModelThinkingLevel::Xhigh,
            ModelThinkingLevel::Max,
        ]
        .iter()
        .map(|level| {
            serde_json::to_value(level)
                .expect("a thinking level serialises")
                .as_str()
                .expect("a thinking level writes a string")
                .to_owned()
        })
        .collect();
        assert_eq!(levels, MODEL_THINKING_LEVELS.to_vec());

        let modalities: Vec<String> = [ModelInputModality::Text, ModelInputModality::Image]
            .iter()
            .map(|modality| {
                serde_json::to_value(modality)
                    .expect("a modality serialises")
                    .as_str()
                    .expect("a modality writes a string")
                    .to_owned()
            })
            .collect();
        assert_eq!(modalities, MODEL_INPUT_MODALITIES.to_vec());

        // And the schema's `enum` is the same list, in full.
        let schema = to_json_schema(&model_thinking_level_schema());
        let recorded: Vec<String> = schema
            .get("enum")
            .and_then(JsonValue::as_array)
            .expect("the schema enumerates the levels")
            .iter()
            .map(|entry| {
                entry
                    .as_str()
                    .expect("an enum member is a string")
                    .to_owned()
            })
            .collect();
        assert_eq!(recorded, MODEL_THINKING_LEVELS.to_vec());
    }

    #[test]
    fn input_limits_require_whole_numbers() {
        let schema = model_input_limits_schema();
        assert!(check(&schema, &value(r#"{"maxRequestBytes":1024}"#)));
        assert!(!check(&schema, &value(r#"{"maxRequestBytes":1.5}"#)));
        assert!(check(
            &schema,
            &value(r#"{"images":{"resize":{"maxWidth":100,"jpegQuality":80},"maxPerRequest":4}}"#)
        ));
    }

    #[test]
    fn the_compat_schema_is_an_open_object() {
        let schema = provider_compat_schema();
        assert!(check(&schema, &value(r#"{"supportsStrictMode":true}"#)));
        assert!(check(&schema, &value("{}")));
        assert!(!check(&schema, &value("[]")));
    }
}

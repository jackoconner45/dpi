// Model metadata schemas: `providers/model-schema.ts`.
//
// The constant lists (`THINKING_LEVELS`, modalities, retentions) and the JSON Schema documents that
// validate model catalog entries. The TypeScript types (`ThinkingLevel`, `ModelCost`, ...) already
// exist as Rust types in `dpi-ai-core`; this module is the schema half: the same constraints as
// `serde_json::Value` documents built with [`crate::schema_builders`], with every description
// carried over so generated documentation matches.

use serde_json::Value;

use crate::schema_builders::{
    array_schema, enum_schema, null_schema, num_schema, open_object, str_schema, union_schema,
};

/// `THINKING_LEVELS`, weakest first.
pub const THINKING_LEVELS: &[&str] = &["minimal", "low", "medium", "high", "xhigh", "max"];
/// `MODEL_THINKING_LEVELS`: `off` plus the thinking levels.
pub const MODEL_THINKING_LEVELS: &[&str] =
    &["off", "minimal", "low", "medium", "high", "xhigh", "max"];
/// `MODEL_INPUT_MODALITIES`.
pub const MODEL_INPUT_MODALITIES: &[&str] = &["text", "image"];
/// `CACHE_RETENTIONS`.
pub const CACHE_RETENTIONS: &[&str] = &["none", "short", "long"];
/// `MODEL_PROMPT_CACHE_RETENTIONS`.
pub const MODEL_PROMPT_CACHE_RETENTIONS: &[&str] = &["short", "long"];

/// `ThinkingLevelSchema`.
#[must_use]
pub fn thinking_level_schema() -> Value {
    enum_schema(THINKING_LEVELS, None)
}

/// `ModelThinkingLevelSchema`.
#[must_use]
pub fn model_thinking_level_schema() -> Value {
    enum_schema(MODEL_THINKING_LEVELS, None)
}

/// `ModelInputModalitySchema`.
#[must_use]
pub fn model_input_modality_schema() -> Value {
    enum_schema(MODEL_INPUT_MODALITIES, None)
}

/// `CacheRetentionSchema`.
#[must_use]
pub fn cache_retention_schema() -> Value {
    enum_schema(CACHE_RETENTIONS, None)
}

/// `ThinkingLevelMapSchema`.
#[must_use]
pub fn thinking_level_map_schema() -> Value {
    let value = union_schema(
        vec![str_schema(None, None, None), null_schema()],
        None,
        None,
    );
    let levels = ["off", "minimal", "low", "medium", "high", "xhigh", "max"];
    open_object(
        levels.iter().map(|level| (*level, value.clone())).collect(),
        Some(
            "Provider value sent for each thinking level. A string is sent to the provider; null hides the level. Levels left out use the provider's default value for off through high; xhigh and max are opt-in and only offered when mapped to a string.",
        ),
        true,
    )
}

fn cost_rates_properties() -> Vec<(&'static str, Value)> {
    vec![
        (
            "input",
            num_schema(
                false,
                None,
                None,
                false,
                Some("Input cost in USD per million tokens."),
                None,
            ),
        ),
        (
            "output",
            num_schema(
                false,
                None,
                None,
                false,
                Some("Output cost in USD per million tokens."),
                None,
            ),
        ),
        (
            "cacheRead",
            num_schema(
                false,
                None,
                None,
                false,
                Some("Cache-read cost in USD per million tokens."),
                None,
            ),
        ),
        (
            "cacheWrite",
            num_schema(
                false,
                None,
                None,
                false,
                Some("Cache-write cost in USD per million tokens."),
                None,
            ),
        ),
    ]
}

/// `ModelCostRatesSchema`.
#[must_use]
pub fn model_cost_rates_schema() -> Value {
    open_object(cost_rates_properties(), None, true)
}

/// `ModelCostTierSchema`.
#[must_use]
pub fn model_cost_tier_schema() -> Value {
    let mut properties = vec![(
        "inputTokensAbove",
        num_schema(
            false,
            None,
            None,
            false,
            Some("Use this tier when total request input exceeds this token count."),
            None,
        ),
    )];
    properties.extend(cost_rates_properties());
    open_object(properties, None, true)
}

/// `ModelCostSchema`.
#[must_use]
pub fn model_cost_schema() -> Value {
    let mut properties = cost_rates_properties();
    properties.push((
        "tiers",
        array_schema(
            model_cost_tier_schema(),
            Some("Request-wide pricing tiers. The highest matching input threshold applies to the full request."),
        ),
    ));
    // `tiers` is optional: wrap so absence validates. The original marks it `opt`.
    let tiers = properties.pop().expect("tiers");
    let optional_tiers = union_schema(vec![tiers.1, null_schema()], None, None);
    properties.push((tiers.0, optional_tiers));
    open_object(properties, None, true)
}

/// `ModelPromptCacheSchema`.
#[must_use]
pub fn model_prompt_cache_schema() -> Value {
    let lifetime = |description: Option<&str>| {
        union_schema(
            vec![
                num_schema(false, None, None, true, description, None),
                null_schema(),
            ],
            None,
            None,
        )
    };
    open_object(
        vec![("short", lifetime(None)), ("long", lifetime(None))],
        Some(
            "Best-effort prompt cache lifetime in seconds for the short and long retention tiers. dpi warms only tiers with a known lifetime.",
        ),
        true,
    )
}

/// `ModelImageResizeOptionsSchema`.
#[must_use]
pub fn model_image_resize_options_schema() -> Value {
    open_object(
        vec![
            (
                "maxWidth",
                num_schema(true, Some(1.0), None, false, None, None),
            ),
            (
                "maxHeight",
                num_schema(true, Some(1.0), None, false, None, None),
            ),
            (
                "maxBytes",
                num_schema(
                    true,
                    Some(1.0),
                    None,
                    false,
                    Some("Maximum base64-encoded payload size in bytes."),
                    None,
                ),
            ),
            (
                "jpegQuality",
                num_schema(true, Some(1.0), Some(100.0), false, None, None),
            ),
        ],
        None,
        true,
    )
}

/// `ModelImageInputLimitsSchema`.
#[must_use]
pub fn model_image_input_limits_schema() -> Value {
    open_object(
        vec![
            (
                "resize",
                union_schema(
                    vec![
                        model_image_resize_options_schema_with_description(
                            "Cache-safe resize profile applied before a new image enters conversation history.",
                        ),
                        null_schema(),
                    ],
                    None,
                    None,
                ),
            ),
            (
                "maxPerMessage",
                union_schema(
                    vec![
                        num_schema(
                            true,
                            Some(1.0),
                            None,
                            false,
                            Some("Maximum images accepted in one provider message."),
                            None,
                        ),
                        null_schema(),
                    ],
                    None,
                    None,
                ),
            ),
            (
                "maxPerRequest",
                union_schema(
                    vec![
                        num_schema(
                            true,
                            Some(1.0),
                            None,
                            false,
                            Some("Maximum images accepted across one provider request."),
                            None,
                        ),
                        null_schema(),
                    ],
                    None,
                    None,
                ),
            ),
        ],
        None,
        true,
    )
}

fn model_image_resize_options_schema_with_description(description: &str) -> Value {
    open_object(
        vec![
            (
                "maxWidth",
                num_schema(true, Some(1.0), None, false, None, None),
            ),
            (
                "maxHeight",
                num_schema(true, Some(1.0), None, false, None, None),
            ),
            (
                "maxBytes",
                num_schema(
                    true,
                    Some(1.0),
                    None,
                    false,
                    Some("Maximum base64-encoded payload size in bytes."),
                    None,
                ),
            ),
            (
                "jpegQuality",
                num_schema(true, Some(1.0), Some(100.0), false, None, None),
            ),
        ],
        Some(description),
        true,
    )
}

/// `ModelInputLimitsSchema`.
#[must_use]
pub fn model_input_limits_schema() -> Value {
    open_object(
        vec![
            (
                "maxRequestBytes",
                union_schema(
                    vec![
                        num_schema(
                            true,
                            Some(1.0),
                            None,
                            false,
                            Some("Maximum serialized provider request size in bytes."),
                            None,
                        ),
                        null_schema(),
                    ],
                    None,
                    None,
                ),
            ),
            (
                "images",
                union_schema(
                    vec![model_image_input_limits_schema(), null_schema()],
                    None,
                    None,
                ),
            ),
        ],
        None,
        true,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thinking_levels_match_the_original_order() {
        assert_eq!(
            MODEL_THINKING_LEVELS,
            &["off", "minimal", "low", "medium", "high", "xhigh", "max"]
        );
        assert_eq!(MODEL_INPUT_MODALITIES, &["text", "image"]);
        assert_eq!(CACHE_RETENTIONS, &["none", "short", "long"]);
        assert_eq!(MODEL_PROMPT_CACHE_RETENTIONS, &["short", "long"]);
    }

    #[test]
    fn schemas_carry_the_original_descriptions() {
        let tier = model_cost_tier_schema().to_string();
        assert!(tier.contains("exceeds this token count"));
        let cache = model_prompt_cache_schema().to_string();
        assert!(cache.contains("dpi warms only tiers"));
        let resize = model_image_resize_options_schema().to_string();
        assert!(resize.contains("maxWidth"));
        assert!(model_cost_schema()["properties"]["tiers"].is_object());
        assert!(model_input_limits_schema()["properties"]["maxRequestBytes"].is_object());
        assert_eq!(
            thinking_level_schema()["enum"][0],
            Value::String("minimal".to_string())
        );
    }
}

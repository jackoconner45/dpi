// The `models.json` document as a schema, and one immutable load of it.
//
// `core/model-config.ts` reads `models.json` (JSON with `//` comments and trailing commas, as
// `utils/json.ts` allows), rejects it against `ModelsConfigSchema`, and keeps every provider object
// exactly as written so `core/provider-composer.ts` can merge it into the catalog. This module keeps
// the same three parts: the schema, [`ModelConfig::load`], and the accessors that hand the stored
// objects back.
//
// ## What the schema validates, and what it does not
//
// The original's `ProviderCompatSchema` is `@earendil-works/pi-ai`'s 742-line compatibility superset.
// `dpi-ai-core` already decided that `Model.compat` is that superset as an open `JsonObject`
// (`crates/dpi-ai-core/src/model.rs`, "the open superset"), because Rust cannot select a compat shape
// from the `api` string. This module inherits the decision: `compat` is validated as an object and
// its members are not checked here. A wrongly typed compat member therefore loads and fails at
// request build time instead of at load time.
//
// Everything else the schema states is checked, with TypeBox's message text and its
// `formatValidationPath` rendering ("providers.local.models.0.id"), because that text is what the
// user is shown.
//
// ## Deviations
//
//   * **Synchronous load.** The original awaits `fs/promises`. This port reads the file
//     synchronously: it is one small file, and the crate owns no runtime.
//   * **No `deepFreeze`.** The original clones each provider and deep-freezes it. A Rust value is
//     owned and not aliased, so immutability is structural; nothing here can hand out a mutable
//     alias.
//   * **Parser message text.** A parse failure carries the JSON parser's message (serde's, not
//     V8's). The `Failed to parse models.json:` prefix, the reason it carries and the `File:` line
//     are the original's.

use std::io::ErrorKind;
use std::path::Path;

use dpi_ai_core::{JsonValue, OrderedMap};

use crate::json::strip_json_comments;
use crate::text::strip_bom;
use crate::typebox::{self, Schema, SchemaError, optional, required};

/// The thinking levels a `thinkingLevelMap` may name.
const THINKING_LEVELS: [&str; 7] = ["off", "minimal", "low", "medium", "high", "xhigh", "max"];

/// The input modalities a model may declare.
const INPUT_MODALITIES: [&str; 2] = ["text", "image"];

/// `ModelsConfigSchema`, built once.
#[must_use]
pub fn models_config_schema() -> &'static Schema {
    static SCHEMA: std::sync::OnceLock<Schema> = std::sync::OnceLock::new();
    SCHEMA.get_or_init(build_models_config_schema)
}

/// `Compile(ModelsConfigSchema).Check(value)`.
#[must_use]
pub fn check_models_config(value: &JsonValue) -> bool {
    typebox::check(models_config_schema(), value)
}

/// `formatValidationPath`: the dotted path a failure is reported at.
///
/// A `required` failure names the missing member, so its path is the parent's plus that member.
#[must_use]
pub fn format_validation_path(error: &SchemaError) -> String {
    let path = error
        .instance_path
        .strip_prefix('/')
        .unwrap_or(&error.instance_path)
        .replace('/', ".");
    if error.keyword == "required" {
        if let typebox::ErrorParams::RequiredProperties { properties } = &error.params {
            if let Some(first) = properties.first() {
                return if path.is_empty() {
                    (*first).to_owned()
                } else {
                    format!("{path}.{first}")
                };
            }
        }
    }
    if path.is_empty() {
        "root".to_owned()
    } else {
        path
    }
}

/// One immutable load of `models.json`.
#[derive(Clone, Debug, Default)]
pub struct ModelConfig {
    providers: OrderedMap<JsonValue>,
    error: Option<String>,
}

impl ModelConfig {
    /// Loads `models.json`, or an empty snapshot when `path` is `None` or the file is missing.
    ///
    /// A missing file is not an error: the original treats `ENOENT` as "no `models.json`", which is
    /// the common case.
    #[must_use]
    pub fn load(path: Option<&Path>) -> Self {
        let Some(path) = path else {
            return Self::default();
        };
        let display = path.to_string_lossy().into_owned();
        match std::fs::read_to_string(path) {
            Ok(content) => Self::from_text(&content, &display),
            Err(error) if error.kind() == ErrorKind::NotFound => Self::default(),
            Err(error) => Self {
                providers: OrderedMap::new(),
                error: Some(format!(
                    "Failed to load models.json: {error}\n\nFile: {display}"
                )),
            },
        }
    }

    /// Parses and validates already-read text, reporting `display_path` in any error.
    #[must_use]
    pub fn from_text(content: &str, display_path: &str) -> Self {
        let parsed = match JsonValue::parse(&strip_json_comments(strip_bom(content))) {
            Ok(value) => value,
            Err(error) => {
                return Self {
                    providers: OrderedMap::new(),
                    error: Some(format!(
                        "Failed to parse models.json: {error}\n\nFile: {display_path}"
                    )),
                };
            }
        };

        let failures = typebox::errors(models_config_schema(), &parsed);
        if !failures.is_empty() {
            let rendered: Vec<String> = failures
                .iter()
                .map(|failure| {
                    format!(
                        "  - {}: {}",
                        format_validation_path(failure),
                        failure.message()
                    )
                })
                .collect();
            return Self {
                providers: OrderedMap::new(),
                error: Some(format!(
                    "Invalid models.json schema:\n{}\n\nFile: {display_path}",
                    rendered.join("\n")
                )),
            };
        }

        let mut providers = OrderedMap::new();
        if let Some(entries) = parsed.get("providers").and_then(JsonValue::as_object) {
            for (id, provider) in entries.iter() {
                providers.insert(id, provider.clone());
            }
        }
        Self {
            providers,
            error: None,
        }
    }

    /// The provider object as written, or `None` when the file does not declare it.
    #[must_use]
    pub fn provider(&self, provider_id: &str) -> Option<&JsonValue> {
        self.providers.get(provider_id)
    }

    /// Every provider id, in the order the file declares them.
    pub fn provider_ids(&self) -> impl Iterator<Item = &str> {
        self.providers.keys()
    }

    /// Why the file could not be used, when it could not.
    #[must_use]
    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }
}

/// `ModelsConfigSchema`.
fn build_models_config_schema() -> Schema {
    Schema::object(vec![
        optional("$schema", Schema::string()),
        required("providers", Schema::record(provider_config())),
    ])
}

/// `ProviderConfigSchema`.
fn provider_config() -> Schema {
    Schema::object(vec![
        optional(
            "name",
            Schema::string().min_length(1.0).described("Display name."),
        ),
        optional(
            "baseUrl",
            Schema::string()
                .min_length(1.0)
                .described("API base URL. Also applies to the provider's built-in models."),
        ),
        optional(
            "apiKey",
            Schema::string()
                .min_length(1.0)
                .described("Literal key, \"$NAME\" environment interpolation, or \"!command\" output."),
        ),
        optional(
            "api",
            Schema::string().min_length(1.0).described(
                "API for the provider's models, such as \"openai-completions\", \"openai-responses\", \"anthropic-messages\", or \"google-generative-ai\".",
            ),
        ),
        optional(
            "oauth",
            Schema::literal("radius").described("OAuth login flow. Requires baseUrl."),
        ),
        optional("headers", Schema::record(Schema::string())),
        optional("compat", compat_schema()),
        optional(
            "authHeader",
            Schema::boolean()
                .described("Whether to send the resolved API key as Authorization: Bearer.")
                .defaulted(false),
        ),
        optional("models", Schema::array(model_definition())),
        optional("modelOverrides", Schema::record(model_override())),
    ])
}

/// `ProviderCompatSchema`, as the open superset `dpi-ai-core` models (see the module docs).
fn compat_schema() -> Schema {
    Schema::object(Vec::new())
}

/// `ModelDefinitionSchema`.
fn model_definition() -> Schema {
    Schema::object(vec![
        required(
            "id",
            Schema::string()
                .min_length(1.0)
                .described("Model ID sent to the API."),
        ),
        optional(
            "name",
            Schema::string()
                .min_length(1.0)
                .described("Display name, also matched by --model patterns."),
        ),
        optional(
            "api",
            Schema::string()
                .min_length(1.0)
                .described("Overrides the provider api."),
        ),
        optional(
            "baseUrl",
            Schema::string()
                .min_length(1.0)
                .described("Overrides the provider baseUrl."),
        ),
        optional(
            "reasoning",
            Schema::boolean()
                .described("Whether the model supports thinking.")
                .defaulted(false),
        ),
        optional("thinkingLevelMap", thinking_level_map()),
        optional(
            "input",
            Schema::array(Schema::enumeration(INPUT_MODALITIES.to_vec()))
                .defaulted(JsonValue::Array(vec![JsonValue::String("text".to_owned())])),
        ),
        optional("inputLimits", input_limits()),
        optional("cost", cost_schema()),
        optional("promptCache", prompt_cache()),
        optional(
            "contextWindow",
            Schema::number()
                .exclusive_minimum(0.0)
                .described("Context window in tokens.")
                .defaulted(128_000_i64),
        ),
        optional(
            "maxTokens",
            Schema::number()
                .exclusive_minimum(0.0)
                .described("Maximum output tokens.")
                .defaulted(16_384_i64),
        ),
        optional("samplingParams", Schema::record(Schema::unknown())),
        optional(
            "samplingParamsByThinkingLevel",
            sampling_params_by_thinking_level(),
        ),
        optional("headers", Schema::record(Schema::string())),
        optional("compat", compat_schema()),
    ])
}

/// `ModelOverrideSchema`: what a model entry may be amended with.
fn model_override() -> Schema {
    Schema::object(vec![
        optional(
            "name",
            Schema::string()
                .min_length(1.0)
                .described("Display name, also matched by --model patterns."),
        ),
        optional(
            "reasoning",
            Schema::boolean().described("Whether the model supports thinking."),
        ),
        optional("thinkingLevelMap", thinking_level_map()),
        optional(
            "input",
            Schema::array(Schema::enumeration(INPUT_MODALITIES.to_vec())),
        ),
        optional("inputLimits", input_limits()),
        optional("cost", partial_cost_schema()),
        optional("promptCache", prompt_cache()),
        optional(
            "contextWindow",
            Schema::number()
                .exclusive_minimum(0.0)
                .described("Context window in tokens."),
        ),
        optional(
            "maxTokens",
            Schema::number()
                .exclusive_minimum(0.0)
                .described("Maximum output tokens."),
        ),
        optional("samplingParams", Schema::record(Schema::unknown())),
        optional(
            "samplingParamsByThinkingLevel",
            sampling_params_by_thinking_level(),
        ),
        optional("headers", Schema::record(Schema::string())),
        optional("compat", compat_schema()),
    ])
}

/// `ThinkingLevelMapSchema`: a provider value per level, `null` to hide it.
fn thinking_level_map() -> Schema {
    Schema::object(
        THINKING_LEVELS
            .iter()
            .map(|level| optional(level, Schema::union(vec![Schema::string(), Schema::null()])))
            .collect(),
    )
}

/// `ModelCostSchema`: the four rates every entry states, plus optional tiers.
fn cost_schema() -> Schema {
    Schema::object(vec![
        required("input", Schema::number()),
        required("output", Schema::number()),
        required("cacheRead", Schema::number()),
        required("cacheWrite", Schema::number()),
        optional(
            "tiers",
            Schema::array(Schema::object(vec![
                required("inputTokensAbove", Schema::number()),
                required("input", Schema::number()),
                required("output", Schema::number()),
                required("cacheRead", Schema::number()),
                required("cacheWrite", Schema::number()),
            ])),
        ),
    ])
}

/// `PartialModelCostSchema`: `cost` in an override, where any rate may be left out.
fn partial_cost_schema() -> Schema {
    Schema::object(vec![
        optional("input", Schema::number()),
        optional("output", Schema::number()),
        optional("cacheRead", Schema::number()),
        optional("cacheWrite", Schema::number()),
        optional(
            "tiers",
            Schema::array(Schema::object(vec![
                required("inputTokensAbove", Schema::number()),
                required("input", Schema::number()),
                required("output", Schema::number()),
                required("cacheRead", Schema::number()),
                required("cacheWrite", Schema::number()),
            ])),
        ),
    ])
}

/// `ModelPromptCacheSchema`.
fn prompt_cache() -> Schema {
    Schema::object(vec![
        optional("short", Schema::number().exclusive_minimum(0.0)),
        optional("long", Schema::number().exclusive_minimum(0.0)),
    ])
}

/// `ModelInputLimitsSchema`.
fn input_limits() -> Schema {
    Schema::object(vec![
        optional(
            "maxRequestBytes",
            Schema::integer()
                .minimum(1.0)
                .described("Maximum serialized provider request size in bytes."),
        ),
        optional(
            "images",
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
                    ]),
                ),
                optional("maxPerMessage", Schema::integer().minimum(1.0)),
                optional("maxPerRequest", Schema::integer().minimum(1.0)),
            ]),
        ),
    ])
}

/// `SamplingParamsByThinkingLevelSchema`.
fn sampling_params_by_thinking_level() -> Schema {
    Schema::object(
        THINKING_LEVELS
            .iter()
            .map(|level| optional(level, Schema::record(Schema::unknown())))
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_valid_file_exposes_its_providers_in_order() {
        let config = ModelConfig::from_text(
            r#"{"providers":{"local":{"baseUrl":"https://x","models":[{"id":"m"}]},"other":{}}}"#,
            "models.json",
        );
        assert!(config.error().is_none());
        assert_eq!(
            config.provider_ids().collect::<Vec<_>>(),
            vec!["local", "other"]
        );
        assert!(config.provider("local").is_some());
        assert!(config.provider("missing").is_none());
    }

    #[test]
    fn comments_and_a_trailing_comma_are_accepted() {
        let config =
            ModelConfig::from_text("{\n  // a comment\n  \"providers\": {},\n}", "models.json");
        assert!(config.error().is_none(), "{:?}", config.error());
    }

    #[test]
    fn a_missing_provider_id_is_reported_at_its_path() {
        let config = ModelConfig::from_text(
            r#"{"providers":{"local":{"models":[{"id":""}]}}}"#,
            "models.json",
        );
        assert_eq!(
            config.error(),
            Some(
                "Invalid models.json schema:\n  - providers.local.models.0.id: must not have fewer than 1 characters\n\nFile: models.json"
            )
        );
    }

    #[test]
    fn a_document_without_providers_names_the_missing_member() {
        let config = ModelConfig::from_text("{}", "models.json");
        assert_eq!(
            config.error(),
            Some(
                "Invalid models.json schema:\n  - providers: must have required properties providers\n\nFile: models.json"
            )
        );
    }

    #[test]
    fn a_missing_file_is_not_an_error() {
        let config = ModelConfig::load(Some(Path::new("/nonexistent/dpi/models.json")));
        assert!(config.error().is_none());
        assert_eq!(config.provider_ids().count(), 0);
    }

    #[test]
    fn a_fractional_window_is_rejected() {
        let config = ModelConfig::from_text(
            r#"{"providers":{"p":{"models":[{"id":"m","contextWindow":1.5}]}}}"#,
            "m.json",
        );
        // `contextWindow` is `Type.Number`, so a fraction is fine; `maxRequestBytes` is `Type.Integer`.
        assert!(config.error().is_none(), "{:?}", config.error());
        let config = ModelConfig::from_text(
            r#"{"providers":{"p":{"models":[{"id":"m","inputLimits":{"maxRequestBytes":1.5}}]}}}"#,
            "m.json",
        );
        assert!(config.error().is_some());
    }
}

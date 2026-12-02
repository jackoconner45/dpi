// Request dispatch: the `Models` facade's `stream`/`streamSimple` shape from `models.ts`.
//
// Two things here are the contract, both measured against the real `createModels`:
//
//   1. **Dispatch does not throw.** `stream` returns a stream *synchronously* and the guard fails
//      inside the setup, so a caller that already awaits events sees a terminal `error` event rather
//      than an exception:
//
//          models.stream(chat("nope", "m"), …)      -> error event, "Unknown provider: nope"
//          models.stream(imageModel, …)             -> error event, "Model known/img is not a chat model"
//
//      That is why the port returns `Result` describing the failure rather than panicking, and why
//      the caller turns it into an event; it is the same reason `lazy` exists.
//   2. **Header merging is case-insensitive on the name but keeps the override's spelling.** A
//      caller that overrides `Content-Type` replaces an existing `content-type` and the result
//      carries `Content-Type`. A port that keyed a case-sensitive map would send both.
//
// The rest of the path is elsewhere: auth resolution and option composition are
// [`crate::apply_auth`], and the stream assembly that calls both is [`crate::models_facade`]. What
// lives here is the decision "which provider serves this model, and is it allowed to", which is
// what a dispatch layer has to get right before any auth is involved.

use dpi_ai_core::ids::ProviderId;
use dpi_ai_core::{AnyModel, ModelType};

/// Why a request could not be dispatched.
///
/// The messages are the original's, verbatim, because a caller logs them and a user reads them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DispatchError {
    /// The model's provider is not registered.
    UnknownProvider(ProviderId),
    /// The model is not a chat model, so it cannot be streamed.
    NotAChatModel {
        /// The model's provider.
        provider: ProviderId,
        /// The model's id.
        id: String,
    },
    /// The model is not a classifier model, so it cannot be classified.
    NotAClassifierModel {
        /// The model's provider.
        provider: ProviderId,
        /// The model's id.
        id: String,
    },
    /// The classifier context carries images the model does not accept.
    ClassifierInputUnsupported {
        /// The model's provider.
        provider: dpi_ai_core::ids::ProviderId,
        /// The model's id.
        id: String,
    },
}

impl DispatchError {
    /// The message the original reports for this failure.
    #[must_use]
    pub fn message(&self) -> String {
        match self {
            Self::UnknownProvider(provider) => format!("Unknown provider: {}", provider.as_str()),
            Self::NotAChatModel { provider, id } => {
                format!("Model {}/{} is not a chat model", provider.as_str(), id)
            }
            Self::NotAClassifierModel { provider, id } => {
                format!(
                    "Model {}/{} is not a classifier model",
                    provider.as_str(),
                    id
                )
            }
            Self::ClassifierInputUnsupported { provider, id } => {
                format!(
                    "Model {}/{} does not accept image input",
                    provider.as_str(),
                    id
                )
            }
        }
    }
}

/// `assertChatModel`: a model that can be streamed, or the refusal.
///
/// `AnyModel`'s chat variant is the only one with a `baseUrl` and stream functions, so the check is
/// the type, not a field probe.
pub fn require_chat_model(model: &AnyModel) -> Result<(), DispatchError> {
    if model.model_type() == ModelType::Chat {
        return Ok(());
    }
    Err(DispatchError::NotAChatModel {
        provider: model.provider().clone(),
        id: model.id().to_string(),
    })
}

/// `requireChatProvider`: the type check first, then the registry lookup.
///
/// The order matters for the message a caller sees: a non-chat model from an *unknown* provider
/// reports the type, not the provider, because the original asserts the type before looking up.
pub fn require_chat_dispatch(
    model: &AnyModel,
    is_registered: impl Fn(&ProviderId) -> bool,
) -> Result<(), DispatchError> {
    require_chat_model(model)?;
    if !is_registered(model.provider()) {
        return Err(DispatchError::UnknownProvider(model.provider().clone()));
    }
    Ok(())
}

/// `mergeHeaders`: apply `override` onto `base`, replacing a name case-insensitively while keeping
/// the override's spelling.
///
/// The result holds one entry per name, but an override name is **moved to the end**: the original
/// deletes every differently-spelled twin with `delete` and then assigns with `merged[name] = value`,
/// and a JS assignment after a `delete` appends rather than restoring the old position. Measured:
///
/// ```text
/// mergeHeaders({"content-type":"a","keep":"k"}, {"Content-Type":"b"})
///     -> keys ["keep","Content-Type"]
/// mergeHeaders({"a":"1","b":"2"}, {"a":"9"})
///     -> keys ["b","a"]
/// ```
///
/// So a replaced name does not keep its position, which is the opposite of what copying-and-assigning
/// would suggest.
#[must_use]
pub fn merge_headers(
    base: Option<&dpi_ai_core::json::OrderedMap<Option<String>>>,
    overrides: Option<&dpi_ai_core::json::OrderedMap<Option<String>>>,
) -> Option<dpi_ai_core::json::OrderedMap<Option<String>>> {
    let (Some(base), Some(overrides)) = (base, overrides) else {
        // `if (!base && !override) return undefined`: with one side absent the other is returned
        // unchanged, not copied and not merged.
        return base.or(overrides).cloned();
    };
    let mut merged = base.clone();
    for (name, value) in overrides.iter_in_property_order() {
        // Delete every twin, including an identically-spelled one, then re-insert. The delete is what
        // moves the name to the end, matching a JS `delete` followed by an assignment.
        let lower = name.to_lowercase();
        let twins: Vec<String> = merged
            .keys()
            .filter(|existing| existing.to_lowercase() == lower)
            .map(str::to_string)
            .collect();
        for twin in twins {
            merged.remove(&twin);
        }
        merged.insert(name.to_string(), value.clone());
    }
    Some(merged)
}

/// `assertClassifierModel`: a model that can be classified, or the refusal.
///
/// Mirrors `require_chat_model` for the classifier path: the original asserts the model is a
/// classifier before looking its provider up, so a chat model from an unknown provider reports the
/// type, not the provider.
pub fn require_classifier_model(model: &AnyModel) -> Result<(), DispatchError> {
    if model.model_type() == ModelType::Classifier {
        return Ok(());
    }
    Err(DispatchError::NotAClassifierModel {
        provider: model.provider().clone(),
        id: model.id().to_string(),
    })
}

/// `assertClassifierInputSupported`: images need a model that accepts image input.
pub fn require_classifier_input_supported(
    model: &dpi_ai_core::ClassifierModel,
    context: &dpi_ai_core::ClassifierContext,
) -> Result<(), DispatchError> {
    let has_images = context
        .images
        .as_ref()
        .is_some_and(|images| !images.is_empty());
    if has_images
        && !model
            .input
            .iter()
            .any(|modality| modality == &dpi_ai_core::ModelInputModality::Image)
    {
        return Err(DispatchError::ClassifierInputUnsupported {
            provider: model.provider.clone(),
            id: model.id.clone(),
        });
    }
    Ok(())
}

/// `classifierErrorResult`: the failure a classifier call reports instead of throwing.
#[must_use]
pub fn classifier_error_result(
    model: &dpi_ai_core::ClassifierModel,
    message: &str,
    aborted: bool,
) -> dpi_ai_core::ClassifierResult {
    dpi_ai_core::ClassifierResult {
        api: model.api.clone(),
        provider: model.provider.clone(),
        model: model.id.clone(),
        answers: dpi_ai_core::json::OrderedMap::new(),
        usage: None,
        response_id: None,
        stop_reason: if aborted {
            dpi_ai_core::ClassifierStopReason::Aborted
        } else {
            dpi_ai_core::ClassifierStopReason::Error
        },
        error_message: Some(message.to_string()),
        timestamp: dpi_ai_core::JsNumber::new(now_millis()),
        extra: Default::default(),
    }
}

/// The wall clock in milliseconds, matching `Date.now()`.
fn now_millis() -> f64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as f64)
        .unwrap_or(0.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use dpi_ai_core::Model;
    use dpi_ai_core::json::OrderedMap;

    fn chat(provider: &str, id: &str) -> AnyModel {
        let text = format!(
            r#"{{"id":"{id}","name":"{id}","api":"openai-completions","provider":"{provider}",
                "baseUrl":"https://x/v1","input":["text"],"reasoning":false,
                "cost":{{"input":1,"output":2,"cacheRead":0.1,"cacheWrite":0}},
                "contextWindow":8000,"maxTokens":1000}}"#
        );
        AnyModel::Chat(serde_json::from_str(&text).expect("model parses"))
    }

    fn image(provider: &str, id: &str) -> AnyModel {
        let text = format!(
            r#"{{"type":"image","id":"{id}","name":"{id}","api":"openrouter-images",
                "provider":"{provider}","baseUrl":"https://x","input":["text"],
                "output":["image"],
                "cost":{{"input":1,"output":2,"cacheRead":0,"cacheWrite":0}},
                "contextWindow":100}}"#
        );
        AnyModel::Image(serde_json::from_str(&text).expect("model parses"))
    }

    #[test]
    fn the_measured_unknown_provider_message() {
        let error = require_chat_dispatch(&chat("nope", "m"), |_| false).expect_err("refuses");
        assert_eq!(error.message(), "Unknown provider: nope");
    }

    #[test]
    fn the_measured_wrong_type_message() {
        let error = require_chat_dispatch(&image("known", "img"), |_| true).expect_err("refuses");
        assert_eq!(error.message(), "Model known/img is not a chat model");
    }

    /// Measured ordering: a non-chat model from an unknown provider reports the **type**, because the
    /// original asserts the type before looking the provider up.
    #[test]
    fn the_type_check_precedes_the_provider_lookup() {
        let error = require_chat_dispatch(&image("nope", "img"), |_| false).expect_err("refuses");
        assert_eq!(error.message(), "Model nope/img is not a chat model");
    }

    #[test]
    fn a_registered_chat_model_dispatches() {
        require_chat_dispatch(&chat("known", "m"), |id| id.as_str() == "known")
            .expect("dispatches");
    }

    fn headers(pairs: &[(&str, Option<&str>)]) -> OrderedMap<Option<String>> {
        let mut map = OrderedMap::new();
        for (name, value) in pairs {
            map.insert(*name, value.map(str::to_string));
        }
        map
    }

    #[test]
    fn an_absent_side_is_returned_unchanged() {
        let base = headers(&[("a", Some("1"))]);
        assert_eq!(merge_headers(Some(&base), None), Some(base.clone()));
        assert_eq!(merge_headers(None, Some(&base)), Some(base));
        assert_eq!(merge_headers(None, None), None);
    }

    #[test]
    fn a_replaced_name_keeps_the_overrides_spelling_and_leaves_one_entry() {
        let base = headers(&[("content-type", Some("a")), ("keep", Some("k"))]);
        let overrides = headers(&[("Content-Type", Some("b"))]);
        let merged = merge_headers(Some(&base), Some(&overrides)).expect("merged");
        let names: Vec<&str> = merged.keys().collect();
        assert_eq!(
            names,
            vec!["keep", "Content-Type"],
            "one entry, new spelling"
        );
        assert_eq!(
            merged.get("Content-Type").and_then(Option::as_deref),
            Some("b")
        );
        assert!(merged.get("content-type").is_none(), "the twin is gone");
    }

    #[test]
    fn a_new_name_is_appended() {
        let base = headers(&[("a", Some("1"))]);
        let overrides = headers(&[("b", Some("2"))]);
        let merged = merge_headers(Some(&base), Some(&overrides)).expect("merged");
        assert_eq!(merged.keys().collect::<Vec<_>>(), vec!["a", "b"]);
    }

    #[test]
    fn a_null_override_value_is_kept_as_a_deletion_marker() {
        // The dispatch layer carries `null` through; a later stage reads it as "remove this name".
        let base = headers(&[("a", Some("1")), ("b", Some("2"))]);
        let overrides = headers(&[("a", None)]);
        let merged = merge_headers(Some(&base), Some(&overrides)).expect("merged");
        assert_eq!(merged.get("a"), Some(&None));
        assert_eq!(merged.get("b").and_then(Option::as_deref), Some("2"));
    }

    #[test]
    fn the_chat_model_variant_is_the_only_dispatchable_one() {
        // `Model` is the chat shape; any other variant is refused by `require_chat_model`.
        let text = r#"{"id":"m","name":"m","api":"openai-completions","provider":"p",
            "baseUrl":"https://x/v1","input":["text"],"reasoning":false,
            "cost":{"input":1,"output":2,"cacheRead":0.1,"cacheWrite":0},
            "contextWindow":8000,"maxTokens":1000}"#;
        let model: Model = serde_json::from_str(text).expect("model parses");
        require_chat_model(&AnyModel::Chat(model)).expect("chat dispatches");
    }
}

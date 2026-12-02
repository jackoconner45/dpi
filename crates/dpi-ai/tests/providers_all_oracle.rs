// The generated built-in provider catalog, checked against the original it was generated from.
//
// The catalog is data (`providers_all_generated.rs` + `providers_data/*.json`), so the risk is not a
// wrong algorithm but a wrong recording: a provider dropped from the table, an auth flow recorded as
// the wrong kind, a model field lost in deserialisation, an api the port serves routed nowhere. Four
// tests cover those:
//
//   * the table itself - every provider's id, name, base URL, headers, auth and api set, against what
//     `builtinProviders()` constructs;
//   * eight sampled providers field by field - their full model objects, deserialised from the
//     original's JSON and compared with `PartialEq`, so a dropped `compat` or a rounded price fails;
//   * every model - its `contextWindow`, `maxTokens` and `cost`, which are what `--list-models`
//     prints, what compaction thresholds read and what the footer percentage is computed from;
//   * construction and dispatch - every provider builds, keeps its chat catalog, and every chat model
//     reaches a stream implementation rather than the "no API implementation" error.
//
// The fixture is recorded by `node tools/gen-golden.mjs ai_providers`, from the original's modules.

use std::sync::Arc;

use dpi_ai::providers_all::{
    self, BuiltinTransport, get_all_builtin_models, get_builtin_model,
    get_builtin_model_data_generated_at,
};
use dpi_ai_core::{AnyModel, Model, ModelType};
use serde_json::Value;

fn fixture() -> Value {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/providers.json");
    let text = std::fs::read_to_string(path).expect("the providers fixture is readable");
    serde_json::from_str(&text).expect("the providers fixture is JSON")
}

fn transport() -> BuiltinTransport {
    BuiltinTransport::new(Arc::new(dpi_ai::http::NoHttpClient))
}

fn strings(value: &Value) -> Vec<String> {
    value
        .as_array()
        .expect("an array")
        .iter()
        .map(|item| item.as_str().expect("a string").to_string())
        .collect()
}

fn model_type(name: &str) -> ModelType {
    match name {
        "chat" => ModelType::Chat,
        "image" => ModelType::Image,
        "classifier" => ModelType::Classifier,
        other => panic!("unknown model type {other}"),
    }
}

/// The generated table is the original's `builtinProviders()`, in the same order.
#[test]
fn the_provider_table_matches_the_original() {
    let fixture = fixture();
    let rows = fixture["providers"].as_array().expect("providers");
    let specs = providers_all::provider_specs();
    assert_eq!(
        specs.len(),
        rows.len(),
        "the catalog has {} providers, the original {}",
        specs.len(),
        rows.len()
    );

    assert_eq!(
        get_builtin_model_data_generated_at(),
        fixture["generatedAt"].as_f64(),
        "the recorded data timestamp"
    );
    assert_eq!(
        providers_all::get_builtin_providers(),
        rows.iter()
            .map(|row| row["id"].as_str().expect("an id"))
            .collect::<Vec<_>>(),
        "every provider id, in `builtinProviders()` order"
    );

    for (spec, row) in specs.iter().zip(rows) {
        let id = spec.id;
        assert_eq!(
            spec.name,
            row["name"].as_str().expect("a name"),
            "{id}: name"
        );
        assert_eq!(spec.base_url, row["baseUrl"].as_str(), "{id}: base URL");
        assert_eq!(
            spec.env_vars
                .iter()
                .map(|name| (*name).to_string())
                .collect::<Vec<_>>(),
            strings(&row["envVars"]),
            "{id}: api-key environment variables"
        );
        assert_eq!(
            spec.apis
                .iter()
                .map(|api| (*api).to_string())
                .collect::<Vec<_>>(),
            strings(&row["apis"]),
            "{id}: the apis its models declare"
        );
        assert_eq!(
            spec.single_api,
            row["singleApi"].as_bool().expect("a bool"),
            "{id}: one api object or a map"
        );
        assert_eq!(
            spec.headers.is_empty(),
            row["headers"].is_null(),
            "{id}: default headers"
        );

        // The auth kind: an api key's display name, or the flow that replaces it. `None` is the
        // OAuth-only provider, and the sampler below proves its models still resolve.
        match &spec.auth {
            providers_all::AuthSpec::EnvApiKey { name } => assert_eq!(
                Some(*name),
                row["apiKeyName"].as_str(),
                "{id}: api-key auth name"
            ),
            providers_all::AuthSpec::None => {
                assert!(row["apiKeyName"].is_null(), "{id}: no api-key auth")
            }
            // A custom flow still names itself, because the original's `ApiKeyAuth.name` is what the
            // login prompt shows; the Rust type carries the name as a constant.
            providers_all::AuthSpec::AnthropicApiKey => {
                assert_eq!(
                    Some("Anthropic API key"),
                    row["apiKeyName"].as_str(),
                    "{id}"
                );
            }
            providers_all::AuthSpec::Bedrock => {
                assert_eq!(
                    Some("AWS credentials or bearer token"),
                    row["apiKeyName"].as_str(),
                    "{id}"
                );
            }
            providers_all::AuthSpec::Vertex => {
                assert_eq!(
                    Some("Google Cloud credentials"),
                    row["apiKeyName"].as_str(),
                    "{id}"
                );
            }
            providers_all::AuthSpec::CloudflareWorkersAi
            | providers_all::AuthSpec::CloudflareAiGateway => {
                assert_eq!(
                    Some("Cloudflare API key"),
                    row["apiKeyName"].as_str(),
                    "{id}"
                );
            }
        }

        match spec.oauth {
            Some(oauth) => {
                assert_eq!(
                    Some(oauth.name),
                    row["oauthName"].as_str(),
                    "{id}: OAuth name"
                );
                assert_eq!(
                    oauth.is_subscription,
                    row["oauthSubscription"].as_bool().expect("a bool"),
                    "{id}: subscription"
                );
                assert_eq!(
                    oauth.login_label,
                    row["oauthLoginLabel"].as_str(),
                    "{id}: login label"
                );
                let flow = match oauth.flow {
                    providers_all::OAuthFlow::Anthropic => "Anthropic",
                    providers_all::OAuthFlow::OpenAiChatGpt => "OpenAiChatGpt",
                    providers_all::OAuthFlow::OpenAiCodex => "OpenAiCodex",
                    providers_all::OAuthFlow::GitHubCopilot => "GitHubCopilot",
                    providers_all::OAuthFlow::OpenRouter => "OpenRouter",
                    providers_all::OAuthFlow::KimiCoding => "KimiCoding",
                    providers_all::OAuthFlow::Meta => "Meta",
                    providers_all::OAuthFlow::Xai => "Xai",
                    providers_all::OAuthFlow::Radius => "Radius",
                };
                assert_eq!(
                    flow,
                    row["oauthFlow"].as_str().expect("a flow"),
                    "{id}: flow"
                );
            }
            None => assert!(row["oauthName"].is_null(), "{id}: no OAuth"),
        }

        let models = get_all_builtin_models(id);
        let chat = models
            .iter()
            .filter(|model| model.model_type() == ModelType::Chat)
            .count();
        let image = models
            .iter()
            .filter(|model| model.model_type() == ModelType::Image)
            .count();
        let classifier = models
            .iter()
            .filter(|model| model.model_type() == ModelType::Classifier)
            .count();
        assert_eq!(
            chat,
            row["chat"].as_u64().expect("a count") as usize,
            "{id}: chat models"
        );
        assert_eq!(
            image,
            row["image"].as_u64().expect("a count") as usize,
            "{id}: image models"
        );
        assert_eq!(
            classifier,
            row["classifier"].as_u64().expect("a count") as usize,
            "{id}: classifier models"
        );
    }
}

/// Eight providers whose auth and api wiring differ, compared model for model and field for field.
#[test]
fn sampled_providers_match_field_by_field() {
    let fixture = fixture();
    let samples = fixture["samples"].as_object().expect("samples");
    let sampled = strings(&fixture["sampled"]);
    assert_eq!(
        samples.len(),
        sampled.len(),
        "every sampled provider is present"
    );

    for id in sampled {
        let expected = samples
            .get(&id)
            .unwrap_or_else(|| panic!("{id} is sampled"))
            .as_array()
            .expect("models");
        let actual = get_all_builtin_models(&id);
        assert_eq!(actual.len(), expected.len(), "{id}: model count");
        for (index, original) in expected.iter().enumerate() {
            let parsed: AnyModel = serde_json::from_value(original.clone())
                .unwrap_or_else(|error| panic!("{id}[{index}] does not parse as a model: {error}"));
            // `Value` carries JSON objects in key order, and a model's unknown members are kept in the
            // order they were read. JSON objects are unordered, so both sides are compared as trees:
            // a member that is missing, extra or a different value still differs, a reordered one
            // does not.
            assert_eq!(
                serde_json::to_value(&actual[index]).expect("the model serialises"),
                serde_json::to_value(&parsed).expect("the model serialises"),
                "{id}[{index}] `{}`: every field",
                parsed.id()
            );
        }
    }
}

/// Every model keeps the numbers a caller reads: the window, the output cap and the price.
#[test]
fn every_model_resolves_with_the_originals_limits() {
    let fixture = fixture();
    let mut chat = 0usize;
    let mut image = 0usize;
    let mut classifier = 0usize;

    for row in fixture["providers"].as_array().expect("providers") {
        let id = row["id"].as_str().expect("an id");
        let models = get_all_builtin_models(id);
        let expected_models = row["models"].as_array().expect("model rows");
        assert_eq!(models.len(), expected_models.len(), "{id}: model count");

        for expected in expected_models {
            let model_id = expected["id"].as_str().expect("a model id");
            let kind = model_type(expected["type"].as_str().expect("a type"));
            let model = models
                .iter()
                .find(|model| model.id() == model_id && model.model_type() == kind)
                .unwrap_or_else(|| panic!("{id}/{model_id}: the catalog has the model"));

            let (context_window, max_tokens, cost) = match model {
                AnyModel::Chat(chat_model) => {
                    chat += 1;
                    (
                        Some(chat_model.context_window),
                        Some(chat_model.max_tokens),
                        Some(&chat_model.cost),
                    )
                }
                AnyModel::Image(image_model) => {
                    image += 1;
                    (None, None, Some(&image_model.cost))
                }
                AnyModel::Classifier(classifier_model) => {
                    classifier += 1;
                    (
                        Some(classifier_model.context_window),
                        None,
                        Some(&classifier_model.cost),
                    )
                }
            };

            assert_eq!(
                context_window.map(|value| value.get()),
                expected["contextWindow"].as_f64(),
                "{id}/{model_id}: contextWindow"
            );
            assert_eq!(
                max_tokens.map(|value| value.get()),
                expected["maxTokens"].as_f64(),
                "{id}/{model_id}: maxTokens"
            );
            assert_eq!(
                serde_json::to_value(cost.expect("a cost")).expect("cost serialises"),
                expected["cost"],
                "{id}/{model_id}: cost"
            );
        }
    }

    assert_eq!(
        (chat, image, classifier),
        (
            fixture["providers"]
                .as_array()
                .expect("providers")
                .iter()
                .map(|row| row["chat"].as_u64().expect("a count") as usize)
                .sum::<usize>(),
            fixture["providers"]
                .as_array()
                .expect("providers")
                .iter()
                .map(|row| row["image"].as_u64().expect("a count") as usize)
                .sum::<usize>(),
            fixture["providers"]
                .as_array()
                .expect("providers")
                .iter()
                .map(|row| row["classifier"].as_u64().expect("a count") as usize)
                .sum::<usize>(),
        ),
        "the totals `--list-models` and the image/classifier getters report"
    );
}

/// Every provider builds, keeps its chat catalog, and can dispatch every chat model.
#[test]
fn every_provider_is_constructible_and_serves_its_chat_models() {
    let fixture = fixture();
    let rows = fixture["providers"].as_array().expect("providers");
    let providers = providers_all::builtin_providers(&transport());
    assert_eq!(providers.len(), rows.len());

    for (provider, row) in providers.iter().zip(rows) {
        let id = provider.id.as_str();
        assert_eq!(id, row["id"].as_str().expect("an id"));
        assert_eq!(
            provider.models().len(),
            row["chat"].as_u64().expect("a count") as usize,
            "{id}: chat catalog"
        );
        assert_eq!(
            provider.all_models().len(),
            get_all_builtin_models(id).len(),
            "{id}: every model type"
        );
        for model in provider.models() {
            let AnyModel::Chat(chat) = model else {
                continue;
            };
            assert!(
                provider.api.for_model(&chat).is_some(),
                "{id}/{}: a stream implementation",
                chat.id
            );
        }
    }
}

/// `--model provider/id` reads the catalog: the original's endpoint, window, cap and price.
///
/// The ids are the ones the old fallback got wrong - `openrouter` and `groq` resolved to a base URL
/// the API does not serve (`https://api.{id}.com/v1`) with a 128k/4096 window and an all-zero price.
#[test]
fn a_model_reference_resolves_to_the_originals_figures() {
    let openrouter = get_builtin_model("openrouter", "anthropic/claude-sonnet-4.5")
        .or_else(|| {
            providers_all::get_builtin_models("openrouter")
                .into_iter()
                .next()
        })
        .expect("openrouter has a chat model");
    // OpenRouter's own models carry `/api`; `/v1` is the provider's endpoint, not the model's.
    assert!(openrouter.base_url.starts_with("https://openrouter.ai/api"));
    assert_ne!(openrouter.base_url, "https://api.openrouter.com/v1");
    assert!(openrouter.context_window.get() > 0.0);
    assert!(openrouter.max_tokens.get() > 0.0);
    assert!(openrouter.cost.input.get() > 0.0);

    let groq = providers_all::get_builtin_models("groq")
        .into_iter()
        .next()
        .expect("groq has a chat model");
    assert_eq!(groq.base_url, "https://api.groq.com/openai/v1");

    // A provider the old table did not carry at all: `zai` resolved to nothing, because the table had
    // eight rows.
    let zai = get_builtin_model("zai", "glm-4.6")
        .or_else(|| providers_all::get_builtin_models("zai").into_iter().next());
    let zai = zai.expect("zai has a chat model");
    assert_eq!(zai.base_url, "https://api.z.ai/api/coding/paas/v4");

    // An id the catalog does not have resolves to nothing rather than to an invented model.
    assert!(get_builtin_model("zai", "not-a-model").is_none());
    assert!(get_builtin_model("not-a-provider", "anything").is_none());
}

/// The `Model` a reference resolves to is a chat model with its provider's own id.
#[test]
fn a_resolved_model_is_a_chat_model_of_its_provider() {
    let models: Vec<Model> = providers_all::get_builtin_models("anthropic");
    assert!(!models.is_empty());
    for model in &models {
        assert_eq!(model.provider.as_str(), "anthropic");
        assert_eq!(model.api.as_str(), "anthropic-messages");
    }
}

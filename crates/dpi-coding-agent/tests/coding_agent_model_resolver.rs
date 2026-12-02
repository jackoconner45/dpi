// The oracle: `core/model-resolver.ts` against the original's answers.
//
// Every expectation in `tests/fixtures/coding_agent_model_resolver.json` was recorded by
// `tools/suites/coding_agent_model_resolver.mjs`, which calls the real `resolveModelReference`,
// `findExactModelReferenceMatch`, `resolveModelScopeFromModels`, `resolveCliModel` and
// `findInitialModel` over a synthetic catalog.
//
// What makes the comparison fair rather than convenient:
//
//   * The catalog is in the fixture, and every expectation is a `provider/id` into it. The models are
//     built from it, so a case cannot pass against a catalog the original never saw.
//   * `usable` is per case rather than global. The same text with and without credentials is recorded,
//     because the tie-break *is* the behaviour: `glm-5` is ambiguous with both providers authenticated
//     and resolves with one.
//   * The whole result is compared, not the model id: a resolved case has a level and a warning, an
//     ambiguous one has its candidate list and usable count, and a miss has its custom-id target.
//   * The scope cases compare the diagnostics too, including their count: a port that reported an
//     ambiguity as a no-match would resolve the same models and still be wrong.

use dpi_ai_core::{JsNumber, Model, ModelThinkingLevel, ProviderId};
use dpi_coding_agent::core::model_resolver::{
    FindInitialModelOptions, InitialModelResult, ModelCatalogLookup, ModelReferenceRequest,
    ModelReferenceResult, ModelScopeDiagnosticCode, ResolveCliModelOptions, ScopedModel,
    ThinkingSuffixPolicy, find_exact_model_reference_match, find_initial_model, resolve_cli_model,
    resolve_model_reference, resolve_model_scope_from_models,
};
use serde_json::Value;

fn fixture() -> Value {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/coding_agent_model_resolver.json");
    let text = std::fs::read_to_string(&path)
        .expect("run tools/gen-golden.mjs coding_agent_model_resolver to create the fixture");
    serde_json::from_str(&text).expect("the fixture is JSON")
}

/// One model with the three identifying fields the resolver reads.
fn model_of(entry: &Value) -> Model {
    Model {
        id: entry["id"].as_str().expect("an id").to_owned(),
        name: entry["name"].as_str().expect("a name").to_owned(),
        provider: ProviderId::from(entry["provider"].as_str().expect("a provider")),
        context_window: JsNumber::from(1.0),
        max_tokens: JsNumber::from(1.0),
        ..Model::default()
    }
}

/// The recorded catalog, in its recorded order.
fn catalog(fixture: &Value) -> Vec<Model> {
    fixture["catalog"]
        .as_array()
        .expect("catalog is an array")
        .iter()
        .map(model_of)
        .collect()
}

fn level(name: &str) -> ModelThinkingLevel {
    match name {
        "off" => ModelThinkingLevel::Off,
        "minimal" => ModelThinkingLevel::Minimal,
        "low" => ModelThinkingLevel::Low,
        "medium" => ModelThinkingLevel::Medium,
        "high" => ModelThinkingLevel::High,
        "xhigh" => ModelThinkingLevel::Xhigh,
        "max" => ModelThinkingLevel::Max,
        other => panic!("the fixture records an unknown level {other}"),
    }
}

fn level_of(value: &Value) -> Option<ModelThinkingLevel> {
    value.as_str().map(level)
}

fn identifier(model: Option<&Model>) -> Option<String> {
    model.map(|model| format!("{}/{}", model.provider.as_str(), model.id))
}

/// A recorded `provider/id`.
fn recorded_identifier(value: &Value) -> Option<String> {
    value.as_str().map(str::to_owned)
}

/// The provider set a case names as usable.
fn usable_set(value: &Value) -> Vec<String> {
    value["usable"]
        .as_array()
        .expect("usable is an array")
        .iter()
        .map(|entry| entry.as_str().expect("a provider").to_owned())
        .collect()
}

#[test]
fn every_recorded_reference_resolves_the_same_way() {
    let fixture = fixture();
    let models = catalog(&fixture);
    let cases = fixture["references"].as_array().expect("references");
    assert!(cases.len() > 40, "the fixture records {}", cases.len());
    for case in cases {
        let input = &case["input"];
        let text = input["text"].as_str().expect("a text");
        let usable = usable_set(input);
        let usable_ref = &usable;
        let usable_fn = |provider: &str| usable_ref.iter().any(|name| name == provider);
        let policy = match input["thinkingSuffix"].as_str().expect("a policy") {
            "none" => ThinkingSuffixPolicy::None,
            "strict" => ThinkingSuffixPolicy::Strict,
            "lenient" => ThinkingSuffixPolicy::Lenient,
            other => panic!("unknown thinking policy {other}"),
        };
        let result = resolve_model_reference(
            &ModelReferenceRequest {
                text: text.to_owned(),
                provider: input["provider"].as_str().map(str::to_owned),
                thinking_suffix: policy,
                fuzzy: input["fuzzy"].as_bool().expect("a fuzzy flag"),
            },
            &models,
            &usable_fn,
        );
        let recorded = &case["result"];
        match (&result, recorded["status"].as_str().expect("a status")) {
            (
                ModelReferenceResult::Resolved {
                    model,
                    thinking_level,
                    warning,
                },
                "resolved",
            ) => {
                assert_eq!(
                    identifier(Some(model)),
                    recorded_identifier(&recorded["model"]),
                    "{text}: model"
                );
                assert_eq!(
                    thinking_level.map(|value| value),
                    level_of(&recorded["thinkingLevel"]),
                    "{text}: thinkingLevel"
                );
                assert_eq!(
                    warning.as_deref(),
                    recorded["warning"].as_str(),
                    "{text}: warning"
                );
            }
            (
                ModelReferenceResult::Ambiguous {
                    candidates,
                    usable_count,
                    thinking_level,
                    warning,
                },
                "ambiguous",
            ) => {
                let expected: Vec<Option<String>> = recorded["candidates"]
                    .as_array()
                    .expect("candidates")
                    .iter()
                    .map(recorded_identifier)
                    .collect();
                let actual: Vec<Option<String>> = candidates
                    .iter()
                    .map(|model| identifier(Some(model)))
                    .collect();
                assert_eq!(actual, expected, "{text}: candidates");
                assert_eq!(
                    *usable_count,
                    recorded["usableCount"].as_u64().expect("a count") as usize,
                    "{text}: usableCount"
                );
                assert_eq!(
                    thinking_level.map(|value| value),
                    level_of(&recorded["thinkingLevel"]),
                    "{text}: thinkingLevel"
                );
                assert_eq!(
                    warning.as_deref(),
                    recorded["warning"].as_str(),
                    "{text}: warning"
                );
            }
            (ModelReferenceResult::NotFound { target }, "not-found") => {
                match (target, recorded["target"].is_null()) {
                    (None, true) => {}
                    (Some(target), false) => {
                        let expected = &recorded["target"];
                        assert_eq!(
                            target.provider,
                            expected["provider"].as_str().expect("a provider"),
                            "{text}: target.provider"
                        );
                        let expected_models: Vec<Option<String>> = expected["providerModels"]
                            .as_array()
                            .expect("providerModels")
                            .iter()
                            .map(recorded_identifier)
                            .collect();
                        let actual: Vec<Option<String>> = target
                            .provider_models
                            .iter()
                            .map(|model| identifier(Some(model)))
                            .collect();
                        assert_eq!(actual, expected_models, "{text}: target.providerModels");
                        assert_eq!(
                            target.model_text,
                            expected["modelText"].as_str().expect("a modelText"),
                            "{text}: target.modelText"
                        );
                        assert_eq!(
                            target.model_id,
                            expected["modelId"].as_str().expect("a modelId"),
                            "{text}: target.modelId"
                        );
                        assert_eq!(
                            target.thinking_level,
                            level_of(&expected["thinkingLevel"]),
                            "{text}: target.thinkingLevel"
                        );
                    }
                    (actual, expected_null) => panic!(
                        "{text}: the target is {actual:?} but the fixture records null: {expected_null}"
                    ),
                }
            }
            (actual, expected) => {
                panic!("{text}: the result is {actual:?}, the fixture says {expected}")
            }
        }
    }
}

#[test]
fn the_exact_match_refuses_suffixes_and_fuzzy_matches() {
    let fixture = fixture();
    let models = catalog(&fixture);
    for case in fixture["exact"].as_array().expect("exact") {
        let text = case["text"].as_str().expect("a text");
        assert_eq!(
            identifier(find_exact_model_reference_match(text, &models).as_ref()),
            recorded_identifier(&case["model"]),
            "findExactModelReferenceMatch({text:?})"
        );
    }
}

#[test]
fn every_recorded_scope_produces_the_same_models_and_diagnostics() {
    let fixture = fixture();
    let models = catalog(&fixture);
    let cases = fixture["scopes"].as_array().expect("scopes");
    assert!(cases.len() > 20, "the fixture records {}", cases.len());
    for case in cases {
        let patterns: Vec<String> = case["patterns"]
            .as_array()
            .expect("patterns")
            .iter()
            .map(|entry| entry.as_str().expect("a pattern").to_owned())
            .collect();
        let result = resolve_model_scope_from_models(&patterns, &models);

        let expected: Vec<(Option<String>, Option<ModelThinkingLevel>)> = case["scopedModels"]
            .as_array()
            .expect("scopedModels")
            .iter()
            .map(|entry| {
                (
                    recorded_identifier(&entry["model"]),
                    level_of(&entry["thinkingLevel"]),
                )
            })
            .collect();
        let actual: Vec<(Option<String>, Option<ModelThinkingLevel>)> = result
            .scoped_models
            .iter()
            .map(|scoped| (identifier(Some(&scoped.model)), scoped.thinking_level))
            .collect();
        assert_eq!(actual, expected, "{patterns:?}: scopedModels");

        let expected_diagnostics: Vec<(String, String, String)> = case["diagnostics"]
            .as_array()
            .expect("diagnostics")
            .iter()
            .map(|entry| {
                (
                    entry["code"].as_str().expect("a code").to_owned(),
                    entry["message"].as_str().expect("a message").to_owned(),
                    entry["pattern"].as_str().expect("a pattern").to_owned(),
                )
            })
            .collect();
        let actual_diagnostics: Vec<(String, String, String)> = result
            .diagnostics
            .iter()
            .map(|entry| {
                (
                    entry.code.as_str().to_owned(),
                    entry.message.clone(),
                    entry.pattern.clone(),
                )
            })
            .collect();
        assert_eq!(
            actual_diagnostics, expected_diagnostics,
            "{patterns:?}: diagnostics"
        );
        // The tag round-trips through its wire spelling, which is what the comparison above relies on.
        for entry in &result.diagnostics {
            assert!(
                [
                    ModelScopeDiagnosticCode::NoMatch,
                    ModelScopeDiagnosticCode::InvalidThinkingLevel,
                    ModelScopeDiagnosticCode::Ambiguous,
                ]
                .contains(&entry.code)
            );
        }
    }
}

/// The recorded catalog as the resolver sees it.
struct Catalog {
    models: Vec<Model>,
    available: Vec<Model>,
    auth: Vec<String>,
}

impl ModelCatalogLookup for Catalog {
    fn model(&self, provider: &str, model_id: &str) -> Option<Model> {
        self.models
            .iter()
            .find(|model| model.provider.as_str() == provider && model.id == model_id)
            .cloned()
    }

    fn available(&self) -> Vec<Model> {
        self.available.clone()
    }

    fn has_configured_auth(&self, provider: &str) -> bool {
        self.auth.iter().any(|name| name == provider)
    }
}

#[test]
fn every_recorded_cli_model_resolves_the_same_way() {
    let fixture = fixture();
    let models = catalog(&fixture);
    let cases = fixture["cli"].as_array().expect("cli");
    assert!(cases.len() > 20, "the fixture records {}", cases.len());
    for case in cases {
        let label = case["label"].as_str().expect("a label");
        let input = &case["input"];
        let auth: Vec<String> = input["auth"]
            .as_array()
            .expect("auth")
            .iter()
            .map(|entry| entry.as_str().expect("a provider").to_owned())
            .collect();
        let pool = if input["emptyCatalog"].as_bool().expect("emptyCatalog") {
            Vec::new()
        } else {
            models.clone()
        };
        let usable = |provider: &str| auth.iter().any(|name| name == provider);
        let result = resolve_cli_model(&ResolveCliModelOptions {
            cli_provider: input["cliProvider"].as_str(),
            cli_model: input["cliModel"].as_str(),
            cli_thinking: level_of(&input["cliThinking"]),
            inline_api_key: input["inlineApiKey"].as_bool().expect("inlineApiKey"),
            models: &pool,
            has_configured_auth: &usable,
        });
        assert_eq!(
            identifier(result.model.as_ref()),
            recorded_identifier(&case["model"]),
            "{label}: model"
        );
        assert_eq!(
            result.thinking_level,
            level_of(&case["thinkingLevel"]),
            "{label}: thinkingLevel"
        );
        assert_eq!(
            result.warning.as_deref(),
            case["warning"].as_str(),
            "{label}: warning"
        );
        assert_eq!(
            result.error.as_deref(),
            case["error"].as_str(),
            "{label}: error"
        );
    }
}

#[test]
fn every_recorded_initial_model_is_the_same_choice() {
    let fixture = fixture();
    let models = catalog(&fixture);
    let cases = fixture["initial"].as_array().expect("initial");
    assert!(cases.len() > 10, "the fixture records {}", cases.len());
    for case in cases {
        let label = case["label"].as_str().expect("a label");
        let input = &case["input"];
        let auth: Vec<String> = input["auth"]
            .as_array()
            .expect("auth")
            .iter()
            .map(|entry| entry.as_str().expect("a provider").to_owned())
            .collect();
        let available: Vec<Model> = {
            let mut out = Vec::new();
            for entry in input["available"].as_array().expect("available") {
                let reference = entry.as_str().expect("a reference");
                let (provider, id) = reference.split_once('/').expect("provider/id");
                out.push(
                    models
                        .iter()
                        .find(|model| model.provider.as_str() == provider && model.id == id)
                        .unwrap_or_else(|| panic!("{label}: {reference} is in the catalog"))
                        .clone(),
                );
            }
            out
        };
        let scoped: Vec<ScopedModel> = input["scoped"]
            .as_array()
            .expect("scoped")
            .iter()
            .map(|entry| {
                let reference = entry.as_str().expect("a reference");
                let (reference, suffix) = match reference.split_once(':') {
                    Some((reference, suffix)) => (reference, Some(level(suffix))),
                    None => (reference, None),
                };
                let (provider, id) = reference.split_once('/').expect("provider/id");
                ScopedModel {
                    model: models
                        .iter()
                        .find(|model| model.provider.as_str() == provider && model.id == id)
                        .unwrap_or_else(|| panic!("{label}: {reference} is in the catalog"))
                        .clone(),
                    thinking_level: suffix,
                }
            })
            .collect();
        let thinking_levels: Vec<(String, ModelThinkingLevel)> = input["modelThinkingLevels"]
            .as_object()
            .expect("modelThinkingLevels")
            .iter()
            .map(|(key, value)| (key.clone(), level(value.as_str().expect("a level"))))
            .collect();
        let catalog = Catalog {
            models: models.clone(),
            available,
            auth,
        };
        let result: InitialModelResult = find_initial_model(&FindInitialModelOptions {
            scoped_models: &scoped,
            is_continuing: input["isContinuing"].as_bool().expect("isContinuing"),
            default_provider: input["defaultProvider"].as_str(),
            default_model_id: input["defaultModelId"].as_str(),
            default_thinking_level: level_of(&input["defaultThinkingLevel"]),
            model_thinking_levels: &thinking_levels,
            catalog: &catalog,
        });
        assert_eq!(
            identifier(result.model.as_ref()),
            recorded_identifier(&case["model"]),
            "{label}: model"
        );
        assert_eq!(
            result.thinking_level,
            level(case["thinkingLevel"].as_str().expect("a level")),
            "{label}: thinkingLevel"
        );
        assert_eq!(
            result.fallback_message,
            case["fallbackMessage"].as_str().map(str::to_owned),
            "{label}: fallbackMessage"
        );
    }
}

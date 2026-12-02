// The registry's behaviour, against rows recorded from the real `createModels`.
//
// `tests/fixtures/models_registry.json` was produced by registering three providers in the original -
// one healthy, one healthy, and one whose `getModels()` throws - and recording what each read
// answered. Every assertion below reads a recorded value rather than a literal, so a change in the
// original shows up as a failing test rather than a silently stale comment.
//
// The behaviour these rows pin is the best-effort rule: a throwing provider contributes nothing and
// does not take the other providers down. That is the property a caller relies on when one provider
// is broken but their model picker must still work.

use std::sync::Arc;

use dpi_ai::models_registry::{ModelsRegistry, ProviderEntry, models_are_equal};
use dpi_ai_core::ids::ProviderId;
use dpi_ai_core::{AnyModel, Model, ModelType};

fn fixture() -> serde_json::Value {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/models_registry.json"
    );
    let text =
        std::fs::read_to_string(path).unwrap_or_else(|error| panic!("read fixture: {error}"));
    serde_json::from_str(&text).unwrap_or_else(|error| panic!("parse fixture: {error}"))
}

struct Fake {
    id: ProviderId,
    models: Result<Vec<Model>, String>,
}

impl ProviderEntry for Fake {
    fn id(&self) -> &ProviderId {
        &self.id
    }

    fn models(&self) -> Result<Vec<Model>, String> {
        self.models.clone()
    }

    fn models_of_type(&self, model_type: ModelType) -> Result<Vec<AnyModel>, String> {
        Ok(self
            .models()?
            .into_iter()
            .map(AnyModel::Chat)
            .filter(|model| model.model_type() == model_type)
            .collect())
    }

    fn all_models(&self) -> Result<Vec<AnyModel>, String> {
        Ok(self.models()?.into_iter().map(AnyModel::Chat).collect())
    }
}

fn healthy(id: &str, model_id: &str) -> Arc<dyn ProviderEntry> {
    let text = format!(
        r#"{{"id":"{model_id}","name":"{model_id}","api":"openai-completions",
            "provider":"{id}","baseUrl":"https://x/v1","input":["text"],"reasoning":false,
            "cost":{{"input":1,"output":2,"cacheRead":0.1,"cacheWrite":0}},
            "contextWindow":8000,"maxTokens":1000}}"#
    );
    let model: Model = serde_json::from_str(&text).expect("model parses");
    Arc::new(Fake {
        id: ProviderId::from(id),
        models: Ok(vec![model]),
    })
}

fn failing(id: &str) -> Arc<dyn ProviderEntry> {
    Arc::new(Fake {
        id: ProviderId::from(id),
        models: Err("provider exploded".to_string()),
    })
}

fn registry() -> ModelsRegistry {
    let mut registry = ModelsRegistry::new();
    registry.set_provider(healthy("good", "a"));
    registry.set_provider(failing("bad"));
    registry.set_provider(healthy("also", "b"));
    registry
}

fn recorded_ids(value: &serde_json::Value) -> Vec<String> {
    value
        .as_array()
        .unwrap_or_else(|| panic!("expected a list, got {value}"))
        .iter()
        .map(|entry| entry.as_str().expect("an id").to_string())
        .collect()
}

#[test]
fn the_recorded_reads_match() {
    let recorded = fixture();
    let registry = registry();

    assert_eq!(
        registry
            .models(None)
            .iter()
            .map(|model| model.id.clone())
            .collect::<Vec<_>>(),
        recorded_ids(&recorded["allIds"]),
        "across all providers"
    );
    assert_eq!(
        registry
            .all_models(None)
            .iter()
            .map(|model| model.id().to_string())
            .collect::<Vec<_>>(),
        recorded_ids(&recorded["allOfTypeIds"])
    );
    assert!(
        registry.models(Some(&ProviderId::from("bad"))).is_empty(),
        "a failing provider yields nothing: recorded {:?}",
        recorded["bad"]
    );
    assert!(
        registry.models(Some(&ProviderId::from("nope"))).is_empty(),
        "an unknown provider yields nothing: recorded {:?}",
        recorded["unknown"]
    );
    assert_eq!(
        registry
            .models(Some(&ProviderId::from("good")))
            .iter()
            .map(|model| model.id.clone())
            .collect::<Vec<_>>(),
        recorded_ids(&recorded["good"])
    );
}

#[test]
fn the_recorded_lookups_match() {
    let recorded = fixture();
    let registry = registry();
    let good = ProviderId::from("good");

    assert_eq!(
        registry.model(&good, "a").map(|model| model.id),
        recorded["getModelFound"].as_str().map(str::to_string)
    );
    assert!(
        registry.model(&good, "zzz").is_none() && recorded["getModelMissing"].is_null(),
        "a missing id is not found"
    );
    assert!(
        registry.model(&ProviderId::from("nope"), "a").is_none()
            && recorded["getModelUnknownProvider"].is_null(),
        "an unknown provider is not found"
    );
    assert!(
        registry.model(&ProviderId::from("bad"), "a").is_none()
            && recorded["getModelFailingProvider"].is_null(),
        "a failing provider is not found rather than an error"
    );
}

#[test]
fn the_recorded_provider_order_matches_through_replace_delete_and_clear() {
    let recorded = fixture();
    let mut registry = registry();
    let ids = |registry: &ModelsRegistry| -> Vec<String> {
        registry
            .providers()
            .iter()
            .map(|entry| entry.id().as_str().to_string())
            .collect()
    };

    assert_eq!(ids(&registry), recorded_ids(&recorded["providerIds"]));

    // Re-registration replaces in place: the order is unchanged and the new models are what answer.
    registry.set_provider(healthy("good", "fresh"));
    assert_eq!(
        ids(&registry),
        recorded_ids(&recorded["providerIdsAfterReplace"])
    );
    assert_eq!(
        registry
            .models(Some(&ProviderId::from("good")))
            .iter()
            .map(|model| model.id.clone())
            .collect::<Vec<_>>(),
        recorded_ids(&recorded["goodAfterReplace"])
    );

    registry.delete_provider(&ProviderId::from("good"));
    assert_eq!(
        ids(&registry),
        recorded_ids(&recorded["providerIdsAfterDelete"])
    );
    assert!(
        registry.models(Some(&ProviderId::from("good"))).is_empty()
            && recorded["goodAfterDelete"]
                .as_array()
                .is_some_and(Vec::is_empty),
        "a deleted provider has no models"
    );

    registry.clear_providers();
    assert_eq!(
        ids(&registry),
        recorded_ids(&recorded["providerIdsAfterClear"])
    );
}

#[test]
fn the_recorded_equality_rows_match() {
    let recorded = fixture();
    let model = |provider: &str, id: &str| {
        let text = format!(
            r#"{{"id":"{id}","name":"{id}","api":"openai-completions","provider":"{provider}",
                "baseUrl":"https://x/v1","input":["text"],"reasoning":false,
                "cost":{{"input":1,"output":2,"cacheRead":0.1,"cacheWrite":0}},
                "contextWindow":8000,"maxTokens":1000}}"#
        );
        AnyModel::Chat(serde_json::from_str(&text).expect("model parses"))
    };
    let a = model("one", "a");
    let same = model("one", "a");
    let id_differs = model("one", "b");
    let provider_differs = model("two", "a");

    let equals = &recorded["equals"];
    assert_eq!(
        models_are_equal(Some(&a), Some(&same)),
        equals["same"].as_bool().expect("same")
    );
    assert_eq!(
        models_are_equal(Some(&a), Some(&id_differs)),
        equals["idDiffers"].as_bool().expect("idDiffers")
    );
    assert_eq!(
        models_are_equal(Some(&a), Some(&provider_differs)),
        equals["providerDiffers"]
            .as_bool()
            .expect("providerDiffers")
    );
    assert_eq!(
        models_are_equal(None, Some(&a)),
        equals["nullVsModel"].as_bool().expect("nullVsModel")
    );
    assert_eq!(
        models_are_equal(Some(&a), None),
        equals["modelVsUndefined"]
            .as_bool()
            .expect("modelVsUndefined")
    );
    assert_eq!(
        models_are_equal(None, None),
        equals["bothAbsent"].as_bool().expect("bothAbsent")
    );
}

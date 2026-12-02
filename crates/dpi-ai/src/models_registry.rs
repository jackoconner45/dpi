// The provider registry: `Models` from `models.ts`, minus refresh and auth.
//
// This is the piece that was blocking everything else. A `Provider` owns a model list and a set of
// stream functions; the registry dispatches a request to the provider that owns the model and is
// best-effort about a provider that throws - which is the property worth getting exactly right,
// because a broken provider must not take down every other provider's model list.
//
// Measured from `ModelsImpl`:
//
//   * `getModels(provider)` returns `[]` for an unknown provider, and `[]` for a provider whose
//     `getModels()` **throws** rather than propagating the error.
//   * `getModels()` across all providers **skips** a throwing provider and returns the rest, so one
//     ill-behaved provider cannot blank the whole list.
//   * `getModel(provider, id)` is a sync lookup against the last-known list, so an unknown provider,
//     a throwing provider and an absent id are all simply "not found".
//   * `setProvider` replaces by id and keeps insertion order for a new id, so `getProviders()` is
//     stable across re-registration.
//
// The rest of the `Models` surface lives in sibling modules: the credential store and auth resolution
// in [`crate::auth`], the dynamic-catalog refresh in [`crate::catalog_refresh`], the availability
// filters in [`crate::provider_catalog`], and `stream`/`images`/`classify` dispatch in
// [`crate::models_facade`]. This module is the read side: providers by id and their model lists.
//
// `modelsAreEqual` lives here too: it compares type, id and provider, and answers `false` when either
// side is absent - which is why it takes `Option`s rather than requiring both models.

use dpi_ai_core::ids::ProviderId;
use dpi_ai_core::{AnyModel, Model, ModelType};

/// `modelsAreEqual`: same type, id and provider. Absent on either side is never equal.
///
/// A port that compared by serialising the two models would also be correct but would allocate on
/// every comparison and could differ on a field that does not identify a model, such as a refreshed
/// price. Type, id and provider are exactly the identity the original defines.
#[must_use]
pub fn models_are_equal(a: Option<&AnyModel>, b: Option<&AnyModel>) -> bool {
    let (Some(a), Some(b)) = (a, b) else {
        return false;
    };
    a.model_type() == b.model_type() && a.id() == b.id() && a.provider() == b.provider()
}

/// The model list and identity of one provider, as the registry sees it.
///
/// `models` returns `Result` rather than panicking because the original's `getModels()` can throw and
/// the registry swallows that; a provider that never fails returns `Ok`.
pub trait ProviderEntry: Send + Sync {
    /// The provider's id, which is also its key in the registry.
    fn id(&self) -> &ProviderId;

    /// The last-known chat models, or an error the registry turns into an empty list.
    fn models(&self) -> Result<Vec<Model>, String>;

    /// The last-known models of one type, or an error the registry turns into an empty list.
    fn models_of_type(&self, model_type: ModelType) -> Result<Vec<AnyModel>, String>;

    /// Every model of every type, or an error the registry turns into an empty list.
    fn all_models(&self) -> Result<Vec<AnyModel>, String>;
}

/// How `getModels(provider)` answers for one provider, and how `getModels()` answers across all.
///
/// Both are the same rule applied at different scopes: a failure becomes an empty contribution rather
/// than an error, so the caller always gets a list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProviderFailure {
    /// The failure is local to one provider's lookup: yield nothing for it.
    YieldsNothing,
}

/// The `Models` read surface: providers by id, and their models.
pub struct ModelsRegistry {
    /// Insertion-ordered so `providers()` is stable across re-registration.
    entries: Vec<std::sync::Arc<dyn ProviderEntry>>,
}

impl Default for ModelsRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl ModelsRegistry {
    /// An empty registry, which is what `createModels()` starts as.
    #[must_use]
    pub fn new() -> Self {
        Self {
            entries: Vec::new(),
        }
    }

    /// `setProvider`: replace by id, or append when the id is new.
    pub fn set_provider(&mut self, provider: std::sync::Arc<dyn ProviderEntry>) {
        if let Some(existing) = self
            .entries
            .iter_mut()
            .find(|entry| entry.id() == provider.id())
        {
            *existing = provider;
            return;
        }
        self.entries.push(provider);
    }

    /// `deleteProvider`.
    pub fn delete_provider(&mut self, id: &ProviderId) {
        self.entries.retain(|entry| entry.id() != id);
    }

    /// `clearProviders`.
    pub fn clear_providers(&mut self) {
        self.entries.clear();
    }

    /// `getProviders`: every provider, in registration order.
    #[must_use]
    pub fn providers(&self) -> Vec<std::sync::Arc<dyn ProviderEntry>> {
        self.entries.clone()
    }

    /// `getProvider`.
    #[must_use]
    pub fn provider(&self, id: &ProviderId) -> Option<std::sync::Arc<dyn ProviderEntry>> {
        self.entries
            .iter()
            .find(|entry| entry.id() == id)
            .map(std::sync::Arc::clone)
    }

    /// `getModels(provider)` and `getModels()`: one provider's models, or every provider's.
    ///
    /// An unknown provider is empty; a failing provider contributes nothing. Never an error, because
    /// the original never throws here.
    #[must_use]
    pub fn models(&self, provider: Option<&ProviderId>) -> Vec<Model> {
        match provider {
            Some(id) => self
                .entries
                .iter()
                .find(|entry| entry.id() == id)
                .and_then(|entry| entry.models().ok())
                .unwrap_or_default(),
            None => {
                let mut models = Vec::new();
                for entry in &self.entries {
                    // Best-effort: an ill-behaved provider yields no models.
                    if let Ok(found) = entry.models() {
                        models.extend(found);
                    }
                }
                models
            }
        }
    }

    /// `getModelsOfType(type, provider)`.
    #[must_use]
    pub fn models_of_type(
        &self,
        model_type: ModelType,
        provider: Option<&ProviderId>,
    ) -> Vec<AnyModel> {
        match provider {
            Some(id) => self
                .entries
                .iter()
                .find(|entry| entry.id() == id)
                .and_then(|entry| entry.models_of_type(model_type).ok())
                .unwrap_or_default(),
            None => {
                let mut models = Vec::new();
                for entry in &self.entries {
                    if let Ok(found) = entry.models_of_type(model_type) {
                        models.extend(found);
                    }
                }
                models
            }
        }
    }

    /// `getAllModels(provider)`: every model of every type.
    #[must_use]
    pub fn all_models(&self, provider: Option<&ProviderId>) -> Vec<AnyModel> {
        match provider {
            Some(id) => self
                .entries
                .iter()
                .find(|entry| entry.id() == id)
                .and_then(|entry| entry.all_models().ok())
                .unwrap_or_default(),
            None => {
                let mut models = Vec::new();
                for entry in &self.entries {
                    if let Ok(found) = entry.all_models() {
                        models.extend(found);
                    }
                }
                models
            }
        }
    }

    /// `getModel(provider, id)`: a chat model by id, against the last-known list.
    ///
    /// A sync lookup, so an unknown provider or a failing one is "not found" rather than an error.
    #[must_use]
    pub fn model(&self, provider: &ProviderId, id: &str) -> Option<Model> {
        self.models(Some(provider))
            .into_iter()
            .find(|model| model.id == id)
    }

    /// `getModelOfType(type, provider, id)`.
    #[must_use]
    pub fn model_of_type(
        &self,
        model_type: ModelType,
        provider: &ProviderId,
        id: &str,
    ) -> Option<AnyModel> {
        self.models_of_type(model_type, Some(provider))
            .into_iter()
            .find(|model| model.id() == id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A provider whose model list succeeds or fails on demand.
    struct Fake {
        id: ProviderId,
        models: Result<Vec<Model>, String>,
    }

    impl Fake {
        fn ok(id: &str, models: Vec<Model>) -> std::sync::Arc<dyn ProviderEntry> {
            std::sync::Arc::new(Self {
                id: ProviderId::from(id),
                models: Ok(models),
            })
        }

        fn failing(id: &str) -> std::sync::Arc<dyn ProviderEntry> {
            std::sync::Arc::new(Self {
                id: ProviderId::from(id),
                models: Err("provider exploded".to_string()),
            })
        }
    }

    impl ProviderEntry for Fake {
        fn id(&self) -> &ProviderId {
            &self.id
        }

        fn models(&self) -> Result<Vec<Model>, String> {
            self.models.clone()
        }

        fn models_of_type(&self, model_type: ModelType) -> Result<Vec<AnyModel>, String> {
            // Every model this fake holds is a chat model, so a chat filter keeps them all and any
            // other type keeps none.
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

    fn model(provider: &str, id: &str) -> Model {
        // The full required set: a model with `reasoning` and prices is what the catalog carries,
        // and a partial literal fails to parse before any registry rule is reached.
        let text = format!(
            r#"{{"id":"{id}","name":"{id}","api":"openai-completions","provider":"{provider}",
                "baseUrl":"https://x/v1","input":["text"],"reasoning":false,
                "cost":{{"input":1,"output":2,"cacheRead":0.1,"cacheWrite":0}},
                "contextWindow":8000,"maxTokens":1000}}"#
        );
        serde_json::from_str(&text).expect("model parses")
    }

    #[test]
    fn an_unknown_provider_has_no_models() {
        let registry = ModelsRegistry::new();
        assert!(registry.models(Some(&ProviderId::from("nope"))).is_empty());
        assert!(registry.model(&ProviderId::from("nope"), "m").is_none());
    }

    /// A failing provider yields nothing rather than propagating: this is the property that keeps one
    /// broken provider from blanking a caller's model picker.
    #[test]
    fn a_failing_provider_yields_nothing() {
        let mut registry = ModelsRegistry::new();
        registry.set_provider(Fake::failing("bad"));
        assert!(registry.models(Some(&ProviderId::from("bad"))).is_empty());
    }

    /// Across all providers a failure is skipped and the healthy providers still answer.
    #[test]
    fn one_failing_provider_does_not_blank_the_others() {
        let mut registry = ModelsRegistry::new();
        registry.set_provider(Fake::ok("good", vec![model("good", "a")]));
        registry.set_provider(Fake::failing("bad"));
        registry.set_provider(Fake::ok("also", vec![model("also", "b")]));
        let models = registry.models(None);
        let ids: Vec<&str> = models.iter().map(|model| model.id.as_str()).collect();
        assert_eq!(ids, vec!["a", "b"], "the healthy providers still answer");
    }

    #[test]
    fn providers_keep_registration_order_and_reregistration_replaces_in_place() {
        let mut registry = ModelsRegistry::new();
        registry.set_provider(Fake::ok("one", vec![]));
        registry.set_provider(Fake::ok("two", vec![]));
        registry.set_provider(Fake::ok("one", vec![model("one", "fresh")]));
        let ids: Vec<String> = registry
            .providers()
            .iter()
            .map(|entry| entry.id().as_str().to_string())
            .collect();
        assert_eq!(ids, vec!["one", "two"], "replaced in place, not appended");
        assert_eq!(
            registry.models(Some(&ProviderId::from("one")))[0].id,
            "fresh",
            "the replacement took effect"
        );
    }

    #[test]
    fn delete_and_clear() {
        let mut registry = ModelsRegistry::new();
        registry.set_provider(Fake::ok("one", vec![model("one", "a")]));
        registry.set_provider(Fake::ok("two", vec![model("two", "b")]));
        registry.delete_provider(&ProviderId::from("one"));
        assert_eq!(registry.providers().len(), 1);
        assert!(registry.models(Some(&ProviderId::from("one"))).is_empty());
        registry.clear_providers();
        assert!(registry.providers().is_empty());
    }

    #[test]
    fn a_model_is_found_by_id_within_its_provider() {
        let mut registry = ModelsRegistry::new();
        registry.set_provider(Fake::ok("one", vec![model("one", "a"), model("one", "b")]));
        assert_eq!(
            registry
                .model(&ProviderId::from("one"), "b")
                .map(|model| model.id),
            Some("b".to_string())
        );
        assert!(
            registry
                .model(&ProviderId::from("one"), "missing")
                .is_none()
        );
        // The same id in another provider is not this provider's model.
        assert!(registry.model(&ProviderId::from("two"), "a").is_none());
    }

    #[test]
    fn models_of_type_and_all_models() {
        let mut registry = ModelsRegistry::new();
        registry.set_provider(Fake::ok("one", vec![model("one", "a")]));
        assert_eq!(registry.models_of_type(ModelType::Chat, None).len(), 1);
        assert!(registry.models_of_type(ModelType::Image, None).is_empty());
        assert_eq!(registry.all_models(None).len(), 1);
    }

    #[test]
    fn models_are_equal_compares_type_id_and_provider() {
        let a = AnyModel::Chat(model("one", "a"));
        let same = AnyModel::Chat(model("one", "a"));
        let other_id = AnyModel::Chat(model("one", "b"));
        let other_provider = AnyModel::Chat(model("two", "a"));
        assert!(models_are_equal(Some(&a), Some(&same)));
        assert!(!models_are_equal(Some(&a), Some(&other_id)));
        assert!(!models_are_equal(Some(&a), Some(&other_provider)));
    }

    #[test]
    fn an_absent_model_is_never_equal() {
        let a = AnyModel::Chat(model("one", "a"));
        assert!(!models_are_equal(None, Some(&a)));
        assert!(!models_are_equal(Some(&a), None));
        assert!(!models_are_equal(None, None));
    }
}

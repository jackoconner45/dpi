// The static image-model catalog reads: `image-models.ts`.
//
// Three `@deprecated` lookups over the generated catalog restricted to image models. The catalog
// itself is [`crate::providers_all`]'s (`get_builtin_image_models` per provider, parsed from
// `providers_data/*.json`); what this file owns is the shape the lookups depend on: a provider is
// listed only when it has at least one image model, and models are keyed by id inside a provider, so
// a repeated id keeps the first position and the last value - which is what `Map.set` does and what a
// `HashMap` here would lose.
//
// A caller with a catalog (the port of `providers/all.ts`, or a test) builds [`ImageModels`] from it
// and gets the same answers the original's module-level map gives.

use dpi_ai_core::ImageModel;
use dpi_ai_core::json::OrderedMap;

/// The image models of every provider that has one, keyed by provider then by model id.
#[derive(Clone, Debug, Default)]
pub struct ImageModels {
    by_provider: OrderedMap<Vec<ImageModel>>,
}

impl ImageModels {
    /// Builds the map from a catalog's per-provider entries.
    ///
    /// Providers with no image model are dropped, as the original's `if (imageModels.size > 0)` does,
    /// and a repeated id inside one provider keeps its first position with its last value.
    #[must_use]
    pub fn from_catalog(entries: impl IntoIterator<Item = (String, Vec<ImageModel>)>) -> Self {
        let mut by_provider = OrderedMap::new();
        for (provider, models) in entries {
            let mut deduped: Vec<ImageModel> = Vec::with_capacity(models.len());
            for model in models {
                match deduped.iter().position(|known| known.id == model.id) {
                    Some(index) => deduped[index] = model,
                    None => deduped.push(model),
                }
            }
            if !deduped.is_empty() {
                by_provider.insert(provider, deduped);
            }
        }
        Self { by_provider }
    }

    /// `getImageModel`: one model by provider and id, if the catalog has it.
    #[must_use]
    pub fn get(&self, provider: &str, model_id: &str) -> Option<&ImageModel> {
        self.by_provider
            .get(provider)
            .and_then(|models| models.iter().find(|model| model.id == model_id))
    }

    /// `getImageProviders`: the providers with at least one image model, in catalog order.
    #[must_use]
    pub fn providers(&self) -> Vec<&str> {
        self.by_provider.keys().collect()
    }

    /// `getImageModels`: one provider's image models, or an empty list for a provider without any.
    #[must_use]
    pub fn models(&self, provider: &str) -> &[ImageModel] {
        self.by_provider.get(provider).map_or(&[], Vec::as_slice)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn model(id: &str, name: &str) -> ImageModel {
        serde_json::from_str(&format!(
            r#"{{"type":"image","id":"{id}","name":"{name}","api":"openrouter-images",
                "provider":"openrouter","baseUrl":"https://example.test","input":["text"],
                "cost":{{"input":0,"output":0,"cacheRead":0,"cacheWrite":0}},"output":["image"]}}"#
        ))
        .expect("model")
    }

    fn catalog() -> ImageModels {
        ImageModels::from_catalog([
            ("empty".to_string(), Vec::new()),
            (
                "openrouter".to_string(),
                vec![
                    model("flux", "Flux"),
                    model("flux-2", "Flux 2"),
                    model("flux", "Flux again"),
                ],
            ),
        ])
    }

    #[test]
    fn a_provider_without_an_image_model_is_not_listed() {
        assert_eq!(catalog().providers(), vec!["openrouter"]);
    }

    #[test]
    fn a_repeated_id_keeps_its_first_position_and_last_value() {
        let catalog = catalog();
        let ids: Vec<&str> = catalog
            .models("openrouter")
            .iter()
            .map(|model| model.id.as_str())
            .collect();
        assert_eq!(ids, vec!["flux", "flux-2"]);
        assert_eq!(
            catalog
                .get("openrouter", "flux")
                .map(|model| model.name.as_str()),
            Some("Flux again")
        );
    }

    #[test]
    fn an_unknown_provider_or_id_is_empty() {
        let catalog = catalog();
        assert!(catalog.models("nope").is_empty());
        assert!(catalog.get("openrouter", "nope").is_none());
        assert!(catalog.get("nope", "flux").is_none());
    }
}

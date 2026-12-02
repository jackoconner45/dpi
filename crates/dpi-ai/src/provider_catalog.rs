// The provider catalog: `createModels`' registry plus `getAvailable`/`getAllAvailable`.
//
// A registry of providers keyed by id, and the rule for which models a caller may actually use.
// Measured from the real `createModels`:
//
//     unconfigured provider         -> contributes nothing to either list
//     configured provider           -> `getAvailable` is its chat models
//     filterModels                  -> applied to chat models only
//     getAllModels + filterModels   -> non-chat models are kept *unfiltered*:
//                                      `!isChat || availableChatIds.has(id)`, so an image model
//                                      survives even when a chat model of the same id is filtered out.
//                                      I assumed the opposite while writing the probe and the
//                                      measurement corrected it.
//     filterAllModels               -> replaces the whole rule, applied to every model type
//     unknown provider id           -> empty, not an error
//
// The availability rule is `async` in the original because it reads each provider's credential first
// and skips the ones that are not configured; here that is the caller's store passed in, so the rule
// stays a plain function over the providers and a lookup.
//
// The dynamic-catalog and credential-write sides live in [`crate::catalog_refresh`] and
// [`crate::auth`]; this type is the read side, including each provider's `filterModels` and
// `filterAllModels` (which see the provider's stored credential, as the original's do).

use std::sync::Arc;

use dpi_ai_core::AnyModel;

use crate::auth::{Credential, ProviderAuth};
use crate::provider_registry::Provider;

/// A provider's model filter: the models, whether every type is wanted, and the provider's stored
/// credential, to the kept models.
///
/// The credential is what the original's `filterModels(models, credential)` reads: GitHub Copilot's
/// account allow-list and OpenAI's OAuth-vs-api-key rule are both decisions about the credential,
/// so a filter that could not see it would have to be a constant.
pub type CatalogFilter =
    Arc<dyn Fn(&[AnyModel], bool, Option<&Credential>) -> Vec<AnyModel> + Send + Sync>;

/// A provider's credential-specific availability policy.
///
/// `filter_all` replaces `filter` entirely for the all-types list, which is the original's
/// `filterAllModels ?? filterModels` precedence.
#[derive(Default)]
pub struct CatalogFilters {
    /// `filterModels`: applied to chat models.
    pub filter: Option<CatalogFilter>,
    /// `filterAllModels`: applied to every type, replacing `filter`.
    pub filter_all: Option<CatalogFilter>,
}

impl std::fmt::Debug for CatalogFilters {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("CatalogFilters")
            .field("filter", &self.filter.is_some())
            .field("filter_all", &self.filter_all.is_some())
            .finish()
    }
}

/// One catalog entry: a provider and the policy that filters its models.
pub struct CatalogEntry {
    /// The provider.
    pub provider: Arc<Provider>,
    /// Its availability policy.
    pub filters: CatalogFilters,
}

impl std::fmt::Debug for CatalogEntry {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("CatalogEntry")
            .field("provider", &self.provider)
            .field("filters", &self.filters)
            .finish()
    }
}

/// `createModels`: the providers a caller can ask for.
#[derive(Default)]
pub struct Catalog {
    entries: Vec<CatalogEntry>,
}

impl std::fmt::Debug for Catalog {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Catalog")
            .field(
                "ids",
                &self
                    .entries
                    .iter()
                    .map(|entry| entry.provider.id.as_str())
                    .collect::<Vec<_>>(),
            )
            .finish()
    }
}

impl Catalog {
    /// An empty catalog.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// `setProvider`: register or replace by id.
    ///
    /// Replacement rather than append, because the original keys on id: registering the same provider
    /// twice must not produce two entries whose models appear twice.
    pub fn set_provider(&mut self, entry: CatalogEntry) {
        match self
            .entries
            .iter_mut()
            .find(|existing| existing.provider.id == entry.provider.id)
        {
            Some(existing) => *existing = entry,
            None => self.entries.push(entry),
        }
    }

    /// `providers.get(id)`.
    #[must_use]
    pub fn get(&self, provider_id: &str) -> Option<&Arc<Provider>> {
        self.entries
            .iter()
            .find(|entry| entry.provider.id == provider_id)
            .map(|entry| &entry.provider)
    }

    /// Every registered provider, in registration order.
    #[must_use]
    pub fn providers(&self) -> Vec<&Arc<Provider>> {
        self.entries.iter().map(|entry| &entry.provider).collect()
    }

    /// `getAvailable`: the chat models a caller may use.
    ///
    /// `configured(id)` reports whether the provider resolved a credential; an unconfigured provider
    /// contributes nothing, which is how the original treats `checkProviderAuth` returning undefined.
    #[must_use]
    pub fn available(
        &self,
        provider_id: Option<&str>,
        configured: &dyn Fn(&str, &ProviderAuth) -> Option<Option<Credential>>,
    ) -> Vec<AnyModel> {
        self.authenticated(provider_id, configured)
            .into_iter()
            .flat_map(|(entry, credential)| {
                let models = entry.provider.models().to_vec();
                match entry.filters.filter.as_ref() {
                    Some(filter) => filter(&models, true, credential.as_ref()),
                    None => models,
                }
            })
            .collect()
    }

    /// `getAllAvailable`: every model type a caller may use.
    ///
    /// The fallback when a provider has `filter` but no `filter_all` is
    /// `!isChat || available_chat_ids.contains(id)`: chat models are filtered, and every non-chat
    /// model is kept. Measured: an image model whose id a chat filter removed still appears.
    #[must_use]
    pub fn all_available(
        &self,
        provider_id: Option<&str>,
        configured: &dyn Fn(&str, &ProviderAuth) -> Option<Option<Credential>>,
    ) -> Vec<AnyModel> {
        self.authenticated(provider_id, configured)
            .into_iter()
            .flat_map(|(entry, credential)| {
                let models = entry.provider.all_models().to_vec();
                if let Some(filter_all) = entry.filters.filter_all.as_ref() {
                    return filter_all(&models, true, credential.as_ref());
                }
                let Some(filter) = entry.filters.filter.as_ref() else {
                    return models;
                };
                let chat_models = entry.provider.models().to_vec();
                let available_chat: Vec<String> = filter(&chat_models, true, credential.as_ref())
                    .into_iter()
                    .map(|model| model.id().to_string())
                    .collect();
                models
                    .into_iter()
                    .filter(|model| {
                        model.model_type() != dpi_ai_core::ModelType::Chat
                            || available_chat.iter().any(|id| id == model.id())
                    })
                    .collect()
            })
            .collect()
    }

    /// The entries whose auth is configured, honouring the optional id filter.
    ///
    /// The lookup returns `None` for an unconfigured provider, `Some(None)` for a configured one
    /// with no stored credential, and `Some(Some(credential))` when there is one: the filter sees
    /// exactly the credential `getAvailable` passes in the original.
    fn authenticated<'a>(
        &'a self,
        provider_id: Option<&str>,
        configured: &dyn Fn(&str, &ProviderAuth) -> Option<Option<Credential>>,
    ) -> Vec<(&'a CatalogEntry, Option<Credential>)> {
        self.entries
            .iter()
            .filter(|entry| match provider_id {
                Some(id) => entry.provider.id == id,
                None => true,
            })
            .filter_map(|entry| {
                configured(&entry.provider.id, &entry.provider.auth)
                    .map(|credential| (entry, credential))
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider_registry::{
        ApiImplementations, ClassifierImplementations, CreateProviderOptions, ProviderStreams,
    };
    use dpi_ai_core::ModelType;

    fn chat_model(id: &str, provider: &str) -> AnyModel {
        let text = format!(
            r#"{{"type":"chat","id":"{id}","name":"{id}","api":"openai-completions",
                "provider":"{provider}","baseUrl":"https://x/v1","input":["text"],
                "reasoning":false,"cost":{{"input":1,"output":2,"cacheRead":0.1,"cacheWrite":0}},
                "contextWindow":8000,"maxTokens":1000}}"#
        );
        AnyModel::Chat(serde_json::from_str(&text).expect("chat model"))
    }

    fn image_model(id: &str, provider: &str) -> AnyModel {
        let text = format!(
            r#"{{"type":"image","id":"{id}","name":"{id}","api":"openai-images",
                "provider":"{provider}","baseUrl":"https://x/v1","input":["text"],
                "cost":{{"input":1,"output":2,"cacheRead":0,"cacheWrite":0}},"output":["image"]}}"#
        );
        AnyModel::Image(serde_json::from_str(&text).expect("image model"))
    }

    fn empty_streams() -> Arc<ProviderStreams> {
        let member: crate::provider_registry::StreamMember = Arc::new(|_, _, _| {
            let (sender, stream) = dpi_ai_core::stream::AssistantMessageEventStream::new(
                dpi_ai_core::stream::StreamTiming::frozen(),
            );
            sender.end(None);
            stream
        });
        Arc::new(ProviderStreams {
            stream: Arc::clone(&member),
            stream_simple: member,
        })
    }

    fn provider(id: &str, models: Vec<AnyModel>) -> Arc<Provider> {
        Arc::new(
            Provider::create(CreateProviderOptions {
                id: id.to_string(),
                name: None,
                models,
                auth: ProviderAuth {
                    api_key: None,
                    oauth: None,
                },
                api: ApiImplementations::Single(empty_streams()),
                classifiers: ClassifierImplementations::empty(),
            })
            .expect("creates"),
        )
    }

    fn configured(_id: &str, _auth: &ProviderAuth) -> Option<Option<Credential>> {
        Some(None)
    }

    fn never(_id: &str, _auth: &ProviderAuth) -> Option<Option<Credential>> {
        None
    }

    fn ids(models: &[AnyModel]) -> Vec<String> {
        models
            .iter()
            .map(|model| {
                let kind = match model.model_type() {
                    ModelType::Chat => "chat",
                    ModelType::Image => "image",
                    ModelType::Classifier => "classifier",
                };
                format!("{}:{kind}", model.id())
            })
            .collect()
    }

    /// Measured: an unconfigured provider contributes nothing to either list.
    #[test]
    fn an_unconfigured_provider_contributes_nothing() {
        let mut catalog = Catalog::new();
        catalog.set_provider(CatalogEntry {
            provider: provider("p", vec![chat_model("c", "p")]),
            filters: CatalogFilters::default(),
        });
        assert!(catalog.available(None, &never).is_empty());
        assert!(catalog.all_available(None, &never).is_empty());
    }

    /// Measured: `getAvailable` is the chat catalog; `getAllAvailable` is every type.
    #[test]
    fn the_two_lists_split_by_type() {
        let mut catalog = Catalog::new();
        catalog.set_provider(CatalogEntry {
            provider: provider("p", vec![chat_model("c", "p"), image_model("i", "p")]),
            filters: CatalogFilters::default(),
        });
        assert_eq!(ids(&catalog.available(None, &configured)), vec!["c:chat"]);
        assert_eq!(
            ids(&catalog.all_available(None, &configured)),
            vec!["c:chat", "i:image"]
        );
    }

    /// Measured: a chat filter does **not** remove a non-chat model, even one with the same id.
    ///
    /// The predicate is `!isChat || availableChatIds.has(id)`, so every non-chat model survives. I
    /// assumed the reverse while writing the probe that measured this.
    #[test]
    fn a_chat_filter_keeps_every_non_chat_model() {
        let mut catalog = Catalog::new();
        let filter: CatalogFilter = Arc::new(|models, _, _| {
            models
                .iter()
                .filter(|model| model.id() != "c")
                .cloned()
                .collect()
        });
        catalog.set_provider(CatalogEntry {
            provider: provider(
                "p",
                vec![
                    chat_model("c", "p"),
                    chat_model("d", "p"),
                    image_model("i", "p"),
                    image_model("c", "p"),
                ],
            ),
            filters: CatalogFilters {
                filter: Some(filter),
                filter_all: None,
            },
        });

        assert_eq!(ids(&catalog.available(None, &configured)), vec!["d:chat"]);
        assert_eq!(
            ids(&catalog.all_available(None, &configured)),
            vec!["d:chat", "i:image", "c:image"],
            "both image models survive, including the one whose chat twin was filtered out"
        );
    }

    /// Measured: `filterAllModels` replaces the rule for every type.
    #[test]
    fn filter_all_replaces_the_whole_rule() {
        let mut catalog = Catalog::new();
        let filter_all: CatalogFilter = Arc::new(|models, _, _| {
            models
                .iter()
                .filter(|model| model.id() == "i")
                .cloned()
                .collect()
        });
        catalog.set_provider(CatalogEntry {
            provider: provider("p", vec![chat_model("c", "p"), image_model("i", "p")]),
            filters: CatalogFilters {
                filter: None,
                filter_all: Some(filter_all),
            },
        });
        assert_eq!(
            ids(&catalog.all_available(None, &configured)),
            vec!["i:image"],
            "chat is filtered out by the all-types rule"
        );
    }

    /// Measured: an unknown provider id yields nothing rather than an error.
    #[test]
    fn an_unknown_id_yields_nothing() {
        let mut catalog = Catalog::new();
        catalog.set_provider(CatalogEntry {
            provider: provider("p", vec![chat_model("c", "p")]),
            filters: CatalogFilters::default(),
        });
        assert!(catalog.available(Some("nope"), &configured).is_empty());
    }

    /// Registering the same id twice replaces, so its models appear once.
    #[test]
    fn registering_twice_replaces() {
        let mut catalog = Catalog::new();
        catalog.set_provider(CatalogEntry {
            provider: provider("p", vec![chat_model("first", "p")]),
            filters: CatalogFilters::default(),
        });
        catalog.set_provider(CatalogEntry {
            provider: provider("p", vec![chat_model("second", "p")]),
            filters: CatalogFilters::default(),
        });
        assert_eq!(catalog.providers().len(), 1);
        assert_eq!(
            ids(&catalog.available(None, &configured)),
            vec!["second:chat"]
        );
    }
}

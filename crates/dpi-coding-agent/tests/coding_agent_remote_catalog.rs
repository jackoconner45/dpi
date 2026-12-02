// The remote catalog's decoration: `withRemoteCatalog` and `withPersonalizedCatalog` as pure
// functions, and the runtime applying them.
//
// The original wraps every built-in at `ModelRuntime.create` and the overlay reads `context.stored`:
// a published catalog newer than the shipped data contributes its models, an older one contributes
// nothing, and everything else about the provider - its auth and its stream members - is untouched.
// These tests pin each of those rules against a seeded store, with no network and no clock.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use dpi_ai::apply_auth::ComposedRequest;
use dpi_ai::auth::ProviderAuth;
use dpi_ai::models_store::ModelsStoreEntry;
use dpi_ai::provider_registry::{
    ApiImplementations, ClassifierImplementations, CreateProviderOptions, Provider,
    ProviderStreams, StreamMember,
};
use dpi_ai_core::context::TranscriptContext;
use dpi_ai_core::stream::{AssistantMessageEventStream, StreamTiming};
use dpi_ai_core::{AnyModel, Model, ProviderId};
use dpi_coding_agent::core::model_runtime::{
    CatalogStore, ModelRuntime, ModelRuntimeOptions, PassthroughComposer,
};
use dpi_coding_agent::core::remote_catalog_provider::{
    with_personalized_catalog, with_remote_catalog,
};

/// A chat model with nothing but the members that decide its catalog row.
fn chat_model(provider: &str, id: &str, name: &str) -> Model {
    Model {
        id: id.to_owned(),
        name: name.to_owned(),
        provider: ProviderId::from(provider),
        context_window: dpi_ai_core::JsNumber::new(1000.0),
        max_tokens: dpi_ai_core::JsNumber::new(100.0),
        ..Model::default()
    }
}

/// A provider whose stream members count their calls, so a test can see the api still dispatch.
fn counting_provider(id: &str, models: Vec<Model>) -> (Arc<Provider>, Arc<AtomicUsize>) {
    let calls = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&calls);
    let member: StreamMember = Arc::new(move |_, _, _| {
        counter.fetch_add(1, Ordering::SeqCst);
        let (sender, stream) = AssistantMessageEventStream::new(StreamTiming::frozen());
        sender.end(None);
        stream
    });
    let provider = Provider::create(CreateProviderOptions {
        id: id.to_owned(),
        name: None,
        models: models.into_iter().map(AnyModel::Chat).collect(),
        auth: ProviderAuth::default(),
        api: ApiImplementations::Single(Arc::new(ProviderStreams {
            stream: Arc::clone(&member),
            stream_simple: member,
        })),
        classifiers: ClassifierImplementations::empty(),
    })
    .expect("a provider with a stream member");
    (Arc::new(provider), calls)
}

fn ids(provider: &Provider) -> Vec<String> {
    provider
        .models()
        .iter()
        .map(|model| model.id().to_owned())
        .collect()
}

fn entry(models: Vec<Model>, last_modified: f64) -> ModelsStoreEntry {
    ModelsStoreEntry {
        models: models.into_iter().map(AnyModel::Chat).collect(),
        last_modified: Some(last_modified),
        checked_at: Some(last_modified),
        etag: None,
    }
}

/// A catalog store a test seeds directly.
#[derive(Default)]
struct SeededStore {
    entries: Mutex<BTreeMap<String, ModelsStoreEntry>>,
}

impl SeededStore {
    fn with(entries: Vec<(&str, ModelsStoreEntry)>) -> Arc<Self> {
        let store = SeededStore::default();
        for (provider_id, entry) in entries {
            store
                .entries
                .lock()
                .expect("seeded store lock")
                .insert(provider_id.to_owned(), entry);
        }
        Arc::new(store)
    }
}

impl CatalogStore for SeededStore {
    fn read(&self, provider_id: &str) -> Option<ModelsStoreEntry> {
        self.entries
            .lock()
            .expect("seeded store lock")
            .get(provider_id)
            .cloned()
    }

    fn write(&self, provider_id: &str, entry: ModelsStoreEntry) {
        self.entries
            .lock()
            .expect("seeded store lock")
            .insert(provider_id.to_owned(), entry);
    }

    fn delete(&self, provider_id: &str) {
        self.entries
            .lock()
            .expect("seeded store lock")
            .remove(provider_id);
    }
}

#[test]
fn a_catalog_newer_than_the_shipped_data_extends_and_overrides_the_list() {
    let (provider, _) = counting_provider(
        "p",
        vec![
            chat_model("p", "shipped", "Shipped"),
            chat_model("p", "renamed", "Old Name"),
        ],
    );
    let stored = entry(
        vec![
            chat_model("p", "renamed", "New Name"),
            chat_model("p", "published", "Published"),
        ],
        2.0,
    );

    let decorated = with_remote_catalog(&provider, Some(&stored), Some(1.0));

    // The union, in the original's order: baseline positions keep their place (the override included),
    // and what the entry adds is appended.
    assert_eq!(ids(&decorated), vec!["shipped", "renamed", "published"]);
    assert_eq!(
        decorated
            .models()
            .iter()
            .find(|model| model.id() == "renamed")
            .map(|model| match model {
                AnyModel::Chat(chat) => chat.name.clone(),
                _ => panic!("a chat model"),
            }),
        Some("New Name".to_owned()),
        "a published entry replaces the shipped one with the same id"
    );
}

#[test]
fn an_older_entry_leaves_the_shipped_list_untouched() {
    let (provider, _) = counting_provider("p", vec![chat_model("p", "shipped", "Shipped")]);
    let stored = entry(vec![chat_model("p", "older", "Older")], 1.0);

    let decorated = with_remote_catalog(&provider, Some(&stored), Some(1.0));

    assert!(
        Arc::ptr_eq(&decorated, &provider),
        "an entry that is not newer contributes nothing, so the provider is the one passed in"
    );
    assert_eq!(ids(&decorated), vec!["shipped"]);
}

#[test]
fn an_absent_entry_leaves_the_shipped_list_untouched() {
    let (provider, _) = counting_provider("p", vec![chat_model("p", "shipped", "Shipped")]);

    let decorated = with_remote_catalog(&provider, None, Some(1.0));

    assert!(Arc::ptr_eq(&decorated, &provider));
    assert_eq!(ids(&decorated), vec!["shipped"]);
}

#[test]
fn an_entry_that_names_another_provider_contributes_nothing() {
    let (provider, _) = counting_provider("p", vec![chat_model("p", "shipped", "Shipped")]);
    let stored = entry(vec![chat_model("other", "stray", "Stray")], 2.0);

    let decorated = with_remote_catalog(&provider, Some(&stored), Some(1.0));

    assert_eq!(ids(&decorated), vec!["shipped"]);
}

#[test]
fn an_unknown_generated_at_prefers_the_stored_catalog() {
    let (provider, _) = counting_provider("p", vec![chat_model("p", "shipped", "Shipped")]);
    // No `Last-Modified` either: `isNewer` answers true when the local generation is unknown.
    let stored = ModelsStoreEntry::new(vec![AnyModel::Chat(chat_model(
        "p",
        "published",
        "Published",
    ))]);

    let decorated = with_remote_catalog(&provider, Some(&stored), None);

    assert_eq!(ids(&decorated), vec!["shipped", "published"]);
}

#[test]
fn the_decorated_provider_streams_through_the_original_api() {
    let (provider, calls) = counting_provider("p", vec![chat_model("p", "shipped", "Shipped")]);
    let stored = entry(vec![chat_model("p", "published", "Published")], 2.0);

    let decorated = with_remote_catalog(&provider, Some(&stored), Some(1.0));
    match (&provider.api, &decorated.api) {
        (ApiImplementations::Single(original), ApiImplementations::Single(shared)) => {
            assert!(
                Arc::ptr_eq(original, shared),
                "the api implementations are shared, not rebuilt"
            );
        }
        _ => panic!("the single-api provider stays single-api"),
    }

    let model = decorated
        .models()
        .first()
        .expect("a model to stream")
        .clone();
    let chat = match model {
        AnyModel::Chat(chat) => chat,
        _ => panic!("a chat model"),
    };
    let stream = decorated.stream(
        &chat,
        &TranscriptContext::empty(),
        ComposedRequest {
            model: AnyModel::Chat(chat.clone()),
            api_key: None,
            headers: None,
            env: None,
            identity: None,
            provider_options: None,
        },
        false,
        None,
    );
    assert!(
        stream.result().is_none(),
        "the member ended without a result"
    );
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "the request reached the provider's own stream member"
    );
}

#[test]
fn a_personalized_entry_replaces_the_catalog_and_an_empty_one_does_not() {
    let (provider, _) = counting_provider(
        "openrouter",
        vec![
            chat_model("openrouter", "shipped", "Shipped"),
            chat_model("openrouter", "second", "Second"),
        ],
    );
    let saved = ModelsStoreEntry::new(vec![AnyModel::Chat(chat_model(
        "openrouter",
        "personal",
        "Personal",
    ))]);

    let decorated = with_personalized_catalog(&provider, Some(&saved));
    assert_eq!(
        ids(&decorated),
        vec!["personal"],
        "the saved personalized list is the catalog, not an addition to it"
    );

    let empty = ModelsStoreEntry::new(Vec::new());
    let undecorated = with_personalized_catalog(&provider, Some(&empty));
    assert!(Arc::ptr_eq(&undecorated, &provider));
}

#[test]
fn the_runtime_decorates_a_builtin_from_its_store_and_leaves_others_alone() {
    let generated_at = dpi_ai::providers_all::get_builtin_model_data_generated_at()
        .expect("the shipped catalog has a generation time");
    let (anthropic, _) =
        counting_provider("anthropic", vec![chat_model("anthropic", "shipped", "S")]);
    let (openai, _) = counting_provider("openai", vec![chat_model("openai", "shipped", "S")]);
    let (local, _) = counting_provider("local", vec![chat_model("local", "shipped", "S")]);
    let store = SeededStore::with(vec![
        (
            "anthropic",
            entry(
                vec![chat_model("anthropic", "published", "P")],
                generated_at + 1.0,
            ),
        ),
        (
            "local",
            entry(
                vec![chat_model("local", "published", "P")],
                generated_at + 1.0,
            ),
        ),
    ]);

    let runtime = ModelRuntime::build(
        ModelRuntimeOptions {
            models_path: Some(None),
            models_store: Some(store as Arc<dyn CatalogStore>),
            ..ModelRuntimeOptions::default()
        },
        ".",
        vec![
            Arc::clone(&anthropic),
            Arc::clone(&openai),
            Arc::clone(&local),
        ],
        Arc::new(PassthroughComposer),
    );
    runtime.rebuild_providers();

    assert_eq!(
        ids(&runtime.get_provider("anthropic").expect("the builtin")),
        vec!["shipped", "published"],
        "a builtin takes the stored catalog"
    );
    let composed_openai = runtime.get_provider("openai").expect("the builtin");
    assert!(
        Arc::ptr_eq(&composed_openai, &openai),
        "a builtin with no entry is the provider as built"
    );
    assert_eq!(
        ids(&runtime
            .get_provider("local")
            .expect("the declared provider")),
        vec!["shipped"],
        "a provider models.json declares is not a builtin and is never decorated"
    );
}

#[test]
fn a_seeded_models_store_file_reaches_the_catalog() {
    let generated_at = dpi_ai::providers_all::get_builtin_model_data_generated_at()
        .expect("the shipped catalog has a generation time");
    let root = std::env::temp_dir().join(format!(
        "dpi-catalog-decoration-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("a temporary directory");
    let models_path = root.join("models.json");
    std::fs::write(&models_path, "{}").expect("a models file");
    let stored = entry(
        vec![chat_model("anthropic", "published", "P")],
        generated_at + 1.0,
    );
    let models_json = serde_json::to_value(&stored.models).expect("models serialise");
    std::fs::write(
        root.join("models-store.json"),
        serde_json::json!({
            "anthropic": {
                "models": models_json,
                "lastModified": generated_at + 1.0,
                "checkedAt": generated_at + 1.0,
            }
        })
        .to_string(),
    )
    .expect("a seeded store");

    let (anthropic, _) =
        counting_provider("anthropic", vec![chat_model("anthropic", "shipped", "S")]);
    let runtime = ModelRuntime::build(
        ModelRuntimeOptions {
            models_path: Some(Some(models_path.to_string_lossy().into_owned())),
            ..ModelRuntimeOptions::default()
        },
        &root.to_string_lossy(),
        vec![anthropic],
        Arc::new(PassthroughComposer),
    );
    runtime.rebuild_providers();

    assert_eq!(
        ids(&runtime.get_provider("anthropic").expect("the builtin")),
        vec!["shipped", "published"],
        "the default store is the models-store.json beside models.json"
    );

    // And the same store written by the runtime is read back by a fresh instance, so the adapter is a
    // file and not a per-process cache.
    let store = dpi_coding_agent::core::model_runtime::FileCatalogStore::new(
        &root.join("models-store.json").to_string_lossy(),
    );
    store.write("written", ModelsStoreEntry::new(Vec::new()));
    assert!(
        dpi_coding_agent::core::model_runtime::FileCatalogStore::new(
            &root.join("models-store.json").to_string_lossy()
        )
        .read("written")
        .is_some(),
        "a write survives a new store instance"
    );

    let _ = std::fs::remove_dir_all(&root);
}

// A provider an extension registers is not just listed: its `streamSimple` runs.
//
// The registration crosses the bridge twice - as JSON with `{ $function }` markers, and as callable
// handles onto the extension's VM - and the composer turns the pair into the `ProviderStreams` a
// turn uses. These tests drive the composed provider and read the events it produces, which is the
// only way to see whether the second crossing works.

use std::sync::Arc;

use pi_ai::apply_auth::ComposedRequest;
use pi_ai_core::{AnyModel, JsNumber, TranscriptContext, content::AssistantContent};
use pi_coding_agent::core::extensions::runtime_binding::{
    ExtensionRuntimeBinding, install_queued_provider_registrations,
};
use pi_coding_agent::core::model_runtime::{ModelRuntime, ModelRuntimeOptions, ProviderComposer};
use pi_coding_agent::core::provider_composer::ConfigComposer;
use pi_coding_agent::extensions::event::ExtensionMode;

fn binding_with(extension: &str, tag: &str) -> (TempDir, ExtensionRuntimeBinding) {
    let root = TempDir::new(tag);
    let extensions = root.path().join("agent").join("extensions");
    std::fs::create_dir_all(&extensions).expect("the fixture directory");
    let path = extensions.join("provider.js");
    std::fs::write(&path, extension).expect("the fixture extension");
    let binding = ExtensionRuntimeBinding::from_paths_in(
        &root.path().join("project"),
        &root.path().join("agent"),
        ExtensionMode::Print,
        &[path.to_string_lossy().into_owned()],
    );
    (root, binding)
}

fn runtime_for(root: &TempDir) -> ModelRuntime {
    ModelRuntime::build(
        ModelRuntimeOptions {
            models_path: Some(None),
            ..ModelRuntimeOptions::default()
        },
        &root.path().join("agent").to_string_lossy(),
        Vec::new(),
        Arc::new(ConfigComposer::new()),
    )
}

fn composed_request(model: &AnyModel) -> ComposedRequest {
    ComposedRequest {
        model: model.clone(),
        api_key: None,
        headers: None,
        env: None,
        identity: None,
        provider_options: None,
    }
}

fn chat_model_of(model: &AnyModel) -> pi_ai_core::Model {
    match model {
        AnyModel::Chat(chat) => chat.clone(),
        other => panic!("the registered model is not a chat model: {other:?}"),
    }
}

/// The registered provider's stream, driven the way a turn drives it, answering the message the
/// extension pushed.
fn streamed_text(provider_id: &str, extension: &str, tag: &str) -> (String, JsNumber) {
    let (root, binding) = binding_with(extension, tag);
    let runtime = runtime_for(&root);
    let failures = install_queued_provider_registrations(&binding, &runtime);
    assert!(
        failures.is_empty(),
        "the registration composed to a provider: {failures:?}"
    );
    let provider = runtime
        .get_provider(provider_id)
        .expect("the provider is in the runtime");
    let model = provider
        .models()
        .first()
        .expect("the registered model is listed")
        .clone();
    let chat = chat_model_of(&model);
    let stream = provider.stream(
        &chat,
        &TranscriptContext::empty(),
        composed_request(&model),
        true,
        None,
    );
    // The stream is produced on its own thread (the original's is incremental), so the caller
    // waits for it the way a turn does: drain events, then read the result.
    let mut events = Vec::new();
    for _ in 0..2000 {
        while let Some(event) = stream.next() {
            events.push(event);
        }
        if stream.is_finished() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    let result = stream
        .result()
        .unwrap_or_else(|| panic!("the stream produced no message; events: {events:?}"));
    let text: String = result
        .content
        .iter()
        .filter_map(|content| match content {
            AssistantContent::Text(text) => Some(text.text.clone()),
            _ => None,
        })
        .collect();
    (text, result.usage.total_tokens)
}

/// A `registerProvider` whose `streamSimple` builds a real `AssistantMessageEventStream` - the shape
/// the original's own extensions use - must compose and produce the deltas it pushes.
#[test]
fn a_javascript_stream_simple_reaches_the_stream_a_turn_reads() {
    let extension = r#"
        import { AssistantMessageEventStream } from "@earendil-works/pi-ai";

        export default function (pi) {
            pi.registerProvider("js-stream", {
                name: "JS Stream",
                api: "openai-completions",
                baseUrl: "https://stream.test/v1",
                apiKey: "test-key",
                models: [{ id: "js-model", contextWindow: 1000, maxTokens: 100 }],
                streamSimple(model) {
                    const stream = new AssistantMessageEventStream();
                    stream.push({ type: "start" });
                    stream.push({ type: "text_start", contentIndex: 0 });
                    stream.push({ type: "text_delta", contentIndex: 0, delta: "hello " });
                    stream.push({ type: "text_delta", contentIndex: 0, delta: "from js" });
                    stream.push({ type: "text_end", contentIndex: 0, content: "hello from js" });
                    stream.push({ type: "done", reason: "stop" });
                    return stream;
                },
            });
        }
    "#;
    let (text, _) = streamed_text("js-stream", extension, "js-provider-stream");
    assert_eq!(text, "hello from js", "the deltas the extension pushed");
}

/// The minimal event form - `{ type, delta }` with no `partial` - is accepted too, which is what an
/// extension that does not want to spell out a whole assistant message writes.
#[test]
fn a_javascript_stream_of_bare_events_is_translated() {
    let extension = r#"
        export default function (pi) {
            pi.registerProvider("js-bare", {
                name: "JS Bare",
                api: "openai-completions",
                baseUrl: "https://bare.test/v1",
                apiKey: "k",
                models: [{ id: "bare-model", contextWindow: 1000, maxTokens: 100 }],
                streamSimple() {
                    return [
                        { type: "start" },
                        { type: "text_start", contentIndex: 0 },
                        { type: "text_delta", contentIndex: 0, delta: "bare" },
                        { type: "text_end", contentIndex: 0, content: "bare" },
                        { type: "done", reason: "stop" },
                    ];
                },
            });
        }
    "#;
    let (text, _) = streamed_text("js-bare", extension, "js-provider-bare");
    assert_eq!(text, "bare");
}

/// A registration whose function the bridge cannot call is refused by name when it is validated, not
/// silently dropped: that is the difference between "registered" and "works".
#[test]
fn a_registration_whose_handle_is_gone_is_refused_by_name() {
    let config = pi_ai_core::json::JsonValue::parse(
        r#"{
            "api": "openai-completions",
            "baseUrl": "https://dead.test/v1",
            "models": [{ "id": "dead-model", "contextWindow": 1000, "maxTokens": 100 }],
            "streamSimple": { "$function": "streamSimple" }
        }"#,
    )
    .expect("valid JSON");
    let composer = ConfigComposer::new();
    let refusal = composer
        .validate("js-dead", None, None, Some(&config))
        .expect_err("a marked function with no handle cannot compose");
    assert!(
        refusal.contains("streamSimple"),
        "the refusal names the member: {refusal}"
    );
}

/// A scratch directory that removes itself.
struct TempDir {
    path: std::path::PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        let path = std::env::temp_dir().join(format!("{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("the scratch directory");
        Self { path }
    }

    fn path(&self) -> &std::path::Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// `pi.registerVirtualModel` is not just a catalog entry: its `route` runs and picks the physical
/// model, and the catalog lists what the registration declared.
#[test]
fn a_javascript_virtual_model_routes_through_its_registered_function() {
    use pi_ai_core::ModelThinkingLevel;
    use pi_coding_agent::core::agent_session::seams::ModelRouteReason;
    use pi_coding_agent::core::model_runtime::VirtualRouteRequest;

    let extension = r#"
        import { getModel } from "@earendil-works/pi-ai";

        export default function (pi) {
            pi.registerProvider("phys", {
                name: "Physical",
                api: "openai-completions",
                baseUrl: "https://phys.test/v1",
                apiKey: "k",
                models: [{ id: "small", contextWindow: 1000, maxTokens: 100 }],
            });
            pi.registerVirtualModel({
                provider: "phys",
                id: "router",
                name: "Router",
                thinkingLevels: ["off", "high"],
                contextWindow: 4000,
                maxTokens: 200,
                route(request, ctx) {
                    // The shape the original's own routers use: look the physical model up in the
                    // catalog and hand it back with a level.
                    const model = getModel("anthropic", "claude-haiku-4-5");
                    if (!model) throw new Error("anthropic/claude-haiku-4-5 is not in the catalog");
                    return { model, thinkingLevel: "high" };
                },
            });
        }
    "#;
    let (root, binding) = binding_with(extension, "js-virtual-route");
    let runtime = runtime_for(&root);
    let failures = install_queued_provider_registrations(&binding, &runtime);
    assert!(failures.is_empty(), "{failures:?}");

    // The catalog lists the declaration: id, name, the virtual api and the declared limits.
    let entry = runtime
        .get_model("phys", "router")
        .expect("the virtual model is listed");
    assert_eq!(
        entry.api.as_str(),
        "pi-virtual",
        "a virtual catalog entry names the virtual api"
    );
    assert_eq!(entry.name, "Router");
    assert_eq!(entry.context_window.get(), 4000.0);

    // And its router is a live handle onto the extension's VM.
    let handle = pi_coding_agent::extensions::js::provider_bridge::virtual_route("phys", "router")
        .expect("the route handle is installed");
    let request = VirtualRouteRequest {
        model: entry.clone(),
        thinking_level: ModelThinkingLevel::Off,
        reason: ModelRouteReason::User,
        previous: None,
        failed: None,
        messages: Vec::new(),
    };
    let mut object = pi_ai_core::JsonObject::new();
    object.insert(
        "model",
        serde_json::to_value(&request.model)
            .map(pi_ai_core::JsonValue::from)
            .expect("the virtual model serialises"),
    );
    object.insert("thinkingLevel", "off");
    object.insert("reason", request.reason.as_str());
    let answer = handle(&pi_ai_core::JsonValue::Array(vec![
        pi_ai_core::JsonValue::Object(object),
    ]))
    .expect("the route answered");
    let routed = answer.get("model").expect("the route answered a model");
    assert_eq!(
        routed.get("id").and_then(|id| id.as_str()),
        Some("claude-haiku-4-5"),
        "the router picked the physical model it looked up"
    );
    let level = answer
        .get("thinkingLevel")
        .and_then(|level| level.as_str())
        .expect("the route answered a level");
    assert_eq!(level, "high");
}

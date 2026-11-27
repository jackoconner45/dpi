// Compile-time check that the surface `packages/agent` imports from `@earendil-works/pi-ai` is
// public here.
//
// `packages/agent/src/types.ts` imports exactly these names: `Api`, `AssistantMessage`,
// `AssistantMessageEvent`, `AssistantMessageEventStream`, `ImageContent`, `JsonValue`, `Message`,
// `Model`, `SimpleStreamOptions`, `TextContent`, `Tool`, `ToolResultMessage`, `TranscriptContext`,
// `Usage`. This file uses each one the way the agent package does, so a rename or a dropped
// re-export in this crate breaks the build here rather than in the crate that depends on it.

use pi_ai_core::{
    Api, AssistantMessage, AssistantMessageEvent, AssistantMessageEventStream, ImageContent,
    JsonValue, Message, Model, ProviderId, SimpleStreamOptions, TextContent, Tool,
    ToolResultMessage, TranscriptContext, Usage,
};

fn build_usage() -> Usage {
    Usage::zero()
}

/// The `StreamFn` shape the agent loop takes: a model, a normalized transcript, options.
fn stream_shape(
    model: &Model,
    context: &TranscriptContext,
    options: &SimpleStreamOptions,
) -> (Api, ProviderId, usize, Option<bool>) {
    (
        model.api.clone(),
        model.provider.clone(),
        context.messages.len(),
        options.reasoning.map(|_| true),
    )
}

#[test]
fn the_agent_packages_surface_is_public() {
    let usage = build_usage();
    let text = TextContent::new("hi");
    let image = ImageContent::new("QUJD", "image/png");

    let assistant = AssistantMessage {
        role: pi_ai_core::message::AssistantRole::Assistant,
        content: vec![text.clone().into()],
        api: Api::from("anthropic-messages"),
        provider: ProviderId::from("anthropic"),
        model: "claude-sonnet-4-5".to_string(),
        response_model: None,
        response_id: None,
        provider_thinking_level: None,
        thinking_level: None,
        diagnostics: None,
        usage,
        stop_reason: pi_ai_core::StopReason::Stop,
        deferred: None,
        error_message: None,
        raw_stop_reason: None,
        end_turn: None,
        timestamp: pi_ai_core::JsNumber::new(1.0),
        duration_ms: None,
        extra: pi_ai_core::Extra::new(),
    };

    // `AgentToolResult.content` is `(TextContent | ImageContent)[]`.
    let content: Vec<pi_ai_core::content::UserContentBlock> = vec![text.into(), image.into()];

    let result = ToolResultMessage {
        role: pi_ai_core::message::ToolResultRole::ToolResult,
        tool_call_id: "c1".to_string(),
        tool_name: "read".to_string(),
        content,
        details: Some(JsonValue::Null),
        usage: None,
        nested_calls: None,
        is_error: false,
        timestamp: pi_ai_core::JsNumber::new(2.0),
        duration_ms: None,
        extra: pi_ai_core::Extra::new(),
    };

    let messages: Vec<Message> = vec![
        Message::Assistant(assistant.clone()),
        Message::ToolResult(result),
    ];
    let context = TranscriptContext {
        messages,
        extra: pi_ai_core::Extra::new(),
    };

    let tool = Tool::new(
        "read",
        "Read a file",
        pi_ai_core::JsonObject::from_iter([("type", JsonValue::from("object"))]),
    );

    let model = Model {
        model_type: None,
        id: "m".to_string(),
        name: "M".to_string(),
        api: Api::from("anthropic-messages"),
        provider: ProviderId::from("anthropic"),
        base_url: "u".to_string(),
        input: vec![pi_ai_core::ModelInputModality::Text],
        input_limits: None,
        cost: pi_ai_core::ModelCost::default(),
        headers: None,
        reasoning: false,
        thinking_level_map: None,
        prompt_cache: None,
        context_window: pi_ai_core::JsNumber::new(1.0),
        max_tokens: pi_ai_core::JsNumber::new(1.0),
        sampling_params: None,
        sampling_params_by_thinking_level: None,
        compat: None,
        extra: pi_ai_core::Extra::new(),
    };

    let (api, provider, message_count, has_reasoning) =
        stream_shape(&model, &context, &SimpleStreamOptions::default());
    assert_eq!(api.as_str(), "anthropic-messages");
    assert_eq!(provider.as_str(), "anthropic");
    assert_eq!(message_count, 2);
    assert_eq!(has_reasoning, None);
    assert_eq!(tool.name, "read");
}

#[test]
fn events_and_streams_are_reachable_the_way_the_agent_loop_uses_them() {
    let (sender, stream) = AssistantMessageEventStream::host_clock();
    let message = AssistantMessage::pending(
        Api::from("faux"),
        ProviderId::from("faux"),
        "faux",
        pi_ai_core::JsNumber::new(f64::INFINITY),
    );
    sender.push(AssistantMessageEvent::Start {
        partial: message.clone(),
        extra: pi_ai_core::Extra::new(),
    });
    sender.push(AssistantMessageEvent::Done {
        reason: pi_ai_core::DoneReason::Stop,
        message: AssistantMessage {
            stop_reason: pi_ai_core::StopReason::Stop,
            ..message
        },
        extra: pi_ai_core::Extra::new(),
    });
    sender.end(None);

    // The agent loop matches on `assistantMessageEvent` to forward updates to its own listeners.
    let mut kinds = Vec::new();
    while let Some(event) = stream.next() {
        match &event {
            AssistantMessageEvent::Start { partial, .. } => {
                kinds.push(format!("start:{}", partial.model))
            }
            AssistantMessageEvent::Done { reason, .. } => kinds.push(format!("done:{reason:?}")),
            other => kinds.push(other.type_name().to_string()),
        }
    }
    assert_eq!(
        kinds,
        vec!["start:faux".to_string(), "done:Stop".to_string()]
    );
    assert_eq!(
        stream.result().map(|message| message.stop_reason),
        Some(pi_ai_core::StopReason::Stop)
    );
}

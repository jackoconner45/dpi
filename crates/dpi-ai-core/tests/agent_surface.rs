// Compile-time check that the surface `packages/agent` imports from `@earendil-works/pi-ai` is
// public here.
//
// `packages/agent/src` imports exactly these, and this file uses each one the way the agent package
// does, so a rename or a dropped re-export breaks the build here rather than in the crate that
// depends on it.
//
// From `types.ts`: `Api`, `AssistantMessage`, `AssistantMessageEvent`, `AssistantMessageEventStream`,
// `ImageContent`, `JsonValue`, `Message`, `Model`, `SimpleStreamOptions`, `TextContent`, `Tool`,
// `ToolResultMessage`, `TranscriptContext`, `Usage`.
//
// From `agent-loop.ts`: `ClientIdentity`, `EventStream`, `getCurrentTools`, `getToolStateChanges`,
// `mergeClientIdentity`, `normalizeContext`, `DPI_ATTRIBUTION`, `SystemMessage`, `ToolStateChanges`,
// `toToolDeclaration`, `validateToolArguments`.
//
// From `agent.ts`: `createInitialSystemMessage`, `getCurrentSystemMessage`, `getCurrentSystemPrompt`,
// `ThinkingBudgets`, `Transport`.
//
// From `proxy.ts`: `createAssistantMessageEventStream`, `StopReason`, `ToolCall`,
// `ToolCallArgumentsStream`.
//
// The last one is not in `dpi-ai-core`: it is a tolerant incremental JSON parser
// (`utils/streaming-json.ts`), which belongs with the provider adapters that feed it rather than
// with the message model. `the_unported_proxy_helper_is_named_here` records that it is outstanding
// rather than silently missing.

use dpi_ai_core::{
    Api, AssistantMessage, AssistantMessageEvent, AssistantMessageEventStream, ClientIdentity,
    EventStream, ImageContent, JsonValue, Message, Model, ProviderId, SimpleStreamOptions,
    StopReason, SystemMessage, TextContent, ThinkingBudgets, Tool, ToolCall, ToolResultMessage,
    ToolStateChanges, TranscriptContext, Transport, Usage,
};

use dpi_ai_core::{
    create_initial_system_message, dpi_attribution, get_current_system_message,
    get_current_system_prompt, get_current_tools, get_tool_state_changes, merge_client_identity,
    normalize_context, to_tool_declaration, validate_tool_arguments,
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

fn pending_message() -> AssistantMessage {
    AssistantMessage::pending(
        Api::from("faux"),
        ProviderId::from("faux"),
        "faux",
        dpi_ai_core::JsNumber::new(1.0),
    )
}

#[test]
fn the_agent_packages_type_surface_is_public() {
    let usage = build_usage();
    let text = TextContent::new("hi");
    let image = ImageContent::new("QUJD", "image/png");

    let assistant = AssistantMessage {
        role: dpi_ai_core::message::AssistantRole::Assistant,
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
        stop_reason: StopReason::Stop,
        deferred: None,
        error_message: None,
        raw_stop_reason: None,
        end_turn: None,
        timestamp: dpi_ai_core::JsNumber::new(1.0),
        duration_ms: None,
        extra: dpi_ai_core::Extra::new(),
    };

    // `AgentToolResult.content` is `(TextContent | ImageContent)[]`.
    let content: Vec<dpi_ai_core::content::UserContentBlock> = vec![text.into(), image.into()];

    let result = ToolResultMessage {
        role: dpi_ai_core::message::ToolResultRole::ToolResult,
        tool_call_id: "c1".to_string(),
        tool_name: "read".to_string(),
        content,
        details: Some(JsonValue::Null),
        usage: None,
        nested_calls: None,
        is_error: false,
        timestamp: dpi_ai_core::JsNumber::new(2.0),
        duration_ms: None,
        extra: dpi_ai_core::Extra::new(),
    };

    let messages: Vec<Message> = vec![
        Message::Assistant(assistant.clone()),
        Message::ToolResult(result),
    ];
    let context = TranscriptContext {
        messages,
        extra: dpi_ai_core::Extra::new(),
    };

    let tool = Tool::new(
        "read",
        "Read a file",
        dpi_ai_core::JsonObject::from_iter([("type", JsonValue::from("object"))]),
    );

    let model = Model {
        model_type: None,
        id: "m".to_string(),
        name: "M".to_string(),
        api: Api::from("anthropic-messages"),
        provider: ProviderId::from("anthropic"),
        base_url: "u".to_string(),
        input: vec![dpi_ai_core::ModelInputModality::Text],
        input_limits: None,
        cost: dpi_ai_core::ModelCost::default(),
        headers: None,
        reasoning: false,
        thinking_level_map: None,
        prompt_cache: None,
        context_window: dpi_ai_core::JsNumber::new(1.0),
        max_tokens: dpi_ai_core::JsNumber::new(1.0),
        sampling_params: None,
        sampling_params_by_thinking_level: None,
        compat: None,
        extra: dpi_ai_core::Extra::new(),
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
    let message = pending_message();
    sender.push(AssistantMessageEvent::Start {
        partial: message.clone(),
        extra: dpi_ai_core::Extra::new(),
    });
    sender.push(AssistantMessageEvent::Done {
        reason: dpi_ai_core::DoneReason::Stop,
        message: AssistantMessage {
            stop_reason: StopReason::Stop,
            ..message
        },
        extra: dpi_ai_core::Extra::new(),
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
        Some(StopReason::Stop)
    );
}

#[test]
fn latest_usage_is_the_producer_state_a_behind_consumer_sees() {
    // The original pushes one mutable `output` object into every event. A consumer that reads an
    // event after the producer has advanced sees the advanced state, which is what the agent loop
    // copies into `message_update` and what `--mode json` reports as `usage`. The port's events are
    // snapshots, so the stream keeps the live value separately for that projection.
    let (sender, stream) = AssistantMessageEventStream::new(dpi_ai_core::StreamTiming::frozen());
    let early = pending_message();
    let mut late = early.clone();
    late.usage = serde_json::from_str(
        r#"{"input":12,"output":5,"cacheRead":0,"cacheWrite":0,"reasoning":0,"totalTokens":17,
            "cost":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0,"total":0,
                    "totalFromProvider":false}}"#,
    )
    .expect("a provider usage");

    sender.push(AssistantMessageEvent::Start {
        partial: early.clone(),
        extra: dpi_ai_core::Extra::new(),
    });
    sender.push(AssistantMessageEvent::TextStart {
        content_index: dpi_ai_core::JsNumber::new(0.0),
        partial: early.clone(),
        extra: dpi_ai_core::Extra::new(),
    });
    sender.push(AssistantMessageEvent::TextEnd {
        content_index: dpi_ai_core::JsNumber::new(0.0),
        content: "hi".to_string(),
        partial: late.clone(),
        extra: dpi_ai_core::Extra::new(),
    });
    sender.push(AssistantMessageEvent::Done {
        reason: dpi_ai_core::DoneReason::Stop,
        message: AssistantMessage {
            stop_reason: StopReason::Stop,
            ..late.clone()
        },
        extra: dpi_ai_core::Extra::new(),
    });
    sender.end(None);

    // The producer advanced to the final usage before the consumer read the first event.
    assert_eq!(stream.latest_usage(), Some(late.usage.clone()));
    // The event itself still carries the state at push time: the snapshot is not rewritten.
    let first = stream.next().expect("the start event");
    assert_eq!(
        first.partial().map(|message| &message.usage),
        Some(&Usage::zero())
    );
    // A consumer that drains the queue after the terminal event keeps seeing the live value.
    assert_eq!(stream.latest_usage(), Some(late.usage));
}

/// `agent.ts` builds the leading system message, reads the replayed prompt and re-declares tools.
#[test]
fn the_transcript_helpers_are_reachable_the_way_agent_ts_uses_them() {
    let tool = Tool::new(
        "read",
        "Read a file",
        dpi_ai_core::JsonObject::from_iter([("type", JsonValue::from("object"))]),
    );
    let declaration = to_tool_declaration(&tool);
    let initial =
        create_initial_system_message(Some("be brief"), Some(std::slice::from_ref(&declaration)))
            .expect("a leading system message");
    assert_eq!(
        get_current_system_prompt(&[Message::System(initial.clone())]),
        "be brief"
    );

    // `reset()` replays the transcript into one leading message and keeps only that.
    let replayed =
        get_current_system_message(&[Message::System(initial)]).expect("a replayed head");
    assert_eq!(replayed.tools_added.as_ref().map(Vec::len), Some(1));

    // `declareToolChanges` diffs the executable set against what the transcript declares.
    let declared = get_current_tools(&[Message::System(replayed)]);
    let changes: ToolStateChanges = get_tool_state_changes(&declared, &[declaration]);
    assert!(changes.is_empty());
}

/// `agent-loop.ts` merges its default identity with the caller's, normalises the context, and
/// validates arguments before a tool runs.
#[test]
fn the_loop_helpers_are_reachable_the_way_agent_loop_ts_uses_them() {
    let identity: ClientIdentity =
        serde_json::from_str(r#"{"attribution":null}"#).expect("identity");
    let merged = merge_client_identity(&[Some(&identity)]).expect("a merged identity");
    assert_eq!(merged.attribution, Some(None));

    // `DPI_ATTRIBUTION`: the agent loop's default is `{ attribution: DPI_ATTRIBUTION }`.
    // The agent loop's default identity is `{ attribution: DPI_ATTRIBUTION }`.
    let default = ClientIdentity {
        attribution: Some(Some(dpi_attribution())),
        ..ClientIdentity::default()
    };
    assert_eq!(
        serde_json::to_string(&default).expect("serialise"),
        r#"{"attribution":{"name":"dpi","url":"https://github.com/jackoconner45/dpi","categories":["cli-agent"]}}"#
    );
    assert_eq!(
        default
            .attribution
            .flatten()
            .map(|attribution| attribution.name),
        Some("dpi".to_string())
    );

    let context = normalize_context(dpi_ai_core::Context {
        system_prompt: Some("be brief".to_string()),
        messages: vec![Message::User(dpi_ai_core::UserMessage {
            role: dpi_ai_core::message::UserRole::User,
            content: dpi_ai_core::message::UserContent::Text("hi".to_string()),
            timestamp: dpi_ai_core::JsNumber::new(1.0),
            extra: dpi_ai_core::Extra::new(),
        })],
        tools: None,
        extra: dpi_ai_core::Extra::new(),
    });
    assert_eq!(context.messages.len(), 2);

    let tool = Tool::new(
        "read",
        "Read a file",
        dpi_ai_core::JsonObject::from_iter([
            ("type", JsonValue::from("object")),
            (
                "properties",
                serde_json::json!({"path": {"type": "string"}}).into(),
            ),
            ("required", JsonValue::from(vec![JsonValue::from("path")])),
        ]),
    );
    let call = ToolCall {
        kind: dpi_ai_core::content::ToolCallKind::ToolCall,
        id: "c1".to_string(),
        name: "read".to_string(),
        arguments: dpi_ai_core::JsonObject::from_iter([("path", JsonValue::from("a.rs"))]),
        thought_signature: None,
        namespace: None,
        arguments_error: None,
        extra: dpi_ai_core::Extra::new(),
    };
    let validated = validate_tool_arguments(&tool, &call).expect("valid arguments");
    assert_eq!(validated.get("path"), Some(&JsonValue::from("a.rs")));
}

/// `agent-loop.ts` returns an `EventStream<AgentEvent, AgentMessage[]>`; the port's generic stream
/// is what that becomes.
#[test]
fn the_generic_event_stream_carries_agent_events() {
    fn is_complete(event: &u8) -> bool {
        *event == 0
    }
    fn extract_result(event: &u8) -> Vec<Message> {
        assert_eq!(*event, 0);
        Vec::new()
    }
    let (sender, stream): (_, EventStream<u8, Vec<Message>>) =
        EventStream::new(is_complete, extract_result);
    sender.push(1);
    sender.push(0);
    sender.push(2);
    assert_eq!(stream.next(), Some(1));
    assert_eq!(stream.next(), Some(0));
    assert_eq!(stream.next(), None);
    assert!(stream.result().is_some_and(|messages| messages.is_empty()));
}

/// `agent.ts` passes a model's thinking budgets and transport through untouched.
#[test]
fn the_loop_config_option_types_are_public() {
    let options = SimpleStreamOptions {
        thinking_budgets: Some(ThinkingBudgets {
            minimal: Some(dpi_ai_core::JsNumber::new(1024.0)),
            ..ThinkingBudgets::default()
        }),
        transport: Some(Transport::Websocket),
        ..SimpleStreamOptions::default()
    };
    assert_eq!(options.transport, Some(Transport::Websocket));
    assert_eq!(
        options.thinking_budgets.and_then(|budgets| budgets.minimal),
        Some(dpi_ai_core::JsNumber::new(1024.0))
    );
}

/// `SystemMessage` is named by type in `agent-loop.ts` (its tool-change fold), so it has to be
/// constructible and mutable from outside.
#[test]
fn a_system_message_is_constructible_from_outside() {
    let mut message = SystemMessage {
        role: dpi_ai_core::message::SystemRole::System,
        content: dpi_ai_core::message::SystemContent::Text(String::new()),
        sections: None,
        tools_added: None,
        tools_removed: None,
        timestamp: dpi_ai_core::JsNumber::new(0.0),
        extra: dpi_ai_core::Extra::new(),
    };
    message.tools_added = Some(vec![Tool::new(
        "read",
        "d",
        dpi_ai_core::JsonObject::from_iter([("type", JsonValue::from("object"))]),
    )]);
    assert_eq!(message.tools_added.as_ref().map(Vec::len), Some(1));
}

/// `proxy.ts` calls `createAssistantMessageEventStream`, which the port spells as a constructor
/// pair.
#[test]
fn the_stream_factory_is_reachable_the_way_proxy_ts_uses_it() {
    let (sender, stream) = AssistantMessageEventStream::new(dpi_ai_core::StreamTiming::frozen());
    sender.end(Some(AssistantMessage {
        stop_reason: StopReason::Aborted,
        ..pending_message()
    }));
    assert_eq!(
        stream.result().map(|message| message.stop_reason),
        Some(StopReason::Aborted)
    );
}

/// `proxy.ts` also imports `ToolCallArgumentsStream`, which this crate does not provide yet.
#[test]
fn the_unported_proxy_helper_is_named_here() {
    let outstanding = ["ToolCallArgumentsStream"];
    assert_eq!(
        outstanding,
        ["ToolCallArgumentsStream"],
        "utils/streaming-json.ts is not ported: it belongs with the provider adapters that feed it"
    );
}

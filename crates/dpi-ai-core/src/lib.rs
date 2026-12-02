// The message model, the streaming contract, and the runtime helpers of `@earendil-works/pi-ai`.
//
// This crate ports `packages/ai/src/types.ts`, the per-provider option types declared on the
// `src/api/*` modules, and the `src/utils/*` modules that `packages/agent` imports. It carries data
// and pure functions only: no HTTP client, no provider adapter, no model catalog. The point is the
// wire shape and the derived state, because a consumer serialises these values into provider
// requests and into session files, and a wrong field name or a replayed prompt that differs from
// the original is a bug a model reads, not a style problem.
//
// The helper modules, and why each is here rather than with the providers:
//
//   * [`transcript`], [`tool_declaration`], [`transcript_tools`] - replaying a transcript into the
//     prompt and tool set a request is made with. The rules are the message model's own: they read
//     `toolsAdded`/`toolsRemoved`/`sections` and nothing else.
//   * [`validation`] - checking a tool call's arguments and producing the text a model reads back.
//   * [`identity_headers`] - merging identities and turning them into headers.
//   * [`event_stream`] - the generic `EventStream<T, R>` the agent loop returns.
//   * [`text`], [`version`], [`json_pretty`] - the renderings and the JSON text those need.
//
// ## Why `serde` and `serde_json`
//
// The contract is JSON: provider request bodies, recorded transcripts, `models.json`, and the
// `JSON.stringify` comparisons the original itself relies on (`declarationsEqual`,
// `toToolDeclaration`). `serde` is the derive-and-attributes layer that lets each Rust field carry
// its wire name and optionality next to the field; `serde_json` is the parser and writer. Neither
// brings behaviour of its own: the crate never opens a socket or reads a file.
//
// `serde_json`'s own `Value` is not faithful to this contract, which is why the crate ships three
// JSON types of its own:
//
//   * [`JsNumber`] writes number text the way `JSON.stringify` does (`3`, not `3.0`; `0.000001`,
//     not `1e-6`).
//   * [`JsonValue`] keeps object key order and JavaScript's integer-key-first property order.
//   * [`Extra`] retains members a Rust type does not name, so nothing is dropped on replay.
//
// ## Streaming
//
// In JavaScript `AssistantMessageEventStream` is an async iterator that also owns a final-result
// promise. Rust has no async runtime here and `docs/PLAN.md` forbids hiding one, so the stream is
// split into a producer ([`StreamSender`]) and a consumer ([`AssistantMessageEventStream`]) joined by
// an ordinary queue: events are pulled with `next()`, the terminal message is read with `result()`,
// and failures are events rather than errors. The full justification, and the ordering rules the
// protocol guarantees, are on [`stream`].
//
// ## Known deviations
//
// Each is a real difference from the original, and each is stated at the place it occurs:
//
//   * **Callbacks and cancellation are not data.** `signal`, `telemetry`, `fetch`, `onPayload`,
//     `onResponse` and `onProviderStreamEvent` have no JSON form, so they are [`RequestHooks`]
//     rather than members of a serialisable option struct. See [`options`].
//   * **`Model.compat` is the open superset.** `types.ts` selects a compat interface from `TApi`;
//     Rust cannot branch a struct on a string value, so [`Model::compat`] is the merged superset
//     `providers/compat-schema.ts` already defines for `models.json` (`ProviderCompat`).
//   * **`Api` and `ProviderId` are open strings.** `KnownApi | (string & {})` has no Rust
//     counterpart that both enumerates the known values and accepts arbitrary ones, so each is a
//     newtype over `String` with a companion `Known*` enum.
//   * **Inherited option members are repeated, not flattened.** `serde`'s `flatten` reorders
//     members and allows one catch-all per struct tree, so nesting `ProviderRequestOptions` inside
//     `StreamOptions` would move keys and duplicate unknown members. The members are written out in
//     declaration order instead, which is the order an object literal for the type has.
//   * **`durationMs`** is stamped from a host-supplied monotonic clock ([`StreamTiming`]) rather than
//     `performance.now()`, following the plan's rule that no clock is hidden inside the library.
//   * **`ToolResultMessage.details`** is a [`JsonValue`]. The original's
//     `JsonRepresentation<TDetails>` is a type-level mapping; at runtime the value is whatever the
//     tool returned, so nothing is approximated.
//   * **The host supplies the runtime.** `formatUserAgent` reads `process.platform`, `process.arch`
//     and `process.versions`; the port takes a [`Runtime`] instead, so the library reads no
//     environment and a test can assert every branch.
//   * **No validator cache.** `utils/validation.ts` memoises one compiled validator per schema
//     object in a `WeakMap`. Rust has no schema identity to key that on, and a content-keyed cache
//     would cost more than the compile it saves; [`compile_tool_validator`] exists for a caller that
//     validates many calls of one tool.
//   * **`mergeClientIdentity` returns declaration-ordered members.** The original spreads and
//     assigns, so a member keeps the position it was first written at. Order is not observable to a
//     consumer that reads by key, and `ai_utils_oracle` compares that group by members rather than
//     by text; every other group compares text.

pub mod classifier;
pub mod content;
pub mod context;
pub mod diagnostics;
pub mod error;
pub mod event_stream;
pub mod extra;
pub mod identity;
pub mod identity_headers;
pub mod ids;
pub mod image;
pub mod js_number;
pub mod json;
pub mod json_parse;
pub mod json_pretty;
pub mod message;
pub mod model;
pub mod options;
pub mod provider_options;
pub mod stream;
pub mod streaming_json;
pub mod text;
pub mod tool;
pub mod tool_declaration;
pub mod transcript;
pub mod transcript_tools;
pub mod usage;
pub mod validation;
pub mod version;

pub use classifier::{
    ClassifierAnswer, ClassifierBoolAnswer, ClassifierBoolCriteria, ClassifierBoolQuestion,
    ClassifierChoiceAnswer, ClassifierChoiceQuestion, ClassifierContext, ClassifierImage,
    ClassifierQuestion, ClassifierResult, ClassifierScoreAnswer, ClassifierScoreQuestion,
    ClassifierStopReason, DpiDecisionOptions,
};
pub use content::{ImageContent, TextContent, TextSignature, ThinkingContent, ToolCall};
pub use context::{Context, TranscriptContext};
pub use diagnostics::{AssistantMessageDiagnostic, DiagnosticErrorInfo};
pub use error::{Error, Result};
pub use event_stream::{EventStream, EventStreamSender};
pub use extra::Extra;
pub use identity::{ClientAttribution, ClientIdentity, UserAgentMode, UserAgentPreset};
pub use identity_headers::{
    ClientIdentityTarget, Runtime, dpi_attribution, format_user_agent, get_attribution_headers,
    get_client_version, get_identity_headers, get_open_code_session_headers, hostname_of,
    merge_client_identity,
};
pub use ids::{
    Api, ClassifierApi, ImageApi, KnownApi, KnownClassifierApi, KnownImageApi, KnownProvider,
    ProviderId,
};
pub use image::{AssistantImages, ImagesContent, ImagesContext, ImagesStopReason};
pub use js_number::JsNumber;
pub use json::{JsonObject, JsonValue, OrderedMap};
pub use message::{
    AssistantMessage, Message, NestedToolCallRecord, NestedToolCallStatus, NestedToolCalls,
    StopReason, SystemMessage, ToolResultMessage, UserMessage,
};
pub use model::{
    AnyModel, CacheRetention, ClassifierModel, ImageModel, Model, ModelCost, ModelCostRates,
    ModelCostTier, ModelImageInputLimits, ModelImageResizeOptions, ModelInputLimits,
    ModelInputModality, ModelPromptCache, ModelThinkingLevel, ModelType, ProviderCompat,
    SamplingParams, ThinkingLevel, ThinkingLevelMap,
};
pub use options::{
    DeferredCancelOptions, DeferredFetchOptions, ProviderEnv, ProviderHeaders, ProviderResponse,
    RequestHooks, SimpleStreamOptions, StreamOptions, ThinkingBudgets, ToolChoice, Transport,
};
pub use provider_options::{
    AnthropicEffort, AnthropicOptions, AnthropicThinkingDisplay, AzureEndpointOptions,
    AzureOpenAIResponsesOptions, BedrockOptions, BedrockThinkingDisplay, DpiMessagesOptions,
    GoogleApiThinkingLevel, GoogleOptions, GoogleVertexOptions, MistralOptions,
    MistralReasoningEffort, OpenAICodexResponsesOptions, OpenAICompletionsOptions,
    OpenAIResponsesOptions,
};
pub use stream::{
    AssistantMessageEvent, AssistantMessageEventStream, CancelToken, DoneReason, ErrorReason,
    StreamSender, StreamTiming,
};
pub use text::{
    ContentBlock, content_text, content_text_separated, owned_slice, render_system_message_update,
    system_content_text, system_message_text,
};
pub use tool::{
    ConstrainedSampling, ConstrainedSamplingConfig, GrammarFormat, GrammarVariants,
    SchemaStrictness, Tool, ToolReference,
};
pub use tool_declaration::{
    ToolStateChanges, declarations_equal, get_tool_state_changes, to_tool_declaration,
};
pub use transcript::{
    collapse_system_messages, create_initial_system_message, get_current_system_message,
    get_current_system_prompt, get_current_tools, get_declared_tools, get_initial_system_message,
    has_non_additive_tool_changes, has_tool_redefinitions, normalize_context, resolve_transcript,
    tool_change_message, without_initial_system_message,
};
pub use transcript_tools::{TranscriptToolSupport, TranscriptTools, resolve_transcript_tools};
pub use usage::{Usage, UsageCost};
pub use validation::{
    compile_tool_validator, format_validation_path, validate_tool_arguments, validate_tool_call,
    validate_with,
};
pub use version::DPI_AI_VERSION;

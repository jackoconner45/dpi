// The message model and streaming contract of `@earendil-works/pi-ai`.
//
// This crate ports `packages/ai/src/types.ts` and the per-provider option types declared on the
// `src/api/*` modules. It carries data only: no HTTP client, no provider adapter, no model catalog.
// The point is the wire shape, because a consumer serialises these values into provider requests and
// into session files, and a wrong field name is a wire bug rather than a style problem.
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

pub mod content;
pub mod context;
pub mod diagnostics;
pub mod error;
pub mod extra;
pub mod identity;
pub mod ids;
pub mod image;
pub mod js_number;
pub mod json;
pub mod message;
pub mod model;
pub mod options;
pub mod provider_options;
pub mod stream;
pub mod tool;
pub mod usage;

pub use content::{ImageContent, TextContent, TextSignature, ThinkingContent, ToolCall};
pub use context::{Context, TranscriptContext};
pub use diagnostics::{AssistantMessageDiagnostic, DiagnosticErrorInfo};
pub use error::{Error, Result};
pub use extra::Extra;
pub use identity::{ClientAttribution, ClientIdentity, UserAgentMode};
pub use ids::{
    Api, ClassifierApi, ImageApi, KnownApi, KnownClassifierApi, KnownImageApi, KnownProvider,
    ProviderId,
};
pub use image::{AssistantImages, ImagesContent, ImagesContext, ImagesStopReason};
pub use js_number::JsNumber;
pub use json::{JsonObject, JsonValue, OrderedMap};
pub use message::{
    AssistantMessage, Message, NestedToolCallRecord, NestedToolCalls, StopReason, SystemMessage,
    ToolResultMessage, UserMessage,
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
    AzureOpenAIResponsesOptions, BedrockOptions, BedrockThinkingDisplay, GoogleApiThinkingLevel,
    GoogleOptions, GoogleVertexOptions, MistralOptions, MistralReasoningEffort,
    OpenAICodexResponsesOptions, OpenAICompletionsOptions, OpenAIResponsesOptions,
    PiMessagesOptions,
};
pub use stream::{
    AssistantMessageEvent, AssistantMessageEventStream, CancelToken, DoneReason, ErrorReason,
    StreamSender, StreamTiming,
};
pub use tool::{
    ConstrainedSampling, ConstrainedSamplingConfig, GrammarFormat, GrammarVariants, Tool,
    ToolReference,
};
pub use usage::{Usage, UsageCost};

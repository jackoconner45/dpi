// The extension contract: what a Rust extension implements, and what it is handed.
//
// `core/extensions/types.ts` is the largest module of the package (2,366 lines, 193 exports) and the
// one that decides whether the package is extensible at all. Of those exports, 174 carry no TUI type;
// the UI half is 20 exports and 163 lines. Since extensions are written in Rust against this crate,
// this module is that contract:
//
//   * [`Extension`] - the trait a Rust extension implements: one `on_event` receiving every event.
//   * [`ExtensionEvent`] - the original's `ExtensionEvent` union of 38 members, as a tagged enum.
//   * [`ExtensionReply`] - the original's per-event `R`, as a union the host reads or ignores.
//   * [`ExtensionHost`] - the members of `ExtensionContext` an extension reads to decide.
//
// ## What a Rust extension author writes
//
// ```no_run
// use dpi_coding_agent::extensions::{
//     Extension, ExtensionError, ExtensionEvent, ExtensionHost, ExtensionReply,
// };
//
// struct Guard;
//
// #[async_trait::async_trait]
// impl Extension for Guard {
//     fn name(&self) -> &str {
//         "guard"
//     }
//
//     async fn on_event(
//         &mut self,
//         event: &ExtensionEvent,
//         _host: &dyn ExtensionHost,
//     ) -> Result<ExtensionReply, ExtensionError> {
//         match event {
//             // Refuse a `rm -rf /` before it runs.
//             ExtensionEvent::ToolCall { tool_name, input, .. } if tool_name == "bash" => {
//                 let command = input.get("command").and_then(|value| value.as_str()).unwrap_or("");
//                 if command.contains("rm -rf /") {
//                     return Ok(ExtensionReply::Block(dpi_coding_agent::extensions::ToolCallVeto {
//                         reason: Some("refusing to delete the filesystem".to_owned()),
//                         end_turn: true,
//                     }));
//                 }
//                 Ok(ExtensionReply::none())
//             }
//             _ => Ok(ExtensionReply::none()),
//         }
//     }
// }
// ```
//
// ## Why the contract is not a type-for-type mirror
//
// A Rust extension is a different artefact from a JavaScript one, not a translation of it. The
// original's API is shaped by what TypeScript needs to infer a handler's argument (32 `on` overloads),
// by object literals (`ExtensionAPI` is one object with 40 members), and by `Promise`. Reproducing
// that shape would make a Rust extension author write a struct of function pointers instead of
// implementing a trait. What is preserved is the part that is behaviour: which events exist, what
// each carries, which replies each accepts, and the order the host dispatches them in.
//
// The original's `ExtensionAPI` registration surface (`registerTool`, `registerCommand`,
// `registerFlag`, `setModel`, ...) is the *host's* side of the same boundary and lands with the
// dispatcher, not the trait, because a registration method only means something against the running
// session it mutates.

pub mod builtin;
pub mod event;
pub mod js;
pub mod markdown;
pub mod tool_definition;
pub mod llama {
    pub mod client;
    pub mod huggingface;
    pub mod index;
    pub mod provider;
    pub mod ui;
}
pub mod codemode {
    pub mod execute;
    pub mod index;
    pub mod renderer;
    pub mod tool;
}
pub mod tool_search {
    pub mod index;
    pub mod tool;
}
pub mod mcp {
    pub mod binding;
    pub mod cli;
    #[path = "config.rs"]
    pub mod config;
    pub mod index;
    #[path = "log.rs"]
    pub mod log;
    pub mod oauth;
    pub mod resources;
    pub mod runtime;
    pub mod tools;
    pub mod ui;
}
pub mod reply;

pub use event::{
    AgentActivityOutcome, AgentStartKind, DiscoverReason, ExtensionEvent, ExtensionMode,
    InputSource, ModelSelectSource, SessionStartReason, SessionSwitchReason, ToolResultFields,
    TrustDecision,
};
pub use markdown::{
    DEFAULT_MARKDOWN_TRANSFORMER_SURFACES, MARKDOWN_MESSAGE_TYPES, MarkdownMessageType,
    MarkdownTransformContext, MarkdownTransformer, MarkdownTransformerRegistration,
};
pub use reply::{
    BeforeAgentStartReply, BeforeCompactReply, BeforeTreeReply, Extension, ExtensionError,
    ExtensionHost, ExtensionReply, ResourcePaths, ToolCallVeto, ToolResultEdit, TrustAnswer,
};
pub use tool_definition::{
    AgentToolCallOutcome, ExecuteToolOptions, ExtensionToolContext, RenderShell, ToolAnnotations,
    ToolDefinition, ToolExposure, ToolLoadout, ToolLoadoutChanges, ToolModel, ToolNamespace,
    ToolReach, ToolRenderContext, ToolRenderResultOptions, ToolRenderer,
};

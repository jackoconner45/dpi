// `core/extensions/index.ts`: the extension system's public surface, in one place.
//
// The original is a 229-line barrel: it re-exports the loader's four functions, the runner's class and its
// handler types, every name `types.ts` declares, the nine type guards and `defineTool`, and the two tool
// wrappers. Its purpose is that a caller - the CLI, a mode, an extension itself - imports from one path.
//
// ## What this barrel carries
//
// The same idea over this crate's modules: the loader's entry points, the runner, the contract
// ([`crate::extensions`], whose `event`, `reply`, `tool_definition` and `markdown` modules are the contract's
// split of `types.ts`), the types that only the loader needs, and the wrappers.
//
// ## What it does not carry, and why
//
// Two groups of `index.ts`'s names have no item anywhere in this crate:
//
//   * **The UI half of `types.ts`** - `ExtensionUIContext`, `ExtensionUIDialogOptions`,
//     `ExtensionWidgetOptions`, `WidgetPlacement`, `WorkingIndicatorOptions`, `TerminalInputHandler`,
//     `KeybindingHints`, `AutocompleteProviderFactory`, `EditorFactory`, `UIPromptKind` and the two
//     `ui_prompt_*` events. They are `dpi-tui`'s and the interactive mode's, which `src/lib.rs`'s excluded set
//     records.
//   * **The nine type guards and `defineTool`** - `isBashToolResult` and its siblings, `isToolCallEventType`,
//     `defineTool`. A guard exists because a TypeScript union of interfaces needs one; here the events are a
//     tagged enum, so matching the variant *is* the guard. `defineTool` exists for generic inference, which
//     Rust does not need.
//
// A caller that wants the whole picture - one row per export of the original module, naming the Rust item
// that carries it or the reason nothing does - reads [`super::types::TYPE_EXPORTS`]. That table is the
// authority; this barrel is the convenience path.

pub use crate::core::agent_session::extensions::{
    BeforeCompactResult, BeforeTreeResult, BoundaryContextPreview, BoundaryResult, CommandFuture,
    CommandHandler, InputDecision, RegisteredCommand, SessionBoundaryDraft,
};
pub use crate::core::slash_commands::{SlashCommandInfo, SlashCommandSource};
pub use crate::core::source_info::SourceInfo;

pub use super::loader::{
    ExtensionApi, ExtensionModule, ExtensionModuleLoader, FileModuleLoader, LoadContext,
    SharedEventBus, clear_extension_cache, create_extension_runtime, discover_and_load_extensions,
    load_extension, load_extension_factories, load_extension_from_factory, load_extensions,
    load_extensions_cached,
};
pub use super::runner::{
    BeforeAgentStartOutcome, BeforeAgentStartTrigger, BoundaryDispatchResult, ExtensionRunner,
    ResolvedCommand,
};
pub use super::types::{
    CompactOptions, ContextUsage, ExportHome, ExportKind, ExtensionActions,
    ExtensionCommandContextActions, ExtensionContextActions, ExtensionFactory, ExtensionFlag,
    ExtensionLoadError, ExtensionLoadWarning, ExtensionRuntimeState, ExtensionShortcut,
    ExtensionVirtualModel, FactoryFuture, FlagValue, ForkOptions, ForkPosition, InlineExtension,
    LoadExtensionsResult, LoadedExtension, MessageDelivery, NavigateTreeOptions, NewSessionOptions,
    OutgoingMessage, PendingNativeProviderRegistration, PendingProviderRegistration,
    PendingVirtualModelRegistration, ProviderChatModelConfig, ProviderClassifierModelConfig,
    ProviderConfig, ProviderImageModelConfig, ProviderModelConfig, ProviderModelConfigBase,
    RUNTIME_NOT_INITIALIZED, RegisteredTool, STALE_CONTEXT_MESSAGE, SendMessageOptions,
    SendUserMessageOptions, SessionReplacement, ShortcutFuture, ShortcutHandler,
    SwitchSessionOptions, TYPE_EXPORTS, TrackedSubscription, TypeExport, UserMessageDelivery,
    VirtualModelRouteFn, virtual_model_registration,
};
pub use super::virtual_modules::{
    VIRTUAL_MODULES, VirtualModule, VirtualModuleTarget, resolve_virtual_module,
    virtual_module_specifiers,
};
pub use super::wrapper::{wrap_registered_tool, wrap_registered_tools};

pub use crate::extensions::{
    AgentActivityOutcome, AgentStartKind, AgentToolCallOutcome, BeforeAgentStartReply,
    BeforeCompactReply, BeforeTreeReply, DEFAULT_MARKDOWN_TRANSFORMER_SURFACES, DiscoverReason,
    ExecuteToolOptions, Extension, ExtensionError, ExtensionEvent, ExtensionHost, ExtensionMode,
    ExtensionReply, ExtensionToolContext, InputSource, MARKDOWN_MESSAGE_TYPES, MarkdownMessageType,
    MarkdownTransformContext, MarkdownTransformer, MarkdownTransformerRegistration,
    ModelSelectSource, RenderShell, ResourcePaths, SessionStartReason, SessionSwitchReason,
    ToolAnnotations, ToolCallVeto, ToolDefinition, ToolExposure, ToolLoadout, ToolLoadoutChanges,
    ToolNamespace, ToolReach, ToolRenderContext, ToolRenderResultOptions, ToolRenderer,
    ToolResultEdit, ToolResultFields, TrustAnswer, TrustDecision,
};

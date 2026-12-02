// `core/extensions/types.ts`: the extension system's types, and where each of the original's exports lives.
//
// The original is one 2,366-line module with 187 distinct exports. It is not one concept, and this crate
// does not pretend it is: `event` carries the `ExtensionEvent` union, `reply` carries the trait a compiled
// extension implements and the per-event results, `tool_definition` carries a tool's declaration,
// `markdown` carries the transformer surface. Those are the contract, and `src/lib.rs`'s
// `CONTRACT_MODULES` names each as a split of this module.
//
// ## What is in this file
//
// Two things, and nothing else:
//
//   * [`TYPE_EXPORTS`] - the reconciliation. One row per export the original declares, with the Rust item
//     that carries it. `Port` means this file defines it; `Reference` names an item elsewhere in the crate
//     that already carries the concept; `Excluded` states why there is none. A reviewer can therefore ask
//     "what happened to `before_agent_start`?" and get an answer from data rather than from a search.
//     `tests/coding_agent_extension_types.rs` asserts the row set against the original's export list,
//     recorded by `tools/suites/coding_agent_extension_contract.mjs`.
//   * The loader-facing registries that have no other home: what an extension registered
//     ([`LoadedExtension`]), what a load produced ([`LoadExtensionsResult`]), what an extension factory is
//     ([`ExtensionFactory`], [`InlineExtension`]), and the two action bundles the runner fills in
//     ([`ExtensionActions`], [`ExtensionContextActions`], [`ExtensionCommandContextActions`]) together with
//     the pre-bind state they are installed into ([`ExtensionRuntimeState`]).
//
// ## Why the registries are data and not the contract
//
// A Rust extension implements [`crate::extensions::Extension`]; a JavaScript one is wrapped by the QuickJS
// engine. Neither needs a table of handler closures in a struct, because each already has somewhere to put
// a handler. What a *loader* needs is the record of what the extension asked for - its tool names, its
// commands, its flags and their defaults - because two things read that record: the startup extension list
// and `omitReplacedExtensions`, which drops a replaceable built-in when a user extension claims the same
// tool, command or flag name. So this file keeps the record typed, and leaves the behaviour with the
// engine and the runner.

use std::sync::Arc;

use dpi_ai::provider_registry::Provider;
use dpi_ai_core::{JsonObject, JsonValue, Model, ThinkingLevel};
use dpi_tui::keys::KeyId;

use crate::core::agent_session::events::CompactionResult;
use crate::core::agent_session::extensions::RegisteredCommand;
use crate::core::agent_session::tools::ToolInfo;
use crate::core::extensions::loader::ExtensionApi;
use crate::core::model_registry::ModelRegistry;
use crate::core::model_runtime::{VirtualRoute, VirtualRouteRequest};
use crate::core::slash_commands::SlashCommandInfo;
use crate::core::source_info::{BUILTIN_PATH_PREFIX, SourceInfo};
use crate::core::tools::tool_definition_wrapper::ExecutableTool;
use crate::core::virtual_models::VirtualModelDefinition;
use crate::event_bus::Unsubscribe;
use crate::extensions::markdown::MarkdownTransformer;
// Re-exported because `types.ts` declares `ExtensionError`: a caller that reads the loader's records reaches
// it through this module, as it does upstream. The item itself lives in `reply`, where the contract's replies
// are, and `TYPE_EXPORTS` points at it there.
pub use crate::extensions::reply::ExtensionError;
use crate::mcp_servers::McpServerRegistry;
use crate::messages::MessageContent;
use crate::settings_manager::Settings;

/// The declaration form an export takes, `interface`, `type` or `function`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExportKind {
    /// An `export interface`.
    Interface,
    /// An `export type`.
    Type,
    /// An `export function`.
    Function,
}

/// Where one export of the original lives in this crate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExportHome {
    /// Defined in this crate at the named path.
    Port(&'static str),
    /// Carried by an existing item at the named path, under its Rust spelling.
    Reference(&'static str),
    /// Deliberately absent, and why.
    Excluded(&'static str),
}

/// One row of the reconciliation: an export of the original and where it went.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TypeExport {
    /// The original's export name, spelled as the original spells it.
    pub name: &'static str,
    /// Its declaration form.
    pub kind: ExportKind,
    /// Where it lives here.
    pub home: ExportHome,
}

/// Every export `core/extensions/types.ts` declares, and where it lives.
///
/// In the original's declaration order, so a reader comparing the two files walks them side by side.
pub const TYPE_EXPORTS: &[TypeExport] = &[
    TypeExport {
        name: "ExtensionUIDialogOptions",
        kind: ExportKind::Interface,
        home: ExportHome::Excluded(
            "dpi-tui: the interactive mode's dialog options; excluded with the TUI",
        ),
    },
    TypeExport {
        name: "ExtensionWidgetOptions",
        kind: ExportKind::Interface,
        home: ExportHome::Excluded(
            "dpi-tui: the interactive mode's widget options; excluded with the TUI",
        ),
    },
    TypeExport {
        name: "WorkingIndicatorOptions",
        kind: ExportKind::Interface,
        home: ExportHome::Excluded(
            "dpi-tui: the interactive mode's streaming loader; excluded with the TUI",
        ),
    },
    TypeExport {
        name: "KeybindingHints",
        kind: ExportKind::Interface,
        home: ExportHome::Excluded(
            "dpi-tui: the host formats its own keybinding hints; excluded with the TUI",
        ),
    },
    TypeExport {
        name: "ExtensionUIContext",
        kind: ExportKind::Interface,
        home: ExportHome::Excluded(
            "dpi-tui: ExtensionHost::mode/has_ui answer the two questions a headless extension asks; the rest is the TUI's",
        ),
    },
    TypeExport {
        name: "ContextUsage",
        kind: ExportKind::Interface,
        home: ExportHome::Port("core::extensions::types::ContextUsage"),
    },
    TypeExport {
        name: "CompactOptions",
        kind: ExportKind::Interface,
        home: ExportHome::Port("core::extensions::types::CompactOptions"),
    },
    TypeExport {
        name: "ExtensionContext",
        kind: ExportKind::Interface,
        home: ExportHome::Reference("extensions::reply::ExtensionHost"),
    },
    TypeExport {
        name: "ExecuteToolOptions",
        kind: ExportKind::Interface,
        home: ExportHome::Reference("extensions::tool_definition::ExecuteToolOptions"),
    },
    TypeExport {
        name: "ExtensionToolContext",
        kind: ExportKind::Interface,
        home: ExportHome::Reference("extensions::tool_definition::ExtensionToolContext"),
    },
    TypeExport {
        name: "ExtensionCommandContext",
        kind: ExportKind::Interface,
        home: ExportHome::Reference("core::extensions::types::ExtensionCommandContextActions"),
    },
    TypeExport {
        name: "ReplacedSessionContext",
        kind: ExportKind::Interface,
        home: ExportHome::Reference("core::extensions::types::ExtensionCommandContextActions"),
    },
    TypeExport {
        name: "ToolRenderResultOptions",
        kind: ExportKind::Interface,
        home: ExportHome::Reference("extensions::tool_definition::ToolRenderResultOptions"),
    },
    TypeExport {
        name: "ToolRenderContext",
        kind: ExportKind::Interface,
        home: ExportHome::Reference("extensions::tool_definition::ToolRenderContext"),
    },
    TypeExport {
        name: "ToolAnnotations",
        kind: ExportKind::Interface,
        home: ExportHome::Reference("extensions::tool_definition::ToolAnnotations"),
    },
    TypeExport {
        name: "ToolNamespace",
        kind: ExportKind::Interface,
        home: ExportHome::Reference("extensions::tool_definition::ToolNamespace"),
    },
    TypeExport {
        name: "ToolLoadout",
        kind: ExportKind::Interface,
        home: ExportHome::Reference("extensions::tool_definition::ToolLoadout"),
    },
    TypeExport {
        name: "ToolLoadoutChanges",
        kind: ExportKind::Interface,
        home: ExportHome::Reference("extensions::tool_definition::ToolLoadoutChanges"),
    },
    TypeExport {
        name: "ToolDefinition",
        kind: ExportKind::Interface,
        home: ExportHome::Reference("extensions::tool_definition::ToolDefinition"),
    },
    TypeExport {
        name: "ProjectTrustEvent",
        kind: ExportKind::Interface,
        home: ExportHome::Reference("extensions::event::ExtensionEvent"),
    },
    TypeExport {
        name: "ProjectTrustEventResult",
        kind: ExportKind::Interface,
        home: ExportHome::Reference("extensions::reply::TrustAnswer"),
    },
    TypeExport {
        name: "ProjectTrustContext",
        kind: ExportKind::Interface,
        home: ExportHome::Reference("extensions::reply::ExtensionHost"),
    },
    TypeExport {
        name: "ResourcesDiscoverEvent",
        kind: ExportKind::Interface,
        home: ExportHome::Reference("extensions::event::ExtensionEvent"),
    },
    TypeExport {
        name: "ResourcesDiscoverResult",
        kind: ExportKind::Interface,
        home: ExportHome::Reference("extensions::reply::ResourcePaths"),
    },
    TypeExport {
        name: "McpServersChangeEvent",
        kind: ExportKind::Interface,
        home: ExportHome::Reference("extensions::event::ExtensionEvent"),
    },
    TypeExport {
        name: "SessionStartEvent",
        kind: ExportKind::Interface,
        home: ExportHome::Reference("extensions::event::ExtensionEvent"),
    },
    TypeExport {
        name: "SessionInfoChangedEvent",
        kind: ExportKind::Interface,
        home: ExportHome::Reference("extensions::event::ExtensionEvent"),
    },
    TypeExport {
        name: "SessionBeforeSwitchEvent",
        kind: ExportKind::Interface,
        home: ExportHome::Reference("extensions::event::ExtensionEvent"),
    },
    TypeExport {
        name: "SessionBeforeForkEvent",
        kind: ExportKind::Interface,
        home: ExportHome::Reference("extensions::event::ExtensionEvent"),
    },
    TypeExport {
        name: "SessionBeforeCompactEvent",
        kind: ExportKind::Interface,
        home: ExportHome::Reference("extensions::event::ExtensionEvent"),
    },
    TypeExport {
        name: "SessionCompactEvent",
        kind: ExportKind::Interface,
        home: ExportHome::Reference("extensions::event::ExtensionEvent"),
    },
    TypeExport {
        name: "SessionCompactFailedEvent",
        kind: ExportKind::Interface,
        home: ExportHome::Reference("extensions::event::ExtensionEvent"),
    },
    TypeExport {
        name: "SessionShutdownEvent",
        kind: ExportKind::Interface,
        home: ExportHome::Reference("extensions::event::ExtensionEvent"),
    },
    TypeExport {
        name: "TreePreparation",
        kind: ExportKind::Interface,
        home: ExportHome::Reference("extensions::event::ExtensionEvent::SessionBeforeTree"),
    },
    TypeExport {
        name: "SessionBeforeTreeEvent",
        kind: ExportKind::Interface,
        home: ExportHome::Reference("extensions::event::ExtensionEvent"),
    },
    TypeExport {
        name: "SessionTreeEvent",
        kind: ExportKind::Interface,
        home: ExportHome::Reference("extensions::event::ExtensionEvent"),
    },
    TypeExport {
        name: "ContextEvent",
        kind: ExportKind::Interface,
        home: ExportHome::Reference("extensions::event::ExtensionEvent"),
    },
    TypeExport {
        name: "ContextWithSystemEvent",
        kind: ExportKind::Interface,
        home: ExportHome::Reference("extensions::event::ExtensionEvent"),
    },
    TypeExport {
        name: "BeforeProviderRequestEvent",
        kind: ExportKind::Interface,
        home: ExportHome::Reference("extensions::event::ExtensionEvent"),
    },
    TypeExport {
        name: "BeforeProviderHeadersEvent",
        kind: ExportKind::Interface,
        home: ExportHome::Reference("extensions::event::ExtensionEvent"),
    },
    TypeExport {
        name: "AfterProviderResponseEvent",
        kind: ExportKind::Interface,
        home: ExportHome::Reference("extensions::event::ExtensionEvent"),
    },
    TypeExport {
        name: "ProviderStreamEvent",
        kind: ExportKind::Interface,
        home: ExportHome::Reference("extensions::event::ExtensionEvent"),
    },
    TypeExport {
        name: "BeforeAgentStartUserEvent",
        kind: ExportKind::Interface,
        home: ExportHome::Reference("extensions::event::ExtensionEvent"),
    },
    TypeExport {
        name: "BeforeAgentStartCustomEvent",
        kind: ExportKind::Interface,
        home: ExportHome::Reference("extensions::event::ExtensionEvent"),
    },
    TypeExport {
        name: "AgentStartEvent",
        kind: ExportKind::Interface,
        home: ExportHome::Reference("extensions::event::ExtensionEvent"),
    },
    TypeExport {
        name: "AgentEndEvent",
        kind: ExportKind::Interface,
        home: ExportHome::Reference("extensions::event::ExtensionEvent"),
    },
    TypeExport {
        name: "CustomEntryDraft",
        kind: ExportKind::Interface,
        home: ExportHome::Reference(
            "core::agent_session::extensions::SessionBoundaryDraft::Custom",
        ),
    },
    TypeExport {
        name: "CustomMessageEntryDraft",
        kind: ExportKind::Interface,
        home: ExportHome::Reference(
            "core::agent_session::extensions::SessionBoundaryDraft::CustomMessage",
        ),
    },
    TypeExport {
        name: "ContextEditEntryDraft",
        kind: ExportKind::Interface,
        home: ExportHome::Reference(
            "core::agent_session::extensions::SessionBoundaryDraft::ContextEdit",
        ),
    },
    TypeExport {
        name: "CompactionEntryDraft",
        kind: ExportKind::Interface,
        home: ExportHome::Reference(
            "core::agent_session::extensions::SessionBoundaryDraft::Compaction",
        ),
    },
    TypeExport {
        name: "BoundaryContextPreview",
        kind: ExportKind::Interface,
        home: ExportHome::Reference("core::agent_session::extensions::BoundaryContextPreview"),
    },
    TypeExport {
        name: "BoundaryState",
        kind: ExportKind::Interface,
        home: ExportHome::Reference("core::agent_session::extensions::BoundaryResult"),
    },
    TypeExport {
        name: "BoundaryResult",
        kind: ExportKind::Interface,
        home: ExportHome::Reference("core::agent_session::extensions::BoundaryResult"),
    },
    TypeExport {
        name: "AgentBeforeSettleEvent",
        kind: ExportKind::Interface,
        home: ExportHome::Reference("extensions::event::ExtensionEvent"),
    },
    TypeExport {
        name: "AgentSettledEvent",
        kind: ExportKind::Interface,
        home: ExportHome::Reference("extensions::event::ExtensionEvent"),
    },
    TypeExport {
        name: "UIPromptStartEvent",
        kind: ExportKind::Interface,
        home: ExportHome::Reference("extensions::event::ExtensionEvent"),
    },
    TypeExport {
        name: "UIPromptEndEvent",
        kind: ExportKind::Interface,
        home: ExportHome::Reference("extensions::event::ExtensionEvent"),
    },
    TypeExport {
        name: "TurnStartEvent",
        kind: ExportKind::Interface,
        home: ExportHome::Reference("extensions::event::ExtensionEvent"),
    },
    TypeExport {
        name: "TurnEndEvent",
        kind: ExportKind::Interface,
        home: ExportHome::Reference("extensions::event::ExtensionEvent"),
    },
    TypeExport {
        name: "MessageStartEvent",
        kind: ExportKind::Interface,
        home: ExportHome::Reference("extensions::event::ExtensionEvent"),
    },
    TypeExport {
        name: "MessageUpdateEvent",
        kind: ExportKind::Interface,
        home: ExportHome::Reference("extensions::event::ExtensionEvent"),
    },
    TypeExport {
        name: "MessageEndEvent",
        kind: ExportKind::Interface,
        home: ExportHome::Reference("extensions::event::ExtensionEvent"),
    },
    TypeExport {
        name: "ToolExecutionStartEvent",
        kind: ExportKind::Interface,
        home: ExportHome::Reference("extensions::event::ExtensionEvent"),
    },
    TypeExport {
        name: "ToolExecutionUpdateEvent",
        kind: ExportKind::Interface,
        home: ExportHome::Reference("extensions::event::ExtensionEvent"),
    },
    TypeExport {
        name: "ToolExecutionEndEvent",
        kind: ExportKind::Interface,
        home: ExportHome::Reference("extensions::event::ExtensionEvent"),
    },
    TypeExport {
        name: "ModelSelectEvent",
        kind: ExportKind::Interface,
        home: ExportHome::Reference("extensions::event::ExtensionEvent"),
    },
    TypeExport {
        name: "ThinkingLevelSelectEvent",
        kind: ExportKind::Interface,
        home: ExportHome::Reference("extensions::event::ExtensionEvent"),
    },
    TypeExport {
        name: "UserBashEvent",
        kind: ExportKind::Interface,
        home: ExportHome::Reference("extensions::event::ExtensionEvent"),
    },
    TypeExport {
        name: "InputEvent",
        kind: ExportKind::Interface,
        home: ExportHome::Reference("extensions::event::ExtensionEvent"),
    },
    TypeExport {
        name: "BashToolCallEvent",
        kind: ExportKind::Interface,
        home: ExportHome::Reference("extensions::event::ExtensionEvent::ToolCall"),
    },
    TypeExport {
        name: "PowerShellToolCallEvent",
        kind: ExportKind::Interface,
        home: ExportHome::Reference("extensions::event::ExtensionEvent::ToolCall"),
    },
    TypeExport {
        name: "ReadToolCallEvent",
        kind: ExportKind::Interface,
        home: ExportHome::Reference("extensions::event::ExtensionEvent::ToolCall"),
    },
    TypeExport {
        name: "EditToolCallEvent",
        kind: ExportKind::Interface,
        home: ExportHome::Reference("extensions::event::ExtensionEvent::ToolCall"),
    },
    TypeExport {
        name: "WriteToolCallEvent",
        kind: ExportKind::Interface,
        home: ExportHome::Reference("extensions::event::ExtensionEvent::ToolCall"),
    },
    TypeExport {
        name: "GrepToolCallEvent",
        kind: ExportKind::Interface,
        home: ExportHome::Reference("extensions::event::ExtensionEvent::ToolCall"),
    },
    TypeExport {
        name: "FindToolCallEvent",
        kind: ExportKind::Interface,
        home: ExportHome::Reference("extensions::event::ExtensionEvent::ToolCall"),
    },
    TypeExport {
        name: "LsToolCallEvent",
        kind: ExportKind::Interface,
        home: ExportHome::Reference("extensions::event::ExtensionEvent::ToolCall"),
    },
    TypeExport {
        name: "CustomToolCallEvent",
        kind: ExportKind::Interface,
        home: ExportHome::Reference("extensions::event::ExtensionEvent::ToolCall"),
    },
    TypeExport {
        name: "BashToolResultEvent",
        kind: ExportKind::Interface,
        home: ExportHome::Reference("extensions::event::ExtensionEvent::ToolResult"),
    },
    TypeExport {
        name: "PowerShellToolResultEvent",
        kind: ExportKind::Interface,
        home: ExportHome::Reference("extensions::event::ExtensionEvent::ToolResult"),
    },
    TypeExport {
        name: "ReadToolResultEvent",
        kind: ExportKind::Interface,
        home: ExportHome::Reference("extensions::event::ExtensionEvent::ToolResult"),
    },
    TypeExport {
        name: "EditToolResultEvent",
        kind: ExportKind::Interface,
        home: ExportHome::Reference("extensions::event::ExtensionEvent::ToolResult"),
    },
    TypeExport {
        name: "WriteToolResultEvent",
        kind: ExportKind::Interface,
        home: ExportHome::Reference("extensions::event::ExtensionEvent::ToolResult"),
    },
    TypeExport {
        name: "GrepToolResultEvent",
        kind: ExportKind::Interface,
        home: ExportHome::Reference("extensions::event::ExtensionEvent::ToolResult"),
    },
    TypeExport {
        name: "FindToolResultEvent",
        kind: ExportKind::Interface,
        home: ExportHome::Reference("extensions::event::ExtensionEvent::ToolResult"),
    },
    TypeExport {
        name: "LsToolResultEvent",
        kind: ExportKind::Interface,
        home: ExportHome::Reference("extensions::event::ExtensionEvent::ToolResult"),
    },
    TypeExport {
        name: "CustomToolResultEvent",
        kind: ExportKind::Interface,
        home: ExportHome::Reference("extensions::event::ExtensionEvent::ToolResult"),
    },
    TypeExport {
        name: "ContextEventResult",
        kind: ExportKind::Interface,
        home: ExportHome::Reference("extensions::reply::ExtensionReply::Messages"),
    },
    TypeExport {
        name: "ToolCallEventResult",
        kind: ExportKind::Interface,
        home: ExportHome::Reference("extensions::reply::ToolCallVeto"),
    },
    TypeExport {
        name: "ToolResultEventResult",
        kind: ExportKind::Interface,
        home: ExportHome::Reference("extensions::reply::ToolResultEdit"),
    },
    TypeExport {
        name: "MessageEndEventResult",
        kind: ExportKind::Interface,
        home: ExportHome::Reference("extensions::reply::ExtensionReply::Message"),
    },
    TypeExport {
        name: "BeforeAgentStartEventResult",
        kind: ExportKind::Interface,
        home: ExportHome::Reference("extensions::reply::BeforeAgentStartReply"),
    },
    TypeExport {
        name: "SessionBeforeSwitchResult",
        kind: ExportKind::Interface,
        home: ExportHome::Reference("extensions::reply::ExtensionReply::Cancel"),
    },
    TypeExport {
        name: "SessionBeforeForkResult",
        kind: ExportKind::Interface,
        home: ExportHome::Reference("extensions::reply::ExtensionReply::Cancel"),
    },
    TypeExport {
        name: "SessionBeforeCompactResult",
        kind: ExportKind::Interface,
        home: ExportHome::Reference("extensions::reply::BeforeCompactReply"),
    },
    TypeExport {
        name: "SessionBeforeTreeResult",
        kind: ExportKind::Interface,
        home: ExportHome::Reference("extensions::reply::BeforeTreeReply"),
    },
    TypeExport {
        name: "MessageRenderOptions",
        kind: ExportKind::Interface,
        home: ExportHome::Reference("extensions::markdown::MarkdownTransformContext"),
    },
    TypeExport {
        name: "MarkdownTransformContext",
        kind: ExportKind::Interface,
        home: ExportHome::Reference("extensions::markdown::MarkdownTransformContext"),
    },
    TypeExport {
        name: "MarkdownTransformerOptions",
        kind: ExportKind::Interface,
        home: ExportHome::Reference("extensions::markdown::MarkdownTransformerRegistration"),
    },
    TypeExport {
        name: "MarkdownTransformerRegistration",
        kind: ExportKind::Interface,
        home: ExportHome::Reference("extensions::markdown::MarkdownTransformerRegistration"),
    },
    TypeExport {
        name: "EntryRenderOptions",
        kind: ExportKind::Interface,
        home: ExportHome::Reference("extensions::markdown::MarkdownTransformContext"),
    },
    TypeExport {
        name: "RegisteredCommand",
        kind: ExportKind::Interface,
        home: ExportHome::Reference("core::agent_session::extensions::RegisteredCommand"),
    },
    TypeExport {
        name: "ResolvedCommand",
        kind: ExportKind::Interface,
        home: ExportHome::Reference("core::extensions::runner::ResolvedCommand"),
    },
    TypeExport {
        name: "ExtensionAPI",
        kind: ExportKind::Interface,
        home: ExportHome::Reference("core::extensions::loader::ExtensionApi"),
    },
    TypeExport {
        name: "ExtensionVirtualModel",
        kind: ExportKind::Interface,
        home: ExportHome::Port("core::extensions::types::ExtensionVirtualModel"),
    },
    TypeExport {
        name: "ProviderConfig",
        kind: ExportKind::Interface,
        home: ExportHome::Port("core::extensions::types::ProviderConfig"),
    },
    TypeExport {
        name: "ProviderChatModelConfig",
        kind: ExportKind::Interface,
        home: ExportHome::Port("core::extensions::types::ProviderChatModelConfig"),
    },
    TypeExport {
        name: "ProviderImageModelConfig",
        kind: ExportKind::Interface,
        home: ExportHome::Port("core::extensions::types::ProviderImageModelConfig"),
    },
    TypeExport {
        name: "ProviderClassifierModelConfig",
        kind: ExportKind::Interface,
        home: ExportHome::Port("core::extensions::types::ProviderClassifierModelConfig"),
    },
    TypeExport {
        name: "RegisteredTool",
        kind: ExportKind::Interface,
        home: ExportHome::Port("core::extensions::types::RegisteredTool"),
    },
    TypeExport {
        name: "ExtensionFlag",
        kind: ExportKind::Interface,
        home: ExportHome::Port("core::extensions::types::ExtensionFlag"),
    },
    TypeExport {
        name: "ExtensionShortcut",
        kind: ExportKind::Interface,
        home: ExportHome::Port("core::extensions::types::ExtensionShortcut"),
    },
    TypeExport {
        name: "ExtensionRuntimeState",
        kind: ExportKind::Interface,
        home: ExportHome::Port("core::extensions::types::ExtensionRuntimeState"),
    },
    TypeExport {
        name: "ExtensionActions",
        kind: ExportKind::Interface,
        home: ExportHome::Port("core::extensions::types::ExtensionActions"),
    },
    TypeExport {
        name: "ExtensionContextActions",
        kind: ExportKind::Interface,
        home: ExportHome::Port("core::extensions::types::ExtensionContextActions"),
    },
    TypeExport {
        name: "ExtensionCommandContextActions",
        kind: ExportKind::Interface,
        home: ExportHome::Port("core::extensions::types::ExtensionCommandContextActions"),
    },
    TypeExport {
        name: "ExtensionRuntime",
        kind: ExportKind::Interface,
        home: ExportHome::Reference("core::extensions::types::ExtensionRuntimeState"),
    },
    TypeExport {
        name: "Extension",
        kind: ExportKind::Interface,
        home: ExportHome::Port("core::extensions::types::LoadedExtension"),
    },
    TypeExport {
        name: "LoadExtensionsResult",
        kind: ExportKind::Interface,
        home: ExportHome::Port("core::extensions::types::LoadExtensionsResult"),
    },
    TypeExport {
        name: "ExtensionError",
        kind: ExportKind::Interface,
        home: ExportHome::Reference("extensions::reply::ExtensionError"),
    },
    TypeExport {
        name: "WidgetPlacement",
        kind: ExportKind::Type,
        home: ExportHome::Excluded(
            "dpi-tui: where the interactive mode draws a widget; excluded with the TUI",
        ),
    },
    TypeExport {
        name: "TerminalInputHandler",
        kind: ExportKind::Type,
        home: ExportHome::Excluded("dpi-tui: a raw terminal input listener; excluded with the TUI"),
    },
    TypeExport {
        name: "AutocompleteProviderFactory",
        kind: ExportKind::Type,
        home: ExportHome::Excluded("dpi-tui: the editor's autocomplete; excluded with the TUI"),
    },
    TypeExport {
        name: "EditorFactory",
        kind: ExportKind::Type,
        home: ExportHome::Excluded("dpi-tui: the editor component; excluded with the TUI"),
    },
    TypeExport {
        name: "ExtensionMode",
        kind: ExportKind::Type,
        home: ExportHome::Reference("extensions::event::ExtensionMode"),
    },
    TypeExport {
        name: "ToolExposure",
        kind: ExportKind::Type,
        home: ExportHome::Reference("extensions::tool_definition::ToolExposure"),
    },
    TypeExport {
        name: "ToolRenderers",
        kind: ExportKind::Type,
        home: ExportHome::Reference("extensions::tool_definition::ToolRenderer"),
    },
    TypeExport {
        name: "ToolRendererResolver",
        kind: ExportKind::Type,
        home: ExportHome::Reference("extensions::tool_definition::ToolRenderer"),
    },
    TypeExport {
        name: "ProjectTrustEventDecision",
        kind: ExportKind::Type,
        home: ExportHome::Reference("extensions::reply::TrustAnswer"),
    },
    TypeExport {
        name: "ProjectTrustHandler",
        kind: ExportKind::Type,
        home: ExportHome::Reference("extensions::reply::Extension"),
    },
    TypeExport {
        name: "SessionEvent",
        kind: ExportKind::Type,
        home: ExportHome::Reference("extensions::event::ExtensionEvent"),
    },
    TypeExport {
        name: "BeforeAgentStartEvent",
        kind: ExportKind::Type,
        home: ExportHome::Reference("extensions::event::ExtensionEvent"),
    },
    TypeExport {
        name: "AgentActivityOutcome",
        kind: ExportKind::Type,
        home: ExportHome::Reference("extensions::event::AgentActivityOutcome"),
    },
    TypeExport {
        name: "SessionBoundaryDraft",
        kind: ExportKind::Type,
        home: ExportHome::Reference("core::agent_session::extensions::SessionBoundaryDraft"),
    },
    TypeExport {
        name: "UIPromptKind",
        kind: ExportKind::Type,
        home: ExportHome::Excluded(
            "dpi-tui: UIPromptStart/End carry the kind as text; excluded with the TUI",
        ),
    },
    TypeExport {
        name: "ModelSelectSource",
        kind: ExportKind::Type,
        home: ExportHome::Reference("extensions::event::ModelSelectSource"),
    },
    TypeExport {
        name: "InputSource",
        kind: ExportKind::Type,
        home: ExportHome::Reference("extensions::event::InputSource"),
    },
    TypeExport {
        name: "InputEventResult",
        kind: ExportKind::Type,
        home: ExportHome::Reference("core::agent_session::extensions::InputDecision"),
    },
    TypeExport {
        name: "ToolCallEvent",
        kind: ExportKind::Type,
        home: ExportHome::Reference("extensions::event::ExtensionEvent::ToolCall"),
    },
    TypeExport {
        name: "ToolResultEvent",
        kind: ExportKind::Type,
        home: ExportHome::Reference("extensions::event::ExtensionEvent::ToolResult"),
    },
    TypeExport {
        name: "ExtensionEvent",
        kind: ExportKind::Type,
        home: ExportHome::Reference("extensions::event::ExtensionEvent"),
    },
    TypeExport {
        name: "TurnEndEventResult",
        kind: ExportKind::Type,
        home: ExportHome::Reference("core::agent_session::extensions::BoundaryResult"),
    },
    TypeExport {
        name: "AgentBeforeSettleEventResult",
        kind: ExportKind::Type,
        home: ExportHome::Reference("core::agent_session::extensions::BoundaryResult"),
    },
    TypeExport {
        name: "BeforeProviderRequestEventResult",
        kind: ExportKind::Type,
        home: ExportHome::Reference("extensions::reply::ExtensionReply::Payload"),
    },
    TypeExport {
        name: "UserBashEventResult",
        kind: ExportKind::Type,
        home: ExportHome::Reference("extensions::reply::ExtensionReply::UserBash"),
    },
    TypeExport {
        name: "MarkdownMessageType",
        kind: ExportKind::Type,
        home: ExportHome::Reference("extensions::markdown::MarkdownMessageType"),
    },
    TypeExport {
        name: "MarkdownTransformer",
        kind: ExportKind::Type,
        home: ExportHome::Reference("extensions::markdown::MarkdownTransformer"),
    },
    TypeExport {
        name: "ProviderModelConfig",
        kind: ExportKind::Type,
        home: ExportHome::Port("core::extensions::types::ProviderModelConfig"),
    },
    TypeExport {
        name: "ExtensionFactory",
        kind: ExportKind::Type,
        home: ExportHome::Port("core::extensions::types::ExtensionFactory"),
    },
    TypeExport {
        name: "InlineExtension",
        kind: ExportKind::Type,
        home: ExportHome::Port("core::extensions::types::InlineExtension"),
    },
    TypeExport {
        name: "SendMessageHandler",
        kind: ExportKind::Type,
        home: ExportHome::Reference("core::extensions::types::ExtensionActions"),
    },
    TypeExport {
        name: "SendUserMessageHandler",
        kind: ExportKind::Type,
        home: ExportHome::Reference("core::extensions::types::ExtensionActions"),
    },
    TypeExport {
        name: "AppendEntryHandler",
        kind: ExportKind::Type,
        home: ExportHome::Reference("core::extensions::types::ExtensionActions"),
    },
    TypeExport {
        name: "SetSessionNameHandler",
        kind: ExportKind::Type,
        home: ExportHome::Reference("core::extensions::types::ExtensionActions"),
    },
    TypeExport {
        name: "GetSessionNameHandler",
        kind: ExportKind::Type,
        home: ExportHome::Reference("core::extensions::types::ExtensionActions"),
    },
    TypeExport {
        name: "GetActiveToolsHandler",
        kind: ExportKind::Type,
        home: ExportHome::Reference("core::extensions::types::ExtensionActions"),
    },
    TypeExport {
        name: "ToolInfo",
        kind: ExportKind::Type,
        home: ExportHome::Reference("core::agent_session::tools::ToolInfo"),
    },
    TypeExport {
        name: "GetAllToolsHandler",
        kind: ExportKind::Type,
        home: ExportHome::Reference("core::extensions::types::ExtensionActions"),
    },
    TypeExport {
        name: "GetSettingsHandler",
        kind: ExportKind::Type,
        home: ExportHome::Reference("core::extensions::types::ExtensionActions"),
    },
    TypeExport {
        name: "GetCommandsHandler",
        kind: ExportKind::Type,
        home: ExportHome::Reference("core::extensions::types::ExtensionActions"),
    },
    TypeExport {
        name: "SetActiveToolsHandler",
        kind: ExportKind::Type,
        home: ExportHome::Reference("core::extensions::types::ExtensionActions"),
    },
    TypeExport {
        name: "RefreshToolsHandler",
        kind: ExportKind::Type,
        home: ExportHome::Reference("core::extensions::types::ExtensionActions"),
    },
    TypeExport {
        name: "SetModelHandler",
        kind: ExportKind::Type,
        home: ExportHome::Reference("core::extensions::types::ExtensionActions"),
    },
    TypeExport {
        name: "GetThinkingLevelHandler",
        kind: ExportKind::Type,
        home: ExportHome::Reference("core::extensions::types::ExtensionActions"),
    },
    TypeExport {
        name: "SetThinkingLevelHandler",
        kind: ExportKind::Type,
        home: ExportHome::Reference("core::extensions::types::ExtensionActions"),
    },
    TypeExport {
        name: "SetLabelHandler",
        kind: ExportKind::Type,
        home: ExportHome::Reference("core::extensions::types::ExtensionActions"),
    },
    TypeExport {
        name: "defineTool",
        kind: ExportKind::Function,
        home: ExportHome::Reference("extensions::tool_definition::ToolDefinition::new"),
    },
    TypeExport {
        name: "isBashToolResult",
        kind: ExportKind::Function,
        home: ExportHome::Reference("extensions::event::ExtensionEvent::ToolResult"),
    },
    TypeExport {
        name: "isPowerShellToolResult",
        kind: ExportKind::Function,
        home: ExportHome::Reference("extensions::event::ExtensionEvent::ToolResult"),
    },
    TypeExport {
        name: "isReadToolResult",
        kind: ExportKind::Function,
        home: ExportHome::Reference("extensions::event::ExtensionEvent::ToolResult"),
    },
    TypeExport {
        name: "isEditToolResult",
        kind: ExportKind::Function,
        home: ExportHome::Reference("extensions::event::ExtensionEvent::ToolResult"),
    },
    TypeExport {
        name: "isWriteToolResult",
        kind: ExportKind::Function,
        home: ExportHome::Reference("extensions::event::ExtensionEvent::ToolResult"),
    },
    TypeExport {
        name: "isGrepToolResult",
        kind: ExportKind::Function,
        home: ExportHome::Reference("extensions::event::ExtensionEvent::ToolResult"),
    },
    TypeExport {
        name: "isFindToolResult",
        kind: ExportKind::Function,
        home: ExportHome::Reference("extensions::event::ExtensionEvent::ToolResult"),
    },
    TypeExport {
        name: "isLsToolResult",
        kind: ExportKind::Function,
        home: ExportHome::Reference("extensions::event::ExtensionEvent::ToolResult"),
    },
    TypeExport {
        name: "isToolCallEventType",
        kind: ExportKind::Function,
        home: ExportHome::Reference("extensions::event::ExtensionEvent::ToolCall"),
    },
    TypeExport {
        name: "ExecOptions",
        kind: ExportKind::Type,
        home: ExportHome::Reference("core::exec::ExecOptions"),
    },
    TypeExport {
        name: "ExecResult",
        kind: ExportKind::Type,
        home: ExportHome::Reference("core::exec::ExecResult"),
    },
    TypeExport {
        name: "BuildSystemPromptOptions",
        kind: ExportKind::Type,
        home: ExportHome::Reference("core::system_prompt::BuildSystemPromptOptions"),
    },
    TypeExport {
        name: "NormalizedBuildSystemPromptOptions",
        kind: ExportKind::Type,
        home: ExportHome::Reference("core::system_prompt::NormalizedBuildSystemPromptOptions"),
    },
    TypeExport {
        name: "AgentToolResult",
        kind: ExportKind::Type,
        home: ExportHome::Reference("dpi_agent::AgentToolResult"),
    },
    TypeExport {
        name: "AgentToolUpdateCallback",
        kind: ExportKind::Type,
        home: ExportHome::Reference("extensions::tool_definition::ExecuteToolOptions"),
    },
    TypeExport {
        name: "ToolExecutionMode",
        kind: ExportKind::Type,
        home: ExportHome::Reference("dpi_agent::ToolExecutionMode"),
    },
    TypeExport {
        name: "AppKeybinding",
        kind: ExportKind::Type,
        home: ExportHome::Reference("dpi_tui::keybindings::Keybinding"),
    },
    TypeExport {
        name: "KeybindingsManager",
        kind: ExportKind::Type,
        home: ExportHome::Reference("core::keybindings::KeybindingsManager"),
    },
    TypeExport {
        name: "CacheWarmingDecisionEvent",
        kind: ExportKind::Type,
        home: ExportHome::Reference("core::cache_warmer::CacheWarmingDecisionEvent"),
    },
    TypeExport {
        name: "CacheWarmingDecisionEventResult",
        kind: ExportKind::Type,
        home: ExportHome::Reference("core::cache_warmer::CacheWarmingDecisionEventResult"),
    },
];

/// `ContextUsage`: how much of the model's window the context takes.
#[derive(Clone, Debug, PartialEq)]
pub struct ContextUsage {
    /// Estimated context tokens, or `None` when unknown - right after a compaction, before the next
    /// response, there is nothing to measure.
    pub tokens: Option<f64>,
    /// The model's context window, in tokens.
    pub context_window: f64,
    /// Usage as a percentage of the window, or `None` when the token count is unknown.
    pub percent: Option<f64>,
}

/// What `CompactOptions` calls when the compaction finishes, `onComplete`.
pub type CompactCompleteFn = Arc<dyn Fn(&CompactionResult) + Send + Sync>;

/// What `CompactOptions` calls when the compaction fails, `onError`.
///
/// The original passes an `Error`; a Rust failure crossing this seam is its message, which is what every
/// caller of it renders.
pub type CompactErrorFn = Arc<dyn Fn(&str) + Send + Sync>;

/// Where a `dpi.events` handler's failure is reported, which the runner installs, `reportError`.
pub type ErrorReporter = Arc<dyn Fn(&ExtensionError) + Send + Sync>;

/// `CompactOptions`: what a handler asks a compaction to do.
#[derive(Clone, Default)]
pub struct CompactOptions {
    /// Instructions appended to the summarizer's prompt.
    pub custom_instructions: Option<String>,
    /// Called with the compaction's result.
    pub on_complete: Option<CompactCompleteFn>,
    /// Called with the failure text when the compaction fails.
    pub on_error: Option<CompactErrorFn>,
}

impl std::fmt::Debug for CompactOptions {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("CompactOptions")
            .field("custom_instructions", &self.custom_instructions)
            .field("on_complete", &self.on_complete.is_some())
            .field("on_error", &self.on_error.is_some())
            .finish()
    }
}

/// One flag an extension registered, `ExtensionFlag`.
///
/// A tagged union because the original's `type` decides the JavaScript type of `default`, and it checks
/// that at registration: a `boolean` flag cannot carry a string default. Making the pairing
/// unrepresentable removes the original's `Invalid default for flag ...` error from this path; the
/// scripted path, which receives the two members as JSON, still reports it (see
/// `crate::extensions::js::api::HostBridge::register_flag`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ExtensionFlag {
    /// A `boolean` flag.
    Boolean {
        /// The name a user types after `--`.
        name: String,
        /// The one-line description the CLI help shows.
        description: Option<String>,
        /// The value when the CLI does not set one.
        default: Option<bool>,
        /// The extension that registered it.
        extension_path: String,
    },
    /// A `string` flag.
    String {
        /// The name a user types after `--`.
        name: String,
        /// The one-line description the CLI help shows.
        description: Option<String>,
        /// The value when the CLI does not set one.
        default: Option<String>,
        /// The extension that registered it.
        extension_path: String,
    },
}

impl ExtensionFlag {
    /// A `boolean` flag with no default.
    #[must_use]
    pub fn boolean(name: &str, extension_path: &str) -> Self {
        ExtensionFlag::Boolean {
            name: name.to_owned(),
            description: None,
            default: None,
            extension_path: extension_path.to_owned(),
        }
    }

    /// A `string` flag with no default.
    #[must_use]
    pub fn string(name: &str, extension_path: &str) -> Self {
        ExtensionFlag::String {
            name: name.to_owned(),
            description: None,
            default: None,
            extension_path: extension_path.to_owned(),
        }
    }

    /// The name a user types after `--`.
    #[must_use]
    pub fn name(&self) -> &str {
        match self {
            ExtensionFlag::Boolean { name, .. } | ExtensionFlag::String { name, .. } => name,
        }
    }

    /// The extension that registered it.
    #[must_use]
    pub fn extension_path(&self) -> &str {
        match self {
            ExtensionFlag::Boolean { extension_path, .. }
            | ExtensionFlag::String { extension_path, .. } => extension_path,
        }
    }

    /// The declared type, as the original spells it in `type`.
    #[must_use]
    pub fn kind(&self) -> &'static str {
        match self {
            ExtensionFlag::Boolean { .. } => "boolean",
            ExtensionFlag::String { .. } => "string",
        }
    }

    /// The declared default, as the flag table holds it.
    #[must_use]
    pub fn default_value(&self) -> Option<FlagValue> {
        match self {
            ExtensionFlag::Boolean { default, .. } => default.map(FlagValue::Boolean),
            ExtensionFlag::String { default, .. } => default.clone().map(FlagValue::String),
        }
    }
}

/// A flag's value, which is what the flag table holds.
///
/// A tagged union rather than JSON: the original's table is `Map<string, boolean | string>`, and a JSON
/// value would admit `null`, a number and an object that the original cannot put there.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FlagValue {
    /// A `boolean` flag's value.
    Boolean(bool),
    /// A `string` flag's value.
    String(String),
}

impl FlagValue {
    /// The value as JSON, for a caller that renders it.
    #[must_use]
    pub fn to_json(&self) -> JsonValue {
        match self {
            FlagValue::Boolean(value) => JsonValue::Bool(*value),
            FlagValue::String(value) => JsonValue::String(value.clone()),
        }
    }
}

/// The future a shortcut handler returns.
pub type ShortcutFuture =
    std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send>>;

/// A keyboard shortcut handler, `registerShortcut`'s `handler`.
pub type ShortcutHandler =
    Arc<dyn Fn(&dyn crate::extensions::ExtensionHost) -> ShortcutFuture + Send + Sync>;

/// One keyboard shortcut an extension registered, `ExtensionShortcut`.
#[derive(Clone)]
pub struct ExtensionShortcut {
    /// The key the shortcut is bound to.
    pub shortcut: KeyId,
    /// The description a keybinding hint shows.
    pub description: Option<String>,
    /// What it runs.
    pub handler: ShortcutHandler,
    /// The extension that registered it.
    pub extension_path: String,
}

impl std::fmt::Debug for ExtensionShortcut {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ExtensionShortcut")
            .field("shortcut", &self.shortcut)
            .field("description", &self.description)
            .field("extension_path", &self.extension_path)
            .finish_non_exhaustive()
    }
}

/// One tool an extension registered, `RegisteredTool`: its declaration, its body, and where it came from.
///
/// The original's `definition` carries the `execute`; here the declaration and the body are
/// [`ExecutableTool`]'s two halves for the reason `core::tools::tool_definition_wrapper` documents.
pub struct RegisteredTool {
    /// The tool, declaration and body.
    pub definition: ExecutableTool,
    /// The extension that registered it, which the model-facing `ToolInfo` reports.
    pub source_info: SourceInfo,
}

impl std::fmt::Debug for RegisteredTool {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RegisteredTool")
            .field("definition", &self.definition)
            .finish_non_exhaustive()
    }
}

/// One loaded extension, the original's `Extension`.
///
/// Named `LoadedExtension` because [`crate::extensions::Extension`] is the trait a compiled extension
/// implements. The original has one name for both because a JavaScript object and its interface coincide;
/// in Rust the trait and the loader's record of what an extension asked for are two things, and only the
/// record has to be inspectable by the host.
#[derive(Clone)]
pub struct LoadedExtension {
    /// The path as the loader was given it, which is what a diagnostic quotes.
    pub path: String,
    /// The path resolved against the loader's cwd.
    pub resolved_path: String,
    /// Whether the startup extension list leaves it out.
    pub hidden: bool,
    /// Whether another extension registering the same tool, command or flag name drops it.
    pub replaceable: bool,
    /// Who provided it.
    pub source_info: SourceInfo,
    /// The event tags it has a handler for, in registration order.
    ///
    /// Tags rather than handlers: a compiled extension's handlers are its [`crate::extensions::Extension`]
    /// implementation and a scripted one's live in its VM, so the tag set is all the host reads - it is
    /// what `hasHandlers` answers, and what lets a session skip building a payload nobody wants.
    pub handler_tags: Vec<String>,
    /// The names of the tools it registered.
    pub tools: Vec<String>,
    /// The custom-message types it registered a renderer for.
    pub message_renderers: Vec<String>,
    /// The custom-entry types it registered a renderer for.
    pub entry_renderers: Vec<String>,
    /// Its Markdown transformer, when it registered one.
    pub markdown_transformer: Option<MarkdownTransformer>,
    /// Its Markdown transformer's surfaces, when it registered one.
    pub markdown_transformer_message_types: Vec<crate::extensions::markdown::MarkdownMessageType>,
    /// Its commands, in registration order.
    pub commands: Vec<RegisteredCommand>,
    /// Its flags, in registration order.
    pub flags: Vec<ExtensionFlag>,
    /// Its keyboard shortcuts, in registration order.
    pub shortcuts: Vec<ExtensionShortcut>,
}

impl LoadedExtension {
    /// A record with no registrations, which is what the loader fills in while the factory runs.
    #[must_use]
    pub fn new(path: &str, resolved_path: &str, source_info: SourceInfo) -> Self {
        Self {
            path: path.to_owned(),
            resolved_path: resolved_path.to_owned(),
            hidden: false,
            replaceable: false,
            source_info,
            handler_tags: Vec::new(),
            tools: Vec::new(),
            message_renderers: Vec::new(),
            entry_renderers: Vec::new(),
            markdown_transformer: None,
            markdown_transformer_message_types: Vec::new(),
            commands: Vec::new(),
            flags: Vec::new(),
            shortcuts: Vec::new(),
        }
    }

    /// Whether it registered a handler for `tag`.
    #[must_use]
    pub fn has_handler(&self, tag: &str) -> bool {
        self.handler_tags.iter().any(|existing| existing == tag)
    }
}

impl std::fmt::Debug for LoadedExtension {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("LoadedExtension")
            .field("path", &self.path)
            .field("resolved_path", &self.resolved_path)
            .field("hidden", &self.hidden)
            .field("replaceable", &self.replaceable)
            .field("source_info", &self.source_info)
            .field("handler_tags", &self.handler_tags)
            .field("tools", &self.tools)
            .field("commands", &self.commands)
            .field("flags", &self.flags)
            .finish_non_exhaustive()
    }
}

/// One extension that failed to load, `errors`'s member: `{ path, error }`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExtensionLoadError {
    /// The path as the loader was given it.
    pub path: String,
    /// Why it failed, as a user should read it.
    pub error: String,
}

/// One warning a load produced, `warnings`'s member: `{ path, warning }`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExtensionLoadWarning {
    /// The path as the loader was given it.
    pub path: String,
    /// What the user should know.
    pub warning: String,
}

/// What a load produced, `LoadExtensionsResult`.
///
/// `warnings` is a list here where the original's is optional: an absent list and an empty one read the
/// same way to every caller, and a caller that appends a warning does not have to initialise the field.
#[derive(Clone)]
pub struct LoadExtensionsResult {
    /// The extensions that loaded, in load order.
    pub extensions: Vec<LoadedExtension>,
    /// The ones that did not.
    pub errors: Vec<ExtensionLoadError>,
    /// Everything the load wants to tell the user without failing.
    pub warnings: Vec<ExtensionLoadWarning>,
    /// The shared runtime the extensions registered into.
    pub runtime: Arc<ExtensionRuntimeState>,
}

impl std::fmt::Debug for LoadExtensionsResult {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("LoadExtensionsResult")
            .field("extensions", &self.extensions)
            .field("errors", &self.errors)
            .field("warnings", &self.warnings)
            .finish_non_exhaustive()
    }
}

/// The future an extension factory returns, borrowing the API it was handed.
///
/// The lifetime is explicit because a factory registers *through* the API it is given, so its future holds
/// the borrow. The original has no such problem: it passes the object by reference into an `async` function
/// that returns a promise, and the engine keeps the object alive for it.
pub type FactoryFuture<'a> =
    std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send + 'a>>;

/// An extension's initialisation, `ExtensionFactory`: it receives the API and registers everything.
///
/// A failure is the factory's: the original lets it reject and the loader turns the rejection into a load
/// error, so the port returns `Err(message)` for the same outcome.
pub type ExtensionFactory =
    Arc<dyn for<'a> Fn(&'a ExtensionApi) -> FactoryFuture<'a> + Send + Sync>;

/// An extension supplied as code rather than as a file, `InlineExtension`.
pub enum InlineExtension {
    /// A bare factory. Its path is `<inline:N>`, N being its one-based position in the list.
    Factory(ExtensionFactory),
    /// A factory with the metadata that makes it a named extension.
    Named {
        /// The name the startup list shows, as `<inline:name>`.
        name: String,
        /// Its initialisation.
        factory: ExtensionFactory,
        /// Whether the startup list leaves it out.
        hidden: bool,
        /// Whether another extension claiming the same tool, command or flag name drops it.
        replaceable: bool,
        /// Whether it supplies the code of the `builtin:<name>` resource instead of loading inline.
        builtin: bool,
    },
}

impl InlineExtension {
    /// Its initialisation.
    #[must_use]
    pub fn factory(&self) -> &ExtensionFactory {
        match self {
            InlineExtension::Factory(factory) => factory,
            InlineExtension::Named { factory, .. } => factory,
        }
    }

    /// The synthetic path it loads under: `<inline:name>` for a named extension, `<inline:N>` for a bare
    /// factory at zero-based position `index`.
    ///
    /// A named built-in loads under `builtin:name` instead, which is a resource path like a file: the
    /// `extensions` setting can disable it by name. Both spellings are the original's, and both matter
    /// because the startup list and the error text quote the path.
    #[must_use]
    pub fn path(&self, index: usize) -> String {
        match self {
            InlineExtension::Factory(_) => format!("<inline:{}>", index + 1),
            InlineExtension::Named { name, builtin, .. } => {
                if *builtin {
                    format!("{BUILTIN_PATH_PREFIX}{name}")
                } else {
                    format!("<inline:{name}>")
                }
            }
        }
    }

    /// Whether the startup extension list leaves it out.
    #[must_use]
    pub fn hidden(&self) -> bool {
        match self {
            InlineExtension::Factory(_) => false,
            InlineExtension::Named { hidden, .. } => *hidden,
        }
    }

    /// Whether another extension claiming the same tool, command or flag name drops it.
    #[must_use]
    pub fn replaceable(&self) -> bool {
        match self {
            InlineExtension::Factory(_) => false,
            InlineExtension::Named { replaceable, .. } => *replaceable,
        }
    }
}

impl std::fmt::Debug for InlineExtension {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            InlineExtension::Factory(_) => formatter.write_str("InlineExtension::Factory"),
            InlineExtension::Named {
                name,
                hidden,
                replaceable,
                builtin,
                ..
            } => formatter
                .debug_struct("InlineExtension::Named")
                .field("name", name)
                .field("hidden", hidden)
                .field("replaceable", replaceable)
                .field("builtin", builtin)
                .finish_non_exhaustive(),
        }
    }
}

/// How a message is delivered while the agent streams, `deliverAs` on `sendMessage`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MessageDelivery {
    /// Delivered as steering, which redirects the turn in flight.
    Steer,
    /// Queued behind the turn.
    FollowUp,
    /// Delivered at the start of the next turn.
    NextTurn,
}

impl MessageDelivery {
    /// The wire spelling, which is the original's literal.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            MessageDelivery::Steer => "steer",
            MessageDelivery::FollowUp => "followUp",
            MessageDelivery::NextTurn => "nextTurn",
        }
    }
}

/// How a user message is delivered while the agent streams, `deliverAs` on `sendUserMessage`.
///
/// A separate type from [`MessageDelivery`] because the original's two `deliverAs` unions differ: a user
/// message cannot be held for the next turn, since it always starts one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UserMessageDelivery {
    /// Delivered as steering.
    Steer,
    /// Queued behind the turn.
    FollowUp,
}

impl UserMessageDelivery {
    /// The wire spelling, which is the original's literal.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            UserMessageDelivery::Steer => "steer",
            UserMessageDelivery::FollowUp => "followUp",
        }
    }
}

/// What `sendMessage` delivers, `Pick<CustomMessage, "customType" | "content" | "display" | "details">`.
#[derive(Clone, Debug, PartialEq)]
pub struct OutgoingMessage {
    /// The extension's own type name, which its renderer is keyed on.
    pub custom_type: String,
    /// The body.
    pub content: MessageContent,
    /// Whether the user sees it.
    pub display: bool,
    /// Whatever the extension attaches for its renderer.
    pub details: Option<JsonValue>,
}

/// `sendMessage`'s options.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SendMessageOptions {
    /// Whether an idle agent starts a turn for the message.
    pub trigger_turn: bool,
    /// How it is delivered while the agent streams; `None` queues nothing.
    pub deliver_as: Option<MessageDelivery>,
}

/// `sendUserMessage`'s options.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SendUserMessageOptions {
    /// How it is delivered while the agent streams; `None` queues nothing.
    pub deliver_as: Option<UserMessageDelivery>,
    /// Whether extension commands, skill commands and prompt templates in the text are expanded.
    pub expand_prompt_templates: bool,
}

/// The session actions `dpi.*` performs, `ExtensionActions`.
///
/// A trait rather than a bundle of closures: every member is a question the running session answers, and
/// the session is the only object that can answer it. The original creates a struct of throwing stubs and
/// has `runner.bindCore()` replace each one; here the actions are absent until
/// [`ExtensionRuntimeState::bind`], so there is no half-filled struct to forget a member of.
#[async_trait::async_trait]
pub trait ExtensionActions: Send + Sync {
    /// Append a custom message to the transcript, and optionally start a turn for it.
    fn send_message(&self, message: OutgoingMessage, options: SendMessageOptions);

    /// Send a user message, which always starts a turn.
    fn send_user_message(&self, content: MessageContent, options: SendUserMessageOptions);

    /// Append a custom entry, which reaches no request.
    fn append_entry(&self, custom_type: &str, data: Option<JsonValue>);

    /// Set the session's display name.
    fn set_session_name(&self, name: &str);

    /// The session's display name, when it has one.
    fn get_session_name(&self) -> Option<String>;

    /// Set or clear a label on an entry.
    fn set_label(&self, entry_id: &str, label: Option<&str>);

    /// The names of the active tools, which are the tools declared to the model.
    fn get_active_tools(&self) -> Vec<String>;

    /// Every configured tool with its schema, guidelines, exposure and source.
    fn get_all_tools(&self) -> Vec<ToolInfo>;

    /// A copy of the effective settings, global and project merged.
    fn get_settings(&self) -> Settings;

    /// Replace the active tool set by name.
    fn set_active_tools(&self, tool_names: &[String]);

    /// Re-read the tool definitions after a registration.
    fn refresh_tools(&self);

    /// The slash commands available in this session.
    fn get_commands(&self) -> Vec<SlashCommandInfo>;

    /// Select the session's model, answering whether its provider has authentication configured.
    async fn set_model(&self, model: &Model) -> Result<bool, String>;

    /// The current thinking level.
    fn get_thinking_level(&self) -> ThinkingLevel;

    /// Select the thinking level, clamped to the model's capabilities.
    fn set_thinking_level(&self, level: ThinkingLevel);
}

/// The session questions `ctx.*` asks, `ExtensionContextActions`.
///
/// The runner builds one context per dispatch from these. The loader declares the trait because
/// `types.ts` declares it; the implementation is the runner's, and it is not needed to load an extension.
pub trait ExtensionContextActions: Send + Sync {
    /// The current model.
    fn get_model(&self) -> Option<Model>;
    /// The models scoped to this session.
    fn get_scoped_models(&self) -> Vec<crate::core::model_resolver::ScopedModel>;
    /// Whether the agent is idle.
    fn is_idle(&self) -> bool;
    /// Whether project-local trust is active.
    fn is_project_trusted(&self) -> bool;
    /// The current abort signal, when the agent streams.
    fn get_signal(&self) -> Option<dpi_ai_core::CancelToken>;
    /// Abort the current operation.
    fn abort(&self);
    /// Whether messages are queued.
    fn has_pending_messages(&self) -> bool;
    /// Shut dpi down.
    fn shutdown(&self);
    /// The context usage of the active model.
    fn get_context_usage(&self) -> Option<ContextUsage>;
    /// Start a compaction without waiting for it.
    fn compact(&self, options: CompactOptions);
    /// The current effective system prompt.
    fn get_system_prompt(&self) -> String;
    /// The current base prompt options, which a command handler may read.
    fn get_system_prompt_options(
        &self,
    ) -> Option<crate::core::system_prompt::BuildSystemPromptOptions>;
    /// The tools `ctx.executeTool()` may call.
    fn get_callable_tools(&self) -> Vec<Arc<dyn dpi_agent::AgentTool>>;
}

/// The session control only a command handler has, `ExtensionCommandContextActions`.
///
/// Only the interactive mode can invoke a command, so only it supplies these. A command that asks for one
/// where none exists is told so; the original's optional members are absent there for the same reason.
#[async_trait::async_trait]
pub trait ExtensionCommandContextActions: Send + Sync {
    /// Wait for the agent to finish streaming.
    async fn wait_for_idle(&self) -> Result<(), String>;
    /// Start a new session.
    async fn new_session(&self, options: NewSessionOptions) -> Result<SessionReplacement, String>;
    /// Fork from an entry, creating a new session file.
    async fn fork(
        &self,
        entry_id: &str,
        options: ForkOptions,
    ) -> Result<SessionReplacement, String>;
    /// Navigate to a different point in the session tree.
    async fn navigate_tree(
        &self,
        target_id: &str,
        options: NavigateTreeOptions,
    ) -> Result<SessionReplacement, String>;
    /// Switch to another session file.
    async fn switch_session(
        &self,
        session_path: &str,
        options: SwitchSessionOptions,
    ) -> Result<SessionReplacement, String>;
    /// Reload extensions, skills, prompts, themes and context files.
    async fn reload(&self) -> Result<(), String>;
}

/// `newSession`'s options.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NewSessionOptions {
    /// The session to record as this one's parent.
    pub parent_session: Option<String>,
}

/// Where a fork starts, `fork`'s `position`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ForkPosition {
    /// Start before the named entry.
    #[default]
    Before,
    /// Start at the named entry.
    At,
}

/// `fork`'s options.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ForkOptions {
    /// Where the new session starts.
    pub position: ForkPosition,
}

/// `navigateTree`'s options.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NavigateTreeOptions {
    /// Whether to summarize the branch being left.
    pub summarize: bool,
    /// Instructions for the summarizer.
    pub custom_instructions: Option<String>,
    /// Whether those instructions replace the default prompt instead of being appended.
    pub replace_instructions: bool,
    /// A label to attach to the branch summary entry.
    pub label: Option<String>,
}

/// `switchSession`'s options.
///
/// The original declares `withSession`, a callback that receives the replacement session's context. A
/// callback-taking option cannot be a plain member once `switch_session` is a trait method, so the
/// replacement's context is what the host hands the command after the call returns.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SwitchSessionOptions {}

/// Whether a session replacement happened, `{ cancelled: boolean }`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SessionReplacement {
    /// Whether the user cancelled it.
    pub cancelled: bool,
}

/// A provider registration queued during extension loading, `pendingProviderRegistrations`'s member.
#[derive(Clone, Debug, PartialEq)]
pub struct PendingProviderRegistration {
    /// The provider's name.
    pub name: String,
    /// Its configuration.
    pub config: ProviderConfig,
    /// The extension that registered it.
    pub extension_path: String,
}

/// A native provider registration queued during extension loading.
pub struct PendingNativeProviderRegistration {
    /// The finished provider.
    pub provider: Provider,
    /// The extension that registered it.
    pub extension_path: String,
}

impl std::fmt::Debug for PendingNativeProviderRegistration {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PendingNativeProviderRegistration")
            .field("provider", &self.provider.id)
            .field("extension_path", &self.extension_path)
            .finish()
    }
}

/// A virtual model registration queued during extension loading.
#[derive(Clone)]
pub struct PendingVirtualModelRegistration {
    /// The model and its route.
    pub definition: ExtensionVirtualModel,
    /// The extension that registered it.
    pub extension_path: String,
}

impl std::fmt::Debug for PendingVirtualModelRegistration {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PendingVirtualModelRegistration")
            .field("definition", &self.definition.definition.id)
            .field("extension_path", &self.extension_path)
            .finish()
    }
}

/// The routing function of a virtual model an extension registered.
///
/// The original's route is `(request, ctx)` and the context is created per request by the runtime, so the
/// port's closure captures whatever it reads. That also keeps routing synchronous, which
/// [`crate::core::model_runtime::VirtualModelRegistration`] already is.
pub type VirtualModelRouteFn = Arc<dyn Fn(&VirtualRouteRequest) -> VirtualRoute + Send + Sync>;

/// A virtual model an extension registered, `ExtensionVirtualModel`: a definition plus its route.
#[derive(Clone)]
pub struct ExtensionVirtualModel {
    /// The catalog entry's definition.
    pub definition: VirtualModelDefinition,
    /// Where each request goes.
    pub route: VirtualModelRouteFn,
}

impl std::fmt::Debug for ExtensionVirtualModel {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ExtensionVirtualModel")
            .field("definition", &self.definition)
            .finish_non_exhaustive()
    }
}

/// The runtime's registration for a virtual model an extension supplied.
#[must_use]
pub fn virtual_model_registration(
    model: ExtensionVirtualModel,
) -> crate::core::model_runtime::VirtualModelRegistration {
    let entry = crate::core::virtual_models::create_virtual_model(&model.definition);
    let route = model.route;
    crate::core::model_runtime::VirtualModelRegistration::new(entry, move |request| route(request))
}

/// What a provider registration says about one model, `ProviderModelConfig`.
#[derive(Clone, Debug, PartialEq)]
pub enum ProviderModelConfig {
    /// A chat model, which omits `type` or states `"chat"`.
    Chat(ProviderChatModelConfig),
    /// An image-generation model.
    Image(ProviderImageModelConfig),
    /// A structured classifier model.
    Classifier(ProviderClassifierModelConfig),
}

impl ProviderModelConfig {
    /// The configuration as the model registry's wire object.
    ///
    /// Every member is written under the original interface's own name, because the original hands its
    /// `ProviderModelConfig` object to `ModelRegistry.registerProvider` unchanged: the object *is* the
    /// wire form. The metadata members (`cost`, `inputLimits`, `thinkingLevelMap`, `promptCache`,
    /// `compat`, `samplingParams`) are JSON here for the same reason - they are the model's own metadata,
    /// which `core/model-runtime` already parses from `models.json`.
    #[must_use]
    pub fn to_json(&self) -> JsonValue {
        let (base, type_tag) = match self {
            ProviderModelConfig::Chat(config) => (&config.base, "chat"),
            ProviderModelConfig::Image(config) => (&config.base, "image"),
            ProviderModelConfig::Classifier(config) => (&config.base, "classifier"),
        };
        let mut object = JsonObject::new();
        object.insert("id", base.id.as_str());
        object.insert("name", base.name.as_str());
        object.insert("type", type_tag);
        if let Some(api) = &base.api {
            object.insert("api", api.as_str());
        }
        if let Some(base_url) = &base.base_url {
            object.insert("baseUrl", base_url.as_str());
        }
        object.insert(
            "input",
            JsonValue::Array(
                base.input
                    .iter()
                    .map(|input| JsonValue::String((*input).to_owned()))
                    .collect(),
            ),
        );
        if let Some(input_limits) = &base.input_limits {
            object.insert("inputLimits", input_limits.clone());
        }
        object.insert("cost", base.cost.clone());
        if let Some(headers) = &base.headers {
            object.insert("headers", headers_json(headers));
        }
        match self {
            ProviderModelConfig::Chat(config) => {
                object.insert("reasoning", config.reasoning);
                if let Some(map) = &config.thinking_level_map {
                    object.insert("thinkingLevelMap", map.clone());
                }
                if let Some(cache) = &config.prompt_cache {
                    object.insert("promptCache", cache.clone());
                }
                object.insert("contextWindow", JsonValue::from(config.context_window));
                object.insert("maxTokens", JsonValue::from(config.max_tokens));
                if let Some(params) = &config.sampling_params {
                    object.insert("samplingParams", params.clone());
                }
                if let Some(compat) = &config.compat {
                    object.insert("compat", compat.clone());
                }
            }
            ProviderModelConfig::Image(config) => {
                object.insert(
                    "output",
                    JsonValue::Array(
                        config
                            .output
                            .iter()
                            .map(|output| JsonValue::String((*output).to_owned()))
                            .collect(),
                    ),
                );
            }
            ProviderModelConfig::Classifier(config) => {
                object.insert("contextWindow", JsonValue::from(config.context_window));
            }
        }
        JsonValue::Object(object)
    }
}

/// The members every provider model configuration shares, `ProviderModelConfigBase`.
#[derive(Clone, Debug, PartialEq)]
pub struct ProviderModelConfigBase {
    /// The model's id.
    pub id: String,
    /// Its display name.
    pub name: String,
    /// Its api type, overriding the provider's.
    pub api: Option<String>,
    /// Its endpoint, overriding the provider's.
    pub base_url: Option<String>,
    /// The input modalities it accepts, `"text"` and `"image"`.
    pub input: Vec<&'static str>,
    /// The provider's input limits and cache-safe image preprocessing metadata.
    pub input_limits: Option<JsonValue>,
    /// The per-million-token rates and the optional request-wide pricing tiers.
    pub cost: JsonValue,
    /// Headers for this model's requests.
    pub headers: Option<Vec<(String, String)>>,
}

impl ProviderModelConfigBase {
    /// A text-only model with the given id, name and cost.
    #[must_use]
    pub fn new(id: &str, name: &str, cost: JsonValue) -> Self {
        Self {
            id: id.to_owned(),
            name: name.to_owned(),
            api: None,
            base_url: None,
            input: vec!["text"],
            input_limits: None,
            cost,
            headers: None,
        }
    }
}

/// A chat model's configuration, `ProviderChatModelConfig`.
#[derive(Clone, Debug, PartialEq)]
pub struct ProviderChatModelConfig {
    /// The shared members.
    pub base: ProviderModelConfigBase,
    /// Whether the model supports extended thinking.
    pub reasoning: bool,
    /// Maps thinking levels to provider-specific values; `null` marks a level unsupported.
    pub thinking_level_map: Option<JsonValue>,
    /// The prompt cache lifetime per retention tier. Unset disables cache warming.
    pub prompt_cache: Option<JsonValue>,
    /// The maximum context window, in tokens.
    pub context_window: f64,
    /// The maximum output, in tokens.
    pub max_tokens: f64,
    /// Sampling parameters passed to the provider.
    pub sampling_params: Option<JsonValue>,
    /// OpenAI compatibility settings.
    pub compat: Option<JsonValue>,
}

/// An image-generation model's configuration, `ProviderImageModelConfig`.
#[derive(Clone, Debug, PartialEq)]
pub struct ProviderImageModelConfig {
    /// The shared members.
    pub base: ProviderModelConfigBase,
    /// What the model produces, `"text"` and `"image"`.
    pub output: Vec<&'static str>,
}

/// A structured classifier model's configuration, `ProviderClassifierModelConfig`.
#[derive(Clone, Debug, PartialEq)]
pub struct ProviderClassifierModelConfig {
    /// The shared members.
    pub base: ProviderModelConfigBase,
    /// The maximum context window, in tokens.
    pub context_window: f64,
}

/// A provider an extension registers by name, `ProviderConfig`.
///
/// The original's five function-valued members - `streamSimple`, `images`, `classifiers`, `refreshModels`
/// and `oauth` - are absent. Each is a *provider implementation* rather than data, and the original
/// already has a second form for exactly that: `registerProvider(provider: Provider)`, which the port
/// reaches as [`crate::core::model_registry::ModelRegistry::register_native_provider`]. Keeping the two
/// apart is the original's own split, so a configuration here is the data-only form that the model
/// registry reads back out of `models.json`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ProviderConfig {
    /// The display name shown in the UI.
    pub name: Option<String>,
    /// The endpoint. Required when the config defines models.
    pub base_url: Option<String>,
    /// A key literal, an `$ENV_VAR`/`${ENV_VAR}` reference, or a leading `!command`.
    pub api_key: Option<String>,
    /// The api type, at provider or model level.
    pub api: Option<String>,
    /// Headers for every request to this provider.
    pub headers: Option<Vec<(String, String)>>,
    /// Whether to add `Authorization: Bearer <key>`, which the registry supplies.
    pub auth_header: bool,
    /// The models to register. Providing them replaces every existing model of this provider.
    pub models: Vec<ProviderModelConfig>,
}

impl ProviderConfig {
    /// The configuration as the registry's wire object.
    ///
    /// Written under the original interface's member names, as `ProviderModelConfig::to_json` is. A member
    /// that is absent stays absent, which is what tells the registry "keep what is there": only `baseUrl`
    /// with no `models` is the original's documented way to repoint an existing provider.
    #[must_use]
    pub fn to_json(&self) -> JsonValue {
        let mut object = JsonObject::new();
        if let Some(name) = &self.name {
            object.insert("name", name.as_str());
        }
        if let Some(base_url) = &self.base_url {
            object.insert("baseUrl", base_url.as_str());
        }
        if let Some(api_key) = &self.api_key {
            object.insert("apiKey", api_key.as_str());
        }
        if let Some(api) = &self.api {
            object.insert("api", api.as_str());
        }
        if let Some(headers) = &self.headers {
            object.insert("headers", headers_json(headers));
        }
        if self.auth_header {
            object.insert("authHeader", true);
        }
        if !self.models.is_empty() {
            object.insert(
                "models",
                JsonValue::Array(
                    self.models
                        .iter()
                        .map(ProviderModelConfig::to_json)
                        .collect(),
                ),
            );
        }
        JsonValue::Object(object)
    }
}

/// A header table as JSON, in declaration order.
fn headers_json(headers: &[(String, String)]) -> JsonValue {
    let mut object = JsonObject::new();
    for (key, value) in headers {
        object.insert(key.as_str(), value.as_str());
    }
    JsonValue::Object(object)
}

/// Removes a tracked event-bus subscription early.
///
/// The original's tracked unsubscribe is a closure. [`Unsubscribe`] is a move-only handle here and cannot
/// be built from a caller's closure, so the runtime keeps the handle in a slot and hands back this: calling
/// it or dropping it removes the subscription, and whichever happens first is the one that counts.
pub struct TrackedSubscription {
    subscriptions: Arc<std::sync::Mutex<Vec<Option<Unsubscribe>>>>,
    slot: usize,
}

impl TrackedSubscription {
    /// Removes the subscription now.
    pub fn call(self) {}

    /// The slot the runtime keeps this subscription in, which a discarded factory release by.
    #[must_use]
    pub fn slot(&self) -> usize {
        self.slot
    }

    /// Removes whatever is still in the slot, if anything.
    fn remove(&self) {
        let mut subscriptions = self
            .subscriptions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(Some(unsubscribe)) = subscriptions.get_mut(self.slot).map(Option::take) {
            unsubscribe.call();
        }
    }
}

impl Drop for TrackedSubscription {
    fn drop(&mut self) {
        self.remove();
    }
}

impl std::fmt::Debug for TrackedSubscription {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("TrackedSubscription")
            .field("slot", &self.slot)
            .finish()
    }
}

/// The state an extension runtime owns, `ExtensionRuntimeState`: what was registered before the runner
/// binds, and what is left to replay.
///
/// The original creates this with throwing stubs for the action methods and has `runner.bindCore()`
/// replace them. The port leaves the actions *absent* until [`Self::bind`] and reports the same message
/// from every method that needs them, so the failure is the type's invariant rather than a promise each
/// stub keeps.
pub struct ExtensionRuntimeState {
    mcp_servers: Arc<McpServerRegistry>,
    flag_values: std::sync::Mutex<Vec<(String, FlagValue)>>,
    pending_provider_registrations: std::sync::Mutex<Vec<PendingProviderRegistration>>,
    pending_native_provider_registrations: std::sync::Mutex<Vec<PendingNativeProviderRegistration>>,
    pending_virtual_model_registrations: std::sync::Mutex<Vec<PendingVirtualModelRegistration>>,
    actions: std::sync::RwLock<Option<Arc<dyn ExtensionActions>>>,
    model_registry: std::sync::RwLock<Option<Arc<ModelRegistry>>>,
    error_reporter: std::sync::RwLock<Option<ErrorReporter>>,
    stale_message: std::sync::Mutex<Option<String>>,
    event_bus_unsubscribers: Arc<std::sync::Mutex<Vec<Option<Unsubscribe>>>>,
}

/// The error every action method reports before the runner binds, `notInitialized`'s message.
pub const RUNTIME_NOT_INITIALIZED: &str =
    "Extension runtime not initialized. Action methods cannot be called during extension loading.";

/// The message `setModel` rejects with before the runner binds, `setModel`'s stub.
///
/// Shorter than [`RUNTIME_NOT_INITIALIZED`] because the original's two stubs differ: every other action method
/// calls `notInitialized()`, and `setModel` rejects with a bare `new Error(...)`. Both are recorded in
/// `coding_agent_extension_loader.json`, so the difference is a decision rather than a transcription slip.
pub const RUNTIME_NOT_INITIALIZED_PROMISE: &str = "Extension runtime not initialized";

/// The message an invalidated context reports, `invalidate`'s default.
pub const STALE_CONTEXT_MESSAGE: &str = "This extension ctx is stale after session replacement or reload. Do not use a captured dpi or command ctx after ctx.newSession(), ctx.fork(), ctx.switchSession(), or ctx.reload(). For newSession, fork, and switchSession, move post-replacement work into withSession and use the ctx passed to withSession. For reload, do not use the old ctx after await ctx.reload().";

impl Default for ExtensionRuntimeState {
    fn default() -> Self {
        Self::new()
    }
}

impl ExtensionRuntimeState {
    /// A runtime with no actions, no queued registrations and an empty flag table.
    #[must_use]
    pub fn new() -> Self {
        Self {
            mcp_servers: Arc::new(McpServerRegistry::new()),
            flag_values: std::sync::Mutex::new(Vec::new()),
            pending_provider_registrations: std::sync::Mutex::new(Vec::new()),
            pending_native_provider_registrations: std::sync::Mutex::new(Vec::new()),
            pending_virtual_model_registrations: std::sync::Mutex::new(Vec::new()),
            actions: std::sync::RwLock::new(None),
            model_registry: std::sync::RwLock::new(None),
            error_reporter: std::sync::RwLock::new(None),
            stale_message: std::sync::Mutex::new(None),
            event_bus_unsubscribers: Arc::new(std::sync::Mutex::new(Vec::new())),
        }
    }

    /// The flag table, in the order flags were declared.
    #[must_use]
    pub fn flag_values(&self) -> Vec<(String, FlagValue)> {
        lock(&self.flag_values).clone()
    }

    /// Sets a flag's value, keeping its position when it already has one.
    pub fn set_flag(&self, name: &str, value: FlagValue) {
        let mut values = lock(&self.flag_values);
        match values.iter_mut().find(|(existing, _)| existing == name) {
            Some((_, slot)) => *slot = value,
            None => values.push((name.to_owned(), value)),
        }
    }

    /// A flag's value, when it has one.
    #[must_use]
    pub fn flag_value(&self, name: &str) -> Option<FlagValue> {
        lock(&self.flag_values)
            .iter()
            .find(|(existing, _)| existing == name)
            .map(|(_, value)| value.clone())
    }

    /// Whether the flag has a value, which is what decides whether a declared default is taken.
    ///
    /// dpi's rule, and the reason two extensions may declare the same flag name: the first declared value
    /// wins, so a later extension's default never overwrites it.
    #[must_use]
    pub fn has_flag(&self, name: &str) -> bool {
        lock(&self.flag_values)
            .iter()
            .any(|(existing, _)| existing == name)
    }

    /// The MCP servers the extensions of this runtime registered.
    #[must_use]
    pub fn mcp_servers(&self) -> &Arc<McpServerRegistry> {
        &self.mcp_servers
    }

    /// The action methods, or the error that says they are not installed yet.
    ///
    /// # Errors
    ///
    /// [`RUNTIME_NOT_INITIALIZED`] before the runner binds, and the staleness message after a reload or a
    /// session replacement invalidated every captured context.
    pub fn actions(&self) -> Result<Arc<dyn ExtensionActions>, String> {
        self.assert_active()?;
        read(&self.actions)
            .clone()
            .ok_or_else(|| RUNTIME_NOT_INITIALIZED.to_owned())
    }

    /// Fails when this runtime has been invalidated, `assertActive`.
    ///
    /// # Errors
    ///
    /// The message [`Self::invalidate`] recorded.
    pub fn assert_active(&self) -> Result<(), String> {
        match lock(&self.stale_message).as_deref() {
            Some(message) => Err(message.to_owned()),
            None => Ok(()),
        }
    }

    /// Marks every captured context stale, `invalidate`, and drops the subscriptions it tracked.
    ///
    /// The first message wins, which is what the original's `if (state.staleMessage) return` does: the
    /// cause of the first staleness is the one a user reads about.
    pub fn invalidate(&self, message: Option<&str>) {
        let mut stale = lock(&self.stale_message);
        if stale.is_some() {
            return;
        }
        *stale = Some(message.unwrap_or(STALE_CONTEXT_MESSAGE).to_owned());
        drop(stale);
        let mut slots = lock(&self.event_bus_unsubscribers);
        for unsubscribe in slots.drain(..).flatten() {
            unsubscribe.call();
        }
    }

    /// Retains an event-bus subscription until this runtime is invalidated, `trackEventBusSubscription`.
    #[must_use]
    pub fn track_event_bus_subscription(&self, unsubscribe: Unsubscribe) -> TrackedSubscription {
        let mut slots = lock(&self.event_bus_unsubscribers);
        slots.push(Some(unsubscribe));
        let slot = slots.len() - 1;
        drop(slots);
        TrackedSubscription {
            subscriptions: Arc::clone(&self.event_bus_unsubscribers),
            slot,
        }
    }

    /// Removes a tracked subscription by its slot, which a discarded factory calls.
    ///
    /// The original pushes the same unsubscribe closure into two places and calls it twice, which the
    /// closure survives because it is idempotent. A [`Unsubscribe`] is move-only here, so the runtime keeps
    /// it and the loading state keeps its slot; this is what that state calls to undo it.
    pub fn release_tracked_subscription(&self, slot: usize) {
        let mut slots = lock(&self.event_bus_unsubscribers);
        if let Some(Some(unsubscribe)) = slots.get_mut(slot).map(Option::take) {
            unsubscribe.call();
        }
    }

    /// Installs the action methods and the model registry `bindCore` supplies.
    pub fn bind(
        &self,
        actions: Arc<dyn ExtensionActions>,
        model_registry: Option<Arc<ModelRegistry>>,
    ) {
        *write(&self.actions) = Some(actions);
        *write(&self.model_registry) = model_registry;
    }

    /// Installs the error reporter, which is where a `dpi.events` handler's failure is reported.
    pub fn set_error_reporter(&self, reporter: ErrorReporter) {
        *write(&self.error_reporter) = Some(reporter);
    }

    /// Reports an error thrown by a `dpi.events` handler, dropping it when nothing can show it yet.
    ///
    /// The original reports it through `console.error` before the runner exists, which draws over the
    /// interactive TUI; the port drops it instead and lets the runner install a reporter.
    pub fn report_error(&self, error: &ExtensionError) {
        let reporter = read(&self.error_reporter).clone();
        if let Some(reporter) = reporter {
            reporter(error);
        }
    }

    /// Registers or queues a provider, by name, `registerProvider`.
    ///
    /// Before [`Self::bind`] the registration is queued, because there is no model registry yet; after it
    /// the registry is called directly, so a command handler's registration takes effect without a
    /// `/reload`. That is the original's behaviour and the reason the queue exists.
    ///
    /// # Errors
    ///
    /// The registry's refusal, once bound.
    pub fn register_provider(
        &self,
        name: &str,
        config: &ProviderConfig,
        extension_path: &str,
    ) -> Result<(), String> {
        match read(&self.model_registry).clone() {
            Some(registry) => registry.register_provider(name, config.to_json()),
            None => {
                lock(&self.pending_provider_registrations).push(PendingProviderRegistration {
                    name: name.to_owned(),
                    config: config.clone(),
                    extension_path: extension_path.to_owned(),
                });
                Ok(())
            }
        }
    }

    /// Registers or queues a finished provider, `registerNativeProvider`.
    ///
    /// # Errors
    ///
    /// The registry's refusal, once bound.
    pub fn register_native_provider(
        &self,
        provider: Provider,
        extension_path: &str,
    ) -> Result<(), String> {
        match read(&self.model_registry).clone() {
            Some(registry) => registry.register_native_provider(provider),
            None => {
                lock(&self.pending_native_provider_registrations).push(
                    PendingNativeProviderRegistration {
                        provider,
                        extension_path: extension_path.to_owned(),
                    },
                );
                Ok(())
            }
        }
    }

    /// Removes a provider registration, `unregisterProvider`.
    pub fn unregister_provider(&self, name: &str) {
        if let Some(registry) = read(&self.model_registry).clone() {
            registry.unregister_provider(name);
            return;
        }
        lock(&self.pending_provider_registrations).retain(|registration| registration.name != name);
        lock(&self.pending_native_provider_registrations)
            .retain(|registration| registration.provider.id != name);
    }

    /// Registers or queues a virtual model, `registerVirtualModel`.
    ///
    /// # Errors
    ///
    /// The registry's refusal, once bound.
    pub fn register_virtual_model(
        &self,
        definition: ExtensionVirtualModel,
        extension_path: &str,
    ) -> Result<(), String> {
        match read(&self.model_registry).clone() {
            Some(registry) => {
                let provider = definition.definition.provider.clone();
                registry.register_virtual_model(&provider, virtual_model_registration(definition))
            }
            None => {
                lock(&self.pending_virtual_model_registrations).push(
                    PendingVirtualModelRegistration {
                        definition,
                        extension_path: extension_path.to_owned(),
                    },
                );
                Ok(())
            }
        }
    }

    /// Removes a virtual model, `unregisterVirtualModel`.
    pub fn unregister_virtual_model(&self, provider: &str, id: &str) {
        if let Some(registry) = read(&self.model_registry).clone() {
            registry.unregister_virtual_model(provider, id);
            return;
        }
        lock(&self.pending_virtual_model_registrations).retain(|registration| {
            registration.definition.definition.provider != provider
                || registration.definition.definition.id != id
        });
    }

    /// Takes the provider registrations queued during loading.
    #[must_use]
    pub fn take_pending_provider_registrations(&self) -> Vec<PendingProviderRegistration> {
        std::mem::take(&mut lock(&self.pending_provider_registrations))
    }

    /// Takes the native provider registrations queued during loading.
    #[must_use]
    pub fn take_pending_native_provider_registrations(
        &self,
    ) -> Vec<PendingNativeProviderRegistration> {
        std::mem::take(&mut lock(&self.pending_native_provider_registrations))
    }

    /// Takes the virtual model registrations queued during loading.
    #[must_use]
    pub fn take_pending_virtual_model_registrations(&self) -> Vec<PendingVirtualModelRegistration> {
        std::mem::take(&mut lock(&self.pending_virtual_model_registrations))
    }
}

impl std::fmt::Debug for ExtensionRuntimeState {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ExtensionRuntimeState")
            .field("flags", &self.flag_values().len())
            .field("actions", &read(&self.actions).is_some())
            .finish_non_exhaustive()
    }
}

/// Reads a lock, treating poisoning as "the value is still there".
fn read<T>(lock: &std::sync::RwLock<T>) -> std::sync::RwLockReadGuard<'_, T> {
    lock.read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Writes a lock, treating poisoning as "the value is still there".
fn write<T>(lock: &std::sync::RwLock<T>) -> std::sync::RwLockWriteGuard<'_, T> {
    lock.write()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Locks a mutex, treating poisoning as "the value is still there".
fn lock<T>(mutex: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

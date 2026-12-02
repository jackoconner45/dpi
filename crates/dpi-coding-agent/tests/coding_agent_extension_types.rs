// The export surface of `core/extensions/types.ts`, reconciled against this crate.
//
// The original module declares 187 distinct exports. This crate does not mirror them one for one - it is a
// Rust extension contract, not a translated TypeScript API - so the port owes a reader a *reconciliation*
// rather than a claim: one row per export, naming the Rust item that carries it, or saying why nothing does.
// `core::extensions::types::TYPE_EXPORTS` is that table.
//
// The expected list is not written here. `tools/suites/coding_agent_extension_contract.mjs` imports the real
// module, reads its declarations, and records `name -> kind`; this test asserts the table has exactly those
// names with exactly those kinds. An export added upstream, dropped, or turned from an interface into a type
// therefore fails, and a name the port invented fails too. The suite also checks its own scan against the
// module's runtime namespace, so the ten functions in the fixture come from the real module rather than from
// a text pattern.
//
// Usage:
//   node tools/gen-golden.mjs coding_agent_extension_contract \
//     crates/dpi-coding-agent/tests/fixtures/coding_agent_extension_contract.json

use std::collections::BTreeMap;
use std::path::Path;

use dpi_coding_agent::core::extensions::types::{
    CompactOptions, ContextUsage, ExportHome, ExportKind, ExtensionActions,
    ExtensionCommandContextActions, ExtensionContextActions, ExtensionFactory, ExtensionFlag,
    ExtensionRuntimeState, ExtensionShortcut, ExtensionVirtualModel, FlagValue, InlineExtension,
    LoadedExtension, ProviderChatModelConfig, ProviderClassifierModelConfig, ProviderConfig,
    ProviderImageModelConfig, ProviderModelConfig, RegisteredTool, TYPE_EXPORTS,
};
use serde_json::Value;

/// The recorded export surface, as `name -> kind`.
fn recorded_exports() -> Option<BTreeMap<String, String>> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/coding_agent_extension_contract.json");
    let text = std::fs::read_to_string(&path).ok()?;
    let value: Value = serde_json::from_str(&text).expect("the fixture is JSON");
    let rows = value["typeExports"]
        .as_array()
        .expect("typeExports is an array");
    assert!(
        !rows.is_empty(),
        "the fixture records no exports, so this test would be vacuous"
    );
    Some(
        rows.iter()
            .map(|row| {
                (
                    row["name"].as_str().expect("a name").to_owned(),
                    row["kind"].as_str().expect("a kind").to_owned(),
                )
            })
            .collect(),
    )
}

/// The kind a row declares, spelled the way the fixture spells it.
fn kind_name(kind: ExportKind) -> &'static str {
    match kind {
        ExportKind::Interface => "interface",
        ExportKind::Type => "type",
        ExportKind::Function => "function",
    }
}

/// Every export the original declares has a row, with the original's kind and nothing invented.
#[test]
fn the_table_reconciles_every_export_of_the_original() {
    let Some(recorded) = recorded_exports() else {
        eprintln!("skipped: the fixture is absent; regenerate it with tools/gen-golden.mjs");
        return;
    };
    let ours: BTreeMap<&str, &str> = TYPE_EXPORTS
        .iter()
        .map(|row| (row.name, kind_name(row.kind)))
        .collect();
    assert_eq!(
        ours.len(),
        TYPE_EXPORTS.len(),
        "two rows share a name, so the table cannot be compared as a map"
    );
    let missing: Vec<&String> = recorded
        .keys()
        .filter(|name| !ours.contains_key(name.as_str()))
        .collect();
    let extra: Vec<&&str> = ours
        .keys()
        .filter(|name| !recorded.contains_key(**name))
        .collect();
    assert!(
        missing.is_empty() && extra.is_empty(),
        "the export table differs from the original: missing {missing:?}, extra {extra:?}"
    );
    for (name, kind) in &recorded {
        assert_eq!(
            ours[name.as_str()],
            kind.as_str(),
            "{name} is declared as {kind} upstream"
        );
    }
}

/// Every row names a home: a ported item, an existing one, or a reason it is absent.
#[test]
fn every_row_has_a_home() {
    for row in TYPE_EXPORTS {
        match row.home {
            ExportHome::Port(path) => {
                assert!(
                    path.starts_with("core::extensions::types::"),
                    "{} is ported and must name its item in this module, not {path}",
                    row.name
                );
            }
            ExportHome::Reference(path) => {
                assert!(
                    path.contains("::"),
                    "{} must name the item that carries it, not {path}",
                    row.name
                );
            }
            ExportHome::Excluded(reason) => {
                assert!(
                    reason.len() > 20,
                    "{} is excluded without a reason a reader can act on: {reason}",
                    row.name
                );
            }
        }
    }
}

/// The items the table calls ported exist under those names.
///
/// A rename cannot break the string in a row, so the ported rows are named here as real items: changing one
/// of them fails to compile rather than leaving a row pointing at nothing.
#[test]
fn the_ported_items_exist_under_the_names_the_table_gives() {
    /// One row's terminal name, which is the item a reader looks up.
    fn terminal(path: &'static str) -> &'static str {
        path.rsplit("::").next().unwrap_or(path)
    }

    let ported: Vec<&str> = TYPE_EXPORTS
        .iter()
        .filter_map(|row| match row.home {
            ExportHome::Port(path) => Some(terminal(path)),
            _ => None,
        })
        .collect();

    // The items, referenced so a rename is a compile error. `ContextUsage` and `CompactOptions` are values;
    // the rest are types, named through a trait-object-free `size_of` so nothing is constructed.
    let _ = ContextUsage {
        tokens: None,
        context_window: 0.0,
        percent: None,
    };
    let _ = CompactOptions::default();
    let _ = std::mem::size_of::<ExtensionFlag>();
    let _ = std::mem::size_of::<ExtensionShortcut>();
    let _ = std::mem::size_of::<RegisteredTool>();
    let _ = std::mem::size_of::<LoadedExtension>();
    let _ = std::mem::size_of::<ExtensionRuntimeState>();
    let _ = std::mem::size_of::<ProviderConfig>();
    let _ = std::mem::size_of::<ProviderChatModelConfig>();
    let _ = std::mem::size_of::<ProviderImageModelConfig>();
    let _ = std::mem::size_of::<ProviderClassifierModelConfig>();
    let _ = std::mem::size_of::<ProviderModelConfig>();
    let _ = std::mem::size_of::<ExtensionVirtualModel>();
    let _ = std::mem::size_of::<InlineExtension>();
    let _ = std::mem::size_of::<FlagValue>();
    let _ = std::mem::size_of::<dpi_coding_agent::core::extensions::types::LoadExtensionsResult>();
    let _ = std::mem::size_of::<dpi_coding_agent::core::extensions::types::ExtensionLoadError>();
    let _ = std::mem::size_of::<dpi_coding_agent::core::extensions::types::ExtensionLoadWarning>();
    let _ = std::mem::size_of::<
        dpi_coding_agent::core::extensions::types::PendingProviderRegistration,
    >();
    let _ = std::mem::size_of::<
        dpi_coding_agent::core::extensions::types::PendingVirtualModelRegistration,
    >();
    let _ = std::mem::size_of::<
        dpi_coding_agent::core::extensions::types::PendingNativeProviderRegistration,
    >();
    let _ =
        std::mem::size_of::<dpi_coding_agent::core::extensions::types::ProviderModelConfigBase>();
    let _ = std::mem::size_of::<dpi_coding_agent::core::extensions::types::OutgoingMessage>();
    let _ = std::mem::size_of::<dpi_coding_agent::core::extensions::types::SendMessageOptions>();
    let _ =
        std::mem::size_of::<dpi_coding_agent::core::extensions::types::SendUserMessageOptions>();
    let _ = std::mem::size_of::<dpi_coding_agent::core::extensions::types::NewSessionOptions>();
    let _ = std::mem::size_of::<dpi_coding_agent::core::extensions::types::ForkOptions>();
    let _ = std::mem::size_of::<dpi_coding_agent::core::extensions::types::NavigateTreeOptions>();
    let _ = std::mem::size_of::<dpi_coding_agent::core::extensions::types::SwitchSessionOptions>();
    let _ = std::mem::size_of::<dpi_coding_agent::core::extensions::types::SessionReplacement>();
    let _ = std::mem::size_of::<dpi_coding_agent::core::extensions::types::TrackedSubscription>();

    /// The three action bundles and the factory's type are traits and aliases rather than structs.
    fn _the_bundles_are_traits(
        _actions: &dyn ExtensionActions,
        _context: &dyn ExtensionContextActions,
        _command: &dyn ExtensionCommandContextActions,
    ) {
    }
    fn _a_factory_is_a_function(factory: &ExtensionFactory) -> bool {
        std::sync::Arc::strong_count(factory) > 0
    }

    // The rows this file is the home of. The support types above are this crate's own vocabulary - a
    // `FlagValue`, a `ForkOptions` - and the original has no export for them, so they get no row.
    let expected = [
        "ContextUsage",
        "CompactOptions",
        "ExtensionFlag",
        "ExtensionShortcut",
        "RegisteredTool",
        "LoadedExtension",
        "ExtensionRuntimeState",
        "ProviderConfig",
        "ProviderChatModelConfig",
        "ProviderImageModelConfig",
        "ProviderClassifierModelConfig",
        "ProviderModelConfig",
        "ExtensionVirtualModel",
        "InlineExtension",
        "LoadExtensionsResult",
        "ExtensionFactory",
        "ExtensionActions",
        "ExtensionContextActions",
        "ExtensionCommandContextActions",
    ];
    let mut sorted = ported.clone();
    sorted.sort_unstable();
    let mut expected_sorted = expected.to_vec();
    expected_sorted.sort_unstable();
    assert_eq!(
        sorted, expected_sorted,
        "the ported rows and this list must agree, or one of them is stale"
    );
}

/// The UI half is excluded because it is the TUI's, not because it was overlooked.
#[test]
fn the_ui_half_is_excluded_with_the_tui() {
    for name in [
        "ExtensionUIContext",
        "ExtensionUIDialogOptions",
        "ExtensionWidgetOptions",
        "WidgetPlacement",
        "WorkingIndicatorOptions",
        "TerminalInputHandler",
        "KeybindingHints",
        "AutocompleteProviderFactory",
        "EditorFactory",
    ] {
        let row = TYPE_EXPORTS
            .iter()
            .find(|row| row.name == name)
            .unwrap_or_else(|| panic!("{name} has no row"));
        match row.home {
            ExportHome::Excluded(reason) => assert!(
                reason.contains("dpi-tui") || reason.contains("TUI"),
                "{name} is excluded for a reason that does not name the TUI: {reason}"
            ),
            other => panic!("{name} must be Excluded, not {other:?}"),
        }
    }
}

/// The functions of the original are type guards and `defineTool`; each is a tagged-enum match here.
#[test]
fn the_type_guards_are_tagged_enum_matches() {
    let Some(recorded) = recorded_exports() else {
        eprintln!("skipped: the fixture is absent; regenerate it with tools/gen-golden.mjs");
        return;
    };
    let functions: Vec<&String> = recorded
        .iter()
        .filter(|(_, kind)| kind.as_str() == "function")
        .map(|(name, _)| name)
        .collect();
    assert_eq!(
        functions.len(),
        10,
        "the original declares ten functions, so the set below is stale"
    );
    for name in functions {
        let row = TYPE_EXPORTS
            .iter()
            .find(|row| row.name == name)
            .unwrap_or_else(|| panic!("{name} has no row"));
        assert_eq!(row.kind, ExportKind::Function, "{name} is a function");
        match row.home {
            ExportHome::Reference(path) => assert!(
                path.contains("ExtensionEvent") || path.contains("ToolDefinition"),
                "{name} must name the item that carries it, not {path}"
            ),
            other => panic!("{name} must be a Reference, not {other:?}"),
        }
    }
}

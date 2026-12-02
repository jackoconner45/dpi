// The interactive mode's render components.
//
// `modes/interactive/components/` in the original is 46 files. They are ported in dependency order:
// the leaves that need only `dpi-tui` and the theme first, then the message and tool renderers, then the
// selectors, then the ones that read a session.

pub mod armin;
pub mod assistant_message;
pub mod auth_menu;
pub mod auth_url;
pub mod bash_execution;
pub mod bordered_loader;
pub mod branch_summary_message;
pub mod compaction_summary_message;
pub mod config_selector;
pub mod countdown_timer;
pub mod custom_editor;
pub mod custom_entry;
pub mod custom_message;
pub mod diff;
pub mod dpi_logo;
pub mod earendil_announcement;
pub mod easter_egg_3d;
#[path = "easter_egg_3d.lazy.rs"]
pub mod easter_egg_3d_lazy;
pub mod extension_editor;
pub mod extension_editor_slot;
pub mod extension_footer;
pub mod extension_header;
pub mod extension_input;
pub mod extension_selector;
pub mod extension_widget;
pub mod first_time_setup;
pub mod footer;
pub mod keybinding_hints;
pub mod leaves;
pub mod login_dialog;
pub mod managed_tool_status;
pub mod markdown_transform;
pub mod mcp_manager;
pub mod mermaid;
pub mod model_selector;
pub mod oauth_selector;
pub mod provider_brand;
pub mod radius_login_selector;
pub mod scoped_models_menu;
pub mod scoped_models_selector;
pub mod session_menu;
pub mod session_selector;
pub mod session_selector_search;
pub mod settings_menu;
pub mod settings_selector;
pub mod settings_submenu;
pub mod show_images_selector;
pub mod skill_invocation_message;
pub mod status_indicator;
pub mod theme_selector;
pub mod thinking_selector;
pub mod tool_execution;
pub mod tree_selector;
pub mod trust_selector;
pub mod user_message;
pub mod user_message_selector;
pub mod visual_truncate;

// `modes/interactive/`: the TUI mode.
//
// `components/` mirrors the original's 46 render files; `theme/` is the token table and the theme
// documents every component renders through.

mod app_resources;
pub mod bash_mode;
pub mod bug_report;
pub mod chat_viewport;
pub mod commands;
pub mod components;
pub mod extension_ui;
pub mod external_editor;
pub mod header;
pub mod image_attachment;
pub mod model_catalog_refresh;
pub mod model_search;
pub mod program_resume_reporter;
pub mod program_status_reporter;
pub mod session_share;
mod session_start;
pub mod startup_notices;
pub mod tmux_keyboard;
pub mod tui_renderer;

pub mod theme {
    // `theme/theme.rs` mirrors `modes/interactive/theme/theme.ts`, so the module names its own
    // parent - the original's path, kept so the mapping in `tests/excluded.rs` stays one-to-one.
    pub mod system_theme;
    #[allow(clippy::module_inception)]
    pub mod theme;
    pub mod theme_controller;
    pub mod theme_schema;
    pub mod theme_tokens;
}

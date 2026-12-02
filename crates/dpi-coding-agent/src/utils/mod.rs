// `utils/`: the leaf helpers the rest of the package calls.
//
// Everything here is a pure transform or a trait over a host capability - a subprocess, a watcher, a
// clock - so it can be verified without a session.

pub mod changelog;
pub mod clipboard;
pub mod clipboard_command;
pub mod clipboard_image;
pub mod debug_log;
pub mod dpi_user_agent;
pub mod exif_orientation;
pub mod flush_stdout;
pub mod frontmatter;
pub mod fs_watch;
pub mod git;
pub mod highlight_assets;
pub mod highlight_engine;
pub mod html;
pub mod image_convert;
pub mod image_process;
pub mod image_resize;
pub mod image_resize_core;
pub mod image_resize_worker;
pub mod management_http;
pub mod npm_semver;
pub mod open_browser;
pub mod paths;
pub mod photon;
pub mod syntax_highlight;
pub mod terminal_question;
pub mod tool_result_images;
pub mod tools_manager;
pub mod version_check;
pub mod web_url;
pub mod windows_self_update;
pub mod wsl;
pub mod yaml;
pub mod zip;

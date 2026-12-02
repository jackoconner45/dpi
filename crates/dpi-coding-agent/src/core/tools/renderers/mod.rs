// One renderer module per tool, matching `core/tools/renderers/`.
//
// A renderer is what the interactive mode draws for a call and its result. Each is a separate module
// because the original makes it one, and because `tool-execution` resolves them by tool name.

pub mod bash;
pub mod edit;
pub mod find;
pub mod grep;
pub mod index;
pub mod ls;
pub mod read;
pub mod write;

pub use bash::{
    BASH_PREVIEW_LINES, BASH_UPDATE_THROTTLE_MS, ShellRenderers, create_shell_renderers,
};
pub use edit::{EditRenderState, EditRenderers};
pub use find::FindRenderers;
pub use grep::{GREP_PREVIEW_LINES, GrepRenderers};
pub use index::{RenderEnv, text_lines};
pub use ls::{LS_PREVIEW_LINES, LsRenderers};
pub use read::{ReadRenderState, ReadRenderers};
pub use write::{WRITE_PREVIEW_LINES, WriteRenderers};

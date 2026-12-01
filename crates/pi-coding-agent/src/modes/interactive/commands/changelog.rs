// `/changelog`: every version's notes, newest first, `handleChangelogCommand`.
//
// The body is markdown: the original renders it with the theme's markdown renderer inside a bordered
// banner titled "What's New", and leaves the entries' repository-relative links pointing at each
// version's tag.

use crate::utils::changelog::{normalize_changelog_links, parse_changelog};

use super::context::{CommandSink, Dispatch, Frame};

/// The title the original gives the block.
pub const TITLE: &str = "What's New";

/// The body shown when the changelog has no entries.
pub const EMPTY: &str = "No changelog entries found.";

/// Runs `/changelog`.
pub fn handle(sink: &dyn CommandSink) -> Dispatch {
    sink.section(TITLE, &markdown(), Frame::Bordered);
    Dispatch::Done
}

/// The block's body: every entry, newest first, or [`EMPTY`].
#[must_use]
pub fn markdown() -> String {
    let entries = crate::utils::changelog::changelog_path()
        .map(|path| parse_changelog(&path))
        .unwrap_or_default();
    if entries.is_empty() {
        return EMPTY.to_owned();
    }
    let mut entries = entries;
    entries.reverse();
    entries
        .iter()
        .map(|entry| normalize_changelog_links(&entry.content, &entry.version()))
        .collect::<Vec<_>>()
        .join("\n\n")
}

// Terminal image support, ported from packages/tui/src/terminal-image.ts.
//
// Scope note: this is the part of the module the renderer needs to decide what a line draws and to
// erase images it placed. Terminal capability *detection* (`getCapabilities` probing TERM,
// TERM_PROGRAM, DA1 replies) and image *encoding* (encodeKitty/encodeITerm2, chunking, base64) are
// not ported yet; `capabilities()` therefore reports no image support until a caller sets it, which
// matches a terminal that never answered the capability queries. Everything below is the behaviour
// the renderers depend on and carries no such gap.

use crate::width::visible_width;
use std::cell::RefCell;
use std::collections::HashMap;

/// The image protocol a terminal speaks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageProtocol {
    Kitty,
    Iterm2,
}

/// What the terminal can display, mirroring `TerminalCapabilities`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TerminalCapabilities {
    /// Enabled image protocol, if any.
    pub images: Option<ImageProtocol>,
    pub true_color: bool,
    pub hyperlinks: bool,
}

/// Cell size in pixels, used only to lay out images.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CellSize {
    pub width_px: usize,
    pub height_px: usize,
}

thread_local! {
    /// Capabilities of the attached terminal. Process-wide in the original, and per-thread here so a
    /// test can drive both paths without sharing state.
    static CAPABILITIES: RefCell<TerminalCapabilities> = RefCell::new(TerminalCapabilities::default());
    static CELL_SIZE: RefCell<CellSize> = RefCell::new(CellSize::default());
    static KITTY_IMAGES: RefCell<KittyImageRegistry> = RefCell::new(KittyImageRegistry::default());
}

/// The current capabilities.
pub fn capabilities() -> TerminalCapabilities {
    CAPABILITIES.with(|capabilities| *capabilities.borrow())
}

/// Override the capabilities, as a test or a terminal handshake does.
pub fn set_capabilities(capabilities: TerminalCapabilities) {
    CAPABILITIES.with(|current| *current.borrow_mut() = capabilities);
}

/// The last reported cell size.
pub fn cell_size() -> CellSize {
    CELL_SIZE.with(|size| *size.borrow())
}

/// Record a cell size reported by the terminal.
pub fn set_cell_dimensions(size: CellSize) {
    CELL_SIZE.with(|current| *current.borrow_mut() = size);
}

/// Metadata registered when an image is encoded, keyed by image id.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KittyImageMetadata {
    pub image_id: u64,
    pub columns: usize,
    pub rows: usize,
    pub width_px: usize,
    pub height_px: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RegisteredKittyImage {
    metadata: KittyImageMetadata,
    transmission_generation: u64,
}

#[derive(Default)]
struct KittyImageRegistry {
    entries: HashMap<u64, RegisteredKittyImage>,
    generation: u64,
    /// Tallest registered image, which bounds backward searches for image lines above a viewport.
    max_rows: usize,
}

/// Kitty sequence prefix; an image line is any line containing one.
const KITTY_PREFIX: &str = "\x1b_G";
const ITERM2_PREFIX: &str = "\x1b]1337;File=";

/// Whether a line draws an image rather than text.
pub fn is_image_line(line: &str) -> bool {
    line.contains(KITTY_PREFIX) || line.contains(ITERM2_PREFIX)
}

/// Register an image's geometry, as encoding it does.
pub fn register_kitty_image_metadata(metadata: KittyImageMetadata) {
    KITTY_IMAGES.with(|registry| {
        let mut registry = registry.borrow_mut();
        registry.generation += 1;
        registry.max_rows = registry.max_rows.max(metadata.rows);
        let generation = registry.generation;
        registry.entries.insert(
            metadata.image_id,
            RegisteredKittyImage {
                metadata,
                transmission_generation: generation,
            },
        );
        // Bound the registry the way the original does, oldest first.
        if registry.entries.len() > 1000 {
            if let Some(oldest) = registry
                .entries
                .iter()
                .min_by_key(|(_, image)| image.transmission_generation)
                .map(|(id, _)| *id)
            {
                registry.entries.remove(&oldest);
            }
        }
    });
}

/// The geometry registered for an image id.
pub fn kitty_image_metadata(image_id: u64) -> Option<KittyImageMetadata> {
    KITTY_IMAGES.with(|registry| {
        registry
            .borrow()
            .entries
            .get(&image_id)
            .map(|image| image.metadata)
    })
}

/// Row height of the tallest image registered so far.
pub fn get_max_kitty_image_rows() -> usize {
    KITTY_IMAGES.with(|registry| registry.borrow().max_rows)
}

/// Delete one Kitty image, freeing its data.
pub fn delete_kitty_image(image_id: u64) -> String {
    format!("\x1b_Ga=d,d=I,i={image_id},q=2\x1b\\")
}

/// Delete every visible Kitty image, freeing the data too.
pub fn delete_all_kitty_images() -> String {
    "\x1b_Ga=d,d=A,q=2\x1b\\".to_string()
}

/// Delete every visible Kitty placement, keeping the uploaded data.
pub fn delete_all_kitty_placements() -> String {
    "\x1b_Ga=d,d=a,q=2\x1b\\".to_string()
}

/// The control string of the first Kitty sequence on a line: everything between `\x1b_G` and `;`.
fn kitty_controls(line: &str) -> Option<&str> {
    let start = line.find(KITTY_PREFIX)? + KITTY_PREFIX.len();
    let rest = &line[start..];
    let end = rest.find(';')?;
    Some(&rest[..end])
}

/// Read an integer control value, matching `(?:^|,)KEY=(\d+)(?:,|$)`.
fn kitty_control_value(controls: &str, key: char) -> Option<u64> {
    for part in controls.split(',') {
        let mut pair = part.splitn(2, '=');
        let name = pair.next()?;
        let Some(value) = pair.next() else {
            continue;
        };
        if name.len() != 1 || !name.starts_with(key) {
            continue;
        }
        if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
            continue;
        }
        return value.parse().ok();
    }
    None
}

fn registered_metadata_from_controls(controls: &str) -> Option<KittyImageMetadata> {
    let image_id = kitty_control_value(controls, 'i')?;
    kitty_image_metadata(image_id)
}

/// Explicit `r` control value, i.e. the declared row count of a placement.
fn explicit_kitty_image_rows(controls: &str) -> Option<usize> {
    let rows = kitty_control_value(controls, 'r')?;
    usize::try_from(rows).ok().filter(|rows| *rows > 0)
}

/// Rows covered by the image placement on a line, without scanning its payload.
pub fn get_kitty_image_placement_rows(line: &str) -> Option<usize> {
    let controls = kitty_controls(line)?;
    if let Some(rows) = explicit_kitty_image_rows(controls) {
        return Some(rows);
    }
    registered_metadata_from_controls(controls).map(|metadata| metadata.rows)
}

/// Cells an image line draws over. Rows are relative to the line; columns are absolute, with
/// `end_col` exclusive and `None` when the image width cannot be read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImageLineExtent {
    pub first_row: isize,
    pub last_row: isize,
    pub start_col: usize,
    pub end_col: Option<usize>,
}

/// The cells an image line covers.
///
/// Kitty places the image at the line and extends it downward; iTerm2 lines move the cursor up
/// before drawing, so the image ends at the line.
pub fn get_image_line_extent(line: &str) -> Option<ImageLineExtent> {
    if let Some(kitty_start) = line.find(KITTY_PREFIX) {
        let controls = kitty_controls(line).unwrap_or("");
        let columns = match kitty_control_value(controls, 'c') {
            Some(columns) => usize::try_from(columns).ok(),
            None => registered_metadata_from_controls(controls).map(|metadata| metadata.columns),
        };
        let start_col = visible_width(&line[..kitty_start]);
        let rows = get_kitty_image_placement_rows(line).unwrap_or(1);
        return Some(ImageLineExtent {
            first_row: 0,
            last_row: rows as isize - 1,
            start_col,
            end_col: columns.map(|columns| start_col + columns),
        });
    }

    let iterm2_start = line.find(ITERM2_PREFIX)?;
    let before = &line[..iterm2_start];
    // Only a plain cell count is a known width; `auto`, pixel and percent widths depend on the image.
    let width = line[iterm2_start..]
        .find("width=")
        .and_then(|at| {
            let value = &line[iterm2_start + at + "width=".len()..];
            let digits: String = value.chars().take_while(char::is_ascii_digit).collect();
            let rest = &value[digits.len()..];
            let terminated = rest.starts_with(';') || rest.starts_with(':');
            (terminated && !digits.is_empty()).then_some(digits)
        })
        .and_then(|digits| digits.parse::<usize>().ok());
    // `visible_width` counts the cursor-up sequence as text, so measure only what precedes it.
    let (move_up, measured) = match strip_trailing_cursor_up(before) {
        Some((lines, rest)) => (Some(lines), rest),
        None => (None, before),
    };
    Some(ImageLineExtent {
        first_row: move_up.map_or(0, |lines| -(lines as isize)),
        last_row: 0,
        start_col: visible_width(measured),
        end_col: width.map(|width| visible_width(measured) + width),
    })
}

/// Split a trailing `\x1b[{n}A` off `line`, returning the count and the text before it.
fn strip_trailing_cursor_up(line: &str) -> Option<(usize, &str)> {
    let bytes = line.as_bytes();
    if !line.ends_with('A') {
        return None;
    }
    let body = &line[..line.len() - 1];
    let digits_start = body.rfind('\x1b')?;
    if body[digits_start..] == *"\x1b[" {
        return None;
    }
    let digits = &body[digits_start + 2..];
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let _ = bytes;
    Some((digits.parse().ok()?, &line[..digits_start]))
}

/// Remove Kitty and iTerm2 image sequences, including iTerm2's cursor-up prefix, keeping the text.
pub fn strip_image_sequences(line: &str) -> String {
    let without_kitty = strip_kitty_sequences(line);
    strip_iterm2_sequences(&without_kitty)
}

/// Remove every `\x1b_G ... \x1b\\` sequence.
fn strip_kitty_sequences(line: &str) -> String {
    let mut result = String::with_capacity(line.len());
    let mut rest = line;
    while let Some(start) = rest.find(KITTY_PREFIX) {
        result.push_str(&rest[..start]);
        let after_start = &rest[start + KITTY_PREFIX.len()..];
        match after_start.find("\x1b\\") {
            Some(end) => rest = &after_start[end + 2..],
            None => {
                // An unterminated sequence swallows the rest, as the original's greedy match does.
                return result;
            }
        }
    }
    result.push_str(rest);
    result
}

/// Remove every iTerm2 file sequence together with an optional cursor-up prefix.
fn strip_iterm2_sequences(line: &str) -> String {
    let mut result = String::with_capacity(line.len());
    let mut rest = line;
    while let Some(start) = rest.find(ITERM2_PREFIX) {
        // Step back over a `\x1b[{n}A` that directly precedes the sequence.
        let mut prefix_start = start;
        if let Some((_, before)) = strip_trailing_cursor_up(&rest[..start]) {
            prefix_start = before.len();
        }
        result.push_str(&rest[..prefix_start]);
        let after_start = &rest[start + ITERM2_PREFIX.len()..];
        match after_start.find('\x07') {
            Some(end) => rest = &after_start[end + 1..],
            None => return result,
        }
    }
    result.push_str(rest);
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn image_lines_are_detected_anywhere_on_the_line() {
        assert!(is_image_line("\x1b_Ga=T;data\x1b\\"));
        assert!(is_image_line("text\x1b_Ga=T;data\x1b\\"));
        assert!(!is_image_line("plain text"));
    }

    #[test]
    fn placement_rows_prefer_the_explicit_control() {
        assert_eq!(
            get_kitty_image_placement_rows("\x1b_Ga=T,r=3;i=1\x1b\\"),
            Some(3)
        );
        assert_eq!(get_kitty_image_placement_rows("no image"), None);
    }

    #[test]
    fn registered_metadata_supplies_missing_geometry() {
        register_kitty_image_metadata(KittyImageMetadata {
            image_id: 7,
            columns: 4,
            rows: 2,
            width_px: 32,
            height_px: 16,
        });
        assert_eq!(
            get_kitty_image_placement_rows("\x1b_Ga=T,i=7;p\x1b\\"),
            Some(2)
        );
        assert_eq!(kitty_image_metadata(7).map(|m| m.columns), Some(4));
        assert!(get_max_kitty_image_rows() >= 2);
    }

    #[test]
    fn extent_starts_where_the_text_before_the_image_ends() {
        let extent = get_image_line_extent("ab\x1b_Ga=T,c=5,i=99;\x1b\\").expect("extent");
        assert_eq!(extent.start_col, 2);
        assert_eq!(extent.end_col, Some(7));
        assert_eq!((extent.first_row, extent.last_row), (0, 0));
    }

    #[test]
    fn stripping_keeps_the_text() {
        assert_eq!(
            strip_image_sequences("a\x1b_Ga=T;i\x1b\\b"),
            "a".to_string() + "b"
        );
        assert_eq!(
            strip_image_sequences("\x1b[2A\x1b]1337;File=inline=1:x\x07text"),
            "text"
        );
    }

    #[test]
    fn deletion_sequences_match_the_original() {
        assert_eq!(delete_kitty_image(9), "\x1b_Ga=d,d=I,i=9,q=2\x1b\\");
        assert_eq!(delete_all_kitty_images(), "\x1b_Ga=d,d=A,q=2\x1b\\");
        assert_eq!(delete_all_kitty_placements(), "\x1b_Ga=d,d=a,q=2\x1b\\");
    }
}

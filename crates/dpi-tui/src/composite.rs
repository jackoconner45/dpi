// Compositing one rendered line onto another at a fixed column.
//
// Ported from `compositeTuiLine` in tui.ts. Every container that positions children side by side
// (HStack, the layout painter) ends up here, so the padding and reset rules are shared rather than
// reimplemented per container: the segment reset between the base, the overlay and the tail is what
// keeps a child's styling from bleeding into its neighbours.

use crate::transform::{extract_segments, slice_by_column, slice_with_width};
use crate::width::visible_width;

/// Written between composited segments: reset SGR and close any hyperlink.
///
/// A child that ends a line inside a style or an open link would otherwise leak it into the padding
/// that follows, so the reset is unconditional.
pub const SEGMENT_RESET: &str = "\x1b[0m\x1b]8;;\x07";

/// Composite overlay content into a base line at a fixed column.
///
/// The result is exactly `total_width` cells whenever the inputs allow it; when the pieces add up
/// wider than that (a wide character straddling the overlay edge), the result is sliced so the
/// caller never receives an over-wide line.
pub fn composite_line(
    base_line: &str,
    overlay_line: &str,
    start_col: usize,
    overlay_width: usize,
    total_width: usize,
) -> String {
    let after_start = start_col + overlay_width;
    let base = extract_segments(
        base_line,
        start_col,
        after_start,
        total_width.saturating_sub(after_start),
        true,
    );
    let overlay = slice_with_width(overlay_line, 0, overlay_width, true);

    let before_pad = start_col.saturating_sub(base.before_width);
    let overlay_pad = overlay_width.saturating_sub(overlay.width);
    // A wide character can push a segment past its nominal width; the wider of the two wins so the
    // tail padding does not shift left.
    let actual_before_width = start_col.max(base.before_width);
    let actual_overlay_width = overlay_width.max(overlay.width);
    let after_target = total_width.saturating_sub(actual_before_width + actual_overlay_width);
    let after_pad = after_target.saturating_sub(base.after_width);

    let result = format!(
        "{}{}{}{}{}{}{}{}",
        base.before,
        " ".repeat(before_pad),
        SEGMENT_RESET,
        overlay.text,
        " ".repeat(overlay_pad),
        SEGMENT_RESET,
        base.after,
        " ".repeat(after_pad),
    );

    if visible_width(&result) <= total_width {
        result
    } else {
        slice_by_column(&result, 0, total_width, true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overlay_replaces_the_middle_and_pads_both_sides() {
        let result = composite_line("aaaaaaaaaa", "bbb", 3, 3, 10);
        assert_eq!(visible_width(&result), 10);
        assert!(result.contains("aaa"));
        assert!(result.contains("bbb"));
    }

    #[test]
    fn result_is_exactly_total_width_for_plain_inputs() {
        for start in 0..6 {
            for width in 1..5 {
                let result = composite_line("abcdefghij", "xyz", start, width, 10);
                assert_eq!(
                    visible_width(&result),
                    10,
                    "start {start} width {width} produced {result:?}"
                );
            }
        }
    }

    #[test]
    fn empty_base_becomes_padding() {
        let result = composite_line("", "hi", 2, 2, 6);
        assert_eq!(visible_width(&result), 6);
    }

    #[test]
    fn wide_overlay_is_sliced_to_the_total_width() {
        let result = composite_line("", "日本語のテキスト", 0, 8, 4);
        assert!(visible_width(&result) <= 4, "got {result:?}");
    }

    #[test]
    fn styles_do_not_bleed_across_segments() {
        let result = composite_line("base", "\x1b[31mred\x1b[0m", 0, 3, 10);
        // Each segment ends with a reset, so the tail is not still red.
        assert!(result.contains(SEGMENT_RESET));
    }
}

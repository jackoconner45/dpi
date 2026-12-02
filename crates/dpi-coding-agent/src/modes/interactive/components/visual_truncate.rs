// Truncating text to a number of *visual* lines, accounting for wrapping.
//
// `visual-truncate.ts` is 98 lines. The distinction it exists for: a tool result's line count is not the
// number of rows it occupies. One minified JSON line can wrap across the whole screen, so limiting
// logical lines would leave a preview taller than the space allowed. Limiting *visual* lines - the rows
// after wrapping at the current width - is what keeps a collapsed result collapsed.
//
// `VisualLinePreview` caches per width, because it renders on every frame for every result in the
// transcript, and re-wrapping the whole result per frame is exactly the cost that cache avoids.

use std::cell::RefCell;

use dpi_tui::component::Component;
use dpi_tui::components::basic::Text;
use dpi_tui::transform::truncate_to_width;

/// Which visual lines to keep when truncating.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Keep {
    /// The first lines, so the beginning of the output is visible.
    Start,
    /// The last lines, so the end of the output is visible - which is where an error usually is.
    End,
}

/// The result of a truncation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VisualTruncateResult {
    /// The lines to display.
    pub visual_lines: Vec<String>,
    /// How many visual lines were dropped.
    pub skipped_count: usize,
}

/// Truncates `text` to `max_visual_lines` rows at `width`, counting wrapped rows.
///
/// `padding_x` is the horizontal padding the caller will surround the text with: 0 when it goes into a box
/// that pads itself, 1 when it goes into a plain container. Getting this wrong mis-counts every wrapped
/// row, which is why it is an explicit argument.
#[must_use]
pub fn truncate_to_visual_lines(
    text: &str,
    max_visual_lines: usize,
    width: usize,
    padding_x: usize,
    keep: Keep,
) -> VisualTruncateResult {
    if text.is_empty() {
        return VisualTruncateResult {
            visual_lines: Vec::new(),
            skipped_count: 0,
        };
    }
    // A temporary `Text` is how the original measures: rendering at the width gives the wrapped rows, and
    // reusing the component means the wrapping rules are the same ones the real render will use.
    // No styler: this measures wrapping, and a colour would not change the row count.
    let visual: Vec<String> = Text::new(text, padding_x, 0, None).render(width);
    if visual.len() <= max_visual_lines {
        return VisualTruncateResult {
            visual_lines: visual,
            skipped_count: 0,
        };
    }
    let skipped_count = visual.len() - max_visual_lines;
    let visual_lines = match keep {
        Keep::Start => visual.into_iter().take(max_visual_lines).collect(),
        Keep::End => visual.into_iter().skip(skipped_count).collect(),
    };
    VisualTruncateResult {
        visual_lines,
        skipped_count,
    }
}

/// A preview of styled, possibly multi-line text, limited to a number of visual lines.
pub struct VisualLinePreview {
    text: String,
    max_visual_lines: usize,
    keep: Keep,
    /// Builds the hint line for a number of hidden rows.
    format_hint: Box<dyn Fn(usize) -> String>,
    cache: RefCell<Option<(usize, Vec<String>)>>,
}

impl VisualLinePreview {
    /// A preview of `text`, keeping `keep` lines and asking `format_hint` for the "N more lines" line.
    #[must_use]
    pub fn new(
        text: impl Into<String>,
        max_visual_lines: usize,
        keep: Keep,
        format_hint: impl Fn(usize) -> String + 'static,
    ) -> Self {
        Self {
            text: text.into(),
            max_visual_lines,
            keep,
            format_hint: Box::new(format_hint),
            cache: RefCell::new(None),
        }
    }

    /// Replaces the text, which drops the cache because the lines no longer match it.
    pub fn set_text(&mut self, text: impl Into<String>) {
        self.text = text.into();
        *self.cache.borrow_mut() = None;
    }
}

impl Component for VisualLinePreview {
    fn render(&self, width: usize) -> Vec<String> {
        let mut cache = self.cache.borrow_mut();
        if let Some((cached_width, lines)) = cache.as_ref() {
            if *cached_width == width {
                return lines.clone();
            }
        }
        let preview =
            truncate_to_visual_lines(&self.text, self.max_visual_lines, width, 0, self.keep);
        let lines = if preview.skipped_count > 0 {
            let hint = truncate_to_width(
                &(self.format_hint)(preview.skipped_count),
                width,
                "...",
                false,
            );
            // The hint sits where the hidden lines were: above the kept tail, below the kept head.
            match self.keep {
                Keep::Start => {
                    let mut lines = preview.visual_lines;
                    lines.push(hint);
                    lines
                }
                Keep::End => {
                    let mut lines = vec![hint];
                    lines.extend(preview.visual_lines);
                    lines
                }
            }
        } else {
            preview.visual_lines
        };
        *cache = Some((width, lines.clone()));
        lines
    }

    fn invalidate(&mut self) {
        *self.cache.borrow_mut() = None;
    }

    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `Text` pads every line to the full width, which is faithful to the original; assertions about
    /// *content* trim that padding rather than pretending it is not there.
    fn trimmed(lines: &[String]) -> Vec<&str> {
        lines.iter().map(|line| line.trim_end()).collect()
    }

    #[test]
    fn text_that_fits_is_returned_whole() {
        let result = truncate_to_visual_lines("one\ntwo", 5, 40, 0, Keep::End);
        assert_eq!(trimmed(&result.visual_lines), vec!["one", "two"]);
        assert_eq!(result.skipped_count, 0);
    }

    #[test]
    fn empty_text_yields_nothing() {
        let result = truncate_to_visual_lines("", 5, 40, 0, Keep::End);
        assert!(result.visual_lines.is_empty());
        assert_eq!(result.skipped_count, 0);
    }

    #[test]
    fn a_long_line_counts_as_several_visual_lines() {
        // Three logical lines of 20 characters. At width 10 each wraps to two rows, so there are six
        // visual rows; keeping two skips four. A logical-line count would have skipped one.
        let text = "aaaaaaaaaaaaaaaaaaaa\nbbbbbbbbbbbbbbbbbbbb\ncccccccccccccccccccc";
        let result = truncate_to_visual_lines(text, 2, 10, 0, Keep::End);
        assert_eq!(
            result.skipped_count, 4,
            "wrapped rows must be counted, not logical lines"
        );
        assert_eq!(result.visual_lines.len(), 2);
    }

    #[test]
    fn keeping_the_end_drops_the_beginning() {
        let text = "1\n2\n3\n4\n5";
        let result = truncate_to_visual_lines(text, 2, 40, 0, Keep::End);
        assert_eq!(trimmed(&result.visual_lines), vec!["4", "5"]);
        assert_eq!(result.skipped_count, 3);
    }

    #[test]
    fn keeping_the_start_drops_the_end() {
        let text = "1\n2\n3\n4\n5";
        let result = truncate_to_visual_lines(text, 2, 40, 0, Keep::Start);
        assert_eq!(trimmed(&result.visual_lines), vec!["1", "2"]);
        assert_eq!(result.skipped_count, 3);
    }

    #[test]
    fn the_hint_goes_before_a_kept_tail() {
        let preview = VisualLinePreview::new("1\n2\n3\n4", 2, Keep::End, |hidden| {
            format!("{hidden} more")
        });
        let lines = preview.render(40);
        assert_eq!(lines.len(), 3);
        assert_eq!(trimmed(&lines), vec!["2 more", "3", "4"]);
    }

    #[test]
    fn the_hint_goes_after_a_kept_head() {
        let preview = VisualLinePreview::new("1\n2\n3\n4", 2, Keep::Start, |hidden| {
            format!("{hidden} more")
        });
        let lines = preview.render(40);
        assert_eq!(lines.len(), 3);
        assert_eq!(trimmed(&lines), vec!["1", "2", "2 more"]);
    }

    #[test]
    fn a_preview_with_nothing_hidden_has_no_hint() {
        let preview =
            VisualLinePreview::new("1\n2", 5, Keep::End, |hidden| format!("{hidden} more"));
        assert_eq!(trimmed(&preview.render(40)), vec!["1", "2"]);
    }

    #[test]
    fn the_cache_is_reused_at_one_width_and_recomputed_at_another() {
        // Two 10-character lines with room for two rows. At width 5 each wraps to two rows, so two rows
        // are hidden; at width 100 each is one row and nothing is hidden. A stale cache would keep the
        // hint after the second render.
        let preview = VisualLinePreview::new("aaaaaaaaaa\nbbbbbbbbbb", 2, Keep::End, |hidden| {
            format!("{hidden} hidden")
        });
        let narrow = preview.render(5);
        // The hint plus the two kept rows; the hint text itself is truncated at this width, so the
        // assertion is about the structure rather than its wording.
        assert_eq!(
            narrow.len(),
            3,
            "a hint row plus two kept rows, got {narrow:?}"
        );
        assert_eq!(preview.render(5), narrow, "the same width is cached");
        let wide = preview.render(100);
        assert_eq!(
            trimmed(&wide),
            vec!["aaaaaaaaaa", "bbbbbbbbbb"],
            "the hint must disappear once everything fits"
        );
    }

    #[test]
    fn changing_the_text_drops_the_cache() {
        let mut preview = VisualLinePreview::new("old", 5, Keep::End, |hidden| format!("{hidden}"));
        assert_eq!(trimmed(&preview.render(40)), vec!["old"]);
        preview.set_text("new");
        assert_eq!(trimmed(&preview.render(40)), vec!["new"]);
    }
}

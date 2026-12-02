// Overlay geometry: where an overlay of a given height lands on screen.
//
// Ported from `resolveOverlayLayout` and its anchor helpers in packages/tui/src/tui.ts. This is
// pure arithmetic with no rendering, which makes it one of the few places a byte-level difference
// shows up as a wrong pixel rather than a wrong string: the resolved `row`/`col` feed straight into
// the compositor.
//
// Deviation: the original allows fractional cell values because JavaScript numbers are doubles. A
// fractional row or column ends up as an array index, where the original reads `undefined`, so no
// observable behaviour depends on it. This port uses integers and documents that fractional cells
// are not representable.

/// A length that is either an absolute cell count or a percentage of a reference size.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum SizeValue {
    /// Whole cells.
    Cells(i64),
    /// Percentage of the reference size, as written by the caller (e.g. 50.0 for `"50%"`).
    Percent(f64),
}

impl SizeValue {
    /// Parse a caller-facing value: a plain number is cells, `"50%"` is a percentage.
    ///
    /// Returns `None` for a malformed percentage, which the original treats as "not given".
    pub fn parse(value: &str) -> Option<Self> {
        let body = value.trim().strip_suffix('%')?;
        let number = parse_positive_number(body)?;
        Some(SizeValue::Percent(number))
    }

    /// Cells, from an integer count.
    pub fn cells(value: i64) -> Self {
        SizeValue::Cells(value)
    }

    /// Percentage, from a fraction like 0.5.
    pub fn percent(fraction: f64) -> Self {
        SizeValue::Percent(fraction * 100.0)
    }

    /// Resolve against a reference size, mirroring `parseSizeValue`.
    fn resolve(self, reference: i64) -> i64 {
        match self {
            SizeValue::Cells(cells) => cells,
            // The original floors, so a percentage always lands on a whole cell.
            SizeValue::Percent(percent) => ((reference as f64 * percent) / 100.0).floor() as i64,
        }
    }
}

/// Parse the unsigned decimal the original's `^(\d+(?:\.\d+)?)%$` accepts.
fn parse_positive_number(text: &str) -> Option<f64> {
    if text.is_empty() {
        return None;
    }
    let mut seen_dot = false;
    let mut seen_digit = false;
    for byte in text.bytes() {
        match byte {
            b'0'..=b'9' => seen_digit = true,
            b'.' if !seen_dot => seen_dot = true,
            _ => return None,
        }
    }
    if !seen_digit {
        return None;
    }
    text.parse::<f64>().ok()
}

/// Space kept free on each side of the overlay.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct OverlayMargin {
    pub top: i64,
    pub right: i64,
    pub bottom: i64,
    pub left: i64,
}

impl OverlayMargin {
    /// The same margin on every side, from a single number.
    pub fn all(value: i64) -> Self {
        Self {
            top: value,
            right: value,
            bottom: value,
            left: value,
        }
    }

    /// Clamp every side to non-negative, as the original does before using the margins.
    fn clamped(self) -> Self {
        Self {
            top: self.top.max(0),
            right: self.right.max(0),
            bottom: self.bottom.max(0),
            left: self.left.max(0),
        }
    }
}

/// Where an overlay is anchored when no explicit row or column is given.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OverlayAnchor {
    #[default]
    Center,
    TopLeft,
    TopRight,
    BottomLeft,
    BottomRight,
    TopCenter,
    BottomCenter,
    LeftCenter,
    RightCenter,
}

/// How an overlay is sized and placed. Fields mirror `OverlayOptions`; the fields that only affect
/// visibility or focus (`visible`, `nonCapturing`) live on the overlay stack entry instead.
#[derive(Debug, Clone, Default)]
pub struct OverlayGeometry {
    /// Width in cells or as a percentage of the terminal width.
    pub width: Option<SizeValue>,
    /// Lower bound on the width, applied before clamping to the available space.
    pub min_width: Option<i64>,
    /// Upper bound on the height in cells or as a percentage of the terminal height.
    pub max_height: Option<SizeValue>,
    /// Explicit row, in cells or as a percentage of the space left after the overlay's height.
    pub row: Option<SizeValue>,
    /// Explicit column, in cells or as a percentage of the space left after the overlay's width.
    pub col: Option<SizeValue>,
    pub anchor: OverlayAnchor,
    pub margin: OverlayMargin,
    pub offset_x: i64,
    pub offset_y: i64,
}

/// A resolved overlay rectangle, in terminal cells.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OverlayLayout {
    pub width: usize,
    pub row: usize,
    pub col: usize,
    pub max_height: Option<usize>,
}

/// Default width cap when the caller gives none, matching the original's `Math.min(80, availWidth)`.
const DEFAULT_WIDTH_CAP: i64 = 80;

impl OverlayGeometry {
    /// Resolve the overlay rectangle for a terminal of the given size.
    ///
    /// Width and `max_height` do not depend on the overlay's own height, so passing 0 for
    /// `overlay_height` yields the sizing pass the original runs first.
    pub fn resolve(
        &self,
        overlay_height: usize,
        term_width: usize,
        term_height: usize,
    ) -> OverlayLayout {
        let term_width = term_width as i64;
        let term_height = term_height as i64;
        let margin = self.margin.clamped();

        let avail_width = (term_width - margin.left - margin.right).max(1);
        let avail_height = (term_height - margin.top - margin.bottom).max(1);

        let mut width = match self.width {
            Some(value) => value.resolve(term_width),
            None => DEFAULT_WIDTH_CAP.min(avail_width),
        };
        if let Some(min_width) = self.min_width {
            width = width.max(min_width);
        }
        width = width.clamp(1, avail_width);

        let max_height = self
            .max_height
            .map(|value| value.resolve(term_height).clamp(1, avail_height));

        let overlay_height = overlay_height as i64;
        let effective_height = match max_height {
            Some(max_height) => overlay_height.min(max_height),
            None => overlay_height,
        };

        let row = match self.row {
            Some(value) => match value {
                SizeValue::Cells(cells) => cells,
                SizeValue::Percent(percent) => {
                    // A percentage leaves the overlay inside the bounds, so it scales the slack.
                    let max_row = (avail_height - effective_height).max(0);
                    margin.top + ((max_row as f64 * percent) / 100.0).floor() as i64
                }
            },
            None => self.resolve_anchor_row(effective_height, avail_height, margin.top),
        };

        let col = match self.col {
            Some(value) => match value {
                SizeValue::Cells(cells) => cells,
                SizeValue::Percent(percent) => {
                    let max_col = (avail_width - width).max(0);
                    margin.left + ((max_col as f64 * percent) / 100.0).floor() as i64
                }
            },
            None => self.resolve_anchor_col(width, avail_width, margin.left),
        };

        let row = row + self.offset_y;
        let col = col + self.offset_x;

        // Clamp into the terminal, respecting the margins.
        let row = row
            .max(margin.top)
            .min(term_height - margin.bottom - effective_height);
        let col = col.max(margin.left).min(term_width - margin.right - width);

        OverlayLayout {
            width: width.max(1) as usize,
            // The original can produce a negative row when the overlay is taller than the terminal;
            // the compositor clamps it when indexing, but the reported bounds keep the value.
            row: row.max(0) as usize,
            col: col.max(0) as usize,
            max_height: max_height.map(|value| value.max(0) as usize),
        }
    }

    fn resolve_anchor_row(&self, height: i64, avail_height: i64, margin_top: i64) -> i64 {
        match self.anchor {
            OverlayAnchor::TopLeft | OverlayAnchor::TopCenter | OverlayAnchor::TopRight => {
                margin_top
            }
            OverlayAnchor::BottomLeft
            | OverlayAnchor::BottomCenter
            | OverlayAnchor::BottomRight => margin_top + avail_height - height,
            OverlayAnchor::LeftCenter | OverlayAnchor::Center | OverlayAnchor::RightCenter => {
                margin_top + (avail_height - height).div_euclid(2)
            }
        }
    }

    fn resolve_anchor_col(&self, width: i64, avail_width: i64, margin_left: i64) -> i64 {
        match self.anchor {
            OverlayAnchor::TopLeft | OverlayAnchor::LeftCenter | OverlayAnchor::BottomLeft => {
                margin_left
            }
            OverlayAnchor::TopRight | OverlayAnchor::RightCenter | OverlayAnchor::BottomRight => {
                margin_left + avail_width - width
            }
            OverlayAnchor::TopCenter | OverlayAnchor::Center | OverlayAnchor::BottomCenter => {
                margin_left + (avail_width - width).div_euclid(2)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_overlay_is_centered_and_capped_at_80_columns() {
        let layout = OverlayGeometry::default().resolve(5, 200, 50);
        assert_eq!(layout.width, 80);
        assert_eq!(layout.col, 60);
        assert_eq!(layout.row, 22);
    }

    #[test]
    fn narrow_terminal_clamps_the_default_width() {
        let layout = OverlayGeometry::default().resolve(5, 40, 20);
        assert_eq!(layout.width, 40);
        assert_eq!(layout.col, 0);
    }

    #[test]
    fn percentage_width_floors() {
        let geometry = OverlayGeometry {
            width: Some(SizeValue::Percent(50.0)),
            ..Default::default()
        };
        // 50% of 81 is 40.5, floored to 40.
        assert_eq!(geometry.resolve(3, 81, 24).width, 40);
    }

    #[test]
    fn margin_reduces_available_space() {
        let geometry = OverlayGeometry {
            margin: OverlayMargin::all(2),
            ..Default::default()
        };
        let layout = geometry.resolve(4, 20, 10);
        assert_eq!(layout.width, 16);
        assert_eq!(layout.col, 2);
        assert_eq!(layout.row, 3);
    }

    #[test]
    fn anchors_place_the_overlay_on_the_named_corner() {
        let top_left = OverlayGeometry {
            width: Some(SizeValue::Cells(10)),
            anchor: OverlayAnchor::TopLeft,
            ..Default::default()
        }
        .resolve(3, 40, 20);
        assert_eq!((top_left.row, top_left.col), (0, 0));

        let bottom_right = OverlayGeometry {
            width: Some(SizeValue::Cells(10)),
            anchor: OverlayAnchor::BottomRight,
            ..Default::default()
        }
        .resolve(3, 40, 20);
        assert_eq!((bottom_right.row, bottom_right.col), (17, 30));
    }

    #[test]
    fn max_height_clamps_and_truncates() {
        let geometry = OverlayGeometry {
            max_height: Some(SizeValue::Cells(4)),
            ..Default::default()
        };
        let layout = geometry.resolve(10, 80, 24);
        assert_eq!(layout.max_height, Some(4));
        // The positioned height is the clamped one, centering a 4-row overlay rather than 10.
        assert_eq!(layout.row, 10);
    }

    #[test]
    fn malformed_percentage_is_ignored() {
        assert_eq!(SizeValue::parse("50%"), Some(SizeValue::Percent(50.0)));
        assert_eq!(SizeValue::parse("12.5%"), Some(SizeValue::Percent(12.5)));
        assert_eq!(SizeValue::parse("abc%"), None);
        assert_eq!(SizeValue::parse("50"), None);
        assert_eq!(SizeValue::parse("-%"), None);
    }
}

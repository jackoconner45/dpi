// The terminal-colour query: ask the terminal for its default colours and 16-colour palette.
//
// Ported from `queryTerminalColors` and its reply handling in packages/tui/src/tui.ts. The
// original returns a Promise that a `setTimeout` resolves, then keeps collecting late replies and
// hands them to an `onLateReply` callback.
//
// Deviation, and why: this crate owns no timer (see docs/PLAN.md), so the query is a state machine
// the host drives, the same shape as [`crate::stdin_buffer::StdinBuffer`]:
//
//   * [`TerminalColorQuery::start`] records the query and returns the bytes to write.
//   * [`TerminalColorQuery::consume`] is fed every input sequence; it returns whether the sequence
//     belonged to the query, so the caller stops routing it as a keystroke.
//   * [`TerminalColorQuery::is_due`] is polled with the host's clock; once true the caller calls
//     [`TerminalColorQuery::finish`], which returns the colours so far.
//
// The completion rules are the original's exactly: every one of the 18 replies (OSC 10, OSC 11 and
// OSC 4 for palette 0..15) completes it, and so does the trailing DA1 reply, which is why the query
// ends even on a terminal that ignores colour queries entirely.

use crate::terminal_colors::{OscColorTarget, RgbColor, TerminalColors, parse_osc_color_response};
use std::time::{Duration, Instant};

/// Number of palette entries the query asks for.
pub const TERMINAL_PALETTE_SIZE: usize = 16;

/// Total replies that complete the query: OSC 10, OSC 11 and each palette entry.
pub const TERMINAL_COLOR_REPLY_COUNT: usize = 2 + TERMINAL_PALETTE_SIZE;

/// Default colours, palette 0-15, then a DA1 request.
///
/// Every terminal answers DA1 and answers in order, so the DA1 reply marks the end of the colour
/// replies - including for terminals that ignore the colour queries, which is what stops the query
/// from waiting for its full timeout on such a terminal.
pub fn terminal_color_query() -> String {
    let mut query = String::from("\x1b]10;?\x07\x1b]11;?\x07");
    for index in 0..TERMINAL_PALETTE_SIZE {
        query.push_str(&format!("\x1b]4;{index};?\x07"));
    }
    query.push_str("\x1b[c");
    query
}

/// Whether a sequence is a primary device attributes reply.
fn is_device_attributes_response(sequence: &str) -> bool {
    let Some(body) = sequence.strip_prefix("\x1b[?") else {
        return false;
    };
    let Some(digits) = body.strip_suffix('c') else {
        return false;
    };
    // `[\d;]*` - may be empty.
    digits.chars().all(|ch| ch.is_ascii_digit() || ch == ';')
}

/// Replies collected so far.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TerminalColorReplies {
    pub foreground: Option<RgbColor>,
    pub background: Option<RgbColor>,
    /// 16 entries, each present once its reply arrived.
    pub palette: [Option<RgbColor>; TERMINAL_PALETTE_SIZE],
    /// Targets already seen, so a duplicate reply does not count twice.
    replied: Vec<OscColorTarget>,
}

impl TerminalColorReplies {
    /// How many distinct targets have replied.
    pub fn replied_count(&self) -> usize {
        // The foreground and background count separately from the palette entries; a `Palette`
        // target is only ever stored for an index below TERMINAL_PALETTE_SIZE (see `consume`).
        self.replied.len()
    }

    /// The palette, or `None` unless every entry replied.
    ///
    /// The original reports a partial palette as absent rather than as a sparse list, because a
    /// caller cannot use a palette with holes in it.
    pub fn complete_palette(&self) -> Option<Vec<RgbColor>> {
        self.palette.iter().copied().collect()
    }

    fn record(&mut self, target: OscColorTarget, rgb: RgbColor) -> bool {
        if self.replied.contains(&target) {
            return false;
        }
        match target {
            OscColorTarget::Foreground => self.foreground = Some(rgb),
            OscColorTarget::Background => self.background = Some(rgb),
            OscColorTarget::Palette(index) => {
                let index = index as usize;
                if index >= TERMINAL_PALETTE_SIZE {
                    return false;
                }
                self.palette[index] = Some(rgb);
            }
        }
        self.replied.push(target);
        true
    }

    /// The colours as the public type reports them.
    pub fn to_terminal_colors(&self) -> TerminalColors {
        TerminalColors {
            foreground: self.foreground,
            background: self.background,
            palette: self.complete_palette(),
        }
    }
}

/// A colour query waiting for replies.
#[derive(Debug)]
pub struct TerminalColorQuery {
    replies: TerminalColorReplies,
    deadline: Instant,
}

/// What consuming an input sequence did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColorReplyOutcome {
    /// The sequence was not part of the query; route it normally.
    NotMine,
    /// The sequence was a colour or DA1 reply and was consumed.
    Consumed,
    /// The sequence completed the query; `finish` now returns the colours.
    Completed,
}

impl TerminalColorQuery {
    /// Start a query that times out after `timeout_ms`, relative to `now`.
    ///
    /// Returns the query and the bytes to write. The caller feeds the terminal's replies back into
    /// [`Self::consume`].
    pub fn start(now: Instant, timeout_ms: u64) -> (Self, String) {
        (
            Self {
                replies: TerminalColorReplies::default(),
                deadline: now + Duration::from_millis(timeout_ms),
            },
            terminal_color_query(),
        )
    }

    /// Feed one input sequence.
    pub fn consume(&mut self, sequence: &str) -> ColorReplyOutcome {
        if is_device_attributes_response(sequence) {
            return ColorReplyOutcome::Completed;
        }
        let Some(response) = parse_osc_color_response(sequence) else {
            return ColorReplyOutcome::NotMine;
        };
        // A reply whose value does not parse carries no colour, so it is consumed but not recorded:
        // recording it would mark the target answered with nothing.
        let Some(rgb) = response.rgb else {
            return ColorReplyOutcome::Consumed;
        };
        if !self.replies.record(response.target, rgb) {
            // A duplicate reply is still this query's data, just not new information.
            return ColorReplyOutcome::Consumed;
        }
        if self.replies.replied_count() == TERMINAL_COLOR_REPLY_COUNT {
            ColorReplyOutcome::Completed
        } else {
            ColorReplyOutcome::Consumed
        }
    }

    /// How many distinct replies have arrived, so a caller can tell "settled" from "timed out".
    pub fn replied_count(&self) -> usize {
        self.replies.replied_count()
    }

    /// Whether the timeout elapsed, so the caller should [`Self::finish`] with what it has.
    pub fn is_due(&self, now: Instant) -> bool {
        now >= self.deadline
    }

    /// The colours collected so far, and the deadline the caller was waiting for.
    pub fn finish(self) -> TerminalColors {
        self.replies.to_terminal_colors()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn now() -> Instant {
        Instant::now()
    }

    #[test]
    fn the_query_asks_for_both_defaults_and_every_palette_entry() {
        let query = terminal_color_query();
        assert!(query.starts_with("\x1b]10;?\x07\x1b]11;?\x07"));
        assert!(query.contains("\x1b]4;0;?\x07"));
        assert!(query.contains("\x1b]4;15;?\x07"));
        assert!(query.ends_with("\x1b[c"));
    }

    #[test]
    fn a_colour_reply_is_consumed_and_recorded() {
        let (mut query, _) = TerminalColorQuery::start(now(), 500);
        assert_eq!(
            query.consume("\x1b]10;rgb:ffff/0000/0000\x07"),
            ColorReplyOutcome::Consumed
        );
        assert_eq!(query.replies.foreground.map(|color| color.r), Some(255.0));
    }

    #[test]
    fn a_duplicate_reply_counts_once() {
        let (mut query, _) = TerminalColorQuery::start(now(), 500);
        query.consume("\x1b]10;rgb:ffff/0000/0000\x07");
        assert_eq!(
            query.consume("\x1b]10;rgb:ffff/0000/0000\x07"),
            ColorReplyOutcome::Consumed
        );
        assert_eq!(query.replies.replied_count(), 1);
    }

    #[test]
    fn the_da1_reply_completes_the_query_even_with_no_colours() {
        let (mut query, _) = TerminalColorQuery::start(now(), 500);
        assert_eq!(query.consume("\x1b[?1;2c"), ColorReplyOutcome::Completed);
        // A terminal that ignored every colour query still reports an empty result, not an error.
        let colors = query.finish();
        assert_eq!(colors.foreground, None);
        assert_eq!(colors.palette, None);
    }

    #[test]
    fn all_eighteen_replies_complete_the_query() {
        let (mut query, _) = TerminalColorQuery::start(now(), 500);
        query.consume("\x1b]10;rgb:ffff/ffff/ffff\x07");
        assert_eq!(
            query.consume("\x1b]11;rgb:0000/0000/0000\x07"),
            ColorReplyOutcome::Consumed
        );
        for index in 0..TERMINAL_PALETTE_SIZE {
            let outcome = query.consume(&format!("\x1b]4;{index};rgb:8080/8080/8080\x07"));
            let last = index == TERMINAL_PALETTE_SIZE - 1;
            assert_eq!(
                outcome,
                if last {
                    ColorReplyOutcome::Completed
                } else {
                    ColorReplyOutcome::Consumed
                },
                "palette index {index}"
            );
        }
    }

    #[test]
    fn a_partial_palette_is_reported_as_absent() {
        let (mut query, _) = TerminalColorQuery::start(now(), 500);
        query.consume("\x1b]4;0;rgb:8080/8080/8080\x07");
        query.consume("\x1b[?1;2c");
        assert_eq!(query.finish().palette, None);
    }

    #[test]
    fn unrelated_input_is_not_consumed() {
        let (mut query, _) = TerminalColorQuery::start(now(), 500);
        assert_eq!(query.consume("a"), ColorReplyOutcome::NotMine);
        assert_eq!(query.consume("\x1b[A"), ColorReplyOutcome::NotMine);
    }

    #[test]
    fn the_deadline_is_honoured() {
        let start = now();
        let (query, _) = TerminalColorQuery::start(start, 50);
        assert!(!query.is_due(start));
        assert!(!query.is_due(start + Duration::from_millis(49)));
        assert!(query.is_due(start + Duration::from_millis(50)));
    }

    #[test]
    fn a_palette_index_out_of_range_is_ignored() {
        let (mut query, _) = TerminalColorQuery::start(now(), 500);
        // OSC 4 with an index beyond the palette is not part of this query's answers.
        assert_eq!(
            query.consume("\x1b]4;200;rgb:8080/8080/8080\x07"),
            ColorReplyOutcome::Consumed
        );
        assert_eq!(query.replies.replied_count(), 0);
    }
}

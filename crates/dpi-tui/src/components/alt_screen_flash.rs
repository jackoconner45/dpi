// Transient status lines for the alternate screen, ported from components/alt-screen-flash.ts.
//
// The original removes each entry with its own `setTimeout`. Timers are host-driven here (see
// `loader`), so `flash` records an absolute deadline and [`AltScreenFlash::tick`] drops the entries
// whose deadline has passed. The host asks [`AltScreenFlash::next_deadline`] when to call `tick`.

use crate::component::{Component, MouseEvent, MouseResult};
use crate::render_handle::RenderHandle;
use crate::transform::truncate_to_width;
use std::any::Any;

/// Default time a flash stays visible, in milliseconds.
const DEFAULT_DURATION_MS: u64 = 1000;

struct FlashEntry {
    id: u64,
    message: String,
    /// Absolute host time at which the entry is removed.
    expires_at: u64,
}

/// A stack of reverse-video messages composited by the alternate-screen renderer.
pub struct AltScreenFlash {
    entries: Vec<FlashEntry>,
    next_id: u64,
    render_handle: Option<RenderHandle>,
}

impl AltScreenFlash {
    /// A flash container that asks `render_handle` for a repaint when entries change.
    pub fn new(render_handle: Option<RenderHandle>) -> Self {
        Self {
            entries: Vec::new(),
            next_id: 0,
            render_handle,
        }
    }

    /// Give the container a handle to ask for frames when entries change.
    pub fn set_render_handle(&mut self, render_handle: Option<RenderHandle>) {
        self.render_handle = render_handle;
    }

    /// Show `message` for `duration_ms`, starting at `now_ms` on the host's clock.
    pub fn flash(&mut self, message: impl Into<String>, duration_ms: u64, now_ms: u64) {
        let id = self.next_id;
        self.next_id += 1;
        self.entries.push(FlashEntry {
            id,
            message: message.into(),
            expires_at: now_ms.saturating_add(duration_ms),
        });
        self.request_render();
    }

    /// Show `message` with the default duration.
    pub fn flash_default(&mut self, message: impl Into<String>, now_ms: u64) {
        self.flash(message, DEFAULT_DURATION_MS, now_ms);
    }

    /// Remove every entry whose deadline passed.
    pub fn tick(&mut self, now_ms: u64) {
        let before = self.entries.len();
        self.entries.retain(|entry| entry.expires_at > now_ms);
        if self.entries.len() != before {
            self.request_render();
        }
    }

    /// Earliest time `tick` has work to do, or `None` when nothing is pending.
    pub fn next_deadline(&self) -> Option<u64> {
        self.entries.iter().map(|entry| entry.expires_at).min()
    }

    /// Whether any message is visible.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Drop every message and its deadline; the original's `dispose`.
    pub fn dispose(&mut self) {
        self.entries.clear();
    }

    /// The ids of the visible entries, in insertion order.
    pub fn ids(&self) -> Vec<u64> {
        self.entries.iter().map(|entry| entry.id).collect()
    }

    fn request_render(&self) {
        if let Some(handle) = &self.render_handle {
            handle.request_render();
        }
    }
}

impl Component for AltScreenFlash {
    fn render(&self, width: usize) -> Vec<String> {
        self.entries
            .iter()
            .map(|entry| {
                let message = truncate_to_width(&format!(" {} ", entry.message), width, "", false);
                format!("\x1b[7m{message}\x1b[27m")
            })
            .collect()
    }

    fn handle_mouse(&mut self, _event: MouseEvent) -> MouseResult {
        MouseResult::ignored()
    }

    fn invalidate(&mut self) {}

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flashes_expire_at_their_deadlines_in_insertion_order() {
        let mut flash = AltScreenFlash::new(None);
        flash.flash("first", 100, 0);
        flash.flash_default("second", 0);
        assert_eq!(flash.next_deadline(), Some(100));
        assert_eq!(
            flash.render(10),
            vec![
                "\x1b[7m first \x1b[27m".to_string(),
                "\x1b[7m second \x1b[27m".to_string()
            ]
        );

        flash.tick(99);
        assert!(!flash.is_empty());
        flash.tick(100);
        assert_eq!(flash.ids(), vec![1]);
        assert_eq!(flash.next_deadline(), Some(1000));

        flash.dispose();
        assert!(flash.is_empty());
        assert_eq!(flash.next_deadline(), None);
    }

    #[test]
    fn long_messages_are_truncated_to_the_width() {
        let mut flash = AltScreenFlash::new(None);
        flash.flash("abcdef", 100, 0);
        // `truncate_to_width` closes the dropped text with a reset, as the original does.
        assert_eq!(
            flash.render(4),
            vec!["\x1b[7m abc\x1b[0m\x1b[27m".to_string()]
        );
    }
}

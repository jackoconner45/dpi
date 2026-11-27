// A single-child scrolling viewport, ported from components/scroll-view.ts.
//
// The original extends `Container` and overrides `addChild`/`removeChild`/`clear` to throw, so the
// port simply has no such methods: the child is fixed at construction.
//
// The view renders its child at the full width and reports where the viewport is through the layout
// tree; the renderer decides which content lines to show. All the state here is the scroll offset,
// the follow-end flag, and the transient scrollbar, which is why the class carries no rendering
// state of its own.
//
// The original schedules the scrollbar hide with `setTimeout`. Timers are host-driven in this crate
// (see `loader`), so [`ScrollView::tick`] advances the clock and [`ScrollView::next_deadline`]
// reports when the host must call it. Scroll operations use the last clock value `tick` stored,
// which means the host must tick once before dispatching input that scrolls.

use crate::component::{Component, MouseEvent, MouseResult, SharedComponent};
use crate::layout_node::{LayoutNode, ScrollNode};
use crate::render_handle::RenderHandle;

use super::style::Painter;
use std::any::Any;
use std::rc::Rc;

/// When the scrollbar is drawn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ScrollViewScrollbar {
    /// Never drawn.
    #[default]
    Hidden,
    /// Drawn while the content overflows and recently scrolled.
    Auto,
    /// Always drawn when the viewport has height.
    Always,
}

/// Whether a scroll view follows new content at the end.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ScrollFollow {
    /// Stay where the caller scrolled to.
    #[default]
    None,
    /// Pin to the content end after layout, until the user scrolls up.
    End,
}

/// What a scroll view does with a scroll it cannot consume.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ScrollOverscroll {
    /// Report the leftover so the parent can scroll.
    #[default]
    Chain,
    /// Swallow the leftover.
    Contain,
}

/// Construction options for [`ScrollView`].
///
/// The original also accepts `axis`, but only `"vertical"` is supported and anything else throws, so
/// the port has no field for it.
#[derive(Clone, Default)]
pub struct ScrollViewOptions {
    pub follow: ScrollFollow,
    pub primary: bool,
    pub overscroll: ScrollOverscroll,
    pub scrollbar: ScrollViewScrollbar,
    pub scrollbar_track_style: Option<Painter>,
    pub scrollbar_thumb_style: Option<Painter>,
    pub scrollbar_hide_delay_ms: Option<u64>,
}

/// Options for [`ScrollView::scroll_to`].
#[derive(Debug, Clone, Copy, Default)]
pub struct ScrollToOptions {
    /// Keep follow-end off even when the target is the current content end.
    pub disable_follow: bool,
}

/// A vertical scroll viewport around exactly one child.
pub struct ScrollView {
    child: SharedComponent,
    follow_end: bool,
    /// Whether this is the view the viewport keys scroll.
    pub primary: bool,
    pub overscroll: ScrollOverscroll,
    scrollbar_track_style: Painter,
    scrollbar_thumb_style: Painter,
    scrollbar: ScrollViewScrollbar,
    scrollbar_hide_delay_ms: u64,
    current_scroll_top: usize,
    content_height: usize,
    viewport_height: usize,
    following_end: bool,
    follow_suppressed_at_end: bool,
    render_handle: Option<RenderHandle>,
    transient_scrollbar_visible: bool,
    scrollbar_active: bool,
    /// Absolute host time at which the transient scrollbar hides.
    scrollbar_hide_deadline: Option<u64>,
    /// Last clock value the host reported through [`ScrollView::tick`].
    now_ms: u64,
}

impl ScrollView {
    /// A scroll view around `component`.
    pub fn new(component: SharedComponent, options: ScrollViewOptions) -> Self {
        let follow_end = options.follow == ScrollFollow::End;
        Self {
            child: component,
            follow_end,
            primary: options.primary,
            overscroll: options.overscroll,
            scrollbar_track_style: options
                .scrollbar_track_style
                .unwrap_or_else(|| Rc::new(|text| format!("\x1b[90m{text}\x1b[39m"))),
            scrollbar_thumb_style: options
                .scrollbar_thumb_style
                .unwrap_or_else(|| Rc::new(|text| format!("\x1b[37m{text}\x1b[39m"))),
            scrollbar: options.scrollbar,
            scrollbar_hide_delay_ms: options.scrollbar_hide_delay_ms.unwrap_or(1000),
            current_scroll_top: 0,
            content_height: 0,
            viewport_height: 0,
            following_end: follow_end,
            follow_suppressed_at_end: false,
            render_handle: None,
            transient_scrollbar_visible: false,
            scrollbar_active: false,
            scrollbar_hide_deadline: None,
            now_ms: 0,
        }
    }

    /// Give the view a renderer to ask for frames.
    pub fn set_render_handle(&mut self, handle: Option<RenderHandle>) {
        self.render_handle = handle;
    }

    /// Whether the view already has a renderer to ask for frames.
    pub fn has_render_handle(&self) -> bool {
        self.render_handle.is_some()
    }

    /// The current scroll offset in lines.
    pub fn scroll_top(&self) -> usize {
        self.current_scroll_top
    }

    /// Whether the view is pinned to the content end.
    pub fn is_following_end(&self) -> bool {
        self.following_end
    }

    /// Whether the view is configured to pin to the content end, i.e. `follow: "end"`.
    pub fn follow_end(&self) -> bool {
        self.follow_end
    }

    /// The last viewport height the layout walker reported.
    pub fn viewport_height(&self) -> usize {
        self.viewport_height
    }

    /// The configured scrollbar mode.
    pub fn scrollbar(&self) -> ScrollViewScrollbar {
        self.scrollbar
    }

    /// Whether the scrollbar is drawn in the current state.
    pub fn is_scrollbar_visible(&self) -> bool {
        if self.scrollbar == ScrollViewScrollbar::Always {
            return self.viewport_height > 0;
        }
        self.scrollbar == ScrollViewScrollbar::Auto
            && self.content_height > self.viewport_height
            && self.transient_scrollbar_visible
    }

    /// Whether the scrollbar is being dragged or otherwise held visible.
    pub fn is_scrollbar_active(&self) -> bool {
        self.scrollbar_active
    }

    /// The track painter.
    pub fn scrollbar_track_style(&self) -> &Painter {
        &self.scrollbar_track_style
    }

    /// The thumb painter.
    pub fn scrollbar_thumb_style(&self) -> &Painter {
        &self.scrollbar_thumb_style
    }

    /// Content width for a viewport width, excluding a scrollbar that takes a column.
    pub fn get_content_width(&self, width: usize) -> usize {
        if self.scrollbar == ScrollViewScrollbar::Always && width > 1 {
            width - 1
        } else {
            width
        }
    }

    /// Change the scrollbar mode.
    pub fn set_scrollbar(&mut self, scrollbar: ScrollViewScrollbar) {
        if scrollbar == self.scrollbar {
            return;
        }
        self.scrollbar = scrollbar;
        if scrollbar != ScrollViewScrollbar::Auto {
            self.hide_transient_scrollbar();
        } else if self.scrollbar_active {
            self.mark_scrollbar_activity();
        }
        self.request_render();
    }

    /// Hold the scrollbar visible, e.g. while it is being dragged.
    pub fn set_scrollbar_active(&mut self, active: bool) {
        if active == self.scrollbar_active {
            return;
        }
        self.scrollbar_active = active;
        self.mark_scrollbar_activity();
        self.request_render();
    }

    /// Scroll to an absolute line, clamped to the content.
    pub fn scroll_to(&mut self, scroll_top: f64, options: ScrollToOptions) {
        let requested = if scroll_top.is_finite() {
            scroll_top.trunc() as i64
        } else {
            self.current_scroll_top as i64
        };
        let max_scroll_top = self.max_scroll_top();
        let next = requested.clamp(0, max_scroll_top) as usize;
        let next_suppressed = options.disable_follow && next as i64 == max_scroll_top;
        let next_following = !next_suppressed && self.follow_end && next as i64 == max_scroll_top;
        if next == self.current_scroll_top
            && next_following == self.following_end
            && next_suppressed == self.follow_suppressed_at_end
        {
            return;
        }
        let moved = next != self.current_scroll_top;
        self.current_scroll_top = next;
        self.following_end = next_following;
        self.follow_suppressed_at_end = next_suppressed;
        if moved {
            self.mark_scrollbar_activity();
        }
        self.request_render();
    }

    /// Scroll by a number of lines, returning the lines that could not be consumed.
    pub fn scroll_by(&mut self, lines: f64) -> f64 {
        let requested = if lines.is_finite() {
            lines.trunc() as i64
        } else {
            0
        };
        if requested == 0 {
            return 0.0;
        }
        let max_scroll_top = self.max_scroll_top();
        let start = if self.following_end {
            max_scroll_top
        } else {
            self.current_scroll_top as i64
        };
        let next = (start + requested).clamp(0, max_scroll_top);
        let moved = next - start;
        let was_following_end = self.following_end;
        self.current_scroll_top = next as usize;
        self.following_end = self.follow_end && next == max_scroll_top;
        self.follow_suppressed_at_end = false;
        if moved != 0 {
            self.mark_scrollbar_activity();
        }
        if moved != 0 || self.following_end != was_following_end {
            self.request_render();
        }
        (requested - moved) as f64
    }

    /// Jump to the top, cancelling follow-end only when the content fits.
    pub fn scroll_to_start(&mut self) {
        let changed = self.current_scroll_top != 0
            || self.following_end
                != (self.follow_end && self.content_height <= self.viewport_height);
        self.current_scroll_top = 0;
        self.following_end = self.follow_end && self.content_height <= self.viewport_height;
        self.follow_suppressed_at_end = false;
        if changed {
            self.mark_scrollbar_activity();
            self.request_render();
        }
    }

    /// Jump to the end, restoring follow-end.
    pub fn scroll_to_end(&mut self) {
        let next = self.max_scroll_top() as usize;
        let changed = self.current_scroll_top != next || self.following_end != self.follow_end;
        self.current_scroll_top = next;
        self.following_end = self.follow_end;
        self.follow_suppressed_at_end = false;
        if changed {
            self.mark_scrollbar_activity();
            self.request_render();
        }
    }

    /// Apply the content and viewport heights measured by the layout walker.
    pub fn update_layout(&mut self, content_height: usize, viewport_height: usize) {
        self.content_height = content_height;
        self.viewport_height = viewport_height;
        let max_scroll_top = self.max_scroll_top();
        if self.following_end {
            self.current_scroll_top = max_scroll_top as usize;
        } else {
            self.current_scroll_top =
                (self.current_scroll_top as i64).clamp(0, max_scroll_top) as usize;
        }
        if (self.current_scroll_top as i64) < max_scroll_top {
            self.follow_suppressed_at_end = false;
        }
        if self.follow_end
            && self.current_scroll_top as i64 == max_scroll_top
            && !self.follow_suppressed_at_end
        {
            self.following_end = true;
        }
        if self.content_height <= self.viewport_height {
            self.hide_transient_scrollbar();
        }
    }

    /// Report the host's clock and hide the transient scrollbar once its deadline passes.
    pub fn tick(&mut self, now_ms: u64) {
        self.now_ms = now_ms;
        let Some(deadline) = self.scrollbar_hide_deadline else {
            return;
        };
        if now_ms < deadline {
            return;
        }
        self.scrollbar_hide_deadline = None;
        self.transient_scrollbar_visible = false;
        self.request_render();
    }

    /// Absolute time the transient scrollbar hides, or `None` when no hide is pending.
    pub fn next_deadline(&self) -> Option<u64> {
        self.scrollbar_hide_deadline
    }

    /// Largest offset the content allows; zero when it fits.
    fn max_scroll_top(&self) -> i64 {
        (self.content_height as i64 - self.viewport_height as i64).max(0)
    }

    fn mark_scrollbar_activity(&mut self) {
        if self.scrollbar != ScrollViewScrollbar::Auto
            || self.content_height <= self.viewport_height
        {
            return;
        }
        self.transient_scrollbar_visible = true;
        self.scrollbar_hide_deadline = None;
        if self.scrollbar_active {
            return;
        }
        self.scrollbar_hide_deadline =
            Some(self.now_ms.saturating_add(self.scrollbar_hide_delay_ms));
    }

    fn hide_transient_scrollbar(&mut self) {
        self.transient_scrollbar_visible = false;
        self.scrollbar_hide_deadline = None;
    }

    fn request_render(&self) {
        if let Some(handle) = &self.render_handle {
            handle.request_render();
        }
    }
}

impl Component for ScrollView {
    fn render(&self, width: usize) -> Vec<String> {
        let content_width = self.get_content_width(width);
        let lines = self.child.borrow().render(content_width);
        if content_width == width {
            lines
        } else {
            lines.into_iter().map(|line| format!("{line} ")).collect()
        }
    }

    fn handle_mouse(&mut self, event: MouseEvent) -> MouseResult {
        self.child.borrow_mut().handle_mouse(event)
    }

    fn invalidate(&mut self) {
        self.child.borrow_mut().invalidate();
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }

    fn layout_node(&self) -> Option<LayoutNode> {
        Some(LayoutNode::Scroll(ScrollNode {
            component: Rc::clone(&self.child),
        }))
    }

    fn scroll_content_width(&self, width: usize) -> usize {
        self.get_content_width(width)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::components::basic::Text;
    use std::cell::{Cell, RefCell};

    fn view(options: ScrollViewOptions) -> ScrollView {
        let child: SharedComponent = Rc::new(RefCell::new(Text::new("a\nb\nc", 0, 0, None)));
        ScrollView::new(child, options)
    }

    fn following_view() -> ScrollView {
        view(ScrollViewOptions {
            follow: ScrollFollow::End,
            ..ScrollViewOptions::default()
        })
    }

    #[test]
    fn scroll_clamps_to_the_content() {
        let mut view = view(ScrollViewOptions::default());
        view.update_layout(100, 10);
        view.scroll_to(50.0, ScrollToOptions::default());
        assert_eq!(view.scroll_top(), 50);
        view.scroll_to(500.0, ScrollToOptions::default());
        assert_eq!(view.scroll_top(), 90);
        view.scroll_to(-5.0, ScrollToOptions::default());
        assert_eq!(view.scroll_top(), 0);
        view.scroll_to(f64::NAN, ScrollToOptions::default());
        assert_eq!(view.scroll_top(), 0);
    }

    #[test]
    fn scroll_by_reports_the_unconsumed_remainder() {
        let mut view = view(ScrollViewOptions::default());
        view.update_layout(100, 10);
        view.scroll_to(85.0, ScrollToOptions::default());
        assert_eq!(view.scroll_by(20.0), 15.0);
        assert_eq!(view.scroll_top(), 90);
        assert_eq!(view.scroll_by(-100.0), -10.0);
        assert_eq!(view.scroll_top(), 0);
    }

    #[test]
    fn follow_end_tracks_the_bottom_until_the_user_scrolls_up() {
        let mut view = following_view();
        view.update_layout(50, 10);
        assert!(view.is_following_end());
        assert_eq!(view.scroll_top(), 40);

        view.scroll_by(-5.0);
        assert!(!view.is_following_end());
        assert_eq!(view.scroll_top(), 35);

        view.update_layout(60, 10);
        assert_eq!(view.scroll_top(), 35, "no longer pinned to the end");

        view.scroll_to_end();
        assert!(view.is_following_end());
        assert_eq!(view.scroll_top(), 50);
    }

    #[test]
    fn disable_follow_keeps_the_end_from_repinning() {
        let mut view = following_view();
        view.update_layout(50, 10);
        view.scroll_to(
            10.0,
            ScrollToOptions {
                disable_follow: true,
            },
        );
        assert!(!view.is_following_end());
        view.scroll_to(
            40.0,
            ScrollToOptions {
                disable_follow: true,
            },
        );
        assert!(!view.is_following_end());
    }

    #[test]
    fn auto_scrollbar_is_shown_on_scroll_and_hidden_after_the_delay() {
        let mut view = view(ScrollViewOptions {
            scrollbar: ScrollViewScrollbar::Auto,
            scrollbar_hide_delay_ms: Some(1000),
            ..ScrollViewOptions::default()
        });
        view.update_layout(100, 10);
        assert!(!view.is_scrollbar_visible());
        view.tick(0);
        view.scroll_by(1.0);
        assert!(view.is_scrollbar_visible());
        assert_eq!(view.next_deadline(), Some(1000));
        view.tick(999);
        assert!(view.is_scrollbar_visible());
        view.tick(1000);
        assert!(!view.is_scrollbar_visible());
        assert_eq!(view.next_deadline(), None);
    }

    #[test]
    fn always_scrollbar_takes_a_column() {
        let view = view(ScrollViewOptions {
            scrollbar: ScrollViewScrollbar::Always,
            ..ScrollViewOptions::default()
        });
        assert_eq!(view.get_content_width(20), 19);
        assert_eq!(view.get_content_width(1), 1);
        let lines = {
            let mut view = view;
            view.update_layout(5, 5);
            view.render(20)
        };
        assert!(lines.iter().all(|line| line.ends_with(' ')), "{lines:?}");
    }

    #[test]
    fn scroll_requests_a_render() {
        let mut view = view(ScrollViewOptions::default());
        let renders = Rc::new(Cell::new(0));
        view.set_render_handle(Some(RenderHandle::new({
            let renders = Rc::clone(&renders);
            Rc::new(move || renders.set(renders.get() + 1))
        })));
        view.update_layout(100, 10);
        view.scroll_by(1.0);
        assert_eq!(renders.get(), 1);
    }
}

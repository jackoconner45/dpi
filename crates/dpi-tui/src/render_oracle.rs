// Replay of the render oracle scenarios, for `tests/render_oracle.rs`.
//
// `tools/suites/render.mjs` drives the original TypeScript renderers through scripted scenarios and
// records every byte they wrote; the fixture (`tests/fixtures/render.json`) holds those streams. This
// module rebuilds the same trees and the same recording terminal in Rust so the test can compare the
// port's output byte for byte.
//
// Why this is a plain `pub mod` rather than a feature-gated one: the acceptance command is
// `cargo test -p dpi-tui --test render_oracle`, and a feature gate would silently turn that into a
// build of nothing unless the feature were also passed. The module is small, adds no dependencies,
// and is the only test-support code in the crate.
//
// What it mirrors from the suite: `start()` is called before the first frame and the recording
// buffer is cleared before every frame, so the terminal's start-up sequences are not part of any
// recorded frame. Both renderers only paint a started session.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use crate::component::{Component, SharedComponent};
use crate::components::basic::{Container, Spacer, Text, TruncatedText};
use crate::terminal::{Terminal, cursor_move_by};
use crate::tui::TuiBase;
use crate::tui_alt_screen::TuiAltScreen;
use crate::tui_main_screen::TuiMainScreen;
use std::any::Any;

/// One step of a scenario: what happens between two frames.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OracleStep {
    /// Resize the terminal, as an OS window resize does.
    Resize(usize, usize),
    /// Deliver terminal input.
    Input(String),
    /// Replace the lines a `changing` tree renders.
    SetLines(Vec<String>),
    /// Nothing: the next frame must find the content unchanged.
    Nothing,
    /// Deliver input without painting; the next `ScheduledFrame` step paints what it caused.
    InputOnly(String),
    /// Show a transient flash and paint the frame that displays it.
    Flash(String),
    /// Let the renderer's own scheduled frame paint, so a view-only frame (the one that reuses the
    /// previous layout cache) is what gets recorded.
    ScheduledFrame,
}

/// Terminal size shared with the replay loop, which resizes it between frames.
type SharedSize = Rc<(Cell<usize>, Cell<usize>)>;
/// Everything written since the last frame.
type SharedOutput = Rc<RefCell<String>>;
/// The input handler registered by `start`, which the replay never calls.
type SharedInput = Rc<RefCell<Option<Box<dyn FnMut(&str)>>>>;

/// A terminal that records everything written and never touches a real tty.
///
/// Mirrors `RecordingTerminal` in `tools/suites/render.mjs`: same initial size, same sequences for
/// the cursor helpers, and Kitty support reported as absent.
struct OracleTerminal {
    size: SharedSize,
    output: SharedOutput,
    input: SharedInput,
    resize_handler: Option<Box<dyn FnMut()>>,
}

impl OracleTerminal {
    fn new(size: SharedSize, output: SharedOutput, input: SharedInput) -> Self {
        Self {
            size,
            output,
            input,
            resize_handler: None,
        }
    }
}

impl Terminal for OracleTerminal {
    fn start(&mut self, on_input: Box<dyn FnMut(&str)>, on_resize: Box<dyn FnMut()>) {
        *self.input.borrow_mut() = Some(on_input);
        self.resize_handler = Some(on_resize);
    }

    fn stop(&mut self) {
        *self.input.borrow_mut() = None;
        self.resize_handler = None;
    }

    fn write(&mut self, data: &str) {
        self.output.borrow_mut().push_str(data);
    }

    fn columns(&self) -> usize {
        self.size.0.get()
    }

    fn rows(&self) -> usize {
        self.size.1.get()
    }

    fn kitty_protocol_active(&self) -> bool {
        false
    }

    fn move_by(&mut self, lines: isize) {
        let sequence = cursor_move_by(lines);
        self.output.borrow_mut().push_str(&sequence);
    }

    fn hide_cursor(&mut self) {
        self.output.borrow_mut().push_str("\x1b[?25l");
    }

    fn show_cursor(&mut self) {
        self.output.borrow_mut().push_str("\x1b[?25h");
    }

    fn clear_line(&mut self) {
        self.output.borrow_mut().push_str("\x1b[2K");
    }

    fn clear_from_cursor(&mut self) {
        self.output.borrow_mut().push_str("\x1b[J");
    }

    fn clear_screen(&mut self) {
        self.output.borrow_mut().push_str("\x1b[2J\x1b[H");
    }

    fn set_title(&mut self, title: &str) {
        self.output
            .borrow_mut()
            .push_str(&format!("\x1b]0;{title}\x07"));
    }

    fn set_progress(&mut self, active: bool) {
        self.output.borrow_mut().push_str(if active {
            "\x1b]9;4;3\x07"
        } else {
            "\x1b]9;4;0\x07"
        });
    }

    fn set_program_status(&mut self, _status: crate::program_status::ProgramStatus) {}

    fn restore_on_exit(&mut self, _before: &str, _after: &str) {}
}

/// A component whose text changes each frame, so a scenario can exercise differential repaint,
/// growth, shrinking, and typed input.
///
/// Mirrors the suite's `Changing`, which extends its `Static` with `handleInput`.
struct Changing {
    lines: Vec<String>,
    focused: bool,
}

impl Component for Changing {
    fn render(&self, _width: usize) -> Vec<String> {
        self.lines.clone()
    }

    fn handle_input(&mut self, data: &str) {
        self.lines = vec![format!("typed: {data}")];
    }

    fn invalidate(&mut self) {}

    fn is_focusable(&self) -> bool {
        true
    }

    fn is_focused(&self) -> bool {
        self.focused
    }

    fn set_focused(&mut self, focused: bool) {
        self.focused = focused;
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
}

/// Build the fixed component tree used by the first-frame scenarios.
fn build_simple_tree() -> SharedComponent {
    let mut root = Container::new();
    root.add_child(Rc::new(RefCell::new(Text::new(
        "Welcome to the test",
        1,
        1,
        None,
    ))));
    root.add_child(Rc::new(RefCell::new(Text::new(
        "A second paragraph that is long enough to wrap at narrow widths",
        1,
        0,
        None,
    ))));
    root.add_child(Rc::new(RefCell::new(Spacer::new(1))));
    root.add_child(Rc::new(RefCell::new(TruncatedText::new(
        "this line is definitely much too long for a narrow terminal",
        1,
        0,
    ))));
    Rc::new(RefCell::new(root))
}

/// Build the styled tree: SGR and hyperlink handling through the line-reset path.
fn build_styled_tree() -> SharedComponent {
    let mut root = Container::new();
    root.add_child(Rc::new(RefCell::new(Text::new(
        "\x1b[1;31mbold red heading\x1b[0m",
        1,
        1,
        None,
    ))));
    root.add_child(Rc::new(RefCell::new(Text::new(
        "plain \x1b[4munderlined\x1b[0m and \x1b]8;;https://example.test\x07linked\x1b]8;;\x07 text",
        1,
        0,
        None,
    ))));
    root.add_child(Rc::new(RefCell::new(Text::new(
        "日本語のテキスト and 😀 emoji",
        1,
        0,
        None,
    ))));
    Rc::new(RefCell::new(root))
}

/// The mutable tree a `changing` scenario drives.
struct ChangingTree {
    component: SharedComponent,
}

impl ChangingTree {
    fn new(lines: Vec<String>) -> Self {
        let component: SharedComponent = Rc::new(RefCell::new(Changing {
            lines,
            focused: false,
        }));
        Self { component }
    }

    fn set_lines(&self, lines: Vec<String>) {
        let mut component = self.component.borrow_mut();
        let any = component.as_any_mut();
        let changing = any
            .downcast_mut::<Changing>()
            .expect("changing tree holds a Changing component");
        changing.lines = lines;
    }
}

/// Replay one oracle scenario and return what each frame wrote.
///
/// `renderer` is `"main"` or `"alt"`, `tree` is `"simple"`, `"styled"` or `"changing"`, matching the
/// scenario fields in the fixture.
pub fn replay(
    renderer: &str,
    tree: &str,
    width: usize,
    height: usize,
    steps: &[OracleStep],
) -> Vec<String> {
    replay_scenario(renderer, tree, width, height, steps).unwrap_or_else(|error| panic!("{error}"))
}

fn replay_scenario(
    renderer: &str,
    tree: &str,
    width: usize,
    height: usize,
    steps: &[OracleStep],
) -> Result<Vec<String>, String> {
    // The suite's recording terminal starts at 40x12 and every scenario resizes before its first
    // frame; starting at the scenario's size reproduces that first frame exactly (`steps_for` in the
    // test derives the later steps, not the initial size).
    let size: SharedSize = Rc::new((Cell::new(width), Cell::new(height)));
    let output: SharedOutput = Rc::new(RefCell::new(String::new()));
    let input: SharedInput = Rc::new(RefCell::new(None));

    let terminal = Box::new(OracleTerminal::new(
        Rc::clone(&size),
        Rc::clone(&output),
        Rc::clone(&input),
    ));
    let base: Rc<RefCell<dyn ScenarioTui>> = match renderer {
        "alt" => Rc::new(RefCell::new(AltTui(TuiAltScreen::alt_screen(terminal)))),
        "main" => Rc::new(RefCell::new(MainTui(TuiMainScreen::main_screen(terminal)))),
        other => return Err(format!("unknown renderer {other:?}")),
    };

    let changing = if tree == "changing" {
        Some(ChangingTree::new(vec!["first".to_string()]))
    } else {
        None
    };
    let root = match tree {
        "styled" => build_styled_tree(),
        "changing" => Rc::clone(&changing.as_ref().expect("changing tree").component),
        _ => build_simple_tree(),
    };
    base.borrow_mut().add_root(Rc::clone(&root));
    if tree == "changing" {
        base.borrow_mut().focus_root(Rc::clone(&root));
    }
    // The suite starts the renderer before recording: the fullscreen renderer only paints between
    // start and stop, and the buffer is cleared before each frame, so start-up output is not recorded.
    base.borrow_mut().start();

    let mut frames = Vec::with_capacity(steps.len());
    for step in steps {
        match step {
            OracleStep::Resize(columns, rows) => {
                size.0.set(*columns);
                size.1.set(*rows);
            }
            OracleStep::Input(data) => {
                if let Some(handler) = input.borrow_mut().as_mut() {
                    handler(data);
                }
            }
            OracleStep::SetLines(lines) => {
                changing
                    .as_ref()
                    .ok_or_else(|| "SetLines on a scenario without a changing tree".to_string())?
                    .set_lines(lines.clone());
            }
            // Layout-only steps: the legacy families never use them.
            OracleStep::Nothing
            | OracleStep::InputOnly(_)
            | OracleStep::ScheduledFrame
            | OracleStep::Flash(_) => {}
        }
        base.borrow_mut().invalidate();
        output.borrow_mut().clear();
        base.borrow_mut().render_frame();
        frames.push(output.borrow().clone());
    }
    Ok(frames)
}

/// A document of fixed lines, the content a scroll view scrolls.
struct StaticDocument {
    lines: Vec<String>,
}

impl Component for StaticDocument {
    fn render(&self, _width: usize) -> Vec<String> {
        self.lines.clone()
    }

    fn invalidate(&mut self) {}

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
}

/// A document that embeds how many times it rendered, so a cache-reusing frame is visible in bytes.
struct CountingDocument {
    calls: std::cell::Cell<usize>,
}

impl Component for CountingDocument {
    fn render(&self, _width: usize) -> Vec<String> {
        let calls = self.calls.get() + 1;
        self.calls.set(calls);
        (0..8)
            .map(|index| format!("render {calls} line {index}"))
            .collect()
    }

    fn invalidate(&mut self) {}

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
}

/// How a layout scenario's root is built, mirroring `buildLayoutTree` in the suite.
#[derive(Debug, Clone)]
pub struct LayoutTree {
    /// A document taller than the viewport, in order.
    pub lines: Option<Vec<String>>,
    /// A document whose output shows its render count, for the cache-reuse scenario.
    pub counting: bool,
    pub follow: crate::components::scroll_view::ScrollFollow,
    pub overscroll: crate::components::scroll_view::ScrollOverscroll,
    pub scrollbar: crate::components::scroll_view::ScrollViewScrollbar,
    /// An outer scroll view around a `VStack` of header, inner scroll view and footer.
    pub nested: Option<NestedLayout>,
    /// A Kitty image to register before the frame, as `(image_id, columns, rows)`.
    pub kitty: Option<(u64, usize, usize)>,
    /// Whether the terminal advertises Kitty images.
    pub kitty_capable: bool,
}

/// The three-part layout an overscroll scenario scrolls.
#[derive(Debug, Clone)]
pub struct NestedLayout {
    pub header: Vec<String>,
    pub inner: Vec<String>,
    pub footer: Vec<String>,
    pub inner_basis: usize,
}

impl Default for LayoutTree {
    fn default() -> Self {
        Self {
            lines: None,
            counting: false,
            follow: crate::components::scroll_view::ScrollFollow::None,
            overscroll: crate::components::scroll_view::ScrollOverscroll::Chain,
            scrollbar: crate::components::scroll_view::ScrollViewScrollbar::Hidden,
            nested: None,
            kitty: None,
            kitty_capable: false,
        }
    }
}

/// Things a layout scenario can turn on.
#[derive(Debug, Clone, Default)]
pub struct LayoutOptions {
    pub copy_on_select: Option<bool>,
    pub scroll_to_end_indicator: Option<String>,
}

/// Replay a layout-pipeline scenario and return what each frame wrote.
pub fn replay_layout(
    tree: &LayoutTree,
    options: &LayoutOptions,
    width: usize,
    height: usize,
    steps: &[OracleStep],
) -> Vec<String> {
    replay_layout_scenario(tree, options, width, height, steps)
        .unwrap_or_else(|error| panic!("{error}"))
}

fn layout_root(tree: &LayoutTree) -> SharedComponent {
    use crate::components::basic::VStack;
    use crate::components::scroll_view::{ScrollView, ScrollViewOptions};

    if let Some(nested) = &tree.nested {
        let inner_document: SharedComponent = Rc::new(RefCell::new(StaticDocument {
            lines: nested.inner.clone(),
        }));
        // The inner view is primary, which is what makes `contain` observable: a wheel it cannot
        // consume breaks the chain, and the primary fallback is skipped because it is in the loop.
        let inner_view: SharedComponent = Rc::new(RefCell::new(ScrollView::new(
            inner_document,
            ScrollViewOptions {
                overscroll: tree.overscroll,
                primary: true,
                ..ScrollViewOptions::default()
            },
        )));
        let stack = VStack::with_entries(
            vec![
                crate::layout_node::StackEntry {
                    basis: Some(nested.header.len()),
                    ..crate::layout_node::StackEntry::new(Rc::new(RefCell::new(StaticDocument {
                        lines: nested.header.clone(),
                    })))
                },
                crate::layout_node::StackEntry {
                    basis: Some(nested.inner_basis),
                    ..crate::layout_node::StackEntry::new(inner_view)
                },
                crate::layout_node::StackEntry {
                    basis: Some(nested.footer.len()),
                    ..crate::layout_node::StackEntry::new(Rc::new(RefCell::new(StaticDocument {
                        lines: nested.footer.clone(),
                    })))
                },
            ],
            0,
        );
        let stack: SharedComponent = Rc::new(RefCell::new(stack));
        return Rc::new(RefCell::new(ScrollView::new(
            stack,
            ScrollViewOptions {
                overscroll: tree.overscroll,
                ..ScrollViewOptions::default()
            },
        )));
    }

    if let Some((image_id, columns, rows)) = tree.kitty {
        crate::terminal_image::register_kitty_image_metadata(
            crate::terminal_image::KittyImageMetadata {
                image_id,
                columns,
                rows,
                width_px: columns * 9,
                height_px: rows * 18,
            },
        );
    }
    let document: SharedComponent = if tree.counting {
        Rc::new(RefCell::new(CountingDocument {
            calls: std::cell::Cell::new(0),
        }))
    } else {
        Rc::new(RefCell::new(StaticDocument {
            lines: tree.lines.clone().unwrap_or_default(),
        }))
    };
    Rc::new(RefCell::new(ScrollView::new(
        document,
        ScrollViewOptions {
            follow: tree.follow,
            primary: true,
            overscroll: tree.overscroll,
            scrollbar: tree.scrollbar,
            ..ScrollViewOptions::default()
        },
    )))
}

fn replay_layout_scenario(
    tree: &LayoutTree,
    options: &LayoutOptions,
    width: usize,
    height: usize,
    steps: &[OracleStep],
) -> Result<Vec<String>, String> {
    use crate::terminal_image::TerminalCapabilities;

    let size: SharedSize = Rc::new((Cell::new(width), Cell::new(height)));
    let output: SharedOutput = Rc::new(RefCell::new(String::new()));
    let input: SharedInput = Rc::new(RefCell::new(None));
    // The suite records under this capability answer for every layout scenario; a scenario that
    // wants the Kitty path asks for it explicitly. Restoring it afterwards keeps one scenario from
    // changing the next.
    let previous_capabilities = crate::terminal_image::capabilities();
    crate::terminal_image::set_capabilities(if tree.kitty_capable {
        TerminalCapabilities {
            images: Some(crate::terminal_image::ImageProtocol::Kitty),
            true_color: true,
            hyperlinks: true,
        }
    } else {
        TerminalCapabilities {
            images: None,
            true_color: false,
            hyperlinks: false,
        }
    });

    let terminal = Box::new(OracleTerminal::new(
        Rc::clone(&size),
        Rc::clone(&output),
        Rc::clone(&input),
    ));
    let mut settings = crate::tui_alt_screen::AltScreenOptions::default();
    if let Some(copy_on_select) = options.copy_on_select {
        settings.copy_on_select = Some(copy_on_select);
    }
    if let Some(label) = &options.scroll_to_end_indicator {
        let label = label.clone();
        settings.scroll_to_end_indicator = Some(Rc::new(move || label.clone()));
    }
    let base = TuiAltScreen::alt_screen_with_options(terminal, settings);
    base.borrow().set_layout_root(Some(layout_root(tree)));
    base.borrow().set_mouse_enabled(false);
    crate::tui::TuiBase::start(&base);
    size.0.set(width);
    size.1.set(height);

    let mut frames = Vec::with_capacity(steps.len());
    for step in steps {
        output.borrow_mut().clear();
        match step {
            OracleStep::Resize(columns, rows) => {
                size.0.set(*columns);
                size.1.set(*rows);
            }
            OracleStep::Input(data) => {
                if let Some(handler) = input.borrow_mut().as_mut() {
                    handler(data);
                }
            }
            OracleStep::Flash(message) => {
                base.borrow().flash(message.clone());
            }
            OracleStep::InputOnly(data) => {
                if let Some(handler) = input.borrow_mut().as_mut() {
                    handler(data);
                }
                output.borrow_mut().clear();
                continue;
            }
            OracleStep::ScheduledFrame => {
                // The renderer scheduled its own frame (a scroll, or a scrollbar hiding). The host
                // advances the clock past the transient-scrollbar deadline and past the 16 ms frame
                // throttle, then lets that frame paint; because the content flag is clear, it reuses
                // the previous layout cache. `invalidate` is deliberately not called here - calling
                // it would force a re-render and defeat the path this scenario records.
                base.borrow().tick(u64::MAX / 2);
                std::thread::sleep(std::time::Duration::from_millis(25));
                base.borrow().run_due_work();
                frames.push(output.borrow().clone());
                continue;
            }
            OracleStep::SetLines(_) | OracleStep::Nothing => {}
        }
        base.borrow().invalidate();
        base.borrow().render_now(false);
        frames.push(output.borrow().clone());
    }
    crate::terminal_image::set_capabilities(previous_capabilities);
    Ok(frames)
}

/// The two renderers' shared surface, so one replay loop drives either.
trait ScenarioTui {
    fn add_root(&mut self, root: SharedComponent);
    fn focus_root(&mut self, root: SharedComponent);
    fn start(&mut self);
    fn invalidate(&mut self);
    fn render_frame(&mut self);
}

struct MainTui(Rc<RefCell<TuiBase<crate::tui_main_screen::MainScreen>>>);

impl ScenarioTui for MainTui {
    fn add_root(&mut self, root: SharedComponent) {
        self.0.borrow().add_child(root);
    }

    fn focus_root(&mut self, root: SharedComponent) {
        self.0.borrow().set_focus(Some(root));
    }

    fn start(&mut self) {
        TuiBase::start(&self.0);
    }

    fn invalidate(&mut self) {
        self.0.borrow().invalidate();
    }

    fn render_frame(&mut self) {
        self.0.borrow().render_now(false);
    }
}

struct AltTui(Rc<RefCell<TuiBase<crate::tui_alt_screen::AltScreen>>>);

impl ScenarioTui for AltTui {
    fn add_root(&mut self, root: SharedComponent) {
        self.0.borrow().add_child(root);
    }

    fn focus_root(&mut self, root: SharedComponent) {
        self.0.borrow().set_focus(Some(root));
    }

    fn start(&mut self) {
        TuiBase::start(&self.0);
    }

    fn invalidate(&mut self) {
        self.0.borrow().invalidate();
    }

    fn render_frame(&mut self) {
        self.0.borrow().render_now(false);
    }
}

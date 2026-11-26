// Replay of the render oracle scenarios, for `tests/render_oracle.rs`.
//
// `tools/suites/render.mjs` drives the original TypeScript renderers through scripted scenarios and
// records every byte they wrote; the fixture (`tests/fixtures/render.json`) holds those streams. This
// module rebuilds the same trees and the same recording terminal in Rust so the test can compare the
// port's output byte for byte.
//
// Why this is a plain `pub mod` rather than a feature-gated one: the acceptance command is
// `cargo test -p pi-tui --test render_oracle`, and a feature gate would silently turn that into a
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
            OracleStep::Nothing => {}
        }
        base.borrow_mut().invalidate();
        output.borrow_mut().clear();
        base.borrow_mut().render_frame();
        frames.push(output.borrow().clone());
    }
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

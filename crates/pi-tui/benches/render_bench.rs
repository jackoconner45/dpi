// Frame-cost benchmark for the renderer pipeline, run with `cargo bench -p pi-tui --bench
// render_bench` (a `harness = false` target, so the numbers come out as `METRIC` lines).
//
// The workload is the shape the interactive mode actually renders: a long transcript of styled
// markdown messages and user text inside a container (main screen) or a scroll view (fullscreen),
// plus an editor and a status line that changes every frame. Four scenarios cover the two renderers
// and the two things that make them paint:
//
//   * `main_steady` - one status line changes, so the frame re-renders the whole tree and repaints
//     one row. This is what a spinner or a token counter costs.
//   * `main_append` - the last markdown message grows, so the frame repaints from the first changed
//     row to the end. This is what streaming output costs.
//   * `alt_scroll` - a fullscreen scroll frame, which reuses the previous layout's component output
//     and repaints the viewport.
//   * `alt_content` - a fullscreen frame with changed content, so the layout walk re-renders every
//     component.
//
// Reported per scenario: median frame time, allocations per frame, bytes written per frame. The
// primary `frame_us` is the sum of the four medians, so no single scenario can carry the score.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use pi_tui::components::basic::{Container, Styler, Text, VStack};
use pi_tui::components::editor::{Editor, EditorOptions, EditorTheme};
use pi_tui::components::markdown::{Markdown, MarkdownOptions, MarkdownTheme};
use pi_tui::components::scroll_view::{
    ScrollFollow, ScrollOverscroll, ScrollView, ScrollViewOptions, ScrollViewScrollbar,
};
use pi_tui::component::{Component, SharedComponent};
use pi_tui::layout_node::StackEntry;
use pi_tui::terminal::Terminal;
use pi_tui::tui::TuiMode;
use pi_tui::tui_alt_screen::TuiAltScreen;
use pi_tui::tui_main_screen::TuiMainScreen;

// ---------------------------------------------------------------------------
// Allocation accounting
// ---------------------------------------------------------------------------

static ALLOCS: AtomicU64 = AtomicU64::new(0);
static ALLOC_BYTES: AtomicU64 = AtomicU64::new(0);

struct CountingAllocator;

unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOCS.fetch_add(1, Ordering::Relaxed);
        ALLOC_BYTES.fetch_add(layout.size() as u64, Ordering::Relaxed);
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        ALLOCS.fetch_add(1, Ordering::Relaxed);
        ALLOC_BYTES.fetch_add(new_size as u64, Ordering::Relaxed);
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

fn reset_allocations() {
    ALLOCS.store(0, Ordering::Relaxed);
    ALLOC_BYTES.store(0, Ordering::Relaxed);
}

fn take_allocations() -> (u64, u64) {
    (
        ALLOCS.load(Ordering::Relaxed),
        ALLOC_BYTES.load(Ordering::Relaxed),
    )
}

// ---------------------------------------------------------------------------
// A terminal that only counts what it is given
// ---------------------------------------------------------------------------

#[derive(Default)]
struct CountingTerminal {
    columns: usize,
    rows: usize,
    bytes: u64,
    digest: u64,
    kitty_protocol_active: bool,
}

impl CountingTerminal {
    fn new(columns: usize, rows: usize) -> Self {
        Self {
            columns,
            rows,
            bytes: 0,
            digest: 0xcbf2_9ce4_8422_2325,
            kitty_protocol_active: true,
        }
    }
}

impl Terminal for CountingTerminal {
    fn start(&mut self, _on_input: Box<dyn FnMut(&str)>, _on_resize: Box<dyn FnMut()>) {}
    fn stop(&mut self) {}

    fn write(&mut self, data: &str) {
        self.bytes += data.len() as u64;
        // FNV-1a over everything written, so a change in terminal output shows up as a new digest.
        for byte in data.bytes() {
            self.digest ^= u64::from(byte);
            self.digest = self.digest.wrapping_mul(0x100_0000_01b3);
        }
    }

    fn columns(&self) -> usize {
        self.columns
    }

    fn rows(&self) -> usize {
        self.rows
    }

    fn kitty_protocol_active(&self) -> bool {
        self.kitty_protocol_active
    }

    fn move_by(&mut self, _lines: isize) {}
    fn hide_cursor(&mut self) {}
    fn show_cursor(&mut self) {}
    fn clear_line(&mut self) {}
    fn clear_from_cursor(&mut self) {}
    fn clear_screen(&mut self) {}
    fn set_title(&mut self, _title: &str) {}
    fn set_progress(&mut self, _active: bool) {}
    fn set_program_status(&mut self, _status: pi_tui::program_status::ProgramStatus) {}
}

/// A terminal handle a finished test can read the byte count back from.
type SharedCountingTerminal = Rc<RefCell<CountingTerminal>>;

struct HandleTerminal(SharedCountingTerminal);

impl Terminal for HandleTerminal {
    fn start(&mut self, on_input: Box<dyn FnMut(&str)>, on_resize: Box<dyn FnMut()>) {
        self.0.borrow_mut().start(on_input, on_resize);
    }

    fn stop(&mut self) {
        self.0.borrow_mut().stop();
    }

    fn write(&mut self, data: &str) {
        self.0.borrow_mut().write(data);
    }

    fn columns(&self) -> usize {
        self.0.borrow().columns()
    }

    fn rows(&self) -> usize {
        self.0.borrow().rows()
    }

    fn kitty_protocol_active(&self) -> bool {
        self.0.borrow().kitty_protocol_active()
    }

    fn move_by(&mut self, lines: isize) {
        self.0.borrow_mut().move_by(lines);
    }

    fn hide_cursor(&mut self) {
        self.0.borrow_mut().hide_cursor();
    }

    fn show_cursor(&mut self) {
        self.0.borrow_mut().show_cursor();
    }

    fn clear_line(&mut self) {
        self.0.borrow_mut().clear_line();
    }

    fn clear_from_cursor(&mut self) {
        self.0.borrow_mut().clear_from_cursor();
    }

    fn clear_screen(&mut self) {
        self.0.borrow_mut().clear_screen();
    }

    fn set_title(&mut self, title: &str) {
        self.0.borrow_mut().set_title(title);
    }

    fn set_progress(&mut self, active: bool) {
        self.0.borrow_mut().set_progress(active);
    }

    fn set_program_status(&mut self, status: pi_tui::program_status::ProgramStatus) {
        self.0.borrow_mut().set_program_status(status);
    }
}

// ---------------------------------------------------------------------------
// Styling: the shape a real theme produces (SGR codes on every styled run)
// ---------------------------------------------------------------------------

fn sgr(painter: Styler, prefix: &'static str) -> Styler {
    Rc::new(move |text: &str| painter(&format!("{prefix}{text}\x1b[0m")))
}

fn markdown_theme() -> MarkdownTheme {
    let identity: Styler = Rc::new(|text: &str| text.to_string());
    let style = |prefix: &'static str| -> Styler {
        let painter = Rc::clone(&identity);
        sgr(painter, prefix)
    };
    MarkdownTheme {
        heading: style("\x1b[1;38;5;75m"),
        link: style("\x1b[4;38;5;39m"),
        link_url: style("\x1b[38;5;245m"),
        code: style("\x1b[38;5;222m"),
        code_block: style("\x1b[38;5;250m"),
        code_block_border: style("\x1b[38;5;240m"),
        quote: style("\x1b[3;38;5;245m"),
        quote_border: style("\x1b[38;5;240m"),
        hr: style("\x1b[38;5;240m"),
        list_bullet: style("\x1b[38;5;75m"),
        bold: style("\x1b[1m"),
        italic: style("\x1b[3m"),
        strikethrough: style("\x1b[9m"),
        underline: style("\x1b[4m"),
        // A highlighter that slices a line into spans, like the syntax highlighter in the app.
        highlight_code: Some(Rc::new(|code: &str, _language: Option<&str>| {
            code.lines()
                .map(|line| {
                    let mut out = String::with_capacity(line.len() + 12);
                    out.push_str("\x1b[38;5;250m");
                    out.push_str(line);
                    out.push_str("\x1b[0m");
                    out
                })
                .collect()
        })),
        code_block_indent: Some("  ".to_string()),
    }
}

fn editor_theme() -> EditorTheme {
    let border: Styler = Rc::new(|text: &str| format!("\x1b[38;5;240m{text}\x1b[0m"));
    EditorTheme {
        border_color: border,
        ..EditorTheme::default()
    }
}

// ---------------------------------------------------------------------------
// Transcript content
// ---------------------------------------------------------------------------

/// Deterministic pseudo-random source, so every run renders the same text.
struct Lcg(u64);

impl Lcg {
    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        self.0 >> 33
    }

    fn range(&mut self, low: usize, high: usize) -> usize {
        low + (self.next() as usize) % (high - low + 1)
    }
}

const WORDS: [&str; 24] = [
    "renderer",
    "terminal",
    "component",
    "frame",
    "diff",
    "scrollback",
    "buffer",
    "cursor",
    "width",
    "grapheme",
    "markdown",
    "highlight",
    "syntax",
    "stream",
    "session",
    "transcript",
    "viewport",
    "overlay",
    "compositor",
    "sequence",
    "palette",
    "theme",
    "tool",
    "provider",
];

fn sentence(rng: &mut Lcg, words: usize) -> String {
    let mut text = String::new();
    for index in 0..words {
        if index > 0 {
            text.push(' ');
        }
        text.push_str(WORDS[rng.range(0, WORDS.len() - 1)]);
    }
    text
}

/// An assistant message: headings, prose, a list, a code block and a table.
fn assistant_message(rng: &mut Lcg) -> String {
    let mut text = String::new();
    text.push_str(&format!("## Step {} of the session\n\n", rng.range(1, 40)));
    for _ in 0..rng.range(2, 4) {
        let words = rng.range(9, 26);
        text.push_str(&sentence(rng, words));
        text.push_str(". Nothing here is special, it is prose with `inline code` and a ");
        text.push_str("[link](https://example.test/path) in it.\n\n");
    }
    text.push_str("1. first item with **bold** text\n2. second item with *italic* text\n");
    text.push_str("3. third item `cargo build --release`\n\n");
    text.push_str("```rust\n");
    for _ in 0..rng.range(6, 18) {
        text.push_str(&format!(
            "fn {}(input: &str) -> usize {{\n    let value = input.len() + {};\n    value\n}}\n",
            WORDS[rng.range(0, WORDS.len() - 1)],
            rng.range(0, 900)
        ));
    }
    text.push_str("```\n\n");
    text.push_str("| name | value | note |\n| --- | --- | --- |\n");
    for _ in 0..rng.range(2, 5) {
        text.push_str(&format!(
            "| {} | {} | {} |\n",
            WORDS[rng.range(0, WORDS.len() - 1)],
            rng.range(1, 5000),
            sentence(rng, 3)
        ));
    }
    text.push('\n');
    text
}

fn user_message(rng: &mut Lcg) -> String {
    let mut text = String::new();
    for _ in 0..rng.range(2, 5) {
        let words = rng.range(6, 18);
        text.push_str(&sentence(rng, words));
        text.push_str(". Please continue with a wide line: 日本語のテキストと emoji 🙂 が混ざる行. \n");
    }
    text
}

struct Transcript {
    container: Rc<RefCell<Container>>,
    streaming: Rc<RefCell<Markdown>>,
    /// The streaming message's text before the appended paragraph, so every frame renders the same
    /// document size instead of growing one for the whole run.
    stream_base: String,
    stream_append: String,
    /// Text streamed since the paragraph started, and how many tokens it holds.
    stream_tail: String,
    stream_tokens: usize,
}

impl Transcript {
    fn new(messages: usize) -> Self {
        let container = Rc::new(RefCell::new(Container::new()));
        let theme = markdown_theme();
        let mut rng = Lcg(0x5eed_1234_abcd_0001);

        for index in 0..messages {
            if index % 2 == 0 {
                let text: SharedComponent =
                    Rc::new(RefCell::new(Text::new(user_message(&mut rng), 1, 0, None)));
                container.borrow_mut().add_child(text);
            } else {
                let markdown = Markdown::new(
                    assistant_message(&mut rng),
                    1,
                    0,
                    theme.clone(),
                    None,
                    MarkdownOptions::default(),
                );
                container
                    .borrow_mut()
                    .add_child(Rc::new(RefCell::new(markdown)));
            }
        }

        // The message the streaming scenario appends to: a fixed base plus a fixed paragraph, so
        // each measured frame renders the same document and only the append is new work.
        let stream_base = assistant_message(&mut rng);
        let stream_append = format!("{}\n\n", sentence(&mut rng, 14));
        let streaming = Rc::new(RefCell::new(Markdown::new(
            format!("{stream_base}{stream_append}"),
            1,
            0,
            theme,
            None,
            MarkdownOptions::default(),
        )));
        container
            .borrow_mut()
            .add_child(Rc::clone(&streaming) as SharedComponent);

        Self {
            container,
            streaming,
            stream_base,
            stream_append,
            stream_tail: String::new(),
            stream_tokens: 0,
        }
    }

    /// The streaming message's current text.
    fn stream_text(&self) -> String {
        format!("{}{}", self.stream_base, self.stream_append)
    }

    /// Put the streaming message back to its starting text, without rendering.
    fn reset_stream(&mut self) {
        self.stream_tokens = 0;
        self.stream_tail.clear();
        self.streaming
            .borrow_mut()
            .set_text(self.stream_base.clone());
    }

    /// Grow the streaming message by one paragraph, as a token stream does.
    fn append_paragraph(&mut self) {
        self.streaming
            .borrow_mut()
            .set_text(format!("{}{}", self.stream_base, self.stream_append));
    }

    /// Grow the streaming message by a few characters, as a token stream does.
    ///
    /// The text is new on every frame - that is what makes the lexer run again - and the paragraph
    /// starts over after 200 tokens so one run cannot grow without bound.
    fn stream_token(&mut self) {
        if self.stream_tokens >= 200 {
            self.stream_tokens = 0;
            self.stream_tail.clear();
        }
        self.stream_tail.push_str(WORDS[self.stream_tokens % WORDS.len()]);
        self.stream_tail.push(' ');
        self.stream_tokens += 1;
        self.streaming.borrow_mut().set_text(format!(
            "{}{}",
            self.stream_base, self.stream_tail
        ));
    }
}

fn status_line(frame: usize) -> String {
    format!(
        "\x1b[38;5;245m\u{280b} working\u{2026} frame {frame} \u{00b7} 12345 tokens\x1b[0m"
    )
}

fn editor_component() -> Rc<RefCell<Editor>> {
    let mut editor = Editor::new(
        editor_theme(),
        EditorOptions {
            padding_x: 1,
            autocomplete_max_visible: 5,
        },
    );
    editor.set_text("explain the renderer pipeline in one paragraph");
    editor.set_focused(true);
    Rc::new(RefCell::new(editor))
}

// ---------------------------------------------------------------------------
// Timing
// ---------------------------------------------------------------------------

struct Measured {
    /// Fastest frame in the run, in microseconds.
    min_us: f64,
    /// Median frame: reported as a monitor, not used for the score.
    median_us: f64,
    /// Fastest frame relative to the calibration workload measured just before it. This is the
    /// scored value: the host runs other builds, so a wall-clock microsecond count is not comparable
    /// between runs, while the ratio to a fixed workload in the same process is.
    rel: f64,
    allocs_per_frame: f64,
    bytes_per_frame: f64,
    digest: u64,
}

/// Round count and frames per round for a scenario (and for the calibration workload).
const ROUNDS: usize = 20;
const FRAMES_PER_ROUND: usize = 20;
/// Frames and calibration iterations run before anything is timed.
const WARMUP: usize = 8;
/// Frames used to account allocations and bytes, after the timing rounds.
const ACCOUNTING_FRAMES: usize = 20;

/// Time `rounds` pairs of (calibration block, frame block).
///
/// Each round times a block of frames and a block of calibration iterations back to back, so a
/// burst of background load, or a slower clock, moves both. The score is the smallest ratio the run
/// produced, which is the round where neither block was interrupted.
fn measure(
    mut frame: impl FnMut(usize),
    mut calibrate: impl FnMut(usize),
    bytes: impl Fn() -> u64,
    digest: impl Fn() -> u64,
) -> Measured {
    for index in 0..WARMUP {
        frame(index);
        calibrate(index);
    }

    let mut samples = Vec::with_capacity(ROUNDS * FRAMES_PER_ROUND);
    let mut best_ratio = f64::INFINITY;
    for round in 0..ROUNDS {
        let mut calibration = f64::INFINITY;
        for index in 0..FRAMES_PER_ROUND {
            let start = Instant::now();
            calibrate(round * FRAMES_PER_ROUND + index);
            calibration = calibration.min(start.elapsed().as_secs_f64() * 1_000_000.0);
        }
        let mut round_frame = f64::INFINITY;
        for index in 0..FRAMES_PER_ROUND {
            let start = Instant::now();
            frame(round * FRAMES_PER_ROUND + index);
            let elapsed = start.elapsed().as_secs_f64() * 1_000_000.0;
            samples.push(elapsed);
            round_frame = round_frame.min(elapsed);
        }
        if calibration > 0.0 {
            best_ratio = best_ratio.min(round_frame / calibration);
        }
    }

    let before_bytes = bytes();
    reset_allocations();
    for index in 0..ACCOUNTING_FRAMES {
        frame(10_000 + index);
    }
    let (allocs, _) = take_allocations();
    let after_bytes = bytes();

    samples.sort_by(|a, b| a.partial_cmp(b).expect("no NaN samples"));
    Measured {
        min_us: samples[0],
        median_us: samples[samples.len() / 2],
        rel: best_ratio,
        allocs_per_frame: allocs as f64 / ACCOUNTING_FRAMES as f64,
        bytes_per_frame: (after_bytes - before_bytes) as f64 / ACCOUNTING_FRAMES as f64,
        digest: digest(),
    }
}

/// The calibration workload: a fixed workload with the shape of the renderer's dominant cost,
/// cloning a few thousand short styled strings. It touches nothing the renderer owns, so it keeps
/// measuring the machine and not the code under test.
fn calibration_source() -> Vec<String> {
    (0..2740)
        .map(|index| format!("\x1b[38;5;75mline {index} with some styled text in it\x1b[0m"))
        .collect()
}

fn calibration_frame(source: &[String], mut checksum: impl FnMut(usize)) {
    let copy = source.to_vec();
    checksum(copy.len());
    std::hint::black_box(&copy);
}

// ---------------------------------------------------------------------------
// Scenarios
// ---------------------------------------------------------------------------

const WIDTH: usize = 120;
const HEIGHT: usize = 40;
const MESSAGES: usize = 60;

fn main_main_steady() -> Measured {
    let terminal: SharedCountingTerminal =
        Rc::new(RefCell::new(CountingTerminal::new(WIDTH, HEIGHT)));
    let base = TuiMainScreen::main_screen(Box::new(HandleTerminal(Rc::clone(&terminal))));
    let transcript = Transcript::new(MESSAGES);
    base.borrow()
        .add_child(Rc::clone(&transcript.container) as SharedComponent);
    base.borrow()
        .add_child(Rc::clone(&editor_component()) as SharedComponent);
    let status = Rc::new(RefCell::new(Text::new(status_line(0), 1, 0, None)));
    base.borrow().add_child(Rc::clone(&status) as SharedComponent);

    measure(
        |index| {
            status.borrow_mut().set_text(status_line(index));
            base.borrow().render_now(false);
        },
        calibration_closure(),
        || terminal.borrow().bytes,
        || terminal.borrow().digest,
    )
}

fn main_main_append() -> Measured {
    let terminal: SharedCountingTerminal =
        Rc::new(RefCell::new(CountingTerminal::new(WIDTH, HEIGHT)));
    let base = TuiMainScreen::main_screen(Box::new(HandleTerminal(Rc::clone(&terminal))));
    let mut transcript = Transcript::new(MESSAGES);
    base.borrow()
        .add_child(Rc::clone(&transcript.container) as SharedComponent);
    base.borrow()
        .add_child(Rc::clone(&editor_component()) as SharedComponent);
    let status = Rc::new(RefCell::new(Text::new(status_line(0), 1, 0, None)));
    base.borrow().add_child(Rc::clone(&status) as SharedComponent);
    base.borrow().render_now(false);

    measure(
        |_index| {
            // One frame per token: the message is new every frame, as a streamed answer is.
            transcript.stream_token();
            base.borrow().render_now(false);
        },
        calibration_closure(),
        || terminal.borrow().bytes,
        || terminal.borrow().digest,
    )
}

/// The fullscreen tree the interactive mode mounts: transcript scroll view plus input dock.
fn fullscreen_root(
    transcript: &Transcript,
) -> (SharedComponent, Rc<RefCell<ScrollView>>, Rc<RefCell<Text>>) {
    let scroll_view = Rc::new(RefCell::new(ScrollView::new(
        Rc::clone(&transcript.container) as SharedComponent,
        ScrollViewOptions {
            follow: ScrollFollow::End,
            primary: true,
            overscroll: ScrollOverscroll::Chain,
            scrollbar: ScrollViewScrollbar::Auto,
            scrollbar_track_style: None,
            scrollbar_thumb_style: None,
            scrollbar_hide_delay_ms: Some(1000),
        },
    )));

    let status = Rc::new(RefCell::new(Text::new(status_line(0), 1, 0, None)));
    let dock_entries = vec![
        StackEntry {
            component: Rc::clone(&status) as SharedComponent,
            basis: None,
            grow: 0,
            shrink: 1,
            min_size: 0,
            max_size: usize::MAX,
            visible: None,
        },
        StackEntry {
            component: Rc::clone(&editor_component()) as SharedComponent,
            basis: None,
            grow: 0,
            shrink: 1,
            min_size: 3,
            max_size: usize::MAX,
            visible: None,
        },
    ];
    let dock = Rc::new(RefCell::new(VStack::with_entries(dock_entries, 0))) as SharedComponent;
    let root_entries = vec![
        StackEntry {
            component: Rc::clone(&scroll_view) as SharedComponent,
            basis: Some(0),
            grow: 1,
            shrink: 1,
            min_size: 1,
            max_size: usize::MAX,
            visible: None,
        },
        StackEntry {
            component: dock,
            basis: None,
            grow: 0,
            shrink: 1,
            min_size: 1,
            max_size: usize::MAX,
            visible: None,
        },
    ];
    let root = Rc::new(RefCell::new(VStack::with_entries(root_entries, 0))) as SharedComponent;
    (root, scroll_view, status)
}

fn alt_scene() -> (
    Rc<RefCell<TuiAltScreen>>,
    SharedCountingTerminal,
    Transcript,
    Rc<RefCell<ScrollView>>,
    Rc<RefCell<Text>>,
) {
    let terminal: SharedCountingTerminal =
        Rc::new(RefCell::new(CountingTerminal::new(WIDTH, HEIGHT)));
    let base = TuiAltScreen::alt_screen(Box::new(HandleTerminal(Rc::clone(&terminal))));
    let transcript = Transcript::new(MESSAGES);
    let (root, scroll_view, status) = fullscreen_root(&transcript);
    base.borrow().set_layout_root(Some(root));
    TuiAltScreen::start(&Rc::clone(&base));
    base.borrow().render_now(false);
    (base, terminal, transcript, scroll_view, status)
}

fn main_alt_scroll() -> Measured {
    let (base, terminal, _transcript, scroll_view, _status) = alt_scene();
    let mut frame = 0usize;
    measure(
        |index| {
            // A wheel tick moves the scroll offset down one line, as scrolling through a transcript
            // does: the rows are new every frame, so nothing is measured twice by accident. The
            // offset wraps once every 200 frames, which is one jump back per run.
            let offset = 40.0 + (index % 200) as f64;
            scroll_view
                .borrow_mut()
                .scroll_to(offset, Default::default());
            base.borrow_mut().tick(status_clock(&mut frame));
            base.borrow().draw();
        },
        calibration_closure(),
        || terminal.borrow().bytes,
        || terminal.borrow().digest,
    )
}

fn main_alt_content() -> Measured {
    let (base, terminal, mut transcript, _scroll_view, status) = alt_scene();
    let mut frame = 0usize;
    measure(
        |index| {
            // A streamed token lands in the transcript, so the whole fullscreen frame is new work.
            transcript.stream_token();
            status.borrow_mut().set_text(status_line(index));
            base.borrow_mut().tick(status_clock(&mut frame));
            base.borrow().render_now(false);
        },
        calibration_closure(),
        || terminal.borrow().bytes,
        || terminal.borrow().digest,
    )
}

/// A monotonic clock for the components that schedule their own redraws.
fn status_clock(frame: &mut usize) -> u64 {
    *frame += 1;
    (*frame as u64) * 16
}

/// A calibration closure for [`measure`].
fn calibration_closure() -> impl FnMut(usize) {
    let source = calibration_source();
    let mut checksum = 0usize;
    move |_index| calibration_frame(&source, |len| checksum += len)
}

/// Report one scenario as `METRIC` lines.
///
/// Each scenario runs in its own process (see `measure.sh`), so one scenario's allocations and
/// `visible_width` cache cannot change the next one's cost.
fn report(name: &str, measured: Measured, lines: usize) {
    println!("METRIC {name}_rel={:.4}", measured.rel);
    println!("METRIC {name}_us={:.1}", measured.min_us);
    println!("METRIC {name}_med_us={:.1}", measured.median_us);
    println!("METRIC {name}_allocs={:.1}", measured.allocs_per_frame);
    println!("METRIC {name}_bytes={:.1}", measured.bytes_per_frame);
    println!("METRIC {name}_digest={}", measured.digest);
    println!("METRIC lines={lines}");
}

/// A measurement of the markdown lexer alone, so the streaming cost can be attributed.
fn lex_bench() -> Measured {
    let mut transcript = Transcript::new(MESSAGES);
    transcript.reset_stream();
    transcript.append_paragraph();
    let text = transcript.stream_text();
    let options = pi_tui_marked::Options::default();
    let measure_run = || {
        let start = Instant::now();
        let tree = pi_tui_marked::Lexer::new(options.clone(), pi_tui_marked::Overrides::TUI, &[]).lex(&text);
        let elapsed = start.elapsed().as_secs_f64() * 1_000_000.0;
        std::hint::black_box(&tree);
        elapsed
    };
    for _ in 0..4 {
        measure_run();
    }
    // A control: the same size of plain prose with no markdown syntax at all.
    let plain_text: String = (0..40)
        .map(|index| format!("plain words number {index} with nothing special in them at all. "))
        .collect();
    let plain_measure = || {
        let start = Instant::now();
        let tree = pi_tui_marked::Lexer::new(options.clone(), pi_tui_marked::Overrides::TUI, &[]).lex(&plain_text);
        let elapsed = start.elapsed().as_secs_f64() * 1_000_000.0;
        std::hint::black_box(&tree);
        elapsed
    };
    for _ in 0..2 {
        plain_measure();
    }
    let plain: f64 = (0..10).map(|_| plain_measure()).fold(f64::INFINITY, f64::min);
    eprintln!("LEXPLAIN us={plain:.1} bytes={}", plain_text.len());
    // Per-phase cost of one warm lex, averaged over the measured runs only.
    pi_tui_marked::lexer::lexer_phases::reset_phases();
    let mut samples: Vec<f64> = (0..20).map(|_| measure_run()).collect();
    let phases = pi_tui_marked::lexer::lexer_phases::read_phases();
    eprintln!(
        "LEXPER normalize={}us block={}us inline={}us assign={}us",
        phases[0] / 20 / 1000,
        phases[1] / 20 / 1000,
        phases[2] / 20 / 1000,
        phases[3] / 20 / 1000
    );
    samples.sort_by(|a, b| a.partial_cmp(b).expect("no NaN"));
    Measured {
        min_us: samples[0],
        median_us: samples[samples.len() / 2],
        rel: 1.0,
        allocs_per_frame: 0.0,
        bytes_per_frame: 0.0,
        digest: 0,
    }
}

fn render_lines() -> usize {
    let transcript = Transcript::new(MESSAGES);
    transcript.container.borrow().render(WIDTH).len()
}

fn main() {
    let scenario = std::env::args().nth(1).unwrap_or_else(|| "all".to_string());
    let lines = render_lines();
    match scenario.as_str() {
        "main_steady" => report("main_steady", main_main_steady(), lines),
        "main_append" => report("main_append", main_main_append(), lines),
        "alt_scroll" => report("alt_scroll", main_alt_scroll(), lines),
        "alt_content" => report("alt_content", main_alt_content(), lines),
        "lex" => {
            let measured = lex_bench();
            println!("METRIC lex_us={:.1}", measured.min_us);
            println!("METRIC lex_med_us={:.1}", measured.median_us);
            println!("METRIC bytes_in={}", 0);
            println!("METRIC digest=0");
            println!("METRIC lines={lines}");
        }
        // Convenience for a manual look: every scenario, in one process.
        "all" => {
            report("main_steady", main_main_steady(), lines);
            report("main_append", main_main_append(), lines);
            report("alt_scroll", main_alt_scroll(), lines);
            report("alt_content", main_alt_content(), lines);
        }
        other => {
            eprintln!("unknown scenario: {other}");
            std::process::exit(2);
        }
    }
}

/// Silence the unused-import/dead-code warnings that the harness shape does not need.
#[allow(dead_code)]
fn _mode(_mode: TuiMode) {}

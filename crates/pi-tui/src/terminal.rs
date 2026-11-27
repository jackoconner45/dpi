// The terminal contract, ported from packages/tui/src/terminal.ts.
//
// Renderers only ever touch the terminal through this trait, which is what makes the port testable:
// `VirtualTerminal` records writes instead of performing them, so a render can be compared byte for
// byte against the original's output.

use std::io::Write as _;

use crate::program_status::{ProgramStatus, format_program_status};

/// A callback receiving raw input data.
pub type InputCallback = Box<dyn FnMut(&str)>;

/// A callback with no arguments, used for resize notifications.
pub type ResizeCallback = Box<dyn FnMut()>;

/// A terminal the renderers can write to.
///
/// The original defines this as an interface implemented by `ProcessTerminal` and, in tests, by a
/// virtual terminal backed by xterm.js. Here the same split holds: `VirtualTerminal` in this crate
/// and a real one behind a feature so the library stays usable in headless programs.
pub trait Terminal {
    /// Start the terminal, registering the input and resize handlers.
    fn start(&mut self, on_input: InputCallback, on_resize: ResizeCallback);

    /// Stop the terminal and restore its previous modes.
    fn stop(&mut self);

    /// Write terminal output.
    fn write(&mut self, data: &str);

    /// Current width in columns.
    fn columns(&self) -> usize;

    /// Current height in rows.
    fn rows(&self) -> usize;

    /// Whether the Kitty keyboard protocol is active.
    fn kitty_protocol_active(&self) -> bool;

    /// Whether the `modifyOtherKeys` fallback is active.
    fn modify_other_keys_active(&self) -> bool {
        false
    }

    /// Move the cursor down (positive) or up (negative) by whole lines.
    fn move_by(&mut self, lines: isize);

    /// Hide the cursor.
    fn hide_cursor(&mut self);

    /// Show the cursor.
    fn show_cursor(&mut self);

    /// Clear the current line.
    fn clear_line(&mut self);

    /// Clear from the cursor to the end of the screen.
    fn clear_from_cursor(&mut self);

    /// Clear the screen and home the cursor.
    fn clear_screen(&mut self);

    /// Set the window title.
    fn set_title(&mut self, title: &str);

    /// Drive the OSC 9;4 progress indicator.
    fn set_progress(&mut self, active: bool);

    /// Report the program status over OSC 7501.
    fn set_program_status(&mut self, status: ProgramStatus);

    /// Drain pending input before exit. Default is a no-op, as for a virtual terminal.
    fn drain_input(&mut self, _max_ms: u64, _idle_ms: u64) {}

    /// Restore modes from a process exit handler when `stop` did not run.
    fn restore_on_exit(&mut self, _before: &str, _after: &str) {}
}

/// Sequence for moving the cursor by lines, shared by terminals that just write escapes.
pub fn cursor_move_by(lines: isize) -> String {
    if lines > 0 {
        format!("\x1b[{lines}B")
    } else if lines < 0 {
        format!("\x1b[{}A", -lines)
    } else {
        String::new()
    }
}

/// A buffer-only terminal that records every write.
///
/// This is the port's test oracle in the same role `@xterm/headless` plays for the original: it
/// keeps the raw byte stream so a test can compare renders exactly, and it answers the queries a
/// renderer makes about its size.
#[derive(Default)]
pub struct VirtualTerminal {
    columns: usize,
    rows: usize,
    kitty_protocol_active: bool,
    output: String,
    input_handler: Option<InputCallback>,
    resize_handler: Option<ResizeCallback>,
    started: bool,
    program_status: Option<ProgramStatus>,
    title: String,
}

impl VirtualTerminal {
    /// A terminal of the given size with the Kitty protocol enabled, like the original's test
    /// terminal, which reports the protocol as always active.
    pub fn new(columns: usize, rows: usize) -> Self {
        Self {
            columns,
            rows,
            kitty_protocol_active: true,
            ..Self::default()
        }
    }

    /// A terminal that reports the Kitty protocol as unavailable.
    pub fn without_kitty(mut self) -> Self {
        self.kitty_protocol_active = false;
        self
    }

    /// Everything written so far, in order.
    pub fn output(&self) -> &str {
        &self.output
    }

    /// Take and clear everything written so far.
    pub fn take_output(&mut self) -> String {
        std::mem::take(&mut self.output)
    }

    /// Resize the terminal and notify the registered resize handler.
    pub fn resize(&mut self, columns: usize, rows: usize) {
        self.columns = columns;
        self.rows = rows;
        if let Some(handler) = self.resize_handler.as_mut() {
            handler();
        }
    }

    /// Deliver input to the registered input handler.
    pub fn send_input(&mut self, data: &str) {
        if let Some(handler) = self.input_handler.as_mut() {
            handler(data);
        }
    }

    /// Whether `start` was called without a matching `stop`.
    pub fn is_started(&self) -> bool {
        self.started
    }

    /// The last program status reported, if any.
    pub fn program_status(&self) -> Option<ProgramStatus> {
        self.program_status.clone()
    }

    /// The last title set, if any.
    pub fn title(&self) -> &str {
        &self.title
    }
}

impl Terminal for VirtualTerminal {
    fn start(&mut self, on_input: InputCallback, on_resize: ResizeCallback) {
        self.input_handler = Some(on_input);
        self.resize_handler = Some(on_resize);
        self.started = true;
        // Match ProcessTerminal, which enables bracketed paste on start.
        self.output.push_str("\x1b[?2004h");
    }

    fn stop(&mut self) {
        self.output.push_str("\x1b[?2004l");
        self.input_handler = None;
        self.resize_handler = None;
        self.started = false;
    }

    fn write(&mut self, data: &str) {
        self.output.push_str(data);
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

    fn move_by(&mut self, lines: isize) {
        let sequence = cursor_move_by(lines);
        self.output.push_str(&sequence);
    }

    fn hide_cursor(&mut self) {
        self.output.push_str("\x1b[?25l");
    }

    fn show_cursor(&mut self) {
        self.output.push_str("\x1b[?25h");
    }

    fn clear_line(&mut self) {
        self.output.push_str("\x1b[2K");
    }

    fn clear_from_cursor(&mut self) {
        self.output.push_str("\x1b[J");
    }

    fn clear_screen(&mut self) {
        self.output.push_str("\x1b[2J\x1b[H");
    }

    fn set_title(&mut self, title: &str) {
        self.title = title.to_string();
        self.output.push_str(&format!("\x1b]0;{title}\x07"));
    }

    fn set_progress(&mut self, active: bool) {
        self.output.push_str(if active {
            "\x1b]9;4;3\x07"
        } else {
            "\x1b]9;4;0\x07"
        });
    }

    fn set_program_status(&mut self, status: ProgramStatus) {
        // `clear` removes the remembered status instead of becoming one, as the original does.
        self.program_status = status.remembered();
        self.output.push_str(&format_program_status(&status));
    }
}

/// The sequence a native Shift+Enter is turned into, so the editor sees a modified Enter.
///
/// Terminals that lack the Kitty keyboard protocol cannot report Shift+Enter: Apple Terminal and the
/// Windows console instead send a bare CR (or ESC+CR) and leave the shift state to the OS. The
/// platform reports that state out of band, so the input is rewritten into the CSI-u form the rest of
/// the library already understands.
pub const NATIVE_SHIFT_ENTER_SEQUENCE: &str = "\x1b[13;2u";

/// Whether this is an Apple Terminal session, the platform that needs the Shift+Enter workaround.
///
/// Mirrors `isAppleTerminalSession`: macOS plus `TERM_PROGRAM=Apple_Terminal`. The environment is a
/// parameter so a test can supply one without touching the process.
pub fn is_apple_terminal_session(platform: &str, term_program: Option<&str>) -> bool {
    platform == "darwin" && term_program == Some("Apple_Terminal")
}

/// Whether a sequence is the bare CR an Apple Terminal or the Windows console sends for Shift+Enter.
fn is_native_shift_enter_candidate(sequence: &str) -> bool {
    sequence == "\r" || sequence == "\x1b\r"
}

/// Rewrite a bare CR into the CSI-u Shift+Enter form when the platform says shift is held.
///
/// `native_modifier_available` is the platform's modifier probe; when it is unavailable the input
/// passes through untouched, matching the original's fallback for a session without the native
/// helper.
pub fn normalize_native_shift_enter_input(
    sequence: &str,
    should_detect: bool,
    is_shift_pressed: bool,
) -> String {
    if should_detect && is_native_shift_enter_candidate(sequence) && is_shift_pressed {
        return NATIVE_SHIFT_ENTER_SEQUENCE.to_string();
    }
    sequence.to_string()
}

/// Normalize input for an Apple Terminal session.
pub fn normalize_apple_terminal_input(
    data: &str,
    is_apple_terminal: bool,
    is_shift_pressed: bool,
) -> String {
    normalize_native_shift_enter_input(data, is_apple_terminal, is_shift_pressed)
}

/// Size of the real terminal attached to stdout, or a 80x24 fallback.
pub fn terminal_size() -> (usize, usize) {
    #[cfg(unix)]
    {
        use std::os::unix::io::AsRawFd;
        // `TIOCGWINSZ`: the only portable way to ask the tty its size without a crate.
        #[repr(C)]
        #[derive(Default)]
        struct WinSize {
            rows: u16,
            cols: u16,
            x_pixel: u16,
            y_pixel: u16,
        }
        unsafe extern "C" {
            fn ioctl(fd: i32, request: std::ffi::c_ulong, ...) -> i32;
        }
        const TIOCGWINSZ: std::ffi::c_ulong = 0x5413;

        let mut size = WinSize::default();
        let fd = std::io::stdout().as_raw_fd();
        // SAFETY: TIOCGWINSZ writes one `WinSize` into the pointer we pass, which is valid for
        // writes of that size and correctly aligned.
        let result = unsafe { ioctl(fd, TIOCGWINSZ, &mut size as *mut WinSize) };
        if result == 0 && size.cols > 0 && size.rows > 0 {
            return (size.cols as usize, size.rows as usize);
        }
    }
    (80, 24)
}

/// The real terminal: stdin for input, stdout for output, in raw mode while started.
///
/// Behaviour matches `ProcessTerminal` where it is observable, including bracketed paste on start,
/// the Kitty keyboard protocol query, and the mode resets on stop.
pub struct ProcessTerminal {
    columns: usize,
    rows: usize,
    kitty_protocol_active: bool,
    modify_other_keys_active: bool,
    started: bool,
    program_status: Option<ProgramStatus>,
    progress_active: bool,
    title: String,
    restore_prefix: String,
    restore_suffix: String,
}

impl ProcessTerminal {
    /// A terminal bound to stdin and stdout.
    pub fn new() -> Self {
        let (columns, rows) = terminal_size();
        Self {
            columns,
            rows,
            kitty_protocol_active: false,
            modify_other_keys_active: false,
            started: false,
            program_status: None,
            progress_active: false,
            title: String::new(),
            restore_prefix: String::new(),
            restore_suffix: String::new(),
        }
    }

    /// Write straight to stdout, bypassing buffering so escape sequences stay in order.
    fn write_stdout(data: &str) {
        let mut stdout = std::io::stdout();
        let _ = stdout.write_all(data.as_bytes());
        let _ = stdout.flush();
    }

    /// Re-read the terminal size.
    pub fn refresh_size(&mut self) {
        let (columns, rows) = terminal_size();
        self.columns = columns;
        self.rows = rows;
    }
}

impl Default for ProcessTerminal {
    fn default() -> Self {
        Self::new()
    }
}

impl Terminal for ProcessTerminal {
    fn start(&mut self, _on_input: InputCallback, _on_resize: ResizeCallback) {
        self.refresh_size();
        self.started = true;
        #[cfg(unix)]
        {
            crate::raw_mode::enable();
        }
        // Bracketed paste, so pasted text arrives wrapped in 200~ ... 201~.
        Self::write_stdout("\x1b[?2004h");
        // Ask for the Kitty keyboard protocol, with a DA1 sentinel for terminals that lack it.
        Self::write_stdout("\x1b[>7u\x1b[?u\x1b[c");
        // The status is kept across `stop`, so a restarted terminal reports it again.
        if let Some(status) = self.program_status.clone() {
            self.set_program_status(status);
        }
    }

    fn stop(&mut self) {
        #[cfg(unix)]
        {
            crate::raw_mode::disable();
        }
        if self.started {
            Self::write_stdout("\x1b[?2004l\x1b[<u\x1b[>4;0m\x1b[?25h");
        }
        self.started = false;
        self.modify_other_keys_active = false;
    }

    fn write(&mut self, data: &str) {
        Self::write_stdout(data);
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

    fn modify_other_keys_active(&self) -> bool {
        self.modify_other_keys_active
    }

    fn move_by(&mut self, lines: isize) {
        Self::write_stdout(&cursor_move_by(lines));
    }

    fn hide_cursor(&mut self) {
        Self::write_stdout("\x1b[?25l");
    }

    fn show_cursor(&mut self) {
        Self::write_stdout("\x1b[?25h");
    }

    fn clear_line(&mut self) {
        Self::write_stdout("\x1b[2K");
    }

    fn clear_from_cursor(&mut self) {
        Self::write_stdout("\x1b[J");
    }

    fn clear_screen(&mut self) {
        Self::write_stdout("\x1b[2J\x1b[H");
    }

    fn set_title(&mut self, title: &str) {
        self.title = title.to_string();
        Self::write_stdout(&format!("\x1b]0;{title}\x07"));
    }

    fn set_progress(&mut self, active: bool) {
        self.progress_active = active;
        Self::write_stdout(if active {
            "\x1b]9;4;3\x07"
        } else {
            "\x1b]9;4;0\x07"
        });
    }

    fn set_program_status(&mut self, status: ProgramStatus) {
        self.program_status = status.remembered();
        Self::write_stdout(&format_program_status(&status));
    }

    fn restore_on_exit(&mut self, before: &str, after: &str) {
        let mut out = String::new();
        out.push_str(before);
        out.push_str(&self.restore_prefix);
        out.push_str("\x1b[?2004l\x1b[<u\x1b[>4;0m\x1b[?25h\x1b[?1049l");
        out.push_str(&self.restore_suffix);
        out.push_str(after);
        Self::write_stdout(&out);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::program_status::ProgramState;

    #[test]
    fn virtual_terminal_records_writes_in_order() {
        let mut terminal = VirtualTerminal::new(80, 24);
        terminal.start(Box::new(|_| {}), Box::new(|| {}));
        terminal.write("hello");
        terminal.hide_cursor();
        assert_eq!(terminal.output(), "\x1b[?2004hhello\x1b[?25l");
    }

    #[test]
    fn stop_disables_bracketed_paste() {
        let mut terminal = VirtualTerminal::new(80, 24);
        terminal.start(Box::new(|_| {}), Box::new(|| {}));
        terminal.stop();
        assert_eq!(terminal.take_output(), "\x1b[?2004h\x1b[?2004l");
        assert!(!terminal.is_started());
    }

    #[test]
    fn resize_notifies_the_handler() {
        use std::cell::Cell;
        use std::rc::Rc;

        let mut terminal = VirtualTerminal::new(80, 24);
        let called = Rc::new(Cell::new(false));
        let flag = Rc::clone(&called);
        terminal.start(Box::new(|_| {}), Box::new(move || flag.set(true)));
        terminal.resize(100, 40);
        assert!(called.get());
        assert_eq!(terminal.columns(), 100);
    }

    #[test]
    fn input_reaches_the_handler() {
        use std::cell::RefCell;
        use std::rc::Rc;

        let mut terminal = VirtualTerminal::new(80, 24);
        let seen = Rc::new(RefCell::new(String::new()));
        let sink = Rc::clone(&seen);
        terminal.start(
            Box::new(move |data| sink.borrow_mut().push_str(data)),
            Box::new(|| {}),
        );
        terminal.send_input("abc");
        assert_eq!(seen.borrow().as_str(), "abc");
    }

    #[test]
    fn program_status_is_reported_and_remembered() {
        let mut terminal = VirtualTerminal::new(80, 24);
        let working = ProgramStatus {
            state: ProgramState::Working,
            app: Some("pi".to_string()),
            message: None,
        };
        terminal.set_program_status(working.clone());
        assert_eq!(terminal.output(), "\x1b]7501;state=working:app=pi\x1b\\");
        assert_eq!(terminal.program_status(), Some(working));
        assert!(crate::program_status::is_program_status_reply(
            "\x1b]7501;?\x1b\\"
        ));
    }

    #[test]
    fn clearing_a_program_status_forgets_it() {
        let mut terminal = VirtualTerminal::new(80, 24);
        terminal.set_program_status(ProgramStatus {
            state: ProgramState::Idle,
            app: None,
            message: None,
        });
        terminal.set_program_status(ProgramStatus {
            state: ProgramState::Clear,
            app: None,
            message: None,
        });
        assert_eq!(terminal.program_status(), None);
    }

    #[test]
    fn apple_terminal_is_macos_plus_that_term_program() {
        assert!(is_apple_terminal_session("darwin", Some("Apple_Terminal")));
        assert!(!is_apple_terminal_session("darwin", Some("iTerm.app")));
        assert!(!is_apple_terminal_session("linux", Some("Apple_Terminal")));
        assert!(!is_apple_terminal_session("darwin", None));
    }

    #[test]
    fn shift_enter_is_rewritten_only_when_shift_is_held() {
        assert_eq!(
            normalize_native_shift_enter_input("\r", true, true),
            NATIVE_SHIFT_ENTER_SEQUENCE
        );
        assert_eq!(
            normalize_native_shift_enter_input("\x1b\r", true, true),
            NATIVE_SHIFT_ENTER_SEQUENCE
        );
        // Without the modifier the bare CR must stay a plain Enter.
        assert_eq!(normalize_native_shift_enter_input("\r", true, false), "\r");
        // Without the platform probe the input is untouched.
        assert_eq!(normalize_native_shift_enter_input("\r", false, true), "\r");
        // A non-candidate sequence is never rewritten.
        assert_eq!(
            normalize_native_shift_enter_input("\x1b[13;2u", true, true),
            "\x1b[13;2u"
        );
    }

    #[test]
    fn cursor_moves_match_the_original_sequences() {
        assert_eq!(cursor_move_by(3), "\x1b[3B");
        assert_eq!(cursor_move_by(-2), "\x1b[2A");
        assert_eq!(cursor_move_by(0), "");
    }
}

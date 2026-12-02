// The terminal contract, ported from packages/tui/src/terminal.ts.
//
// Renderers only ever touch the terminal through this trait, which is what makes the port testable:
// `VirtualTerminal` records writes instead of performing them, so a render can be compared byte for
// byte against the original's output.

use std::io::Write as _;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Receiver;
use std::thread::JoinHandle;

use crate::program_status::{
    PROGRAM_STATUS_QUERY, ProgramStatus, format_program_status, is_program_status_reply,
};
use crate::stdin_buffer::{StdinBuffer, StdinEvent};

/// A callback receiving raw input data.
pub type InputCallback = Box<dyn FnMut(&str)>;

/// A callback with no arguments, used for resize notifications.
pub type ResizeCallback = Box<dyn FnMut()>;

// The keyboard-protocol negotiation replies, ported from `terminal.ts`.
//
// `ProcessTerminal` asks for the Kitty keyboard protocol and then a DA1 as a sentinel, because a
// terminal that does not know Kitty still answers DA1. The reply tells the renderer which key
// encoding it will receive, which is why a mis-parse here changes how every later key is decoded.

/// Default wait for the rest of an escape sequence before a lone ESC is dispatched.
const DEFAULT_ESCAPE_TIMEOUT_MS: u64 = 10;
/// The longer window a high-latency transport needs for legacy Alt+key input.
const DEFAULT_SSH_ESCAPE_TIMEOUT_MS: u64 = 100;
/// How long a split Kitty/DA reply is held before it is flushed as ordinary input.
const KEYBOARD_PROTOCOL_RESPONSE_FRAGMENT_TIMEOUT_MS: u64 = 150;
/// The flags asked for: disambiguate (1) + report event types (2) + report alternate keys (4).
const DESIRED_KITTY_KEYBOARD_PROTOCOL_FLAGS: u32 = 7;
/// Interval at which the OSC 9;4;3 keepalive is re-sent while progress is active.
const TERMINAL_PROGRESS_KEEPALIVE_MS: u64 = 1000;
const TERMINAL_PROGRESS_ACTIVE_SEQUENCE: &str = "\x1b]9;4;3\x07";
const TERMINAL_PROGRESS_CLEAR_SEQUENCE: &str = "\x1b]9;4;0\x07";

/// A parsed keyboard-protocol negotiation reply.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyboardProtocolNegotiationSequence {
    /// The terminal speaks Kitty and reported these flags; zero means "not supported".
    ///
    /// `u64` rather than `u32` because the original keeps a JavaScript number, and `Number.parseInt`
    /// does not truncate at 32 bits: `ESC [ ? 999999999999 u` parses there. The only question ever
    /// asked of the value is whether it is zero, so a value past `u64` saturates to `u64::MAX` and
    /// still answers that correctly.
    KittyFlags(u64),
    /// A DA1 reply, the sentinel a terminal without Kitty sends instead.
    DeviceAttributes,
}

/// Parse a negotiation reply, mirroring `parseKeyboardProtocolNegotiationSequence`.
///
/// `ESC [ ? <digits> u` is a Kitty flag reply; `ESC [ ? <digits and semicolons> c` is DA1. Anything
/// else is not a negotiation reply and belongs to the input stream.
pub fn parse_keyboard_protocol_negotiation_sequence(
    sequence: &str,
) -> Option<KeyboardProtocolNegotiationSequence> {
    if let Some(rest) = sequence.strip_prefix("\x1b[?") {
        if let Some(digits) = rest.strip_suffix('u') {
            // `\d+` only: anything with a `;` or another letter is not a flags reply.
            if !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit()) {
                let flags = digits.parse::<u64>().unwrap_or(u64::MAX);
                return Some(KeyboardProtocolNegotiationSequence::KittyFlags(flags));
            }
            return None;
        }
        if let Some(body) = rest.strip_suffix('c') {
            if body
                .bytes()
                .all(|byte| byte.is_ascii_digit() || byte == b';')
            {
                return Some(KeyboardProtocolNegotiationSequence::DeviceAttributes);
            }
        }
    }
    None
}

/// Whether `sequence` is a prefix of a negotiation reply that may still be arriving.
///
/// A reply split across reads must be held, not dispatched: `ESC [` alone is also the start of an
/// arrow key, so the buffer flush timer exists to give up on it.
pub fn is_keyboard_protocol_negotiation_sequence_prefix(sequence: &str) -> bool {
    if sequence == "\x1b[" {
        return true;
    }
    match sequence.strip_prefix("\x1b[?") {
        Some(rest) => rest
            .bytes()
            .all(|byte| byte.is_ascii_digit() || byte == b';'),
        None => false,
    }
}

/// Resolve how long to wait for the rest of an escape sequence, mirroring `resolveEscapeTimeoutMs`.
///
/// `DPI_TUI_ESC_TIMEOUT` wins when it parses as a positive number. A high-latency transport then
/// needs the longer window, because legacy Alt+key input is ESC followed by another byte and a
/// short window splits it into two keys.
///
/// `f64` and not an integer type: the original returns whatever `Number` produced, so a value of
/// `12.9` stays `12.9`. Rounding here would be a different timeout than the original's.
pub fn resolve_escape_timeout_ms(environment: &dyn Fn(&str) -> Option<String>) -> f64 {
    if let Some(configured) = environment("DPI_TUI_ESC_TIMEOUT")
        .and_then(|value| js_number(&value))
        .filter(|value| value.is_finite() && *value > 0.0)
    {
        return configured;
    }
    let over_ssh = ["SSH_CONNECTION", "SSH_TTY"]
        .iter()
        .any(|name| environment(name).is_some_and(|value| !value.is_empty()));
    if over_ssh {
        DEFAULT_SSH_ESCAPE_TIMEOUT_MS as f64
    } else {
        DEFAULT_ESCAPE_TIMEOUT_MS as f64
    }
}

/// `Number(string)` for the inputs an environment variable can carry.
///
/// JavaScript's `Number` is more permissive than Rust's `f64::from_str` in two ways that matter
/// here: the empty string is `0` rather than an error, and a `0x`/`0o`/`0b` prefix is a number.
/// `Infinity` parses in both. The caller filters for finite and positive, so the `0` cases fall
/// through to the SSH check exactly as the original's `configured > 0` test does.
fn js_number(value: &str) -> Option<f64> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Some(0.0);
    }
    let radix = trimmed
        .strip_prefix("0x")
        .map(|rest| (rest, 16))
        .or_else(|| trimmed.strip_prefix("0o").map(|rest| (rest, 8)))
        .or_else(|| trimmed.strip_prefix("0b").map(|rest| (rest, 2)));
    match radix {
        Some((digits, radix)) => i64::from_str_radix(digits, radix)
            .ok()
            .map(|value| value as f64),
        None => trimmed.parse::<f64>().ok(),
    }
}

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

    /// Reassemble and deliver any pending input, returning whether anything was delivered.
    ///
    /// A real terminal reads stdin on its own thread; this is where the host asks for what arrived.
    /// The default answers `false` because a virtual terminal has no input source — `send_input`
    /// delivers synchronously instead.
    fn poll_input(&mut self, _now_ms: u64) -> bool {
        false
    }

    /// Run anything the terminal owes on a clock, returning whether it did anything.
    ///
    /// The OSC 9;4;3 progress keepalive and the flush of an incomplete escape sequence are both
    /// timer-driven in the original. Default is a no-op.
    fn tick(&mut self, _now_ms: u64) -> bool {
        false
    }

    /// The next time [`Terminal::tick`] has something to do, so the host can park until then.
    fn next_deadline(&self) -> Option<u64> {
        None
    }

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

/// Size of the real terminal attached to stdout, falling back to `COLUMNS`/`LINES` then 80x24.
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
        #[cfg(any(
            target_os = "macos",
            target_os = "freebsd",
            target_os = "openbsd",
            target_os = "netbsd",
            target_os = "dragonfly"
        ))]
        const TIOCGWINSZ: std::ffi::c_ulong = 0x4008_7468;
        #[cfg(not(any(
            target_os = "macos",
            target_os = "freebsd",
            target_os = "openbsd",
            target_os = "netbsd",
            target_os = "dragonfly"
        )))]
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
    #[cfg(target_os = "windows")]
    {
        #[repr(C)]
        #[derive(Default)]
        struct Coord {
            x: i16,
            y: i16,
        }
        #[repr(C)]
        #[derive(Default)]
        struct SmallRect {
            left: i16,
            top: i16,
            right: i16,
            bottom: i16,
        }
        #[repr(C)]
        #[derive(Default)]
        struct ConsoleScreenBufferInfo {
            dw_size: Coord,
            dw_cursor_position: Coord,
            w_attributes: u16,
            sr_window: SmallRect,
            dw_maximum_window_size: Coord,
        }
        const STD_OUTPUT_HANDLE: u32 = (-11i32) as u32;
        unsafe extern "system" {
            fn GetStdHandle(n_std_handle: u32) -> isize;
            fn GetConsoleScreenBufferInfo(
                h_console_output: isize,
                lp_console_screen_buffer_info: *mut ConsoleScreenBufferInfo,
            ) -> i32;
        }
        // SAFETY: Win32 console size query against `STD_OUTPUT_HANDLE`.
        unsafe {
            let handle = GetStdHandle(STD_OUTPUT_HANDLE);
            if handle != 0 && handle != -1 {
                let mut info = ConsoleScreenBufferInfo::default();
                if GetConsoleScreenBufferInfo(handle, &mut info) != 0 {
                    let cols = (info.sr_window.right - info.sr_window.left + 1).max(0) as usize;
                    let rows = (info.sr_window.bottom - info.sr_window.top + 1).max(0) as usize;
                    if cols > 0 && rows > 0 {
                        return (cols, rows);
                    }
                }
            }
        }
    }
    let env_cols = std::env::var("COLUMNS")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .filter(|&v| v > 0);
    let env_rows = std::env::var("LINES")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .filter(|&v| v > 0);
    (env_cols.unwrap_or(80), env_rows.unwrap_or(24))
}

#[cfg(unix)]
static RESIZE_PENDING: AtomicBool = AtomicBool::new(false);

#[cfg(unix)]
mod unix_signals {
    use std::sync::atomic::Ordering;

    const SIGWINCH: i32 = 28;

    unsafe extern "C" {
        fn signal(sig: i32, handler: usize) -> usize;
        fn getpid() -> i32;
        fn kill(pid: i32, sig: i32) -> i32;
    }

    extern "C" fn handle_sigwinch(_sig: i32) {
        // Only an atomic store runs in signal context, which is async-signal-safe.
        super::RESIZE_PENDING.store(true, Ordering::Release);
    }

    pub fn install_sigwinch() {
        // SAFETY: `handle_sigwinch` is an `extern "C"` signal handler performing only an atomic store.
        unsafe {
            signal(SIGWINCH, handle_sigwinch as *const () as usize);
        }
    }

    pub fn send_sigwinch() {
        // SAFETY: best-effort self-signal matching TS `refreshTerminalDimensions()`.
        unsafe {
            let pid = getpid();
            if pid > 0 {
                let _ = kill(pid, SIGWINCH);
            }
        }
    }
}

/// Refresh terminal dimensions on POSIX platforms by sending `SIGWINCH` to this process.
pub fn refresh_terminal_dimensions() {
    #[cfg(unix)]
    {
        unix_signals::send_sigwinch();
    }
}

/// Whether the native OS reports Shift currently held, for Apple Terminal and Windows console.
fn is_native_shift_pressed() -> bool {
    #[cfg(target_os = "windows")]
    {
        const VK_SHIFT: i32 = 0x10;
        const VK_LSHIFT: i32 = 0xA0;
        const VK_RSHIFT: i32 = 0xA1;
        unsafe extern "system" {
            fn GetAsyncKeyState(v_key: i32) -> i16;
        }
        // SAFETY: standard Win32 key state query.
        unsafe {
            (GetAsyncKeyState(VK_SHIFT) as u16 & 0x8000) != 0
                || (GetAsyncKeyState(VK_LSHIFT) as u16 & 0x8000) != 0
                || (GetAsyncKeyState(VK_RSHIFT) as u16 & 0x8000) != 0
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        false
    }
}

/// The real terminal: stdin for input, stdout for output, in raw mode while started.
///
/// Behaviour matches `ProcessTerminal` where it is observable, including bracketed paste on start,
/// the Kitty keyboard protocol query, and the mode resets on stop.
///
/// Input is the one place the original relies on Node's event loop (`process.stdin.on("data")`).
/// A pure-Rust library has no loop to hang that on, so the split is explicit:
///
/// * [`ProcessTerminal::start`] spawns one reader thread. It does nothing but `read` stdin and send
///   the raw bytes down a channel; it never touches renderer state.
/// * The host calls [`ProcessTerminal::poll_input`] from whatever loop it already runs. That method
///   reassembles sequences with [`StdinBuffer`], answers the keyboard-protocol negotiation, and
///   hands completed input to the callback — on the host's thread, so the callback does not need to
///   be `Send` and no library thread ever calls user code.
///
/// This is the same contract the crate states for timers elsewhere: the library decides *what* is
/// due and the host decides *when* to run it. A host that never polls simply receives no input.
pub struct ProcessTerminal {
    columns: usize,
    rows: usize,
    kitty_protocol_active: bool,
    keyboard_protocol_pushed: bool,
    modify_other_keys_active: bool,
    started: bool,
    program_status: Option<ProgramStatus>,
    progress_active: bool,
    title: String,
    /// Where the reader thread sends raw stdin bytes, while a read loop is running.
    input_rx: Option<Receiver<Vec<u8>>>,
    /// Cleared to tell the reader thread to return; it polls this between reads.
    reader_running: Option<Arc<AtomicBool>>,
    reader: Option<JoinHandle<()>>,
    /// The host's callback, called from [`ProcessTerminal::poll_input`] on the host's thread.
    input_handler: Option<InputCallback>,
    /// The host's resize callback, invoked on `SIGWINCH` during `poll_input`/`tick`.
    resize_handler: Option<ResizeCallback>,
    /// Reassembles split escape sequences, exactly as the original's `StdinBuffer` does.
    stdin_buffer: Option<StdinBuffer>,
    /// Deadline for releasing an incomplete key sequence.
    stdin_flush_at: Option<u64>,
    /// A negotiation reply that has arrived only in part, with the time it arrived.
    negotiation_buffer: Option<(String, u64)>,
    /// DA1 replies still owed to keyboard-protocol queries.
    pending_device_attributes: u32,
    /// Whether the terminal confirmed OSC 7501 support since the last `start`.
    program_status_supported: bool,
    /// The OSC 7501 query was sent and its DA1 sentinel has not arrived.
    program_status_query_pending: bool,
    /// Partial UTF-8 from a read that split a multi-byte character.
    pending_utf8: Vec<u8>,
    /// The host clock, as last reported to [`ProcessTerminal::tick`].
    now_ms: u64,
    /// When the OSC 9;4;3 keepalive is next due, while progress is active.
    progress_keepalive_at: Option<u64>,
    /// Optional raw output log path from `DPI_TUI_WRITE_LOG`.
    write_log_path: Option<std::path::PathBuf>,
}

#[cfg(unix)]
fn read_unix_input(
    mut input: std::fs::File,
    running: Arc<AtomicBool>,
    tx: std::sync::mpsc::Sender<Vec<u8>>,
) {
    use std::io::Read;
    use std::os::fd::AsRawFd;

    #[repr(C)]
    struct PollFd {
        fd: std::ffi::c_int,
        events: std::ffi::c_short,
        revents: std::ffi::c_short,
    }
    #[cfg(any(target_os = "linux", target_os = "android"))]
    type Nfds = std::ffi::c_ulong;
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    type Nfds = std::ffi::c_uint;
    unsafe extern "C" {
        fn poll(fds: *mut PollFd, nfds: Nfds, timeout: std::ffi::c_int) -> std::ffi::c_int;
    }

    let mut fd = PollFd {
        fd: input.as_raw_fd(),
        events: 1,
        revents: 0,
    };
    let mut buffer = [0u8; 4096];
    while running.load(Ordering::Relaxed) {
        // SAFETY: `fd` is a valid pollfd for the lifetime of `input`; poll writes only its revents.
        let ready = unsafe { poll(&mut fd, 1, 100) };
        if ready < 0 {
            if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            break;
        }
        if ready == 0 || !running.load(Ordering::Relaxed) {
            continue;
        }
        match input.read(&mut buffer) {
            Ok(0) => break,
            Ok(count) if tx.send(buffer[..count].to_vec()).is_err() => break,
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
}

impl ProcessTerminal {
    /// A terminal bound to stdin and stdout.
    pub fn new() -> Self {
        let (columns, rows) = terminal_size();
        let write_log_path = std::env::var("DPI_TUI_WRITE_LOG")
            .ok()
            .filter(|value| !value.is_empty())
            .map(std::path::PathBuf::from);
        Self {
            columns,
            rows,
            kitty_protocol_active: false,
            keyboard_protocol_pushed: false,
            modify_other_keys_active: false,
            started: false,
            program_status: None,
            progress_active: false,
            title: String::new(),
            input_rx: None,
            reader_running: None,
            reader: None,
            input_handler: None,
            resize_handler: None,
            stdin_buffer: None,
            stdin_flush_at: None,
            negotiation_buffer: None,
            pending_device_attributes: 0,
            program_status_supported: false,
            program_status_query_pending: false,
            pending_utf8: Vec::new(),
            now_ms: 0,
            progress_keepalive_at: None,
            write_log_path,
        }
    }

    /// Write straight to stdout, bypassing buffering so escape sequences stay in order.
    fn write_stdout(data: &str) {
        let mut stdout = std::io::stdout();
        let _ = stdout.write_all(data.as_bytes());
        let _ = stdout.flush();
    }

    fn write_logged(&self, data: &str) {
        Self::write_stdout(data);
        if let Some(path) = &self.write_log_path {
            if let Ok(mut file) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
            {
                let _ = file.write_all(data.as_bytes());
            }
        }
    }

    /// Re-read the terminal size.
    pub fn refresh_size(&mut self) {
        let (columns, rows) = terminal_size();
        self.columns = columns;
        self.rows = rows;
    }

    /// Start the stdin reader thread, returning the channel it feeds.
    ///
    /// The thread only reads bytes and sends them; it stops when `running` goes false, and it also
    /// exits when the receiver is dropped, so a `stop` cannot leave a reader behind holding the tty.
    #[cfg(unix)]
    fn spawn_reader(running: Arc<AtomicBool>) -> (Receiver<Vec<u8>>, JoinHandle<()>) {
        use std::os::fd::AsFd;

        let input = std::io::stdin().as_fd().try_clone_to_owned();
        let (tx, rx) = std::sync::mpsc::channel();
        let handle = std::thread::spawn(move || {
            if let Ok(input) = input {
                read_unix_input(std::fs::File::from(input), running, tx);
            }
        });
        (rx, handle)
    }

    #[cfg(not(unix))]
    fn spawn_reader(running: Arc<AtomicBool>) -> (Receiver<Vec<u8>>, JoinHandle<()>) {
        let (tx, rx) = std::sync::mpsc::channel::<Vec<u8>>();
        let handle = std::thread::spawn(move || {
            use std::io::Read as _;
            let stdin = std::io::stdin();
            let mut buffer = [0u8; 4096];
            while running.load(Ordering::Relaxed) {
                let mut lock = stdin.lock();
                match lock.read(&mut buffer) {
                    Ok(0) => break,
                    Ok(count) => {
                        if tx.send(buffer[..count].to_vec()).is_err() {
                            break;
                        }
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
        });
        (rx, handle)
    }

    /// Decode bytes into text, holding back an incomplete trailing UTF-8 sequence.
    ///
    /// A read can split a multi-byte character, and replacing that half with U+FFFD would corrupt
    /// the keystroke. The partial bytes wait for the next read instead.
    fn decode_utf8(&mut self, bytes: &[u8]) -> String {
        self.pending_utf8.extend_from_slice(bytes);
        match std::str::from_utf8(&self.pending_utf8) {
            Ok(text) => {
                let text = text.to_string();
                self.pending_utf8.clear();
                text
            }
            Err(error) => {
                // Keep only the bytes of a genuinely incomplete final character.
                let valid = error.valid_up_to();
                let text = String::from_utf8_lossy(&self.pending_utf8[..valid]).into_owned();
                let rest = self.pending_utf8[valid..].to_vec();
                self.pending_utf8 = rest;
                text
            }
        }
    }

    /// Drain buffered input and deliver every completed sequence.
    ///
    /// Returns whether anything was delivered. Call it from the host's loop; a host that never
    /// calls it receives no input.
    pub fn poll_input(&mut self, now_ms: u64) -> bool {
        let mut delivered = false;
        #[cfg(unix)]
        if RESIZE_PENDING.swap(false, Ordering::AcqRel) {
            self.refresh_size();
            if let Some(handler) = self.resize_handler.as_mut() {
                handler();
            }
            delivered = true;
        }
        if self
            .stdin_flush_at
            .is_some_and(|deadline| now_ms >= deadline)
        {
            self.stdin_flush_at = None;
            let events = self
                .stdin_buffer
                .as_mut()
                .map_or_else(Vec::new, StdinBuffer::flush);
            for event in events {
                delivered |= self.deliver_event(event, now_ms);
            }
        }
        let mut chunks: Vec<Vec<u8>> = Vec::new();
        if let Some(rx) = self.input_rx.as_ref() {
            while let Ok(chunk) = rx.try_recv() {
                chunks.push(chunk);
            }
        }
        for chunk in chunks {
            let text = self.decode_utf8(&chunk);
            if text.is_empty() {
                continue;
            }
            let events = self
                .stdin_buffer
                .get_or_insert_with(|| {
                    StdinBuffer::with_timeouts(
                        crate::stdin_buffer::DEFAULT_SEQUENCE_TIMEOUT_MS,
                        resolve_escape_timeout_ms(&|name| std::env::var(name).ok()) as u64,
                    )
                })
                .process(&text);
            self.stdin_flush_at = self
                .stdin_buffer
                .as_ref()
                .and_then(StdinBuffer::timeout_ms)
                .map(|timeout| now_ms.saturating_add(timeout));
            for event in events {
                delivered |= self.deliver_event(event, now_ms);
            }
        }

        // A negotiation reply that never finished is ordinary input after the fragment timeout.
        let expired = self.negotiation_buffer.as_ref().is_some_and(|(_, at)| {
            now_ms.saturating_sub(*at) >= KEYBOARD_PROTOCOL_RESPONSE_FRAGMENT_TIMEOUT_MS
        });
        if expired {
            if let Some((sequence, _)) = self.negotiation_buffer.take() {
                self.forward_input(&sequence);
                delivered = true;
            }
        }
        delivered
    }

    /// Earliest deadline for buffered input, negotiation, or terminal progress.
    pub fn next_deadline(&self) -> Option<u64> {
        let flush = self
            .negotiation_buffer
            .as_ref()
            .map(|(_, at)| at + KEYBOARD_PROTOCOL_RESPONSE_FRAGMENT_TIMEOUT_MS);
        [flush, self.stdin_flush_at, self.progress_keepalive_at]
            .into_iter()
            .flatten()
            .min()
    }

    /// Advance the host clock and run whatever is due.
    ///
    /// Two things are due on a clock: the OSC 9;4;3 keepalive while progress is active, and the
    /// flush of a negotiation fragment that never completed. Returns whether anything was written
    /// or delivered, so a host can skip a repaint when it was not.
    pub fn tick(&mut self, now_ms: u64) -> bool {
        self.now_ms = now_ms;
        let mut did_work = self.poll_input(now_ms);
        if self
            .progress_keepalive_at
            .is_some_and(|deadline| now_ms >= deadline)
        {
            Self::write_stdout(TERMINAL_PROGRESS_ACTIVE_SEQUENCE);
            self.progress_keepalive_at = Some(now_ms + TERMINAL_PROGRESS_KEEPALIVE_MS);
            did_work = true;
        }
        did_work
    }

    /// The timeout a lone ESC waits for the rest of its sequence.
    pub fn escape_timeout_ms(&self) -> u64 {
        self.stdin_buffer
            .as_ref()
            .map(StdinBuffer::escape_timeout)
            .unwrap_or_else(|| resolve_escape_timeout_ms(&|name| std::env::var(name).ok()) as u64)
    }

    /// Handle one reassembled stdin event, returning whether it produced input for the host.
    fn deliver_event(&mut self, event: StdinEvent, now_ms: u64) -> bool {
        match event {
            StdinEvent::Paste(content) => {
                // Bracketed paste is re-wrapped so editors see one paste, as the original does.
                self.forward_input(&format!("\x1b[200~{content}\x1b[201~"));
                true
            }
            StdinEvent::Data(sequence) => {
                if is_program_status_reply(&sequence) {
                    if self.program_status_query_pending {
                        self.program_status_query_pending = false;
                        self.program_status_supported = true;
                        if let Some(status) = self.program_status.clone() {
                            Self::write_stdout(&format_program_status(&status));
                        }
                    }
                    return false;
                }
                match self.read_negotiation(&sequence, now_ms) {
                    NegotiationRead::Pending => false,
                    NegotiationRead::Handled => true,
                    NegotiationRead::NotNegotiation(sequence) => {
                        self.forward_input(&sequence);
                        true
                    }
                }
            }
        }
    }

    /// Reassemble a split negotiation reply, following `readKeyboardProtocolNegotiationSequence`.
    fn read_negotiation(&mut self, sequence: &str, now_ms: u64) -> NegotiationRead {
        if let Some((buffered, _)) = self.negotiation_buffer.clone() {
            let combined = format!("{buffered}{sequence}");
            if let Some(parsed) = parse_keyboard_protocol_negotiation_sequence(&combined) {
                self.negotiation_buffer = None;
                self.handle_negotiation(parsed);
                return NegotiationRead::Handled;
            }
            if is_keyboard_protocol_negotiation_sequence_prefix(&combined) {
                self.negotiation_buffer = Some((combined, now_ms));
                return NegotiationRead::Pending;
            }
            // Not a reply after all: release the held bytes as ordinary input, then fall through so
            // this sequence is still examined on its own.
            self.negotiation_buffer = None;
            self.forward_input(&buffered);
        }

        if let Some(parsed) = parse_keyboard_protocol_negotiation_sequence(sequence) {
            self.handle_negotiation(parsed);
            return NegotiationRead::Handled;
        }
        if is_keyboard_protocol_negotiation_sequence_prefix(sequence) {
            self.negotiation_buffer = Some((sequence.to_string(), now_ms));
            return NegotiationRead::Pending;
        }
        NegotiationRead::NotNegotiation(sequence.to_string())
    }

    /// Enable or disable the key encodings a negotiation reply selects.
    fn handle_negotiation(&mut self, parsed: KeyboardProtocolNegotiationSequence) {
        self.negotiation_buffer = None;
        if parsed == KeyboardProtocolNegotiationSequence::DeviceAttributes {
            if self.pending_device_attributes == 0 {
                return;
            }
            self.pending_device_attributes -= 1;
            // The last owed DA1 answers the latest query, which got no program-status reply first.
            if self.pending_device_attributes == 0 {
                self.program_status_query_pending = false;
            }
            if !self.kitty_protocol_active {
                self.enable_modify_other_keys();
            }
            return;
        }
        let KeyboardProtocolNegotiationSequence::KittyFlags(flags) = parsed else {
            return;
        };
        if flags != 0 {
            self.disable_modify_other_keys();
            if !self.kitty_protocol_active {
                self.kitty_protocol_active = true;
                crate::keys::set_kitty_protocol_active(true);
            }
        } else {
            self.enable_modify_other_keys();
        }
    }

    /// Hand input to the host's callback, applying the native Shift+Enter normalisation.
    fn forward_input(&mut self, sequence: &str) {
        let Some(handler) = self.input_handler.as_mut() else {
            return;
        };
        let apple = is_apple_terminal_session(
            process_platform(),
            std::env::var("TERM_PROGRAM").ok().as_deref(),
        );
        let candidate =
            is_native_shift_enter_candidate(sequence) && (apple || process_platform() == "win32");
        let input = normalize_native_shift_enter_input(
            sequence,
            candidate,
            candidate && is_native_shift_pressed(),
        );
        handler(&input);
    }

    fn enable_modify_other_keys(&mut self) {
        if self.kitty_protocol_active || self.modify_other_keys_active {
            return;
        }
        Self::write_stdout("\x1b[>4;2m");
        self.modify_other_keys_active = true;
    }

    fn disable_modify_other_keys(&mut self) {
        if !self.modify_other_keys_active {
            return;
        }
        Self::write_stdout("\x1b[>4;0m");
        self.modify_other_keys_active = false;
    }

    /// Stop the reader thread and wait for it, so no reader outlives the terminal.
    fn stop_reader(&mut self) {
        if let Some(running) = self.reader_running.take() {
            running.store(false, Ordering::Relaxed);
        }
        self.input_rx = None;
        if let Some(handle) = self.reader.take() {
            let _ = handle.join();
        }
    }
}

/// What reading one sequence did to the negotiation buffer.
enum NegotiationRead {
    /// A reply arrived in part; more bytes are needed.
    Pending,
    /// A reply was consumed and its meaning applied.
    Handled,
    /// Not a reply: this is input for the callback.
    NotNegotiation(String),
}

/// This build's platform under Node's spelling, as `process.platform` reports it.
fn process_platform() -> &'static str {
    match std::env::consts::OS {
        "windows" => "win32",
        "macos" => "darwin",
        other => other,
    }
}

impl Default for ProcessTerminal {
    fn default() -> Self {
        Self::new()
    }
}

impl Terminal for ProcessTerminal {
    fn start(&mut self, on_input: InputCallback, on_resize: ResizeCallback) {
        self.refresh_size();
        self.started = true;
        self.input_handler = Some(on_input);
        self.resize_handler = Some(on_resize);
        // Recreate the buffer so a restart does not inherit a half-read sequence from before.
        self.stdin_buffer = Some(StdinBuffer::with_timeouts(
            crate::stdin_buffer::DEFAULT_SEQUENCE_TIMEOUT_MS,
            resolve_escape_timeout_ms(&|name| std::env::var(name).ok()) as u64,
        ));
        self.stdin_flush_at = None;
        self.pending_utf8.clear();
        self.negotiation_buffer = None;
        #[cfg(unix)]
        {
            RESIZE_PENDING.store(false, Ordering::Release);
            unix_signals::install_sigwinch();
            crate::raw_mode::enable();
        }
        #[cfg(target_os = "windows")]
        {
            crate::raw_mode::enable();
        }
        // Refresh terminal dimensions on POSIX after resume/start.
        refresh_terminal_dimensions();
        // Bracketed paste, so pasted text arrives wrapped in 200~ ... 201~.
        Self::write_stdout("\x1b[?2004h");
        // The Kitty query, then the OSC 7501 status query, then the DA1 sentinel. A terminal that
        // does not know Kitty still answers DA1, and one that knows OSC 7501 answers before it.
        self.keyboard_protocol_pushed = true;
        self.pending_device_attributes += 1;
        self.program_status_supported = std::env::var("DPI_PROGRAM_STATUS").as_deref() == Ok("1");
        let override_value = std::env::var("DPI_PROGRAM_STATUS").ok();
        self.program_status_query_pending =
            override_value.as_deref() != Some("1") && override_value.as_deref() != Some("0");
        let status_query = if self.program_status_query_pending {
            PROGRAM_STATUS_QUERY
        } else {
            ""
        };
        Self::write_stdout(&format!(
            "\x1b[>{DESIRED_KITTY_KEYBOARD_PROTOCOL_FLAGS}u\x1b[?u{status_query}\x1b[c"
        ));
        // The status is kept across `stop`, so a restarted terminal reports it again.
        if self.program_status_supported {
            if let Some(status) = self.program_status.clone() {
                Self::write_stdout(&format_program_status(&status));
            }
        }
        let running = Arc::new(AtomicBool::new(true));
        let (rx, handle) = Self::spawn_reader(Arc::clone(&running));
        self.input_rx = Some(rx);
        self.reader_running = Some(running);
        self.reader = Some(handle);
    }

    fn drain_input(&mut self, max_ms: u64, idle_ms: u64) {
        let should_disable_kitty = self.keyboard_protocol_pushed || self.kitty_protocol_active;
        self.negotiation_buffer = None;
        if should_disable_kitty {
            Self::write_stdout("\x1b[<u");
            self.keyboard_protocol_pushed = false;
            self.kitty_protocol_active = false;
            crate::keys::set_kitty_protocol_active(false);
        }
        self.disable_modify_other_keys();

        let Some(rx) = self.input_rx.as_ref() else {
            return;
        };
        let start = std::time::Instant::now();
        let max_duration = std::time::Duration::from_millis(max_ms);
        let idle_duration = std::time::Duration::from_millis(idle_ms);
        loop {
            let elapsed = start.elapsed();
            if elapsed >= max_duration {
                break;
            }
            let wait = idle_duration.min(max_duration - elapsed);
            match rx.recv_timeout(wait) {
                Ok(_) => while rx.try_recv().is_ok() {},
                Err(std::sync::mpsc::RecvTimeoutError::Timeout)
                | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
    }

    fn stop(&mut self) {
        if self.progress_active {
            self.progress_active = false;
            self.progress_keepalive_at = None;
            Self::write_stdout(TERMINAL_PROGRESS_CLEAR_SEQUENCE);
        }
        if self.program_status_supported && self.program_status.is_some() {
            Self::write_stdout(&format_program_status(&ProgramStatus {
                state: crate::program_status::ProgramState::Clear,
                app: None,
                message: None,
            }));
        }
        self.program_status_supported = false;
        self.program_status_query_pending = false;

        let should_disable_kitty = self.keyboard_protocol_pushed || self.kitty_protocol_active;
        self.negotiation_buffer = None;

        self.stop_reader();
        if self.started {
            Self::write_stdout("\x1b[?2004l");
            if should_disable_kitty {
                Self::write_stdout("\x1b[<u");
            }
        }
        self.keyboard_protocol_pushed = false;
        self.kitty_protocol_active = false;
        crate::keys::set_kitty_protocol_active(false);
        self.disable_modify_other_keys();
        if self.started {
            Self::write_stdout("\x1b[?25h");
        }
        #[cfg(any(unix, target_os = "windows"))]
        {
            crate::raw_mode::disable();
        }
        self.started = false;
        self.input_handler = None;
        self.resize_handler = None;
        self.stdin_buffer = None;
        self.stdin_flush_at = None;
    }

    fn write(&mut self, data: &str) {
        self.write_logged(data);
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
        Self::write_stdout("\x1b[K");
    }

    fn clear_from_cursor(&mut self) {
        Self::write_stdout("\x1b[J");
    }

    fn clear_screen(&mut self) {
        Self::write_stdout("\x1b[2J\x1b[H");
    }

    fn set_title(&mut self, title: &str) {
        self.title = title.to_string();
        let sanitized = crate::transform::replace_control_characters(title);
        Self::write_stdout(&format!("\x1b]0;{sanitized}\x07"));
    }

    fn set_progress(&mut self, active: bool) {
        self.progress_active = active;
        Self::write_stdout(if active {
            TERMINAL_PROGRESS_ACTIVE_SEQUENCE
        } else {
            TERMINAL_PROGRESS_CLEAR_SEQUENCE
        });
        // The original re-sends the active sequence every second from a `setInterval`, because some
        // terminals drop an indeterminate bar that is never refreshed. The port exposes the deadline
        // and the host drives it, like every other timer here.
        self.progress_keepalive_at = active.then(|| self.now_ms + TERMINAL_PROGRESS_KEEPALIVE_MS);
    }

    fn set_program_status(&mut self, status: ProgramStatus) {
        self.program_status = status.remembered();
        if self.program_status_supported {
            Self::write_stdout(&format_program_status(&status));
        }
    }

    fn restore_on_exit(&mut self, before: &str, after: &str) {
        let sequence = restore_sequence(
            before,
            after,
            self.progress_active,
            self.keyboard_protocol_pushed || self.kitty_protocol_active,
            self.modify_other_keys_active,
        );
        Self::write_stdout(&sequence);
    }

    fn poll_input(&mut self, now_ms: u64) -> bool {
        ProcessTerminal::poll_input(self, now_ms)
    }

    fn tick(&mut self, now_ms: u64) -> bool {
        ProcessTerminal::tick(self, now_ms)
    }

    fn next_deadline(&self) -> Option<u64> {
        ProcessTerminal::next_deadline(self)
    }
}

/// What `restoreOnExit` writes, split out so it can be asserted without touching stdout.
///
/// Exactly the original's conditional sequence. It sends no cursor-show and no alternate-screen
/// exit: those belong to the TUI's own `exitRestorePrefix`/`Suffix`, which arrive as `before` and
/// `after`, and emitting them here too would send each one twice.
fn restore_sequence(
    before: &str,
    after: &str,
    progress_active: bool,
    kitty_active: bool,
    modify_other_keys_active: bool,
) -> String {
    let mut out = String::from(before);
    if progress_active {
        out.push_str(TERMINAL_PROGRESS_CLEAR_SEQUENCE);
    }
    out.push_str("\x1b[?2004l");
    if kitty_active {
        out.push_str("\x1b[<u");
    }
    if modify_other_keys_active {
        out.push_str("\x1b[>4;0m");
    }
    out.push_str(after);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::program_status::ProgramState;
    use std::cell::RefCell;
    use std::rc::Rc;

    #[cfg(unix)]
    #[test]
    fn unix_reader_stops_without_another_input_byte() {
        use std::io::Write;
        use std::os::fd::OwnedFd;
        use std::os::unix::net::UnixStream;
        use std::time::Duration;

        let (reader, mut writer) = UnixStream::pair().expect("socket pair");
        let input = std::fs::File::from(OwnedFd::from(reader));
        let running = Arc::new(AtomicBool::new(true));
        let flag = Arc::clone(&running);
        let (input_tx, input_rx) = std::sync::mpsc::channel();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let thread = std::thread::spawn(move || {
            read_unix_input(input, flag, input_tx);
            done_tx.send(()).expect("completion receiver");
        });
        writer.write_all(b"hello").expect("input");
        assert_eq!(
            input_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("received"),
            b"hello"
        );
        running.store(false, Ordering::Relaxed);
        done_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("reader stops without more input");
        thread.join().expect("reader thread");
    }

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
            app: Some("dpi".to_string()),
            message: None,
        };
        terminal.set_program_status(working.clone());
        assert_eq!(terminal.output(), "\x1b]7501;state=working:app=dpi\x1b\\");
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

    /// A negotiation reply split across two reads is reassembled, not delivered as keystrokes.
    ///
    /// This is the whole reason the original buffers: `ESC [` is also the start of an arrow key, so
    /// dispatching the first half would turn a Kitty reply into two bogus keypresses.
    #[test]
    fn a_split_negotiation_reply_is_reassembled() {
        let mut terminal = ProcessTerminal::new();
        let seen = Rc::new(RefCell::new(Vec::<String>::new()));
        let sink = Rc::clone(&seen);
        terminal.input_handler = Some(Box::new(move |data: &str| {
            sink.borrow_mut().push(data.to_string());
        }));

        // First fragment is held, and nothing reaches the callback.
        assert!(!terminal.deliver_event(StdinEvent::Data("\x1b[?7".to_string()), 0));
        assert!(seen.borrow().is_empty());
        // The completing fragment applies the flags, and still nothing is delivered: a reply is not
        // input.
        assert!(terminal.deliver_event(StdinEvent::Data("u".to_string()), 1));
        assert!(seen.borrow().is_empty());
        assert!(terminal.kitty_protocol_active);
        assert_eq!(terminal.negotiation_buffer, None);
    }

    /// A held fragment that never completes is released as ordinary input after the timeout.
    #[test]
    fn an_incomplete_fragment_flushes_as_input_after_the_timeout() {
        let mut terminal = ProcessTerminal::new();
        let seen = Rc::new(RefCell::new(Vec::<String>::new()));
        let sink = Rc::clone(&seen);
        terminal.input_handler = Some(Box::new(move |data: &str| {
            sink.borrow_mut().push(data.to_string());
        }));

        assert!(!terminal.deliver_event(StdinEvent::Data("\x1b[?12".to_string()), 0));
        assert_eq!(
            terminal.next_deadline(),
            Some(KEYBOARD_PROTOCOL_RESPONSE_FRAGMENT_TIMEOUT_MS),
            "a held fragment must publish the deadline that releases it"
        );
        // Nothing is released before the deadline.
        assert!(!terminal.poll_input(KEYBOARD_PROTOCOL_RESPONSE_FRAGMENT_TIMEOUT_MS - 1));
        assert!(seen.borrow().is_empty());
        // At the deadline the held bytes become input.
        assert!(terminal.poll_input(KEYBOARD_PROTOCOL_RESPONSE_FRAGMENT_TIMEOUT_MS));
        assert_eq!(seen.borrow().as_slice(), &["\x1b[?12".to_string()]);
    }

    #[test]
    fn lone_escape_is_delivered_at_its_deadline() {
        let mut terminal = ProcessTerminal::new();
        terminal.stdin_buffer = Some(StdinBuffer::with_timeouts(50, 10));
        let (sender, receiver) = std::sync::mpsc::channel();
        terminal.input_rx = Some(receiver);
        let seen = Rc::new(RefCell::new(Vec::<String>::new()));
        let sink = Rc::clone(&seen);
        terminal.input_handler = Some(Box::new(move |data| {
            sink.borrow_mut().push(data.to_owned())
        }));
        sender.send(b"\x1b".to_vec()).unwrap();
        terminal.poll_input(100);
        assert_eq!(terminal.next_deadline(), Some(110));
        terminal.poll_input(109);
        assert!(seen.borrow().is_empty());
        terminal.poll_input(110);
        assert_eq!(seen.borrow().as_slice(), &["\x1b"]);
        assert_eq!(terminal.next_deadline(), None);
    }

    #[test]
    fn completing_a_split_sequence_cancels_its_deadline() {
        let mut terminal = ProcessTerminal::new();
        terminal.stdin_buffer = Some(StdinBuffer::with_timeouts(50, 10));
        let (sender, receiver) = std::sync::mpsc::channel();
        terminal.input_rx = Some(receiver);
        let seen = Rc::new(RefCell::new(Vec::<String>::new()));
        let sink = Rc::clone(&seen);
        terminal.input_handler = Some(Box::new(move |data| {
            sink.borrow_mut().push(data.to_owned())
        }));
        sender.send(b"\x1b".to_vec()).unwrap();
        terminal.poll_input(0);
        assert_eq!(terminal.escape_timeout_ms(), 10);
        sender.send(b"[A".to_vec()).unwrap();
        terminal.poll_input(5);
        assert_eq!(seen.borrow().as_slice(), &["\x1b[A"]);
        assert_eq!(terminal.next_deadline(), None);
        terminal.poll_input(20);
        assert_eq!(seen.borrow().len(), 1);
    }

    /// Ordinary input passes straight through, and a zero-flags reply selects modifyOtherKeys.
    #[test]
    fn input_and_the_modify_other_keys_fallback() {
        let mut terminal = ProcessTerminal::new();
        let seen = Rc::new(RefCell::new(Vec::<String>::new()));
        let sink = Rc::clone(&seen);
        terminal.input_handler = Some(Box::new(move |data: &str| {
            sink.borrow_mut().push(data.to_string());
        }));

        assert!(terminal.deliver_event(StdinEvent::Data("a".to_string()), 0));
        assert!(terminal.deliver_event(StdinEvent::Data("\x1b[A".to_string()), 1));
        assert_eq!(
            seen.borrow().as_slice(),
            &["a".to_string(), "\x1b[A".to_string()]
        );

        // Flags of zero mean the terminal answered but does not speak Kitty, so the fallback is on.
        assert!(terminal.deliver_event(StdinEvent::Data("\x1b[?0u".to_string()), 2));
        assert!(!terminal.kitty_protocol_active);
        assert!(terminal.modify_other_keys_active);
    }

    /// Pasted text is re-wrapped so editors see one paste.
    #[test]
    fn paste_is_rewrapped_with_the_bracketed_markers() {
        let mut terminal = ProcessTerminal::new();
        let seen = Rc::new(RefCell::new(Vec::<String>::new()));
        let sink = Rc::clone(&seen);
        terminal.input_handler = Some(Box::new(move |data: &str| {
            sink.borrow_mut().push(data.to_string());
        }));

        assert!(terminal.deliver_event(StdinEvent::Paste("two\nlines".to_string()), 0));
        assert_eq!(
            seen.borrow().as_slice(),
            &["\x1b[200~two\nlines\x1b[201~".to_string()]
        );
    }

    /// A program-status reply is consumed, not delivered, and it confirms OSC 7501 support.
    #[test]
    fn a_program_status_reply_confirms_support_without_becoming_input() {
        let mut terminal = ProcessTerminal::new();
        let seen = Rc::new(RefCell::new(Vec::<String>::new()));
        let sink = Rc::clone(&seen);
        terminal.input_handler = Some(Box::new(move |data: &str| {
            sink.borrow_mut().push(data.to_string());
        }));
        terminal.program_status_query_pending = true;

        assert!(!terminal.deliver_event(StdinEvent::Data("\x1b]7501;?\x1b\\".to_string()), 0));
        assert!(terminal.program_status_supported);
        assert!(!terminal.program_status_query_pending);
        assert!(seen.borrow().is_empty());
    }

    /// A UTF-8 character split across two reads is decoded, not replaced.
    #[test]
    fn a_split_utf8_character_survives_the_read_boundary() {
        let mut terminal = ProcessTerminal::new();
        // The three bytes of "日" (E6 97 A5) arriving one and two at a time.
        assert_eq!(terminal.decode_utf8(&[0xE6]), "");
        assert_eq!(terminal.decode_utf8(&[0x97]), "");
        assert_eq!(terminal.decode_utf8(&[0xA5]), "日");
        // A complete character in one read takes the fast path.
        assert_eq!(terminal.decode_utf8("a".as_bytes()), "a");
    }

    /// `restore_on_exit` sends only what is actually active, and never the alternate-screen exit.
    #[test]
    fn restore_on_exit_sends_only_the_active_resets() {
        // Nothing active: only the bracketed-paste reset, between `before` and `after`.
        assert_eq!(
            restore_sequence("<B>", "<A>", false, false, false),
            "<B>\x1b[?2004l<A>"
        );
        // Kitty active adds its reset; modifyOtherKeys adds its own.
        assert_eq!(
            restore_sequence("<B>", "<A>", false, true, true),
            "<B>\x1b[?2004l\x1b[<u\x1b[>4;0m<A>"
        );
        // An active progress bar is cleared first, which is the one reset that comes before the
        // bracketed-paste reset rather than after it.
        assert_eq!(
            restore_sequence("<B>", "<A>", true, false, false),
            "<B>\x1b]9;4;0\x07\x1b[?2004l<A>"
        );
    }

    #[test]
    fn forward_input_keeps_plain_enter_when_shift_is_not_pressed() {
        let mut terminal = ProcessTerminal::new();
        let seen = Rc::new(RefCell::new(Vec::<String>::new()));
        let sink = Rc::clone(&seen);
        terminal.input_handler = Some(Box::new(move |data: &str| {
            sink.borrow_mut().push(data.to_string());
        }));
        terminal.forward_input("\r");
        assert_eq!(seen.borrow().as_slice(), &["\r".to_string()]);
    }

    #[test]
    fn drain_input_disables_active_keyboard_protocols() {
        let mut terminal = ProcessTerminal::new();
        terminal.keyboard_protocol_pushed = true;
        terminal.kitty_protocol_active = true;
        terminal.modify_other_keys_active = true;
        terminal.drain_input(10, 5);
        assert!(!terminal.keyboard_protocol_pushed);
        assert!(!terminal.kitty_protocol_active);
        assert!(!terminal.modify_other_keys_active);
    }

    #[test]
    fn resize_signal_flag_invokes_resize_handler_on_poll() {
        let mut terminal = ProcessTerminal::new();
        let resized = Rc::new(std::cell::Cell::new(false));
        let flag = Rc::clone(&resized);
        terminal.resize_handler = Some(Box::new(move || flag.set(true)));
        #[cfg(unix)]
        {
            RESIZE_PENDING.store(true, Ordering::Release);
            assert!(terminal.poll_input(0));
            assert!(resized.get());
            assert!(!RESIZE_PENDING.load(Ordering::Acquire));
        }
    }
}

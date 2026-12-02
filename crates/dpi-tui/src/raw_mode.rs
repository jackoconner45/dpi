// Raw mode for the real terminal, mirroring `process.stdin.setRawMode(true)`.
//
// `setRawMode` disables echo, canonical input and signal generation, and enables byte-at-a-time
// reads. Doing it through `tcsetattr` keeps the crate free of a terminal dependency; every other
// terminal behaviour is an escape sequence the renderer writes itself.

#[cfg(unix)]
mod unix_termios {
    /// The parts of `struct termios` the port reads and writes.
    ///
    /// Layouts differ between libc implementations, so this mirrors the Linux definition and is
    /// only compiled there. On other Unixes the raw-mode calls become no-ops rather than guessing
    /// a layout, which changes nothing that a rendered frame depends on.
    #[cfg(target_os = "linux")]
    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct Termios {
        pub c_iflag: u32,
        pub c_oflag: u32,
        pub c_cflag: u32,
        pub c_lflag: u32,
        pub c_line: u8,
        pub c_cc: [u8; 32],
        pub c_ispeed: u32,
        pub c_ospeed: u32,
    }

    #[cfg(target_os = "linux")]
    unsafe extern "C" {
        pub fn tcgetattr(fd: i32, termios: *mut Termios) -> i32;
        pub fn tcsetattr(fd: i32, action: i32, termios: *const Termios) -> i32;
    }

    pub const TCSANOW: i32 = 0;
    pub const STDIN_FD: i32 = 0;

    // Input flags.
    pub const IGNBRK: u32 = 0o000001;
    pub const BRKINT: u32 = 0o000002;
    pub const PARMRK: u32 = 0o000010;
    pub const ISTRIP: u32 = 0o000040;
    pub const INLCR: u32 = 0o000100;
    pub const IGNCR: u32 = 0o000200;
    pub const ICRNL: u32 = 0o000400;
    pub const IXON: u32 = 0o002000;
    // Output flags.
    pub const OPOST: u32 = 0o000001;
    // Local flags.
    pub const ECHO: u32 = 0o000010;
    pub const ECHONL: u32 = 0o000100;
    pub const ICANON: u32 = 0o000002;
    pub const ISIG: u32 = 0o000001;
    pub const IEXTEN: u32 = 0o100000;
    // Control characters.
    pub const VTIME: usize = 5;
    pub const VMIN: usize = 6;
}

/// Serialized previous mode, so `disable` restores exactly what `enable` replaced.
#[cfg(target_os = "linux")]
static SAVED_TERMIOS: std::sync::Mutex<Option<unix_termios::Termios>> = std::sync::Mutex::new(None);

/// Put stdin into raw mode, remembering the previous settings.
#[cfg(target_os = "linux")]
pub fn enable() {
    use unix_termios::*;
    // SAFETY: `tcgetattr` fills the struct we pass; it is plain data with the libc layout, and the
    // mutex serializes access to the saved copy.
    let mut termios = Termios {
        c_iflag: 0,
        c_oflag: 0,
        c_cflag: 0,
        c_lflag: 0,
        c_line: 0,
        c_cc: [0; 32],
        c_ispeed: 0,
        c_ospeed: 0,
    };
    let got = unsafe { tcgetattr(STDIN_FD, &mut termios) };
    if got != 0 {
        return;
    }
    let mut raw = termios;
    raw.c_iflag &= !(IGNBRK | BRKINT | PARMRK | ISTRIP | INLCR | IGNCR | ICRNL | IXON);
    raw.c_oflag &= !OPOST;
    raw.c_lflag &= !(ECHO | ECHONL | ICANON | ISIG | IEXTEN);
    raw.c_cc[VMIN] = 1;
    raw.c_cc[VTIME] = 0;
    // SAFETY: `tcsetattr` reads one correctly laid out `Termios` and applies it immediately.
    let set = unsafe { tcsetattr(STDIN_FD, TCSANOW, &raw) };
    if set == 0 {
        if let Ok(mut saved) = SAVED_TERMIOS.lock() {
            *saved = Some(termios);
        }
    }
}

/// Restore the mode saved by `enable`.
#[cfg(target_os = "linux")]
pub fn disable() {
    use unix_termios::*;
    let saved = SAVED_TERMIOS.lock().ok().and_then(|mut guard| guard.take());
    if let Some(termios) = saved {
        // SAFETY: `termios` came from `tcgetattr` on the same descriptor.
        unsafe { tcsetattr(STDIN_FD, TCSANOW, &termios) };
    }
}

#[cfg(target_os = "macos")]
mod macos_termios {
    /// macOS `struct termios` from `<sys/termios.h>`.
    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct Termios {
        pub c_iflag: u64,
        pub c_oflag: u64,
        pub c_cflag: u64,
        pub c_lflag: u64,
        pub c_cc: [u8; 20],
        pub c_ispeed: u64,
        pub c_ospeed: u64,
    }

    unsafe extern "C" {
        pub fn tcgetattr(fd: i32, termios: *mut Termios) -> i32;
        pub fn tcsetattr(fd: i32, action: i32, termios: *const Termios) -> i32;
    }

    pub const TCSANOW: i32 = 0;
    pub const STDIN_FD: i32 = 0;

    pub const IGNBRK: u64 = 0x0001;
    pub const BRKINT: u64 = 0x0002;
    pub const PARMRK: u64 = 0x0008;
    pub const ISTRIP: u64 = 0x0020;
    pub const INLCR: u64 = 0x0040;
    pub const IGNCR: u64 = 0x0080;
    pub const ICRNL: u64 = 0x0100;
    pub const IXON: u64 = 0x0200;
    pub const OPOST: u64 = 0x0001;
    pub const ECHO: u64 = 0x0008;
    pub const ECHONL: u64 = 0x0010;
    pub const ICANON: u64 = 0x0100;
    pub const ISIG: u64 = 0x0080;
    pub const IEXTEN: u64 = 0x0400;
    pub const VMIN: usize = 16;
    pub const VTIME: usize = 17;
}

#[cfg(target_os = "macos")]
static SAVED_TERMIOS: std::sync::Mutex<Option<macos_termios::Termios>> =
    std::sync::Mutex::new(None);

/// Put stdin into raw mode on macOS, remembering the previous settings.
#[cfg(target_os = "macos")]
pub fn enable() {
    use macos_termios::*;
    let mut termios = Termios {
        c_iflag: 0,
        c_oflag: 0,
        c_cflag: 0,
        c_lflag: 0,
        c_cc: [0; 20],
        c_ispeed: 0,
        c_ospeed: 0,
    };
    // SAFETY: `tcgetattr` populates the Darwin `Termios` struct on stdin.
    if unsafe { tcgetattr(STDIN_FD, &mut termios) } != 0 {
        return;
    }
    let mut raw = termios;
    raw.c_iflag &= !(IGNBRK | BRKINT | PARMRK | ISTRIP | INLCR | IGNCR | ICRNL | IXON);
    raw.c_oflag &= !OPOST;
    raw.c_lflag &= !(ECHO | ECHONL | ICANON | ISIG | IEXTEN);
    raw.c_cc[VMIN] = 1;
    raw.c_cc[VTIME] = 0;
    // SAFETY: `tcsetattr` applies the modified Darwin `Termios` immediately.
    if unsafe { tcsetattr(STDIN_FD, TCSANOW, &raw) } == 0 {
        if let Ok(mut saved) = SAVED_TERMIOS.lock() {
            *saved = Some(termios);
        }
    }
}

/// Restore the macOS terminal mode saved by `enable`.
#[cfg(target_os = "macos")]
pub fn disable() {
    use macos_termios::*;
    let saved = SAVED_TERMIOS.lock().ok().and_then(|mut guard| guard.take());
    if let Some(termios) = saved {
        // SAFETY: `termios` came from `tcgetattr` on stdin.
        unsafe { tcsetattr(STDIN_FD, TCSANOW, &termios) };
    }
}

#[cfg(target_os = "windows")]
mod win32_console {
    pub const STD_INPUT_HANDLE: u32 = (-10i32) as u32;
    pub const ENABLE_PROCESSED_INPUT: u32 = 0x0001;
    pub const ENABLE_LINE_INPUT: u32 = 0x0002;
    pub const ENABLE_ECHO_INPUT: u32 = 0x0004;
    pub const ENABLE_VIRTUAL_TERMINAL_INPUT: u32 = 0x0200;

    unsafe extern "system" {
        pub fn GetStdHandle(n_std_handle: u32) -> isize;
        pub fn GetConsoleMode(h_console_handle: isize, lp_mode: *mut u32) -> i32;
        pub fn SetConsoleMode(h_console_handle: isize, dw_mode: u32) -> i32;
    }
}

#[cfg(target_os = "windows")]
static SAVED_CONSOLE_MODE: std::sync::Mutex<Option<u32>> = std::sync::Mutex::new(None);

/// Put the Windows console input handle into raw VT mode, saving the previous mode.
#[cfg(target_os = "windows")]
pub fn enable() {
    use win32_console::*;
    // SAFETY: standard Win32 console mode calls on `STD_INPUT_HANDLE`.
    unsafe {
        let handle = GetStdHandle(STD_INPUT_HANDLE);
        if handle == 0 || handle == -1 {
            return;
        }
        let mut mode: u32 = 0;
        if GetConsoleMode(handle, &mut mode) == 0 {
            return;
        }
        let raw = (mode & !(ENABLE_PROCESSED_INPUT | ENABLE_LINE_INPUT | ENABLE_ECHO_INPUT))
            | ENABLE_VIRTUAL_TERMINAL_INPUT;
        if SetConsoleMode(handle, raw) != 0 {
            if let Ok(mut saved) = SAVED_CONSOLE_MODE.lock() {
                *saved = Some(mode);
            }
        }
    }
}

/// Restore the Windows console input mode saved by `enable`.
#[cfg(target_os = "windows")]
pub fn disable() {
    use win32_console::*;
    let saved = SAVED_CONSOLE_MODE
        .lock()
        .ok()
        .and_then(|mut guard| guard.take());
    if let Some(mode) = saved {
        // SAFETY: `mode` was retrieved from `GetConsoleMode` on `STD_INPUT_HANDLE`.
        unsafe {
            let handle = GetStdHandle(STD_INPUT_HANDLE);
            if handle != 0 && handle != -1 {
                SetConsoleMode(handle, mode);
            }
        }
    }
}

/// Raw mode fallback for platforms without termios or Win32 console APIs.
#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
pub fn enable() {}

/// Raw mode fallback for platforms without termios or Win32 console APIs.
#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
pub fn disable() {}

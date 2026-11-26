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

/// Raw mode is a Linux-only refinement; elsewhere this is a no-op.
#[cfg(not(target_os = "linux"))]
pub fn enable() {}

/// Raw mode is a Linux-only refinement; elsewhere this is a no-op.
#[cfg(not(target_os = "linux"))]
pub fn disable() {}

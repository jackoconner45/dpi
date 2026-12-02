// Appending to the agent directory's debug log.
//
// Two callers need this for the same reason: while the interactive renderer owns the terminal, a line
// printed to it lands on top of a frame the renderer believes is already correct - it only repaints
// cells whose content changed - so the text, and whatever composer rows it covered, stay on screen. An
// extension's `console.error` and a handler failure both go here instead: readable afterwards, and
// unable to reach the painter.

use std::io::Write as _;

/// Appends `text` to `<agent_dir>/<app>-debug.log`, adding no newline of its own.
///
/// A failure to write is dropped. Every caller is already on a diagnostic path, and a log that cannot
/// be opened must not become a second failure - least of all one thrown back into an extension.
pub fn append_debug_log(text: &str) {
    // `DPI_DEBUG_LOG_PATH` redirects the log, which is what a test needs so it does not append its
    // probes to the log of whoever is running the suite. The agent directory is the default.
    let path = match std::env::var("DPI_DEBUG_LOG_PATH") {
        Ok(path) if !path.is_empty() => path,
        _ => crate::config::get_debug_log_path(&crate::config::PackageInfo::defaults()),
    };
    if let Some(parent) = std::path::Path::new(&path).parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
    else {
        return;
    };
    let _ = file.write_all(text.as_bytes());
}

/// Appends `text` as one line.
pub fn append_debug_line(text: &str) {
    append_debug_log(&format!("{text}\n"));
}

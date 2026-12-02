// The files dpi writes so a model can use output it was not shown in full.
//
// `utils/output-files.ts`. Every output file is created here, so where they are stored can change in
// one place. They go to the OS temp directory, and only the user may read them: output can carry
// private data, so they are created with mode 0600 and with `create_new`, which never follows a
// link someone else placed at the path.
//
// ## The streaming variant
//
// A file written while output streams in must never make the producing call fail: a full disk, a
// quota or an unwritable temp directory would otherwise abort a run in the middle of writing. The
// failure is recorded instead and reported by `close`, and the partial file is removed on the first
// failure because it would otherwise pass for the full output.
//
// The original's stream is a Node `WriteStream` and its promises are event-loop turns. `tokio`'s
// `fs` feature is not enabled for this crate, so writes here are blocking `std::fs` calls on the
// caller's thread; the observable contract (`result` flips to `failed`, `close` reports it) is the
// same.

use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use sha2::{Digest, Sha256};

/// The mode an output file is created with: readable and writable by its owner only.
#[cfg(unix)]
const OUTPUT_FILE_MODE: u32 = 0o600;

/// How long the random part of a name is, in bytes, before hex encoding.
const NAME_RANDOM_BYTES: usize = 8;

/// Distinguishes names when no OS random source is available.
static NAME_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Where streamed output ended up: a complete file, or why it could not be saved.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OutputFileResult {
    /// The file was opened; it is complete only once the stream is closed.
    Saved {
        /// Its path.
        path: PathBuf,
    },
    /// Writing failed; the file was removed when it had been created.
    Failed {
        /// Why the write failed, as the OS reported it.
        error: String,
    },
}

/// An output file written while output streams in.
#[derive(Debug)]
pub struct OutputFileStream {
    path: PathBuf,
    file: Option<std::fs::File>,
    failure: Option<String>,
}

impl OutputFileStream {
    /// Where the file is, or why it could not be written.
    #[must_use]
    pub fn result(&self) -> OutputFileResult {
        match &self.failure {
            Some(error) => OutputFileResult::Failed {
                error: error.clone(),
            },
            None => OutputFileResult::Saved {
                path: self.path.clone(),
            },
        }
    }

    /// Writes a chunk, recording a failure instead of returning it.
    ///
    /// A write after the first failure, or after `close`, does nothing: the original's stream is
    /// not writable then either, and writing to a closed descriptor would fail the whole file.
    pub fn write(&mut self, data: &[u8]) {
        let Some(file) = self.file.as_mut() else {
            return;
        };
        if let Err(error) = file.write_all(data) {
            self.fail(error);
        }
    }

    /// Flushes and closes the file, reporting whether the output is complete.
    pub fn close(&mut self) -> OutputFileResult {
        if let Some(mut file) = self.file.take() {
            if let Err(error) = file.flush() {
                self.fail(error);
            }
        }
        self.result()
    }

    /// Records the first failure and drops whatever was written.
    fn fail(&mut self, error: std::io::Error) {
        self.file = None;
        if self.failure.is_none() {
            self.failure = Some(error.to_string());
        }
        // A partial file would pass for the full output. The path is ours: `create_new` succeeded
        // before any write happened, so removing it cannot touch someone else's file.
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Writes `data` to a new output file and returns its path.
///
/// The extension includes the dot. Unlike the streaming variant, a failure here is returned: the
/// caller asked to write one thing and has nothing to report it through.
pub fn write_output_file(prefix: &str, extension: &str, data: &[u8]) -> std::io::Result<PathBuf> {
    let path = create_output_file_path(prefix, extension);
    let mut file = open_new(&path)?;
    file.write_all(data)?;
    file.flush()?;
    Ok(path)
}

/// Opens a new output file for streamed output.
///
/// The open happens here rather than on the first write, so a temp directory that cannot be written
/// is reported in the initial `result` and every later `write` is a no-op.
#[must_use]
pub fn create_output_file_stream(prefix: &str, extension: &str) -> OutputFileStream {
    let path = create_output_file_path(prefix, extension);
    match open_new(&path) {
        Ok(file) => OutputFileStream {
            path,
            file: Some(file),
            failure: None,
        },
        Err(error) => OutputFileStream {
            path,
            file: None,
            failure: Some(error.to_string()),
        },
    }
}

/// A new, unused path: `<dir>/<prefix>-<random hex><extension>`.
fn create_output_file_path(prefix: &str, extension: &str) -> PathBuf {
    let name = format!("{prefix}-{}{extension}", random_hex());
    std::env::temp_dir().join(name)
}

/// Opens `path` for writing, creating it only if it does not exist.
fn open_new(path: &Path) -> std::io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(OUTPUT_FILE_MODE);
    }
    options.open(path)
}

/// Sixteen hex characters, the shape `randomBytes(8).toString("hex")` produces.
///
/// `/dev/urandom` is the OS random source the original uses. When it is unavailable the name is
/// derived from the clock, the process id and a counter hashed with SHA-256: a name only has to be
/// unused, and `create_new` is what rejects a collision, so predictability is not what protects the
/// file.
fn random_hex() -> String {
    let mut bytes = [0u8; NAME_RANDOM_BYTES];
    if read_urandom(&mut bytes) {
        return to_hex(&bytes);
    }
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos() as u64);
    let mut hasher = Sha256::new();
    hasher.update(nanos.to_le_bytes());
    hasher.update(std::process::id().to_le_bytes());
    hasher.update(NAME_COUNTER.fetch_add(1, Ordering::Relaxed).to_le_bytes());
    let digest = hasher.finalize();
    bytes.copy_from_slice(&digest[..NAME_RANDOM_BYTES]);
    to_hex(&bytes)
}

/// Fills `bytes` from the OS random source, reporting whether that worked.
fn read_urandom(bytes: &mut [u8]) -> bool {
    let Ok(mut source) = std::fs::File::open("/dev/urandom") else {
        return false;
    };
    source.read_exact(bytes).is_ok()
}

/// Lowercase hex, two characters per byte.
fn to_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

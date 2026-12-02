// The prelude, compiled once and loaded from bytecode afterwards.
//
// The prelude is the original's text (`prelude.js`) and is evaluated in every fresh VM. Evaluating
// it costs two very different things: parsing and compiling the source (~1.1 ms) and *running* its
// lockdown, which freezes the built-in object graph (~5 ms). Only the first is avoidable: it is
// pure compilation with no observable effect until the code runs. QuickJS can compile a module to
// bytecode and load that bytecode back, so this module keeps one compiled copy of the prelude - in
// memory for the process, and on disk for the next process - and hands each new VM the bytecode
// instead of the source.
//
// What the bytecode is keyed by: the prelude's own bytes, the target's pointer width and
// endianness, and a format version. That is not a cryptographic identity, so a failed load is
// survivable rather than impossible: [`factory`] falls back to compiling from source and rewrites
// the cache. QuickJS itself rejects a bytecode file whose version, endianness or atoms do not
// match, which is what makes that fallback work.
//
// The cache lives in `~/dpi/cache/dpi-codemode` and is one small file: it exists to save compile
// time, not to grow. Nothing per-execution is written there.

use std::path::PathBuf;
use std::sync::OnceLock;

use rquickjs::module::Declared;
use rquickjs::{Ctx, Function, Module, WriteOptions};

use crate::limits::PRELUDE_FILENAME;

/// The prelude source, unchanged; see `prelude.js` and the oracle's hash of it.
pub(crate) const PRELUDE_SOURCE: &str = include_str!("prelude.js");

/// Version of the artefact layout and of what the cache key means. Bump to invalidate every entry
/// when the way bytecode is produced or loaded changes.
const CACHE_FORMAT: u32 = 1;

/// The compiled prelude for this process: filled by the first execution, then reused by every VM.
///
/// The buffer is a process-wide static because QuickJS reads bytecode in ROM mode and keeps
/// pointers into it, so the bytes must outlive every VM that loads them.
static PRELUDE_BYTECODE: OnceLock<Vec<u8>> = OnceLock::new();

/// The name the compiled module exports the prelude factory under.
const EXPORT: &str = "default";

/// The prelude as a module, so it can be compiled to bytecode.
///
/// A module is the only bytecode rquickjs can write and read back. The prelude is a single
/// expression, so `export default` wraps it without changing the function it evaluates to: the
/// body is already `"use strict"`, and the compiled function keeps its own source, so
/// `Function.prototype.toString()` inside a script still shows the prelude's text.
fn module_source() -> Vec<u8> {
    let mut source = Vec::with_capacity(PRELUDE_SOURCE.len() + 16);
    source.extend_from_slice(b"export default ");
    source.extend_from_slice(PRELUDE_SOURCE.as_bytes());
    source
}

/// Compiles the prelude to bytecode in `ctx` and evaluates it.
///
/// This is the cache-miss path: it does exactly the work a source evaluation would do (compile,
/// then run), plus producing the artefact.
fn compile<'js>(ctx: &Ctx<'js>) -> Result<(Function<'js>, Vec<u8>), String> {
    let module = Module::declare(ctx.clone(), PRELUDE_FILENAME, module_source())
        .map_err(|error| format!("Failed to evaluate the prelude: {error}"))?;
    // Source is kept: it is what `Function.prototype.toString()` of a prelude function reports, and
    // the original's prelude is evaluated from source. Debug information is kept too, so a frame in
    // an error's stack still has the prelude's line numbers.
    let bytecode = module
        .write(WriteOptions {
            strip_source: false,
            strip_debug: false,
            ..Default::default()
        })
        .map_err(|error| format!("Failed to compile the prelude: {error}"))?;
    let factory = evaluate(ctx, module)?;
    Ok((factory, bytecode))
}

/// Loads a compiled prelude into `ctx` and evaluates it.
///
/// `Module::load` is unsafe because it cannot check that its bytes are QuickJS bytecode at all. The
/// bytes here come from [`PRELUDE_BYTECODE`], which is only ever set from this process's own
/// [`compile`] output or from a cache file whose bytes this function has already accepted once, and
/// QuickJS validates the bytecode's version, endianness and atoms itself and reports an error rather
/// than reading out of bounds. Every caller treats an error as "compile from source instead".
#[allow(unsafe_code)]
fn load<'js>(ctx: &Ctx<'js>, bytes: &'static [u8]) -> Result<Function<'js>, String> {
    // SAFETY: the bytes are this build's own compiled prelude, kept alive for the process.
    let module = unsafe { Module::load(ctx.clone(), bytes) }
        .map_err(|error| format!("the cached prelude did not load: {error}"))?;
    evaluate(ctx, module)
}

/// Evaluates a declared module and returns the factory it exports.
fn evaluate<'js>(ctx: &Ctx<'js>, module: Module<'js, Declared>) -> Result<Function<'js>, String> {
    let (module, promise) = module
        .eval()
        .map_err(|error| format!("Failed to evaluate the prelude: {error}"))?;
    // The prelude has no imports and no `await`, so its body has run by the time `eval` returns;
    // draining the queue keeps the module's promise from being left as work for the script's drain.
    while ctx.execute_pending_job() {}
    drop(promise);
    module
        .get(EXPORT)
        .map_err(|error| format!("Failed to evaluate the prelude: {error}"))
}

/// The prelude factory for this VM: from bytecode when this process already has it, otherwise from
/// the disk cache, otherwise by compiling from source (and caching the result).
pub(crate) fn factory<'js>(ctx: &Ctx<'js>) -> Result<Function<'js>, String> {
    if PRELUDE_BYTECODE.get().is_none() {
        // A previous process may have left the artefact; the read is small and happens once.
        if let Some(bytes) = disk_bytes() {
            let _ = PRELUDE_BYTECODE.set(bytes);
        }
    }
    if let Some(bytes) = PRELUDE_BYTECODE.get() {
        if let Ok(factory) = load(ctx, bytes.as_slice()) {
            return Ok(factory);
        }
        // A stale or damaged artefact: the source path below replaces it for this process, and
        // `write_disk` replaces the file.
    }
    let (factory, bytecode) = compile(ctx)?;
    write_disk(&bytecode);
    let _ = PRELUDE_BYTECODE.set(bytecode);
    Ok(factory)
}

/// Where the cache lives: `$HOME/dpi/cache/dpi-codemode`, or none when there is no home directory.
fn cache_dir() -> Option<PathBuf> {
    let home = std::env::var_os("HOME")?;
    if home.is_empty() {
        return None;
    }
    Some(
        PathBuf::from(home)
            .join("dpi")
            .join("cache")
            .join("dpi-codemode"),
    )
}

/// The cache file for this prelude and target.
fn cache_path() -> Option<PathBuf> {
    let mut key: u64 = 0xcbf2_9ce4_8422_2325;
    let mut feed = |bytes: &[u8]| {
        for byte in bytes {
            key ^= u64::from(*byte);
            key = key.wrapping_mul(0x0000_0100_0000_01b3);
        }
    };
    feed(&CACHE_FORMAT.to_le_bytes());
    feed(PRELUDE_SOURCE.as_bytes());
    feed(std::env::consts::ARCH.as_bytes());
    feed(&[(usize::BITS / 8) as u8]);
    feed(&[u8::from(cfg!(target_endian = "big"))]);
    Some(cache_dir()?.join(format!("prelude-{key:016x}.qbc")))
}

/// The cached bytecode, if a previous process wrote it.
fn disk_bytes() -> Option<Vec<u8>> {
    let bytes = std::fs::read(cache_path()?).ok()?;
    // A truncated or empty file cannot be bytecode; skip it rather than hand it to the engine.
    if bytes.len() < 16 {
        return None;
    }
    Some(bytes)
}

/// Writes the bytecode for the next process, atomically and without failing the execution.
///
/// A cache is an optimisation: a read-only home, a full disk or a concurrent writer must not turn
/// into a script failure, so every error here is dropped.
fn write_disk(bytecode: &[u8]) {
    const MAX_CACHE_BYTES: usize = 256 * 1024;
    if bytecode.is_empty() || bytecode.len() > MAX_CACHE_BYTES {
        return;
    }
    let Some(path) = cache_path() else {
        return;
    };
    let Some(dir) = path.parent() else {
        return;
    };
    if std::fs::create_dir_all(dir).is_err() {
        return;
    }
    let temporary = path.with_extension(format!("qbc.{}.tmp", std::process::id()));
    if std::fs::write(&temporary, bytecode).is_err() {
        let _ = std::fs::remove_file(&temporary);
        return;
    }
    if std::fs::rename(&temporary, &path).is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_cache_path_is_stable_and_namespaced() {
        let path = cache_path().expect("a home directory");
        assert!(path.starts_with(cache_dir().expect("a home directory")));
        let name = path.file_name().expect("a file name").to_string_lossy();
        assert!(
            name.starts_with("prelude-") && name.ends_with(".qbc"),
            "{name}"
        );
        assert_eq!(path, cache_path().expect("a home directory"));
    }

    #[test]
    fn the_module_source_wraps_the_prelude_unchanged() {
        let text = String::from_utf8(module_source()).expect("utf-8");
        assert!(text.starts_with("export default (function (bridge, toolsJson"));
        assert!(text.ends_with(PRELUDE_SOURCE));
    }

    #[test]
    fn compiled_bytecode_loads_into_a_fresh_vm() {
        let first = rquickjs::Runtime::new().expect("a runtime");
        let context = rquickjs::Context::full(&first).expect("a context");
        let bytecode = context
            .with(|ctx| compile(&ctx).map(|(_factory, bytecode)| bytecode))
            .expect("the prelude compiles");
        let leaked: &'static [u8] = Box::leak(bytecode.into_boxed_slice());

        // A second runtime loads the bytecode and produces a working prelude.
        let second = rquickjs::Runtime::new().expect("a runtime");
        let context = rquickjs::Context::full(&second).expect("a context");
        context.with(|ctx| {
            let factory = load(&ctx, leaked).expect("the bytecode loads");
            let bridge = Function::new(
                ctx.clone(),
                |_: rquickjs::function::Opt<rquickjs::Value>| {},
            )
            .expect("a bridge");
            let api: rquickjs::Object = factory
                .call((bridge, "[]".to_string(), "[]".to_string(), "{}".to_string()))
                .expect("the prelude initializes");
            let run: Function = api.get("run").expect("run is exported");
            drop(run);
        });
    }
}

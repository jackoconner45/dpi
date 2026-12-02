// highlight.js, running in QuickJS.
//
// `utils/syntax-highlight.ts` is `highlight.js` plus a theme: `hljs.highlight(code, { language,
// ignoreIllegals: true }).value` produces `<span class="hljs-…">` markup, and the theme's span
// scanner ([`super::syntax_highlight::render_html`]) turns it into coloured text. The scanner is
// ported; the highlighter is a per-language state machine built out of regular expressions, and
// reimplementing 191 grammars by hand is a different project with a guaranteed drift risk.
//
// So the highlighter *is* highlight.js: the vendored 10.7.3 modules ([`highlight_assets`], the same
// version `packages/coding-agent` depends on) are loaded into the QuickJS runtime this workspace
// already embeds, once, on a thread of their own. A call is a channel round trip, so the answer is
// the library's own, byte for byte - the class names, their nesting, `ignoreIllegals`, and the
// spelling of every entity all come from the same source the original runs.
//
// ## Why a thread, and why one
//
// A QuickJS context is `!Send` and owns its thread; the TUI renders on the main thread and the agent
// runs its own, and both draw code. The engine is a single lazily-started thread with a request
// queue, which keeps one copy of 191 grammars in memory instead of one per caller, and means a
// highlight never contends with an extension's VM.
//
// A failed start (no QuickJS on this platform, a grammar that throws while registering) is reported
// once and remembered: every later call answers `None`, and the caller takes the original's
// unsupported-language branch. That is deliberate - a TUI that cannot highlight is the original's
// behaviour for an unknown language, not a reason to fail a render.
//
// ## What is not the same as the original
//
// Nothing observable: the same library, the same version, the same options. Timing differs - the
// original's `loadAllHighlightLanguages()` imports the full bundle asynchronously at startup while
// this registers the grammars on the first call - so `getHighlightLanguageCount` (which
// `CodeHighlighter`'s cache key includes, because a late registration must invalidate a cached
// result) reads the full set from the first call rather than growing. A cache key that counts 191
// earlier than the original counts them is still a *different* key after a theme change, which is
// what the count is for.

use std::collections::HashMap;
use std::sync::mpsc::{Sender, SyncSender, sync_channel};
use std::sync::{Mutex, OnceLock};

/// One language module's factory, keyed by the id highlight.js registers it under.
///
/// `supportsLanguage(name)` in the original is `hljs.getLanguage(name) !== undefined`, which resolves
/// aliases (`ts` → `typescript`) and rejects an unknown id, so it has to be asked of the library
/// rather than answered from this table's keys.
#[derive(Clone, Debug)]
pub struct Highlighted {
    /// The `<span class="hljs-…">` markup, exactly as `hljs.highlight(...).value` produced it.
    pub html: String,
}

/// A request to the engine thread.
struct Request {
    code: String,
    language: String,
    reply: SyncSender<Option<Highlighted>>,
}

/// The only handle callers hold. Dropping it does not stop the thread (it is a process-wide engine).
static ENGINE: OnceLock<Option<Sender<Request>>> = OnceLock::new();

/// Why the engine could not start, for the diagnostic a host may print.
static ENGINE_ERROR: OnceLock<Mutex<Option<String>>> = OnceLock::new();

fn error_slot() -> &'static Mutex<Option<String>> {
    ENGINE_ERROR.get_or_init(|| Mutex::new(None))
}

/// The reason no highlight will ever be produced, or `None` while the engine is healthy.
#[must_use]
pub fn engine_error() -> Option<String> {
    error_slot().lock().ok().and_then(|slot| slot.clone())
}

/// How many grammars are registered, `getHighlightLanguageCount()`.
///
/// The original counts what `hljs` holds, which grows when `loadAllHighlightLanguages()` finishes.
/// The port registers the whole vendored set at once, so this is the size of that set from the first
/// call. Callers use it as a cache-key component, not as a progress bar.
#[must_use]
pub fn language_count() -> usize {
    super::highlight_assets::LANGUAGES.len()
}

/// Whether `name` is a language highlight.js knows, `supportsLanguage(name)`.
///
/// Asked of the engine (which is what resolves an alias or an extension-style name), with a small
/// memo in front of it: the answer cannot change once the grammars are registered.
#[must_use]
pub fn supports_language(name: &str) -> bool {
    static MEMO: OnceLock<Mutex<HashMap<String, bool>>> = OnceLock::new();
    let memo = MEMO.get_or_init(|| Mutex::new(HashMap::new()));
    if let Some(answer) = memo.lock().ok().and_then(|map| map.get(name).copied()) {
        return answer;
    }
    let answer = highlight(name, "").is_some();
    if let Ok(mut map) = memo.lock() {
        map.insert(name.to_owned(), answer);
    }
    answer
}

/// `hljs.highlight(code, { language, ignoreIllegals: true }).value`, or `None` when the language is
/// unknown or the engine is unavailable.
///
/// An empty `code` is a real call: the original highlights it and gets `""`, which the caller splits
/// into one empty line.
#[must_use]
pub fn highlight_html(code: &str, language: &str) -> Option<String> {
    highlight(language, code).map(|highlighted| highlighted.html)
}

/// The one call the engine answers: highlight `code` as `language`, or answer `None` for a language
/// it does not know (which is also how a failing engine answers).
fn highlight(language: &str, code: &str) -> Option<Highlighted> {
    let sender = ENGINE.get_or_init(start_engine).as_ref()?;
    let (reply, answer) = sync_channel(1);
    let request = Request {
        code: code.to_owned(),
        language: language.to_owned(),
        reply,
    };
    if sender.send(request).is_err() {
        record_error("the highlighter thread stopped".to_owned());
        return None;
    }
    // A grammar is a backtracing state machine; a pathological block could run long. The original
    // would block V8 for as long as it takes, but this renderer holds the UI thread, so a dead
    // grammar costs one frame's colour rather than the session.
    match answer.recv_timeout(std::time::Duration::from_secs(5)) {
        Ok(highlighted) => highlighted,
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
            record_error("a highlight did not answer within five seconds".to_owned());
            None
        }
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
            record_error("the highlighter thread stopped".to_owned());
            None
        }
    }
}

fn record_error(message: String) {
    if let Ok(mut slot) = error_slot().lock() {
        if slot.is_none() {
            *slot = Some(message);
        }
    }
}

/// Starts the engine thread. `None` when QuickJS could not be brought up at all.
fn start_engine() -> Option<Sender<Request>> {
    let (sender, receiver) = std::sync::mpsc::channel::<Request>();
    let (ready_tx, ready_rx) = sync_channel::<Result<(), String>>(1);
    std::thread::Builder::new()
        .name("dpi-highlighter".to_owned())
        .spawn(move || engine_thread(receiver, ready_tx))
        .ok()?;
    match ready_rx.recv_timeout(std::time::Duration::from_secs(30)) {
        Ok(Ok(())) => Some(sender),
        Ok(Err(message)) => {
            record_error(message);
            None
        }
        Err(_) => {
            record_error(
                "the highlighter did not register its grammars within thirty seconds".to_owned(),
            );
            None
        }
    }
}

/// The engine thread: build the runtime, register every grammar, then answer requests.
fn engine_thread(
    receiver: std::sync::mpsc::Receiver<Request>,
    ready: SyncSender<Result<(), String>>,
) {
    use rquickjs::{Context, Runtime};

    let runtime = match Runtime::new() {
        Ok(runtime) => runtime,
        Err(error) => {
            let _ = ready.send(Err(format!("the highlighter's QuickJS runtime: {error}")));
            return;
        }
    };
    let context = match Context::full(&runtime) {
        Ok(context) => context,
        Err(error) => {
            let _ = ready.send(Err(format!("the highlighter's QuickJS context: {error}")));
            return;
        }
    };
    let registered = context.with(|ctx| -> Result<(), String> {
        ctx.eval::<(), _>(SHIM)
            .map_err(|error| format!("the highlighter's module shim: {error}"))?;
        ctx.eval::<(), _>(format!(
            "__load('highlight.js/core', {}); globalThis.__hljs = __require('highlight.js/core');",
            js_string(super::highlight_assets::CORE)
        ))
        .map_err(|error| format!("highlight.js core: {error}"))?;
        for (name, source) in super::highlight_assets::LANGUAGES {
            let program = format!(
                "(function () {{\n\
                   var factory = __load({name}, {source});\n\
                   __hljs.registerLanguage({name}, factory);\n\
                 }})(), undefined;",
                name = js_string(name),
                source = js_string(source),
            );
            ctx.eval::<(), _>(program)
                .map_err(|error| format!("highlight.js grammar {name}: {error}"))?;
        }
        Ok(())
    });
    match registered {
        Ok(()) => {
            let _ = ready.send(Ok(()));
        }
        Err(message) => {
            let _ = ready.send(Err(message));
            return;
        }
    }
    while let Ok(request) = receiver.recv() {
        let answer = context.with(|ctx| -> Option<Highlighted> {
            let program = format!(
                "(() => {{\n\
                   var language = __hljs.getLanguage({language});\n\
                   if (!language) return JSON.stringify(null);\n\
                   return JSON.stringify({{\n\
                     html: __hljs.highlight({code}, {{ language: {language}, ignoreIllegals: true }}).value\n\
                   }});\n\
                 }})()",
                language = js_string(&request.language),
                code = js_string(&request.code),
            );
            let text: String = ctx.eval(program).ok()?;
            let value: serde_json::Value = serde_json::from_str(&text).ok()?;
            let html = value.get("html")?.as_str()?.to_owned();
            Some(Highlighted { html })
        });
        let _ = request.reply.send(answer);
    }
}

/// A JavaScript string literal for `value`, escaping what a literal cannot carry raw.
fn js_string(value: &str) -> String {
    match serde_json::to_string(value) {
        Ok(text) => text,
        // A string of invalid UTF-16 cannot come from Rust's `str`, so this is unreachable; the
        // fallback keeps the caller's signature total.
        Err(_) => "\"\"".to_owned(),
    }
}

/// The CommonJS shim: highlight.js's modules are `module.exports = …`, and `core.js` is a UMD file
/// that ends the same way. Each module is evaluated with its own `module`/`exports`, the way Node
/// does it, and `require` answers only what has already been loaded - the grammars need nothing.
const SHIM: &str = r#"
    globalThis.__mods = Object.create(null);
    globalThis.__require = function (id) {
        if (Object.prototype.hasOwnProperty.call(__mods, id)) return __mods[id].exports;
        throw new Error("highlight.js module not loaded: " + id);
    };
    globalThis.__load = function (name, source) {
        var module = { exports: {} };
        __mods[name] = module;
        (new Function("module", "exports", "require", source))(module, module.exports, __require);
        return module.exports;
    };
"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn python_highlights_the_way_highlight_js_does() {
        // The recorded answer of `hljs.highlight(sample, {language: "python", ignoreIllegals: true})`
        // under highlight.js 10.7.3.
        let sample = "def greet(name):\n    # say hi\n    print(\"hello\" + name)\n    return 42\n";
        let html = highlight_html(sample, "python")
            .unwrap_or_else(|| panic!("python is a highlight.js language: {:?}", engine_error()));
        assert_eq!(
            html,
            "<span class=\"hljs-function\"><span class=\"hljs-keyword\">def</span> <span class=\"hljs-title\">greet</span>(<span class=\"hljs-params\">name</span>):</span>\n    <span class=\"hljs-comment\"># say hi</span>\n    <span class=\"hljs-built_in\">print</span>(<span class=\"hljs-string\">&quot;hello&quot;</span> + name)\n    <span class=\"hljs-keyword\">return</span> <span class=\"hljs-number\">42</span>\n"
        );
    }

    #[test]
    fn an_unknown_language_is_refused_not_guessed() {
        assert!(highlight_html("x", "not-a-language").is_none());
        assert!(!supports_language("not-a-language"));
        assert!(supports_language("python"));
        assert!(
            supports_language("py"),
            "an alias resolves, as `getLanguage` does"
        );
    }

    #[test]
    fn the_count_is_the_vendored_set() {
        assert_eq!(
            language_count(),
            super::super::highlight_assets::LANGUAGES.len()
        );
        assert!(language_count() > 150, "the whole bundle is registered");
    }
}

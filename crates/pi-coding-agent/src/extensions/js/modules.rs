// The module surface an extension's source may import, and the transform that lets this engine read it.
//
// Pi loads an extension with `jiti`: the file's `import`s are resolved - against a virtual module table
// for the workspace packages, against the file system for a relative one - its statements are compiled,
// and its `export default` factory is what the loader keeps.
//
// ## Two paths, because there are two module systems
//
// An ES module is compiled and linked by QuickJS itself: `engine.rs` declares it and
// `extensions/js/module_loader.rs` answers each specifier through `Runtime::set_loader`, so `import`,
// `export { … }`, `import.meta`, `import()` and top-level `await` are the engine's own semantics. That
// is the path every extension Pi ships or npm publishes takes.
//
// A CommonJS extension - `module.exports = function (api) {...}`, which is what a hand-written file in
// a user's agent directory usually is - has no module statements to link. It is evaluated through
// `__runModule`, and [`to_common_js`] is what makes that path accept the ES-module spelling too: it
// rewrites the statements into the shape `__require` reads. This is the fallback, and its grammar is
// deliberately small (a single-line `import`, an `export` naming a declaration); the errors it raises
// name the line, and a file that hits one is a file whose statements QuickJS would have linked
// natively had [`crate::extensions::js::type_erasure::is_es_module`] seen them first.
//
// ## What the built-in modules are, and what they are not
//
// `modules.js` answers `node:path`, `node:os`, `node:fs`, `node:fs/promises`, `node:crypto`,
// `node:child_process`, `@earendil-works/pi-ai` and `@earendil-works/pi-coding-agent`, plus the legacy
// `@mariozechner` spellings and the two TypeBox spellings, which Pi's own virtual-module table also
// serves. The table below is `BUILTINS`: the specifiers both paths accept. `node:child_process` is
// served but its two members throw: they need a subprocess event loop this thread does not run. A
// specifier outside the table is refused by name, listing what is served, because a bare
// `Error: Cannot find module` would not tell an extension author which build they are in.
//
// ## The one place a Node error code matters
//
// The file system members answer an envelope, `{ ok: true, value }` or `{ ok: false, code, message }`.
// sudo's temp-file writer retries on `EEXIST` and rethrows anything else, so the code is behaviour, not
// decoration: `std::io::ErrorKind` is mapped back to the `ENOENT`/`EEXIST`/`EACCES` an extension compares.

use std::io::Write as _;
use std::path::{Path, PathBuf};

use rquickjs::{Ctx, Function, Object, Result as JsResult};
use serde_json::{Value as Json, json};

use crate::extensions::js::type_erasure::erase_extension_source;
use crate::utils::paths::sorted_dir_entries;

/// The JavaScript half of the module surface, evaluated after `prelude.js` and before the extension.
pub(crate) const MODULE_SOURCE: &str = include_str!("modules.js");

/// The additional virtual modules, one file each, evaluated after [`MODULE_SOURCE`].
///
/// `modules.js` builds the core Node surface and the registry; these carry the surfaces that are
/// large enough to deserve their own file - the Node modules a real npm extension imports, TypeBox's
/// checker, and the four Pi packages an extension is written against (`pi-tui`, `pi-ai`,
/// `pi-agent-core`, `pi-coding-agent`). Each is an IIFE that registers itself through
/// `__piRuntime.install`, and each is evaluated before any extension module is linked, so the
/// specifier table below can name it.
///
/// The order matters only for the runtime object: every one of them reads `__piRuntime`, which
/// `modules.js` installs.
pub(crate) const EXTRA_SOURCES: &[(&str, &str)] = &[
    (
        "virtual/node_extra.js",
        include_str!("virtual/node_extra.js"),
    ),
    ("virtual/typebox.js", include_str!("virtual/typebox.js")),
    ("virtual/pi_ai.js", include_str!("virtual/pi_ai.js")),
    (
        "virtual/pi_agent_core.js",
        include_str!("virtual/pi_agent_core.js"),
    ),
    // Before `pi_tui.js`, which exports its members: `Key`, `matchesKey` and `parseKey` are the
    // keyboard surface, and it is large enough to be its own file.
    (
        "virtual/pi_tui_keys.js",
        include_str!("virtual/pi_tui_keys.js"),
    ),
    ("virtual/pi_tui.js", include_str!("virtual/pi_tui.js")),
    (
        "virtual/pi_coding_agent.js",
        include_str!("virtual/pi_coding_agent.js"),
    ),
];

/// Every specifier this build serves, and the `modules.js` id that answers it.
///
/// Pi's table is `core/extensions/virtual-modules.ts`; this is the same set, so an extension written
/// against Pi's own table links here without being edited. `typebox` answers the `Type` builders,
/// `typebox/compile` the `Compile` checker, and `typebox/value` the `Value` helpers; the
/// `@mariozechner` spellings are the legacy package names Pi still serves.
const BUILTINS: &[(&str, &str)] = &[
    ("node:path", "path"),
    ("node:os", "os"),
    ("node:fs", "fs"),
    ("node:fs/promises", "fs/promises"),
    ("node:crypto", "crypto"),
    ("node:child_process", "child_process"),
    ("node:util", "util"),
    ("node:events", "events"),
    ("node:buffer", "buffer"),
    ("node:url", "url"),
    ("node:assert", "assert"),
    ("node:assert/strict", "assert"),
    ("node:perf_hooks", "perf_hooks"),
    ("node:module", "module"),
    ("node:stream", "stream"),
    ("node:stream/promises", "stream/promises"),
    ("node:readline", "readline"),
    ("node:net", "net"),
    ("node:http", "http"),
    ("node:https", "https"),
    ("node:tty", "tty"),
    ("node:zlib", "zlib"),
    ("node:querystring", "querystring"),
    ("node:string_decoder", "string_decoder"),
    ("node:timers", "timers"),
    ("node:timers/promises", "timers/promises"),
    ("node:worker_threads", "worker_threads"),
    ("node:process", "process"),
    ("node:test", "test"),
    ("node:async_hooks", "async_hooks"),
    ("node:diagnostics_channel", "diagnostics_channel"),
    ("@earendil-works/pi-ai", "pi-ai"),
    ("@earendil-works/pi-ai/compat", "pi-ai"),
    ("@earendil-works/pi-ai/models", "pi-ai"),
    ("@earendil-works/pi-ai/oauth", "pi-ai"),
    ("@earendil-works/pi-ai/providers/all", "pi-ai"),
    ("@mariozechner/pi-ai", "pi-ai"),
    ("@mariozechner/pi-ai/compat", "pi-ai"),
    ("@mariozechner/pi-ai/models", "pi-ai"),
    ("@mariozechner/pi-ai/oauth", "pi-ai"),
    ("@mariozechner/pi-ai/providers/all", "pi-ai"),
    ("@earendil-works/pi-agent-core", "pi-agent-core"),
    ("@mariozechner/pi-agent-core", "pi-agent-core"),
    ("@earendil-works/pi-tui", "pi-tui"),
    ("@mariozechner/pi-tui", "pi-tui"),
    ("@earendil-works/pi-coding-agent", "pi-coding-agent"),
    ("@mariozechner/pi-coding-agent", "pi-coding-agent"),
    ("typebox", "typebox"),
    ("@sinclair/typebox", "typebox"),
    ("typebox/compile", "typebox-compile"),
    ("@sinclair/typebox/compile", "typebox-compile"),
    ("typebox/value", "typebox-value"),
    ("@sinclair/typebox/value", "typebox-value"),
    // npm packages an extension imports by name, answered by `virtual/node_extra.js`
    ("yaml", "yaml"),
    ("jiti", "jiti"),
    ("typescript", "typescript"),
];

/// What a specifier resolved to.
#[derive(Debug)]
pub(crate) enum Resolved {
    /// One of the built-in modules, by its `modules.js` id.
    Builtin(&'static str),
    /// A file beside the importing one, read and transformed.
    File {
        /// The resolved path, which is the module's cache key.
        path: String,
        /// Its CommonJS body.
        source: String,
    },
}

/// The built-ins Node serves only with the `node:` prefix.
///
/// Every other built-in answers its bare spelling too (`fs` is `node:fs`), which is what Node does
/// and what a published extension relies on: `import { promises as fs } from "fs"` is the ordinary
/// spelling, and it was a load failure here until the alias existed.
const PREFIX_ONLY: &[&str] = &["test", "test/reporters", "sea", "sqlite", "quic"];

/// The specifiers this build serves, in the order a refusal lists them.
#[must_use]
pub(crate) fn builtin_specifiers() -> Vec<&'static str> {
    BUILTINS.iter().map(|(specifier, _)| *specifier).collect()
}

/// The `modules.js` id that answers `specifier`, when this build serves it.
///
/// A bare specifier is answered by its `node:`-prefixed twin, which is Node's own rule: `fs` and
/// `node:fs` are one module, and only [`PREFIX_ONLY`] refuses the bare spelling. Both spellings are
/// distinct module names to the ES module loader, which is harmless - each wraps the same object.
#[must_use]
pub(crate) fn builtin_id(specifier: &str) -> Option<&'static str> {
    if let Some((_, id)) = BUILTINS.iter().find(|(name, _)| *name == specifier) {
        return Some(id);
    }
    if PREFIX_ONLY.contains(&specifier) {
        return None;
    }
    BUILTINS
        .iter()
        .find(|(name, _)| name.strip_prefix("node:") == Some(specifier))
        .map(|(_, id)| *id)
}

/// What `specifier` names, when imported from the file at `from`.
///
/// # Errors
///
/// The specifier is not served, or the file it names could not be read or transformed. The message is
/// the one a load failure carries, so it names the specifier and what would have answered it.
pub(crate) fn resolve(from: &str, specifier: &str) -> Result<Resolved, String> {
    if let Some(id) = builtin_id(specifier) {
        return Ok(Resolved::Builtin(id));
    }
    if specifier.starts_with("./") || specifier.starts_with("../") || specifier.starts_with('/') {
        let base = Path::new(from)
            .parent()
            .map_or_else(PathBuf::new, Path::to_path_buf);
        let path = collapse(&base.join(specifier));
        let path = path
            .to_str()
            .ok_or_else(|| format!("`{specifier}` resolves to a path that is not valid UTF-8"))?
            .to_owned();
        let text = std::fs::read_to_string(&path)
            .map_err(|error| format!("`{specifier}` could not be read ({path}): {error}"))?;
        let text = erase_extension_source(Path::new(&path), &text)
            .map_err(|error| format!("`{specifier}` could not be loaded: {error}"))?;
        let source = to_common_js(&text)
            .map_err(|error| format!("`{specifier}` could not be loaded: {error}"))?;
        return Ok(Resolved::File { path, source });
    }
    // A bare specifier: an installed package under `node_modules`, resolved the way Node does.
    if let Some(package_path) = resolve_package(from, specifier) {
        let path = package_path.to_string_lossy().into_owned();
        let text = std::fs::read_to_string(&package_path)
            .map_err(|error| format!("`{specifier}` could not be read ({path}): {error}"))?;
        let text = erase_extension_source(&package_path, &text)
            .map_err(|error| format!("`{specifier}` could not be loaded: {error}"))?;
        let source = to_common_js(&text)
            .map_err(|error| format!("`{specifier}` could not be loaded: {error}"))?;
        return Ok(Resolved::File { path, source });
    }
    Err(format!(
        "`{specifier}` is not a module this build serves; it serves {}",
        builtin_specifiers().join(", ")
    ))
}

/// Resolves a bare specifier (`some-package`, `some-package/sub`) against `node_modules`.
///
/// Pi's loader is `jiti`, which resolves the way Node does: walking up from the importing file's
/// directory, looking for `<dir>/node_modules/<name>`, honouring the package's own `exports`/`main`
/// and falling back to `index.js`/`index.ts`. An extension published on npm imports its own subpaths
/// (`pi-subagents/src/...`), so both halves matter.
///
/// Returns `None` when no package directory exists, so the caller keeps the refusal that names what
/// this build serves rather than a bare "cannot find module".
pub(crate) fn resolve_package(from: &str, specifier: &str) -> Option<PathBuf> {
    if specifier.starts_with('.') || specifier.starts_with('/') || specifier.contains(':') {
        return None;
    }
    // `from` is a module name, which the ES module path spells as a file URL and the CommonJS path
    // spells as a path. `Path::new("file:///...").parent()` is not the importing directory, so the
    // scheme is stripped here: the walk must start beside the importer or it never finds a package.
    let from = from.strip_prefix("file://").unwrap_or(from);
    let base = Path::new(from).parent()?.to_path_buf();
    let (package, subpath) = match specifier.split_once('/') {
        Some((scope, rest)) if scope.starts_with('@') => match rest.split_once('/') {
            Some((name, tail)) => (format!("{scope}/{name}"), tail.to_owned()),
            None => (specifier.to_owned(), String::new()),
        },
        Some((name, rest)) => (name.to_owned(), rest.to_owned()),
        None => (specifier.to_owned(), String::new()),
    };
    for ancestor in base.ancestors() {
        let root = ancestor.join("node_modules").join(&package);
        if !root.is_dir() {
            continue;
        }
        // An explicit subpath first: `./sub` may be a file or a directory with an index.
        if !subpath.is_empty() {
            let candidate = root.join(&subpath);
            if let Some(path) = probe_module_path(&candidate) {
                return Some(path);
            }
        }
        // Then the package's own entry, which `exports` or `main` names.
        for entry in package_entries(&root) {
            if let Some(path) = probe_module_path(&root.join(entry)) {
                return Some(path);
            }
        }
        for fallback in ["index.js", "index.ts", "index.mjs", "index.cjs"] {
            let candidate = root.join(fallback);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

/// `path` as a module file, adding the extension a bundler would add.
fn probe_module_path(path: &Path) -> Option<PathBuf> {
    if path.is_file() {
        return Some(path.to_path_buf());
    }
    for suffix in [".js", ".ts", ".mjs", ".cjs", ".jsx", ".tsx"] {
        let candidate =
            path.with_file_name(format!("{}{suffix}", path.file_name()?.to_string_lossy()));
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    for index in ["index.js", "index.ts", "index.mjs"] {
        let candidate = path.join(index);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

/// The entry files a package's `package.json` names, most specific first.
fn package_entries(root: &Path) -> Vec<String> {
    let text = match std::fs::read_to_string(root.join("package.json")) {
        Ok(text) => text,
        Err(_) => return Vec::new(),
    };
    let document: Json = match serde_json::from_str(&text) {
        Ok(document) => document,
        Err(_) => return Vec::new(),
    };
    let mut entries = Vec::new();
    // `exports["."]`, in each of its three shapes (string, `{ import }`, `{ default }`).
    if let Some(exports) = document.get("exports") {
        let dotted = exports.get(".").or_else(|| {
            // A bare `exports` with no subpath map is the root entry itself.
            if exports.get("import").is_some() || exports.get("default").is_some() {
                Some(exports)
            } else {
                None
            }
        });
        if let Some(entry) = dotted {
            for key in ["import", "module", "default", "require"] {
                if let Some(path) = entry.get(key).and_then(Json::as_str) {
                    entries.push(path.trim_start_matches("./").to_owned());
                }
            }
        }
    }
    for key in ["module", "main"] {
        if let Some(path) = document.get(key).and_then(Json::as_str) {
            entries.push(path.trim_start_matches("./").to_owned());
        }
    }
    entries.dedup();
    entries
}

/// `path` with `.` and `..` components resolved, without touching the file system.
pub(crate) fn collapse(path: &Path) -> PathBuf {
    let mut parts: Vec<std::ffi::OsString> = Vec::new();
    for component in path.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => match parts.last() {
                Some(last) if last != ".." && last != "/" => {
                    parts.pop();
                }
                _ => parts.push("..".into()),
            },
            std::path::Component::RootDir => parts.push("/".into()),
            other => parts.push(other.as_os_str().to_owned()),
        }
    }
    let mut parts = parts.into_iter();
    let mut collapsed = parts.next().map_or_else(PathBuf::new, PathBuf::from);
    for part in parts {
        collapsed.push(part);
    }
    collapsed
}

/// Rewrites a module's `import`/`export` statements into the CommonJS shape `__require` reads.
///
/// The rewrite is per statement and per line: an `import` must be one line ending in `;`, and an
/// `export` is the keyword plus the declaration it qualifies. Everything else is copied unchanged, and
/// the module's exports are assigned in an epilogue after its declarations have run. A form this does
/// not recognise is an error naming the line, never a guess.
///
/// # Errors
///
/// The source has an `import`/`export` statement outside the recognised forms.
pub(crate) fn to_common_js(source: &str) -> Result<String, String> {
    let mut body = String::with_capacity(source.len() + 512);
    let mut named: Vec<String> = Vec::new();
    let mut default: Option<String> = None;

    for (index, line) in source.lines().enumerate() {
        let number = index + 1;
        let trimmed = line.trim_start();
        let indent = &line[..line.len() - trimmed.len()];
        if let Some(statement) = trimmed.strip_prefix("import ") {
            body.push_str(indent);
            body.push_str(&import_statement(statement, number)?);
            body.push('\n');
            continue;
        }
        if let Some(statement) = trimmed.strip_prefix("export ") {
            body.push_str(indent);
            body.push_str(&export_statement(
                statement,
                number,
                &mut named,
                &mut default,
            )?);
            body.push('\n');
            continue;
        }
        body.push_str(line);
        body.push('\n');
    }

    for name in &named {
        body.push_str(&format!("module.exports.{name} = {name};\n"));
    }
    if let Some(name) = default {
        body.push_str(&format!("module.exports.default = {name};\n"));
    }
    Ok(body)
}

/// One `import` statement, without its leading keyword.
fn import_statement(statement: &str, line: usize) -> Result<String, String> {
    let body = statement
        .trim_end()
        .strip_suffix(';')
        .ok_or_else(|| unsupported(line, "an import must end with `;` on one line"))?
        .trim_end();
    let (clause, specifier) = body
        .find(" from ")
        .map(|index| (body[..index].trim(), body[index + " from ".len()..].trim()))
        .ok_or_else(|| unsupported(line, "an import must say what it imports from"))?;
    let specifier = quoted(specifier)
        .ok_or_else(|| unsupported(line, "the module specifier must be a quoted string"))?;
    let specifier = js_string(&specifier);

    if let Some(name) = clause.strip_prefix("* as ") {
        return Ok(format!("const {} = __require({specifier});", name.trim()));
    }
    if let Some(inner) = clause
        .strip_prefix('{')
        .and_then(|rest| rest.strip_suffix('}'))
    {
        let mut fields = Vec::new();
        for entry in inner.split(',') {
            let entry = entry.trim();
            if entry.is_empty() {
                continue;
            }
            match entry.split_once(" as ") {
                Some((from, to)) => fields.push(format!("{}: {}", from.trim(), to.trim())),
                None => fields.push(entry.to_owned()),
            }
        }
        return Ok(format!(
            "const {{ {} }} = __require({specifier});",
            fields.join(", ")
        ));
    }
    if clause.contains(',') {
        return Err(unsupported(
            line,
            "a default import and named imports in one statement are not supported",
        ));
    }
    Ok(format!(
        "const {} = __require({specifier}).default;",
        clause
    ))
}

/// One `export` statement, without its leading keyword.
///
/// `named` collects the declarations exported by name, and `default` the binding the module's default
/// export answers, so both can be assigned after the module body has run.
fn export_statement(
    statement: &str,
    line: usize,
    named: &mut Vec<String>,
    default: &mut Option<String>,
) -> Result<String, String> {
    if let Some(declaration) = statement.strip_prefix("default ") {
        let declaration = declaration.trim_start();
        match default_declaration_keyword(declaration) {
            Some(keyword) => {
                let mut rest = declaration[keyword.len()..].trim_start();
                // A generator's `*` stands between the keyword and the name (or the parameter list).
                if let Some(after_star) = rest.strip_prefix('*') {
                    rest = after_star.trim_start();
                }
                let name: String = rest
                    .chars()
                    .take_while(|c| c.is_alphanumeric() || *c == '_' || *c == '$')
                    .collect();
                if name.is_empty() {
                    *default = Some("__defaultExport".to_owned());
                    return Ok(format!("const __defaultExport = {declaration}"));
                }
                *default = Some(name);
                Ok(declaration.to_owned())
            }
            None => {
                // `export default someExpression;` - assign it where it stands, since there is no
                // declaration to hoist.
                if !declaration.ends_with(';') {
                    return Err(unsupported(
                        line,
                        "a default export that is not a function or class must end with `;`",
                    ));
                }
                Ok(format!("module.exports.default = {declaration}"))
            }
        }
    } else {
        for keyword in [
            "async function ",
            "function ",
            "class ",
            "const ",
            "let ",
            "var ",
        ] {
            if let Some(rest) = statement.strip_prefix(keyword) {
                let name: String = rest
                    .chars()
                    .take_while(|c| c.is_alphanumeric() || *c == '_' || *c == '$')
                    .collect();
                if name.is_empty() {
                    return Err(unsupported(
                        line,
                        "a named export must name its declaration",
                    ));
                }
                if !named.contains(&name) {
                    named.push(name);
                }
                return Ok(statement.to_owned());
            }
        }
        Err(unsupported(
            line,
            "only `function`, `async function`, `class`, `const`, `let` and `var` are exported here",
        ))
    }
}

/// A refusal that names the line and the form.
fn unsupported(line: usize, reason: &str) -> String {
    format!("line {line}: {reason}")
}

/// The declaration keyword an `export default` qualifies, if the text after it starts one.
///
/// The printers drop the space before a parameter list, so `function(pi)` and `async function(pi)` are
/// declarations just as `function (pi)` is. Matching the keyword without its space is only safe with a
/// boundary: `classify()` is a default-exported expression, not a class, because `class` must be followed
/// by whitespace or the body's `{`.
fn default_declaration_keyword(declaration: &str) -> Option<&'static str> {
    for keyword in ["async function", "function", "class"] {
        let Some(rest) = declaration.strip_prefix(keyword) else {
            continue;
        };
        let boundary = rest.chars().next();
        let is_declaration = if keyword == "class" {
            boundary.is_none_or(|next| next == '{' || next.is_whitespace())
        } else {
            boundary.is_none_or(|next| next == '(' || next == '*' || next.is_whitespace())
        };
        if is_declaration {
            return Some(keyword);
        }
    }
    None
}

/// The text inside a quoted string literal, when it is one.
fn quoted(text: &str) -> Option<String> {
    let first = text.chars().next()?;
    if first != '"' && first != '\'' {
        return None;
    }
    let inner = text.strip_prefix(first)?.strip_suffix(first)?;
    Some(inner.to_owned())
}

/// A JavaScript string literal for `text`.
fn js_string(text: &str) -> String {
    format!("\"{}\"", text.replace('\\', "\\\\").replace('"', "\\\""))
}

/// Adds the native members `modules.js` calls to `__host`.
///
/// # Errors
///
/// A closure could not be installed.
pub(crate) fn install_native<'js>(ctx: &Ctx<'js>, host: &Object<'js>) -> JsResult<()> {
    host.set(
        "fs",
        Function::new(ctx.clone(), |op: String, args: String| -> String {
            file_system(&op, &args).to_string()
        })?,
    )?;
    host.set(
        "os",
        Function::new(ctx.clone(), |which: String| -> String {
            system_directory(&which)
        })?,
    )?;
    host.set(
        "crypto",
        Function::new(ctx.clone(), |op: String, size: u32| -> String {
            entropy(&op, size as usize).to_string()
        })?,
    )?;
    host.set(
        "env",
        Function::new(ctx.clone(), || -> String {
            Json::Object(
                std::env::vars()
                    .map(|(name, value)| (name, Json::String(value)))
                    .collect(),
            )
            .to_string()
        })?,
    )?;
    // `crypto.createHash`/`createHmac`, which an extension uses to name a cache entry or sign a
    // request. `algorithm` is the Node spelling (`sha256`, `sha1`, `md5`); `key` being present makes
    // it an HMAC. The answer is lowercase hex, which is what `digest("hex")` produces.
    host.set(
        "digest",
        Function::new(
            ctx.clone(),
            |algorithm: String, text: String, key: Option<String>| -> String {
                digest_hex(&algorithm, text.as_bytes(), key.as_deref())
            },
        )?,
    )?;
    // The `yaml` package's `parse`: the port's own frontmatter parser, which is the same grammar an
    // extension's YAML document uses. An answer is JSON text, and a failure is the parser's message
    // so the extension's own `try`/`catch` sees a real one.
    host.set(
        "yamlParse",
        Function::new(ctx.clone(), |text: String| -> String {
            match crate::utils::yaml::parse_yaml(&text) {
                Ok(value) => {
                    let text = value.to_json_text();
                    let parsed = serde_json::from_str::<Json>(&text).unwrap_or(Json::Null);
                    json!({ "ok": true, "value": parsed }).to_string()
                }
                Err(error) => json!({ "ok": false, "message": error.to_string() }).to_string(),
            }
        })?,
    )?;

    host.set(
        "pid",
        Function::new(ctx.clone(), || -> u32 { std::process::id() })?,
    )?;
    host.set(
        "processCwd",
        Function::new(ctx.clone(), || -> String {
            std::env::current_dir()
                .map(|directory| directory.to_string_lossy().into_owned())
                .unwrap_or_default()
        })?,
    )?;
    host.set(
        "agentDir",
        Function::new(ctx.clone(), || -> String {
            crate::config::get_agent_dir(&crate::config::PackageInfo::defaults())
        })?,
    )?;
    // `VERSION` and `CONFIG_DIR_NAME`, the two package constants an extension imports from
    // `@earendil-works/pi-coding-agent`. Both are facts about the installed package, which the host
    // is the only one that read.
    host.set(
        "version",
        Function::new(ctx.clone(), || -> String {
            crate::config::PackageInfo::defaults().version
        })?,
    )?;
    host.set(
        "configDirName",
        Function::new(ctx.clone(), || -> String {
            crate::config::PackageInfo::defaults().config_dir_name
        })?,
    )?;
    host.set(
        "moduleSource",
        Function::new(ctx.clone(), |from: String, specifier: String| -> String {
            match resolve(&from, &specifier) {
                Ok(Resolved::Builtin(id)) => json!({
                    "ok": true,
                    "value": { "kind": "builtin", "id": id },
                }),
                Ok(Resolved::File { path, source }) => json!({
                    "ok": true,
                    "value": { "kind": "file", "path": path, "source": source },
                }),
                Err(message) => json!({ "ok": false, "message": message }),
            }
            .to_string()
        })?,
    )?;
    // `process.stdout.write`/`process.stderr.write`, which is what `console.log`/`console.error` are
    // written in terms of. The interactive mode owns the alternate screen, so a line written straight
    // to the terminal would be painted over a frame the renderer believes is already correct and the
    // composer rows it covered would never be repainted. The host appends it to the debug log instead:
    // an extension's diagnostics stay readable, and nothing it writes can reach the painter.
    host.set(
        "log",
        Function::new(ctx.clone(), |stream: String, text: String| {
            append_extension_log(&stream, &text);
        })?,
    )?;
    Ok(())
}

/// Forwards one extension `process.stdout`/`process.stderr` write to stderr, and to the debug log.
///
/// The original takes over `process.stdout` for its own output and points every other write at
/// stderr (`core/output-guard.ts`'s `takeOverStdout`), so an extension's `console.log`,
/// `console.error` and both stream writes all reach the terminal's stderr, in that order relative to
/// each other. This does the same: the chunk is written to stderr as it came, with its own newline,
/// and copied into the debug log so a diagnostic survives a redirected run.
///
/// A failure to write is dropped rather than raised: the extension called `console.error`, and
/// turning a diagnostic into a second error is what this exists to stop.
fn append_extension_log(stream: &str, text: &str) {
    use std::io::Write as _;
    let mut stderr = std::io::stderr().lock();
    let _ = stderr.write_all(text.as_bytes());
    let _ = stderr.flush();
    drop(stderr);
    crate::utils::debug_log::append_debug_log(&format!("[extension {stream}] {text}"));
}

/// One file system operation, as the envelope `modules.js` unwraps.
fn file_system(op: &str, args: &str) -> Json {
    let args: Json = match serde_json::from_str(args) {
        Ok(args) => args,
        Err(error) => {
            return failure(
                "EINVAL",
                &format!("{op}: the arguments were not JSON: {error}"),
            );
        }
    };
    let path = args.get("path").and_then(Json::as_str).unwrap_or_default();
    let text = args.get("text").and_then(Json::as_str).unwrap_or_default();
    let result = match op {
        "readFile" => std::fs::read_to_string(path).map(Json::String),
        "writeFile" => write_file(
            path,
            text,
            args.get("mode")
                .and_then(Json::as_u64)
                .map(|mode| mode as u32),
            args.get("exclusive").and_then(Json::as_bool) == Some(true),
        )
        .map(|()| Json::Null),
        "appendFile" => std::fs::OpenOptions::new()
            .append(true)
            .create(true)
            .open(path)
            .and_then(|mut file| file.write_all(text.as_bytes()))
            .map(|()| Json::Null),
        "unlink" => std::fs::remove_file(path).map(|()| Json::Null),
        "stat" => std::fs::metadata(path).map(|metadata| stat_json(&metadata)),
        "readdir" => read_directory(path),
        "mkdir" => std::fs::create_dir_all(path).map(|()| Json::Null),
        "rm" => remove(
            path,
            args.get("recursive").and_then(Json::as_bool) == Some(true),
            args.get("force").and_then(Json::as_bool) == Some(true),
        )
        .map(|()| Json::Null),
        "access" => std::fs::metadata(path).map(|_| Json::Null),
        "realpath" => std::fs::canonicalize(path)
            .map(|resolved| Json::String(resolved.to_string_lossy().into_owned())),
        "lstat" => std::fs::symlink_metadata(path).map(|metadata| stat_json(&metadata)),
        "chmod" => {
            let mode = args.get("mode").and_then(Json::as_u64).unwrap_or(0o644) as u32;
            set_mode(path, mode).map(|()| Json::Null)
        }
        "rename" => {
            let to = args.get("to").and_then(Json::as_str).unwrap_or_default();
            std::fs::rename(path, to).map(|()| Json::Null)
        }
        "copyFile" => {
            let to = args.get("to").and_then(Json::as_str).unwrap_or_default();
            std::fs::copy(path, to).map(|bytes| Json::from(bytes))
        }
        "symlink" => {
            // `path` is the link that is created and `text` its target, which is the argument order
            // `fs.symlink(target, path)` reads backwards from; the caller passes them already named.
            let target = args
                .get("target")
                .and_then(Json::as_str)
                .unwrap_or_default();
            symlink(target, path).map(|()| Json::Null)
        }
        "mkdtemp" => make_temp_dir(
            args.get("prefix")
                .and_then(Json::as_str)
                .unwrap_or_default(),
        ),
        "readFileBytes" => std::fs::read(path).map(|bytes| {
            Json::String(base64::Engine::encode(
                &base64::engine::general_purpose::STANDARD,
                &bytes,
            ))
        }),
        "writeFileBytes" => {
            let encoded = args
                .get("base64")
                .and_then(Json::as_str)
                .unwrap_or_default();
            let bytes = base64::Engine::decode(&base64::engine::general_purpose::STANDARD, encoded)
                .unwrap_or_default();
            std::fs::write(path, bytes).map(|()| Json::Null)
        }
        "open" => file_handle_operation(path, &args),
        other => {
            return failure(
                "ENOSYS",
                &format!("unknown file system operation `{other}`"),
            );
        }
    };
    match result {
        Ok(value) => json!({ "ok": true, "value": value }),
        Err(error) => failure(code(&error), &error.to_string()),
    }
}

/// The `FileHandle` members `fs.promises.open` answers, in one operation per call.
///
/// A handle is a path plus a position here rather than an open descriptor: an extension's handle lives
/// across a whole handler, and holding an `OwnedFd` in a long-lived VM would survive the host's own
/// process bookkeeping. Each call reopens the path, which is what makes `write` + `close` observable
/// without keeping state on the extension's thread.
fn file_handle_operation(path: &str, args: &Json) -> std::io::Result<Json> {
    let operation = args
        .get("operation")
        .and_then(Json::as_str)
        .unwrap_or_default();
    match operation {
        "write" => {
            let text = args.get("text").and_then(Json::as_str).unwrap_or_default();
            let position = args
                .get("position")
                .and_then(Json::as_u64)
                .map(|at| at as usize);
            let mut options = std::fs::OpenOptions::new();
            options.write(true).create(true);
            let mut file = options.open(path)?;
            let written = match position {
                Some(at) => {
                    use std::io::{Seek as _, SeekFrom};
                    file.seek(SeekFrom::Start(at as u64))?;
                    file.write(text.as_bytes())?
                }
                None => {
                    use std::io::Write as _;
                    file.write(text.as_bytes())?
                }
            };
            Ok(json!({ "bytesWritten": written }))
        }
        "read" => {
            use std::io::{Read as _, Seek as _, SeekFrom};
            let mut file = std::fs::File::open(path)?;
            let position = args.get("position").and_then(Json::as_u64).unwrap_or(0);
            file.seek(SeekFrom::Start(position))?;
            let length = args.get("length").and_then(Json::as_u64).unwrap_or(0);
            let mut buffer = Vec::new();
            if length > 0 {
                let mut limited = file.take(length);
                limited.read_to_end(&mut buffer)?;
            } else {
                file.read_to_end(&mut buffer)?;
            }
            Ok(json!({
                "bytesRead": buffer.len(),
                "base64": base64::Engine::encode(
                    &base64::engine::general_purpose::STANDARD,
                    &buffer,
                ),
            }))
        }
        "truncate" => {
            let length = args.get("length").and_then(Json::as_u64).unwrap_or(0);
            std::fs::OpenOptions::new()
                .write(true)
                .open(path)?
                .set_len(length)?;
            Ok(Json::Null)
        }
        "close" | "sync" | "datasync" => Ok(Json::Null),
        other => Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            format!("FileHandle.{other} is not implemented"),
        )),
    }
}

/// Sets a path's permission bits.
fn set_mode(path: &str, mode: u32) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
    }
    #[cfg(not(unix))]
    {
        let _ = (path, mode);
        Ok(())
    }
}

/// Creates a symbolic link at `link` pointing at `target`.
fn symlink(target: &str, link: &str) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(target, link)
    }
    #[cfg(not(unix))]
    {
        let _ = (target, link);
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "symbolic links are not supported on this platform",
        ))
    }
}

/// `fs.mkdtemp`: a fresh directory under the system temp directory, named `prefix` + six characters.
fn make_temp_dir(prefix: &str) -> std::io::Result<Json> {
    let root = std::env::temp_dir();
    for attempt in 0..64u32 {
        let suffix = random_alphanumeric(6, attempt);
        let candidate = root.join(format!("{prefix}{suffix}"));
        match std::fs::create_dir(&candidate) {
            Ok(()) => return Ok(Json::String(candidate.to_string_lossy().into_owned())),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "mkdtemp could not find a free name",
    ))
}

/// A short random alphanumeric string, from the same randomness `randomBytes` uses.
fn random_alphanumeric(length: usize, salt: u32) -> String {
    const ALPHABET: &[u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.subsec_nanos());
    let mut state = (u64::from(nanos) << 16) ^ u64::from(std::process::id()) ^ u64::from(salt);
    let mut out = String::with_capacity(length);
    for _ in 0..length {
        // xorshift64*, which is enough for a directory name and needs no dependency.
        state ^= state >> 12;
        state ^= state << 25;
        state ^= state >> 27;
        let value = state.wrapping_mul(0x2545_f491_4f6c_dd1d);
        out.push(ALPHABET[(value % ALPHABET.len() as u64) as usize] as char);
    }
    out
}

/// Writes `text` to `path`, honouring the mode and the exclusive flag sudo's temp file asks for.
fn write_file(path: &str, text: &str, mode: Option<u32>, exclusive: bool) -> std::io::Result<()> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true);
    if exclusive {
        options.create_new(true);
    } else {
        options.create(true).truncate(true);
    }
    #[cfg(unix)]
    if let Some(mode) = mode {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(mode);
    }
    #[cfg(not(unix))]
    let _ = mode;
    options.open(path)?.write_all(text.as_bytes())
}

/// Removes a file, or a directory when `recursive` says so; `force` tolerates an absent path.
fn remove(path: &str, recursive: bool, force: bool) -> std::io::Result<()> {
    let removed = match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_dir() => {
            if recursive {
                std::fs::remove_dir_all(path)
            } else {
                std::fs::remove_dir(path)
            }
        }
        Ok(_) => std::fs::remove_file(path),
        Err(error) => Err(error),
    };
    match removed {
        Err(error) if force && error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        other => other,
    }
}

/// A directory's entries, as names and the one question a `Dirent` is read for.
///
/// `readdirSync` sorts names; an extension that lists a directory observes that order, so it is kept.
fn read_directory(path: &str) -> std::io::Result<Json> {
    let entries = sorted_dir_entries(Path::new(path))?;
    Ok(Json::Array(
        entries
            .into_iter()
            .map(|(name, file_type)| {
                json!({
                    "name": name,
                    "isDirectory": file_type.is_dir(),
                    "isSymbolicLink": file_type.is_symlink(),
                })
            })
            .collect(),
    ))
}

/// `fs.Stats`, in the members the extensions read.
fn stat_json(metadata: &std::fs::Metadata) -> Json {
    json!({
        "mtimeMs": metadata
            .modified()
            .ok()
            .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0.0, |elapsed| elapsed.as_secs_f64() * 1000.0),
        "mode": file_mode(metadata),
        "size": metadata.len(),
        "isFile": metadata.is_file(),
        "isDirectory": metadata.is_dir(),
    })
}

/// A file's permission bits, which the `/sudo status` warning reads.
fn file_mode(metadata: &std::fs::Metadata) -> u32 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        metadata.permissions().mode()
    }
    #[cfg(not(unix))]
    {
        let _ = metadata;
        0
    }
}

/// `node:os`'s two answers: the home directory and the temp directory.
fn system_directory(which: &str) -> String {
    match which {
        // `os.homedir()` on POSIX is `$HOME`. It is where sudo's extension finds `~/.pi/.env`, so
        // answering anything else would silently move the file it reads.
        "home" => std::env::var("HOME").unwrap_or_default(),
        "temp" => std::env::temp_dir()
            .to_string_lossy()
            .trim_end_matches('/')
            .to_owned(),
        _ => String::new(),
    }
}

/// The random bytes `crypto.randomBytes` and `crypto.randomUUID` need.
///
/// Read from `/dev/urandom` rather than from an RNG crate: this crate has no RNG dependency and adding
/// one is a Cargo.toml change, while the kernel's pool is the same source Node draws from.
fn entropy(op: &str, size: usize) -> Json {
    use std::io::Read as _;
    let count = if op == "uuid" { 16 } else { size };
    let mut bytes = vec![0u8; count];
    let opened = std::fs::File::open("/dev/urandom")
        .and_then(|mut file| file.read_exact(&mut bytes).map(|()| file));
    if let Err(error) = opened {
        return failure(code(&error), &error.to_string());
    }
    let value = if op == "uuid" {
        bytes[6] = (bytes[6] & 0x0f) | 0x40;
        bytes[8] = (bytes[8] & 0x3f) | 0x80;
        let hex: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
        Json::String(format!(
            "{}-{}-{}-{}-{}",
            &hex[0..8],
            &hex[8..12],
            &hex[12..16],
            &hex[16..20],
            &hex[20..32]
        ))
    } else if op == "randomHex" {
        Json::String(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
    } else {
        return failure("ENOSYS", &format!("unknown crypto operation `{op}`"));
    };
    json!({ "ok": true, "value": value })
}

/// An envelope carrying a failure.
fn failure(code: &str, message: &str) -> Json {
    json!({ "ok": false, "code": code, "message": message })
}

/// `createHash(...).update(...).digest("hex")` and `createHmac`, over `sha2`.
///
/// The four SHA-2 widths are the ones an extension names (`sha256` overwhelmingly, `sha512` for a
/// fingerprint). HMAC is the same construction the `hmac` crate implements - `H((K ^ opad) || H((K ^
/// ipad) || m))` - written out here so this crate does not take the dependency for two call sites.
/// An algorithm outside that set answers its own name rather than a digest of the wrong width.
fn digest_hex(algorithm: &str, message: &[u8], key: Option<&str>) -> String {
    use sha2::Digest as _;
    let name = algorithm.to_ascii_lowercase().replace('-', "");
    macro_rules! hash {
        ($digest:ty) => {{
            match key {
                None => {
                    let mut hasher = <$digest>::new();
                    hasher.update(message);
                    hex(&hasher.finalize())
                }
                Some(key) => {
                    let block = <$digest>::output_size();
                    let mut secret = key.as_bytes().to_vec();
                    if secret.len() > block {
                        let mut hasher = <$digest>::new();
                        hasher.update(&secret);
                        secret = hasher.finalize().to_vec();
                    }
                    secret.resize(block, 0);
                    let mut inner_key: Vec<u8> = secret.iter().map(|byte| byte ^ 0x36).collect();
                    inner_key.extend_from_slice(message);
                    let mut inner = <$digest>::new();
                    inner.update(&inner_key);
                    let inner = inner.finalize();
                    let mut outer_key: Vec<u8> = secret.iter().map(|byte| byte ^ 0x5c).collect();
                    outer_key.extend_from_slice(&inner);
                    let mut outer = <$digest>::new();
                    outer.update(&outer_key);
                    hex(&outer.finalize())
                }
            }
        }};
    }
    match name.as_str() {
        "sha256" => hash!(sha2::Sha256),
        "sha512" => hash!(sha2::Sha512),
        "sha384" => hash!(sha2::Sha384),
        "sha224" => hash!(sha2::Sha224),
        other => format!("unsupported digest algorithm `{other}`"),
    }
}

/// Lowercase hex of a digest, which is what `digest("hex")` answers.
fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// The Node error code for an I/O failure, which an extension branches on.
fn code(error: &std::io::Error) -> &'static str {
    match error.kind() {
        std::io::ErrorKind::NotFound => "ENOENT",
        std::io::ErrorKind::AlreadyExists => "EEXIST",
        std::io::ErrorKind::PermissionDenied => "EACCES",
        std::io::ErrorKind::InvalidInput | std::io::ErrorKind::InvalidData => "EINVAL",
        std::io::ErrorKind::IsADirectory => "EISDIR",
        std::io::ErrorKind::NotADirectory => "ENOTDIR",
        _ => "EIO",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_import_becomes_a_destructuring_require() {
        let rewritten = to_common_js(
            "import { spawn } from \"node:child_process\";\nimport { promises as fs } from \"node:fs\";\nimport * as path from \"node:path\";\n",
        )
        .expect("the statements are supported");
        assert_eq!(
            rewritten,
            "const { spawn } = __require(\"node:child_process\");\nconst { promises: fs } = __require(\"node:fs\");\nconst path = __require(\"node:path\");\n"
        );
    }

    #[test]
    fn an_export_is_kept_and_assigned_after_the_body() {
        let rewritten = to_common_js(
            "export default function factory(pi) {\n\tpi.on(\"turn_end\", () => {});\n}\nexport const NAME = \"x\";\nexport async function run() {}\n",
        )
        .expect("the statements are supported");
        assert!(
            rewritten.starts_with("function factory(pi) {"),
            "the declaration is kept: {rewritten}"
        );
        assert!(
            rewritten.contains("module.exports.NAME = NAME;")
                && rewritten.contains("module.exports.run = run;")
                && rewritten.contains("module.exports.default = factory;"),
            "every export is assigned: {rewritten}"
        );
    }

    #[test]
    fn an_anonymous_default_export_is_bound_to_a_name() {
        let rewritten = to_common_js("export default function (pi) {\n\treturn pi;\n}\n")
            .expect("the statement is supported");
        assert!(
            rewritten.starts_with("const __defaultExport = function (pi) {"),
            "{rewritten}"
        );
        assert!(rewritten.contains("module.exports.default = __defaultExport;"));
    }

    #[test]
    fn a_default_export_without_a_space_before_its_parameters_is_a_declaration() {
        // Both the oxc and swc printers write `export default function(pi)`, so the keyword test cannot
        // require the space the original's source usually has.
        let rewritten = to_common_js("export default function(pi) {}\n").expect("supported");
        assert!(
            rewritten.starts_with("const __defaultExport = function(pi) {}"),
            "{rewritten}"
        );
        assert!(rewritten.contains("module.exports.default = __defaultExport;"));

        let rewritten = to_common_js("export default async function(pi) {}\n").expect("supported");
        assert!(
            rewritten.starts_with("const __defaultExport = async function(pi) {}"),
            "{rewritten}"
        );

        let rewritten = to_common_js("export default class {\n\tm() {}\n}\n").expect("supported");
        assert!(
            rewritten.starts_with("const __defaultExport = class {"),
            "{rewritten}"
        );

        // A named declaration keeps its name.
        let rewritten =
            to_common_js("export default function factory(pi) {}\n").expect("supported");
        assert!(
            rewritten.starts_with("function factory(pi) {}"),
            "{rewritten}"
        );
        assert!(rewritten.contains("module.exports.default = factory;"));

        // `classify()` only shares a prefix with `class`; it is an expression and is assigned in place.
        let rewritten = to_common_js("export default classify();\n").expect("supported");
        assert_eq!(rewritten, "module.exports.default = classify();\n");
    }

    #[test]
    fn an_unsupported_statement_is_refused_with_its_line() {
        // A multi-line import would be copied through and fail at evaluation with no useful position.
        let error = to_common_js("import {\n\ta,\n} from \"node:fs\";\n").expect_err("refused");
        assert!(error.contains("line 1"), "{error}");
        // A re-export has no declaration to bind, and guessing one would be worse than refusing it.
        let error = to_common_js("export { a, b };\n").expect_err("refused");
        assert!(error.contains("line 1"), "{error}");
    }

    #[test]
    fn a_relative_specifier_is_the_file_beside_it() {
        let directory = std::env::temp_dir().join(format!("pi-js-modules-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        let dependency = directory.join("dep.js");
        std::fs::write(&dependency, "export const VALUE = 7;\n").unwrap();
        let entry = directory.join("entry.js");
        let resolved = resolve(&entry.to_string_lossy(), "./dep.js").expect("it resolves");
        match resolved {
            Resolved::File { path, source } => {
                assert!(path.ends_with("dep.js"), "{path}");
                assert!(source.contains("module.exports.VALUE = VALUE;"), "{source}");
            }
            Resolved::Builtin(_) => panic!("a relative specifier is a file"),
        }
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn an_unserved_specifier_is_refused_by_name() {
        let error = resolve("/tmp/entry.js", "lodash").expect_err("refused");
        assert!(error.contains("`lodash`"), "{error}");
        assert!(
            error.contains("node:fs"),
            "the refusal lists what is served: {error}"
        );
    }

    #[test]
    fn a_written_file_keeps_its_mode_and_refuses_to_overwrite_when_exclusive() {
        let directory = std::env::temp_dir().join(format!("pi-js-fs-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        let file = directory.join("password");
        let path = file.to_string_lossy().into_owned();
        let written = file_system(
            "writeFile",
            &json!({ "path": path, "text": "secret\n", "mode": 0o600, "exclusive": true })
                .to_string(),
        );
        assert_eq!(written.get("ok"), Some(&Json::Bool(true)), "{written}");
        let mode = file_system("stat", &json!({ "path": path }).to_string())
            .get("value")
            .and_then(|value| value.get("mode"))
            .and_then(Json::as_u64)
            .expect("stat answers a mode");
        assert_eq!(mode & 0o777, 0o600, "the mode is the one asked for");
        let again = file_system(
            "writeFile",
            &json!({ "path": path, "text": "other\n", "exclusive": true }).to_string(),
        );
        assert_eq!(
            again.get("code"),
            Some(&Json::String("EEXIST".to_owned())),
            "an exclusive write reports the code sudo retries on: {again}"
        );
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn a_missing_file_reports_enoent() {
        let answer = file_system(
            "readFile",
            &json!({ "path": "/nonexistent/pi/file" }).to_string(),
        );
        assert_eq!(answer.get("code"), Some(&Json::String("ENOENT".to_owned())));
    }

    #[test]
    fn a_directory_lists_its_entries_with_the_directory_flag() {
        let directory = std::env::temp_dir().join(format!("pi-js-dir-{}", std::process::id()));
        std::fs::create_dir_all(directory.join("nested")).unwrap();
        std::fs::write(directory.join("file"), "x").unwrap();
        let answer = file_system(
            "readdir",
            &json!({ "path": directory.to_string_lossy() }).to_string(),
        );
        let entries = answer
            .get("value")
            .and_then(Json::as_array)
            .expect("entries");
        assert_eq!(entries.len(), 2, "{answer}");
        assert!(
            entries
                .iter()
                .any(|entry| entry.get("name") == Some(&json!("nested"))
                    && entry.get("isDirectory") == Some(&json!(true))),
            "{answer}"
        );
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn readdir_lists_names_in_node_order() {
        let directory =
            std::env::temp_dir().join(format!("pi-js-dir-order-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(&directory).unwrap();
        // Created in reverse order: a filesystem that returns creation order would list `zeta` first.
        for name in ["zeta.txt", "mid.txt", "alpha.txt"] {
            std::fs::write(directory.join(name), "x").unwrap();
        }
        let answer = file_system(
            "readdir",
            &json!({ "path": directory.to_string_lossy() }).to_string(),
        );
        let entries = answer
            .get("value")
            .and_then(Json::as_array)
            .expect("entries");
        let names: Vec<&str> = entries
            .iter()
            .filter_map(|entry| entry.get("name").and_then(Json::as_str))
            .collect();
        assert_eq!(names, ["alpha.txt", "mid.txt", "zeta.txt"], "{answer}");
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn a_uuid_is_a_version_four_uuid() {
        let answer = entropy("uuid", 0);
        let value = answer
            .get("value")
            .and_then(Json::as_str)
            .expect("a uuid is generated");
        assert_eq!(value.len(), 36, "{value}");
        assert_eq!(&value[14..15], "4", "{value}");
        assert_ne!(
            value,
            entropy("uuid", 0).get("value").unwrap().as_str().unwrap()
        );
    }
}

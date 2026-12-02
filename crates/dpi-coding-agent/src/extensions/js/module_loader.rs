// What `import` means in this engine: the module loader QuickJS asks when a module names a specifier.
//
// ## Why a loader rather than a rewrite
//
// The original hands each extension to `jiti`, which compiles the file, resolves its imports against
// a virtual-module table or `node_modules`, and hands the result to Node. The port previously had no
// module loader at all, so `extensions/js/modules.rs` rewrote `import`/`export` statements into
// CommonJS text and evaluated the result with `new Function`. That rewrite could not express anything
// past a fixed handful of single-line forms: `export { … }`, a multi-line import, `import.meta`,
// dynamic `import()` and top-level `await` were all load errors, and every real npm extension hits at
// least one of them.
//
// QuickJS has a real module system. [`ExtensionModules`] plugs into it through
// `Runtime::set_loader`, so an extension is compiled as an ES module: the engine parses
// `import`/`export`, links each dependency by calling [`Resolver::resolve`] and then
// [`Loader::load`], and evaluates the graph. `import.meta`, `import()` and top-level `await` are then
// the engine's own behaviour rather than something to rewrite.
//
// ## The three kinds of specifier
//
//   * **A built-in** (`node:path`, `@earendil-works/pi-ai`, …). `modules.js` already builds the
//     objects; [`ExtensionsModules::load`] wraps the named one as a module whose exports are that
//     object's own keys, read at load time rather than listed again here, so a member added to
//     `modules.js` is automatically importable.
//   * **A file beside the importer** (`./x.js`, `../y.ts`, an absolute path). Read from disk, erased of
//     TypeScript when its extension is `.ts`, and declared under its own name. An extensionless
//     specifier is probed the way a bundler would (`.js`, `.ts`, `/index.js`, `/index.ts`), because a
//     TypeScript author writes `./dep` and Node only ever saw the compiled output.
//   * **Anything else** is refused by name, with the list of what is served. There is no
//     `node_modules` resolution in this build, and a bare `Error: Cannot find module` would not tell
//     an extension author which build they are in.
//
// ## Module names are file URLs
//
// QuickJS sets `import.meta.url` to the module's name verbatim, and dpi's extensions rely on that being
// a `file:` URL (`new URL("./package.json", import.meta.url)`). So a file module is named
// `file://<absolute path>`: `import.meta.url` is then the URL the extension expects, and
// [`path_of`] is the one place that turns it back into a path.

use std::path::{Path, PathBuf};

use rquickjs::loader::{ImportAttributes, Loader, Resolver};
use rquickjs::module::Declared;
use rquickjs::{Ctx, Error, Module, Object, Result as JsResult};

use crate::extensions::js::modules::{builtin_id, builtin_specifiers, collapse};
use crate::extensions::js::type_erasure::{erase_extension_source, is_es_module};

/// The scheme a file module is named with.
const FILE_URL: &str = "file://";

/// The probe order an extensionless specifier is resolved in, which is what a bundler emits against.
const PROBES: &[&str] = &[".js", ".ts", "/index.js", "/index.ts"];

/// QuickJS's module loader and resolver for one extension.
///
/// Stateless: the module graph lives in QuickJS (a name is evaluated once, so a diamond dependency is
/// one instance) and the built-in table lives in `modules.js`.
#[derive(Clone, Copy, Debug, Default)]
pub struct ExtensionModules;

impl Resolver for ExtensionModules {
    fn resolve<'js>(
        &mut self,
        _ctx: &Ctx<'js>,
        base: &str,
        name: &str,
        _attributes: Option<ImportAttributes<'js>>,
    ) -> JsResult<String> {
        // A built-in keeps its own spelling as the module name, which is what makes two spellings of
        // the same table entry (`typebox`, `@sinclair/typebox`) distinct modules.
        if builtin_id(name).is_some() {
            return Ok(name.to_owned());
        }
        if is_file_specifier(name) {
            let path = file_path(base, name)
                .map_err(|reason| Error::new_resolving_message(base, name, reason))?;
            return Ok(file_name(&path));
        }
        // A bare specifier: an installed package, resolved the way Node walks `node_modules`.
        if let Some(path) = crate::extensions::js::modules::resolve_package(base, name) {
            return Ok(file_name(&path));
        }
        Err(Error::new_resolving_message(
            base,
            name,
            format!(
                "`{name}` is not a module this build serves; it serves {}",
                builtin_specifiers().join(", ")
            ),
        ))
    }
}

impl Loader for ExtensionModules {
    fn load<'js>(
        &mut self,
        ctx: &Ctx<'js>,
        name: &str,
        _attributes: Option<ImportAttributes<'js>>,
    ) -> JsResult<Module<'js, Declared>> {
        if let Some(id) = builtin_id(name) {
            let source = builtin_source(ctx, id)?;
            let module = Module::declare(ctx.clone(), name, source)?;
            return Ok(module);
        }
        let path = path_of(name)
            .ok_or_else(|| Error::new_loading_message(name, "the module name is not a file URL"))?;
        // A JSON module (`import data from "./package.json" with { type: "json" }`): its whole
        // content is the default export, which is what Node's JSON module answers.
        if path.ends_with(".json") {
            let text = std::fs::read_to_string(path)
                .map_err(|error| Error::new_loading_message(name, format!("{path}: {error}")))?;
            let document: serde_json::Value = serde_json::from_str(&text)
                .map_err(|error| Error::new_loading_message(name, format!("{path}: {error}")))?;
            let source = format!("export default {};", document);
            let module = Module::declare(ctx.clone(), name, source)?;
            set_import_meta(&module, false)?;
            return Ok(module);
        }
        let text = std::fs::read_to_string(path)
            .map_err(|error| Error::new_loading_message(name, format!("{path}: {error}")))?;
        let text = erase_extension_source(Path::new(path), &text)
            .map_err(|error| Error::new_loading_message(name, format!("{path}: {error}")))?;
        // A CommonJS dependency is a text file whose `module`/`exports`/`require` do not exist in
        // module scope, so it is wrapped rather than declared: the instance is the one `require`
        // gives (`__dpiRuntime.commonJs`), and the module's default export is its `module.exports`.
        // That is Node's own rule for an `import` of a CommonJS package, and it is what lets an
        // extension import `ms` or `@anthropic-ai/sdk`.
        let module_source =
            if path.ends_with(".cjs") || (!is_es_module(&text) && looks_common_js(&text)) {
                common_js_module(path, &text)
            } else {
                text
            };
        let module = Module::declare(ctx.clone(), name, module_source)?;
        set_import_meta(&module, false)?;
        Ok(module)
    }
}

/// A CommonJS file as a module whose default export is its `module.exports`.
///
/// The body is evaluated by `modules.js`'s `commonJs`, which is the wrapper `require` uses, so a
/// package reached by both spellings is one instance. Only the default export exists: a named import
/// from a CommonJS package would need the static analysis Node does with `cjs-module-lexer`, and an
/// extension that needs a member reads it off the default export instead.
fn common_js_module(path: &str, text: &str) -> String {
    format!(
        "export default globalThis.__dpiRuntime.commonJs({}, {});\n",
        json_string(path),
        json_string(text)
    )
}

/// `text` as a JavaScript string literal.
///
/// JSON string syntax is JavaScript's; the two line separators are escaped because a literal one is a
/// line terminator to a parser, which would end the string early.
fn json_string(text: &str) -> String {
    let quoted = serde_json::to_string(text).unwrap_or_else(|_| "\"\"".to_owned());
    quoted
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029")
}

/// Installs the `import.meta` members an extension reads.
///
/// QuickJS's core leaves `import.meta` empty: `js_module_set_import_meta` in quickjs-libc.c is what
/// adds `url` and `main`, and this build does not link that library. An extension that resolves a
/// path against `import.meta.url` therefore sees `undefined` and throws somewhere unrelated, which is
/// why every module gets the meta object filled in at declaration time. Module names are already file
/// URLs, so `url` is the name verbatim; `filename`/`dirname` are the same value in path form.
pub(crate) fn set_import_meta<'js>(module: &Module<'js, Declared>, is_main: bool) -> JsResult<()> {
    let meta: Object<'js> = module.meta()?;
    let name: String = module.name()?;
    meta.set("url", name.clone())?;
    meta.set("main", is_main)?;
    if let Some(path) = path_of(&name) {
        meta.set("filename", path)?;
        let directory = Path::new(path)
            .parent()
            .map(|parent| parent.display().to_string())
            .unwrap_or_default();
        meta.set("dirname", directory)?;
    }
    Ok(())
}

/// A module whose exports are the members of one `modules.js` table entry.
///
/// The member names are read from the object at load time: `modules.js` is the one place a built-in's
/// surface is written, and duplicating it as a list here would drift from it silently.
fn builtin_source<'js>(ctx: &Ctx<'js>, id: &str) -> JsResult<String> {
    let registry: Object<'js> = ctx.globals().get("__dpiModules")?;
    let builtin: Object<'js> = registry.get(id)?;
    let mut source = String::with_capacity(128);
    source.push_str("const m = globalThis.__dpiModules[");
    source.push_str(&quoted(id));
    source.push_str("];\n");
    for key in builtin.keys::<String>() {
        let key = key?;
        if key == "default" || !is_exportable(&key) {
            continue;
        }
        source.push_str("export const ");
        source.push_str(&key);
        source.push_str(" = m.");
        source.push_str(&key);
        source.push_str(";\n");
    }
    source.push_str("export default m;\n");
    Ok(source)
}

/// Whether `specifier` names a file rather than a built-in.
fn is_file_specifier(specifier: &str) -> bool {
    specifier.starts_with(FILE_URL)
        || specifier.starts_with("./")
        || specifier.starts_with("../")
        || specifier == "."
        || specifier == ".."
        || specifier.starts_with('/')
}

/// The path a file specifier resolves to, probed the way a bundler resolves one.
fn file_path(base: &str, specifier: &str) -> Result<PathBuf, String> {
    let joined = if let Some(absolute) = path_of(specifier) {
        PathBuf::from(absolute)
    } else {
        let base_path = path_of(base).unwrap_or(base);
        let parent = Path::new(base_path).parent().unwrap_or(Path::new("/"));
        collapse(&parent.join(specifier))
    };
    if joined.is_file() {
        return Ok(joined);
    }
    for probe in PROBES {
        let candidate = PathBuf::from(format!("{}{probe}", joined.display()));
        if candidate.is_file() {
            return Ok(candidate);
        }
    }
    Err(format!(
        "`{specifier}` was not found beside {base} (looked for {}, and the same names under `.js`, `.ts`, `index.js` and `index.ts`)",
        joined.display()
    ))
}

/// The module name for a file path.
pub(crate) fn file_name(path: &Path) -> String {
    format!("{FILE_URL}{}", path.display())
}

/// The file path a module name carries, when it is a file URL or a plain absolute path.
fn path_of(name: &str) -> Option<&str> {
    if let Some(path) = name.strip_prefix(FILE_URL) {
        return Some(path);
    }
    name.starts_with('/').then_some(name)
}

/// Whether `key` can be written as `export const <key>`, so the generated module parses.
///
/// A key that is not an identifier (or is a reserved word) is still reachable as `m["<key>"]` through
/// the default export, which is why it is skipped rather than named.
fn is_exportable(key: &str) -> bool {
    const RESERVED: &[&str] = &[
        "await",
        "break",
        "case",
        "catch",
        "class",
        "const",
        "continue",
        "debugger",
        "default",
        "delete",
        "do",
        "else",
        "enum",
        "export",
        "extends",
        "false",
        "finally",
        "for",
        "function",
        "if",
        "import",
        "in",
        "instanceof",
        "new",
        "null",
        "return",
        "super",
        "switch",
        "this",
        "throw",
        "true",
        "try",
        "typeof",
        "var",
        "void",
        "while",
        "with",
        "yield",
        "let",
        "static",
        "implements",
        "interface",
        "package",
        "private",
        "protected",
        "public",
    ];
    let mut characters = key.chars();
    let Some(first) = characters.next() else {
        return false;
    };
    if !(first.is_alphabetic() || first == '_' || first == '$') {
        return false;
    }
    characters.all(|character| character.is_alphanumeric() || character == '_' || character == '$')
        && !RESERVED.contains(&key)
}

/// Whether the text is a CommonJS module, judged by the `module.exports`/`exports.` it writes.
fn looks_common_js(source: &str) -> bool {
    source.contains("module.exports") || source.contains("exports.")
}

/// A JavaScript string literal for `text`.
fn quoted(text: &str) -> String {
    format!("\"{}\"", text.replace('\\', "\\\\").replace('"', "\\\""))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_relative_specifier_is_a_file_url_beside_the_importer() {
        let directory = std::env::temp_dir().join(format!("dpi-mod-name-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        let dependency = directory.join("dep.js");
        std::fs::write(&dependency, "export const VALUE = 7;\n").unwrap();
        let entry = directory.join("entry.js");
        let base = file_name(&entry);
        assert_eq!(
            file_path(&base, "./dep.js").unwrap(),
            dependency,
            "the importer's directory is the base"
        );
        // An extensionless specifier is probed, because a TypeScript author writes `./dep`.
        assert_eq!(file_path(&base, "./dep").unwrap(), dependency);
        // A missing one names itself.
        let error = file_path(&base, "./absent").expect_err("refused");
        assert!(error.contains("./absent"), "{error}");
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn a_module_name_round_trips_to_its_path() {
        let name = file_name(Path::new("/home/someone/ext/index.js"));
        assert_eq!(name, "file:///home/someone/ext/index.js");
        assert_eq!(path_of(&name), Some("/home/someone/ext/index.js"));
        assert_eq!(path_of("node:fs"), None);
    }

    #[test]
    fn only_identifiers_are_exported_by_name() {
        assert!(is_exportable("readFileSync"));
        assert!(is_exportable("$value"));
        assert!(!is_exportable("default"));
        assert!(!is_exportable("with-dash"));
        assert!(!is_exportable("class"));
    }
}

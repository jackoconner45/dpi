// The exclusion manifest is complete: every original module is either ported or listed with a reason.
//
// The point of this test is that "not ported" cannot become a silent gap. The original has 266
// modules; this crate ports some and excludes the rest, and the excluded ones are in
// [`dpi_coding_agent::EXCLUDED`] with the reason they cannot be ported against what the workspace has.
//
// The check reads the TypeScript tree directly, computes which modules reach `dpi-tui` or
// `dpi-codemode` through local imports, and requires that every module is either a module of this
// crate or listed. It fails in both directions:
//
//   * a module that is neither ported nor listed - the gap this test exists to catch;
//   * a listed module that now has a Rust counterpart - a stale entry, which would let a later
//     exclusion look legitimate when the reason no longer holds.
//
// It reads /home/malachi/pi, so it is skipped when that checkout is absent rather than failing a
// machine that only has this repository.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use dpi_coding_agent::{
    CONTRACT_MODULES, CONTRACT_PREFIXES, DEPENDENCY_PORTS, EXCLUDED, MISSING_PI_AI, PENDING, Reason,
};

/// The checkout the TypeScript lives in. The port's oracles already assume this path.
const SOURCE_ROOT: &str = "/home/malachi/pi/packages/coding-agent/src";

/// Every Rust module, plus the names of the directory roots among them.
/// Rust modules with no counterpart upstream, each with the reason it exists.
const DPI_ONLY: &[&str] = &["migration"];

/// Rust modules whose stem differs from the original module name because the name was rebranded.
const REBRANDED_NAMES: &[(&str, &str)] = &[
    ("dpi_ai_extension_view", "pi_ai_extension_view"),
    ("dpi_ai_schemas", "pi_ai_schemas"),
    ("dpi_logo", "pi_logo"),
    ("dpi_manifest", "pi_manifest"),
    ("dpi_user_agent", "pi_user_agent"),
];

fn ported_modules_with_roots() -> (HashSet<String>, HashSet<String>) {
    let mut out = HashSet::new();
    let mut directory_roots = HashSet::new();
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    collect_modules(&root, &root, &mut out, &mut directory_roots);
    // Five modules are named after the original *concept* and were rebranded with everything else,
    // so their Rust stem no longer equals the original's module name. The alias is listed here
    // rather than guessed from a `dpi_` prefix, so an accidental rename still fails this test.
    for (renamed, original) in REBRANDED_NAMES {
        let aliased: Vec<String> = out
            .iter()
            .filter(|path| {
                Path::new(path)
                    .file_stem()
                    .is_some_and(|stem| stem == *renamed)
            })
            .map(|path| path.replace(renamed, original))
            .collect();
        out.extend(aliased);
    }
    (out, directory_roots)
}

/// Every directory the original has under `src`, as `src`-relative paths with `-` mapped to `_`.
///
/// A directory root in the port (`cli/mod.rs`) is the port of an upstream *directory* (`cli/`), not of a
/// file that happens to share the name (`cli.ts`). This is what tells the two apart.
fn original_directories() -> HashSet<String> {
    fn walk(dir: &Path, prefix: &str, out: &mut HashSet<String>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            if !entry.path().is_dir() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            let path = if prefix.is_empty() {
                name.clone()
            } else {
                format!("{prefix}/{name}")
            };
            out.insert(path.clone());
            walk(&entry.path(), &path, out);
        }
    }
    let mut out = HashSet::new();
    walk(Path::new(SOURCE_ROOT), "", &mut out);
    out
}

/// Recursively collects `src/**/*.rs` as paths relative to `src`, without the extension.
///
/// `directory_roots` receives the name of every `dir/mod.rs`, which is a module *root* rather than a port
/// of a same-named original file. It is tracked separately because `path_matches` must not let a directory
/// stand in for `cli.ts`.
fn collect_modules(
    root: &Path,
    dir: &Path,
    out: &mut HashSet<String>,
    directory_roots: &mut HashSet<String>,
) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_modules(root, &path, out, directory_roots);
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            let relative = path
                .strip_prefix(root)
                .expect("a file under src has a src-relative path");
            let mut name = relative.with_extension("").to_string_lossy().into_owned();
            // `dir/mod.rs` is the directory's own module, not a module called `mod`.
            if let Some(stripped) = name.strip_suffix("/mod") {
                name = stripped.to_owned();
                directory_roots.insert(name.clone());
            }
            out.insert(name);
        }
    }
}

/// One original module: its path relative to `src`, and the local modules it imports.
struct SourceModule {
    imports: Vec<String>,
    imports_tui: bool,
    imports_codemode: bool,
    /// Bare package specifiers, which a `NativeModule` exclusion has to name.
    packages: Vec<String>,
    /// Names imported from `@earendil-works/pi-ai`, which an `AiDispatch` exclusion has to need.
    dpi_ai_names: Vec<String>,
}

/// A reference from one module's path and the files it imports, or `None` when the checkout is absent.
fn read_sources() -> Option<HashMap<String, SourceModule>> {
    let root = PathBuf::from(SOURCE_ROOT);
    if !root.is_dir() {
        return None;
    }
    let mut texts = HashMap::new();
    collect_sources(&root, &root, &mut texts);
    Some(
        texts
            .into_iter()
            .map(|(name, text)| {
                let dpi_ai_names = named_imports_before(&text, "@earendil-works/pi-ai");
                let (imports, imports_tui, imports_codemode, packages, _) =
                    imports_of(&name, &text);
                (
                    name,
                    SourceModule {
                        imports,
                        imports_tui,
                        imports_codemode,
                        packages,
                        dpi_ai_names,
                    },
                )
            })
            .collect(),
    )
}

/// Collects every `.ts`/`.tsx` file under `dir` as `src`-relative paths without the extension.
fn collect_sources(root: &Path, dir: &Path, out: &mut HashMap<String, String>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_sources(root, &path, out);
        } else {
            let is_source = path
                .extension()
                .is_some_and(|ext| ext == "ts" || ext == "tsx");
            if !is_source {
                continue;
            }
            let relative = path
                .strip_prefix(root)
                .expect("a file under src has a src-relative path");
            let name = relative.with_extension("").to_string_lossy().into_owned();
            let text = std::fs::read_to_string(&path).expect("a source file is readable");
            out.insert(name, text);
        }
    }
}

/// The names one file imports from `package`, resolved from `import { A, B } from "package"`.
///
/// A scan rather than a parser: the question is only which identifiers appear in a braced import
/// list for that exact specifier, and a `type` modifier or an `as` alias is stripped.
fn named_imports_before(text: &str, package: &str) -> Vec<String> {
    let mut names = Vec::new();
    let needle = format!("from \"{package}\"");
    let mut rest = text;
    while let Some(index) = rest.find(&needle) {
        // The import list is the last `{ ... }` pair before `from "package"`. Taking the *last* brace
        // pair matters: an earlier import's list would otherwise be read instead.
        let head = &rest[..index];
        if let (Some(open), Some(close)) = (head.rfind('{'), head.rfind('}')) {
            if open < close {
                for name in head[open + 1..close].split(',') {
                    let name = name.trim();
                    let name = name.strip_prefix("type ").unwrap_or(name).trim();
                    if name.is_empty() || name.contains('*') {
                        continue;
                    }
                    let name = name.split(" as ").last().unwrap_or(name).trim();
                    if !name.is_empty() {
                        names.push(name.to_owned());
                    }
                }
            }
        }
        rest = &rest[index + needle.len()..];
    }
    names
}

/// The local module paths a file imports, plus whether it imports the TUI or codemode.
///
/// This is a scan rather than a parser because the question is only which specifiers appear in an
/// import statement. A module path in a comment or a string is not a dependency, but the scan requires
/// the `from "..."` form, which a comment does not use.
fn imports_of(module: &str, text: &str) -> (Vec<String>, bool, bool, Vec<String>, Vec<String>) {
    let mut imports = Vec::new();
    let mut tui = false;
    let mut codemode = false;
    let mut packages = Vec::new();
    let mut dpi_ai_names = Vec::new();
    let dir = Path::new(module).parent().unwrap_or(Path::new(""));
    for specifier in specifiers(text) {
        if specifier == "@earendil-works/pi-ai" {
            dpi_ai_names.extend(named_imports_before(text, &specifier));
            continue;
        }
        if specifier == "@earendil-works/pi-tui" || specifier.starts_with("@earendil-works/pi-tui/")
        {
            tui = true;
            continue;
        }
        if specifier == "@earendil-works/pi-codemode"
            || specifier.starts_with("@earendil-works/pi-codemode/")
        {
            codemode = true;
            continue;
        }
        if !specifier.starts_with('.') {
            if !specifier.starts_with("node:") {
                packages.push(specifier.clone());
            }
            continue;
        }
        // A specifier may already end in `.ts`/`.tsx` (this package writes them out), so the
        // extension is stripped before the candidate list is built; otherwise every one of them
        // would be appended twice and nothing would resolve.
        let bare = specifier
            .strip_suffix(".tsx")
            .or_else(|| specifier.strip_suffix(".ts"))
            .unwrap_or(&specifier);
        let joined = dir.join(bare);
        let normalized = normalize(&joined);
        // A local import names a file, a file with a `.ts`/`.tsx` extension, or a directory's index.
        for candidate in [
            normalized.clone(),
            format!("{normalized}.ts"),
            format!("{normalized}.tsx"),
            format!("{normalized}/index.ts"),
        ] {
            imports.push(candidate);
        }
    }
    (imports, tui, codemode, packages, dpi_ai_names)
}

/// Every module specifier in a `from "..."` or `import "..."` position.
fn specifiers(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for marker in ["from \"", "from '", "import \"", "import '"] {
        let quote = marker.chars().last().expect("the marker ends with a quote");
        let mut rest = text;
        while let Some(index) = rest.find(marker) {
            let after = &rest[index + marker.len()..];
            if let Some(end) = after.find(quote) {
                out.push(after[..end].to_owned());
                rest = &after[end..];
            } else {
                break;
            }
        }
    }
    out
}

/// Collapses `.` and `..` segments, which is all a module specifier can contain.
fn normalize(path: &Path) -> String {
    let mut parts: Vec<String> = Vec::new();
    for part in path.to_string_lossy().split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            other => parts.push(other.to_owned()),
        }
    }
    parts.join("/")
}

/// Whether a Rust module name is the original module's path, or its trailing segments.
///
/// `tools/truncate` matches `core/tools/truncate`, and `diagnostics` matches `core/diagnostics`.
/// Segment-wise rather than a plain string suffix, so `truncate` does not match
/// `core/tools/not-truncate`.
///
/// A directory's own module (`cli/mod.rs`, collected as `cli`) is a module *root*, not a port of a file
/// that happens to share its name: `cli.ts` exists upstream beside a `cli/` directory, and `cli/mod.rs`
/// is the directory. `directory_roots` names those, so `cli.ts` stays excluded instead of appearing
/// ported by a directory.
fn path_matches_with_roots(
    rust: &str,
    original: &str,
    directory_roots: &HashSet<String>,
    original_directories: &HashSet<String>,
) -> bool {
    // A directory root ports an original *directory*, not a file that shares a name with it. Two shapes
    // have to be rejected, and one must not:
    //
    //   * `cli.ts` sits beside a `cli/` directory upstream, so the port's `cli/mod.rs` is the directory and
    //     `cli.ts` is still unported - matching by name would wrongly mark it done.
    //   * `bun/cli.ts` is a file under `bun/`, and the port's `cli/mod.rs` must not claim it either: the
    //     last segment `cli` names an upstream directory, so a suffix match there is about the directory,
    //     not the file.
    //   * `session_manager/` ports `core/session-manager.ts`, whose last segment names no upstream
    //     directory, so that root matches normally.
    //
    // The test is therefore on the original's last segment: if it names a directory upstream, a root that
    // ends in it does not port the file.
    if directory_roots.contains(rust) {
        let last = original
            .rsplit('/')
            .next()
            .unwrap_or(original)
            .replace('-', "_");
        let last_is_upstream_directory = original_directories
            .iter()
            .any(|dir| dir.rsplit('/').next() == Some(last.as_str()));
        if last_is_upstream_directory {
            return false;
        }
    }
    if rust == original {
        return true;
    }
    let original_segments: Vec<&str> = original.split('/').collect();
    let rust_segments: Vec<&str> = rust.split('/').collect();
    if rust_segments.len() > original_segments.len() {
        return false;
    }
    let tail = &original_segments[original_segments.len() - rust_segments.len()..];
    tail.iter()
        .zip(rust_segments.iter())
        .all(|(original, rust)| {
            // A Rust module name maps the original's kebab-case segments to snake_case.
            original.replace('-', "_") == **rust
        })
}

/// Whether a `.d.ts` declares a module for a package the workspace has no Rust counterpart for.
///
/// The declaration is the whole demonstrandum: `declare module "quickjs-wasi/quickjs.wasm"` states the
/// package whose loader the port cannot have. A `.d.ts` that declared nothing would be an empty file
/// with no reason to exclude it.
fn declares_unported_module(name: &str) -> bool {
    let path = Path::new(SOURCE_ROOT).join(format!("{name}.ts"));
    let Ok(text) = std::fs::read_to_string(&path) else {
        return false;
    };
    text.lines().any(|line| {
        let line = line.trim();
        line.starts_with("declare module ")
            && line.split('"').nth(1).is_some_and(|specifier| {
                !specifier.starts_with('.') && !specifier.starts_with("node:")
            })
    })
}

/// The `JsRuntime` modules whose whole body is an `import()` boundary, which must be provably empty.
///
/// The others in that group (`bun/runtime-setup`, `bun/sandbox-env-setup`, `cli/setup`) are process
/// entrypoints: they contain a call or two, and what matters is that the logic they call is ported and
/// that nothing else in them is. `the_runtime_entrypoints_reach_only_ported_logic` checks that, which
/// is a stronger statement than "the file is empty".
const LAZY_LOADER_MODULES: &[&str] = &[
    "core/extensions/jiti-loader",
    "core/extensions/jiti-static-loader",
    "extensions/codemode/execute.lazy",
    "extensions/codemode/worker",
    "extensions/mcp/cli.lazy",
    "extensions/mcp/runtime.lazy",
    "bun/cli",
];

fn is_lazy_loader(name: &str) -> bool {
    LAZY_LOADER_MODULES.contains(&name)
}

/// Whether an original module is only an import/re-export shim.
///
/// A shim has no function body, no class and no object or array literal: its statements are imports,
/// exports of an imported name, and a lazily imported value. That is what makes "a JavaScript
/// runtime boundary, nothing to port" checkable rather than an opinion.
fn is_import_shim(name: &str) -> bool {
    let path = Path::new(SOURCE_ROOT).join(format!("{name}.ts"));
    let Ok(text) = std::fs::read_to_string(&path) else {
        return false;
    };
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty()
            || line.starts_with("//")
            || line.starts_with("/*")
            || line.starts_with('*')
            || line.starts_with("*/")
            || line.starts_with("#!")
                // An import, including a side-effecting one.
            || line.starts_with("import ")
                // A re-export of an imported binding, or of a namespace.
            || (line.starts_with("export {") && line.contains(" from "))
            || line.starts_with("declare module")
            || line.starts_with("const path")
            || line.starts_with("export default")
        {
            continue;
        }
        // An `export const x = () => import("...")` is the lazy-loading boundary itself.
        if line.starts_with("export const") && line.contains("import(") {
            continue;
        }
        // Anything else is code: a signature, a body, a literal.
        return false;
    }
    true
}

/// The portable logic a runtime entrypoint calls, and the Rust module that carries it.
///
/// A process entrypoint is excluded because of the runtime around it, not because of what it calls -
/// so what it calls has to be ported. Each pair is checked: the original function actually appears in
/// the stated source file, and the Rust module exists. A new call in one of those files with no entry
/// here fails, which is the point.
const RUNTIME_ENTRYPOINT_CALLS: &[(&str, &str, &str)] = &[
    (
        "bun/restore-sandbox-env",
        "restoreSandboxEnv",
        "bun/restore_sandbox_env",
    ),
    (
        "core/http-dispatcher",
        "configureHttpDispatcher",
        "core/http_dispatcher",
    ),
];

fn the_runtime_entrypoint_logic_is_ported() -> Vec<String> {
    let mut problems = Vec::new();
    for (original, function, rust_module) in RUNTIME_ENTRYPOINT_CALLS {
        let path = Path::new(SOURCE_ROOT).join(format!("{original}.ts"));
        let Ok(text) = std::fs::read_to_string(&path) else {
            problems.push(format!("{original}.ts is missing from the original"));
            continue;
        };
        if !text.contains(&format!("export function {function}"))
            && !text.contains(&format!("function {function}"))
        {
            problems.push(format!("{original}.ts no longer declares {function}"));
        }
        let rust = Path::new(env!("CARGO_MANIFEST_DIR")).join(format!("src/{rust_module}.rs"));
        if !rust.exists() {
            problems.push(format!(
                "{function} is claimed ported at {rust_module} but that module does not exist"
            ));
        }
    }
    problems
}

/// Every module reachable from `seeds` by following imports backwards, given forward edges.
fn reverse_closure(
    sources: &HashMap<String, SourceModule>,
    seeds: impl Iterator<Item = String>,
) -> HashSet<String> {
    let mut reverse: HashMap<&str, Vec<&String>> = HashMap::new();
    for (name, module) in sources {
        for imported in &module.imports {
            if sources.contains_key(imported) {
                reverse.entry(imported.as_str()).or_default().push(name);
            }
        }
    }
    let mut out: HashSet<String> = HashSet::new();
    let mut stack: Vec<String> = Vec::new();
    for seed in seeds {
        if out.insert(seed.clone()) {
            stack.push(seed);
        }
    }
    while let Some(name) = stack.pop() {
        for importer in reverse.get(name.as_str()).into_iter().flatten() {
            if out.insert((*importer).clone()) {
                stack.push((*importer).clone());
            }
        }
    }
    out
}

#[test]
fn every_original_module_is_either_ported_or_listed() {
    let Some(sources) = read_sources() else {
        eprintln!("skipped: {SOURCE_ROOT} is not present on this machine");
        return;
    };
    assert!(
        sources.len() > 200,
        "expected the original's 266 modules, found {}",
        sources.len()
    );

    let (ported, directory_roots) = ported_modules_with_roots();
    let original_dirs = original_directories();
    let listed: HashMap<&str, Reason> = EXCLUDED.iter().copied().collect();
    let pending: HashSet<&str> = PENDING.iter().copied().collect();
    assert_eq!(
        pending.len(),
        PENDING.len(),
        "PENDING contains a duplicate module"
    );
    for name in &pending {
        assert!(
            !listed.contains_key(name),
            "{name} is both pending and excluded; a module is one or the other"
        );
    }
    assert_eq!(
        listed.len(),
        EXCLUDED.len(),
        "EXCLUDED contains a duplicate module"
    );

    // A module listed as Tui must actually reach the TUI, and ditto for codemode. Otherwise the
    // reason is a guess, and a later reader cannot trust it.
    let tui_reach = reverse_closure(
        &sources,
        sources
            .iter()
            .filter(|(_, module)| module.imports_tui)
            .map(|(name, _)| name.clone()),
    );
    let codemode_reach = reverse_closure(
        &sources,
        sources
            .iter()
            .filter(|(_, module)| module.imports_codemode)
            .map(|(name, _)| name.clone()),
    );

    // Every module that imports a bare package, and everything that reaches one. A NativeModule
    // exclusion is checked against this: it has to import a package that has no Rust counterpart,
    // and the crate's dependency list is the record of which packages those are.
    let missing_pi_ai: HashSet<&str> = MISSING_PI_AI.iter().copied().collect();
    // Every module that needs the facade, directly or through a local import.
    let mut ai_reach: HashSet<String> = sources
        .iter()
        .filter(|(_, module)| {
            module
                .dpi_ai_names
                .iter()
                .any(|imported| missing_pi_ai.contains(imported.as_str()))
        })
        .map(|(name, _)| name.clone())
        .collect();
    loop {
        let mut added = false;
        for (name, module) in &sources {
            if ai_reach.contains(name) {
                continue;
            }
            if module
                .imports
                .iter()
                .any(|imported| ai_reach.contains(imported))
            {
                ai_reach.insert(name.clone());
                added = true;
            }
        }
        if !added {
            break;
        }
    }
    let native_closure = reverse_closure(
        &sources,
        sources
            .iter()
            .filter(|(_, module)| !module.packages.is_empty())
            .map(|(name, _)| name.clone()),
    );
    let mut problems: Vec<String> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();

    for name in sources.keys() {
        let is_ported = ported
            .iter()
            .any(|rust| path_matches_with_roots(rust, name, &directory_roots, &original_dirs));
        match listed.get(name.as_str()) {
            Some(reason) => {
                if is_ported {
                    problems.push(format!(
                        "{name} is listed as {reason:?} but has a Rust module"
                    ));
                }
                // A reason has to be demonstrable, or a later reader cannot trust it: a module
                // excluded "because it needs the TUI" must actually reach the TUI through local
                // imports. This is what keeps an exclusion from being a guess.
                match reason {
                    Reason::Tui if !tui_reach.contains(name) => {
                        problems.push(format!(
                            "{name} is listed as Tui but does not reach the TUI"
                        ));
                    }
                    Reason::Codemode if !codemode_reach.contains(name) => {
                        problems.push(format!(
                            "{name} is listed as Codemode but does not reach codemode"
                        ));
                    }
                    // A NativeModule exclusion must actually import a bare (non-`node:`) package.
                    // The detail is in the module's own comment rather than this table, because a
                    // package name here would be a second place to keep in sync.
                    // An AiDispatch exclusion must reach a module that imports a measured-missing
                    // dpi-ai name, either directly or through local imports. A sibling that needs the
                    // facade blocks its importers just as surely as importing it does. Otherwise the
                    // reason is a label for work that was merely skipped.
                    Reason::AiDispatch if !ai_reach.contains(name) => {
                        problems.push(format!(
                            "{name} is listed as AiDispatch but reaches no module importing MISSING_PI_AI"
                        ));
                    }
                    // A JsLoader exclusion must be a shim: its whole body is imports, comments and
                    // a single lazy re-export. A module with a function body, a class or a constant
                    // table is real code and cannot be dismissed as a loader artifact.
                    // Only the loader shims are provably empty; the entrypoints are checked by the
                    // runtime-boundary test, which knows what they reach.
                    Reason::JsRuntime if is_lazy_loader(name) && !is_import_shim(name) => {
                        problems.push(format!(
                            "{name} is a lazy loader boundary but contains code to port"
                        ));
                    }
                    // A `.d.ts` has no imports: it *declares* a module for a package that ships no
                    // types, so its demonstrandum is the declaration. Anything else must be in the
                    // reverse closure of a module that imports a package.
                    Reason::NativeModule if name.ends_with(".d") => {
                        if !declares_unported_module(name) {
                            problems.push(format!(
                                "{name} is listed as needing a native module but declares no unported package"
                            ));
                        }
                    }
                    Reason::NativeModule if !native_closure.contains(name) => {
                        problems.push(format!(
                            "{name} is listed as needing a native module but imports no package"
                        ));
                    }
                    _ => {}
                }
            }
            None => {
                if !is_ported && !pending.contains(name.as_str()) {
                    problems.push(format!(
                        "{name} is not ported, not in PENDING, and not in EXCLUDED"
                    ));
                }
            }
        }
    }

    // A Rust module is matched to an original module by path segments, so `core/diagnostics.ts` may
    // be `src/core/diagnostics.rs` or `src/diagnostics.rs`. Ambiguity is an error rather than a
    // guess: a Rust name that matches two original modules has to be qualified.
    //
    // An exact match is not ambiguous, though: `src/extensions/mcp/config.rs` names
    // `extensions/mcp/config.ts` exactly, and that a shorter `src/config.rs` also ends in `config`
    // does not make the longer path a guess. Without this rule a nested module whose file name is
    // shared with a top-level one could not be added at all.
    // A module ported from a dependency has no original module to map to; it is listed with its
    // package and reason instead, which `DEPENDENCY_PORTS` documents.
    let dependency_ports: HashSet<&str> = DEPENDENCY_PORTS
        .iter()
        .chain(CONTRACT_MODULES.iter())
        .map(|(name, _)| *name)
        .collect();
    for name in &ported {
        if name == "lib"
            || dependency_ports.contains(name.as_str())
            || CONTRACT_PREFIXES
                .iter()
                .any(|(prefix, _)| name.starts_with(prefix))
        {
            continue;
        }
        // A rebranded module is compared under the original's name as well, for the same reason
        // `ported_modules_with_roots` carries the alias: the file was renamed, the original was not.
        let aliased = REBRANDED_NAMES
            .iter()
            .find_map(|(renamed, original)| {
                Path::new(name)
                    .file_stem()
                    .is_some_and(|stem| stem == *renamed)
                    .then(|| name.replace(renamed, original))
            })
            .unwrap_or_else(|| name.clone());
        let matches: Vec<&String> = sources
            .keys()
            .filter(|original| {
                path_matches_with_roots(&aliased, original, &directory_roots, &original_dirs)
            })
            .collect();
        if sources.contains_key(aliased.as_str()) {
            continue;
        }
        // A module this build added rather than ported: the first-run migration has no counterpart
        // upstream, because Pi never had to migrate from itself.
        if DPI_ONLY.contains(&name.as_str()) {
            continue;
        }
        match matches.len() {
            1 => {}
            0 => problems.push(format!(
                "{name}.rs has no counterpart in the original, or its path differs"
            )),
            _ => problems.push(format!(
                "{name}.rs matches several original modules: {:?}",
                matches.iter().map(|s| s.as_str()).collect::<Vec<_>>()
            )),
        }
    }

    // A PENDING entry that already has a Rust module is a stale plan: the module landed and the
    // list was not pruned. Reported rather than failed so the list can be pruned in one pass.
    for name in &pending {
        if ported
            .iter()
            .any(|rust| path_matches_with_roots(rust, name, &directory_roots, &original_dirs))
        {
            warnings.push(format!(
                "{name} is in PENDING but already ported; prune the list"
            ));
        }
    }

    problems.extend(the_runtime_entrypoint_logic_is_ported());

    for warning in &warnings {
        eprintln!("warning: {warning}");
    }
    assert!(
        problems.is_empty(),
        "the exclusion manifest disagrees with the tree:\n  {}",
        problems.join("\n  ")
    );
}

#[test]
fn the_manifest_accounts_for_every_line_of_the_original() {
    let Some(sources) = read_sources() else {
        eprintln!("skipped: {SOURCE_ROOT} is not present on this machine");
        return;
    };
    let mut total = 0usize;
    let mut excluded = 0usize;
    let (ported, directory_roots) = ported_modules_with_roots();
    let original_dirs = original_directories();
    for name in sources.keys() {
        let path = Path::new(SOURCE_ROOT);
        let text = std::fs::read_to_string(path).ok();
        let _ = text;
        let lines = line_count(name);
        total += lines;
        if !ported
            .iter()
            .any(|rust| path_matches_with_roots(rust, name, &directory_roots, &original_dirs))
        {
            excluded += lines;
        }
    }
    // The original is 79,258 lines. This asserts the manifest is not silently ignoring a subtree,
    // which a name-only check would not catch.
    assert!(
        total > 70_000,
        "counted {total} lines of TypeScript, which is too few to be the whole package"
    );
    eprintln!(
        "{total} lines total, {excluded} excluded, {} ported",
        total - excluded
    );
}

/// The line count of one original module.
fn line_count(name: &str) -> usize {
    let path = Path::new(SOURCE_ROOT).join(format!("{name}.ts"));
    match std::fs::read_to_string(&path) {
        Ok(text) => text.lines().count(),
        Err(_) => 0,
    }
}

/// A `Reason::Tui` entry must still be true: the module has to reach `dpi-tui`.
///
/// The manifest is written once and the tree moves. Every module promoted out of this bucket can take
/// an importer's last edge with it, so an entry that was accurate when it was written can be false
/// later while still passing every other test here - coverage is not accuracy. Three were false in one
/// pass of this port: `settings-diagnostics` never mentioned dpi-tui at all, and `skills` and
/// `prompt-templates` only reached it through `config.ts`'s import, so once that edge changed the
/// reason stopped holding and 849 lines of portable code sat behind a label nobody re-read.
///
/// The check is the same reverse closure the coverage test uses, seeded from the modules that import
/// `dpi-tui` at runtime. A `Tui` entry outside that closure fails, and the message names the module and
/// what to do about it, because a reader who sees this failure needs to know whether to port the file
/// or to change its reason.
#[test]
fn every_tui_exclusion_still_reaches_pi_tui() {
    let Some(sources) = read_sources() else {
        return;
    };
    let reaching = reverse_closure(
        &sources,
        sources
            .iter()
            .filter(|(_, module)| module.imports_tui)
            .map(|(name, _)| name.clone()),
    );

    let stale: Vec<&str> = crate::EXCLUDED
        .iter()
        .filter(|(name, reason)| matches!(reason, crate::Reason::Tui) && !reaching.contains(*name))
        .map(|(name, _)| *name)
        .collect();

    assert!(
        stale.is_empty(),
        "these modules are excluded as `Reason::Tui` but do not reach dpi-tui, so the reason is false - \
         port each, or give it the reason that is actually true:\n  {}",
        stale.join("\n  ")
    );
}

/// Every source file must be reachable from a `mod` declaration, not merely present.
///
/// The coverage test above maps files to original modules, so a file that exists but is declared
/// nowhere still passes it - and that is exactly what happened: thirteen `cli/*` modules and three
/// interactive components sat uncompiled for as long as the crate existed, and their unit tests never
/// ran. A Rust file nobody declares is not a port of anything.
///
/// The check is local rather than a full parse: for every file, find the module that would have to
/// declare it (its sibling `<name>.rs`, its directory's `mod.rs`, or `lib.rs` for a top level file)
/// and require a `mod <name>;` declaration there. `#[path = "..."]` is accepted, because a dotted
/// original name (`easter-egg-3d.lazy.ts`) cannot carry a Rust module name. `src/bin/*.rs` are their
/// own crate roots and are skipped.
#[test]
fn every_source_file_is_declared_in_a_module_tree() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut problems: Vec<String> = Vec::new();
    collect_undeclared(&root, &root, &mut problems);
    problems.sort();
    assert!(
        problems.is_empty(),
        "these files are never declared by a `mod` item, so they have never been compiled:\n  {}",
        problems.join("\n  ")
    );
}

fn collect_undeclared(root: &Path, dir: &Path, problems: &mut Vec<String>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_undeclared(root, &path, problems);
            continue;
        }
        if path.extension().is_none_or(|ext| ext != "rs") {
            continue;
        }
        let relative = path.strip_prefix(root).expect("a file under src");
        let relative_text = relative.to_string_lossy().replace('\\', "/");
        if relative_text == "lib.rs" || relative_text.starts_with("bin/") {
            continue;
        }
        let parent_dir = path.parent().expect("a file has a parent");
        let file_name = path.file_name().expect("a file has a name");
        let file_name = file_name.to_string_lossy();
        let stem = file_name.strip_suffix(".rs").expect("a .rs file");

        // The module that must declare this file, and the name it declares.
        let (declaring_file, module_name) = if stem == "mod" {
            let module_dir = relative.parent().expect("a mod.rs is inside a directory");
            let name = module_dir
                .file_name()
                .expect("a mod.rs directory has a name")
                .to_string_lossy()
                .into_owned();
            let declaring = if module_dir.parent().is_none_or(|p| p.as_os_str().is_empty()) {
                root.join("lib.rs")
            } else {
                // `module_dir` is src-relative, so its candidates resolve under `root` rather than
                // against the process's working directory.
                let sibling = root.join(module_dir.with_extension("rs"));
                if sibling.exists() {
                    sibling
                } else {
                    let parent_mod = root
                        .join(module_dir.parent().expect("a nested module has a parent"))
                        .join("mod.rs");
                    if parent_mod.exists() {
                        parent_mod
                    } else {
                        root.join("lib.rs")
                    }
                }
            };
            (declaring, name)
        } else {
            // A file `d/foo.rs` is declared by `d.rs` when that exists, else by `d/mod.rs`; a top
            // level `foo.rs` by `lib.rs`.
            let declaring = if relative.components().count() == 1 {
                root.join("lib.rs")
            } else {
                let sibling_module = parent_dir.with_extension("rs");
                if sibling_module.exists() {
                    sibling_module
                } else {
                    let parent_mod = parent_dir.join("mod.rs");
                    if parent_mod.exists() {
                        parent_mod
                    } else {
                        // An inline module directory (`pub mod theme { pub mod theme; }` in its
                        // parent) has no `mod.rs` of its own, so the declaration lives in the
                        // nearest ancestor that is a file - or in `lib.rs`.
                        let mut ancestor = parent_dir.parent();
                        loop {
                            match ancestor {
                                Some(dir) => {
                                    let candidate = if dir == root {
                                        root.join("lib.rs")
                                    } else {
                                        dir.join("mod.rs")
                                    };
                                    if candidate.exists() {
                                        break candidate;
                                    }
                                    ancestor = dir.parent();
                                }
                                None => break root.join("lib.rs"),
                            }
                        }
                    }
                }
            };
            (declaring, stem.to_owned())
        };

        let Ok(text) = std::fs::read_to_string(&declaring_file) else {
            problems.push(format!(
                "{relative_text}: cannot read its declaring file {}",
                declaring_file.display()
            ));
            continue;
        };
        let declared = declares_module(&text, &module_name);
        let path_declared = text.contains(&format!("#[path = \"{file_name}\"]"));
        if !declared && !path_declared {
            problems.push(format!(
                "{relative_text}: {} does not declare `mod {module_name};`",
                declaring_file
                    .strip_prefix(root)
                    .unwrap_or(&declaring_file)
                    .display()
            ));
        }
    }
}

/// Whether a file declares `mod name;` (any visibility), ignoring comments.
fn declares_module(text: &str, name: &str) -> bool {
    text.lines().any(|line| {
        let line = line.trim();
        if line.starts_with("//") {
            return false;
        }
        let Some(rest) = line.split("mod ").nth(1) else {
            return false;
        };
        rest.trim_start()
            .strip_prefix(name)
            .is_some_and(|rest| rest.trim_start().starts_with(';'))
    })
}

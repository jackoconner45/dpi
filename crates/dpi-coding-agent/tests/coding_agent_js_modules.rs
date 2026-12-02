// ES module loading: `import` is a statement the engine links, not text a rewriter edits.
//
// dpi's extensions are ES modules - they use multi-line imports, `export { … }` lists, `import.meta`,
// dynamic `import()` and top-level `await` - and the original compiles them with `jiti`. These tests
// pin the same shapes against the port: the file is declared as a module, QuickJS calls the runtime's
// loader for each specifier, and the exported factory runs.
//
// The three things worth failing on are checked separately: a module whose syntax only a real module
// system accepts, a relative dependency that has to be found and type-erased, and a specifier this
// build cannot serve, which must be refused by name.

use std::path::{Path, PathBuf};

use std::sync::Arc;

use dpi_coding_agent::extensions::ExtensionEvent;
use dpi_coding_agent::extensions::js::api::HostBridge;
use dpi_coding_agent::extensions::js::engine::{JsExtension, JsLoadError};

/// A throwaway directory for the files a test imports.
struct TempDir {
    root: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("the clock is after the epoch")
            .as_nanos();
        let root =
            std::env::temp_dir().join(format!("dpi-js-mod-{tag}-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&root).expect("create the directory");
        Self { root }
    }

    fn write(&self, name: &str, source: &str) -> PathBuf {
        let path = self.root.join(name);
        std::fs::write(&path, source).expect("write the file");
        path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn load(path: &Path, source: &str) -> Result<JsExtension, JsLoadError> {
    let host = HostBridge::new("/work", "print");
    JsExtension::load("probe", path.display().to_string(), source, host)
}

#[test]
fn a_module_uses_multiline_imports_export_lists_import_meta_and_dynamic_import() {
    let temp = TempDir::new("esm");
    // A TypeScript dependency: it is found without the extension, and its annotations are erased
    // before the engine parses it.
    temp.write(
        "dep.ts",
        "export const VALUE: number = 41;\nexport function bump(value: number): number {\n\treturn value + 1;\n}\n",
    );
    let entry = temp.write(
        "ext.js",
        r#"
import {
	basename,
	join,
} from "node:path";
import { bump, VALUE } from "./dep";

const here = import.meta.url;
const later = (await import("./dep")).bump;
export { here };

export default function factory(api) {
	api.on("turn_end", function () {});
	api.registerCommand("linked", {
		description: `${basename(here)}:${bump(VALUE)}:${typeof later}:${join("a", "b")}`,
	});
}
"#,
    );
    let source = std::fs::read_to_string(&entry).expect("the entry is readable");
    let engine = load(&entry, &source).expect("a module with these statements links");

    assert!(
        engine.has_handler("turn_end"),
        "the factory ran and registered its handler: {:?}",
        engine.handler_tags()
    );
    let registrations = engine.registrations();
    assert!(
        registrations
            .iter()
            .any(|(kind, name)| kind == "command" && name == "linked"),
        "the command was registered: {registrations:?}"
    );
}

#[test]
fn a_module_can_await_at_the_top_level() {
    let temp = TempDir::new("tla");
    let entry = temp.write(
        "ext.js",
        r#"
const answer = await Promise.resolve(42);
export default function factory(api) {
	api.registerCommand("awaited", { description: String(answer) });
}
"#,
    );
    let source = std::fs::read_to_string(&entry).expect("the entry is readable");
    let engine = load(&entry, &source).expect("a top-level await settles at load");
    assert!(
        engine
            .registrations()
            .iter()
            .any(|(kind, name)| kind == "command" && name == "awaited"),
        "the factory ran after the await: {:?}",
        engine.registrations()
    );
}

#[test]
fn a_specifier_this_build_does_not_serve_is_refused_by_name() {
    let temp = TempDir::new("bare");
    let entry = temp.write(
        "ext.js",
        "import lodash from \"lodash\";\nexport default function factory() {}\n",
    );
    let source = std::fs::read_to_string(&entry).expect("the entry is readable");
    match load(&entry, &source) {
        Err(JsLoadError::Load(message)) => {
            assert!(
                message.contains("lodash"),
                "the specifier is named: {message}"
            );
            assert!(
                message.contains("node:fs"),
                "the refusal lists what is served: {message}"
            );
        }
        other => panic!("a bare specifier must be refused: {other:?}"),
    }
}

#[test]
fn a_missing_relative_dependency_names_what_it_looked_for() {
    let temp = TempDir::new("missing");
    let entry = temp.write(
        "ext.js",
        "import { x } from \"./absent\";\nexport default function factory() {}\n",
    );
    let source = std::fs::read_to_string(&entry).expect("the entry is readable");
    match load(&entry, &source) {
        Err(JsLoadError::Load(message)) => {
            assert!(message.contains("./absent"), "{message}");
        }
        other => panic!("a missing dependency must be refused: {other:?}"),
    }
}

/// `node:fs.watch`: a real watcher, started on the host's poll thread and delivered through the
/// extension's pump.
///
/// The same shape `child_process.spawn` has: `watch` returns at once, the change is made by another
/// process (here, a thread of this test) while a handler is in flight, and the pump drains the event
/// between QuickJS jobs. A watcher whose path does not exist throws `ENOENT` from `watch` itself,
/// which is the branch `pi-subagents` reads before it falls back to polling.
#[tokio::test]
async fn fs_watch_delivers_a_change_and_refuses_a_missing_path() {
    let temp = TempDir::new("watch");
    let watched = temp.root.join("watched");
    std::fs::create_dir_all(&watched).expect("create the watched directory");
    let target = watched.join("target.txt");
    std::fs::write(&target, "start").expect("write the watched file");
    let result = temp.root.join("events.json");
    let entry = temp.write(
        "ext.js",
        &format!(
            r#"
import fs from "node:fs";

const WATCHED = {watched:?};
const TARGET = {target:?};
const MISSING = {missing:?};
const RESULT = {result:?};

export default function factory(api) {{
	api.on("turn_start", async () => {{
		const events = [];
		let refusal = null;
		try {{
			fs.watch(MISSING);
		}} catch (error) {{
			refusal = {{ code: error.code, message: error.message }};
		}}
		const watcher = fs.watch(WATCHED, (eventType, filename) => {{
			events.push([eventType, filename]);
		}});
		watcher.on("error", (error) => events.push(["error", error.code]));
		watcher.unref?.();
		for (let step = 0; step < 30; step += 1) {{
			await new Promise((resolve) => setTimeout(resolve, 100));
		}}
		// The watcher is left open: stopping the extension has to close it.
		fs.writeFileSync(RESULT, JSON.stringify({{ refusal, events }}));
	}});
}}
"#,
            missing = temp.root.join("absent"),
        ),
    );
    let source = std::fs::read_to_string(&entry).expect("the entry is readable");
    let host = HostBridge::new("/work", "print");
    let bridge = Arc::clone(&host);
    let engine = JsExtension::load("probe", entry.display().to_string(), &source, host)
        .expect("an extension that watches a path loads");

    // Another process writes into the watched directory while the handler awaits.
    let append = target.clone();
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(400));
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&append)
            .expect("open the watched file");
        std::io::Write::write_all(&mut file, b" more").expect("append to the watched file");
    });

    engine
        .emit(&ExtensionEvent::TurnStart)
        .await
        .expect("the handler settles while the pump drains the watch");

    let recorded: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&result).expect("the result file exists"))
            .expect("the result is JSON");
    assert_eq!(
        recorded
            .get("refusal")
            .and_then(|refusal| refusal.get("code"))
            .and_then(serde_json::Value::as_str),
        Some("ENOENT"),
        "a missing path is refused with Node's code: {recorded}"
    );
    let events = recorded
        .get("events")
        .and_then(serde_json::Value::as_array)
        .expect("the events list");
    assert!(
        events.iter().any(|event| {
            event.get(0).and_then(serde_json::Value::as_str) == Some("change")
                && event.get(1).and_then(serde_json::Value::as_str) == Some("target.txt")
        }),
        "the append is reported as a change of the watching path: {recorded}"
    );
    assert_eq!(
        bridge.watch_count(),
        1,
        "the watcher a handler started is still live on the host"
    );
    drop(engine);
    assert_eq!(
        bridge.watch_count(),
        0,
        "stopping the extension closes the watchers it started"
    );
}

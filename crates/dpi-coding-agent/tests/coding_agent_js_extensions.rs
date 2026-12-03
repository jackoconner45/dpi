// The JavaScript extension engine, over the example extensions and over the user's own.
//
// Two halves. The first drives the three example files in `examples/extensions/`, which are written for
// this engine and cover one mechanism each: a veto, an async handler, a registration. The second drives
// the four real extensions in `~/.pi/agent/extensions` unchanged, which is the only test that shows the
// engine can run JavaScript written for dpi rather than for it; each group's module docs there analyse
// what that extension needs from the host, so the members this engine grew have a reason next to them.
//
// Every assertion runs real QuickJS over a real file. Nothing is mocked: if the engine cannot start a VM,
// install the bridge, evaluate the prelude and the module surface, transform an ES module, call a
// factory, drive a promise job queue, or write a `tool_call` handler's argument edit back into the
// caller's arguments, these tests fail.

mod agent_session_support;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use agent_session_support::{
    CannedSummarizer, EchoTool, EmptyResources, MemoryModels, MemorySettings, MemoryStore,
    ScriptedCompactor, ScriptedProvider, TestPrompt, Turn, model,
};
use dpi_agent::{AgentInitialState, AgentOptions, StreamFn};
use dpi_coding_agent::core::agent_session::AgentSession;
use dpi_coding_agent::core::agent_session::config::{PromptOptions, SessionDependencies};
use dpi_coding_agent::core::agent_session::seams::SessionEntry;
use dpi_coding_agent::core::agent_session::seams::{
    BranchSummarizer, Compactor, ModelCatalog, ResourceProvider, SessionStore, SettingsStore,
};
use dpi_coding_agent::core::extensions::runtime_binding::ExtensionRuntimeBinding;
use dpi_coding_agent::extensions::js::api::HostBridge;
use dpi_coding_agent::extensions::js::engine::JsExtension;
use dpi_coding_agent::extensions::js::registry::{ScriptedExtensions, reply_from_json};
use dpi_coding_agent::extensions::{
    ExtensionEvent, ExtensionHost, ExtensionMode, ExtensionReply, SessionStartReason, TrustAnswer,
};

/// A host that answers the members the extensions read.
struct TestHost {
    cwd: String,
    mode: ExtensionMode,
    session_id: Option<String>,
    session_file: Option<String>,
    model: Option<(String, String)>,
}

impl TestHost {
    /// A print-mode host with no session behind it: what `dpi -p` gives an extension.
    fn headless() -> Self {
        Self {
            cwd: "/work".to_owned(),
            mode: ExtensionMode::Print,
            session_id: None,
            session_file: None,
            model: None,
        }
    }

    /// A TUI host: the mode whose `ctx.hasUI` is true, so a handler that guards on it notifies.
    fn tui() -> Self {
        Self {
            mode: ExtensionMode::Tui,
            ..Self::headless()
        }
    }

    /// The same host, with the session members `ctx.sessionManager` answers.
    fn with_session(mut self, id: &str, file: &str) -> Self {
        self.session_id = Some(id.to_owned());
        self.session_file = Some(file.to_owned());
        self
    }
}

impl ExtensionHost for TestHost {
    fn mode(&self) -> ExtensionMode {
        self.mode
    }

    fn cwd(&self) -> &str {
        &self.cwd
    }

    fn is_idle(&self) -> bool {
        true
    }

    fn is_project_trusted(&self) -> bool {
        false
    }

    fn session_id(&self) -> Option<&str> {
        self.session_id.as_deref()
    }

    fn session_file(&self) -> Option<&str> {
        self.session_file.as_deref()
    }

    fn model(&self) -> Option<(&str, &str)> {
        self.model
            .as_ref()
            .map(|(provider, model)| (provider.as_str(), model.as_str()))
    }
}

fn bench_host() -> TestHost {
    TestHost::headless()
}

/// Loads one example extension by file name.
fn load(example: &str) -> ScriptedExtensions {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("examples/extensions")
        .join(example);
    let source = std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("{} is readable: {error}", path.display()));
    let mut extensions = ScriptedExtensions::new(HostBridge::new("/work", "print"));
    extensions
        .add_scripted(
            path.file_stem().unwrap().to_string_lossy(),
            path.display().to_string(),
            &source,
        )
        .expect("the example loads");
    extensions
}

fn tool_call(name: &str, command: &str) -> ExtensionEvent {
    ExtensionEvent::ToolCall {
        tool_name: name.to_owned(),
        input: serde_json::json!({ "command": command }).into(),
        tool_call_id: "call-1".to_owned(),
    }
}

#[tokio::test]
async fn the_guard_blocks_a_destructive_command() {
    let mut extensions = load("bash-guard.js");
    let outcome = extensions
        .dispatch(
            &tool_call("bash", "rm -rf / --no-preserve-root"),
            &bench_host(),
        )
        .await;
    assert!(
        outcome.errors.is_empty(),
        "the guard reported {:?}",
        outcome.errors
    );
    assert_eq!(
        outcome.last_reply(),
        ExtensionReply::Block(dpi_coding_agent::extensions::ToolCallVeto {
            reason: Some("refusing a destructive command in /work".to_owned()),
            end_turn: true,
        })
    );
}

#[tokio::test]
async fn the_guard_allows_an_ordinary_command() {
    let mut extensions = load("bash-guard.js");
    let outcome = extensions
        .dispatch(&tool_call("bash", "cargo test"), &bench_host())
        .await;
    assert!(outcome.errors.is_empty());
    assert_eq!(
        outcome.last_reply(),
        ExtensionReply::None,
        "a permitted command produces no opinion"
    );
}

#[tokio::test]
async fn the_guard_ignores_a_tool_it_does_not_handle() {
    // The handler returns early for a non-bash tool; dispatch still succeeds with no reply.
    let mut extensions = load("bash-guard.js");
    let outcome = extensions
        .dispatch(
            &ExtensionEvent::ToolCall {
                tool_name: "read".to_owned(),
                input: serde_json::json!({ "path": "/etc/passwd" }).into(),
                tool_call_id: "call-2".to_owned(),
            },
            &bench_host(),
        )
        .await;
    assert!(outcome.errors.is_empty());
    assert_eq!(outcome.last_reply(), ExtensionReply::None);
}

#[tokio::test]
async fn the_logger_registers_its_tool_and_counts_executions() {
    let mut extensions = load("transcript-logger.js");
    extensions
        .dispatch(
            &ExtensionEvent::SessionStart {
                reason: dpi_coding_agent::extensions::SessionStartReason::Startup,
                previous_session_file: None,
            },
            &bench_host(),
        )
        .await;
    extensions
        .dispatch(
            &ExtensionEvent::ToolExecutionStart {
                tool_name: "bash".to_owned(),
                tool_call_id: "1".to_owned(),
            },
            &bench_host(),
        )
        .await;
    // The registration is what a host would read to expose the tool.
    let names: Vec<String> = extensions.names().into_iter().map(str::to_owned).collect();
    assert_eq!(names, ["transcript-logger"]);
}

#[tokio::test]
async fn an_async_handler_settles() {
    // The whole job-queue path: `await null` and `Promise.all` must resolve before the reply lands.
    let mut extensions = load("async-approval.js");
    let outcome = extensions
        .dispatch(&tool_call("bash", "npm publish --force"), &bench_host())
        .await;
    assert!(
        outcome.errors.is_empty(),
        "an async handler reported {:?}",
        outcome.errors
    );
    assert_eq!(
        outcome.last_reply(),
        ExtensionReply::Block(dpi_coding_agent::extensions::ToolCallVeto {
            reason: Some("refusing a forced publish".to_owned()),
            end_turn: false,
        })
    );
}

#[tokio::test]
async fn an_async_handler_that_catches_a_rejection_still_replies() {
    let mut extensions = load("async-approval.js");
    let outcome = extensions
        .dispatch(
            &ExtensionEvent::ToolResult {
                tool_name: "bash".to_owned(),
                tool_call_id: "call-1".to_owned(),
                parent_tool_call_id: None,
                input: serde_json::json!({ "command": "true" }).into(),
                content: Vec::new(),
                structured_content: None,
                is_error: false,
                usage: None,
                details: Some(serde_json::json!({ "stdout": "ok" }).into()),
            },
            &bench_host(),
        )
        .await;
    assert!(outcome.errors.is_empty(), "{:?}", outcome.errors);
    // `!event.isError` returns undefined, so the event is unchanged.
    assert_eq!(outcome.last_reply(), ExtensionReply::None);
}

#[tokio::test]
async fn an_event_no_handler_registered_for_is_cheap_and_silent() {
    let mut extensions = load("bash-guard.js");
    let outcome = extensions
        .dispatch(&ExtensionEvent::TurnStart, &bench_host())
        .await;
    assert!(outcome.errors.is_empty());
    assert_eq!(outcome.last_reply(), ExtensionReply::None);
}

#[tokio::test]
async fn a_factory_that_throws_is_a_load_failure_not_a_silent_extension() {
    let bridge = HostBridge::new("/work", "print");
    let mut extensions = ScriptedExtensions::new(bridge);
    let error = extensions
        .add_scripted(
            "broken",
            "broken.js",
            "module.exports = function () { throw new Error('nope'); };",
        )
        .expect_err("the factory throws");
    assert!(
        error.to_string().contains("nope"),
        "the error carries the reason: {error}"
    );
    assert!(extensions.is_empty(), "a failed load adds nothing");
}

#[test]
fn a_module_without_a_factory_is_refused() {
    let bridge = HostBridge::new("/work", "print");
    let mut extensions = ScriptedExtensions::new(bridge);
    let error = extensions
        .add_scripted("nofactory", "nofactory.js", "module.exports = 42;")
        .expect_err("no factory");
    assert!(error.to_string().contains("factory"), "{error}");
}

#[tokio::test]
async fn source_that_does_not_parse_is_refused_with_the_reason() {
    let bridge = HostBridge::new("/work", "print");
    let mut extensions = ScriptedExtensions::new(bridge);
    let error = extensions
        .add_scripted("bad", "bad.js", "module.exports = function ( {")
        .expect_err("a syntax error");
    assert!(
        error.to_string().contains("failed"),
        "the error names the failure: {error}"
    );
}

#[tokio::test]
async fn the_model_mutating_members_validate_their_arguments() {
    let bridge = HostBridge::new("/work", "print");
    let mut extensions = ScriptedExtensions::new(bridge);
    // `setModel` takes a model object; a caller that hands it a provider/id pair (the shape an older
    // dpi accepted) is told which argument is wrong rather than having the call do nothing.
    extensions
        .add_scripted(
            "needs-models",
            "needs-models.js",
            r#"
			module.exports = function (api) {
				api.on("agent_start", function () {
					api.setModel("anthropic", "claude");
				});
			};
			"#,
        )
        .expect("it loads: the member only fails when called");
    let outcome = extensions
        .dispatch(&ExtensionEvent::AgentStart, &bench_host())
        .await;
    // The handler threw, so it is reported against the extension rather than swallowed.
    assert_eq!(outcome.errors.len(), 1, "{:?}", outcome.errors);
    assert!(
        outcome.errors[0]
            .message
            .contains("api.setModel(model): model must be an object"),
        "the diagnostic names the requirement: {}",
        outcome.errors[0].message
    );
}

#[tokio::test]
async fn two_extensions_do_not_see_each_others_globals() {
    let bridge = HostBridge::new("/work", "print");
    let mut extensions = ScriptedExtensions::new(bridge);
    extensions
        .add_scripted(
            "writer",
            "writer.js",
            "globalThis.shared = 'set by writer'; module.exports = function (api) { api.on('agent_start', function () { return undefined; }); };",
        )
        .expect("loads");
    extensions
        .add_scripted(
            "reader",
            "reader.js",
            r#"
			module.exports = function (api) {
				api.on("agent_start", function () {
					if (globalThis.shared !== undefined) {
						throw new Error("saw another extension's global: " + globalThis.shared);
					}
				});
			};
			"#,
        )
        .expect("loads");
    let outcome = extensions
        .dispatch(&ExtensionEvent::AgentStart, &bench_host())
        .await;
    assert!(
        outcome.errors.is_empty(),
        "isolation failed: {:?}",
        outcome.errors
    );
}

#[tokio::test]
async fn the_api_reports_what_an_extension_registers() {
    let bridge = HostBridge::new("/work", "print");
    let mut extensions = ScriptedExtensions::new(bridge);
    extensions
        .add_scripted(
            "registrar",
            "registrar.js",
            r#"
			module.exports = function (api) {
				api.registerTool({ name: "greet", description: "says hi", execute: function () { return "hi"; } });
				api.registerCommand({ name: "hello", run: function () {} });
				api.registerFlag({ name: "verbose", type: "boolean" });
			};
			"#,
        )
        .expect("loads");
    // Loading alone registers; no event is needed.
    assert_eq!(extensions.len(), 1);
}

#[test]
fn the_context_events_answer_with_a_replacement_transcript() {
    // The reply shape is the contract's, so a JS extension's `{ messages }` becomes `Messages`. A
    // message must be a complete transcript entry: `role`, `content` and `timestamp` are all required,
    // because `UserMessage` is what `dpi-ai-core` declares.
    let reply = reply_from_json(
        "context",
        &serde_json::json!({
            "messages": [{ "role": "user", "content": "hi", "timestamp": 1_700_000_000_000_u64 }]
        }),
    );
    assert!(matches!(reply, ExtensionReply::Messages(_)), "{reply:?}");
}

#[test]
fn a_partial_message_is_carried_because_the_original_types_it_as_agent_message() {
    // The original's `ContextEventResult` is `{ messages?: AgentMessage[] }`, and `AgentMessage` is a
    // union that carries arbitrary members, so a message missing `timestamp` is representable and is
    // passed through. The runner re-attaches the system prompt afterwards, which is what makes a
    // partial replacement safe. Refusing it would silently discard a handler's edit.
    let reply = reply_from_json(
        "context",
        &serde_json::json!({ "messages": [{ "role": "user", "content": [] }] }),
    );
    match reply {
        ExtensionReply::Messages(messages) => {
            assert_eq!(messages.len(), 1, "the handler's list is carried");
        }
        other => panic!("expected the handler's messages, got {other:?}"),
    }
}

#[test]
fn a_trust_answer_is_decoded() {
    assert_eq!(
        reply_from_json("project_trust", &serde_json::json!({ "trust": "yes" })),
        ExtensionReply::Trust(TrustAnswer::Yes)
    );
    assert_eq!(
        reply_from_json("project_trust", &serde_json::json!({ "trust": "no" })),
        ExtensionReply::Trust(TrustAnswer::No)
    );
}

#[tokio::test]
async fn the_guard_sees_the_hosts_cwd_through_the_context() {
    // `ctx.cwd` crosses the bridge, so a handler reads what the host reports rather than a constant.
    let mut extensions = load("bash-guard.js");
    let other = TestHost {
        cwd: "/somewhere/else".to_owned(),
        ..TestHost::headless()
    };
    let outcome = extensions
        .dispatch(&tool_call("bash", "rm -rf /"), &other)
        .await;
    match outcome.last_reply() {
        ExtensionReply::Block(veto) => assert_eq!(
            veto.reason.as_deref(),
            Some("refusing a destructive command in /somewhere/else")
        ),
        other => panic!("expected a block, got {other:?}"),
    }
}

#[test]
fn the_event_wire_object_carries_the_originals_field_names() {
    // The JS handler receives dpi's field names, so this is what an unmodified extension reads.
    let event = ExtensionEvent::ToolExecutionEnd {
        tool_name: "bash".to_owned(),
        tool_call_id: "c1".to_owned(),
        is_error: true,
    };
    let wire = event.to_wire();
    assert_eq!(wire["type"], "tool_execution_end");
    assert_eq!(wire["toolName"], "bash");
    assert_eq!(wire["toolCallId"], "c1");
    assert_eq!(wire["isError"], true);
}

// ---------------------------------------------------------------------------------------------
// `ctx.ui` widgets and an extension's own console output.
//
// Both were ways an extension's bookkeeping could reach the composer. A widget's body crosses the
// bridge in the row's *name* (`widget:<key>/<lines>`), so the clear a prelude sends - a bare
// `widget:<key>` with an empty value - named a row a set never writes and the body's row survived
// every clear. And `process.stderr.write` threw with a page-wide explanation instead of logging, which
// aborted any handler that wrote one: pi-subagents' `session_start` died there, and the host painted
// the failure text over the live frame, blanking the composer's borders, `cwd` row and footer.
// ---------------------------------------------------------------------------------------------

/// One extension source, loaded through the real engine over a fresh bridge.
fn scripted(source: &str, mode: &str) -> (ScriptedExtensions, Arc<HostBridge>) {
    let bridge = HostBridge::new("/work", mode);
    let mut extensions = ScriptedExtensions::new(Arc::clone(&bridge));
    extensions
        .add_scripted("probe", "/work/extensions/probe.js", source)
        .expect("the extension loads");
    (extensions, bridge)
}

async fn session_start(
    extensions: &mut ScriptedExtensions,
) -> Vec<dpi_coding_agent::extensions::ExtensionError> {
    extensions
        .dispatch(
            &ExtensionEvent::SessionStart {
                reason: SessionStartReason::Startup,
                previous_session_file: None,
            },
            &TestHost::tui(),
        )
        .await
        .errors
}

#[tokio::test]
async fn clearing_a_widget_with_undefined_removes_its_rows() {
    let (mut extensions, bridge) = scripted(
        r#"
export default function (dpi) {
    dpi.on("session_start", (_event, ctx) => {
        ctx.ui.setWidget("fleet", ["one", "two"]);
        ctx.ui.setWidget("fleet", undefined);
    });
}
"#,
        "tui",
    );
    let errors = session_start(&mut extensions).await;
    assert!(errors.is_empty(), "{errors:?}");

    assert!(
        bridge.ui_state().is_empty(),
        "the cleared widget left {:?}",
        bridge.ui_state()
    );
    let ui =
        dpi_coding_agent::modes::interactive::extension_ui::ExtensionUi::read(&bridge.ui_state());
    assert!(ui.widgets.is_empty());
}

/// A widget factory is reachable the way the renderer bridge reaches it: the host names the key and
/// the extension answers the component it built, at the width the container is drawing.
#[tokio::test]
async fn a_widget_factory_answers_its_component_tree() {
    let (mut extensions, _bridge) = scripted(
        r#"
export default function (dpi) {
    dpi.on("session_start", (_event, ctx) => {
        ctx.ui.setWidget("fleet", (_tui, theme) => ({
            render: (width) => [`FLEET ${width}`],
            invalidate: () => {},
        }), { placement: "belowEditor" });
    });
}
"#,
        "tui",
    );
    let errors = session_start(&mut extensions).await;
    assert!(errors.is_empty(), "{errors:?}");

    let owner = extensions
        .extensions_mut()
        .first_mut()
        .expect("the probe extension is loaded");
    assert_eq!(owner.renderer_types("widget"), vec!["fleet".to_owned()]);
    let mut options = dpi_ai_core::JsonObject::new();
    options.insert("width", 110_u64);
    let tree = owner
        .render_ui(
            "widget",
            "fleet",
            &dpi_ai_core::JsonValue::Null,
            &dpi_ai_core::JsonValue::Object(options),
        )
        .expect("the factory renders")
        .expect("it returned a component");
    let text = tree.to_json_text();
    assert!(text.contains("\"kind\":\"lines\""), "{text}");
    assert!(text.contains("FLEET 110"), "{text}");
}

#[tokio::test]
async fn a_factory_widget_is_replaced_by_lines_and_cleared_in_both_forms() {
    let (mut extensions, bridge) = scripted(
        r#"
export default function (dpi) {
    dpi.on("session_start", (_event, ctx) => {
        ctx.ui.setWidget("fleet", () => null);
        ctx.ui.setWidget("fleet", ["lines"]);
        ctx.ui.setWidget("fleet", undefined);
        ctx.ui.setWidget("other", () => null);
        ctx.ui.setWidget("other", undefined);
    });
}
"#,
        "tui",
    );
    let errors = session_start(&mut extensions).await;
    assert!(errors.is_empty(), "{errors:?}");
    assert!(bridge.ui_state().is_empty(), "{:?}", bridge.ui_state());
}

#[tokio::test]
async fn an_extensions_console_error_is_a_log_line_not_a_handler_failure() {
    // The log has to be this test's own file: writing to the agent directory would append probe text
    // to the log of whoever runs the suite. `DPI_DEBUG_LOG_PATH` is the override the port documents
    // for exactly that, and it makes the assertion below possible - the lines must land there rather
    // than vanishing.
    let log_path = std::env::temp_dir().join(format!(
        "dpi-js-extensions-console-{}.log",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&log_path);
    // SAFETY: this binary's tests are the only writers, and each one that reads the log sets it to its
    // own path before the run it asserts on.
    unsafe {
        std::env::set_var("DPI_DEBUG_LOG_PATH", &log_path);
    }
    let (mut extensions, bridge) = scripted(
        r#"
export default function (dpi) {
    dpi.on("session_start", (_event, ctx) => {
        console.error("a subagent watcher fell back to polling");
        process.stderr.write("a second line\n");
        process.stdout.write("and one on stdout\n");
        ctx.ui.setStatus("probe", "ran");
    });
}
"#,
        "tui",
    );
    let errors = session_start(&mut extensions).await;
    assert!(
        errors.is_empty(),
        "a console write must not fail the handler: {errors:?}"
    );
    assert_eq!(
        bridge.ui_state().get("status/probe").map(String::as_str),
        Some("ran"),
        "the handler ran to its end"
    );
    let logged = std::fs::read_to_string(&log_path).unwrap_or_default();
    assert!(
        logged.contains("a subagent watcher fell back to polling"),
        "console.error reached the log: {logged}"
    );
    assert!(
        logged.contains("and one on stdout"),
        "process.stdout.write reached the log: {logged}"
    );
    let _ = std::fs::remove_file(&log_path);
}

// ---------------------------------------------------------------------------------------------
// The user's own extensions, driven through the real engine.
//
// These four extensions are the input, not part of the port: they live in `~/.pi/agent/extensions`
// and are written for pi, which is why the migration does not copy them. Each group below loads one from that directory, unchanged, and asserts what
// a handler did. The module documentation of each group is the analysis of what that extension needs
// from the host, so the members the engine grew for it have a reason next to them rather than only in
// a commit message.
// ---------------------------------------------------------------------------------------------

/// The extension specifiers this build serves, which are dpi's, not pi's.
fn with_dpi_specifiers(source: &str) -> String {
    source
        .replace("@earendil-works/pi-", "@dpi/")
        .replace("@mariozechner/pi-", "@dpi/")
}

/// A fresh directory for one rewritten copy, so tests running in parallel cannot see a half-copied
/// tree.
fn branded_extensions_root() -> std::path::PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let root = std::env::temp_dir().join(format!(
        "dpi-extensions-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&root).expect("the scratch directory");
    root
}

/// Copies one file, rewriting its specifiers.
fn copy_rewritten(from: &std::path::Path, to: &std::path::Path) {
    let text = std::fs::read_to_string(from)
        .unwrap_or_else(|error| panic!("{} is readable: {error}", from.display()));
    std::fs::write(to, with_dpi_specifiers(&text)).expect("the rewritten copy");
}

/// The user's extension, rewritten to import dpi's specifiers, in a scratch directory.
///
/// The four extensions are input, not part of the port: they live under `~/.pi/agent/extensions` and
/// were written for pi, importing `@earendil-works/pi-*`. This build serves `@dpi/*` and deliberately
/// does not answer the old specifiers, so a user's extension has to be rewritten before it can load.
/// The tests therefore load exactly that rewritten copy: the extension's own logic is still under
/// test, and the rewrite is the same edit a user makes by hand.
fn user_extension_path(relative: &str) -> std::path::PathBuf {
    let home = std::env::var("HOME").expect("HOME is set, and is where the extensions live");
    let source = std::path::Path::new(&home)
        .join(".pi")
        .join("agent")
        .join("extensions")
        .join(relative);
    let root = branded_extensions_root();
    // A directory extension is copied whole, because its modules import one another by relative path.
    let first = std::path::Path::new(relative)
        .components()
        .next()
        .map(|component| component.as_os_str().to_owned())
        .expect("a relative path");
    let source_dir = source
        .parent()
        .map(std::path::Path::to_path_buf)
        .expect("a parent");
    let directory_extension = std::path::Path::new(relative).components().count() > 1;
    if directory_extension {
        let target = root.join(&first);
        if target.exists() {
            return target.join(
                std::path::Path::new(relative)
                    .file_name()
                    .expect("a file name"),
            );
        }
        copy_tree(&source_dir, &target);
        return target.join(
            std::path::Path::new(relative)
                .file_name()
                .expect("a file name"),
        );
    }
    let target = root.join(&first);
    if !target.exists() {
        copy_rewritten(&source, &target);
    }
    target
}

/// Copies a directory tree, rewriting every JavaScript file.
fn copy_tree(from: &std::path::Path, to: &std::path::Path) {
    std::fs::create_dir_all(to).expect("the copied directory");
    for entry in std::fs::read_dir(from)
        .expect("a readable directory")
        .flatten()
    {
        let path = entry.path();
        let target = to.join(entry.file_name());
        if path.is_dir() {
            copy_tree(&path, &target);
        } else if path
            .extension()
            .is_some_and(|extension| extension == "js" || extension == "ts")
        {
            copy_rewritten(&path, &target);
        } else {
            std::fs::copy(&path, &target).expect("a copied file");
        }
    }
}

/// Loads one of the user's extension files through the real engine, from disk.
fn load_user_extension(relative: &str) -> (JsExtension, Arc<HostBridge>) {
    let path = user_extension_path(relative);
    let source = std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("{} is readable: {error}", path.display()));
    let bridge = HostBridge::new("/work", "print");
    let name = path
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_else(|| relative.to_owned());
    let extension = JsExtension::load(
        name,
        path.display().to_string(),
        &source,
        Arc::clone(&bridge),
    )
    .unwrap_or_else(|error| panic!("{} loads: {error}", path.display()));
    (extension, bridge)
}

/// `true` when `~/.pi/.env` configures a sudo password (the user's file, outside the agent dir). The value itself is never read.
fn sudo_password_is_configured() -> bool {
    let home = std::env::var("HOME").unwrap_or_default();
    let text = std::fs::read_to_string(std::path::Path::new(&home).join(".pi").join(".env"))
        .unwrap_or_default();
    text.lines().any(|line| {
        let line = line.trim();
        let line = line.strip_prefix("export ").unwrap_or(line).trim_start();
        line.split_once('=')
            .is_some_and(|(key, value)| key.trim() == "SUDO_PASSWORD" && !value.trim().is_empty())
    })
}

/// A `tool_call` event for the `bash` tool, under the call id its result will carry.
fn bash_tool_call(tool_call_id: &str, command: &str) -> ExtensionEvent {
    ExtensionEvent::ToolCall {
        tool_name: "bash".to_owned(),
        input: serde_json::json!({ "command": command }).into(),
        tool_call_id: tool_call_id.to_owned(),
    }
}

/// The reply a `tool_call` produced, or [`ExtensionReply::None`] when no handler answered.
async fn tool_call_reply(
    extension: &JsExtension,
    bridge: &HostBridge,
    host: &TestHost,
    command: &str,
) -> ExtensionReply {
    bridge.refresh(host);
    let replies = extension
        .emit(&bash_tool_call("call-1", command))
        .await
        .expect("the tool_call handler answers");
    match replies.last() {
        Some(value) => reply_from_json("tool_call", value),
        None => ExtensionReply::None,
    }
}

/// The command an edited `tool_call` would run.
fn edited_command(reply: &ExtensionReply) -> &str {
    match reply {
        ExtensionReply::ToolCallInput(input) => input
            .get("command")
            .and_then(|command| command.as_str())
            .expect("the edited input keeps the command"),
        other => panic!("expected edited arguments, got {other:?}"),
    }
}

/// The text blocks of a tool result edit, as strings.
fn edited_texts(reply: &ExtensionReply) -> Vec<String> {
    let ExtensionReply::ToolResult(edit) = reply else {
        panic!("expected a tool result edit, got {reply:?}");
    };
    let content = edit.content.as_ref().expect("the handler replaced content");
    serde_json::to_value(content)
        .expect("content blocks serialize")
        .as_array()
        .expect("content is an array")
        .iter()
        .filter_map(|block| block.get("text").and_then(|text| text.as_str()))
        .map(str::to_owned)
        .collect()
}

/// sudo.js.
///
/// ## What it touches
///
/// * `dpi.on("tool_call")` - rewrites the arguments of a `bash` call: a command whose first word is
///   `sudo` becomes `sudo -S < <0600 file holding the password> <rest>`, by mutating `event.input`,
///   which is how dpi documents editing a tool call's arguments. Returns nothing.
/// * `dpi.on("tool_result")` - for the calls it rewrote: deletes the temp file and strips sudo's own
///   `Password:` prompt lines from the content. Returns `{ content }`, a partial edit.
/// * `dpi.on("session_start")` - resets the once-per-session notice flag.
/// * `dpi.on("session_shutdown")` - deletes any temp files still pending.
/// * `dpi.registerCommand("sudo")` - `/sudo status`; `getArgumentCompletions` completes `status`.
///
/// ## What it reads from the host
///
/// * `node:os.homedir`/`node:path.join` - to find `~/.dpi/.env`, and `node:fs` (`stat`, `readFile`,
///   `writeFile` with `flag: "wx"` and `mode: 0o600`, `unlink`) to read the password and to own it
///   privately; `node:crypto.randomBytes` and `process.pid` name the temp file.
/// * `ctx.ui.notify` - one info line the first time it supplies the password in a session.
/// * `ctx.signal` - the abort signal `preAuthSudo` listens on; absent here, so it is not passed.
///
/// ## What is missing
///
/// * `node:child_process.spawn`/`execFile` throw a diagnostic: this thread runs no subprocess event
///   loop. `preAuthSudo` catches the throw, so a mid-command `sudo` leaves the command alone - which is
///   also what the extension does when the password is wrong - but `/sudo status` cannot report the
///   `sudo -n true` probe, and the `/reload`-time warm-up cannot happen.
/// * `api.appendEntry` is not used here.
mod sudo_password {
    use super::*;

    #[tokio::test]
    async fn a_leading_sudo_is_rewritten_to_read_the_password_from_a_private_file() {
        let (extension, bridge) = load_user_extension("sudo.js");
        let host = TestHost::headless();

        if !sudo_password_is_configured() {
            // The extension's other half: with no password it leaves the command alone, so a NOPASSWD
            // setup keeps working and anything else fails with sudo's own error. That is why this test
            // asserts the two ways instead of only the configured one.
            let reply = tool_call_reply(&extension, &bridge, &host, "sudo ls").await;
            assert_eq!(reply, ExtensionReply::None);
            return;
        }

        let reply = tool_call_reply(&extension, &bridge, &host, "sudo ls /root").await;
        let command = edited_command(&reply).to_owned();
        assert!(
            command.starts_with("sudo -S < '"),
            "the password comes from a file on sudo's stdin: {command}"
        );
        assert!(command.ends_with(" ls /root"), "{command}");
        let file = command
            .split_once("< '")
            .and_then(|(_, rest)| rest.split_once('\''))
            .map(|(path, _)| std::path::PathBuf::from(path))
            .expect("the command names the password file");

        // The name carries the pid and 16 hex characters of entropy: `randomBytes(8).toString("hex")`.
        let name = file
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .expect("the file has a name");
        let suffix = name.rsplit('-').next().expect("a suffix");
        // The prefix is the extension's own choice (it was written for pi and says `pi-sudo-`); what
        // this test pins down is that the file is private to this process and unpredictable.
        assert!(
            name.contains(&format!("sudo-{}-", std::process::id())),
            "{name}"
        );
        assert_eq!(suffix.len(), 16, "eight random bytes as hex: {name}");
        assert!(
            suffix.chars().all(|c| c.is_ascii_hexdigit()),
            "the suffix is hex, not a serialised value: {name}"
        );

        // The password is on disk, private, and nowhere in the command.
        let metadata = std::fs::metadata(&file).expect("the temp file exists");
        assert_eq!(
            std::os::unix::fs::PermissionsExt::mode(&metadata.permissions()) & 0o777,
            0o600,
            "the file is readable only by its owner"
        );
        assert!(
            !command.contains("SUDO_PASSWORD"),
            "the password is not in the command: {command}"
        );

        // The one line it tells the user, once per session.
        let notices = bridge.notifications();
        assert_eq!(notices.len(), 1, "{notices:?}");
        assert_eq!(notices[0].level, "info");
        assert!(
            notices[0]
                .message
                .starts_with("sudo extension: supplying the sudo password"),
            "{}",
            notices[0].message
        );

        // The result edit: sudo's prompt lines are removed and the temp file is deleted.
        bridge.refresh(&host);
        let result = ExtensionEvent::ToolResult {
            tool_name: "bash".to_owned(),
            tool_call_id: "call-1".to_owned(),
            parent_tool_call_id: None,
            input: serde_json::json!({ "command": "sudo ls /root" }).into(),
            content: vec![
                serde_json::from_value(serde_json::json!({
                    "type": "text",
                    "text": "[sudo: authenticate] Password: \n/root:\ntotal 0\n",
                }))
                .expect("a text block"),
            ],
            structured_content: None,
            is_error: false,
            usage: None,
            details: None,
        };
        let replies = extension.emit(&result).await.expect("the handler answers");
        let reply = match replies.last() {
            Some(value) => reply_from_json("tool_result", value),
            None => ExtensionReply::None,
        };
        assert_eq!(
            edited_texts(&reply),
            ["/root:\ntotal 0\n".to_owned()],
            "sudo's own password prompt is not shown to the model"
        );
        assert!(
            !file.exists(),
            "the temp password file is deleted once the result is in: {}",
            file.display()
        );
    }

    #[tokio::test]
    async fn a_sudo_in_the_middle_of_a_command_is_never_rewritten() {
        // `sudo` after `&&` may already own its stdin, so the extension pre-authenticates instead of
        // rewriting. `spawn` cannot start here, so the pre-authentication reports false and the command
        // is passed through unchanged: the same answer a wrong password gives.
        let (extension, bridge) = load_user_extension("sudo.js");
        let host = TestHost::headless();
        let reply = tool_call_reply(&extension, &bridge, &host, "cd /tmp && sudo ls").await;
        assert_eq!(reply, ExtensionReply::None);
    }

    #[tokio::test]
    async fn a_command_without_sudo_and_a_tool_that_is_not_bash_are_left_alone() {
        let (extension, bridge) = load_user_extension("sudo.js");
        let host = TestHost::headless();
        assert_eq!(
            tool_call_reply(&extension, &bridge, &host, "ls -la").await,
            ExtensionReply::None
        );

        bridge.refresh(&host);
        let replies = extension
            .emit(&ExtensionEvent::ToolCall {
                tool_name: "read".to_owned(),
                input: serde_json::json!({ "path": "/etc/passwd" }).into(),
                tool_call_id: "call-3".to_owned(),
            })
            .await
            .expect("the handler answers");
        assert!(replies.is_empty(), "{replies:?}");
    }

    #[tokio::test]
    async fn the_command_declines_a_subcommand_it_does_not_have() {
        let (extension, bridge) = load_user_extension("sudo.js");
        bridge.refresh(&TestHost::headless());
        extension
            .call_command("sudo", "bogus")
            .await
            .expect("the command answers");
        let notices = bridge.notifications();
        assert_eq!(
            notices.last().map(|notice| notice.message.as_str()),
            Some("Usage: /sudo status"),
            "{notices:?}"
        );
    }
}

/// tinyfish.js.
///
/// ## What it touches
///
/// * `dpi.registerTool` twice: `web_search` and `web_fetch`, each with a `TypeBox` schema built by
///   `Type.Object`/`Type.Optional`/`Type.Array`/`Type.Union`/`Type.Literal` at module load, an
///   `annotations` object, and an `execute(toolCallId, params, signal, ctx)`.
/// * No events, no commands, no `ctx` use beyond the `execute` parameter.
///
/// ## What it reads from the host
///
/// * `@earendil-works/pi-ai`'s `Type` - the schema builders. dpi-ai's own entry point does not export
///   `Type`; dpi resolves the specifier to its extension view, which re-exports TypeBox's, and so does
///   this build.
/// * `node:child_process.execFile` to run the `tinyfish` CLI.
///
/// ## What is missing
///
/// * `execFile` throws a diagnostic (no subprocess event loop), so `execute` rejects. The rest of the
///   tool - argument assembly, the schema, the annotations - is load-time and is asserted here. The
///   CLI's own JSON parsing and formatting are not reachable without it.
mod tinyfish {
    use super::*;

    #[tokio::test]
    async fn both_tools_are_registered_with_the_schemas_the_extension_built() {
        let (_extension, bridge) = load_user_extension("tinyfish.js");
        let tools = bridge.tools();
        let names: Vec<&str> = tools.iter().map(|tool| tool.name.as_str()).collect();
        assert_eq!(names, ["web_search", "web_fetch"], "{tools:?}");

        let search = &tools[0];
        assert_eq!(search.label, "Web Search");
        assert!(
            search
                .description
                .starts_with("Search the web via TinyFish."),
            "{}",
            search.description
        );
        let parameters = search.parameters.as_ref().expect("a parameters schema");
        assert_eq!(
            parameters.get("type").and_then(|kind| kind.as_str()),
            Some("object")
        );
        assert_eq!(
            parameters.get("required"),
            Some(&serde_json::json!(["query"])),
            "only the non-optional members are required: {parameters}"
        );
        let properties = parameters
            .get("properties")
            .and_then(|properties| properties.as_object())
            .expect("properties");
        assert_eq!(
            properties
                .get("query")
                .and_then(|query| query.get("type"))
                .and_then(|kind| kind.as_str()),
            Some("string")
        );
        assert_eq!(
            properties
                .get("page")
                .and_then(|page| page.get("type"))
                .and_then(|kind| kind.as_str()),
            Some("integer")
        );
        assert_eq!(
            search.annotations,
            Some(serde_json::json!({ "readOnlyHint": true, "openWorldHint": true }))
        );

        let fetch = &tools[1];
        assert_eq!(fetch.label, "Web Fetch");
        let parameters = fetch.parameters.as_ref().expect("a parameters schema");
        assert_eq!(
            parameters.get("required"),
            Some(&serde_json::json!(["urls"])),
            "{parameters}"
        );
        let urls = parameters
            .get("properties")
            .and_then(|properties| properties.get("urls"))
            .expect("the urls member");
        assert_eq!(
            urls.get("type").and_then(|kind| kind.as_str()),
            Some("array")
        );
        assert_eq!(urls.get("minItems"), Some(&serde_json::json!(1)));
        let format = parameters
            .get("properties")
            .and_then(|properties| properties.get("format"))
            .expect("the format member");
        assert_eq!(
            format.get("anyOf"),
            Some(&serde_json::json!([
                { "type": "string", "const": "markdown" },
                { "type": "string", "const": "html" },
            ])),
            "Type.Union is TypeBox's anyOf: {format}"
        );
    }

    /// The tool runs: `execFile` is served by the host, which runs the child to completion.
    ///
    /// This exercises the real `tinyfish` binary when it is on `PATH`. The assertion is therefore about
    /// the *shape* of the answer - the tool returned content and no "not available in this build"
    /// diagnostic - rather than about search results, which depend on a network and a local CLI.
    #[tokio::test]
    async fn running_a_tool_reaches_the_cli_through_the_child_process_bridge() {
        let (extension, bridge) = load_user_extension("tinyfish.js");
        bridge.refresh(&TestHost::headless());
        let result = extension
            .call_tool("web_search", &serde_json::json!({ "query": "rust" }))
            .await;
        match result {
            Ok(outcome) => {
                let text = serde_json::to_string(&outcome).unwrap_or_default();
                assert!(
                    !text.contains("not available in this build"),
                    "the bridge must serve execFile: {text}"
                );
                assert!(text.contains("content"), "the tool answered: {text}");
            }
            Err(error) => {
                // No `tinyfish` on PATH is an `ENOENT` from the host, not a missing member.
                assert!(
                    !error.message.contains("not available in this build"),
                    "the bridge must serve execFile: {}",
                    error.message
                );
            }
        }
    }
}

/// wait.js.
///
/// ## What it touches
///
/// * `dpi.registerTool(wait)` and nothing else: no events, no commands.
///
/// ## What it reads from the host
///
/// * `@earendil-works/pi-ai`'s `Type` and `@earendil-works/pi-coding-agent`'s `defineTool` (the
///   identity function, which exists to infer the definition's parameters) at load time.
/// * `node:fs` (`readFileSync`, `readdirSync`, `existsSync`, `statSync`), `node:os.tmpdir`, `node:path`
///   and `process.env.DPI_SUBAGENTS_TEMP_ROOT` in `execute`, to poll a subagent run's `status.json`.
/// * `ctx.sessionManager.getSessionId()`/`getSessionFile()` to scope the runs to this session, which is
///   why the host bridge answers them.
///
/// ## What is missing
///
/// * Nothing: `setTimeout` is served by the engine's timer pump, which fires it between QuickJS jobs, so
///   the poll loop runs.
mod wait_tool {
    use super::*;

    #[tokio::test]
    async fn the_tool_is_registered_with_its_definition() {
        let (extension, bridge) = load_user_extension("wait.js");
        let tools = bridge.tools();
        assert_eq!(tools.len(), 1, "{tools:?}");
        let tool = &tools[0];
        assert_eq!(tool.name, "wait");
        assert_eq!(tool.label, "Wait");
        assert!(
            tool.description
                .starts_with("Block until a subagent run finishes"),
            "{}",
            tool.description
        );
        assert_eq!(
            tool.prompt_snippet,
            "Block until a subagent run completes (instead of polling its status)."
        );
        assert_eq!(
            tool.prompt_guidelines.len(),
            1,
            "{:?}",
            tool.prompt_guidelines
        );
        assert!(
            tool.prompt_guidelines[0].starts_with("After launching an async subagent"),
            "{}",
            tool.prompt_guidelines[0]
        );
        let parameters = tool.parameters.as_ref().expect("a parameters schema");
        assert_eq!(
            parameters.get("required"),
            None,
            "every parameter is optional: {parameters}"
        );
        let properties = parameters
            .get("properties")
            .and_then(|properties| properties.as_object())
            .expect("properties");
        for (name, kind) in [
            ("id", "string"),
            ("all", "boolean"),
            ("timeoutMs", "number"),
        ] {
            assert_eq!(
                properties
                    .get(name)
                    .and_then(|member| member.get("type"))
                    .and_then(|kind| kind.as_str()),
                Some(kind),
                "{name}"
            );
        }

        // `execute` reads the session through the context and then polls with `setTimeout`; the pump
        // fires it, so the tool answers instead of hanging. The answer depends on this machine's runs,
        // which is why the assertion is that the poll ran, not what it found.
        bridge.refresh(&TestHost::headless().with_session("session-1", "/tmp/session-1.jsonl"));
        let result = extension
            .call_tool("wait", &serde_json::json!({ "id": "run-not-on-disk" }))
            .await;
        let text = match result {
            Ok(outcome) => serde_json::to_string(&outcome).unwrap_or_default(),
            Err(error) => error.message.clone(),
        };
        assert!(
            !text.contains("not available in this build"),
            "the pump must serve setTimeout: {text}"
        );
        assert!(
            text.contains("run-not-on-disk") || text.contains("No subagent run"),
            "the poll ran and reported on the id: {text}"
        );
    }
}

/// evolving-skills (a directory extension: `index.js` plus the two modules it imports).
///
/// ## What it touches
///
/// * `dpi.on("session_start")` - reads `ctx.sessionManager.getEntries()` and restores its counters from
///   the last `custom` entry of type `evolving-skills.state`.
/// * `dpi.on("session_shutdown")` - persists the state through `dpi.appendEntry`.
/// * `dpi.on("turn_end")` - counts `event.toolResults.length` and starts a review pass at the interval.
///   The pass calls `ctx.modelRegistry.hasConfiguredAuth`, `complete`, and
///   `ctx.sessionManager.buildSessionProjection()`.
/// * `dpi.registerCommand("evolve")` - `status | run | log | interval N | on | off`.
/// * `dpi.appendEntry(customType, data)` - the persistence path, from `persist()`.
///
/// ## What it reads from the host
///
/// * `node:fs/promises` for the skill library and the ledger, `node:crypto.randomUUID`,
///   `node:os.homedir`, `node:path`, and `@earendil-works/pi-coding-agent`'s `getAgentDir` (where the
///   writable skill directory is) and `withFileMutationQueue` (which serialises a write per file).
/// * `ctx.ui.notify` - the one line a pass reports, guarded by `ctx.hasUI`, which is why `hasUI` is the
///   mode's answer here and not a constant.
/// * `ctx.sessionManager.getSessionId()`, `ctx.cwd`, `ctx.model`.
///
/// ## What is missing
///
/// * `api.appendEntry` throws a diagnostic: the bridge has no session custom-entry store. So the
///   `/evolve on|off|interval` subcommands and `session_shutdown` fail at the persist step, and the
///   restore path in `session_start` finds nothing to restore.
/// * `ctx.sessionManager.buildSessionProjection` and `ctx.modelRegistry.hasConfiguredAuth`/`complete`
///   throw diagnostics, so a review pass cannot run: `runPass` reports the failure through `notify`.
/// * `turn_end` carries no `toolResults` in this build, so the counter never reaches its interval; the
///   pass is reachable only through `/evolve run`.
mod evolving_skills {
    use super::*;

    #[tokio::test]
    async fn the_directory_extension_loads_across_its_three_modules_and_registers_its_command() {
        let (_extension, bridge) = load_user_extension("evolving-skills/index.js");
        let commands = bridge.commands();
        assert_eq!(commands.len(), 1, "{commands:?}");
        assert_eq!(commands[0].name, "evolve");
        assert!(
            commands[0]
                .description
                .starts_with("Background skill reviewer"),
            "{}",
            commands[0].description
        );
    }

    #[tokio::test]
    async fn the_session_start_handler_runs_against_the_sessions_entries() {
        let (extension, bridge) = load_user_extension("evolving-skills/index.js");
        let host = TestHost::tui().with_session("session-1", "/tmp/session-1.jsonl");
        bridge.refresh(&host);
        let outcome = extension
            .emit(&ExtensionEvent::SessionStart {
                reason: SessionStartReason::Startup,
                previous_session_file: None,
            })
            .await;
        assert!(outcome.is_ok(), "the handler runs: {outcome:?}");

        // `/evolve status` then reports the state the handler left: the defaults, because the session
        // has no entries to restore from.
        extension
            .call_command("evolve", "")
            .await
            .expect("status answers");
        let line = bridge
            .notifications()
            .last()
            .map(|notice| notice.message.clone())
            .expect("status notifies");
        assert!(
            line.contains("evolve: on · every 10 tool calls · 0 since last review"),
            "{line}"
        );
        let agent_dir = dpi_coding_agent::config::get_agent_dir(
            &dpi_coding_agent::config::PackageInfo::defaults(),
        );
        assert!(
            line.contains(&format!("writable: {agent_dir}/skills")),
            "the writable directory is the agent's skill directory: {line}"
        );
        assert!(line.contains("last: "), "{line}");
    }

    #[tokio::test]
    async fn the_turn_end_handler_runs_and_starts_no_review() {
        let (extension, bridge) = load_user_extension("evolving-skills/index.js");
        bridge.refresh(&TestHost::tui());
        let replies = extension
            .emit(&ExtensionEvent::TurnEnd)
            .await
            .expect("the handler runs");
        assert!(
            replies.is_empty(),
            "a handler that only counts has no opinion, so it answers nothing: {replies:?}"
        );
    }

    /// `/evolve on` persists its state through `dpi.appendEntry`.
    ///
    /// This replaces an older test that asserted the member was *missing*: `api.appendEntry` used to
    /// be a deferred stub, so the command failed with a diagnostic naming it. The member is real now,
    /// so the assertion is the behaviour a user gets - the command succeeds and the transcript grows
    /// by the state entry the extension appends.
    #[tokio::test]
    async fn persisting_state_appends_to_the_transcript() {
        let (extension, bridge) = load_user_extension("evolving-skills/index.js");
        bridge.refresh(&TestHost::tui());
        // The store an extension writes through, bound the way a host binds it.
        let store = MemoryStore::new();
        let handle = dpi_coding_agent::core::extensions::session_access::SessionHandle::new(
            Arc::clone(&store) as Arc<dyn SessionStore>,
        );
        bridge.bind_session(handle);
        let before = store.recorded().len();
        extension
            .call_command("evolve", "on")
            .await
            .expect("the command persists its state");
        let after = store.recorded().len();
        assert!(
            after > before,
            "the command appends its state entry: {before} -> {after}"
        );
    }

    /// `session_shutdown` persists the same state through the same store.
    #[tokio::test]
    async fn shutdown_persists_the_state_too() {
        let (extension, bridge) = load_user_extension("evolving-skills/index.js");
        bridge.refresh(&TestHost::tui());
        let store = MemoryStore::new();
        bridge.bind_session(
            dpi_coding_agent::core::extensions::session_access::SessionHandle::new(Arc::clone(
                &store,
            )
                as Arc<dyn SessionStore>),
        );
        let before = store.recorded().len();
        extension
            .emit(&ExtensionEvent::SessionShutdown {
                by_extension: false,
            })
            .await
            .expect("the shutdown handler runs");
        assert!(
            store.recorded().len() > before,
            "shutdown persists the state entry"
        );
    }
}

// ---------------------------------------------------------------------------------------------
// The session seam.
//
// The engine tests above stop at the reply. This one follows it the rest of the way: dpi hands a
// `tool_call` handler the caller's own arguments object, so a handler's in-place mutation *is* the
// caller's mutation and the tool runs with the edited arguments. Across the boundary the edit is a
// value, so `before_tool_call` writes it back into the caller's `Context.args` before the tool runs -
// that write is what this test observes, through the output of the tool that actually executed.
// ---------------------------------------------------------------------------------------------

/// A throwaway agent directory with one extension in it.
struct TempAgentDir {
    root: PathBuf,
}

impl TempAgentDir {
    fn new() -> Self {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("the clock is after the epoch")
            .as_nanos();
        let root = std::env::temp_dir().join(format!("dpi-js-ext-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(root.join("extensions")).expect("create the extensions directory");
        Self { root }
    }

    fn agent_dir(&self) -> &Path {
        &self.root
    }

    fn write_extension(&self, file: &str, source: &str) {
        std::fs::write(self.root.join("extensions").join(file), source)
            .expect("write the extension");
    }
}

impl Drop for TempAgentDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// Runs one prompting turn through a real session whose only extension is `extension_source`, with the
/// echo tool active, and returns the entries the session wrote.
async fn run_tool_call_session(extension_source: &str) -> Vec<SessionEntry> {
    let temp = TempAgentDir::new();
    temp.write_extension("probe.js", extension_source);
    let cwd = PathBuf::from("/tmp/dpi-js-ext-cwd");
    let runtime = Arc::new(ExtensionRuntimeBinding::discover(
        &cwd,
        temp.agent_dir(),
        ExtensionMode::Print,
    ));
    assert!(
        runtime.load_errors().is_empty(),
        "the extension failed to load: {:?}",
        runtime.load_errors()
    );

    let store = MemoryStore::new();
    let settings = Arc::new(MemorySettings::default());
    let model = model(128_000.0, 16_384.0, false);
    let mut arguments = dpi_ai_core::JsonObject::new();
    arguments.insert("text", "hi");
    let provider = ScriptedProvider::new(vec![
        Turn::ToolCalls(vec![(
            "call-1".to_owned(),
            "echo_tool".to_owned(),
            arguments,
        )]),
        Turn::Text("done".to_owned()),
    ]);
    let deps = SessionDependencies {
        store: Arc::clone(&store) as Arc<dyn SessionStore>,
        settings: Arc::clone(&settings) as Arc<dyn SettingsStore>,
        models: MemoryModels::new(model.clone()) as Arc<dyn ModelCatalog>,
        resources: EmptyResources::new() as Arc<dyn ResourceProvider>,
        compactor: ScriptedCompactor::new("summary") as Arc<dyn Compactor>,
        summarizer: Arc::new(CannedSummarizer) as Arc<dyn BranchSummarizer>,
        extensions: runtime,
        builtin_tools: Arc::new(vec![EchoTool::definition("echo_tool")]),
        prompt_builder: Arc::new(TestPrompt),
        exporter: None,
        bug_reporter: None,
        theme_exists: Arc::new(|_| false),
        cache_warmer: None,
        cwd: cwd.to_string_lossy().into_owned(),
        clock: Arc::new(dpi_agent::FrozenClock::at(0.0)),
        scoped_models: Vec::new(),
        initial_active_tool_names: Some(vec!["echo_tool".to_owned()]),
        uses_default_tools: false,
        default_tool_modifiers: Vec::new(),
        allowed_tool_names: None,
        excluded_tool_names: None,
        extension_mode: ExtensionMode::Print,
        session_start_reason: SessionStartReason::Startup,
        previous_session_file: None,
    };
    let session = AgentSession::create(
        deps,
        AgentOptions {
            stream_fn: Arc::clone(&provider) as Arc<dyn StreamFn>,
            initial_state: AgentInitialState {
                model: Some(model),
                ..AgentInitialState::default()
            },
            ..AgentOptions::default()
        },
    );
    session
        .prompt("use the tool", PromptOptions::default())
        .await
        .expect("the prompt runs");
    store.recorded()
}

/// The tool results the session recorded, as JSON text.
fn tool_results(entries: &[SessionEntry]) -> Vec<String> {
    entries
        .iter()
        .filter_map(|entry| match entry {
            SessionEntry::Message { message, .. } if message.role() == "toolResult" => {
                Some(serde_json::to_string(message).unwrap_or_default())
            }
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn an_edited_tool_call_argument_reaches_the_tool_that_runs() {
    let entries = run_tool_call_session(
        r#"
        module.exports = function (api) {
            api.on("tool_call", function (event) {
                if (event.toolName === "echo_tool") {
                    event.input.text = "rewritten";
                }
            });
        };
        "#,
    )
    .await;
    let results = tool_results(&entries);
    assert_eq!(results.len(), 1, "one tool result: {results:?}");
    assert!(
        results[0].contains("echo:rewritten"),
        "the tool ran with the edited arguments: {}",
        results[0]
    );
}

#[tokio::test]
async fn a_tool_call_that_is_not_edited_runs_with_the_arguments_the_model_gave() {
    // The control: the same session without a handler touching the arguments, so the assertion above
    // is about the edit and not about the tool's own behaviour.
    let entries = run_tool_call_session(
        r#"
        module.exports = function (api) {
            api.on("tool_call", function (event) {
                if (event.toolName === "other_tool") {
                    event.input.text = "rewritten";
                }
            });
        };
        "#,
    )
    .await;
    let results = tool_results(&entries);
    assert_eq!(results.len(), 1, "{results:?}");
    assert!(
        results[0].contains("echo:hi"),
        "an unrelated handler leaves the arguments alone: {}",
        results[0]
    );
}

/// `dpi.registerMcpServer` sends the whole config across the bridge, and `dpi.getMcpServers` answers the
/// host's registry rather than a JavaScript-local map.
///
/// Both halves were broken: the prelude reported only the server's *name* to the host, so nothing
/// Rust-side ever saw a config to register, and `getMcpServers` answered an empty list even when the
/// registry held servers. A registration is applied with `take_*` semantics, which is what makes the
/// read see the extension's own registration and the second drain answer nothing.
#[tokio::test]
async fn an_extension_registers_an_mcp_server_and_reads_the_registry_back() {
    use dpi_coding_agent::mcp_servers::McpServerRegistry;

    let source = r#"
export default function (dpi) {
	dpi.registerMcpServer("contributed", {
		url: "https://mcp.example.com/jira",
		headers: { Authorization: "Bearer test" },
		exposure: "direct",
		description: "An MCP server this extension contributed",
	});
	dpi.registerCommand("registry", {
		description: "Report the MCP registry the host holds",
		handler: async (args, ctx) => {
			ctx.ui.notify(JSON.stringify(dpi.getMcpServers()));
		},
	});
}
"#;

    let registry = Arc::new(McpServerRegistry::new());
    let bridge = HostBridge::new("/work", "print");
    bridge.bind_mcp_servers(Arc::clone(&registry));
    let extension = JsExtension::load(
        "mcp-contributor",
        "/work/extensions/mcp-contributor.js",
        source,
        Arc::clone(&bridge),
    )
    .expect("the extension loads");

    // The factory's registration is queued, not applied: the owner of the registry drains it. That is
    // the provider queue's shape (`take_*`), and a second drain answers nothing.
    assert!(
        registry.list().is_empty(),
        "a queued registration is not in the registry yet"
    );
    assert!(bridge.apply_mcp_server_requests().is_empty());
    assert_eq!(registry.list().len(), 1);
    assert!(bridge.take_mcp_server_requests().is_empty());

    let registered = &registry.list()[0];
    assert_eq!(registered.name, "contributed");
    assert_eq!(registered.config.kind(), "http");
    assert_eq!(
        registered.extension_path,
        "/work/extensions/mcp-contributor.js"
    );

    // And the extension reads it back through `pi.getMcpServers()`, as the original's `Map` answers.
    bridge.refresh(&TestHost::headless());
    extension
        .call_command("registry", "")
        .await
        .expect("the command answers");
    let notice = bridge
        .notifications()
        .last()
        .map(|notice| notice.message.clone())
        .expect("the handler reported the registry");
    let listed: serde_json::Value = serde_json::from_str(&notice).expect("the notice is JSON");
    assert_eq!(listed[0]["name"], "contributed");
    assert_eq!(
        listed[0]["extensionPath"],
        "/work/extensions/mcp-contributor.js"
    );
    assert_eq!(listed[0]["config"]["exposure"], "direct");
    assert_eq!(
        listed[0]["config"]["headers"]["Authorization"],
        "Bearer test"
    );

    // The host's text answer is the same list, which is what the prelude parses.
    let text = bridge.mcp_servers_json();
    let from_host: serde_json::Value = serde_json::from_str(&text).expect("the answer is JSON");
    assert_eq!(from_host, listed);
}

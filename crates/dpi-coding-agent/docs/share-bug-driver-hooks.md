# Mounting `/share` and `/bug` in the interactive renderer

The two flows are complete and tested; the driver in `modes/interactive/tui_renderer.rs` does not call them
yet, so both still answer with a "not wired" status line. This page is the patch that finishes them.

## What exists

- `modes/interactive/session_share.rs`
  - `share_session(&mut SessionShareContext, now_ms)`: the original's `shareSession` - JSONL export with the
    trailing `dpi.share` entry, Radius when a token and an uploader are given, the `gh auth status` refusal,
    the HTML document, `gh gist create`, and the `Share URL: ...\nGist: ...` line.
  - `export_session_html(manager, state, path, theme)`: the original's `session.exportToHtml(path)` over
    `core::export_html`, writing to the path `/share` needs. This is the host hook's implementation.
  - `FlowUi`: the editor/transcript side of a modal flow (show/restore/status/error).
  - `GhCommands` + `SystemGh`: the two `gh` calls, so the refusal paths are testable.
- `modes/interactive/bug_report.rs`
  - `BugReportRun`: the original's four prompts and the upload-failure fallback as a state machine
    (`prompt`, `answer`, `apply_summary`), with the archive, the transcript record and every line.
  - `collect_bug_report_metadata`, `collect_bug_report_diagnostics`: the collectors
    `core/bug_report.rs`'s module doc names as unported.
  - `BugReportSession`: the report's inputs, built from the session the host already has.
  - `run_bug_report` / `resume_summary`: mount the dialogs and resume after the model's summary.
  - `BugReportHost: FlowUi` with the one background step (`summarize`).
- `tests/coding_agent_interactive_commands.rs`: the URL and refusal lines, the archive's files, the
  metadata's sections, the offline refusal, the upload fallback and cancel.

## Gaps the driver cannot close

- **Radius upload.** `POST {gateway}/v1/artifacts` (`session-share.ts:tryShareViaRadius`) is not ported, and
  the credential read is async (`ModelRuntime::get_auth`) while the UI thread is synchronous. Until a
  host supplies `radius_token` and `upload_radius`, a `radius` destination answers
  `RADIUS_NOT_CONFIGURED` and `auto` falls through to the gist - which is the original's behaviour when no
  credential is configured.
- **Bug-report upload.** `core/bug-report-upload.ts` is not ported. `BugReportRun::new(..., upload: None,
  ...)` reports `UPLOAD_UNAVAILABLE` and the original's "Upload failed" dialog offers the zip.
- **`/share` has no clipboard copy in the original.** `handleShareCommand` calls `shareSession` only; the
  URL is shown as an OSC 8 link, not copied.
- **The export seam.** `SessionExporter::to_html` takes no output path and `cli/session_builder.rs` installs
  no exporter, so `AgentSession::export_to_html` cannot be used for `/share` (and `/export` currently
  reports the same gap: `docs/REMAINING.md` 4.3). `session_share::export_session_html` is the path-taking
  replacement.

## The patch

### 1. `State`: one field

```rust
struct State {
    // ...
    /// The `/bug` flow waiting on a dialog or on the session's summary.
    bug_run: Option<Rc<RefCell<crate::modes::interactive::bug_report::BugReportRun>>>,
}
```

and in the `State { .. }` literal in `run_with`: `bug_run: None,`.

### 2. `Update` and `Command`: the summary's two directions

```rust
enum Update {
    // ...
    /// The bug report's summary came back from the model.
    BugSummary(Result<String, String>),
}

enum Command {
    // ...
    /// `/bug` asked the session for its summary; only the agent thread can await it.
    BugSummary(Option<String>),
}
```

`Update::BugSummary` is handled in `drain`:

```rust
Update::BugSummary(result) => {
    let run = self.bug_run.take();
    if let Some(run) = run {
        let host = Rc::new(RefCell::new(FlowHost {
            state: /* the State's own Rc, see below */,
            tui: Rc::clone(&self.tui),
            commands: self.command_commands.clone(),
        })) as Rc<RefCell<dyn BugReportHost>>;
        crate::modes::interactive::bug_report::resume_summary(run, host, result);
    }
    changed = true;
}
```

`drain` runs on `&mut self`, which is a borrowed `RefMut<State>`, so the host needs the `Rc<RefCell<State>>`
rather than `self`. The simplest form is a `State::shared: Rc<RefCell<State>>`-style handle, or (cleaner)
carry the handle in the `Update`'s handler instead: make `drain` take `&Rc<RefCell<State>>` and change
`drain(&mut self, updates)` to a free function `drain(state: &Rc<RefCell<State>>, updates)`. The second is
two lines at the one call site.

### 3. The host: one struct, two impls

```rust
/// `/share` and `/bug` on the UI thread: the flow's overlay takes the editor's place.
struct FlowHost {
    state: Rc<RefCell<State>>,
    tui: Rc<RefCell<TuiMainScreen>>,
    commands: tokio::sync::mpsc::UnboundedSender<Command>,
}

impl crate::modes::interactive::session_share::FlowUi for FlowHost {
    fn show(&mut self, component: SharedComponent) {
        {
            let mut state = self.state.borrow_mut();
            state.selector = Some(Rc::clone(&component));
            state.redraw();
        }
        self.tui.borrow().set_focus(Some(component));
    }

    fn restore_editor(&mut self) {
        {
            let mut state = self.state.borrow_mut();
            state.selector = None;
            state.redraw();
        }
        let editor = Rc::clone(&self.state.borrow().editor) as SharedComponent;
        self.tui.borrow().set_focus(Some(editor));
    }

    fn status(&mut self, message: &str) {
        let mut state = self.state.borrow_mut();
        state.viewport.push_info(message.to_owned());
        state.redraw();
    }

    fn error(&mut self, message: &str) {
        let mut state = self.state.borrow_mut();
        state.viewport.push_info(format!("Error: {message}"));
        state.redraw();
    }
}

impl crate::modes::interactive::bug_report::BugReportHost for FlowHost {
    fn summarize(&mut self, hint: Option<String>) {
        let _ = self.commands.send(Command::BugSummary(hint));
    }
}
```

### 4. `/share` at its `pending_share` site

```rust
if state.borrow_mut().pending_share {
    state.borrow_mut().pending_share = false;
    run_share(&state, &tui, app_store.as_ref(), app_settings.as_deref());
    changed = true;
}
```

```rust
/// Runs `/share` on the UI thread.
fn run_share(
    state: &Rc<RefCell<State>>,
    tui: &Rc<RefCell<TuiMainScreen>>,
    store: Option<&Arc<AppStore>>,
    settings: Option<&AppSettings>,
) {
    let Some(manager) = store.map(|store| Arc::clone(&store.0)) else {
        state.borrow_mut().status = Some("Sharing needs the session's store".to_owned());
        state.borrow().redraw();
        return;
    };
    let session = state.borrow().completion_session.clone();
    let destination = settings
        .map(|settings| {
            AppSettings::manager(&settings.cwd, &settings.agent_dir, settings.trusted)
        })
        .and_then(|manager| manager.string_at("sessionShareDestination"))
        .and_then(|value| {

            crate::modes::interactive::components::settings_selector::SessionShareDestination::parse(
                &value,
            )
        })
        .unwrap_or_default();
    let tools: Vec<ShareToolSchema> = session
        .callable_tools()
        .iter()
        .map(|tool| ShareToolSchema {
            name: tool.name().to_owned(),
            description: tool.description().to_owned(),
            parameters: JsonValue::Object(tool.parameters().clone()),
        })
        .collect();
    let mut host = FlowHost {
        state: Rc::clone(state),
        tui: Rc::clone(tui),
        commands: /* the loop's sender */,
    };
    let mut exporter = |path: &std::path::Path, theme: Option<&str>| {
        crate::modes::interactive::session_share::export_session_html(
            &manager,
            Some(&session.agent().state()),
            path,
            theme,
        )
    };
    let mut gh = crate::modes::interactive::session_share::SystemGh;
    let cwd = manager.cwd();
    let mut context = crate::modes::interactive::session_share::SessionShareContext {
        session_manager: &manager,
        system_prompt: &session.system_prompt(),
        tools: &tools,
        destination,
        cwd: &cwd,
        // No credential read or artifact upload is ported; see "Gaps" above.
        radius_token: None,
        ui: &mut host,
        gh: &mut gh,
        upload_radius: None,
        export_html: Some(&mut exporter),
    };
    crate::modes::interactive::session_share::share_session(&mut context, now_ms as f64);
}
```

`FlowHost` needs the loop's `commands` sender; pass it in (`commands` is in scope where the loop runs).

### 5. `/bug` at its `pending_bug` site

```rust
if let Some(hint) = state.borrow_mut().pending_bug.take() {
    start_bug(&state, &tui, &commands, app_store.as_ref(), app_settings.as_deref(), hint);
    changed = true;
}
```

```rust
/// Starts `/bug` on the UI thread: one `BugReportRun`, then the flow's own dialogs.
fn start_bug(
    state: &Rc<RefCell<State>>,
    tui: &Rc<RefCell<TuiMainScreen>>,
    commands: &tokio::sync::mpsc::UnboundedSender<Command>,
    store: Option<&Arc<AppStore>>,
    settings: Option<&AppSettings>,
    hint: Option<String>,
) {
    let Some(manager) = store.map(|store| Arc::clone(&store.0)) else {
        state.borrow_mut().status = Some("Bug reporting needs the session's store".to_owned());
        state.borrow().redraw();
        return;
    };
    let session = state.borrow().completion_session.clone();
    let mut report = crate::modes::interactive::bug_report::BugReportSession::new(manager);
    report.system_prompt = session.system_prompt();
    report.tools = /* the same tool list as run_share */;
    report.message_count = session.messages().len();
    report.model = session.model();
    report.thinking_level = session.thinking_level();
    report.provider = report
        .model
        .as_ref()
        .zip(model_runtime.as_deref())
        .and_then(|(model, runtime)| {
            crate::modes::interactive::bug_report::provider_description(runtime, model)
        });
    if let Some(settings) = settings {
        let manager = AppSettings::manager(&settings.cwd, &settings.agent_dir, settings.trusted);
        report.global_settings = JsonValue::from(manager.global_settings().clone());
        report.project_settings = JsonValue::from(manager.project_settings().clone());
    }
    report.extensions = /* from AppResources: path / source / scope / origin / hidden */;
    report.extension_errors = /* from the resource loader's diagnostics */;
    let bindings = Rc::new(RefCell::new(KeybindingsManager::create(
        platform,
        &env,
        &agent_dir,
    )));
    let external_editor = settings.and_then(|settings| {
        AppSettings::manager(&settings.cwd, &settings.agent_dir, settings.trusted)
            .string_at("externalEditor")
    });
    let run = Rc::new(RefCell::new(
        crate::modes::interactive::bug_report::BugReportRun::new(
            report,
            hint.as_deref(),
            bindings,
            external_editor.as_deref(),
            None, // uploadBugReport is not ported
            now_ms as f64,
        ),
    ));
    state.borrow_mut().bug_run = Some(Rc::clone(&run));
    let host = Rc::new(RefCell::new(FlowHost {
        state: Rc::clone(state),
        tui: Rc::clone(tui),
        commands: commands.clone(),
    })) as Rc<RefCell<dyn crate::modes::interactive::bug_report::BugReportHost>>;
    crate::modes::interactive::bug_report::run_bug_report(run, host);
}
```

`report.extensions` and `report.extension_errors` come from the loaded resources the renderer already holds
(`AppResources::extension_paths` and the loader's diagnostics); the report's `source`, `scope` and `origin`
are the fields `ExtensionDescription` names.

### 6. The agent thread's half of the summary

```rust
Command::BugSummary(hint) => {
    let session = agent.clone();
    let updates = error_sender.clone();
    let signal = dpi_ai_core::CancelToken::new();
    tokio::spawn(async move {
        let result = session
            .summarize_for_bug_report(hint.as_deref(), &signal)
            .await
            .map_err(|error| error.to_string());
        let _ = updates.send(Update::BugSummary(result));
    });
}
```

`error_sender` is the loop's `Update` sender under the name the login arm already uses.

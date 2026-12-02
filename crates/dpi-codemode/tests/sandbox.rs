// Behaviour tests for the sandbox: the shapes a caller depends on that the oracle's recorded results
// do not spell out.
//
// The oracle (`codemode_oracle.rs`) owns every exact string the original produced - values, output,
// stacks, limit messages. These tests own the *properties*: that a fresh VM per execution means no
// state leaks, that a tool runs while the interpreter is parked, that a stop is observed, and the
// caller-facing API contracts (duplicate names, invalid globals, unregistered tools).

use std::collections::BTreeMap;
use std::time::Duration;

use dpi_codemode::{
    CallStatus, Canceller, ContentItem, ErrorKind, ExecuteOptions, Sandbox, ToolError, tool,
};
use serde_json::{Value, json};

fn echo() -> dpi_codemode::FnTool {
    tool("echo", |args, _| async move { Ok(args) }).description("Return the argument")
}

fn add() -> dpi_codemode::FnTool {
    tool("add", |args, _| async move {
        let args = args.unwrap_or(Value::Null);
        let a = args["a"].as_f64().unwrap_or_default();
        let b = args["b"].as_f64().unwrap_or_default();
        Ok(Some(json!(a + b)))
    })
}

#[tokio::test]
async fn a_script_returns_its_value() {
    let result = Sandbox::new()
        .execute(
            "return { a: 1, b: [true, null] }",
            ExecuteOptions::default(),
        )
        .await
        .expect("run");
    assert_eq!(result.value(), Some(&json!({"a": 1, "b": [true, null]})));
    assert!(result.output().is_empty());
    assert!(result.calls().is_empty());
}

#[tokio::test]
async fn a_script_calls_a_host_function_and_gets_its_value_back() {
    let mut sandbox = Sandbox::new();
    sandbox.register_tool(add()).expect("unique");
    let result = sandbox
        .execute(
            "return await tools.add({ a: 2, b: 3 })",
            ExecuteOptions::default(),
        )
        .await
        .expect("run");
    assert_eq!(result.value(), Some(&json!(5)));
    assert_eq!(result.calls().len(), 1);
    assert_eq!(result.calls()[0].name, "add");
    assert_eq!(result.calls()[0].status, CallStatus::Ok);
    assert!(result.calls()[0].duration_ms >= 0.0);
}

#[tokio::test]
async fn an_async_host_function_suspends_the_script_until_it_resolves() {
    // The tool completes only when its own sleep ends, so the value can only arrive if the
    // interpreter parked, the host ran the tool, and the result was delivered back.
    let mut sandbox = Sandbox::new();
    sandbox
        .register_tool(tool("slow", |_, _| async {
            tokio::time::sleep(Duration::from_millis(20)).await;
            Ok(Some(json!("slow value")))
        }))
        .expect("unique");
    let result = sandbox
        .execute(
            "const value = await tools.slow(); return value",
            ExecuteOptions::default(),
        )
        .await
        .expect("run");
    assert_eq!(result.value(), Some(&json!("slow value")));
}

#[tokio::test]
async fn parallel_calls_overlap() {
    let mut sandbox = Sandbox::new();
    sandbox
        .register_tool(tool("pause", |_, _| async {
            tokio::time::sleep(Duration::from_millis(60)).await;
            Ok(Some(json!(1)))
        }))
        .expect("unique");
    let started = std::time::Instant::now();
    let result = sandbox
        .execute(
            "return await Promise.all([tools.pause(), tools.pause(), tools.pause()])",
            ExecuteOptions::default(),
        )
        .await
        .expect("run");
    assert_eq!(result.value(), Some(&json!([1, 1, 1])));
    assert!(
        started.elapsed() < Duration::from_millis(150),
        "three 60 ms calls in parallel took {:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn a_throw_reports_the_script_shape_a_model_reads() {
    let result = Sandbox::new()
        .execute(
            "function inner() {\n\tthrow new TypeError('boom')\n}\ninner()",
            ExecuteOptions::default(),
        )
        .await
        .expect("run");
    let error = result.error().expect("an error");
    assert_eq!(error.kind, ErrorKind::Script);
    assert_eq!(error.name.as_deref(), Some("TypeError"));
    assert_eq!(error.message, "boom");
    let stack = error.stack.as_deref().expect("a stack");
    assert!(stack.starts_with("TypeError: boom\n"), "{stack:?}");
    // The frame points at the line the model wrote, and no prelude frame appears.
    assert!(stack.contains("at inner (codemode.js:2:"), "{stack:?}");
    assert!(!stack.contains("codemode-prelude.js"), "{stack:?}");
    // The stack is what the model is shown.
    assert_eq!(
        result.model_content().last(),
        Some(&ContentItem::Text {
            text: stack.to_string()
        })
    );
}

#[tokio::test]
async fn a_failed_tool_call_is_catchable_and_recorded() {
    let mut sandbox = Sandbox::new();
    sandbox
        .register_tool(tool("boom", |_, _| async {
            Err(ToolError::new("tool failed"))
        }))
        .expect("unique");
    let result = sandbox
        .execute(
            "try { await tools.boom() } catch (error) { return [error instanceof Error, error.message] }",
            ExecuteOptions::default(),
        )
        .await
        .expect("run");
    assert_eq!(result.value(), Some(&json!([true, "tool failed"])));
    assert_eq!(result.calls()[0].status, CallStatus::Error);
}

#[tokio::test]
async fn an_unregistered_tool_is_a_script_type_error() {
    let result = Sandbox::new()
        .execute("await tools.missing()", ExecuteOptions::default())
        .await
        .expect("run");
    let error = result.error().expect("an error");
    assert_eq!(error.kind, ErrorKind::Script);
    assert_eq!(error.name.as_deref(), Some("TypeError"));
    assert!(
        error.message.starts_with("tools.missing does not exist."),
        "{error:?}"
    );
}

#[tokio::test]
async fn the_deadline_ends_a_spinning_script() {
    let result = Sandbox::new()
        .execute(
            "while (true) {}",
            ExecuteOptions {
                timeout_ms: Some(150),
                ..ExecuteOptions::default()
            },
        )
        .await
        .expect("run");
    let error = result.error().expect("an error");
    assert_eq!(error.kind, ErrorKind::Timeout);
    assert_eq!(error.message, "Execution timed out after 150 ms");
}

#[tokio::test]
async fn the_deadline_ends_a_microtask_spinning_script() {
    // Every `await null` is a separate promise job, so this is only stoppable if the job queue is
    // drained with interrupt checks between jobs.
    let result = Sandbox::new()
        .execute(
            "while (true) await null",
            ExecuteOptions {
                timeout_ms: Some(150),
                ..ExecuteOptions::default()
            },
        )
        .await
        .expect("run");
    assert_eq!(
        result.error().map(|error| error.kind),
        Some(ErrorKind::Timeout)
    );
}

#[tokio::test]
async fn a_heap_limit_fails_inside_the_script() {
    let sandbox = Sandbox::new().with_memory_limit(8 << 20);
    let result = sandbox
        .execute(
            "try { 'x'.repeat(64 << 20) } catch (error) { return [error.name, error.message] }",
            ExecuteOptions::default(),
        )
        .await
        .expect("run");
    assert_eq!(
        result.value(),
        Some(&json!(["InternalError", "out of memory"])),
        "{result:?}"
    );
}

#[tokio::test]
async fn deep_recursion_is_a_catchable_range_error() {
    let result = Sandbox::new()
        .execute(
            "let depth = 0\nfunction dive() { depth++; dive() }\ntry { dive() } catch (error) { return [error.name, depth > 1000] }",
            ExecuteOptions::default(),
        )
        .await
        .expect("run");
    assert_eq!(result.value(), Some(&json!(["RangeError", true])));
}

#[tokio::test]
async fn the_output_limits_fail_the_script_even_when_caught() {
    let result = Sandbox::new()
        .execute(
            "for (;;) { try { text('') } catch {} }",
            ExecuteOptions {
                timeout_ms: Some(60_000),
                ..ExecuteOptions::default()
            },
        )
        .await
        .expect("run");
    let error = result.error().expect("an error");
    assert_eq!(error.name.as_deref(), Some("RangeError"));
    assert!(
        error.message.contains("script output exceeded"),
        "{}",
        error.message
    );
    assert_eq!(
        result.output().len(),
        dpi_codemode::MAX_OUTPUT_ITEMS,
        "exactly the limit is kept"
    );
}

#[tokio::test]
async fn the_store_limits_fail_inside_the_script() {
    let result = Sandbox::new()
        .execute(
            "try { store('k', 'x'.repeat(262144)) } catch (error) { return error.name }",
            ExecuteOptions::default(),
        )
        .await
        .expect("run");
    assert_eq!(result.value(), Some(&json!("RangeError")));
}

#[tokio::test]
async fn a_dirty_execution_leaves_nothing_behind() {
    let sandbox = Sandbox::new();
    let dirty = sandbox
        .execute(
            "globalThis.leaked = 1; Array.prototype.extra = () => 1; const pending = new Promise(() => {}); pending.catch(() => {}); Object.defineProperty(globalThis, 'helper', { value: 2 }); return 'dirty'",
            ExecuteOptions::default(),
        )
        .await
        .expect("run");
    assert!(dirty.is_ok(), "{dirty:?}");
    let clean = sandbox
        .execute(
            "return [typeof globalThis.leaked, typeof helper, typeof [].extra, typeof Array.prototype.extra]",
            ExecuteOptions::default(),
        )
        .await
        .expect("run");
    assert_eq!(
        clean.value(),
        Some(&json!(["undefined", "undefined", "undefined", "undefined"]))
    );
}

#[tokio::test]
async fn executions_run_in_parallel_without_sharing_state() {
    let sandbox = Sandbox::new();
    let (first, second, third) = tokio::join!(
        sandbox.execute(
            "globalThis.shared = 'a'; await null; return globalThis.shared",
            ExecuteOptions::default()
        ),
        sandbox.execute(
            "globalThis.shared = 'b'; await null; return globalThis.shared",
            ExecuteOptions::default()
        ),
        sandbox.execute("return typeof globalThis.shared", ExecuteOptions::default()),
    );
    assert_eq!(first.expect("run").value(), Some(&json!("a")));
    assert_eq!(second.expect("run").value(), Some(&json!("b")));
    assert_eq!(third.expect("run").value(), Some(&json!("undefined")));
}

#[tokio::test]
async fn a_store_snapshot_is_loaded_and_writes_are_reported() {
    let mut store = BTreeMap::new();
    store.insert("seed".to_string(), json!({"a": 1}));
    let result = Sandbox::new()
        .execute(
            "const value = load('seed'); store('next', value.a + 1); store('seed', undefined); return value",
            ExecuteOptions {
                store,
                ..ExecuteOptions::default()
            },
        )
        .await
        .expect("run");
    assert_eq!(result.value(), Some(&json!({"a": 1})));
    let writes = result.store_writes().expect("writes");
    assert_eq!(writes.set["next"], json!(2));
    assert_eq!(writes.delete, vec!["seed".to_string()]);
    // `load` returns a copy: mutating it does not write back.
    let copied = Sandbox::new()
        .execute(
            "const value = load('seed'); value.a = 99; return load('seed').a",
            ExecuteOptions {
                store: {
                    let mut store = BTreeMap::new();
                    store.insert("seed".to_string(), json!({"a": 1}));
                    store
                },
                ..ExecuteOptions::default()
            },
        )
        .await
        .expect("run");
    assert_eq!(copied.value(), Some(&json!(1)));
}

#[tokio::test]
async fn an_unawaited_call_is_recorded_as_cancelled() {
    let mut sandbox = Sandbox::new();
    sandbox
        .register_tool(tool("later", |_, _| async {
            tokio::time::sleep(Duration::from_millis(50)).await;
            Ok(Some(json!("later")))
        }))
        .expect("unique");
    let result = sandbox
        .execute("tools.later(); return 'done'", ExecuteOptions::default())
        .await
        .expect("run");
    assert_eq!(result.value(), Some(&json!("done")));
    let call = &result.calls()[0];
    assert_eq!(call.status, CallStatus::Cancelled);
    assert!(call.duration_ms >= 0.0);
}

#[tokio::test]
async fn the_callers_signal_aborts_a_running_script() {
    let mut sandbox = Sandbox::new();
    let canceller = Canceller::new();
    // The abort waits for the tool to be entered rather than for a wall-clock delay: under load the
    // delay could elapse before the call was recorded, and the assertion below then indexed an empty
    // list. Signal from inside the tool so the cancellation always lands on a call in flight.
    let (started, entered) = tokio::sync::oneshot::channel::<()>();
    let started = std::sync::Arc::new(std::sync::Mutex::new(Some(started)));
    let signal = std::sync::Arc::clone(&started);
    sandbox
        .register_tool(tool("hang", move |_, _| {
            let signal = std::sync::Arc::clone(&signal);
            async move {
                if let Some(sender) = signal.lock().expect("the lock").take() {
                    let _ = sender.send(());
                }
                std::future::pending::<()>().await;
                Ok(None)
            }
        }))
        .expect("unique");
    let execution = sandbox.execute(
        "await tools.hang()",
        ExecuteOptions {
            signal: Some(canceller.token()),
            ..ExecuteOptions::default()
        },
    );
    let abort = async {
        let _ = entered.await;
        canceller.cancel("user cancelled");
    };
    let (result, ()) = tokio::join!(execution, abort);
    let result = result.expect("run");
    let error = result.error().expect("an error");
    assert_eq!(error.kind, ErrorKind::Aborted);
    assert_eq!(error.message, "user cancelled");
    assert_eq!(result.calls()[0].status, CallStatus::Cancelled);
}

#[tokio::test]
async fn an_already_aborted_signal_never_starts_the_script() {
    let canceller = Canceller::new();
    canceller.cancel("user cancelled");
    let result = Sandbox::new()
        .execute(
            "text('never'); return 1",
            ExecuteOptions {
                signal: Some(canceller.token()),
                ..ExecuteOptions::default()
            },
        )
        .await
        .expect("run");
    assert_eq!(
        result.error().map(|error| error.kind),
        Some(ErrorKind::Aborted)
    );
    assert!(result.output().is_empty());
}

#[tokio::test]
async fn a_script_that_waits_on_nothing_resumable_fails_instead_of_hanging() {
    let result = Sandbox::new()
        .execute(
            "await new Promise(() => {})",
            ExecuteOptions {
                timeout_ms: Some(5_000),
                ..ExecuteOptions::default()
            },
        )
        .await
        .expect("run");
    let error = result.error().expect("an error");
    assert_eq!(error.kind, ErrorKind::Script);
    assert!(error.message.contains("can never settle"), "{error:?}");
}

#[tokio::test]
async fn a_duplicate_tool_name_is_rejected() {
    let mut sandbox = Sandbox::new();
    sandbox.register_tool(echo()).expect("first");
    let error = sandbox.register_tool(echo()).expect_err("duplicate");
    assert_eq!(error, "Tool \"echo\" is already registered");
    assert!(sandbox.unregister_tool("echo"));
    assert!(!sandbox.unregister_tool("echo"));
    sandbox.register_tool(echo()).expect("after removal");
}

#[tokio::test]
async fn an_invalid_global_name_is_rejected() {
    let mut sandbox = Sandbox::new();
    for name in ["tools", "a.b.c", "1x", "a-b", "console"] {
        let error = sandbox
            .register_global(tool(name, |_, _| async { Ok(None) }))
            .expect_err(name);
        assert_eq!(error, format!("Invalid global name \"{name}\""));
    }
    sandbox
        .register_global(tool("models.list", |_, _| async { Ok(None) }))
        .expect("namespaced global");
    let error = sandbox
        .register_global(tool("models.list", |_, _| async { Ok(None) }))
        .expect_err("duplicate");
    assert_eq!(error, "Global \"models.list\" is already registered");
    assert_eq!(
        sandbox
            .register_global(tool("models", |_, _| async { Ok(None) }))
            .expect_err("namespace collision"),
        "Global \"models\" conflicts with the namespace \"models\""
    );
}

#[tokio::test]
async fn a_global_is_not_recorded_as_a_call() {
    let mut sandbox = Sandbox::new();
    sandbox
        .register_global(tool("now", |_, _| async { Ok(Some(json!(1))) }))
        .expect("global");
    let result = sandbox
        .execute("return await now()", ExecuteOptions::default())
        .await
        .expect("run");
    assert_eq!(result.value(), Some(&json!(1)));
    assert!(result.calls().is_empty());
}

#[tokio::test]
async fn output_and_images_reach_the_caller() {
    let result = Sandbox::new()
        .execute(
            "text('plain'); console.log('logged'); image('data:image/png;base64,iVBORw0KGgo='); return null",
            ExecuteOptions::default(),
        )
        .await
        .expect("run");
    assert_eq!(result.output().len(), 3);
    let content = result.model_content();
    assert_eq!(
        content[0],
        ContentItem::Text {
            text: "plain".to_string()
        }
    );
    assert_eq!(
        content[1],
        ContentItem::Text {
            text: "logged".to_string()
        }
    );
    assert_eq!(
        content[2],
        ContentItem::Image {
            data: "iVBORw0KGgo=".to_string(),
            mime_type: "image/png".to_string()
        }
    );
}

#[tokio::test]
async fn the_declarations_render_from_the_registered_table() {
    let mut sandbox = Sandbox::new();
    sandbox
        .register_tool(add().description("Add two numbers"))
        .expect("unique");
    sandbox.register_tool(echo()).expect("unique");
    let declarations = sandbox.declarations();
    assert!(
        declarations.starts_with("declare const tools: {\n"),
        "{declarations}"
    );
    assert!(
        declarations.contains("  /** Add two numbers */\n  add(args: unknown)"),
        "{declarations}"
    );
    assert!(
        declarations.contains("  echo(args: unknown)"),
        "{declarations}"
    );
}

#[tokio::test]
async fn a_value_that_json_cannot_hold_is_a_script_error() {
    for code in ["return 10n", "const a = {}; a.self = a; return a"] {
        let result = Sandbox::new()
            .execute(code, ExecuteOptions::default())
            .await
            .expect("run");
        let error = result.error().unwrap_or_else(|| panic!("{code}"));
        assert_eq!(error.kind, ErrorKind::Script);
        assert_eq!(error.name.as_deref(), Some("TypeError"));
    }
}

#[tokio::test]
async fn exit_ends_the_script_without_a_value() {
    let result = Sandbox::new()
        .execute(
            "text('before'); exit(); text('after')",
            ExecuteOptions::default(),
        )
        .await
        .expect("run");
    assert_eq!(result.value(), None);
    assert_eq!(result.output().len(), 1);
}

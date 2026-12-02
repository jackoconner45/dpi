// The `llama.cpp` built-in loads and answers `/llama`, without a server.
//
// Without `LLAMA_BASE_URL` or a stored credential the provider has no auth, so every command
// reports the `/login llama.cpp` hint instead of touching the network - which is what makes this
// test hermetic. The JWT is what the command resolves; the hint is what it reports.

use std::sync::Arc;

use dpi_coding_agent::core::agent_session::extensions::ExtensionRuntime;

use dpi_coding_agent::core::extensions::runtime_binding::ExtensionRuntimeBinding;
use dpi_coding_agent::core::model_registry::ModelRegistry;
use dpi_coding_agent::core::model_runtime::{ModelRuntime, ModelRuntimeOptions};
use dpi_coding_agent::extensions::ExtensionMode;
use dpi_coding_agent::extensions::llama::index::LlamaBuiltin;

fn empty_runtime() -> Arc<ModelRuntime> {
    Arc::new(ModelRuntime::build(
        ModelRuntimeOptions {
            models_path: None,
            ..Default::default()
        },
        "/tmp/llama-builtin-test-agent",
        Vec::new(),
        Arc::new(dpi_coding_agent::core::provider_composer::ConfigComposer::new()),
    ))
}

fn test_registry() -> Arc<ModelRegistry> {
    Arc::new(ModelRegistry::new(empty_runtime()))
}

/// The binding loads the compiled built-in and its command resolves by name.
#[test]
fn the_llama_command_is_registered_and_owned() {
    let binding = ExtensionRuntimeBinding::empty("/work", ExtensionMode::Print);
    let builtin = LlamaBuiltin::new(test_registry());
    binding.with_runner_locked(|runner| {
        runner.bridge().register_command(
            "builtin:llama.cpp".to_owned(),
            "llama".to_owned(),
            "Manage llama.cpp router models".to_owned(),
        );
        runner.add(Box::new(builtin));
    });
    let command = binding
        .command("llama")
        .expect("the /llama command is registered");
    assert_eq!(command.name, "llama");
}

/// Without a configured server the command reports the login hint, touching no network.
#[tokio::test]
async fn an_unconfigured_llama_reports_the_login_hint() {
    let binding = ExtensionRuntimeBinding::empty("/work", ExtensionMode::Print);
    let builtin = LlamaBuiltin::new(test_registry());
    // `#[tokio::test]` drives on the runtime, where `blocking_lock` panics; the assembly sites are
    // sync code and use `with_runner_locked`, while an async caller awaits this instead.
    binding
        .with_runner_locked_async(|runner| {
            runner.bridge().register_command(
                "builtin:llama.cpp".to_owned(),
                "llama".to_owned(),
                "Manage llama.cpp router models".to_owned(),
            );
            runner.add(Box::new(builtin));
        })
        .await;
    let command = binding
        .command("llama")
        .expect("the /llama command is registered");
    let slot =
        dpi_coding_agent::core::tools::session_tool_context::SessionToolContextSlot::new("/work");
    let factory = slot.context_factory();
    let host = factory("test-call", None);
    let result = (command.handler)("list".to_owned(), host.as_ref()).await;
    let message = result.expect_err("no server is configured");
    assert!(
        message.contains("/login llama.cpp"),
        "the hint names the login: {message}"
    );
}

/// Both built-in paths are compiled in, so each is consumed without an unported diagnostic.
///
/// `builtin:llama.cpp` and `builtin:mcp` are the two the original ships as compiled extensions; the
/// port now implements both, so `take_builtin_paths` answers nothing. It used to report `mcp`, and
/// this assertion is what notices the day a built-in is taken back out.
#[test]
fn the_llama_builtin_path_is_consumed() {
    let mut paths = vec!["builtin:llama.cpp".to_owned(), "builtin:mcp".to_owned()];
    let errors = dpi_coding_agent::extensions::builtin::take_builtin_paths(&mut paths);
    assert!(paths.is_empty(), "both paths are consumed: {paths:?}");
    assert!(errors.is_empty(), "no built-in is unported: {errors:?}");
}

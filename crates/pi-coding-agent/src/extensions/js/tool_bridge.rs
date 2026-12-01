// The host half of the `create*Tool` factories an extension imports from
// `@earendil-works/pi-coding-agent`.
//
// ## Why these cross to the host
//
// The original's `createReadTool(cwd, options)` builds a tool from a definition whose body is a
// closure in TypeScript. This crate already has those bodies - `core/tools/{read,write,edit,bash,
// find,grep,ls}.rs`, verified against the original - so an extension that asks for a tool gets
// *that* tool rather than a second implementation in JavaScript. Two bridges carry it:
//
//   * `__host.toolDefinition(kind, cwd)` answers the declaration: the name, label, description,
//     parameter schema and the prompt snippet and guidelines the tool contributes. This is what an
//     extension registers, and it is why a tool an extension re-registers under a built-in name keeps
//     the built-in's prompt text.
//   * `__host.toolCall(request)` runs the body and answers `{content, details}`, the same result the
//     session's own tool call produces.
//
// ## What cannot cross
//
// The original's `options` carry functions: `operations` (a remote file system, as `ssh.ts` uses) and
// `spawnHook` (a rewrite of the command before it runs, as `bash-spawn-hook.ts` uses). A function
// cannot cross a JSON boundary, and the tool body runs on this thread while the extension's VM is
// suspended inside the bridge call, so the host cannot call back into it either. `spawnHook` is
// honoured anyway, because its whole input is data: the extension asks for the context with
// `__host.bashSpawnContext`, applies the hook itself, and hands the result back, which the host turns
// into a hook that returns it unchanged. `operations` is not honoured, and `virtual/pi_coding_agent.js`
// refuses a tool created with it by name rather than running the local file system in its place.

use std::collections::BTreeMap;
use std::sync::Arc;

use pi_ai_core::{CancelToken, JsonObject, JsonValue};
use pi_agent::ToolExecution;
use rquickjs::{Ctx, Function, Object, Result as JsResult};
use serde_json::{Value as Json, json};

use crate::core::tools::bash::{BashSpawnContext, BashSpawnHook, BashToolOptions};
use crate::core::tools::edit::EditToolOptions;
use crate::core::tools::find::FindToolOptions;
use crate::core::tools::grep::GrepToolOptions;
use crate::core::tools::ls::LsToolOptions;
use crate::core::tools::read::ReadToolOptions;
use crate::core::tools::tool_definition_wrapper::ExecutableTool;
use crate::core::tools::write::WriteToolOptions;
use crate::typebox::to_json_schema;

/// Installs the two bridges into `__host`.
pub(crate) fn install<'js>(ctx: &Ctx<'js>, host: &Object<'js>) -> JsResult<()> {
    host.set(
        "toolDefinition",
        Function::new(ctx.clone(), move |kind: String, cwd: String| -> String {
            match build(&kind, &cwd, None, &Json::Null) {
                Ok(tool) => {
                    let definition = tool.definition().clone();
                    let value = declaration(&definition);
                    json!({ "ok": true, "value": value }).to_string()
                }
                Err(message) => json!({ "ok": false, "message": message }).to_string(),
            }
        })?,
    )?;

    // The closures capture nothing from the context: a `Ctx` kept alive by a function stored *in*
    // that context is a reference cycle, and QuickJS asserts at teardown when one survives.
    host.set(
        "toolCall",
        Function::new(ctx.clone(), move |request: String| -> String {
            match call(&request) {
                Ok(value) => json!({ "ok": true, "value": value }).to_string(),
                Err(message) => json!({ "ok": false, "message": message }).to_string(),
            }
        })?,
    )?;

    host.set(
        "bashSpawnContext",
        Function::new(ctx.clone(), |command: String, cwd: String| -> String {
            bash_spawn_context(&command, &cwd)
        })?,
    )?;
    Ok(())
}

/// A tool definition as the extension sees it, in the order the original's object states it.
///
/// The members are written as an ordered [`JsonValue`] rather than through `serde_json::Value`,
/// whose map sorts its keys: the parameter schema is what a provider sends, and its member order is
/// part of the original's JSON (`{"type":"object","required":…,"properties":…}`).
fn declaration(definition: &crate::extensions::tool_definition::ToolDefinition) -> JsonValue {
    let mut object = JsonObject::new();
    object.insert("name", JsonValue::String(definition.name.clone()));
    object.insert("label", JsonValue::String(definition.label.clone()));
    object.insert(
        "description",
        JsonValue::String(definition.description.clone()),
    );
    object.insert(
        "promptSnippet",
        match definition.prompt_snippet.as_deref() {
            Some(snippet) => JsonValue::String(snippet.to_owned()),
            None => JsonValue::Null,
        },
    );
    object.insert(
        "promptGuidelines",
        JsonValue::Array(
            definition
                .prompt_guidelines
                .iter()
                .map(|line| JsonValue::String(line.clone()))
                .collect(),
        ),
    );
    object.insert("parameters", to_json_schema(&definition.parameters));
    object.insert(
        "outputSchema",
        definition
            .output_schema
            .as_ref()
            .map_or(JsonValue::Null, to_json_schema),
    );
    JsonValue::Object(object)
}

/// One tool, built for `kind`.
///
/// `spawn` is the context a `spawnHook` produced, when the extension applied one: the tool then runs
/// the command exactly as that hook decided.
fn build(
    kind: &str,
    cwd: &str,
    spawn: Option<BashSpawnContext>,
    options: &Json,
) -> Result<ExecutableTool, String> {
    let tool = match kind {
        "read" => crate::core::tools::read::create_read_tool_definition(
            cwd,
            ReadToolOptions::default(),
        ),
        "write" => crate::core::tools::write::create_write_tool_definition(
            cwd,
            WriteToolOptions::default(),
        ),
        "edit" => crate::core::tools::edit::create_edit_tool_definition(
            cwd,
            EditToolOptions::default(),
        ),
        "find" => crate::core::tools::find::create_find_tool_definition(
            cwd,
            FindToolOptions::default(),
        ),
        "grep" => crate::core::tools::grep::create_grep_tool_definition(
            cwd,
            GrepToolOptions::default(),
        ),
        "ls" => crate::core::tools::ls::create_ls_tool_definition(cwd, LsToolOptions::default()),
        "bash" => {
            let command_prefix = options
                .get("commandPrefix")
                .and_then(Json::as_str)
                .filter(|prefix| !prefix.is_empty())
                .map(str::to_owned);
            let expose_session_environment = options.get("exposeSessionEnvironment").and_then(Json::as_bool);
            crate::core::tools::bash::create_bash_tool_definition(
                cwd,
                BashToolOptions {
                    spawn_hook: spawn.map(fixed_hook),
                    command_prefix,
                    expose_session_environment,
                    ..BashToolOptions::default()
                },
            )
        }
        other => return Err(format!("`{other}` is not a tool this build creates")),
    };
    Ok(tool)
}

/// A hook that answers the context it was given, which is how an extension's own `spawnHook` is
/// applied: the extension computed the result, and the host only has to hand it back.
fn fixed_hook(context: BashSpawnContext) -> BashSpawnHook {
    Arc::new(move |_: BashSpawnContext| context.clone())
}

/// The context a `spawnHook` receives: the command, the directory and the environment.
///
/// The environment is the process's with pi's bin directory first on `PATH` and the `PI_*` session
/// variables removed, which is `resolve_spawn_context`'s prelude to the hook. It is repeated here
/// because that function is private to the bash tool and this is the one place outside it that needs
/// the same first step; the session variables a bound session adds are added by the tool itself after
/// the hook returns, exactly as the original does.
fn bash_spawn_context(command: &str, cwd: &str) -> String {
    let bin_dir = crate::config::get_bin_dir(&crate::config::PackageInfo::defaults());
    let mut env = crate::shell::get_shell_env(std::path::Path::new(&bin_dir));
    for name in [
        "PI_SESSION_ID",
        "PI_SESSION_FILE",
        "PI_PROVIDER",
        "PI_MODEL",
        "PI_REASONING_LEVEL",
    ] {
        env.remove(name);
    }
    json!({
        "ok": true,
        "value": {
            "command": command,
            "cwd": cwd,
            "env": env,
        }
    })
    .to_string()
}

/// Runs one tool call and answers its result as JSON.
fn call(request: &str) -> Result<Json, String> {
    let request: Json = serde_json::from_str(request)
        .map_err(|error| format!("the tool request was not JSON: {error}"))?;
    let kind = request
        .get("kind")
        .and_then(Json::as_str)
        .ok_or_else(|| "the tool request names no kind".to_owned())?;
    let cwd = request
        .get("cwd")
        .and_then(Json::as_str)
        .unwrap_or_default();
    let spawn = request.get("spawn").and_then(spawn_context);
    let options = request.get("options").cloned().unwrap_or(Json::Null);
    let tool = build(kind, cwd, spawn, &options)?;
    let tool_call_id = request
        .get("toolCallId")
        .and_then(Json::as_str)
        .unwrap_or("extension-tool-call")
        .to_owned();
    let arguments = match request.get("params") {
        None | Some(Json::Null) => JsonValue::Null,
        Some(params) => {
            serde_json::from_value::<JsonValue>(params.clone()).unwrap_or(JsonValue::Null)
        }
    };

    let agent_tool = tool.into_agent_tool();
    let outcome = runtime().block_on(async move {
        agent_tool
            .execute(ToolExecution {
                tool_call_id: &tool_call_id,
                arguments,
                signal: CancelToken::new(),
                on_update: None,
            })
            .await
    });
    let result = outcome.map_err(|failure| failure.message)?;
    serde_json::to_value(&result).map_err(|error| format!("the tool result was not JSON: {error}"))
}

/// The spawn context a request carries, as the hook's input.
fn spawn_context(value: &Json) -> Option<BashSpawnContext> {
    let command = value.get("command").and_then(Json::as_str)?.to_owned();
    let cwd = value.get("cwd").and_then(Json::as_str)?.to_owned();
    let env: BTreeMap<String, String> = value
        .get("env")
        .and_then(Json::as_object)
        .map(|env| {
            env.iter()
                .filter_map(|(name, value)| Some((name.clone(), value.as_str()?.to_owned())))
                .collect()
        })
        .unwrap_or_default();
    Some(BashSpawnContext { command, cwd, env })
}

/// The runtime a tool body runs on.
///
/// An extension's thread runs no reactor, so a body that awaits one - the bash tool's timeouts and
/// its stdio readers do - needs a runtime of its own. One is built for the process and shared; the
/// extension's thread is the only caller, and each call blocks it until its tool settles.
fn runtime() -> &'static tokio::runtime::Runtime {
    static RUNTIME: std::sync::OnceLock<tokio::runtime::Runtime> = std::sync::OnceLock::new();
    RUNTIME.get_or_init(|| {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("a current-thread runtime is always constructible")
    })
}

// User bash execution over the session: the `bash` command's shell, its streamed output, and its
// transcript entry.
//
// The original's `session.executeBash` is not ported as a session method yet; the executor it calls
// (`core/bash_executor.rs`'s [`execute_bash_with_operations`]) is. This module is the missing glue: it
// applies the configured command prefix and shell, registers a cancellation token the session's
// `abort_bash` can cancel, publishes each output chunk as `bash_execution_update`, and records the
// result on the transcript the way `recordBashResult` does.
//
// ## What the command carries through
//
// `executeBash(command, undefined, options)` takes three options and the RPC command supplies all
// three: `id` (echoed on every `bash_execution_update`, so a client telling two runs apart gets the
// identifier it sent), `excludeFromContext` (`!!` commands, which the transcript records and the model
// does not see), and `operations` (absent here: the extension event that could supply them belongs to
// the runner, which is not loaded in this port).
//
// A command that cannot be started answers `Err`, which the mode writes as the original's failure
// envelope: `executeBashWithOperations` rethrows when the signal was never aborted, and a cancelled
// one is a result, not an error.

use dpi_ai_core::{JsNumber, JsonObject, JsonValue};

use crate::core::agent_session::AgentSession;
use crate::core::agent_session::events::AgentSessionEvent;
use crate::core::agent_session::seams::BashResult as TranscriptBashResult;
use crate::core::bash_executor::{BashExecutorOptions, BashResult, execute_bash_with_operations};
use crate::core::tools::bash::{ExecError, create_local_bash_operations};

/// Runs `command` and answers `BashResult`, or the executor's refusal as text.
pub(super) async fn execute(
    session: &AgentSession,
    command: &str,
    id: Option<&str>,
    exclude_from_context: bool,
) -> Result<JsonValue, String> {
    let settings = session.settings();
    let prefix = settings.shell_command_prefix();
    let resolved = if prefix.is_empty() {
        command.to_owned()
    } else {
        format!("{prefix}\n{command}")
    };
    let operations = create_local_bash_operations(settings.shell_path());
    let cwd = session.dependencies().cwd.clone();
    let signal = dpi_ai_core::CancelToken::new();
    // The session's `abort_bash` cancels every token here. Several commands may run at once, so this
    // run's token is taken back out by cancelling it and dropping the cancelled entries: an aborted
    // sibling's token is already cancelled and was already drained by `abort_bash`.
    session
        .shared
        .with(|state| state.bash_aborts.push(signal.clone()));
    let mut on_chunk = |delta: &str| {
        session.publish(AgentSessionEvent::BashExecutionUpdate {
            id: id.map(str::to_owned),
            delta: delta.to_owned(),
        });
    };
    let result = execute_bash_with_operations(
        &resolved,
        &cwd,
        operations.as_ref(),
        BashExecutorOptions {
            on_chunk: Some(&mut on_chunk),
            signal: Some(signal.clone()),
        },
    )
    .await;
    signal.cancel();
    session
        .shared
        .with(|state| state.bash_aborts.retain(|token| !token.is_cancelled()));
    match result {
        Ok(result) => {
            session.record_bash_result(command, &transcript_result(&result), exclude_from_context);
            Ok(result_json(&result))
        }
        // The mode writes this as the claim's failure envelope, which is what the original's outer
        // `catch` does with the executor's rejection.
        Err(error) => Err(message_of(&error)),
    }
}

/// The wire object for a finished command.
fn result_json(result: &BashResult) -> JsonValue {
    let mut object = JsonObject::new();
    object.insert("output", result.output.clone());
    // An absent `exitCode` is absent, not `null`: the original writes `undefined` and `JSON.stringify`
    // drops the member, and a cancelled command has no exit code at all.
    if let Some(exit_code) = result.exit_code {
        object.insert("exitCode", JsNumber::new(f64::from(exit_code)));
    }
    object.insert("cancelled", result.cancelled);
    object.insert("truncated", result.truncated);
    if let Some(path) = &result.full_output_path {
        object.insert("fullOutputPath", path.clone());
    }
    if let Some(error) = &result.full_output_error {
        object.insert("fullOutputError", error.clone());
    }
    JsonValue::Object(object)
}

/// An executor failure as text, which the protocol only sees when the command never ran.
///
/// The original's text is the Node error that `operations.exec` rejected with; the executor here
/// reports its own enum, so the wording differs while the envelope (and the fact of the failure) is
/// the same. The cancelled and timed-out cases keep the original's sentences.
fn message_of(error: &ExecError) -> String {
    match error {
        ExecError::Aborted => "Command was cancelled".to_owned(),
        ExecError::TimedOut { timeout, .. } => {
            format!("Command timed out after {timeout} seconds")
        }
        ExecError::Failed { message } => message.clone(),
    }
}

/// The seams' bash result, which is what the session records on the transcript.
fn transcript_result(result: &BashResult) -> TranscriptBashResult {
    TranscriptBashResult {
        output: result.output.clone(),
        exit_code: result.exit_code.map(i64::from),
        cancelled: result.cancelled,
        truncated: result.truncated,
        full_output_path: result.full_output_path.clone(),
        full_output_error: result.full_output_error.clone(),
    }
}

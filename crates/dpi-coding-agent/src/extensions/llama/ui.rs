// The llama.cpp manager's UI, ported from `extensions/llama/ui.ts`.
//
// The original is a `dpi-tui` component tree: a model list, a Hugging Face search box with debounce and
// abort handling, a progress screen, and the frame around them. What this module carries is the part
// that is not drawing: the interface those screens are driven through, and `runWithProgress`, the loop
// that runs one long operation while the user may stop it.
//
// ## Why the loop is the interesting half
//
// Loading a model and downloading one both take minutes, both report progress, and both are stoppable:
//
//   * the operation runs with a signal, and every progress report replaces the message, the ratio and
//     the detail on the state the view shows;
//   * `ui.progress(state)` resolves when the user *asks* to stop, so the loop is a race between the
//     operation settling and the user pressing the key;
//   * a stop asks `ui.confirm` first, and only then calls the operation's own `cancel` (an unload for a
//     load, which is how llama.cpp abandons a half-loaded model) and aborts the signal;
//   * a stop while the operation has already settled is not a cancel: the loop continues and the result
//     is the operation's.
//
// That is why the port keeps the loop and drops the components: the components decide nothing, while the
// loop decides whether a model stays loaded.
//
// ## What is not ported
//
// `showLlamaUi` and the two components (`LlamaView`, `HuggingFaceSearch`, with their frames, the fuzzy
// filtered result list, the debounced search and the "N more lines" hints) are `dpi-tui` work. They need
// `ctx.ui.custom` - the extension host's custom-component slot - which no host provides yet: the
// interactive host exists, but its extension host runs JavaScript extensions and does not hand a
// `dpi-tui` component back across the boundary (see `docs/REMAINING.md`). The plan is stated here rather
// than approximated with a component that no host can mount.
//
// The two labels the list and the progress screen build (`modelDescription`, `contextLabel`) are private
// in the original and are therefore recorded by nothing; they belong to the components above and land
// with them.

use std::pin::Pin;
use std::sync::Arc;

use async_trait::async_trait;

use crate::extensions::llama::client::{LlamaError, LlamaModelInfo, LlamaProgress};
use crate::extensions::llama::huggingface::HuggingFaceModel;

/// What the model list resolved to, `LlamaManagerAction`.
///
/// The variant sizes differ because the original's action carries whichever model the user picked; an
/// action is built and matched once, never swapped in place, so boxing would cost an allocation for
/// nothing.
#[allow(clippy::large_enum_variant)]
#[derive(Clone, Debug, PartialEq)]
pub enum LlamaManagerAction {
    /// The user chose a model.
    Model(LlamaModelInfo),
    /// The user chose "Download model…".
    Download,
    /// The user closed the manager.
    Close,
}

/// The answer to the connection-error prompt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConnectionChoice {
    /// Try the server again.
    Retry,
    /// Leave the manager.
    Close,
}

/// The progress screen's state: a [`LlamaProgress`] with the operation's title and model.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ProgressState {
    /// The screen's title, such as `Loading model`.
    pub title: String,
    /// The model the operation is about.
    pub model: String,
    /// What is happening, in a form fit to show.
    pub message: String,
    /// The fraction done, when it is known.
    pub ratio: Option<f64>,
    /// A detail line, such as bytes moved.
    pub detail: Option<String>,
}

impl ProgressState {
    /// Applies one progress report, which is the original's `Object.assign(state, progress)`.
    pub fn apply(&mut self, progress: LlamaProgress) {
        self.message = progress.message;
        self.ratio = progress.ratio;
        self.detail = progress.detail;
    }
}

/// A Hugging Face search: the query, the caller's cancellation, and what to show.
pub type ModelSearch = dyn Fn(
        String,
        dpi_ai_core::CancelToken,
    ) -> Pin<Box<dyn std::future::Future<Output = Vec<HuggingFaceModel>> + Send>>
    + Send
    + Sync;

/// The screens the manager drives, `LlamaUi`.
///
/// Each method is the screen's answer, not its drawing: a Rust host mounts whatever it likes and answers
/// here.
#[async_trait]
pub trait LlamaUi: Send + Sync {
    /// Shows the model list and answers what the user chose.
    async fn show_models(&self, server_url: &str, models: &[LlamaModelInfo]) -> LlamaManagerAction;

    /// Shows a list of options and answers the chosen one.
    async fn select(&self, title: &str, options: &[String]) -> Option<String>;

    /// Shows a yes/no prompt.
    async fn confirm(&self, title: &str, message: &str) -> bool;

    /// Reports that the server could not be reached and asks what to do.
    async fn connection_error(&self, server_url: &str, message: &str) -> ConnectionChoice;

    /// Shows the Hugging Face search box and answers the chosen model, if any.
    async fn search_models(&self, search: Arc<ModelSearch>) -> Option<String>;

    /// Replaces the screen with a status message.
    fn show_status(&self, title: &str, message: &str);

    /// Shows the progress screen, resolving when the user asks to stop.
    async fn progress(&self, state: &ProgressState);

    /// Updates the progress screen that is already shown.
    fn update_progress(&self, state: &ProgressState);
}

/// What a stopped or finished operation produced.
#[derive(Clone, Debug, PartialEq)]
pub enum RunOutcome<T> {
    /// The user stopped the operation, and the operation's own `cancel` ran.
    Cancelled,
    /// The operation finished on its own.
    Completed(T),
}

/// The strings one progress run carries.
#[derive(Clone, Debug)]
pub struct RunOptions {
    /// The screen's title.
    pub title: String,
    /// The model the operation is about.
    pub model: String,
    /// The message the screen starts with.
    pub initial_message: String,
    /// The confirmation's title, asked before a stop.
    pub cancel_title: String,
    /// The confirmation's message, which is the model's id.
    pub cancel_message: String,
}

/// Runs one long operation while the user may stop it, `runWithProgress`.
///
/// The loop is the original's: race the operation against the stop request, ask before stopping, then
/// cancel, abort and wait for the operation to settle. A stop request that arrives after the operation
/// settled is ignored, so the operation's own answer wins.
///
/// # Errors
///
/// The operation's failure, or [`LlamaError::Cancelled`] when the signal the operation was given was
/// already set before it started.
pub async fn run_with_progress<T: Send, F, C>(
    ui: Arc<dyn LlamaUi>,
    options: RunOptions,
    run: F,
    cancel: C,
) -> Result<RunOutcome<T>, LlamaError>
where
    F: FnOnce(
            dpi_ai_core::CancelToken,
            Arc<dyn Fn(LlamaProgress) + Send + Sync>,
        ) -> Pin<Box<dyn std::future::Future<Output = Result<T, LlamaError>> + Send>>
        + Send,
    C: FnOnce() -> Pin<Box<dyn std::future::Future<Output = ()> + Send>>,
{
    let signal = dpi_ai_core::CancelToken::new();
    let state = Arc::new(std::sync::Mutex::new(ProgressState {
        title: options.title.clone(),
        message: options.initial_message.clone(),
        model: options.model.clone(),
        ..ProgressState::default()
    }));
    let update = {
        let state = Arc::clone(&state);
        let ui = Arc::clone(&ui);
        Arc::new(move |progress: LlamaProgress| {
            // `Object.assign(state, progress); ui.updateProgress(state)`.
            let mut current = state.lock().unwrap_or_else(|error| error.into_inner());
            current.apply(progress);
            ui.update_progress(&current);
        }) as Arc<dyn Fn(LlamaProgress) + Send + Sync>
    };
    let mut running = Box::pin(run(signal.clone(), Arc::clone(&update)));
    loop {
        let snapshot = state
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone();
        // A fresh stop request per round, as the original's `ui.progress(state)` is evaluated once per
        // `Promise.race`. The branch order is `biased` so the view is asked before the operation is
        // polled: a Rust future is lazy, while the original's call runs eagerly up to its first await,
        // and an operation that settles at once would otherwise settle before the view was ever asked.
        let mut stopping = Box::pin(ui.progress(&snapshot));
        tokio::select! {
            biased;
            () = &mut stopping => {
                if !ui.confirm(&options.cancel_title, &options.cancel_message).await {
                    continue;
                }
                // The original runs the operation's own cancel (an unload, an abort) before aborting the
                // signal, so whatever watches the signal sees the cancel's effect.
                cancel().await;
                signal.cancel();
                let _ = running.await;
                return Ok(RunOutcome::Cancelled);
            }
            settled = &mut running => {
                return match settled {
                    Ok(value) => Ok(RunOutcome::Completed(value)),
                    Err(error) => Err(error),
                };
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::Mutex;

    /// A UI whose answers are scripted, so the loop's decisions can be read back.
    #[derive(Default)]
    struct ScriptedUi {
        events: Mutex<Vec<String>>,
        stops: Mutex<VecDeque<bool>>,
        confirms: Mutex<VecDeque<bool>>,
    }

    impl ScriptedUi {
        fn events(&self) -> Vec<String> {
            self.events.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl LlamaUi for ScriptedUi {
        async fn show_models(
            &self,
            _server_url: &str,
            _models: &[LlamaModelInfo],
        ) -> LlamaManagerAction {
            LlamaManagerAction::Close
        }
        async fn select(&self, _title: &str, _options: &[String]) -> Option<String> {
            None
        }
        async fn confirm(&self, title: &str, message: &str) -> bool {
            self.events
                .lock()
                .unwrap()
                .push(format!("confirm {title} {message}"));
            self.confirms.lock().unwrap().pop_front().unwrap_or(false)
        }
        async fn connection_error(&self, _server_url: &str, _message: &str) -> ConnectionChoice {
            ConnectionChoice::Close
        }
        async fn search_models(&self, _search: Arc<ModelSearch>) -> Option<String> {
            None
        }
        fn show_status(&self, _title: &str, _message: &str) {}
        async fn progress(&self, _state: &ProgressState) {
            self.events.lock().unwrap().push("progress".to_owned());
            // The guard is dropped before the await, or this future would not be `Send`.
            let stop = self.stops.lock().unwrap().pop_front().unwrap_or(false);
            if !stop {
                // The view resolves `progress()` only when the user presses the stop key.
                std::future::pending::<()>().await;
            }
        }
        fn update_progress(&self, state: &ProgressState) {
            self.events
                .lock()
                .unwrap()
                .push(format!("update {}", state.message));
        }
    }

    fn options() -> RunOptions {
        RunOptions {
            title: "Loading model".to_owned(),
            model: "qwen".to_owned(),
            initial_message: "Starting…".to_owned(),
            cancel_title: "Stop loading?".to_owned(),
            cancel_message: "qwen".to_owned(),
        }
    }

    #[tokio::test]
    async fn an_operation_that_settles_first_is_completed() {
        let scripted = Arc::new(ScriptedUi::default());
        let ui: Arc<dyn LlamaUi> = Arc::clone(&scripted) as Arc<dyn LlamaUi>;
        let outcome: RunOutcome<u32> = run_with_progress(
            ui,
            options(),
            |_signal, update| {
                Box::pin(async move {
                    update(LlamaProgress {
                        message: "half".to_owned(),
                        ratio: Some(0.5),
                        detail: None,
                    });
                    Ok(7)
                })
            },
            || Box::pin(async {}),
        )
        .await
        .expect("the operation succeeded");
        assert_eq!(outcome, RunOutcome::Completed(7));
        assert!(scripted.events().contains(&"update half".to_owned()));
    }

    #[tokio::test]
    async fn a_stop_runs_the_cancel_and_reports_cancelled() {
        let scripted = Arc::new(ScriptedUi {
            stops: Mutex::new(VecDeque::from([true])),
            confirms: Mutex::new(VecDeque::from([true])),
            ..ScriptedUi::default()
        });
        let ui: Arc<dyn LlamaUi> = Arc::clone(&scripted) as Arc<dyn LlamaUi>;
        let cancelled = Arc::new(Mutex::new(false));
        let marker = Arc::clone(&cancelled);
        let outcome: RunOutcome<u32> = run_with_progress(
            ui,
            options(),
            |signal, _update| {
                Box::pin(async move {
                    while !signal.is_cancelled() {
                        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
                    }
                    Err(LlamaError::Cancelled)
                })
            },
            move || {
                Box::pin(async move {
                    *marker.lock().unwrap() = true;
                })
            },
        )
        .await
        .expect("a stop is not a failure");
        assert_eq!(outcome, RunOutcome::Cancelled);
        assert!(*cancelled.lock().unwrap(), "the cancel ran");
        assert!(
            scripted
                .events()
                .contains(&"confirm Stop loading? qwen".to_owned())
        );
    }

    #[tokio::test]
    async fn a_declined_stop_keeps_the_operation_running() {
        let scripted = Arc::new(ScriptedUi {
            stops: Mutex::new(VecDeque::from([true])),
            confirms: Mutex::new(VecDeque::from([false])),
            ..ScriptedUi::default()
        });
        let ui: Arc<dyn LlamaUi> = Arc::clone(&scripted) as Arc<dyn LlamaUi>;
        let outcome: RunOutcome<u32> = run_with_progress(
            ui,
            options(),
            |_signal, _update| {
                Box::pin(async move {
                    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                    Ok(3)
                })
            },
            || Box::pin(async { panic!("a declined stop must not cancel") }),
        )
        .await
        .expect("the operation succeeded");
        assert_eq!(outcome, RunOutcome::Completed(3));
    }

    #[tokio::test]
    async fn a_failure_is_returned() {
        let scripted = Arc::new(ScriptedUi::default());
        let ui: Arc<dyn LlamaUi> = Arc::clone(&scripted) as Arc<dyn LlamaUi>;
        let error: LlamaError = run_with_progress(
            ui,
            options(),
            |_signal, _update| {
                Box::pin(async move { Err::<u32, LlamaError>(LlamaError::InvalidCatalog) })
            },
            || Box::pin(async {}),
        )
        .await
        .expect_err("the operation failed");
        assert_eq!(error, LlamaError::InvalidCatalog);
    }
}

// The oracle: `runWithProgress`, the loop that drives one long llama.cpp operation.
//
// `tools/suites/coding_agent_llama.mjs`'s `progress` group runs the real `runWithProgress` against a UI
// whose answers are scripted, and records the event log and the outcome of four runs: one that settles,
// one the user stops, one where the user backs out of the confirmation, and one that fails.
//
// This is the part of `ui.ts` that decides something. Whether a stop actually runs the operation's own
// cancel (the unload that abandons a half-loaded model), and whether a declined confirmation leaves the
// load running, are the two answers a reviewer cannot get from reading the code twice; the fixture says
// both, as the event log the original produced.

use std::collections::VecDeque;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde_json::Value;

use dpi_coding_agent::extensions::llama::client::{LlamaError, LlamaModelInfo, LlamaProgress};
use dpi_coding_agent::extensions::llama::ui::{
    ConnectionChoice, LlamaManagerAction, LlamaUi, ModelSearch, ProgressState, RunOptions,
    RunOutcome, run_with_progress,
};

const FIXTURE: &str = include_str!("fixtures/coding_agent_llama.json");

/// A UI whose answers are scripted, so the loop's decisions can be read back.
struct ScriptedUi {
    events: Mutex<Vec<String>>,
    stops: Mutex<VecDeque<bool>>,
    confirms: Mutex<VecDeque<bool>>,
}

impl ScriptedUi {
    fn new(stops: &[bool], confirms: &[bool]) -> Self {
        Self {
            events: Mutex::new(Vec::new()),
            stops: Mutex::new(stops.iter().copied().collect()),
            confirms: Mutex::new(confirms.iter().copied().collect()),
        }
    }

    fn events(&self) -> Vec<String> {
        self.events
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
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
            .unwrap_or_else(|error| error.into_inner())
            .push(format!("confirm {title} {message}"));
        self.confirms
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .pop_front()
            .unwrap_or(false)
    }

    async fn connection_error(&self, _server_url: &str, _message: &str) -> ConnectionChoice {
        ConnectionChoice::Close
    }

    async fn search_models(&self, _search: Arc<ModelSearch>) -> Option<String> {
        None
    }

    fn show_status(&self, _title: &str, _message: &str) {}

    async fn progress(&self, _state: &ProgressState) {
        self.events
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push("progress".to_owned());
        let stop = self
            .stops
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .pop_front()
            .unwrap_or(false);
        if !stop {
            // The view resolves `progress()` only when the user presses the stop key.
            std::future::pending::<()>().await;
        }
    }

    fn update_progress(&self, state: &ProgressState) {
        self.events
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push(format!("update {}", state.message));
    }
}

/// The strings every case runs with, the suite's `options`.
fn options() -> RunOptions {
    RunOptions {
        title: "Loading model".to_owned(),
        model: "qwen".to_owned(),
        initial_message: "Starting…".to_owned(),
        cancel_title: "Stop loading?".to_owned(),
        cancel_message: "qwen".to_owned(),
    }
}

/// Waits until the signal is set, which is what a real load does before rejecting.
async fn wait_for_abort(signal: &dpi_ai_core::CancelToken) {
    while !signal.is_cancelled() {
        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
    }
}

/// The scripted answers and the operation each fixture case ran.
fn script_of(name: &str) -> (&'static [bool], &'static [bool]) {
    match name {
        "stopped" => (&[true], &[true]),
        "declined" => (&[true], &[false]),
        _ => (&[], &[]),
    }
}

#[tokio::test]
async fn every_progress_run_matches_the_original() {
    let data: Value = serde_json::from_str(FIXTURE).expect("the llama fixture parses");
    for case in data["progress"].as_array().expect("progress cases") {
        let name = case["name"].as_str().expect("a name");
        let (stops, confirms) = script_of(name);
        let ui = Arc::new(ScriptedUi::new(stops, confirms));
        let rendered: Arc<dyn LlamaUi> = Arc::clone(&ui) as Arc<dyn LlamaUi>;
        let cancelled = Arc::new(Mutex::new(false));
        let marker = Arc::clone(&cancelled);
        let cancel = move || {
            Box::pin(async move {
                *marker.lock().unwrap_or_else(|error| error.into_inner()) = true;
            }) as Pin<Box<dyn std::future::Future<Output = ()> + Send>>
        };

        let outcome = match name {
            "settles" => {
                run_with_progress(
                    Arc::clone(&rendered),
                    options(),
                    |_signal, update| {
                        Box::pin(async move {
                            update(LlamaProgress {
                                message: "half".to_owned(),
                                ratio: Some(0.5),
                                detail: None,
                            });
                            Ok(7u32)
                        })
                    },
                    cancel,
                )
                .await
            }
            "stopped" => {
                run_with_progress(
                    Arc::clone(&rendered),
                    options(),
                    |signal, _update| {
                        Box::pin(async move {
                            wait_for_abort(&signal).await;
                            Err(LlamaError::Cancelled)
                        })
                    },
                    cancel,
                )
                .await
            }
            "declined" => {
                run_with_progress(
                    Arc::clone(&rendered),
                    options(),
                    |_signal, _update| {
                        Box::pin(async move {
                            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                            Ok(3u32)
                        })
                    },
                    cancel,
                )
                .await
            }
            "fails" => {
                run_with_progress(
                    Arc::clone(&rendered),
                    options(),
                    |_signal, _update| Box::pin(async move { Err(LlamaError::InvalidCatalog) }),
                    cancel,
                )
                .await
            }
            other => panic!("unknown case {other}"),
        };

        assert_eq!(
            ui.events(),
            case["events"]
                .as_array()
                .expect("events")
                .iter()
                .map(|event| event.as_str().unwrap_or_default().to_owned())
                .collect::<Vec<_>>(),
            "progress / {name} events"
        );
        let expected = &case["outcome"];
        match expected["error"].as_str() {
            Some(message) => {
                let error = outcome.expect_err("the run failed");
                assert_eq!(error.to_string(), message, "progress / {name} error");
            }
            None => {
                let outcome = outcome.expect("the run succeeded");
                if expected["cancelled"].as_bool() == Some(true) {
                    assert_eq!(outcome, RunOutcome::Cancelled, "progress / {name}");
                } else {
                    let value = expected["value"].as_u64().expect("a value") as u32;
                    assert_eq!(outcome, RunOutcome::Completed(value), "progress / {name}");
                }
                assert_eq!(
                    *cancelled.lock().unwrap_or_else(|error| error.into_inner()),
                    expected["cancelledFlag"].as_bool().unwrap_or(false),
                    "progress / {name} cancel flag"
                );
            }
        }
    }
}

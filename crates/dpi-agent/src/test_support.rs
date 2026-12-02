// Builders the crate's own tests and doctests share.
//
// The original's tests build a faux model, a faux assistant message and a user message inline in
// every file. Here they are in one place, behind `#[cfg(any(test, doctest))]`, so a test says what it
// is about rather than what a message looks like.
//
// This module is not part of the public API: the oracle drives the real loop from recorded JSON, so
// nothing outside the crate needs a faux model.

use dpi_ai_core::{
    Api, AssistantMessage, Extra, JsNumber, Model, ModelCost, ModelInputModality, ProviderId,
    StopReason,
};

/// The faux model every test uses: a plain text model on the `faux` transport.
#[must_use]
pub fn model() -> Model {
    Model {
        model_type: None,
        id: "mock".to_string(),
        name: "mock".to_string(),
        api: Api::from("openai-responses"),
        provider: ProviderId::from("openai"),
        base_url: "https://example.invalid".to_string(),
        input: vec![ModelInputModality::Text],
        input_limits: None,
        cost: ModelCost::default(),
        headers: None,
        reasoning: false,
        thinking_level_map: None,
        prompt_cache: None,
        context_window: JsNumber::new(8192.0),
        max_tokens: JsNumber::new(2048.0),
        sampling_params: None,
        sampling_params_by_thinking_level: None,
        compat: None,
        extra: Extra::new(),
    }
}

/// A pending assistant message on the faux transport.
#[must_use]
pub fn assistant(api: &Api, provider: &ProviderId, timestamp: f64) -> AssistantMessage {
    AssistantMessage::pending(
        api.clone(),
        provider.clone(),
        "mock",
        JsNumber::new(timestamp),
    )
}

/// An assistant message with one text block, stopped.
#[must_use]
pub fn assistant_text(text: &str, api: &Api, provider: &ProviderId) -> AssistantMessage {
    let mut message = assistant(api, provider, 1.0);
    message.content = vec![dpi_ai_core::TextContent::new(text).into()];
    message.stop_reason = StopReason::Stop;
    message.duration_ms = Some(JsNumber::new(0.0));
    message
}

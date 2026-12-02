// OpenCode's per-conversation routing header: `providers/opencode-headers.ts`.
//
// `withOpenCodeSessionHeader` wraps every api of the `opencode` provider so a request carrying a
// `sessionId` also carries `x-opencode-session`. Two rules are the contract:
//
//   * A session is required: no `sessionId`, no header.
//   * A caller-supplied header wins: if the composed headers already name the header (in any
//     spelling), the wrapper leaves them untouched rather than overwriting the caller's value.
//
// The original reads the session id from the request options, so this reads it back out of the
// composed provider options - the field a caller's `sessionId` survives in after `applyAuth`'s
// composition. The facade's own `applyAuth` also adds the header from `CallerOptions.session_id`;
// both paths agree because this wrapper skips a header the facade already set.

use std::sync::Arc;

use dpi_ai_core::json::JsonValue;

use crate::apply_auth::ComposedRequest;
use crate::provider_registry::{ProviderStreams, StreamMember};

/// The header OpenCode reads for routing.
pub const OPENCODE_SESSION_HEADER: &str = "x-opencode-session";

/// `withOpenCodeSessionHeader`: both members add the header before dispatch.
#[must_use]
pub fn with_opencode_session_header(streams: Arc<ProviderStreams>) -> Arc<ProviderStreams> {
    let full = Arc::clone(&streams);
    let simple = Arc::clone(&streams);
    let stream: StreamMember = Arc::new(move |model, transcript, composed| {
        (full.stream)(model, transcript, with_session_header(composed))
    });
    let stream_simple: StreamMember = Arc::new(move |model, transcript, composed| {
        (simple.stream_simple)(model, transcript, with_session_header(composed))
    });
    Arc::new(ProviderStreams {
        stream,
        stream_simple,
    })
}

/// `withSessionHeader`: add the session header when the options carry a session id and do not
/// already name it.
fn with_session_header(mut composed: ComposedRequest) -> ComposedRequest {
    let Some(session_id) = composed
        .provider_options
        .as_ref()
        .and_then(|options| options.get("sessionId"))
        .and_then(JsonValue::as_str)
        .filter(|session_id| !session_id.is_empty())
    else {
        return composed;
    };
    if has_header(composed.headers.as_ref(), OPENCODE_SESSION_HEADER) {
        return composed;
    }
    let mut headers = composed.headers.unwrap_or_default();
    headers.insert(
        OPENCODE_SESSION_HEADER.to_string(),
        Some(session_id.to_string()),
    );
    composed.headers = Some(headers);
    composed
}

/// `hasHeader`: a case-insensitive name lookup, matching `Object.keys(...).some`.
fn has_header(headers: Option<&dpi_ai_core::ProviderHeaders>, name: &str) -> bool {
    headers.is_some_and(|headers| {
        headers
            .keys()
            .any(|candidate| candidate.eq_ignore_ascii_case(name))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use dpi_ai_core::json::JsonObject;

    fn composed_with(session_id: Option<&str>, header: Option<&str>) -> ComposedRequest {
        let mut options = JsonObject::new();
        if let Some(session_id) = session_id {
            options.insert("sessionId", JsonValue::from(session_id));
        }
        let headers = header.map(|value| {
            let mut headers = dpi_ai_core::ProviderHeaders::default();
            headers.insert(OPENCODE_SESSION_HEADER.to_string(), Some(value.to_string()));
            headers
        });
        ComposedRequest {
            model: model(),
            api_key: None,
            headers,
            env: None,
            identity: None,
            provider_options: Some(options),
        }
    }

    fn model() -> dpi_ai_core::AnyModel {
        let text = r#"{"id":"m","name":"m","api":"openai-completions","provider":"opencode",
            "baseUrl":"https://opencode.ai/zen/v1","input":["text"],"reasoning":false,
            "cost":{"input":1,"output":2,"cacheRead":0.1,"cacheWrite":0},
            "contextWindow":8000,"maxTokens":1000}"#;
        dpi_ai_core::AnyModel::Chat(serde_json::from_str(text).expect("model parses"))
    }

    fn record(seen: Arc<std::sync::Mutex<Option<ComposedRequest>>>) -> Arc<ProviderStreams> {
        let member: StreamMember = Arc::new(move |model, _, composed| {
            *seen.lock().expect("not poisoned") = Some(composed);
            crate::lazy_stream::lazy_stream(
                model,
                || async { Err(crate::lazy::ThrownValue::Message("recorded".to_string())) },
                None,
                None,
                || 0.0,
            )
        });
        Arc::new(ProviderStreams {
            stream: Arc::clone(&member),
            stream_simple: member,
        })
    }

    #[tokio::test]
    async fn a_session_id_becomes_the_header() {
        let seen = Arc::new(std::sync::Mutex::new(None));
        let wrapped = with_opencode_session_header(record(Arc::clone(&seen)));
        let transcript = dpi_ai_core::TranscriptContext {
            messages: Vec::new(),
            extra: Default::default(),
        };
        let model = model();
        let model = match &model {
            dpi_ai_core::AnyModel::Chat(chat) => chat.clone(),
            _ => panic!("chat"),
        };
        let _ = (wrapped.stream)(&model, &transcript, composed_with(Some("s1"), None));
        let composed = seen.lock().expect("not poisoned").take().expect("ran");
        assert_eq!(
            composed
                .headers
                .as_ref()
                .and_then(|headers| headers.get(OPENCODE_SESSION_HEADER))
                .and_then(Option::as_deref),
            Some("s1")
        );
    }

    #[test]
    fn a_caller_header_wins_and_no_session_adds_nothing() {
        assert!(
            with_session_header(composed_with(None, None))
                .headers
                .is_none()
        );
        let kept = with_session_header(composed_with(Some("s1"), Some("caller")));
        assert_eq!(
            kept.headers
                .as_ref()
                .and_then(|headers| headers.get(OPENCODE_SESSION_HEADER))
                .and_then(Option::as_deref),
            Some("caller")
        );
    }
}

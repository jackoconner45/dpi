// Request construction for the Codex adapter: `buildRequestBody`, `buildSSEHeaders`,
// `buildWebSocketHeaders`, `extractAccountId` and the effort helpers in
// `api/openai-codex-responses.ts`.
//
// This adapter does not go through the `openai` SDK, so everything the SDK would have done is here
// and nothing is inherited: the URL (</codex/responses> appended to the base), the header set (no
// `x-stainless-*`), the account id read out of the ChatGPT JWT, and the body itself.
//
// Three details are the ones a re-derivation gets wrong:
//
//   * **The body's member order is the original's object literal**, with the optional members
//     appended in the order the `if`s appear. It reaches the wire as `JSON.stringify` text, so the
//     order is compared byte for byte.
//   * **`text.verbosity` and `include` are always present.** A caller that sets no verbosity sends
//     `"low"`, not nothing.
//   * **`prompt_cache_key` is the *clamped* session id, and it is absent when `cacheRetention` is
//     `none`** - which also removes the two affinity headers, because they carry the same id.

use std::collections::HashMap;

use dpi_ai_core::json::{JsonObject, JsonValue};
use dpi_ai_core::provider_options::{CodexReasoningEffort, CodexToolChoice, TextVerbosity};
use dpi_ai_core::{
    Context, JsNumber, Model, OpenAICodexResponsesOptions, Runtime, TranscriptContext,
    model::CacheRetention,
};

use crate::codex::errors::CodexError;
use crate::codex_retry::{resolve_codex_url, resolve_codex_websocket_url};
use crate::constrained_sampling::create_grammar_tool_input_properties;
use crate::headers::Headers;
use crate::identity::{get_identity_headers, target_of};
use crate::openai_prompt_cache::clamp_openai_prompt_cache_key;
use crate::openai_responses::{
    PromptOptions, ToolOptions, convert_responses_tools, prepare_responses_prompt,
    reasoning_summary_name, service_tier_name,
};
use crate::uuid::uuidv7_at;

/// `JWT_CLAIM_PATH`: where the ChatGPT account id lives in an access token's payload.
pub const JWT_CLAIM_PATH: &str = "https://api.openai.com/auth";

/// `OPENAI_BETA_RESPONSES_WEBSOCKETS`: the `openai-beta` value the socket transport negotiates.
pub const OPENAI_BETA_RESPONSES_WEBSOCKETS: &str = "responses_websockets=2026-02-06";

/// `MIN_OUTPUT_TOKENS`: the Responses API rejects a smaller `max_output_tokens`.
pub const MIN_OUTPUT_TOKENS: f64 = 16.0;

/// Everything one Codex request needs, built once and used by both transports.
pub(crate) struct CodexRequestParts {
    /// The body before `JSON.stringify`, so `onPayload` can replace it.
    pub body: JsonObject,
    /// The SSE request's URL.
    pub url: String,
    /// The WebSocket URL: the same path with a `ws`/`wss` scheme.
    pub websocket_url: String,
    /// The SSE header set, before the `content-encoding` member compression adds.
    pub sse_headers: Headers,
    /// The WebSocket header set: no `accept`/`content-type`, and a different `openai-beta`.
    pub websocket_headers: Headers,
    /// The clamped session id, which is also the SSE affinity id.
    pub cache_session_id: Option<String>,
    /// The account id the JWT carried, which is also the WebSocket cache key.
    pub account_id: String,
}

/// Builds one request: the body, both header sets and both URLs.
pub(crate) fn prepare_request(
    model: &Model,
    context: &Context,
    options: Option<&OpenAICodexResponsesOptions>,
    runtime: Option<&Runtime>,
    clock: crate::clock::Clock,
    configuration_update_effort: Option<&str>,
) -> Result<CodexRequestParts, CodexError> {
    let api_key = options
        .and_then(|options| options.api_key.clone())
        .ok_or_else(|| {
            CodexError::Message(format!(
                "No API key for provider: {}",
                model.provider.as_str()
            ))
        })?;
    let account_id = extract_account_id(&api_key)?;
    let normalized = dpi_ai_core::transcript::resolve_transcript(
        &TranscriptContext::normalize(context.clone()),
        Some(compat_flag(model, "supportsMidConvoSystemMessages", false)),
    );
    let grammar_tool_input_properties = create_grammar_tool_input_properties(
        &dpi_ai_core::transcript::get_declared_tools(&normalized.messages),
        compat_flag(model, "supportsOpenAIGrammarTools", false),
    );
    let cache_session_id =
        if options.and_then(|options| options.cache_retention) == Some(CacheRetention::None) {
            None
        } else {
            options.and_then(|options| options.session_id.as_deref())
        };
    let codex_session_id = clamp_openai_prompt_cache_key(cache_session_id);
    let body = build_request_body(
        model,
        &normalized,
        options,
        codex_session_id.as_deref(),
        &grammar_tool_input_properties,
        configuration_update_effort,
        clock.clone(),
    )?;

    // An absent session id has no affinity to carry, so the socket request id is a fresh one.
    let websocket_request_id = match &codex_session_id {
        Some(id) => id.clone(),
        None => {
            uuidv7_at(clock.now_ms()).map_err(|error| CodexError::Message(error.to_string()))?
        }
    };
    // Codex expects an originator on every request; it is not attribution.
    let mut identity_headers = dpi_ai_core::json::OrderedMap::new();
    identity_headers.insert("originator", "dpi".to_string());
    for (name, value) in get_identity_headers(
        &target_of(model.provider.as_str(), &model.base_url),
        options.and_then(|options| options.identity.as_ref()),
        runtime,
    )
    .iter()
    {
        identity_headers.insert(name, value.clone());
    }

    Ok(CodexRequestParts {
        body,
        url: resolve_codex_url(Some(&model.base_url)),
        websocket_url: resolve_codex_websocket_url(Some(&model.base_url)),
        sse_headers: build_sse_headers(
            &identity_headers,
            model,
            options,
            &account_id,
            &api_key,
            codex_session_id.as_deref(),
        ),
        websocket_headers: build_websocket_headers(
            &identity_headers,
            model,
            options,
            &account_id,
            &api_key,
            &websocket_request_id,
        ),
        cache_session_id: codex_session_id,
        account_id,
    })
}

/// `buildRequestBody`.
fn build_request_body(
    model: &Model,
    context: &TranscriptContext,
    options: Option<&OpenAICodexResponsesOptions>,
    cache_session_id: Option<&str>,
    grammar_tool_input_properties: &HashMap<String, String>,
    configuration_update_effort: Option<&str>,
    clock: crate::clock::Clock,
) -> Result<JsonObject, CodexError> {
    let supports_strict_mode = compat_flag(model, "supportsStrictMode", true);
    let supports_open_ai_grammar_tools = compat_flag(model, "supportsOpenAIGrammarTools", false);
    let tool_options = ToolOptions {
        strict: Some(None),
        supports_strict_mode,
        supports_open_ai_grammar_tools,
        tool_search_result: false,
    };
    // The system prompt stays in a leading developer item, not top-level instructions: GPT-6.2+
    // appends instructions after input, which prevents cache reuse across turns. The initial effort
    // is pinned through `effortBaseline: "initial"` for the same reason.
    let prepared = prepare_responses_prompt(
        model,
        context,
        &PromptOptions {
            grammar_tool_input_properties,
            supports_mid_convo_system_messages: compat_flag(
                model,
                "supportsMidConvoSystemMessages",
                false,
            ),
            supports_additional_tools: compat_flag(model, "supportsAdditionalTools", false),
            supports_tool_search: compat_flag(model, "supportsToolSearch", false),
            tool_options,
            configuration_update_effort,
            effort_baseline_initial: true,
        },
        clock,
    )
    .map_err(CodexError::Protocol)?;
    let request_tools = convert_responses_tools(&prepared.request_tools, tool_options)
        .map_err(CodexError::Protocol)?;

    let mut body = JsonObject::new();
    body.insert("model", JsonValue::from(model.id.clone()));
    body.insert("store", JsonValue::from(false));
    body.insert("stream", JsonValue::from(true));
    body.insert("input", JsonValue::Array(prepared.input));
    let mut text = JsonObject::new();
    text.insert(
        "verbosity",
        JsonValue::from(
            options
                .and_then(|options| options.text_verbosity)
                .map_or("low", text_verbosity_name),
        ),
    );
    body.insert("text", JsonValue::Object(text));
    body.insert(
        "include",
        JsonValue::Array(vec![JsonValue::from("reasoning.encrypted_content")]),
    );
    if let Some(cache_session_id) = cache_session_id {
        body.insert("prompt_cache_key", JsonValue::from(cache_session_id));
    }
    body.insert(
        "tool_choice",
        JsonValue::from(
            options
                .and_then(|options| options.tool_choice)
                .map_or("auto", codex_tool_choice_name),
        ),
    );
    body.insert("parallel_tool_calls", JsonValue::from(true));

    // `if (options?.maxTokens && ...)`: zero and NaN are falsy in JavaScript, so a caller that asks
    // for zero tokens sends no cap at all rather than the 16-token floor.
    if let Some(max_tokens) = options
        .and_then(|options| options.max_tokens)
        .filter(|max_tokens| max_tokens.get() != 0.0 && !max_tokens.get().is_nan())
        .filter(|_| compat_flag(model, "supportsMaxOutputTokens", true))
    {
        body.insert(
            "max_output_tokens",
            JsonValue::Number(min_output_tokens(max_tokens)),
        );
    }
    if let Some(temperature) = options.and_then(|options| options.temperature) {
        body.insert("temperature", JsonValue::Number(temperature));
    }
    // `serviceTier !== undefined` sends the member *including* an explicit null, which is a value a
    // caller can ask for; only an absent option leaves the member out.
    if let Some(service_tier) = options.and_then(|options| options.service_tier) {
        body.insert(
            "service_tier",
            match service_tier {
                Some(tier) => JsonValue::from(service_tier_name(tier)),
                None => JsonValue::Null,
            },
        );
    }
    if !request_tools.is_empty() {
        body.insert("tools", JsonValue::Array(request_tools));
    }

    match options.and_then(|options| options.reasoning_effort) {
        Some(requested) => {
            let effort = prepared
                .request_effort_baseline
                .or_else(|| resolve_reasoning_effort(model, requested));
            if let Some(effort) = effort {
                let mut reasoning = JsonObject::new();
                reasoning.insert("effort", JsonValue::from(effort));
                reasoning.insert("summary", JsonValue::from(reasoning_summary_of(options)));
                body.insert("reasoning", JsonValue::Object(reasoning));
            }
        }
        None => {
            if model.reasoning && !off_level_is_null(model) {
                let mut reasoning = JsonObject::new();
                reasoning.insert(
                    "effort",
                    JsonValue::from(off_level(model).unwrap_or_else(|| "none".to_string())),
                );
                body.insert("reasoning", JsonValue::Object(reasoning));
            }
        }
    }
    Ok(body)
}

/// `options.reasoningSummary ?? "auto"`, with `null` also meaning `"auto"`.
fn reasoning_summary_of(options: Option<&OpenAICodexResponsesOptions>) -> &'static str {
    match options
        .and_then(|options| options.reasoning_summary)
        .flatten()
    {
        Some(setting) => reasoning_summary_name(setting),
        None => "auto",
    }
}

/// `getConfigurationUpdateEffort`: the effort recorded on the message and sent in
/// `configuration_update` items, when the model takes them at all.
pub(crate) fn configuration_update_effort(
    model: &Model,
    options: Option<&OpenAICodexResponsesOptions>,
) -> Option<String> {
    if !compat_flag(model, "supportsMidConvoEffort", false) {
        return None;
    }
    let requested = options.and_then(|options| options.reasoning_effort)?;
    resolve_reasoning_effort(model, requested)
}

/// `resolveReasoningEffort`: the provider-native effort for a requested level.
///
/// `None` means the model takes no reasoning field for it: an explicit `null` in
/// `thinkingLevelMap.off`.
#[must_use]
pub(crate) fn resolve_reasoning_effort(
    model: &Model,
    requested: CodexReasoningEffort,
) -> Option<String> {
    if requested == CodexReasoningEffort::None {
        return match model.thinking_level_map.as_ref() {
            Some(map) => map.off.clone().unwrap_or_else(|| Some("none".to_string())),
            None => Some("none".to_string()),
        };
    }
    model_level_value(model, requested).or_else(|| Some(effort_name(requested).to_string()))
}

/// The wire name of an effort: the variant name, which is what the original's union spells.
fn effort_name(effort: CodexReasoningEffort) -> &'static str {
    match effort {
        CodexReasoningEffort::None => "none",
        CodexReasoningEffort::Minimal => "minimal",
        CodexReasoningEffort::Low => "low",
        CodexReasoningEffort::Medium => "medium",
        CodexReasoningEffort::High => "high",
        CodexReasoningEffort::Xhigh => "xhigh",
        CodexReasoningEffort::Max => "max",
    }
}

/// `model.thinkingLevelMap?.[effort]`, ignoring an explicit `null` entry.
fn model_level_value(model: &Model, level: CodexReasoningEffort) -> Option<String> {
    let map = model.thinking_level_map.as_ref()?;
    let slot = match level {
        CodexReasoningEffort::None => &map.off,
        CodexReasoningEffort::Minimal => &map.minimal,
        CodexReasoningEffort::Low => &map.low,
        CodexReasoningEffort::Medium => &map.medium,
        CodexReasoningEffort::High => &map.high,
        CodexReasoningEffort::Xhigh => &map.xhigh,
        CodexReasoningEffort::Max => &map.max,
    };
    slot.clone().flatten()
}

/// `model.thinkingLevelMap?.off === null`: an explicit null, not an absent entry.
fn off_level_is_null(model: &Model) -> bool {
    model
        .thinking_level_map
        .as_ref()
        .and_then(|map| map.off.as_ref())
        .is_some_and(Option::is_none)
}

/// `model.thinkingLevelMap?.off`, when it names a value.
fn off_level(model: &Model) -> Option<String> {
    model
        .thinking_level_map
        .as_ref()
        .and_then(|map| map.off.clone())
        .flatten()
}

/// The wire name of a tool choice.
fn codex_tool_choice_name(choice: CodexToolChoice) -> &'static str {
    match choice {
        CodexToolChoice::Auto => "auto",
        CodexToolChoice::None => "none",
        CodexToolChoice::Required => "required",
    }
}

/// The wire name of a verbosity.
fn text_verbosity_name(verbosity: TextVerbosity) -> &'static str {
    match verbosity {
        TextVerbosity::Low => "low",
        TextVerbosity::Medium => "medium",
        TextVerbosity::High => "high",
    }
}

/// `Math.max(maxTokens, MIN_OUTPUT_TOKENS)`, keeping the number's own text when it is larger.
fn min_output_tokens(max_tokens: JsNumber) -> JsNumber {
    if max_tokens.get() < MIN_OUTPUT_TOKENS {
        JsNumber::from(MIN_OUTPUT_TOKENS as i64)
    } else {
        max_tokens
    }
}

/// `model.compat?.[key] ?? default`.
pub(crate) fn compat_flag(model: &Model, key: &str, fallback: bool) -> bool {
    model
        .compat
        .as_ref()
        .and_then(|compat| compat.get(key))
        .and_then(JsonValue::as_bool)
        .unwrap_or(fallback)
}

/// `extractAccountId`: the ChatGPT account id, out of the token's payload.
///
/// Every failure is the same message, as in the original: a token that is not three dot-separated
/// parts, a payload that is not base64 JSON, and a payload without the claim all fail alike.
pub fn extract_account_id(token: &str) -> Result<String, CodexError> {
    let failure = || CodexError::Message("Failed to extract accountId from token".to_string());
    let parts: Vec<&str> = token.split('.').collect();
    if parts.len() != 3 {
        return Err(failure());
    }
    let payload = base64_decode(parts[1]).ok_or_else(failure)?;
    let text = String::from_utf8(payload).map_err(|_| failure())?;
    let parsed = JsonValue::parse(&text).map_err(|_| failure())?;
    parsed
        .get(JWT_CLAIM_PATH)
        .and_then(|claim| claim.get("chatgpt_account_id"))
        .and_then(JsonValue::as_str)
        .filter(|account| !account.is_empty())
        .map(str::to_string)
        .ok_or_else(failure)
}

/// `atob`: the standard base64 decoder, which tolerates a missing pad and ignores whitespace.
///
/// The url-safe alphabet `atob` rejects stays rejected, because the original's `atob` call is what
/// decides whether a token is readable at all.
fn base64_decode(text: &str) -> Option<Vec<u8>> {
    const STANDARD: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut bits = 0u32;
    let mut count = 0u32;
    let mut bytes = Vec::new();
    for byte in text.bytes() {
        if byte == b'=' {
            break;
        }
        if byte.is_ascii_whitespace() {
            continue;
        }
        let index = STANDARD.iter().position(|candidate| *candidate == byte)?;
        bits = (bits << 6) | (index as u32 & 0x3f);
        count += 6;
        if count >= 8 {
            count -= 8;
            #[allow(clippy::cast_possible_truncation)]
            bytes.push((bits >> count) as u8);
        }
    }
    Some(bytes)
}

/// `buildBaseCodexHeaders`: the defaults, then the model's, then the caller's, then the credential.
fn build_base_codex_headers(
    default_headers: &dpi_ai_core::json::OrderedMap<String>,
    model: &Model,
    options: Option<&OpenAICodexResponsesOptions>,
    account_id: &str,
    token: &str,
) -> Headers {
    let mut headers = Headers::new();
    for (name, value) in default_headers.iter() {
        headers.set(name, value);
    }
    if let Some(model_headers) = model.headers.as_ref() {
        for (name, value) in model_headers.iter_in_property_order() {
            headers.set(name, value);
        }
    }
    if let Some(overrides) = options.and_then(|options| options.headers.as_ref()) {
        for (name, value) in overrides.iter_in_property_order() {
            match value {
                Some(value) => headers.set(name, value),
                None => headers.delete(name),
            }
        }
    }
    headers.set("Authorization", &format!("Bearer {token}"));
    headers.set("chatgpt-account-id", account_id);
    headers
}

/// `buildSSEHeaders`: the JSON/event-stream negotiation, plus the session affinity headers.
fn build_sse_headers(
    default_headers: &dpi_ai_core::json::OrderedMap<String>,
    model: &Model,
    options: Option<&OpenAICodexResponsesOptions>,
    account_id: &str,
    token: &str,
    session_id: Option<&str>,
) -> Headers {
    let mut headers = build_base_codex_headers(default_headers, model, options, account_id, token);
    headers.set("OpenAI-Beta", "responses=experimental");
    headers.set("accept", "text/event-stream");
    headers.set("content-type", "application/json");
    if let Some(session_id) = session_id {
        headers.set("session-id", session_id);
        headers.set("x-client-request-id", session_id);
    }
    headers
}

/// `buildWebSocketHeaders`: the socket negotiation, whose `openai-beta` value differs.
fn build_websocket_headers(
    default_headers: &dpi_ai_core::json::OrderedMap<String>,
    model: &Model,
    options: Option<&OpenAICodexResponsesOptions>,
    account_id: &str,
    token: &str,
    request_id: &str,
) -> Headers {
    let mut headers = build_base_codex_headers(default_headers, model, options, account_id, token);
    headers.delete("accept");
    headers.delete("content-type");
    headers.delete("OpenAI-Beta");
    headers.delete("openai-beta");
    headers.set("OpenAI-Beta", OPENAI_BETA_RESPONSES_WEBSOCKETS);
    headers.set("x-client-request-id", request_id);
    headers.set("session-id", request_id);
    headers
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A ChatGPT access token with the account claim, base64 standard, as the suite records it.
    fn token(account_id: &str) -> String {
        let encode = |text: &str| {
            const ALPHABET: &[u8] =
                b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
            let bytes = text.as_bytes();
            let mut out = String::new();
            for chunk in bytes.chunks(3) {
                let mut buffer = [0u8; 3];
                buffer[..chunk.len()].copy_from_slice(chunk);
                let value = (u32::from(buffer[0]) << 16)
                    | (u32::from(buffer[1]) << 8)
                    | u32::from(buffer[2]);
                for index in 0..4 {
                    if index <= chunk.len() {
                        let shift = 18 - index * 6;
                        out.push(ALPHABET[((value >> shift) & 0x3f) as usize] as char);
                    } else {
                        out.push('=');
                    }
                }
            }
            out
        };
        format!(
            "{}.{}.signature",
            encode(r#"{"alg":"none","typ":"JWT"}"#),
            encode(&format!(
                r#"{{"https://api.openai.com/auth":{{"chatgpt_account_id":"{account_id}"}}}}"#
            ))
        )
    }

    #[test]
    fn the_account_id_comes_out_of_the_claim() {
        assert_eq!(
            extract_account_id(&token("acct_123")).expect("account id"),
            "acct_123"
        );
    }

    #[test]
    fn every_bad_token_fails_with_the_same_message() {
        for bad in ["", "one", "one.two", "a.b.c", "not-a-jwt"] {
            let error = extract_account_id(bad).expect_err("a failure");
            assert_eq!(error.message(), "Failed to extract accountId from token");
        }
        // Three parts, but the payload has no account claim.
        let missing = format!("a.{}.c", base64_encode(r#"{"other":1}"#));
        assert_eq!(
            extract_account_id(&missing)
                .expect_err("a failure")
                .message(),
            "Failed to extract accountId from token"
        );
    }

    fn base64_encode(text: &str) -> String {
        const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let bytes = text.as_bytes();
        let mut out = String::new();
        for chunk in bytes.chunks(3) {
            let mut buffer = [0u8; 3];
            buffer[..chunk.len()].copy_from_slice(chunk);
            let value =
                (u32::from(buffer[0]) << 16) | (u32::from(buffer[1]) << 8) | u32::from(buffer[2]);
            for index in 0..4 {
                if index <= chunk.len() {
                    let shift = 18 - index * 6;
                    out.push(ALPHABET[((value >> shift) & 0x3f) as usize] as char);
                } else {
                    out.push('=');
                }
            }
        }
        out
    }

    #[test]
    fn the_output_cap_is_raised_to_the_floor() {
        assert_eq!(min_output_tokens(JsNumber::from(5)).get(), 16.0);
        assert_eq!(min_output_tokens(JsNumber::from(4096)).get(), 4096.0);
        assert_eq!(min_output_tokens(JsNumber::from(16)).get(), 16.0);
    }

    #[test]
    fn an_effort_maps_through_the_thinking_level_map() {
        let mut model: Model = serde_json::from_str(
            r#"{"id":"m","name":"M","api":"openai-codex-responses","provider":"openai-codex","baseUrl":"u","input":[],"cost":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0},"reasoning":true,"contextWindow":1,"maxTokens":1,"thinkingLevelMap":{"low":"low-x","off":null}}"#,
        )
        .expect("model");
        assert_eq!(
            resolve_reasoning_effort(&model, CodexReasoningEffort::Low),
            Some("low-x".to_string())
        );
        assert_eq!(
            resolve_reasoning_effort(&model, CodexReasoningEffort::High),
            Some("high".to_string())
        );
        // An explicit `null` off entry means the request carries no reasoning field for `none`.
        assert_eq!(
            resolve_reasoning_effort(&model, CodexReasoningEffort::None),
            None
        );
        model.thinking_level_map = None;
        assert_eq!(
            resolve_reasoning_effort(&model, CodexReasoningEffort::None),
            Some("none".to_string())
        );
    }

    #[test]
    fn a_strict_mode_default_of_true_differs_from_the_plain_adapter() {
        let model: Model = serde_json::from_str(
            r#"{"id":"m","name":"M","api":"openai-codex-responses","provider":"openai-codex","baseUrl":"u","input":[],"cost":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0},"reasoning":false,"contextWindow":1,"maxTokens":1}"#,
        )
        .expect("model");
        assert!(compat_flag(&model, "supportsStrictMode", true));
        assert!(compat_flag(&model, "supportsMaxOutputTokens", true));
        assert!(!compat_flag(&model, "supportsAdditionalTools", false));
    }
}

// Bedrock's model-capability predicates, stop-reason mapping and error formatting:
// `api/bedrock-converse-stream.ts`.
//
// An important correction to how this adapter was scoped: it has **no** hand-written binary
// event-stream decoder. The AWS SDK owns transport, SigV4 signing, retries and `vnd.amazon.eventstream`
// framing; the adapter loops over SDK-decoded `for await (const item of response.stream)` items and
// maps them. So there is no framing to port, and a port of this file is adapter logic plus the SDK
// call, not a codec.
//
// Verified against the original by extracting the real function bodies from the TypeScript and
// evaluating them, rather than re-typing the logic - re-typing would only test my own reading. The
// measured table:
//
//     id                                          adaptive  xhigh   binding
//     anthropic.claude-opus-4-6-v1:0              true      false   false
//     anthropic.claude-opus-4-7-v1:0              true      true    true
//     anthropic.claude-opus-4-8-v1:0              true      true    true
//     anthropic.claude-opus-5-v1:0                true      true    true
//     anthropic.claude-sonnet-4-6-v1:0            true      false   false
//     anthropic.claude-sonnet-5-v1:0              true      true    true
//     anthropic.claude-haiku-5-v1:0               true      true    true
//     anthropic.claude-fable-5-v1:0               true      true    true
//     anthropic.claude-3-5-sonnet-20241022-v2:0   false     false   false
//     amazon.nova-pro-v1:0                        false     false   false
//
// The 4.6 pair is the trap: it accepts adaptive thinking but **rejects** `thinking.block_binding`
// with "Extra inputs are not permitted", and rejects native `xhigh`, which is why the three
// predicates are separate lists rather than one capability flag.
//
// The match candidates matter too: a model id and name are lowercased, and each is also tried with
// every run of whitespace, `_`, `.` and `:` collapsed to a dash. So `opus_4_6.with:separators` is
// matched as `opus-4-6-with-separators` as well as verbatim, which is how a catalog id with
// separators still finds its capability.

/// The suffixes that accept `thinking.adaptive`.
const ADAPTIVE_SUFFIXES: &[&str] = &[
    "opus-4-6",
    "opus-4-7",
    "opus-4-8",
    "opus-5",
    "sonnet-4-6",
    "sonnet-5",
    "haiku-5",
    "fable-5",
];

/// The suffixes that accept a native `xhigh` effort. Opus 4.6 and Sonnet 4.6 reject it.
const NATIVE_XHIGH_SUFFIXES: &[&str] = &[
    "opus-4-7", "opus-4-8", "opus-5", "sonnet-5", "haiku-5", "fable-5",
];

/// The suffixes that accept `thinking.block_binding`. Opus 4.6 and Sonnet 4.6 reject it with
/// "thinking.adaptive.block_binding: Extra inputs are not permitted", so it is a narrower list than
/// [`ADAPTIVE_SUFFIXES`] rather than the same one.
const BLOCK_BINDING_SUFFIXES: &[&str] = &[
    "opus-4-7", "opus-4-8", "opus-5", "sonnet-5", "haiku-5", "fable-5",
];

/// `getModelMatchCandidates`: the id and name, lowercased, each also with separators collapsed.
///
/// The original's regex is `[\s_.:]+`, replaced by a single dash per run.
#[must_use]
pub fn model_match_candidates(model_id: &str, model_name: Option<&str>) -> Vec<String> {
    let values = match model_name {
        Some(name) => vec![model_id, name],
        None => vec![model_id],
    };
    let mut candidates = Vec::with_capacity(values.len() * 2);
    for value in values {
        let lower = value.to_lowercase();
        candidates.push(lower.clone());
        candidates.push(collapse_separators(&lower));
    }
    candidates
}

/// `lower.replace(/[\s_.:]+/g, "-")`.
fn collapse_separators(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut in_run = false;
    for character in value.chars() {
        if character.is_whitespace() || matches!(character, '_' | '.' | ':') {
            if !in_run {
                out.push('-');
                in_run = true;
            }
        } else {
            out.push(character);
            in_run = false;
        }
    }
    out
}

/// Whether any candidate contains one of `suffixes`.
fn any_candidate_contains(model_id: &str, model_name: Option<&str>, suffixes: &[&str]) -> bool {
    model_match_candidates(model_id, model_name)
        .iter()
        .any(|candidate| suffixes.iter().any(|suffix| candidate.contains(suffix)))
}

/// `supportsAdaptiveThinking`.
#[must_use]
pub fn supports_adaptive_thinking(model_id: &str, model_name: Option<&str>) -> bool {
    any_candidate_contains(model_id, model_name, ADAPTIVE_SUFFIXES)
}

/// `supportsNativeXhighEffort`.
#[must_use]
pub fn supports_native_xhigh_effort(model_id: &str, model_name: Option<&str>) -> bool {
    any_candidate_contains(model_id, model_name, NATIVE_XHIGH_SUFFIXES)
}

/// `supportsThinkingBlockBinding`.
#[must_use]
pub fn supports_thinking_block_binding(model_id: &str, model_name: Option<&str>) -> bool {
    any_candidate_contains(model_id, model_name, BLOCK_BINDING_SUFFIXES)
}

/// `mapStopReason`: Bedrock's reason as this crate's stop reason.
///
/// An unrecognised reason becomes an error naming it, which is what lets a caller see a
/// `guardrail_intervened` rather than a silent `stop`.
#[must_use]
pub fn map_stop_reason(reason: Option<&str>) -> (dpi_ai_core::StopReason, Option<String>) {
    use dpi_ai_core::StopReason;
    match reason {
        Some("end_turn" | "stop_sequence") => (StopReason::Stop, None),
        Some("max_tokens" | "model_context_window_exceeded") => (StopReason::Length, None),
        Some("tool_use") => (StopReason::ToolUse, None),
        Some(other) => (
            StopReason::Error,
            Some(format!("Provider stopped with: {other}")),
        ),
        None => (StopReason::Error, None),
    }
}

/// `BEDROCK_ERROR_PREFIXES`: the modeled exception name as a readable prefix.
const BEDROCK_ERROR_PREFIXES: &[(&str, &str)] = &[
    ("InternalServerException", "Internal server error"),
    ("ModelStreamErrorException", "Model stream error"),
    ("ValidationException", "Validation error"),
    ("ThrottlingException", "Throttling error"),
    ("ServiceUnavailableException", "Service unavailable"),
];

/// `BEDROCK_DATA_RETENTION_DOCS_URL`: where a rejected retention mode is explained.
pub const DATA_RETENTION_DOCS_URL: &str =
    "https://docs.aws.amazon.com/bedrock/latest/userguide/data-retention.html";

/// `formatBedrockError`'s prefix lookup.
///
/// `error_name` is the SDK exception's `name`; a name that is not one of the modeled five is used
/// as its own prefix. That is why a `ThrottlingException` reads "Throttling error: …" while an
/// unmodeled name passes through unchanged.
#[must_use]
pub fn error_prefix(error_name: &str) -> &str {
    BEDROCK_ERROR_PREFIXES
        .iter()
        .find(|(name, _)| *name == error_name)
        .map_or(error_name, |(_, prefix)| prefix)
}

/// Whether a message is about a rejected data-retention mode, which gets the documentation hint.
#[must_use]
pub fn mentions_data_retention(core: &str) -> bool {
    core.to_lowercase().contains("data retention mode")
}

/// `formatBedrockError`: the prefixed line, with the retention hint when it applies.
///
/// `core` is what the original composes before prefixing: the raw body with its status when the SDK
/// did not fold it into the message, otherwise the message. That composition is the caller's, since
/// it depends on how the failure arrived.
#[must_use]
pub fn format_bedrock_error(error_name: &str, core: &str) -> String {
    let hint = if mentions_data_retention(core) {
        format!(" See {DATA_RETENTION_DOCS_URL} for supported data retention modes.")
    } else {
        String::new()
    };
    format!("{}: {core}{hint}", error_prefix(error_name))
}

#[cfg(test)]
mod tests {
    use super::*;
    use dpi_ai_core::StopReason;

    /// Every row of the measured table, so a wrong list shows up as a named failure.
    #[test]
    fn the_measured_capability_table() {
        let table: &[(&str, bool, bool, bool)] = &[
            ("anthropic.claude-opus-4-6-v1:0", true, false, false),
            ("anthropic.claude-opus-4-7-v1:0", true, true, true),
            ("anthropic.claude-opus-4-8-v1:0", true, true, true),
            ("anthropic.claude-opus-5-v1:0", true, true, true),
            ("anthropic.claude-sonnet-4-6-v1:0", true, false, false),
            ("anthropic.claude-sonnet-5-v1:0", true, true, true),
            ("anthropic.claude-haiku-5-v1:0", true, true, true),
            ("anthropic.claude-fable-5-v1:0", true, true, true),
            (
                "anthropic.claude-3-5-sonnet-20241022-v2:0",
                false,
                false,
                false,
            ),
            ("amazon.nova-pro-v1:0", false, false, false),
        ];
        for (id, adaptive, xhigh, binding) in table {
            assert_eq!(
                supports_adaptive_thinking(id, Some("Some Name")),
                *adaptive,
                "adaptive for {id}"
            );
            assert_eq!(
                supports_native_xhigh_effort(id, Some("Some Name")),
                *xhigh,
                "xhigh for {id}"
            );
            assert_eq!(
                supports_thinking_block_binding(id, Some("Some Name")),
                *binding,
                "binding for {id}"
            );
        }
    }

    /// The 4.6 pair accepts adaptive thinking but neither `xhigh` nor `block_binding`; treating the
    /// three as one capability would send a field those models reject.
    #[test]
    fn the_four_six_pair_rejects_xhigh_and_binding() {
        for id in [
            "anthropic.claude-opus-4-6-v1:0",
            "anthropic.claude-sonnet-4-6-v1:0",
        ] {
            assert!(supports_adaptive_thinking(id, None), "adaptive: {id}");
            assert!(!supports_native_xhigh_effort(id, None), "xhigh: {id}");
            assert!(!supports_thinking_block_binding(id, None), "binding: {id}");
        }
    }

    #[test]
    fn candidates_are_lowercased_and_separators_collapse_per_run() {
        assert_eq!(
            model_match_candidates("opus_4_6.with:separators", None),
            vec![
                "opus_4_6.with:separators".to_string(),
                "opus-4-6-with-separators".to_string(),
            ]
        );
    }

    #[test]
    fn a_run_of_separators_becomes_one_dash() {
        assert_eq!(collapse_separators("a  _.: b"), "a-b");
        assert_eq!(collapse_separators("no-separators"), "no-separators");
    }

    #[test]
    fn the_name_is_matched_too() {
        assert_eq!(
            model_match_candidates("id", Some("My_Name 1")),
            vec![
                "id".to_string(),
                "id".to_string(),
                "my_name 1".to_string(),
                "my-name-1".to_string(),
            ]
        );
    }

    /// Measured: a separators-and-upper-case id still matches, because the collapsed candidate
    /// carries the suffix.
    #[test]
    fn a_separated_upper_case_id_still_matches() {
        assert!(supports_adaptive_thinking("OPUS-4-6 UPPER", None));
        assert!(supports_adaptive_thinking("opus_4_6.with:separators", None));
        assert!(!supports_native_xhigh_effort("OPUS-4-6 UPPER", None));
    }

    #[test]
    fn every_measured_stop_reason() {
        assert_eq!(map_stop_reason(Some("end_turn")), (StopReason::Stop, None));
        assert_eq!(
            map_stop_reason(Some("stop_sequence")),
            (StopReason::Stop, None)
        );
        assert_eq!(
            map_stop_reason(Some("max_tokens")),
            (StopReason::Length, None)
        );
        assert_eq!(
            map_stop_reason(Some("model_context_window_exceeded")),
            (StopReason::Length, None)
        );
        assert_eq!(
            map_stop_reason(Some("tool_use")),
            (StopReason::ToolUse, None)
        );
        assert_eq!(
            map_stop_reason(Some("guardrail_intervened")),
            (
                StopReason::Error,
                Some("Provider stopped with: guardrail_intervened".to_string())
            )
        );
        assert_eq!(map_stop_reason(None), (StopReason::Error, None));
    }

    #[test]
    fn a_modeled_exception_gets_its_readable_prefix() {
        assert_eq!(error_prefix("ThrottlingException"), "Throttling error");
        assert_eq!(
            error_prefix("InternalServerException"),
            "Internal server error"
        );
        assert_eq!(
            error_prefix("ModelStreamErrorException"),
            "Model stream error"
        );
        assert_eq!(error_prefix("ValidationException"), "Validation error");
        assert_eq!(
            error_prefix("ServiceUnavailableException"),
            "Service unavailable"
        );
    }

    #[test]
    fn an_unmodeled_name_is_its_own_prefix() {
        assert_eq!(error_prefix("TimeoutError"), "TimeoutError");
    }

    #[test]
    fn a_retention_rejection_gets_the_docs_hint() {
        let message = format_bedrock_error(
            "ValidationException",
            "data retention mode 'default' is not available for this model",
        );
        assert_eq!(
            message,
            concat!(
                "Validation error: data retention mode 'default' is not available for this model",
                " See https://docs.aws.amazon.com/bedrock/latest/userguide/data-retention.html",
                " for supported data retention modes."
            )
        );
    }

    #[test]
    fn another_failure_gets_no_hint() {
        assert_eq!(
            format_bedrock_error("ThrottlingException", "Rate exceeded"),
            "Throttling error: Rate exceeded"
        );
    }
}

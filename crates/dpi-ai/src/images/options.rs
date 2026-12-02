// The image-generation request options: `ImagesOptions` from `types.ts`.
//
// `ImagesOptions` is `ProviderRequestOptions` plus the three generation hints, and it is here rather
// than in `dpi-ai-core` (which owns the rest of `types.ts`) because that crate deliberately carries no
// provider behaviour and only an image adapter reads this type. The flattened `ProviderRequestOptions`
// keeps the wire names and keeps unknown members, so an option object here round-trips like the
// original's.
//
// `fetch` and `signal` are not members: this crate hands an adapter an [ImagesRequest] instead, the
// same split the chat adapters use (see `crate::http` and `dpi_ai_core::RequestHooks`).

use dpi_ai_core::json::JsonObject;
use dpi_ai_core::options::ProviderRequestOptions;
use serde::{Deserialize, Serialize};

/// `ImagesOptions`: authentication and transport data, plus what to generate.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImagesOptions {
    /// The shared request options: key, env, headers, identity, timeouts, retries.
    #[serde(flatten)]
    pub request: ProviderRequestOptions,
    /// Desired aspect ratio, e.g. `"1:1"`, `"16:9"`. Sent unchanged; the model decides what it accepts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aspect_ratio: Option<String>,
    /// Desired resolution, e.g. `"1K"`, `"2K"`. Sent unchanged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<String>,
    /// Metadata for providers that read it; the others ignore unknown members.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<JsonObject>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_request_members_come_first_and_the_hints_after() {
        let options = ImagesOptions {
            request: ProviderRequestOptions {
                api_key: Some("k".to_string()),
                ..ProviderRequestOptions::default()
            },
            aspect_ratio: Some("16:9".to_string()),
            size: Some("2K".to_string()),
            metadata: None,
        };
        assert_eq!(
            serde_json::to_string(&options).unwrap(),
            r#"{"apiKey":"k","aspectRatio":"16:9","size":"2K"}"#
        );
    }

    #[test]
    fn an_unknown_member_survives_in_the_request_catch_all() {
        let options: ImagesOptions =
            serde_json::from_str(r#"{"size":"1K","somethingNew":true}"#).expect("parses");
        assert_eq!(options.size.as_deref(), Some("1K"));
        assert_eq!(options.request.extra.len(), 1);
        // An unknown member lands in the flattened request's catch-all, which serialises right
        // after the members it belongs to - before `aspectRatio`/`size`. The original's `{...options}`
        // spread keeps the caller's own insertion order, which no adapter reads.
        assert_eq!(
            serde_json::to_string(&options).unwrap(),
            r#"{"somethingNew":true,"size":"1K"}"#
        );
    }
}

// Cloudflare's endpoint templates: `api/cloudflare.ts`.
//
// Five URLs, each with `{CLOUDFLARE_ACCOUNT_ID}` (and, for the gateway, `{CLOUDFLARE_GATEWAY_ID}`)
// left as a placeholder for the caller to substitute: the catalog's `baseUrl` values are these
// templates with the placeholders filled from the environment, so a port that hard-coded an account
// would send every request to one account's models.
//
// The three gateway URLs are the same gateway through different passthroughs: `/compat` is the
// unified API, `/openai` exists because `/compat` does not serve `/v1/responses` yet, and `/anthropic`
// is the Anthropic-shaped passthrough.

/// Workers AI's direct endpoint: the OpenAI-compatible surface.
pub const CLOUDFLARE_WORKERS_AI_BASE_URL: &str =
    "https://api.cloudflare.com/client/v4/accounts/{CLOUDFLARE_ACCOUNT_ID}/ai/v1";

/// Workers AI's REST root. Model runs are posted to `run` under it.
pub const CLOUDFLARE_WORKERS_AI_REST_BASE_URL: &str =
    "https://api.cloudflare.com/client/v4/accounts/{CLOUDFLARE_ACCOUNT_ID}/ai";

/// AI Gateway's unified API.
pub const CLOUDFLARE_AI_GATEWAY_COMPAT_BASE_URL: &str =
    "https://gateway.ai.cloudflare.com/v1/{CLOUDFLARE_ACCOUNT_ID}/{CLOUDFLARE_GATEWAY_ID}/compat";

/// AI Gateway to OpenAI, used until `/compat` serves `/v1/responses`.
pub const CLOUDFLARE_AI_GATEWAY_OPENAI_BASE_URL: &str =
    "https://gateway.ai.cloudflare.com/v1/{CLOUDFLARE_ACCOUNT_ID}/{CLOUDFLARE_GATEWAY_ID}/openai";

/// AI Gateway to Anthropic.
pub const CLOUDFLARE_AI_GATEWAY_ANTHROPIC_BASE_URL: &str = "https://gateway.ai.cloudflare.com/v1/{CLOUDFLARE_ACCOUNT_ID}/{CLOUDFLARE_GATEWAY_ID}/anthropic";

#[cfg(test)]
mod tests {
    use super::*;

    /// The placeholders are the contract: a caller substitutes them, so a template that lost one
    /// would silently address the wrong account.
    #[test]
    fn every_template_names_the_account_and_the_gateway_where_it_needs_one() {
        for template in [
            CLOUDFLARE_WORKERS_AI_BASE_URL,
            CLOUDFLARE_WORKERS_AI_REST_BASE_URL,
            CLOUDFLARE_AI_GATEWAY_COMPAT_BASE_URL,
            CLOUDFLARE_AI_GATEWAY_OPENAI_BASE_URL,
            CLOUDFLARE_AI_GATEWAY_ANTHROPIC_BASE_URL,
        ] {
            assert!(
                template.contains("{CLOUDFLARE_ACCOUNT_ID}"),
                "{template} names the account"
            );
        }
        for template in [
            CLOUDFLARE_AI_GATEWAY_COMPAT_BASE_URL,
            CLOUDFLARE_AI_GATEWAY_OPENAI_BASE_URL,
            CLOUDFLARE_AI_GATEWAY_ANTHROPIC_BASE_URL,
        ] {
            assert!(
                template.contains("{CLOUDFLARE_GATEWAY_ID}"),
                "{template} names the gateway"
            );
        }
        assert_eq!(
            CLOUDFLARE_WORKERS_AI_REST_BASE_URL.trim_end_matches('/'),
            CLOUDFLARE_WORKERS_AI_BASE_URL
                .trim_end_matches("/v1")
                .trim_end_matches('/')
        );
    }
}

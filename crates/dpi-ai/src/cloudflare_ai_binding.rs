// The AI Gateway transport over the Workers AI binding: `api/cloudflare-ai-binding.ts`.
//
// dpi's Cloudflare AI Gateway support normally speaks HTTPS
// (`gateway.ai.cloudflare.com/v1/{account}/{gateway}/{provider}/…`, see [`crate::cloudflare`]), which
// needs a Cloudflare API token even when the caller *is* a Worker in the gateway's own account.
//
// A Worker avoids that token by talking to the gateway through the AI binding's `fetch` passthrough,
// which serves the provider passthrough at
// `https://workers-binding.ai/ai-gateway/gateways/{gateway}/{provider}/{endpoint…}` - the same shape
// as the HTTPS URL minus the account id, because the binding channel carries the identity. Binding
// calls are pre-authenticated in-account and return the provider's native wire, so an adapter behaves
// identically over either transport.
//
// Nothing is rewritten, buffered or re-encoded: method, headers, query string and body go to the
// binding as they arrive, which is exactly what [`crate::http::HttpClient`] already promises, so the
// port is a checked pass-through rather than a translator.
//
// ## What the port keeps, and what it does not
//
// The original's [`AiBinding`] declares `fetch` optional and `aiGatewayLogId` required: `fetch` exists
// at runtime but the published `@cloudflare/workers-types` `Ai` class does not declare it, so the
// interface casts once and the constructor checks once, throwing
// `createAiBindingFetch: the AI binding does not expose fetch()` early rather than failing on the first
// inference request. That check is kept here, as the returned `Err`.
//
// The original also `bind`s the method before returning the closure, because `fetch` is a mutable
// property and the narrowing would not survive into the closure. There is nothing to bind here: the
// trait method returns an owned client, so the value the check saw is the value the caller gets.

use std::sync::Arc;

use crate::http::HttpClient;

/// The placeholder auth header a binding-routed request carries.
///
/// API implementations require an API key or a recognized auth header (`authorization`, `x-api-key`,
/// `cf-aig-authorization`) before dispatch, and a binding call is already authenticated. Pair this
/// sentinel with `Authorization: null` / `x-api-key: null` so the SDKs' placeholder auth headers never
/// reach the gateway, which would treat a request-supplied auth header as a BYOK provider key and
/// override its stored keys.
pub const CLOUDFLARE_GATEWAY_BINDING_AUTH_SENTINEL: &str = "cloudflare-gateway-binding";

/// The Workers AI binding (`env.AI`), described structurally so this module needs no
/// `@cloudflare/workers-types`.
///
/// `fetch` is optional because the published `Ai` type does not declare it. `ai_gateway_log_id` pins the
/// type to the AI binding: it is the one member unique to `Ai`, so without it this trait would also
/// accept an `AiGateway` or any hand-rolled `{fetch}` object - the mistake the runtime check reports.
pub trait AiBinding: Send + Sync {
    /// `Ai.aiGatewayLogId`.
    fn ai_gateway_log_id(&self) -> Option<String>;

    /// `Ai.fetch`. `None` when the binding does not expose it.
    fn fetch(&self) -> Option<Arc<dyn HttpClient>>;
}

/// The message the original throws for a binding without `fetch`.
#[must_use]
pub fn missing_fetch_message() -> String {
    "createAiBindingFetch: the AI binding does not expose fetch()".to_string()
}

/// `createAiBindingFetch`: the request `fetch` for models whose `baseUrl` already names a route the
/// binding serves.
///
/// Returns the binding's own client unchanged, because the binding is already an [`HttpClient`]: the
/// only thing the original adds over calling `env.AI.fetch()` directly is the type and the check.
pub fn create_ai_binding_fetch(binding: &dyn AiBinding) -> Result<Arc<dyn HttpClient>, String> {
    binding.fetch().ok_or_else(missing_fetch_message)
}

/// The `baseUrl` a binding-routed provider passthrough is addressed by.
///
/// The account id is absent because the binding's channel carries it, which is the one structural
/// difference from the HTTPS gateway URL in [`crate::cloudflare`].
#[must_use]
pub fn binding_gateway_base_url(gateway: &str, provider: &str) -> String {
    format!("https://workers-binding.ai/ai-gateway/gateways/{gateway}/{provider}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::{HttpError, HttpRequest, HttpResponse};

    struct Binding {
        fetch: Option<Arc<dyn HttpClient>>,
    }

    #[async_trait::async_trait]
    impl HttpClient for Binding {
        async fn send(&self, _request: HttpRequest) -> Result<HttpResponse, HttpError> {
            Err(HttpError::Transport("the binding client sent".to_string()))
        }
    }

    impl AiBinding for Binding {
        fn ai_gateway_log_id(&self) -> Option<String> {
            Some("log".to_string())
        }

        fn fetch(&self) -> Option<Arc<dyn HttpClient>> {
            self.fetch.clone()
        }
    }

    #[test]
    fn a_binding_without_fetch_is_refused_by_name() {
        let binding = Binding { fetch: None };
        // `Ok` carries a `dyn HttpClient`, which has no `Debug`, so the failure is matched rather
        // than unwrapped through `expect_err`.
        let error = match create_ai_binding_fetch(&binding) {
            Ok(_) => panic!("a binding without fetch must be refused"),
            Err(message) => message,
        };
        assert_eq!(
            error,
            "createAiBindingFetch: the AI binding does not expose fetch()"
        );
    }

    #[tokio::test]
    async fn a_binding_with_fetch_returns_its_own_client_untouched() {
        let client: Arc<dyn HttpClient> = Arc::new(Binding {
            fetch: Some(Arc::new(crate::http::NoHttpClient)),
        });
        let binding = Binding {
            fetch: Some(Arc::clone(&client)),
        };
        let forwarded = create_ai_binding_fetch(&binding).expect("fetches");
        assert!(Arc::ptr_eq(&forwarded, &client), "the same client");
        let error = forwarded
            .send(HttpRequest::post("https://x/y", Default::default(), "{}"))
            .await
            .expect_err("the no-op client refuses");
        assert!(matches!(error, HttpError::Transport(_)));
    }

    #[test]
    fn the_binding_route_omits_the_account_id() {
        assert_eq!(
            binding_gateway_base_url("gw", "anthropic"),
            "https://workers-binding.ai/ai-gateway/gateways/gw/anthropic"
        );
    }
}

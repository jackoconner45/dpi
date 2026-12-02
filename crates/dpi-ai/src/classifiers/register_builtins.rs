// The built-in classifier-api registrations.
//
// The original's providers each own their classifier map (`classifiers: { "pi-decision": ... }`),
// built where the provider is created. This registry is process-wide, so the same five adapters are
// registered here on first use - the import side effect Rust has no equivalent of.
//
// Each adapter is bound to a transport at registration (`ClassifierRequest`/`ClassifyRequest`/
// `ClassifierCall` carry the HTTP client), which is why the registration builds one. It is the
// reference client: the facade passes no client and no hooks, and the adapter reads the key, the base
// URL and the caller's options from the composed request it is handed. Without the `http` feature the
// refusal client stands in, so the registration still exists and a call reports a transport failure
// rather than a missing implementation.
//
// Auth is not resolved here: `Models.classify` is the entry point that resolves provider auth and
// composes the options, and every adapter reads its credential from those options.

use std::sync::Arc;

use dpi_ai_core::{ClassifierApi, KnownClassifierApi, RequestHooks};

use crate::classifier_shared::ClassifierCall;
use crate::classifiers::api_registry::register_classifier_api_provider;
use crate::http::HttpClient;
use crate::provider_registry::ClassifyMember;

/// The HTTP client a built-in classifier adapter is bound to.
#[cfg(feature = "http")]
fn transport_client() -> Arc<dyn HttpClient> {
    Arc::new(crate::http::ReqwestClient::new())
}

/// The refusal client, without the `http` feature: the registration exists and a call reports that no
/// client was supplied, which is the same report an unconfigured transport gives anywhere else.
#[cfg(not(feature = "http"))]
fn transport_client() -> Arc<dyn HttpClient> {
    Arc::new(crate::http::NoHttpClient)
}

/// The hooks a facade-composed call carries: none, because the facade holds no signal of its own.
fn no_hooks() -> RequestHooks {
    RequestHooks::default()
}

/// `classifyMemberPiDecision`: `pi-decision`.
#[must_use]
pub fn classify_member_pi_decision() -> ClassifyMember {
    crate::dpi_decision::classify_member(crate::dpi_decision::ClassifierRequest {
        http: transport_client(),
        hooks: no_hooks(),
        runtime: None,
        timestamp: 0.0,
    })
}

/// `classifyMemberOpenAiDecisions`: `openai-decisions`.
#[must_use]
pub fn classify_member_openai_decisions() -> ClassifyMember {
    crate::openai_decisions::classify_member(crate::dpi_decision::ClassifierRequest {
        http: transport_client(),
        hooks: no_hooks(),
        runtime: None,
        timestamp: 0.0,
    })
}

/// `classifyMemberLlamaCpp`: `llama-cpp-classify`.
#[must_use]
pub fn classify_member_llama_cpp() -> ClassifyMember {
    crate::llama_cpp_classify::classify_member(crate::llama_cpp_classify::ClassifyRequest {
        http: transport_client(),
        hooks: no_hooks(),
        runtime: None,
        timestamp: 0.0,
    })
}

fn shared_call() -> ClassifierCall {
    ClassifierCall {
        http: transport_client(),
        hooks: no_hooks(),
        runtime: None,
        timestamp: 0.0,
    }
}

/// `classifyMemberTypesafeSystemOne`: `typesafe-system-one`.
#[must_use]
pub fn classify_member_typesafe_system_one() -> ClassifyMember {
    crate::typesafe_system_one::classify_member(shared_call())
}

/// `classifyMemberCloudflareWorkersAiSystemOne`: `cloudflare-workers-ai-system-one`.
#[must_use]
pub fn classify_member_cloudflare_workers_ai_system_one() -> ClassifyMember {
    crate::cloudflare_workers_ai_system_one::classify_member(shared_call())
}

/// `registerBuiltInClassifierApiProviders`: registers every first-party classifier api.
pub fn register_built_in_classifier_api_providers() {
    register_classifier_api_provider(
        ClassifierApi::from(KnownClassifierApi::DpiDecision),
        classify_member_pi_decision(),
        Some("builtin"),
    );
    register_classifier_api_provider(
        ClassifierApi::from(KnownClassifierApi::OpenAiDecisions),
        classify_member_openai_decisions(),
        Some("builtin"),
    );
    register_classifier_api_provider(
        ClassifierApi::from(KnownClassifierApi::LlamaCppClassify),
        classify_member_llama_cpp(),
        Some("builtin"),
    );
    register_classifier_api_provider(
        ClassifierApi::from(KnownClassifierApi::TypesafeSystemOne),
        classify_member_typesafe_system_one(),
        Some("builtin"),
    );
    register_classifier_api_provider(
        ClassifierApi::from(KnownClassifierApi::CloudflareWorkersAiSystemOne),
        classify_member_cloudflare_workers_ai_system_one(),
        Some("builtin"),
    );
}

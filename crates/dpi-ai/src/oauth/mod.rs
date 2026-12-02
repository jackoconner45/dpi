// The provider OAuth flows: `packages/ai/src/auth/oauth/*.ts`, one module per original file.
//
// Each flow is an [`crate::auth::OAuthAuth`] built from an [`OAuthContext`]: the original reads
// `fetch`, `Date.now()`, `setTimeout`, `crypto.*` and `process.env` from the global scope, and the
// context is those five as injected values (see [`runtime`]).
//
// ## Known deviations
//
//   * **Cancellation arrives through the context.** The original's `ProviderAuthInteraction` carries
//     an `AbortSignal`; the crate's [`crate::auth::AuthInteraction`] has none, so a login's token is
//     [`OAuthContext::cancel`]. `refresh` keeps its existing `&Signal`, which is checked where the
//     original calls `throwIfAborted`; a `Signal` cannot hand out the token a request needs, so an
//     in-flight refresh is not interrupted. That is the one call site that matters:
//     `refresh_stored_oauth_credential` refreshes under the store lock with an empty signal.
//   * **The browser is the host's.** The original opens the authorization URL itself (`open`);
//     every flow here reports it as [`crate::auth::AuthEvent::AuthUrl`] and the host opens it.
//   * **No dynamic import.** `load.ts` imports each flow through a variable specifier so bundlers
//     cannot pull `node:http` into a browser build. Rust links every flow in, so [`load`] is a set of
//     constructors and [`load::register_bundled_oauth_flow_loaders`] has no counterpart.
//   * **`formatErrorDetails` has no stack.** A flow's wrapped error message carries the original's
//     `Error: <message>` prefix and the same `url=`/`body=` segments, but no `; stack=` segment:
//     there is no V8 stack to print. The oracle records the message up to that segment.
//   * **A JSON parse failure words itself differently.** `JSON.parse`'s text ("Unexpected token ...")
//     is V8's; the port keeps the surrounding sentence and appends the `serde_json` message.
//   * **GitHub Copilot's known model catalog is the caller's.** The original tests a model id against
//     `GITHUB_COPILOT_MODELS`, which is generated from data that is not in the repository;
//     [`github_copilot::GitHubCopilotOAuth::new`] takes the ids instead, so the policy rule ("only
//     enable a model dpi knows") is kept rather than dropped.

pub mod anthropic;
pub mod callback_server;
pub mod device_code;
pub mod github_copilot;
pub mod kimi_coding;
pub mod load;
pub mod meta;
pub mod oauth_page;
pub mod openai_chatgpt;
pub mod openai_codex;
pub mod openrouter;
pub mod pkce;
pub mod radius;
pub mod runtime;
pub mod trusted_url;
pub mod xai;

pub use runtime::{
    EmptyOAuthEnv, FixedOAuthEnv, LOGIN_CANCELLED, OAuthContext, OAuthEnv, OAuthRandom,
    OAuthResponse, OsRandom, ProcessOAuthEnv, ScriptedRandom, oauth_error, send,
};

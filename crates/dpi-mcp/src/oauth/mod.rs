// An OAuth-protected MCP server, from `packages/mcp/src/oauth/`.
//
// The module layout follows the original's files, so a name found there has one home here:
//
//   * `types` — the wire types and their validation (`types.ts`).
//   * `flow` — discovery, PKCE, the token requests and the flow's retry rules (`flow.ts` and the
//     `discovery.ts` half it was adapted from; `discovery.ts`'s exports live here under
//     `discover_*`/`parse_www_authenticate`/`select_resource`).
//   * `provider` — the stateful client for one server URL (`provider.ts`).
//   * `client_settings` — a server's client settings, how the client identifies itself, and the
//     loopback redirect rules (`client-settings.ts`).
//   * `callback` — the loopback callback server and the page it answers (`callback.ts`).
//   * `loopback` — listening for and waiting on a browser sign-in (`loopback.ts`).
//   * `sign_in` — the two halves of a sign-in (`sign-in.ts`).
//   * `auth_provider` — the token provider connections use, and the refresh policy
//     (`auth-provider.ts`).
//
// `errors.ts`'s classes are [`crate::error::OAuthError`]'s variants: Rust branches with a match where
// the original uses `instanceof`, and each variant's `Display` is the class's message.
//
// ## Divergences from the original's module boundary
//
//   * **`discovery.ts` is part of `flow`.** The two files were adapted from one another and share
//     the metadata parsers; splitting them would duplicate the `McpFetch` plumbing. The public names
//     (`discover_protected_resource_metadata`, `discover_authorization_server_metadata`,
//     `discover_oauth_server_info`, `build_authorization_server_discovery_urls`,
//     `parse_www_authenticate`, `resource_url_from_server_url`, `select_resource`) are unchanged.
//   * **`index.ts` has no counterpart.** Rust callers name the module they use, so there is no
//     barrel file to re-export through.

pub mod auth_provider;
pub mod callback;
pub mod client_settings;
pub mod flow;
pub mod loopback;
pub mod provider;
pub mod sign_in;
pub mod types;

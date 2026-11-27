// Data for Chord's layers: the error type, failure causes, principals, params, canonical JSON,
// plain-JSON comparison and compiled checks.
//
// The original splits this into `data/index.ts` (what apps and plugins use: `ChordError`, `invalid`,
// `forbidden`, `PluginError`, `broken`, `Principal`) and `data/internal.ts` (what Chord's own layers
// use). One Rust module tree serves both; each item's doc comment says who is expected to use it.

pub mod canonical;
pub mod errors;
pub mod failure;
pub mod js;
pub mod params;
pub mod plain_json;
pub mod principal;
pub mod validator;

pub use canonical::{canonical_json, canonical_json_only};
pub use errors::{
    ChordError, ChordErrorKind, ContractMismatchReason, ForbiddenReason, InvalidReason,
    PROTOCOL_VERSION, PluginError, ReleasedReason, TooLargeReason, UnavailableReason,
    as_chord_error, forbidden, invalid, is_chord_error,
};
pub use failure::{BrokenOpen, FailureCause, broken, open_failure, same_cause, waiting_for};
pub use params::{check_address, check_params, identity_key, join_key, split_key};
pub use plain_json::same_json;
pub use principal::{
    Principal, PrincipalKeyFunction, principal_json, principal_key, same_principal,
};
pub use validator::{CheckReason, ValidatorCache, check};

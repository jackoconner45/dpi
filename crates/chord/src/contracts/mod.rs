// Contracts: object types (design §5, §27). A contract is a name, params that select an instance, the host
// that serves it, its members and a version; a version is fingerprinted from a schema-aware normal form.
//
// The layer's files, in the order a declaration meets them:
//
// | File | The original | What it is |
// | --- | --- | --- |
// | `names.rs` | `contracts/names.ts` | the character set names use |
// | `schema.rs` | `contracts/schema.ts` | Chord's short schema builders and member declarations |
// | `snapshot.rs` | `contracts/snapshot.ts` | the vocabulary check, the copy and the normal form |
// | `params.rs` | `contracts/params.ts` | the params policy and the closed object schema |
// | `fingerprint.rs` | `contracts/fingerprint.ts` | the normal form's hash |
// | `host_kind.rs` | `contracts/host-kind.ts` | host kinds and addresses |
// | `message.rs` | `contracts/message.ts` | a message as data |
// | `member_map.rs` | (a `Map`'s order) | members in declaration order |
// | `contract.rs` | `contracts/contract.ts` | the contract and its versions |
// | `history.rs` | `contracts/history.ts` | the runtime half: `Change` |
// | `declare.rs` | `contracts/declare.ts` | `remote`, `local` and the declaration checks |
// | `evolve.rs` | `contracts/evolve.ts` | structured edits, version after version |
// | `accepts.rs` | `contracts/accepts.ts` | accepted older versions and their mappings |

pub mod accepts;
pub mod contract;
pub mod declare;
pub mod evolve;
pub mod fingerprint;
pub mod history;
pub mod host_kind;
pub mod member_map;
pub mod message;
pub mod names;
pub mod params;
pub mod schema;
pub mod snapshot;

pub use accepts::{
    AcceptedVersion, AcceptsTable, Mapping, MethodMapping, VersionMappings, check_accepts,
};
pub use contract::{
    AdmissionData, Contract, ContractData, HostAddress, KeyedSnapshot, MemberKind, MemberNames,
    MembersData, MethodData, QueriesData, VersionData, no_grants,
};
pub use declare::{
    DeclarationError, LocalDeclaration, LocalMember, MethodDeclaration, RemoteDeclaration,
    StateDeclaration, local, remote,
};
pub use evolve::{Editor, MethodAdded, StateAdded, evolve};
pub use fingerprint::{ContractKind, NORMAL_FORM_VERSION, fingerprint_of, hash64, materialize};
pub use history::{Change, ChangeSide};
pub use host_kind::{Address, HostKind, kind_of_key};
pub use member_map::MemberMap;
pub use message::{MessageData, MessageParam, is_message_data, message_schema};
pub use names::check_name;
pub use params::ParamsData;
pub use schema::{
    Bounds, EventDeclaration, Grantable, KeyedMember, Method, QueriesMember, Schema, arr, bool,
    bytes, event, grantable, int, int_bounds, keyed, keyed_by, lit_value, map, method, method_args,
    method_result, method_with, nul, num, num_bounds, obj, one_of, opt, queries, str, str_bounds,
    str_default, str_pattern, union, unknown,
};
pub use snapshot::{Snapshot, snapshot_arguments, snapshot_schema};

// `modes/`: how a session is driven. Interactive, print and RPC.
//
// `modes/interactive/` mirrors the original's directory one file at a time: the stateful components
// each get their own module, and `components/mod.rs` is the original's barrel.

pub mod diagnostics_stderr;

pub mod interactive;

pub mod json_event;

pub mod print_host;

pub mod print_mode;

pub mod rpc {
    pub mod host;
    pub mod jsonl;
    pub mod rpc_client;
    pub mod rpc_mode;
    pub mod rpc_types;
}

// Transports that speak MCP's JSON-RPC over some channel.

pub mod in_memory;
pub mod lines;
pub mod pipe;
pub mod sse;
pub mod stdio;
pub mod streamable_http;
pub mod transport;

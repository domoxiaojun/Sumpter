//! Shared administration HTTP handlers, configuration validators,
//! runtime query/mutation endpoints, diagnostics helpers, and HTTP/WebSocket
//! server lifecycle shared between the Linux and macOS adapters.

pub mod diagnostics;
pub mod http;
pub mod routes;
pub mod runtime;
pub mod server;

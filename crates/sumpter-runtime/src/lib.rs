//! Shared SQLite runtime projection and query layer.
//!
//! This crate is intentionally platform-neutral.  The public types and wire
//! serialization are shared by the Linux daemon and the macOS sidecar.

pub mod analytics_cache;
pub mod pricing_matcher;
pub mod query_executor;
pub mod runtime_query;
pub mod runtime_store;

mod codex_observation;
mod database;
mod entities;
mod storage_metrics;

pub use pricing_matcher::*;
pub use runtime_query::*;
pub use runtime_store::*;

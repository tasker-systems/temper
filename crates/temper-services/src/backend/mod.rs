//! `DbBackend` — the server's Postgres-backed write-command layer over the substrate.
//!
//! Per-request construction: handlers and MCP tools build a `DbBackend` from their auth context and
//! dispatch one command through it. Reads go through the [`substrate_read`] dispatcher (the substrate
//! read path); writes compose `temper_substrate::writes` and fire through the event ledger.

pub mod artifact_ask_read;
mod body_append;
mod db_backend;
mod precondition;
pub mod query_read;
pub mod region_clocks;
pub mod substrate_read;
pub mod write_floor;
pub mod write_request;

pub use db_backend::{DbBackend, ACT_SPAN_FIELDS};

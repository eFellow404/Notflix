//! Integration tests for the Notflix HTTP server, REST API, static assets, and byte-range streaming.

#[path = "../common/mod.rs"]
mod common;

mod api_flow;
mod export_and_system;
mod harness;
mod intros_and_worker;
mod media_endpoints;

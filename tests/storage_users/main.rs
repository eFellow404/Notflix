//! Integration tests for multi-user accounts, sessions, server settings,
//! per-user watch-state isolation, visibility filtering, and upload storage tracking.

#[path = "../common/mod.rs"]
mod common;

mod isolation_and_visibility;
mod migration_and_auth;

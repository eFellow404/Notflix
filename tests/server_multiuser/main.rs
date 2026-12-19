//! Integration tests for `notflix-server`: multi-user auth, roles, media-root jailing,
//! resumable chunked uploads, quotas, per-user watch state isolation, and disk cleanup.

#[path = "../common/mod.rs"]
mod common;

mod auth;
mod harness;
mod private_quota_cleanup;
mod uploads_and_roles;

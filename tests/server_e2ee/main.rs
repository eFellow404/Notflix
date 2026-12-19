//! Integration tests for mandatory zero-knowledge post-quantum E2EE `notflix-server`:
//! split-KDF auth, anti-enumeration kdf-params, disabled plaintext routes, opaque NFV1 chunked
//! uploads, HTTP 206 ciphertext streaming, PQ key-grant sharing/revocation, encrypted watch state,
//! quota accounting, disk cleanup, and a raw disk + SQLite zero-knowledge audit.

#[path = "../common/mod.rs"]
mod common;

mod auth_and_legacy;
mod harness;
mod vault_lifecycle;

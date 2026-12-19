//! Integration tests for SQLite-backed NotflixStore persistence, ordering, intros/outros, and history export/import.

#[path = "../common/mod.rs"]
mod common;

mod core_and_ordering;
mod export_import;
mod intros_and_outros;

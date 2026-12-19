//! SQLite DDL statements, non-destructive column migrations, and default database path helpers.

use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use rusqlite::Connection;

use crate::error::Result;
use crate::util::{env_var_trimmed, resolve_path};

/// Fraction of an episode's duration at or above which it is automatically marked watched.
pub const WATCHED_THRESHOLD: f64 = 0.90;

pub(in crate::storage) const MIN_INTRO_DURATION_SEC: f64 = 1.0;
pub(in crate::storage) const WATCH_HISTORY_EXPORT_VERSION: u32 = 1;

pub(in crate::storage) const SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS shows (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    folder_path TEXT NOT NULL UNIQUE,
    head_episode_id TEXT,
    tail_episode_id TEXT,
    current_episode_id TEXT,
    manual_order INTEGER NOT NULL DEFAULT 0,
    created_at TEXT NOT NULL,
    last_scanned_at TEXT NOT NULL,
    last_watched_at TEXT,
    intro_scanned_at TEXT,
    media_type TEXT NOT NULL DEFAULT 'tv',
    owner_user_id TEXT,
    visibility TEXT NOT NULL DEFAULT 'shared',
    is_managed_upload INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE IF NOT EXISTS episodes (
    id TEXT PRIMARY KEY,
    show_id TEXT NOT NULL REFERENCES shows(id) ON DELETE CASCADE,
    file_path TEXT NOT NULL,
    relative_path TEXT NOT NULL,
    filename TEXT NOT NULL,
    title TEXT NOT NULL,
    season INTEGER,
    episode_number INTEGER,
    disc INTEGER,
    is_extra INTEGER NOT NULL DEFAULT 0,
    confidence REAL NOT NULL DEFAULT 0.0,
    sort_reason TEXT NOT NULL DEFAULT '',
    prev_episode_id TEXT,
    next_episode_id TEXT,
    position_sec REAL NOT NULL DEFAULT 0.0,
    duration_sec REAL NOT NULL DEFAULT 0.0,
    watched INTEGER NOT NULL DEFAULT 0,
    file_size INTEGER NOT NULL DEFAULT 0,
    intro_start_sec REAL,
    intro_end_sec REAL,
    intro_confidence REAL NOT NULL DEFAULT 0.0,
    intro_source TEXT NOT NULL DEFAULT '',
    outro_start_sec REAL,
    outro_source TEXT NOT NULL DEFAULT '',
    UNIQUE(show_id, relative_path)
);

CREATE TABLE IF NOT EXISTS server_settings (
    key TEXT PRIMARY KEY,
    value TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS users (
    id TEXT PRIMARY KEY,
    username TEXT NOT NULL UNIQUE,
    password_hash TEXT NOT NULL,
    role TEXT NOT NULL DEFAULT 'user',
    quota_bytes INTEGER,
    created_at TEXT NOT NULL,
    kdf_salt TEXT,
    kdf_params TEXT,
    pq_public_key BLOB,
    encrypted_private_key BLOB,
    e2ee_version INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE IF NOT EXISTS sessions (
    token_hash TEXT PRIMARY KEY,
    user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    created_at TEXT NOT NULL,
    expires_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS user_show_state (
    user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    show_id TEXT NOT NULL REFERENCES shows(id) ON DELETE CASCADE,
    current_episode_id TEXT,
    last_watched_at TEXT,
    PRIMARY KEY (user_id, show_id)
);

CREATE TABLE IF NOT EXISTS user_episode_state (
    user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    episode_id TEXT NOT NULL REFERENCES episodes(id) ON DELETE CASCADE,
    position_sec REAL NOT NULL DEFAULT 0.0,
    watched INTEGER NOT NULL DEFAULT 0,
    updated_at TEXT NOT NULL,
    PRIMARY KEY (user_id, episode_id)
);

CREATE TABLE IF NOT EXISTS upload_sessions (
    id TEXT PRIMARY KEY,
    user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    batch_id TEXT NOT NULL,
    target_show_id TEXT,
    show_name TEXT NOT NULL,
    media_type TEXT NOT NULL DEFAULT 'tv',
    visibility TEXT NOT NULL DEFAULT 'shared',
    relative_path TEXT NOT NULL,
    total_bytes INTEGER NOT NULL,
    received_bytes INTEGER NOT NULL DEFAULT 0,
    part_path TEXT NOT NULL,
    dest_dir TEXT NOT NULL,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS vault_items (
    id TEXT PRIMARY KEY,
    owner_user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    visibility TEXT NOT NULL DEFAULT 'private',
    key_epoch INTEGER NOT NULL DEFAULT 1,
    encrypted_metadata BLOB NOT NULL,
    poster_blob_id TEXT,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS vault_blobs (
    id TEXT PRIMARY KEY,
    item_id TEXT NOT NULL REFERENCES vault_items(id) ON DELETE CASCADE,
    owner_user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    blob_kind TEXT NOT NULL,
    cipher_size INTEGER NOT NULL,
    plain_size INTEGER NOT NULL,
    chunk_size INTEGER NOT NULL,
    header_bytes BLOB NOT NULL,
    created_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS vault_item_keys (
    item_id TEXT NOT NULL REFERENCES vault_items(id) ON DELETE CASCADE,
    user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    key_epoch INTEGER NOT NULL DEFAULT 1,
    kem_ciphertext BLOB NOT NULL,
    wrapped_item_key BLOB NOT NULL,
    PRIMARY KEY (item_id, user_id, key_epoch)
);

CREATE TABLE IF NOT EXISTS vault_user_state (
    user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    item_id TEXT NOT NULL REFERENCES vault_items(id) ON DELETE CASCADE,
    encrypted_state BLOB NOT NULL,
    updated_at TEXT NOT NULL,
    PRIMARY KEY (user_id, item_id)
);

CREATE TABLE IF NOT EXISTS vault_upload_sessions (
    id TEXT PRIMARY KEY,
    user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    blob_id TEXT NOT NULL,
    item_id TEXT,
    blob_kind TEXT NOT NULL,
    total_cipher_bytes INTEGER NOT NULL,
    received_bytes INTEGER NOT NULL DEFAULT 0,
    plain_size INTEGER NOT NULL,
    chunk_size INTEGER NOT NULL,
    header_bytes BLOB NOT NULL,
    part_path TEXT NOT NULL,
    status TEXT NOT NULL DEFAULT 'uploading',
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_episodes_show_id ON episodes(show_id);
CREATE INDEX IF NOT EXISTS idx_sessions_user_id ON sessions(user_id);
CREATE INDEX IF NOT EXISTS idx_user_show_state_user ON user_show_state(user_id);
CREATE INDEX IF NOT EXISTS idx_user_episode_state_user ON user_episode_state(user_id);
CREATE INDEX IF NOT EXISTS idx_upload_sessions_user ON upload_sessions(user_id);
CREATE INDEX IF NOT EXISTS idx_vault_items_owner ON vault_items(owner_user_id);
CREATE INDEX IF NOT EXISTS idx_vault_blobs_item ON vault_blobs(item_id);
CREATE INDEX IF NOT EXISTS idx_vault_blobs_owner ON vault_blobs(owner_user_id);
CREATE INDEX IF NOT EXISTS idx_vault_item_keys_user ON vault_item_keys(user_id);
CREATE INDEX IF NOT EXISTS idx_vault_upload_sessions_user ON vault_upload_sessions(user_id);
CREATE INDEX IF NOT EXISTS idx_vault_upload_sessions_item ON vault_upload_sessions(item_id);
"#;

const MIGRATIONS: &[(&str, &str, &str)] = &[
    ("shows", "intro_scanned_at", "TEXT"),
    ("shows", "media_type", "TEXT NOT NULL DEFAULT 'tv'"),
    ("shows", "owner_user_id", "TEXT"),
    ("shows", "visibility", "TEXT NOT NULL DEFAULT 'shared'"),
    ("shows", "is_managed_upload", "INTEGER NOT NULL DEFAULT 0"),
    ("episodes", "intro_start_sec", "REAL"),
    ("episodes", "intro_end_sec", "REAL"),
    ("episodes", "intro_confidence", "REAL NOT NULL DEFAULT 0.0"),
    ("episodes", "intro_source", "TEXT NOT NULL DEFAULT ''"),
    ("episodes", "outro_start_sec", "REAL"),
    ("episodes", "outro_source", "TEXT NOT NULL DEFAULT ''"),
    ("users", "kdf_salt", "TEXT"),
    ("users", "kdf_params", "TEXT"),
    ("users", "pq_public_key", "BLOB"),
    ("users", "encrypted_private_key", "BLOB"),
    ("users", "e2ee_version", "INTEGER NOT NULL DEFAULT 0"),
];

/// Determine the default SQLite database path.
///
/// Honors `NOTFLIX_DB_PATH` first (expanding a leading `~`), preserves backwards compatibility
/// with existing `$HOME/.local/share/notflix/notflix.db` installations, and falls back to the
/// platform-appropriate local data directory on Windows or `$HOME/.local/share/notflix/notflix.db`
/// on Unix.
pub fn default_db_path() -> PathBuf {
    if let Some(env_path) = env_var_trimmed("NOTFLIX_DB_PATH") {
        return resolve_path(Path::new(&env_path));
    }

    let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("."));
    let legacy = home
        .join(".local")
        .join("share")
        .join("notflix")
        .join("notflix.db");
    if legacy.exists() {
        return legacy;
    }

    #[cfg(windows)]
    {
        dirs::data_local_dir()
            .unwrap_or(home)
            .join("notflix")
            .join("notflix.db")
    }

    #[cfg(not(windows))]
    {
        legacy
    }
}

/// Determine the default SQLite database path for `notflix-server`.
///
/// Honors `NOTFLIX_SERVER_DB_PATH` first (expanding a leading `~`), otherwise sits alongside
/// [`default_db_path`] as `notflix-server.db`.
pub fn default_server_db_path() -> PathBuf {
    if let Some(env_path) = env_var_trimmed("NOTFLIX_SERVER_DB_PATH") {
        return resolve_path(Path::new(&env_path));
    }
    default_db_path().with_file_name("notflix-server.db")
}

fn table_columns(conn: &Connection, table: &str) -> Result<HashSet<String>> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    let names = stmt
        .query_map([], |row| row.get::<_, String>("name"))?
        .collect::<std::result::Result<HashSet<_>, _>>()?;
    Ok(names)
}

pub(in crate::storage) fn migrate_schema(conn: &Connection) -> Result<()> {
    let mut table_cols: HashMap<&str, HashSet<String>> = HashMap::new();
    for &(table, column, col_def) in MIGRATIONS {
        let cols = match table_cols.entry(table) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => entry.insert(table_columns(conn, table)?),
        };
        if !cols.contains(column) {
            conn.execute(
                &format!("ALTER TABLE {table} ADD COLUMN {column} {col_def}"),
                [],
            )?;
            cols.insert(column.to_string());
        }
    }
    Ok(())
}

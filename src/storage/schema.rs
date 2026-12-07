//! SQLite schema definitions, migrations, row mappers, and shared low-level DB helpers.

use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use rusqlite::{params, Connection, OptionalExtension, Row, Transaction};
use uuid::Uuid;

use crate::error::Result;
use crate::intelligence::AnalyzedEpisode;
use crate::linked_list::{EpisodeLinkedList, EpisodeNode};
use crate::util::{env_var_trimmed, resolve_path, utc_now};

use super::shows::ShowRecord;
use super::users::UserScope;

/// Fraction of an episode's duration at or above which it is automatically marked watched.
pub const WATCHED_THRESHOLD: f64 = 0.90;

pub(super) const MIN_INTRO_DURATION_SEC: f64 = 1.0;
pub(super) const WATCH_HISTORY_EXPORT_VERSION: u32 = 1;

pub(super) const SCHEMA_SQL: &str = r#"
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
    created_at TEXT NOT NULL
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

CREATE INDEX IF NOT EXISTS idx_episodes_show_id ON episodes(show_id);
CREATE INDEX IF NOT EXISTS idx_sessions_user_id ON sessions(user_id);
CREATE INDEX IF NOT EXISTS idx_user_show_state_user ON user_show_state(user_id);
CREATE INDEX IF NOT EXISTS idx_user_episode_state_user ON user_episode_state(user_id);
CREATE INDEX IF NOT EXISTS idx_upload_sessions_user ON upload_sessions(user_id);
"#;

pub(super) const MIGRATIONS: &[(&str, &str, &str)] = &[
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
];

pub(super) const EPISODE_UPSERT_SQL: &str = "\
INSERT INTO episodes (
    id, show_id, file_path, relative_path, filename, title,
    season, episode_number, disc, is_extra, confidence, sort_reason,
    prev_episode_id, next_episode_id, position_sec, duration_sec,
    watched, file_size, intro_start_sec, intro_end_sec,
    intro_confidence, intro_source, outro_start_sec, outro_source
) VALUES (
    ?1, ?2, ?3, ?4, ?5, ?6,
    ?7, ?8, ?9, ?10, ?11, ?12,
    ?13, ?14, ?15, ?16,
    ?17, ?18, ?19, ?20,
    ?21, ?22, ?23, ?24
)
ON CONFLICT(id) DO UPDATE SET
    show_id = excluded.show_id,
    file_path = excluded.file_path,
    relative_path = excluded.relative_path,
    filename = excluded.filename,
    title = excluded.title,
    season = excluded.season,
    episode_number = excluded.episode_number,
    disc = excluded.disc,
    is_extra = excluded.is_extra,
    confidence = excluded.confidence,
    sort_reason = excluded.sort_reason,
    prev_episode_id = excluded.prev_episode_id,
    next_episode_id = excluded.next_episode_id,
    position_sec = excluded.position_sec,
    duration_sec = excluded.duration_sec,
    watched = excluded.watched,
    file_size = excluded.file_size,
    intro_start_sec = excluded.intro_start_sec,
    intro_end_sec = excluded.intro_end_sec,
    intro_confidence = excluded.intro_confidence,
    intro_source = excluded.intro_source,
    outro_start_sec = excluded.outro_start_sec,
    outro_source = excluded.outro_source";

pub(super) const SHOWS_ORDERED_SQL: &str = "\
SELECT s.*, u.username AS owner_username
FROM shows s
LEFT JOIN users u ON u.id = s.owner_user_id
ORDER BY
    CASE WHEN s.last_watched_at IS NULL THEN 1 ELSE 0 END,
    s.last_watched_at DESC,
    s.created_at DESC";

pub(super) type ShowEpisodeRows = (Vec<EpisodeNode>, HashMap<String, Option<String>>);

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

pub(super) fn is_rfc3339_expired(ts: &str, cutoff: DateTime<Utc>) -> bool {
    match DateTime::parse_from_rfc3339(ts) {
        Ok(parsed) => parsed.with_timezone(&Utc) <= cutoff,
        Err(_) => true,
    }
}

fn table_columns(conn: &Connection, table: &str) -> Result<HashSet<String>> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    let names = stmt
        .query_map([], |row| row.get::<_, String>("name"))?
        .collect::<std::result::Result<HashSet<_>, _>>()?;
    Ok(names)
}

pub(super) fn migrate_schema(conn: &Connection) -> Result<()> {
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

fn non_empty_or(val: Option<String>, fallback: &str) -> String {
    val.filter(|s| !s.is_empty())
        .unwrap_or_else(|| fallback.to_string())
}

/// Map a `shows` row into a [`ShowRecord`] without touching the filesystem.
///
/// Leaves `folder_exists` as `None` so callers can populate it after dropping the SQLite lock.
pub(super) fn row_to_show(row: &Row<'_>) -> rusqlite::Result<ShowRecord> {
    Ok(ShowRecord {
        id: row.get("id")?,
        name: row.get("name")?,
        folder_path: row.get("folder_path")?,
        head_episode_id: row.get("head_episode_id")?,
        tail_episode_id: row.get("tail_episode_id")?,
        current_episode_id: row.get("current_episode_id")?,
        manual_order: row.get::<_, i64>("manual_order")? != 0,
        created_at: row.get("created_at")?,
        last_scanned_at: row.get("last_scanned_at")?,
        last_watched_at: row.get("last_watched_at")?,
        intro_scanned_at: row.get("intro_scanned_at")?,
        media_type: non_empty_or(row.get("media_type")?, "tv"),
        owner_user_id: row.get("owner_user_id")?,
        owner_username: row
            .get::<_, Option<String>>("owner_username")
            .ok()
            .flatten(),
        visibility: non_empty_or(row.get("visibility")?, "shared"),
        is_managed_upload: row.get::<_, Option<i64>>("is_managed_upload")?.unwrap_or(0) != 0,
        can_manage: true,
        folder_exists: None,
    })
}

pub(super) fn row_to_node(row: &Row<'_>) -> rusqlite::Result<EpisodeNode> {
    let file_size_raw: i64 = row.get("file_size")?;
    Ok(EpisodeNode {
        id: row.get("id")?,
        show_id: row.get("show_id")?,
        file_path: row.get("file_path")?,
        relative_path: row.get("relative_path")?,
        filename: row.get("filename")?,
        title: row.get("title")?,
        season: row.get("season")?,
        episode_number: row.get("episode_number")?,
        disc: row.get("disc")?,
        is_extra: row.get::<_, i64>("is_extra")? != 0,
        confidence: row.get("confidence")?,
        sort_reason: row.get("sort_reason")?,
        position_sec: row.get("position_sec")?,
        duration_sec: row.get("duration_sec")?,
        watched: row.get::<_, i64>("watched")? != 0,
        file_size: file_size_raw.max(0) as u64,
        intro_start_sec: row.get("intro_start_sec")?,
        intro_end_sec: row.get("intro_end_sec")?,
        intro_confidence: row
            .get::<_, Option<f64>>("intro_confidence")?
            .unwrap_or(0.0),
        intro_source: row
            .get::<_, Option<String>>("intro_source")?
            .unwrap_or_default(),
        outro_start_sec: row.get("outro_start_sec")?,
        outro_source: row
            .get::<_, Option<String>>("outro_source")?
            .unwrap_or_default(),
    })
}

fn row_to_episode_with_next(
    row: &Row<'_>,
    overlay_user: bool,
) -> rusqlite::Result<(EpisodeNode, Option<String>)> {
    let mut node = row_to_node(row)?;
    if overlay_user {
        node.position_sec = row.get("user_position_sec")?;
        node.watched = row.get::<_, i64>("user_watched")? != 0;
    }
    Ok((node, row.get("next_episode_id")?))
}

pub(super) fn fetch_show(conn: &Connection, show_id: &str) -> Result<Option<ShowRecord>> {
    Ok(conn
        .prepare_cached(
            "SELECT s.*, u.username AS owner_username
             FROM shows s
             LEFT JOIN users u ON u.id = s.owner_user_id
             WHERE s.id = ?1",
        )?
        .query_row(params![show_id], row_to_show)
        .optional()?)
}

pub(super) fn fetch_episode(conn: &Connection, episode_id: &str) -> Result<Option<EpisodeNode>> {
    Ok(conn
        .prepare_cached("SELECT * FROM episodes WHERE id = ?1")?
        .query_row(params![episode_id], row_to_node)
        .optional()?)
}

fn apply_show_user_state(
    show: &mut ShowRecord,
    user_current: Option<String>,
    user_last_watched: Option<String>,
    scope: &UserScope,
) {
    show.can_manage = scope.can_manage_show(show);
    show.current_episode_id = user_current.or_else(|| show.head_episode_id.clone());
    show.last_watched_at = user_last_watched;
}

pub(super) fn overlay_show_user_state(
    conn: &Connection,
    show: &mut ShowRecord,
    scope: &UserScope,
) -> Result<()> {
    let UserScope::User { id, .. } = scope else {
        show.can_manage = true;
        return Ok(());
    };
    let (cur_ep, last_watched) = conn
        .prepare_cached(
            "SELECT current_episode_id, last_watched_at
             FROM user_show_state
             WHERE user_id = ?1 AND show_id = ?2",
        )?
        .query_row(params![id, &show.id], |row| Ok((row.get(0)?, row.get(1)?)))
        .optional()?
        .unwrap_or((None, None));
    apply_show_user_state(show, cur_ep, last_watched, scope);
    Ok(())
}

pub(super) fn overlay_show_for_scope(
    conn: &Connection,
    mut show: ShowRecord,
    scope: &UserScope,
) -> Result<Option<ShowRecord>> {
    if !scope.can_view_show(&show) {
        return Ok(None);
    }
    overlay_show_user_state(conn, &mut show, scope)?;
    Ok(Some(show))
}

pub(super) fn overlay_episode_for_scope(
    conn: &Connection,
    ep: &mut EpisodeNode,
    scope: &UserScope,
) -> Result<()> {
    let UserScope::User { id, .. } = scope else {
        return Ok(());
    };
    let (pos, watched) = conn
        .prepare_cached(
            "SELECT position_sec, watched
             FROM user_episode_state
             WHERE user_id = ?1 AND episode_id = ?2",
        )?
        .query_row(params![id, &ep.id], |row| {
            Ok((row.get::<_, f64>(0)?, row.get::<_, i64>(1)? != 0))
        })
        .optional()?
        .unwrap_or((0.0, false));
    ep.position_sec = pos;
    ep.watched = watched;
    Ok(())
}

pub(super) fn fetch_shows_for(conn: &Connection, scope: &UserScope) -> Result<Vec<ShowRecord>> {
    match scope {
        UserScope::Local => {
            let mut stmt = conn.prepare_cached(SHOWS_ORDERED_SQL)?;
            let shows = stmt
                .query_map([], row_to_show)?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            Ok(shows)
        }
        UserScope::User { id, .. } => {
            let mut stmt = conn.prepare_cached(
                "SELECT s.*,
                        u.username AS owner_username,
                        uss.current_episode_id AS user_current_episode_id,
                        uss.last_watched_at AS user_last_watched_at
                 FROM shows s
                 LEFT JOIN users u ON u.id = s.owner_user_id
                 LEFT JOIN user_show_state uss
                        ON uss.show_id = s.id AND uss.user_id = ?1
                 WHERE s.visibility = 'shared' OR s.owner_user_id = ?1
                 ORDER BY
                     CASE WHEN uss.last_watched_at IS NULL THEN 1 ELSE 0 END,
                     uss.last_watched_at DESC,
                     s.created_at DESC",
            )?;
            let shows = stmt
                .query_map(params![id], |row| {
                    let mut show = row_to_show(row)?;
                    apply_show_user_state(
                        &mut show,
                        row.get("user_current_episode_id")?,
                        row.get("user_last_watched_at")?,
                        scope,
                    );
                    Ok(show)
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            Ok(shows)
        }
    }
}

pub(super) fn linked_list_from_rows(
    show: &ShowRecord,
    rows: impl IntoIterator<Item = (EpisodeNode, Option<String>)>,
) -> EpisodeLinkedList {
    let mut nodes = Vec::new();
    let mut next_map = HashMap::new();
    for (node, next_id) in rows {
        next_map.insert(node.id.clone(), next_id);
        nodes.push(node);
    }
    EpisodeLinkedList::from_persisted(
        nodes,
        &next_map,
        show.head_episode_id.as_deref(),
        show.current_episode_id.as_deref(),
    )
}

pub(super) fn load_linked_list(conn: &Connection, show: &ShowRecord) -> Result<EpisodeLinkedList> {
    load_linked_list_for(conn, show, &UserScope::Local)
}

pub(super) fn load_linked_list_for(
    conn: &Connection,
    show: &ShowRecord,
    scope: &UserScope,
) -> Result<EpisodeLinkedList> {
    let rows: Vec<(EpisodeNode, Option<String>)> = match scope {
        UserScope::Local => conn
            .prepare_cached("SELECT * FROM episodes WHERE show_id = ?1")?
            .query_map(params![&show.id], |r| row_to_episode_with_next(r, false))?
            .collect::<std::result::Result<Vec<_>, _>>()?,
        UserScope::User { id, .. } => conn
            .prepare_cached(
                "SELECT e.*,
                        COALESCE(ues.position_sec, 0.0) AS user_position_sec,
                        COALESCE(ues.watched, 0) AS user_watched
                 FROM episodes e
                 LEFT JOIN user_episode_state ues
                        ON ues.episode_id = e.id AND ues.user_id = ?2
                 WHERE e.show_id = ?1",
            )?
            .query_map(params![&show.id, id], |r| row_to_episode_with_next(r, true))?
            .collect::<std::result::Result<Vec<_>, _>>()?,
    };
    Ok(linked_list_from_rows(show, rows))
}

/// Fetch all episodes in a single query grouped by `show_id` with per-user watch state overlaid.
pub(super) fn load_all_episodes_by_show_for(
    conn: &Connection,
    scope: &UserScope,
) -> Result<HashMap<String, ShowEpisodeRows>> {
    let rows: Vec<(EpisodeNode, Option<String>)> = match scope {
        UserScope::Local => conn
            .prepare_cached("SELECT * FROM episodes")?
            .query_map([], |r| row_to_episode_with_next(r, false))?
            .collect::<std::result::Result<Vec<_>, _>>()?,
        UserScope::User { id, .. } => conn
            .prepare_cached(
                "SELECT e.*,
                        COALESCE(ues.position_sec, 0.0) AS user_position_sec,
                        COALESCE(ues.watched, 0) AS user_watched
                 FROM episodes e
                 LEFT JOIN user_episode_state ues
                        ON ues.episode_id = e.id AND ues.user_id = ?1",
            )?
            .query_map(params![id], |r| row_to_episode_with_next(r, true))?
            .collect::<std::result::Result<Vec<_>, _>>()?,
    };

    let mut episodes_by_show: HashMap<String, ShowEpisodeRows> = HashMap::new();
    for (node, next_id) in rows {
        let entry = episodes_by_show
            .entry(node.show_id.clone())
            .or_insert_with(|| (Vec::new(), HashMap::new()));
        entry.1.insert(node.id.clone(), next_id);
        entry.0.push(node);
    }
    Ok(episodes_by_show)
}

fn delete_removed_episodes(
    tx: &Transaction<'_>,
    show_id: &str,
    ll: &EpisodeLinkedList,
) -> Result<()> {
    // Delete only episodes no longer present in `ll` so `ON DELETE CASCADE` on
    // `user_episode_state` preserves per-user watch progress across rescans and reorders.
    let keep_ids: HashSet<&str> = ll.iter().map(|n| n.id.as_str()).collect();
    let existing_ids: Vec<String> = tx
        .prepare_cached("SELECT id FROM episodes WHERE show_id = ?1")?
        .query_map(params![show_id], |row| row.get::<_, String>(0))?
        .collect::<std::result::Result<Vec<_>, _>>()?;

    let mut del_stmt = tx.prepare_cached("DELETE FROM episodes WHERE id = ?1")?;
    for old_id in existing_ids {
        if !keep_ids.contains(old_id.as_str()) {
            del_stmt.execute(params![old_id])?;
        }
    }
    Ok(())
}

pub(super) fn persist_linked_list(
    tx: &Transaction<'_>,
    show_id: &str,
    ll: &EpisodeLinkedList,
    manual_order: Option<bool>,
    scanned_at: Option<&str>,
) -> Result<()> {
    delete_removed_episodes(tx, show_id, ll)?;

    if !ll.is_empty() {
        let mut stmt = tx.prepare_cached(EPISODE_UPSERT_SQL)?;
        for (node, prev_id, next_id) in ll.iter_with_links() {
            stmt.execute(params![
                &node.id,
                show_id,
                &node.file_path,
                &node.relative_path,
                &node.filename,
                &node.title,
                node.season,
                node.episode_number,
                node.disc,
                i64::from(node.is_extra),
                node.confidence,
                &node.sort_reason,
                prev_id,
                next_id,
                node.position_sec,
                node.duration_sec,
                i64::from(node.watched),
                node.file_size as i64,
                node.intro_start_sec,
                node.intro_end_sec,
                node.intro_confidence,
                &node.intro_source,
                node.outro_start_sec,
                &node.outro_source,
            ])?;
        }
    }

    tx.prepare_cached(
        "UPDATE shows
         SET head_episode_id = ?1,
             tail_episode_id = ?2,
             current_episode_id = ?3,
             manual_order = COALESCE(?4, manual_order),
             last_scanned_at = COALESCE(?5, last_scanned_at)
         WHERE id = ?6",
    )?
    .execute(params![
        ll.head_id(),
        ll.tail_id(),
        ll.current_id(),
        manual_order.map(i64::from),
        scanned_at,
        show_id,
    ])?;

    Ok(())
}

pub(super) fn set_current_episode_pointer_for(
    conn: &Connection,
    show_id: &str,
    episode_id: &str,
    scope: &UserScope,
) -> Result<()> {
    let now = utc_now();
    match scope {
        UserScope::Local => {
            conn.prepare_cached(
                "UPDATE shows SET current_episode_id = ?1, last_watched_at = ?2 WHERE id = ?3",
            )?
            .execute(params![episode_id, &now, show_id])?;
        }
        UserScope::User { id, .. } => {
            conn.prepare_cached(
                "INSERT INTO user_show_state (user_id, show_id, current_episode_id, last_watched_at)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(user_id, show_id) DO UPDATE SET
                     current_episode_id = excluded.current_episode_id,
                     last_watched_at = excluded.last_watched_at",
            )?
            .execute(params![id, show_id, episode_id, &now])?;
        }
    }
    Ok(())
}

pub(super) fn upsert_user_episode_state(
    conn: &Connection,
    user_id: &str,
    episode_id: &str,
    position_sec: f64,
    watched: bool,
    updated_at: &str,
) -> Result<()> {
    conn.prepare_cached(
        "INSERT INTO user_episode_state (user_id, episode_id, position_sec, watched, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT(user_id, episode_id) DO UPDATE SET
             position_sec = excluded.position_sec,
             watched = excluded.watched,
             updated_at = excluded.updated_at",
    )?
    .execute(params![
        user_id,
        episode_id,
        position_sec,
        i64::from(watched),
        updated_at,
    ])?;
    Ok(())
}

pub(super) fn build_node(
    show_id: &str,
    analyzed: AnalyzedEpisode,
    existing: Option<&EpisodeNode>,
) -> EpisodeNode {
    EpisodeNode {
        id: existing
            .map(|e| e.id.clone())
            .unwrap_or_else(|| Uuid::new_v4().to_string()),
        show_id: show_id.to_string(),
        file_path: analyzed.file_path,
        relative_path: analyzed.relative_path,
        filename: analyzed.filename,
        title: analyzed.title,
        season: analyzed.season,
        episode_number: analyzed.episode_number,
        disc: analyzed.disc,
        is_extra: analyzed.is_extra,
        confidence: analyzed.confidence,
        sort_reason: analyzed.sort_reason,
        position_sec: existing.map_or(0.0, |e| e.position_sec),
        duration_sec: existing.map_or(0.0, |e| e.duration_sec),
        watched: existing.is_some_and(|e| e.watched),
        file_size: analyzed.file_size,
        intro_start_sec: existing.and_then(|e| e.intro_start_sec),
        intro_end_sec: existing.and_then(|e| e.intro_end_sec),
        intro_confidence: existing.map_or(0.0, |e| e.intro_confidence),
        intro_source: existing.map(|e| e.intro_source.clone()).unwrap_or_default(),
        outro_start_sec: existing.and_then(|e| e.outro_start_sec),
        outro_source: existing.map(|e| e.outro_source.clone()).unwrap_or_default(),
    }
}

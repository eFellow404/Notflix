//! Row mappers, entity fetch helpers, error mapping, and stale-row cleanup.

use chrono::{DateTime, Utc};
use rusqlite::{params, Connection, OptionalExtension, Row};

use crate::error::{NotflixError, Result};
use crate::linked_list::EpisodeNode;
use crate::storage::shows::ShowRecord;
use crate::storage::users::UserScope;

const SHOWS_ORDERED_SQL: &str = "\
SELECT s.*, u.username AS owner_username
FROM shows s
LEFT JOIN users u ON u.id = s.owner_user_id
ORDER BY
    CASE WHEN s.last_watched_at IS NULL THEN 1 ELSE 0 END,
    s.last_watched_at DESC,
    s.created_at DESC";

pub(in crate::storage) fn is_rfc3339_expired(ts: &str, cutoff: DateTime<Utc>) -> bool {
    match DateTime::parse_from_rfc3339(ts) {
        Ok(parsed) => parsed.with_timezone(&Utc) <= cutoff,
        Err(_) => true,
    }
}

/// Map a SQLite `ConstraintViolation` to [`NotflixError::Conflict`], wrapping other errors.
pub(in crate::storage) fn map_constraint_err(
    err: rusqlite::Error,
    conflict_msg: impl FnOnce() -> String,
) -> NotflixError {
    if matches!(
        err,
        rusqlite::Error::SqliteFailure(ref f, _)
            if f.code == rusqlite::ErrorCode::ConstraintViolation
    ) {
        NotflixError::Conflict(conflict_msg())
    } else {
        NotflixError::Database(err)
    }
}

/// Resolve an incoming duration according to scope rules: local mode accepts any positive finite
/// duration, while multi-user mode only fills in missing (`<= 0.0`) shared durations.
pub(in crate::storage) fn resolve_scoped_duration(
    scope: &UserScope,
    existing_dur: f64,
    incoming_dur: Option<f64>,
) -> f64 {
    let valid_incoming = incoming_dur.filter(|d| d.is_finite() && *d > 0.0);
    match (scope, valid_incoming) {
        (UserScope::Local, Some(d)) => d,
        (UserScope::User { .. }, Some(d)) if existing_dur <= 0.0 => d,
        _ => existing_dur,
    }
}

/// Delete rows whose RFC 3339 timestamp column is at or before `cutoff`.
///
/// `select_sql` must return `(id, timestamp, payload)` where `payload` may be `NULL`,
/// and `delete_sql` must delete by `id` bound to `?1`. Returns `(deleted_count, payloads)`.
pub(in crate::storage) fn delete_stale_timestamped_rows(
    conn: &mut Connection,
    select_sql: &str,
    delete_sql: &str,
    cutoff: DateTime<Utc>,
) -> Result<(usize, Vec<String>)> {
    let tx = conn.transaction()?;
    let stale: Vec<(String, Option<String>)> = tx
        .prepare_cached(select_sql)?
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<String>>(2)?,
            ))
        })?
        .filter_map(|row| match row {
            Ok((id, ts, payload)) if is_rfc3339_expired(&ts, cutoff) => Some(Ok((id, payload))),
            Ok(_) => None,
            Err(e) => Some(Err(e)),
        })
        .collect::<std::result::Result<Vec<_>, _>>()?;

    let mut deleted = 0usize;
    let mut payloads = Vec::new();
    if !stale.is_empty() {
        let mut del = tx.prepare_cached(delete_sql)?;
        for (id, payload) in stale {
            deleted += del.execute(params![&id])?;
            if let Some(p) = payload {
                payloads.push(p);
            }
        }
    }
    tx.commit()?;
    Ok((deleted, payloads))
}

fn non_empty_or(val: Option<String>, fallback: &str) -> String {
    val.filter(|s| !s.is_empty())
        .unwrap_or_else(|| fallback.to_string())
}

/// Map a `shows` row into a [`ShowRecord`] without touching the filesystem.
///
/// Leaves `folder_exists` as `None` so callers can populate it after dropping the SQLite lock.
pub(in crate::storage) fn row_to_show(row: &Row<'_>) -> rusqlite::Result<ShowRecord> {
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

pub(in crate::storage) fn row_to_node(row: &Row<'_>) -> rusqlite::Result<EpisodeNode> {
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

pub(in crate::storage) fn fetch_show(
    conn: &Connection,
    show_id: &str,
) -> Result<Option<ShowRecord>> {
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

pub(in crate::storage) fn fetch_episode(
    conn: &Connection,
    episode_id: &str,
) -> Result<Option<EpisodeNode>> {
    Ok(conn
        .prepare_cached("SELECT * FROM episodes WHERE id = ?1")?
        .query_row(params![episode_id], row_to_node)
        .optional()?)
}

pub(super) fn apply_show_user_state(
    show: &mut ShowRecord,
    user_current: Option<String>,
    user_last_watched: Option<String>,
    scope: &UserScope,
) {
    show.can_manage = scope.can_manage_show(show);
    show.current_episode_id = user_current.or_else(|| show.head_episode_id.clone());
    show.last_watched_at = user_last_watched;
}

pub(in crate::storage) fn fetch_shows_for(
    conn: &Connection,
    scope: &UserScope,
) -> Result<Vec<ShowRecord>> {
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

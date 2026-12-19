//! Episode linked-list persistence and per-user watch-state overlay helpers.

use std::collections::{HashMap, HashSet};

use rusqlite::{params, Connection, OptionalExtension, Row, Transaction};
use uuid::Uuid;

use crate::error::{NotflixError, Result};
use crate::intelligence::AnalyzedEpisode;
use crate::linked_list::{EpisodeLinkedList, EpisodeNode};
use crate::storage::shows::ShowRecord;
use crate::storage::users::UserScope;
use crate::util::utc_now;

use super::mappers::{apply_show_user_state, fetch_show, row_to_node};

const EPISODE_UPSERT_SQL: &str = "\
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

pub(in crate::storage) type ShowEpisodeRows = (Vec<EpisodeNode>, HashMap<String, Option<String>>);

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

pub(in crate::storage) fn overlay_show_user_state(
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

pub(in crate::storage) fn overlay_show_for_scope(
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

pub(in crate::storage) fn overlay_episode_for_scope(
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

pub(in crate::storage) fn linked_list_from_rows(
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

pub(in crate::storage) fn load_linked_list(
    conn: &Connection,
    show: &ShowRecord,
) -> Result<EpisodeLinkedList> {
    load_linked_list_for(conn, show, &UserScope::Local)
}

pub(in crate::storage) fn load_linked_list_for(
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

/// Reload a show after mutation and return its linked list overlaid for `scope`.
pub(in crate::storage) fn reload_overlaid_list_for(
    conn: &Connection,
    show_id: &str,
    fallback_ll: EpisodeLinkedList,
    scope: &UserScope,
    missing_msg: &str,
) -> Result<(ShowRecord, EpisodeLinkedList)> {
    let mut updated_show = fetch_show(conn, show_id)?
        .ok_or_else(|| NotflixError::Internal(missing_msg.to_string()))?;
    let ll = if scope.is_local() {
        fallback_ll
    } else {
        overlay_show_user_state(conn, &mut updated_show, scope)?;
        load_linked_list_for(conn, &updated_show, scope)?
    };
    Ok((updated_show, ll))
}

/// Fetch all episodes in a single query grouped by `show_id` with per-user watch state overlaid.
pub(in crate::storage) fn load_all_episodes_by_show_for(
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

pub(in crate::storage) fn persist_linked_list(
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

pub(in crate::storage) fn set_current_episode_pointer_for(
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

pub(in crate::storage) fn upsert_user_episode_state(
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

pub(in crate::storage) fn build_node(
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

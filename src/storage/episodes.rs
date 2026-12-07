//! Episode traversal, reordering, progress tracking, and intro/outro marker persistence.

use std::collections::HashMap;

use rusqlite::{params, OptionalExtension, Transaction};

use crate::error::{NotflixError, Result};
use crate::intro_detector::IntroSpan;
use crate::linked_list::{EpisodeJson, EpisodeLinkedList, EpisodeNode};
use crate::util::{finite_non_negative, finite_unit, utc_now};

use super::schema::{
    fetch_episode, fetch_show, load_linked_list, load_linked_list_for, overlay_episode_for_scope,
    overlay_show_for_scope, overlay_show_user_state, persist_linked_list, row_to_node,
    set_current_episode_pointer_for, upsert_user_episode_state, MIN_INTRO_DURATION_SEC,
    WATCHED_THRESHOLD,
};
use super::shows::ShowRecord;
use super::users::UserScope;
use super::NotflixStore;

impl NotflixStore {
    /// Set the active episode pointer for a show and update `last_watched_at`.
    pub fn select_episode(&self, show_id: &str, episode_id: &str) -> Result<Option<EpisodeNode>> {
        self.select_episode_for(show_id, episode_id, &UserScope::Local)
    }

    /// Set the active episode pointer for `scope`, updating `user_show_state` in multi-user mode.
    pub fn select_episode_for(
        &self,
        show_id: &str,
        episode_id: &str,
        scope: &UserScope,
    ) -> Result<Option<EpisodeNode>> {
        let conn = self.lock_conn()?;
        if !scope.is_local() {
            let Some(show) = fetch_show(&conn, show_id)? else {
                return Ok(None);
            };
            if !scope.can_view_show(&show) {
                return Ok(None);
            }
        }
        let Some(mut node) = fetch_episode(&conn, episode_id)?.filter(|ep| ep.show_id == show_id)
        else {
            return Ok(None);
        };
        set_current_episode_pointer_for(&conn, show_id, &node.id, scope)?;
        overlay_episode_for_scope(&conn, &mut node, scope)?;
        Ok(Some(node))
    }

    fn step_episode_for(
        &self,
        show_id: &str,
        forward: bool,
        scope: &UserScope,
    ) -> Result<Option<(EpisodeNode, EpisodeLinkedList)>> {
        let conn = self.lock_conn()?;
        let Some(raw_show) = fetch_show(&conn, show_id)? else {
            return Ok(None);
        };
        let Some(show) = overlay_show_for_scope(&conn, raw_show, scope)? else {
            return Ok(None);
        };
        let mut ll = load_linked_list_for(&conn, &show, scope)?;
        let maybe_node = if forward {
            ll.advance_next()
        } else {
            ll.step_prev()
        };
        let Some(node) = maybe_node.cloned() else {
            return Ok(None);
        };
        set_current_episode_pointer_for(&conn, show_id, &node.id, scope)?;
        Ok(Some((node, ll)))
    }

    /// Advance the show's current episode pointer forward by one node.
    pub fn advance_next(&self, show_id: &str) -> Result<Option<(EpisodeNode, EpisodeLinkedList)>> {
        self.advance_next_for(show_id, &UserScope::Local)
    }

    /// Advance the show's current episode pointer forward by one node for `scope`.
    pub fn advance_next_for(
        &self,
        show_id: &str,
        scope: &UserScope,
    ) -> Result<Option<(EpisodeNode, EpisodeLinkedList)>> {
        self.step_episode_for(show_id, true, scope)
    }

    /// Step the show's current episode pointer backward by one node.
    pub fn step_prev(&self, show_id: &str) -> Result<Option<(EpisodeNode, EpisodeLinkedList)>> {
        self.step_prev_for(show_id, &UserScope::Local)
    }

    /// Step the show's current episode pointer backward by one node for `scope`.
    pub fn step_prev_for(
        &self,
        show_id: &str,
        scope: &UserScope,
    ) -> Result<Option<(EpisodeNode, EpisodeLinkedList)>> {
        self.step_episode_for(show_id, false, scope)
    }

    /// Move an episode to `target_index` in the linked list and mark the show as manually ordered.
    pub fn reorder_episode(
        &self,
        show_id: &str,
        episode_id: &str,
        target_index: isize,
    ) -> Result<Option<EpisodeLinkedList>> {
        self.reorder_episode_for(show_id, episode_id, target_index, &UserScope::Local)
    }

    /// Move an episode to `target_index` after enforcing `can_manage_show`, returning the
    /// reordered linked list overlaid for `scope`.
    pub fn reorder_episode_for(
        &self,
        show_id: &str,
        episode_id: &str,
        target_index: isize,
        scope: &UserScope,
    ) -> Result<Option<EpisodeLinkedList>> {
        let mut conn = self.lock_conn()?;
        let tx = conn.transaction()?;

        let Some(show) = fetch_show(&tx, show_id)? else {
            return Ok(None);
        };
        scope.ensure_can_manage(&show, "reorder episodes for")?;

        let mut ll = load_linked_list(&tx, &show)?;
        if !ll.move_node(episode_id, target_index) {
            return Ok(None);
        }
        persist_linked_list(&tx, show_id, &ll, Some(true), None)?;

        let result_ll = if scope.is_local() {
            ll
        } else {
            let mut updated_show = fetch_show(&tx, show_id)?.ok_or_else(|| {
                NotflixError::Internal("Reordered show could not be loaded".to_string())
            })?;
            overlay_show_user_state(&tx, &mut updated_show, scope)?;
            load_linked_list_for(&tx, &updated_show, scope)?
        };
        tx.commit()?;
        Ok(Some(result_ll))
    }

    /// Fetch a single episode node by ID.
    pub fn get_episode(&self, episode_id: &str) -> Result<Option<EpisodeNode>> {
        let conn = self.lock_conn()?;
        fetch_episode(&conn, episode_id)
    }

    /// Fetch a single episode and its parent [`ShowRecord`] visible to `scope`, overlaying
    /// `user_episode_state` and `user_show_state` in multi-user mode.
    pub fn get_episode_for(
        &self,
        episode_id: &str,
        scope: &UserScope,
    ) -> Result<Option<(EpisodeNode, ShowRecord)>> {
        let (ep, mut show) = {
            let conn = self.lock_conn()?;
            let Some(mut ep) = fetch_episode(&conn, episode_id)? else {
                return Ok(None);
            };
            let Some(raw_show) = fetch_show(&conn, &ep.show_id)? else {
                return Ok(None);
            };
            let Some(show) = overlay_show_for_scope(&conn, raw_show, scope)? else {
                return Ok(None);
            };
            overlay_episode_for_scope(&conn, &mut ep, scope)?;
            (ep, show)
        };

        show.populate_folder_exists();
        Ok(Some((ep, show)))
    }

    /// Return persisted `(prev_episode_id, next_episode_id)` links for an episode.
    pub fn get_episode_links(&self, episode_id: &str) -> Result<(Option<String>, Option<String>)> {
        let conn = self.lock_conn()?;
        let links = conn
            .prepare_cached("SELECT prev_episode_id, next_episode_id FROM episodes WHERE id = ?1")?
            .query_row(params![episode_id], |row| Ok((row.get(0)?, row.get(1)?)))
            .optional()?;
        Ok(links.unwrap_or((None, None)))
    }

    /// Fetch an episode serialized with its persisted `prev_id` and `next_id`.
    pub fn get_episode_json(&self, episode_id: &str) -> Result<Option<EpisodeJson>> {
        let conn = self.lock_conn()?;
        let ep = conn
            .prepare_cached("SELECT * FROM episodes WHERE id = ?1")?
            .query_row(params![episode_id], |row| {
                let node = row_to_node(row)?;
                let prev_id: Option<String> = row.get("prev_episode_id")?;
                let next_id: Option<String> = row.get("next_episode_id")?;
                Ok(node.to_json(prev_id, next_id, None))
            })
            .optional()?;
        Ok(ep)
    }

    /// Serialize an existing [`EpisodeNode`] together with its persisted `prev_id` and `next_id`.
    pub fn episode_to_json_with_links(&self, node: &EpisodeNode) -> Result<EpisodeJson> {
        let (prev_id, next_id) = self.get_episode_links(&node.id)?;
        Ok(node.to_json(prev_id, next_id, None))
    }

    /// Update playback position, duration, and watched status for an episode.
    pub fn update_progress(
        &self,
        episode_id: &str,
        position_sec: Option<f64>,
        duration_sec: Option<f64>,
        watched: Option<bool>,
        set_current: Option<bool>,
        reset_position: bool,
    ) -> Result<Option<EpisodeNode>> {
        self.update_progress_for(
            episode_id,
            position_sec,
            duration_sec,
            watched,
            set_current,
            reset_position,
            &UserScope::Local,
        )
    }

    /// Update playback position, duration, and watched status for `scope`.
    ///
    /// In multi-user mode, writes per-user progress into `user_episode_state` and `user_show_state`,
    /// and updates shared `episodes.duration_sec` only when `episodes.duration_sec <= 0.0` and a
    /// positive finite duration is supplied.
    #[allow(clippy::too_many_arguments)]
    pub fn update_progress_for(
        &self,
        episode_id: &str,
        position_sec: Option<f64>,
        duration_sec: Option<f64>,
        watched: Option<bool>,
        set_current: Option<bool>,
        reset_position: bool,
        scope: &UserScope,
    ) -> Result<Option<EpisodeNode>> {
        let mut conn = self.lock_conn()?;
        let tx = conn.transaction()?;

        let Some(mut existing) = fetch_episode(&tx, episode_id)? else {
            return Ok(None);
        };
        if !scope.is_local() {
            let Some(show) = fetch_show(&tx, &existing.show_id)? else {
                return Ok(None);
            };
            if !scope.can_view_show(&show) {
                return Ok(None);
            }
            overlay_episode_for_scope(&tx, &mut existing, scope)?;
        }

        let mut pos = if reset_position {
            0.0
        } else if let Some(p) = position_sec {
            finite_non_negative(p)
        } else {
            existing.position_sec
        };

        let incoming_dur = duration_sec.filter(|d| d.is_finite() && *d > 0.0);
        let dur = match (scope, incoming_dur) {
            (UserScope::Local, Some(d)) => d,
            (UserScope::User { .. }, Some(d)) if existing.duration_sec <= 0.0 => d,
            _ => existing.duration_sec,
        };
        if dur > 0.0 && pos > dur {
            pos = dur;
        }

        let is_watched = watched
            .unwrap_or_else(|| existing.watched || (dur > 0.0 && (pos / dur) >= WATCHED_THRESHOLD));

        match scope {
            UserScope::Local => {
                tx.prepare_cached(
                    "UPDATE episodes SET position_sec = ?1, duration_sec = ?2, watched = ?3 WHERE id = ?4",
                )?
                .execute(params![pos, dur, i64::from(is_watched), episode_id])?;
            }
            UserScope::User { id, .. } => {
                if dur != existing.duration_sec {
                    tx.prepare_cached("UPDATE episodes SET duration_sec = ?1 WHERE id = ?2")?
                        .execute(params![dur, episode_id])?;
                }
                upsert_user_episode_state(&tx, id, episode_id, pos, is_watched, &utc_now())?;
            }
        }

        if set_current.unwrap_or(position_sec.is_some()) {
            set_current_episode_pointer_for(&tx, &existing.show_id, episode_id, scope)?;
        }

        tx.commit()?;
        existing.position_sec = pos;
        existing.duration_sec = dur;
        existing.watched = is_watched;
        Ok(Some(existing))
    }

    /// Bulk mark episodes watched or unwatched without altering the active playback pointer.
    pub fn set_episodes_watched(
        &self,
        show_id: &str,
        episode_ids: &[String],
        watched: bool,
        reset_position: bool,
    ) -> Result<Option<EpisodeLinkedList>> {
        self.set_episodes_watched_for(
            show_id,
            episode_ids,
            watched,
            reset_position,
            &UserScope::Local,
        )
    }

    /// Bulk mark episodes watched or unwatched for `scope` without altering the active pointer.
    pub fn set_episodes_watched_for(
        &self,
        show_id: &str,
        episode_ids: &[String],
        watched: bool,
        reset_position: bool,
        scope: &UserScope,
    ) -> Result<Option<EpisodeLinkedList>> {
        let mut conn = self.lock_conn()?;
        let tx = conn.transaction()?;

        let Some(raw_show) = fetch_show(&tx, show_id)? else {
            return Ok(None);
        };
        let Some(show) = overlay_show_for_scope(&tx, raw_show, scope)? else {
            return Ok(None);
        };

        if !episode_ids.is_empty() {
            let flag = i64::from(watched);
            let reset_flag = i64::from(reset_position);
            match scope {
                UserScope::Local => {
                    let mut stmt = tx.prepare_cached(
                        "UPDATE episodes
                         SET watched = ?1,
                             position_sec = CASE WHEN ?2 THEN 0.0 ELSE position_sec END
                         WHERE id = ?3 AND show_id = ?4",
                    )?;
                    for ep_id in episode_ids {
                        stmt.execute(params![flag, reset_flag, ep_id, show_id])?;
                    }
                }
                UserScope::User { id, .. } => {
                    let now = utc_now();
                    let mut stmt = tx.prepare_cached(
                        "INSERT INTO user_episode_state (user_id, episode_id, position_sec, watched, updated_at)
                         SELECT ?1, id, 0.0, ?2, ?3 FROM episodes WHERE id = ?4 AND show_id = ?5
                         ON CONFLICT(user_id, episode_id) DO UPDATE SET
                             position_sec = CASE WHEN ?6 THEN 0.0 ELSE user_episode_state.position_sec END,
                             watched = excluded.watched,
                             updated_at = excluded.updated_at",
                    )?;
                    for ep_id in episode_ids {
                        stmt.execute(params![id, flag, &now, ep_id, show_id, reset_flag])?;
                    }
                }
            }
        }

        let ll = load_linked_list_for(&tx, &show, scope)?;
        tx.commit()?;
        Ok(Some(ll))
    }

    /// Alias for [`Self::set_episodes_watched_for`] to bulk-mark a show's episodes watched/unwatched.
    pub fn mark_show_watched_for(
        &self,
        show_id: &str,
        episode_ids: &[String],
        watched: bool,
        reset_position: bool,
        scope: &UserScope,
    ) -> Result<Option<EpisodeLinkedList>> {
        self.set_episodes_watched_for(show_id, episode_ids, watched, reset_position, scope)
    }

    /// Save or clear an episode's intro timestamp range.
    pub fn set_episode_intro(
        &self,
        episode_id: &str,
        intro_start_sec: Option<f64>,
        intro_end_sec: Option<f64>,
        confidence: f64,
        source: &str,
    ) -> Result<Option<EpisodeNode>> {
        self.set_episode_intro_for(
            episode_id,
            intro_start_sec,
            intro_end_sec,
            confidence,
            source,
            &UserScope::Local,
        )
    }

    /// Save or clear an episode's intro timestamp range after enforcing `can_manage_show` on
    /// its parent show.
    pub fn set_episode_intro_for(
        &self,
        episode_id: &str,
        intro_start_sec: Option<f64>,
        intro_end_sec: Option<f64>,
        confidence: f64,
        source: &str,
        scope: &UserScope,
    ) -> Result<Option<EpisodeNode>> {
        let conn = self.lock_conn()?;
        let Some(mut node) = fetch_episode(&conn, episode_id)? else {
            return Ok(None);
        };
        if !scope.is_local() {
            let Some(show) = fetch_show(&conn, &node.show_id)? else {
                return Ok(None);
            };
            scope.ensure_can_manage(&show, "edit intro markers for")?;
        }

        let (start, end, conf, src) = match (intro_start_sec, intro_end_sec) {
            (Some(start_raw), Some(end_raw)) => {
                let start = finite_non_negative(start_raw);
                let end = finite_non_negative(end_raw);
                if end <= start + MIN_INTRO_DURATION_SEC {
                    return Err(NotflixError::BadRequest(
                        "intro_end_sec must be greater than intro_start_sec".to_string(),
                    ));
                }
                (Some(start), Some(end), finite_unit(confidence), source)
            }
            _ => (None, None, 0.0, ""),
        };

        conn.prepare_cached(
            "UPDATE episodes
             SET intro_start_sec = ?1, intro_end_sec = ?2,
                 intro_confidence = ?3, intro_source = ?4
             WHERE id = ?5",
        )?
        .execute(params![start, end, conf, src, episode_id])?;

        node.intro_start_sec = start;
        node.intro_end_sec = end;
        node.intro_confidence = conf;
        node.intro_source = src.to_string();

        overlay_episode_for_scope(&conn, &mut node, scope)?;
        Ok(Some(node))
    }

    fn update_show_markers(
        &self,
        show_id: &str,
        apply: impl FnOnce(&Transaction<'_>) -> Result<()>,
    ) -> Result<Option<(ShowRecord, EpisodeLinkedList)>> {
        let (mut updated_show, ll) = {
            let mut conn = self.lock_conn()?;
            let tx = conn.transaction()?;

            if fetch_show(&tx, show_id)?.is_none() {
                return Ok(None);
            }
            apply(&tx)?;

            let updated_show = fetch_show(&tx, show_id)?.ok_or_else(|| {
                NotflixError::Internal("Updated show could not be loaded".to_string())
            })?;
            let ll = load_linked_list(&tx, &updated_show)?;
            tx.commit()?;
            (updated_show, ll)
        };

        updated_show.populate_folder_exists();
        Ok(Some((updated_show, ll)))
    }

    /// Persist detected intro spans for episodes in a show.
    pub fn save_show_intros(
        &self,
        show_id: &str,
        intros: &HashMap<String, IntroSpan>,
        preserve_manual: bool,
        mark_scanned: bool,
    ) -> Result<Option<(ShowRecord, EpisodeLinkedList)>> {
        self.update_show_markers(show_id, |tx| {
            if !intros.is_empty() {
                let preserve = i64::from(preserve_manual);
                let mut stmt = tx.prepare_cached(
                    "UPDATE episodes
                     SET intro_start_sec = ?1, intro_end_sec = ?2,
                         intro_confidence = ?3, intro_source = ?4
                     WHERE id = ?5 AND show_id = ?6
                       AND (?7 = 0 OR COALESCE(intro_source, '') != 'manual')",
                )?;
                for (ep_id, span) in intros {
                    stmt.execute(params![
                        finite_non_negative(span.start_sec),
                        finite_non_negative(span.end_sec),
                        finite_unit(span.confidence),
                        &span.source,
                        ep_id,
                        show_id,
                        preserve,
                    ])?;
                }
            }
            if mark_scanned {
                tx.prepare_cached("UPDATE shows SET intro_scanned_at = ?1 WHERE id = ?2")?
                    .execute(params![utc_now(), show_id])?;
            }
            Ok(())
        })
    }

    /// Persist detected outro/credits timestamps for episodes in a show.
    pub fn save_show_outros(
        &self,
        show_id: &str,
        outros: &HashMap<String, IntroSpan>,
        preserve_manual: bool,
    ) -> Result<Option<(ShowRecord, EpisodeLinkedList)>> {
        self.update_show_markers(show_id, |tx| {
            if !outros.is_empty() {
                let preserve = i64::from(preserve_manual);
                let mut stmt = tx.prepare_cached(
                    "UPDATE episodes
                     SET outro_start_sec = ?1, outro_source = ?2
                     WHERE id = ?3 AND show_id = ?4
                       AND (?5 = 0 OR COALESCE(outro_source, '') != 'manual')",
                )?;
                for (ep_id, span) in outros {
                    stmt.execute(params![
                        finite_non_negative(span.start_sec),
                        &span.source,
                        ep_id,
                        show_id,
                        preserve,
                    ])?;
                }
            }
            Ok(())
        })
    }
}

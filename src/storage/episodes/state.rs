//! Episode progress updates, bulk watched flags, and intro/outro marker persistence.

use std::collections::HashMap;

use rusqlite::{params, Transaction};

use crate::error::{NotflixError, Result};
use crate::intro_detector::IntroSpan;
use crate::linked_list::{EpisodeLinkedList, EpisodeNode};
use crate::storage::schema::{
    fetch_episode, fetch_show, load_linked_list, load_linked_list_for, overlay_episode_for_scope,
    overlay_show_for_scope, resolve_scoped_duration, set_current_episode_pointer_for,
    upsert_user_episode_state, MIN_INTRO_DURATION_SEC, WATCHED_THRESHOLD,
};
use crate::storage::shows::ShowRecord;
use crate::storage::users::UserScope;
use crate::storage::NotflixStore;
use crate::util::{finite_non_negative, finite_unit, utc_now};

impl NotflixStore {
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

        let dur = resolve_scoped_duration(scope, existing.duration_sec, duration_sec);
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

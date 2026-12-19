//! Episode traversal, reordering, progress tracking, and intro/outro marker persistence.

mod state;

use rusqlite::{params, OptionalExtension};

use crate::error::Result;
use crate::linked_list::{EpisodeJson, EpisodeLinkedList, EpisodeNode};
use crate::storage::schema::{
    fetch_episode, fetch_show, load_linked_list, load_linked_list_for, overlay_episode_for_scope,
    overlay_show_for_scope, persist_linked_list, reload_overlaid_list_for, row_to_node,
    set_current_episode_pointer_for,
};
use crate::storage::shows::ShowRecord;
use crate::storage::users::UserScope;
use crate::storage::NotflixStore;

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

        let (_, result_ll) = reload_overlaid_list_for(
            &tx,
            show_id,
            ll,
            scope,
            "Reordered show could not be loaded",
        )?;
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
}

//! Show folder scanning, initial insertion, and non-destructive episode reconciliation.

use std::collections::HashMap;
use std::path::Path;

use rusqlite::{params, OptionalExtension, Transaction};
use uuid::Uuid;

use crate::error::{NotflixError, Result};
use crate::intelligence::{scan_and_order_folder, AnalyzedEpisode};
use crate::linked_list::{EpisodeLinkedList, EpisodeNode};
use crate::storage::schema::{
    build_node, fetch_show, load_linked_list, persist_linked_list, reload_overlaid_list_for,
};
use crate::storage::users::UserScope;
use crate::storage::NotflixStore;
use crate::util::{resolve_path, utc_now};

use super::{validate_media_type, validate_visibility, RescanDiff, ShowRecord};

struct ShowMeta<'a> {
    media_type: &'a str,
    owner_user_id: Option<&'a str>,
    visibility: &'a str,
    is_managed_upload: bool,
}

fn reconcile_rescanned_episodes(
    show_id: &str,
    existing_ll: &EpisodeLinkedList,
    analyzed: Vec<AnalyzedEpisode>,
    keep_manual: bool,
) -> (EpisodeLinkedList, RescanDiff) {
    let old_by_rel: HashMap<&str, (usize, &EpisodeNode)> = existing_ll
        .iter()
        .enumerate()
        .map(|(idx, n)| (n.relative_path.as_str(), (idx, n)))
        .collect();
    let old_current_rel = existing_ll.current().map(|n| n.relative_path.as_str());

    let unchanged = analyzed
        .iter()
        .filter(|item| old_by_rel.contains_key(item.relative_path.as_str()))
        .count();
    let added = analyzed.len().saturating_sub(unchanged);
    let removed = old_by_rel.len().saturating_sub(unchanged);

    let ordered_nodes: Vec<EpisodeNode> = if keep_manual {
        let mut surviving = Vec::with_capacity(unchanged);
        let mut added_nodes = Vec::with_capacity(added);
        for item in analyzed {
            if let Some(&(old_idx, old_node)) = old_by_rel.get(item.relative_path.as_str()) {
                surviving.push((old_idx, build_node(show_id, item, Some(old_node))));
            } else {
                added_nodes.push(build_node(show_id, item, None));
            }
        }
        surviving.sort_unstable_by_key(|(idx, _)| *idx);
        surviving
            .into_iter()
            .map(|(_, node)| node)
            .chain(added_nodes)
            .collect()
    } else {
        analyzed
            .into_iter()
            .map(|item| {
                let existing = old_by_rel
                    .get(item.relative_path.as_str())
                    .map(|&(_, node)| node);
                build_node(show_id, item, existing)
            })
            .collect()
    };

    let new_current_id = old_current_rel.and_then(|cur_rel| {
        ordered_nodes
            .iter()
            .find(|node| node.relative_path == cur_rel)
            .map(|node| node.id.clone())
    });

    let new_ll = EpisodeLinkedList::from_ordered_nodes(ordered_nodes, new_current_id.as_deref());
    let diff = RescanDiff {
        added,
        removed,
        unchanged,
        total: new_ll.len(),
    };
    (new_ll, diff)
}

fn reconcile_existing_show_tx(
    tx: &Transaction<'_>,
    show_id: &str,
    analyzed: Vec<AnalyzedEpisode>,
    explicit_name: Option<&str>,
    meta: &ShowMeta<'_>,
    now: &str,
) -> Result<(ShowRecord, EpisodeLinkedList)> {
    let existing_show = fetch_show(tx, show_id)?
        .ok_or_else(|| NotflixError::Internal("Existing show could not be loaded".to_string()))?;
    let existing_ll = load_linked_list(tx, &existing_show)?;
    let (new_ll, diff) =
        reconcile_rescanned_episodes(show_id, &existing_ll, analyzed, existing_show.manual_order);
    persist_linked_list(tx, show_id, &new_ll, None, Some(now))?;

    let owner_matches = existing_show.owner_user_id.is_none()
        || existing_show.owner_user_id.as_deref() == meta.owner_user_id;
    let clear_intro_scan = diff.added > 0
        || (owner_matches && existing_show.media_type == "movie" && meta.media_type == "tv");
    if owner_matches {
        let updated_owner = existing_show
            .owner_user_id
            .as_deref()
            .or(meta.owner_user_id);
        let managed_flag = i64::from(existing_show.is_managed_upload || meta.is_managed_upload);
        tx.prepare_cached(
            "UPDATE shows
             SET name = COALESCE(?1, name),
                 media_type = ?2,
                 owner_user_id = ?3,
                 visibility = ?4,
                 is_managed_upload = ?5
             WHERE id = ?6",
        )?
        .execute(params![
            explicit_name,
            meta.media_type,
            updated_owner,
            meta.visibility,
            managed_flag,
            show_id,
        ])?;
    }
    if clear_intro_scan {
        tx.execute(
            "UPDATE shows SET intro_scanned_at = NULL WHERE id = ?1",
            params![show_id],
        )?;
    }

    let updated_show = fetch_show(tx, show_id)?
        .ok_or_else(|| NotflixError::Internal("Updated show could not be loaded".to_string()))?;
    Ok((updated_show, new_ll))
}

fn insert_new_show_tx(
    tx: &Transaction<'_>,
    show_name: &str,
    resolved_str: &str,
    analyzed: Vec<AnalyzedEpisode>,
    meta: &ShowMeta<'_>,
    now: &str,
) -> Result<(ShowRecord, EpisodeLinkedList)> {
    let show_id = Uuid::new_v4().to_string();
    tx.execute(
        "INSERT INTO shows (
            id, name, folder_path, head_episode_id, tail_episode_id,
            current_episode_id, manual_order, created_at, last_scanned_at, last_watched_at,
            media_type, owner_user_id, visibility, is_managed_upload
        ) VALUES (?1, ?2, ?3, NULL, NULL, NULL, 0, ?4, ?5, NULL, ?6, ?7, ?8, ?9)",
        params![
            &show_id,
            show_name,
            resolved_str,
            now,
            now,
            meta.media_type,
            meta.owner_user_id,
            meta.visibility,
            i64::from(meta.is_managed_upload),
        ],
    )?;

    let nodes: Vec<EpisodeNode> = analyzed
        .into_iter()
        .map(|item| build_node(&show_id, item, None))
        .collect();
    let ll = EpisodeLinkedList::from_ordered_nodes(nodes, None);
    persist_linked_list(tx, &show_id, &ll, Some(false), Some(now))?;

    let show = fetch_show(tx, &show_id)?
        .ok_or_else(|| NotflixError::Internal("Inserted show could not be loaded".to_string()))?;
    Ok((show, ll))
}

impl NotflixStore {
    fn add_show_internal(
        &self,
        folder_path: &str,
        name: Option<&str>,
        meta: ShowMeta<'_>,
        reconcile_existing: bool,
    ) -> Result<(ShowRecord, EpisodeLinkedList)> {
        let resolved = resolve_path(Path::new(folder_path));
        if !resolved.is_dir() {
            return Err(NotflixError::NotFound(format!(
                "Folder not found: {folder_path}"
            )));
        }

        let analyzed = scan_and_order_folder(resolved.as_path())?;
        let fallback_name = resolved
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("Show")
            .to_string();
        let explicit_name = name
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let show_name = explicit_name.clone().unwrap_or(fallback_name);

        let now = utc_now();
        let resolved_str = resolved.to_string_lossy().into_owned();

        let (mut show, ll) = {
            let mut conn = self.lock_conn()?;
            let tx = conn.transaction()?;

            let existing_id: Option<String> = tx
                .query_row(
                    "SELECT id FROM shows WHERE folder_path = ?1",
                    params![&resolved_str],
                    |row| row.get(0),
                )
                .optional()?;

            let result = if let Some(show_id) = existing_id {
                if !reconcile_existing {
                    return Err(NotflixError::Conflict(format!(
                        "Folder is already in your library: {resolved_str}"
                    )));
                }
                reconcile_existing_show_tx(
                    &tx,
                    &show_id,
                    analyzed,
                    explicit_name.as_deref(),
                    &meta,
                    &now,
                )?
            } else {
                insert_new_show_tx(&tx, &show_name, &resolved_str, analyzed, &meta, &now)?
            };
            tx.commit()?;
            result
        };

        show.populate_folder_exists();
        Ok((show, ll))
    }

    /// Scan `folder_path`, build the ordered episode linked list, and insert the show into SQLite.
    pub fn add_show(
        &self,
        folder_path: &str,
        name: Option<&str>,
    ) -> Result<(ShowRecord, EpisodeLinkedList)> {
        self.add_show_internal(
            folder_path,
            name,
            ShowMeta {
                media_type: "tv",
                owner_user_id: None,
                visibility: "shared",
                is_managed_upload: false,
            },
            false,
        )
    }

    /// Scan `folder_path` and register (or reconcile if already present) a show or movie with
    /// multi-user ownership, visibility, media type, and managed-upload metadata.
    pub fn add_show_with_meta(
        &self,
        folder_path: &str,
        name: Option<&str>,
        media_type: &str,
        owner_user_id: Option<&str>,
        visibility: &str,
        is_managed_upload: bool,
    ) -> Result<(ShowRecord, EpisodeLinkedList)> {
        let meta = ShowMeta {
            media_type: validate_media_type(media_type)?,
            owner_user_id,
            visibility: validate_visibility(visibility)?,
            is_managed_upload,
        };
        self.add_show_internal(folder_path, name, meta, true)
    }

    /// Re-scan a show's folder for added/removed episodes while preserving timestamps, watched
    /// state, intro markers, current episode pointer, and optional manual order.
    pub fn rescan_show(
        &self,
        show_id: &str,
        reset_order: bool,
    ) -> Result<Option<(ShowRecord, EpisodeLinkedList, RescanDiff)>> {
        self.rescan_show_for(show_id, reset_order, &UserScope::Local)
    }

    /// Re-scan a show's folder after enforcing `can_manage_show`, preserving per-user watch state
    /// for surviving episodes and returning the show/list overlaid for `scope`.
    pub fn rescan_show_for(
        &self,
        show_id: &str,
        reset_order: bool,
        scope: &UserScope,
    ) -> Result<Option<(ShowRecord, EpisodeLinkedList, RescanDiff)>> {
        // Read folder_path briefly and enforce permission before scanning disk so concurrent
        // playback/progress requests are never blocked by slow filesystem I/O.
        let folder_path = {
            let conn = self.lock_conn()?;
            let Some(show) = fetch_show(&conn, show_id)? else {
                return Ok(None);
            };
            scope.ensure_can_manage(&show, "rescan")?;
            show.folder_path
        };

        let analyzed = scan_and_order_folder(Path::new(&folder_path))?;

        let (mut updated_show, ll, diff) = {
            let mut conn = self.lock_conn()?;
            let tx = conn.transaction()?;

            let Some(show) = fetch_show(&tx, show_id)? else {
                return Ok(None);
            };
            scope.ensure_can_manage(&show, "rescan")?;

            let existing_ll = load_linked_list(&tx, &show)?;
            let keep_manual = show.manual_order && !reset_order;
            let (new_ll, diff) =
                reconcile_rescanned_episodes(show_id, &existing_ll, analyzed, keep_manual);

            let now = utc_now();
            persist_linked_list(&tx, show_id, &new_ll, Some(keep_manual), Some(&now))?;
            if diff.added > 0 {
                tx.execute(
                    "UPDATE shows SET intro_scanned_at = NULL WHERE id = ?1",
                    params![show_id],
                )?;
            }

            let (updated_show, result_ll) = reload_overlaid_list_for(
                &tx,
                show_id,
                new_ll,
                scope,
                "Rescanned show could not be loaded",
            )?;
            tx.commit()?;
            (updated_show, result_ll, diff)
        };

        updated_show.populate_folder_exists();
        Ok(Some((updated_show, ll, diff)))
    }
}

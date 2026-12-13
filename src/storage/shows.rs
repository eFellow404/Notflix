//! Show CRUD, summary aggregation, and non-destructive folder rescanning.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use rusqlite::{params, OptionalExtension};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::error::{NotflixError, Result};
use crate::intelligence::{scan_and_order_folder, AnalyzedEpisode};
use crate::linked_list::{EpisodeJson, EpisodeLinkedList, EpisodeNode};
use crate::util::{resolve_path, utc_now};

use super::schema::{
    build_node, fetch_show, fetch_shows_for, load_all_episodes_by_show_for, load_linked_list,
    load_linked_list_for, overlay_show_for_scope, overlay_show_user_state, persist_linked_list,
    ShowEpisodeRows,
};
use super::users::UserScope;
use super::NotflixStore;

fn default_media_type() -> String {
    "tv".to_string()
}

fn default_visibility() -> String {
    "shared".to_string()
}

fn default_true() -> bool {
    true
}

/// Validate and normalize a show `media_type` (`"tv"` or `"movie"`).
pub fn validate_media_type(raw: &str) -> Result<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "tv" => Ok("tv"),
        "movie" => Ok("movie"),
        other => Err(NotflixError::BadRequest(format!(
            "Invalid media_type '{other}': expected 'tv' or 'movie'"
        ))),
    }
}

/// Validate and normalize a show `visibility` (`"shared"` or `"private"`).
pub fn validate_visibility(raw: &str) -> Result<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "shared" => Ok("shared"),
        "private" => Ok("private"),
        other => Err(NotflixError::BadRequest(format!(
            "Invalid visibility '{other}': expected 'shared' or 'private'"
        ))),
    }
}

/// Persisted TV show or movie metadata record.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ShowRecord {
    pub id: String,
    pub name: String,
    pub folder_path: String,
    pub head_episode_id: Option<String>,
    pub tail_episode_id: Option<String>,
    pub current_episode_id: Option<String>,
    pub manual_order: bool,
    pub created_at: String,
    pub last_scanned_at: String,
    pub last_watched_at: Option<String>,
    pub intro_scanned_at: Option<String>,
    #[serde(default = "default_media_type")]
    pub media_type: String,
    #[serde(default)]
    pub owner_user_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_username: Option<String>,
    #[serde(default = "default_visibility")]
    pub visibility: String,
    #[serde(default)]
    pub is_managed_upload: bool,
    #[serde(default = "default_true")]
    pub can_manage: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub folder_exists: Option<bool>,
}

impl ShowRecord {
    pub(super) fn populate_folder_exists(&mut self) {
        self.folder_exists = Some(Path::new(&self.folder_path).is_dir());
    }
}

/// Show metadata combined with aggregate library statistics and current/next episode pointers.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ShowSummary {
    #[serde(flatten)]
    pub show: ShowRecord,
    pub episode_count: usize,
    pub main_episode_count: usize,
    pub watched_count: usize,
    pub season_count: usize,
    pub disc_count: usize,
    pub extra_count: usize,
    pub intros_detected_count: usize,
    pub has_poster: bool,
    pub current_episode: Option<EpisodeJson>,
    pub next_episode: Option<EpisodeJson>,
}

/// Summary of episode changes detected during a folder rescan.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RescanDiff {
    pub added: usize,
    pub removed: usize,
    pub unchanged: usize,
    pub total: usize,
}

struct ShowMeta<'a> {
    media_type: &'a str,
    owner_user_id: Option<&'a str>,
    visibility: &'a str,
    is_managed_upload: bool,
}

fn build_show_summary_from_list(
    mut show: ShowRecord,
    ll: &EpisodeLinkedList,
    db_dir: &Path,
) -> ShowSummary {
    show.populate_folder_exists();

    let episode_count = ll.len();
    let current_id = ll.current_id();
    let mut current_idx = None;
    let mut main_episode_count = 0usize;
    let mut watched_count = 0usize;
    let mut intros_detected_count = 0usize;
    let mut seasons: HashSet<i64> = HashSet::new();
    let mut discs: HashSet<i64> = HashSet::new();

    for (idx, ep) in ll.iter().enumerate() {
        if current_id == Some(ep.id.as_str()) {
            current_idx = Some(idx);
        }
        if !ep.is_extra {
            main_episode_count += 1;
            if let Some(s) = ep.season {
                seasons.insert(s);
            }
            if let Some(d) = ep.disc {
                discs.insert(d);
            }
        }
        if ep.watched {
            watched_count += 1;
        }
        if ep.intro_start_sec.is_some() && ep.intro_end_sec.is_some() {
            intros_detected_count += 1;
        }
    }

    let current_episode = current_id.and_then(|id| ll.node_to_json(id, current_idx));
    let next_episode = ll
        .peek_next()
        .and_then(|n| ll.node_to_json(&n.id, current_idx.map(|i| i + 1)));
    let has_poster =
        crate::media::resolve_show_poster(Path::new(&show.folder_path), db_dir, &show.id).is_some();

    ShowSummary {
        show,
        episode_count,
        main_episode_count,
        watched_count,
        season_count: seasons.len(),
        disc_count: discs.len(),
        extra_count: episode_count.saturating_sub(main_episode_count),
        intros_detected_count,
        has_poster,
        current_episode,
        next_episode,
    }
}

fn build_show_summary(
    show: ShowRecord,
    episodes: Option<ShowEpisodeRows>,
    db_dir: &Path,
) -> ShowSummary {
    let (nodes, next_map) = episodes.unwrap_or_else(|| (Vec::new(), HashMap::new()));
    let ll = EpisodeLinkedList::from_persisted(
        nodes,
        &next_map,
        show.head_episode_id.as_deref(),
        show.current_episode_id.as_deref(),
    );
    build_show_summary_from_list(show, &ll, db_dir)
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

            if let Some(show_id) = existing_id {
                if !reconcile_existing {
                    return Err(NotflixError::Conflict(format!(
                        "Folder is already in your library: {resolved_str}"
                    )));
                }
                let existing_show = fetch_show(&tx, &show_id)?.ok_or_else(|| {
                    NotflixError::Internal("Existing show could not be loaded".to_string())
                })?;
                let existing_ll = load_linked_list(&tx, &existing_show)?;
                let (new_ll, diff) = reconcile_rescanned_episodes(
                    &show_id,
                    &existing_ll,
                    analyzed,
                    existing_show.manual_order,
                );
                persist_linked_list(&tx, &show_id, &new_ll, None, Some(&now))?;

                let owner_matches = existing_show.owner_user_id.is_none()
                    || existing_show.owner_user_id.as_deref() == meta.owner_user_id;
                let clear_intro_scan = diff.added > 0
                    || (owner_matches
                        && existing_show.media_type == "movie"
                        && meta.media_type == "tv");
                if owner_matches {
                    let updated_owner = existing_show
                        .owner_user_id
                        .as_deref()
                        .or(meta.owner_user_id);
                    let managed_flag =
                        i64::from(existing_show.is_managed_upload || meta.is_managed_upload);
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
                        explicit_name.as_deref(),
                        meta.media_type,
                        updated_owner,
                        meta.visibility,
                        managed_flag,
                        &show_id,
                    ])?;
                }
                if clear_intro_scan {
                    tx.execute(
                        "UPDATE shows SET intro_scanned_at = NULL WHERE id = ?1",
                        params![&show_id],
                    )?;
                }

                let updated_show = fetch_show(&tx, &show_id)?.ok_or_else(|| {
                    NotflixError::Internal("Updated show could not be loaded".to_string())
                })?;
                tx.commit()?;
                (updated_show, new_ll)
            } else {
                let show_id = Uuid::new_v4().to_string();
                tx.execute(
                    "INSERT INTO shows (
                        id, name, folder_path, head_episode_id, tail_episode_id,
                        current_episode_id, manual_order, created_at, last_scanned_at, last_watched_at,
                        media_type, owner_user_id, visibility, is_managed_upload
                    ) VALUES (?1, ?2, ?3, NULL, NULL, NULL, 0, ?4, ?5, NULL, ?6, ?7, ?8, ?9)",
                    params![
                        &show_id,
                        &show_name,
                        &resolved_str,
                        &now,
                        &now,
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
                persist_linked_list(&tx, &show_id, &ll, Some(false), Some(&now))?;

                let show = fetch_show(&tx, &show_id)?.ok_or_else(|| {
                    NotflixError::Internal("Inserted show could not be loaded".to_string())
                })?;
                tx.commit()?;
                (show, ll)
            }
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

    /// Return all shows ordered by most recently watched then creation time, with aggregate stats.
    pub fn list_shows(&self) -> Result<Vec<ShowSummary>> {
        self.list_shows_for(&UserScope::Local)
    }

    /// Return all shows visible to `scope`, overlaid with per-user watch state and sorted by
    /// the user's `last_watched_at DESC` then `created_at DESC`.
    pub fn list_shows_for(&self, scope: &UserScope) -> Result<Vec<ShowSummary>> {
        let (shows, mut episodes_by_show) = {
            let conn = self.lock_conn()?;
            let shows = fetch_shows_for(&conn, scope)?;
            if shows.is_empty() {
                return Ok(Vec::new());
            }
            let episodes_by_show = load_all_episodes_by_show_for(&conn, scope)?;
            (shows, episodes_by_show)
        };

        let db_dir = self.db_dir();
        Ok(shows
            .into_iter()
            .map(|show| {
                let episodes = episodes_by_show.remove(&show.id);
                build_show_summary(show, episodes, &db_dir)
            })
            .collect())
    }

    /// Fetch a show record and its full episode linked list by `show_id`.
    pub fn get_show(&self, show_id: &str) -> Result<Option<(ShowRecord, EpisodeLinkedList)>> {
        self.get_show_for(show_id, &UserScope::Local)
    }

    /// Fetch a show record and its episode linked list visible to `scope`, overlaid with per-user
    /// watch state. Returns `Ok(None)` if the show does not exist or is private to another user.
    pub fn get_show_for(
        &self,
        show_id: &str,
        scope: &UserScope,
    ) -> Result<Option<(ShowRecord, EpisodeLinkedList)>> {
        let (mut show, ll) = {
            let conn = self.lock_conn()?;
            let Some(raw_show) = fetch_show(&conn, show_id)? else {
                return Ok(None);
            };
            let Some(show) = overlay_show_for_scope(&conn, raw_show, scope)? else {
                return Ok(None);
            };
            let ll = load_linked_list_for(&conn, &show, scope)?;
            (show, ll)
        };

        show.populate_folder_exists();
        Ok(Some((show, ll)))
    }

    /// Fetch a single show's [`ShowSummary`] visible to `scope`, overlaid with per-user watch state.
    pub fn get_show_summary_for(
        &self,
        show_id: &str,
        scope: &UserScope,
    ) -> Result<Option<ShowSummary>> {
        let Some((show, ll)) = self.get_show_for(show_id, scope)? else {
            return Ok(None);
        };
        let db_dir = self.db_dir();
        Ok(Some(build_show_summary_from_list(show, &ll, &db_dir)))
    }

    /// Remove a show (and its cascaded episodes) from the database.
    pub fn delete_show(&self, show_id: &str) -> Result<bool> {
        let conn = self.lock_conn()?;
        let affected = conn.execute("DELETE FROM shows WHERE id = ?1", params![show_id])?;
        Ok(affected > 0)
    }

    /// Remove a show after enforcing `scope.can_manage_show(&show)`, returning the deleted
    /// [`ShowRecord`] so callers can clean up managed upload directories on disk.
    pub fn delete_show_for(&self, show_id: &str, scope: &UserScope) -> Result<Option<ShowRecord>> {
        let mut conn = self.lock_conn()?;
        let tx = conn.transaction()?;

        let Some(mut show) = fetch_show(&tx, show_id)? else {
            return Ok(None);
        };
        scope.ensure_can_manage(&show, "delete")?;

        tx.prepare_cached("DELETE FROM shows WHERE id = ?1")?
            .execute(params![show_id])?;
        tx.commit()?;

        show.can_manage = true;
        Ok(Some(show))
    }

    /// Rename a show. Returns `BadRequest` if the trimmed name is empty.
    pub fn rename_show(&self, show_id: &str, name: &str) -> Result<Option<ShowRecord>> {
        self.update_show_meta_for(show_id, Some(name), None, None, &UserScope::Local)
    }

    /// Update a show's `name`, `visibility`, and/or `media_type` after enforcing `can_manage_show`.
    pub fn update_show_meta_for(
        &self,
        show_id: &str,
        name: Option<&str>,
        visibility: Option<&str>,
        media_type: Option<&str>,
        scope: &UserScope,
    ) -> Result<Option<ShowRecord>> {
        let clean_name = name
            .map(|raw| {
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    Err(NotflixError::BadRequest(
                        "Show name cannot be empty".to_string(),
                    ))
                } else {
                    Ok(trimmed.to_string())
                }
            })
            .transpose()?;
        let valid_visibility = visibility.map(validate_visibility).transpose()?;
        let valid_media_type = media_type.map(validate_media_type).transpose()?;

        let mut updated = {
            let conn = self.lock_conn()?;
            let Some(existing) = fetch_show(&conn, show_id)? else {
                return Ok(None);
            };
            scope.ensure_can_manage(&existing, "modify")?;

            let clear_intro_scan = existing.media_type == "movie" && valid_media_type == Some("tv");
            conn.prepare_cached(
                "UPDATE shows
                 SET name = COALESCE(?1, name),
                     visibility = COALESCE(?2, visibility),
                     media_type = COALESCE(?3, media_type),
                     intro_scanned_at = CASE WHEN ?4 THEN NULL ELSE intro_scanned_at END
                 WHERE id = ?5",
            )?
            .execute(params![
                clean_name.as_deref(),
                valid_visibility,
                valid_media_type,
                i64::from(clear_intro_scan),
                show_id,
            ])?;

            let Some(mut show) = fetch_show(&conn, show_id)? else {
                return Ok(None);
            };
            overlay_show_user_state(&conn, &mut show, scope)?;
            show
        };

        updated.populate_folder_exists();
        Ok(Some(updated))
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

            let mut updated_show = fetch_show(&tx, show_id)?.ok_or_else(|| {
                NotflixError::Internal("Rescanned show could not be loaded".to_string())
            })?;
            let result_ll = if scope.is_local() {
                new_ll
            } else {
                overlay_show_user_state(&tx, &mut updated_show, scope)?;
                load_linked_list_for(&tx, &updated_show, scope)?
            };
            tx.commit()?;
            (updated_show, result_ll, diff)
        };

        updated_show.populate_folder_exists();
        Ok(Some((updated_show, ll, diff)))
    }
}

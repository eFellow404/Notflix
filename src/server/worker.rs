//! Proactive background library processor for poster fetching, intro/outro detection,
//! episode thumbnails, and seek-bar storyboard sprites even with zero connected clients.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use tokio::task::{JoinHandle, JoinSet};

use crate::media::{
    ensure_show_poster, find_existing_episode_thumbnail, find_or_generate_episode_thumbnail,
    load_cached_storyboard, resolve_show_poster,
};
use crate::util::env_flag_enabled;

use super::AppState;

const IDLE_SWEEP_INTERVAL: Duration = Duration::from_secs(60);
const FFMPEG_WAIT_MAX_SECS: u32 = 180;

pub(super) fn spawn_background_processor(state: AppState) -> JoinHandle<()> {
    if !env_flag_enabled("NOTFLIX_BACKGROUND_SCAN") {
        return tokio::spawn(async {});
    }

    tokio::spawn(async move {
        let mut failed_thumbs: HashSet<String> = HashSet::new();
        let mut failed_storyboards: HashSet<String> = HashSet::new();

        loop {
            run_background_pass(&state, &mut failed_thumbs, &mut failed_storyboards).await;

            tokio::select! {
                () = state.bg_notify.notified() => {},
                () = tokio::time::sleep(IDLE_SWEEP_INTERVAL) => {},
            }
        }
    })
}

async fn ensure_missing_posters(state: &AppState) {
    let Ok((db_dir, candidates)) = state
        .with_store(|store| {
            let db_dir = store.db_dir();
            let all_shows = store.list_shows()?;
            let mut missing = Vec::new();
            for sum in all_shows {
                let folder_path = PathBuf::from(&sum.show.folder_path);
                if resolve_show_poster(&folder_path, &db_dir, &sum.show.id).is_some() {
                    continue;
                }
                let sample_video = store.get_show(&sum.show.id)?.and_then(|(_, ll)| {
                    ll.iter()
                        .map(|ep| PathBuf::from(&ep.file_path))
                        .find(|p| p.is_file())
                });
                missing.push((
                    folder_path,
                    sum.show.id,
                    sum.show.name,
                    sum.show.media_type,
                    sample_video,
                ));
            }
            Ok((db_dir, missing))
        })
        .await
    else {
        return;
    };

    let mut posters_ok = 0usize;
    for (folder_path, show_id, show_name, media_type, sample_video) in candidates {
        let dir = db_dir.clone();
        let fetched = tokio::task::spawn_blocking(move || {
            ensure_show_poster(
                &folder_path,
                &dir,
                &show_id,
                &show_name,
                &media_type,
                sample_video.as_deref(),
            )
            .is_some()
        })
        .await
        .unwrap_or(false);
        if fetched {
            posters_ok += 1;
        }
    }

    if !state.quiet && posters_ok > 0 {
        tracing::info!("Background processor: fetched/extracted {posters_ok} show poster(s)");
    }
}

async fn run_background_pass(
    state: &AppState,
    failed_thumbs: &mut HashSet<String>,
    failed_storyboards: &mut HashSet<String>,
) {
    // Wait for any active background FFmpeg/ffprobe download before running media passes.
    let ffmpeg_mgr = Arc::clone(&state.ffmpeg_manager);
    let ffmpeg_ready = tokio::task::spawn_blocking(move || {
        ffmpeg_mgr.wait_until_ready(Duration::from_secs(FFMPEG_WAIT_MAX_SECS as u64), true)
    })
    .await
    .unwrap_or(false);

    // Pass 1: Fetch online posters or extract fallback video frames for shows without posters.
    ensure_missing_posters(state).await;

    // Pass 2: Detect intros & outros for unscanned multi-episode TV shows.
    let Ok(shows) = state.with_store(|store| store.list_shows()).await else {
        return;
    };
    for sum in &shows {
        if sum.show.media_type != "movie"
            && sum.episode_count >= 2
            && sum.show.intro_scanned_at.is_none()
        {
            if !state.quiet {
                tracing::info!(
                    "Background processor: scanning intros for '{}'",
                    sum.show.name
                );
            }
            super::intros::scan_show_and_wait(state, sum.show.id.clone(), false).await;
        }
    }

    if !ffmpeg_ready {
        return;
    }

    // Snapshot existing episode files outside the SQLite lock before FFmpeg passes.
    let Ok((cache_dir, episodes)) = state
        .with_store(|store| {
            let cache_dir = super::episodes::thumbs_dir(store);
            let all_shows = store.list_shows()?;
            let mut items = Vec::new();
            for sum in all_shows {
                if let Some((_, ll)) = store.get_show(&sum.show.id)? {
                    for ep in ll.iter() {
                        let p = PathBuf::from(&ep.file_path);
                        if p.is_file() {
                            items.push((ep.id.clone(), p, ep.duration_sec));
                        }
                    }
                }
            }
            Ok((cache_dir, items))
        })
        .await
    else {
        return;
    };

    if episodes.is_empty() {
        return;
    }

    // Pass 3: Pre-generate missing episode thumbnails across all CPU cores.
    let mut thumbs_ok = 0usize;
    let mut thumb_tasks: JoinSet<(String, bool)> = JoinSet::new();
    for (ep_id, path, _) in &episodes {
        if failed_thumbs.contains(ep_id)
            || find_existing_episode_thumbnail(path, &cache_dir, ep_id).is_some()
        {
            continue;
        }
        let Ok(permit) = state.thumbnail_semaphore.clone().acquire_owned().await else {
            break;
        };
        let ep_id_work = ep_id.clone();
        let ep_id_ret = ep_id.clone();
        let path_work = path.clone();
        let dir_work = cache_dir.clone();
        thumb_tasks.spawn(async move {
            let _permit = permit;
            let ok = tokio::task::spawn_blocking(move || {
                find_or_generate_episode_thumbnail(&path_work, &dir_work, &ep_id_work).is_some()
            })
            .await
            .unwrap_or(false);
            (ep_id_ret, ok)
        });
    }
    while let Some(res) = thumb_tasks.join_next().await {
        if let Ok((ep_id, ok)) = res {
            if ok {
                thumbs_ok += 1;
            } else {
                failed_thumbs.insert(ep_id);
            }
        }
    }

    // Pass 4: Pre-generate missing storyboard sprites using multi-core FFmpeg (`-threads 0`).
    let mut storyboards_ok = 0usize;
    for (ep_id, path, dur) in episodes {
        if failed_storyboards.contains(&ep_id)
            || load_cached_storyboard(&cache_dir, &ep_id).is_some()
        {
            continue;
        }
        let ok = state
            .storyboard_jobs
            .generate_storyboard_and_wait(path, cache_dir.clone(), ep_id.clone(), dur)
            .await;
        if ok {
            storyboards_ok += 1;
        } else {
            failed_storyboards.insert(ep_id);
        }
    }

    if !state.quiet && (thumbs_ok > 0 || storyboards_ok > 0) {
        tracing::info!(
            "Background processor: pre-generated {thumbs_ok} thumbnail(s) and {storyboards_ok} storyboard(s)"
        );
    }
}

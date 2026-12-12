//! Proactive background library processor for intro/outro detection,
//! episode thumbnails, and seek-bar storyboard sprites even with zero connected clients.

use std::collections::HashSet;
use std::path::PathBuf;
use std::time::Duration;

use tokio::task::{JoinHandle, JoinSet};

use crate::ffmpeg_bin::resolve_ffmpeg;
use crate::media::{
    find_existing_episode_thumbnail, find_or_generate_episode_thumbnail, load_cached_storyboard,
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

async fn run_background_pass(
    state: &AppState,
    failed_thumbs: &mut HashSet<String>,
    failed_storyboards: &mut HashSet<String>,
) {
    // Pass 1: Detect intros & outros for unscanned multi-episode TV shows.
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

    // Wait for any active background FFmpeg download before extracting media assets.
    let mut waited = 0u32;
    while state.ffmpeg_manager.is_downloading() && waited < FFMPEG_WAIT_MAX_SECS {
        tokio::time::sleep(Duration::from_secs(1)).await;
        waited += 1;
    }
    if resolve_ffmpeg().is_none() {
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

    // Pass 2: Pre-generate missing episode thumbnails across all CPU cores.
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

    // Pass 3: Pre-generate missing storyboard sprites using multi-core FFmpeg (`-threads 0`).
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

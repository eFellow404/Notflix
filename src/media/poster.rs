//! Automatic show and movie poster fetching, local video-frame fallback, and disk caching.
//! Pure query planning, fuzzy scoring, and artwork ranking live in `notflix_core::poster_match`.

use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use serde_json::Value;
use uuid::Uuid;

use notflix_core::poster_match::{
    build_poster_search_plan, pick_itunes_artwork_url_scored, pick_tvmaze_artwork_url,
    url_encode_query, PosterSearchPlan, STRONG_MATCH_THRESHOLD,
};
pub use notflix_core::poster_match::{clean_poster_search_title, validate_image_magic};

use super::artwork::{extract_video_frame_jpeg, find_show_poster};
use super::{atomic_rename_file, is_non_empty_file, sanitize_episode_id, TempFileGuard};
use crate::util::{build_http_agent, env_flag_enabled, http_user_agent};

const POSTER_MAX_BYTES: u64 = 8 * 1024 * 1024;
const POSTER_MISS_TTL: Duration = Duration::from_secs(24 * 60 * 60);
const POSTER_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const POSTER_READ_TIMEOUT: Duration = Duration::from_secs(8);

const POSTER_CACHE_EXTS: &[&str] = &["jpg", "jpeg", "png", "webp"];
const FALLBACK_FRAME_SEEKS: &[&str] = &["00:02:00", "00:00:15", "00:00:03"];

/// Return the directory where fetched or extracted show posters are cached.
pub fn poster_cache_dir(db_dir: &Path) -> PathBuf {
    db_dir.join("thumbs").join("posters")
}

/// Return a cached poster image for `show_id` in `<db_dir>/thumbs/posters`, if present and non-empty.
pub fn find_cached_show_poster(db_dir: &Path, show_id: &str) -> Option<PathBuf> {
    let dir = poster_cache_dir(db_dir);
    let safe_id = sanitize_episode_id(show_id);
    for ext in POSTER_CACHE_EXTS {
        let candidate = dir.join(format!("{safe_id}.{ext}"));
        if is_non_empty_file(&candidate) {
            return Some(candidate);
        }
    }
    None
}

/// Resolve the poster for a show, preferring a local folder poster and falling back to the disk cache.
pub fn resolve_show_poster(folder_path: &Path, db_dir: &Path, show_id: &str) -> Option<PathBuf> {
    find_show_poster(folder_path).or_else(|| find_cached_show_poster(db_dir, show_id))
}

/// Remove any cached poster images and negative-cache `.miss` marker for `show_id`.
pub fn invalidate_cached_show_poster(db_dir: &Path, show_id: &str) {
    let dir = poster_cache_dir(db_dir);
    let safe_id = sanitize_episode_id(show_id);
    for ext in ["jpg", "jpeg", "png", "webp", "miss"] {
        let _ = std::fs::remove_file(dir.join(format!("{safe_id}.{ext}")));
    }
}

fn has_fresh_miss_marker(miss_path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(miss_path) else {
        return false;
    };
    let Ok(modified) = meta.modified() else {
        return false;
    };
    match SystemTime::now().duration_since(modified) {
        Ok(age) => age < POSTER_MISS_TTL,
        Err(_) => true,
    }
}

fn fetch_json(agent: &ureq::Agent, url: &str) -> Option<Value> {
    let ua = http_user_agent();
    let resp = agent.get(url).set("User-Agent", &ua).call().ok()?;
    if !(200..300).contains(&resp.status()) {
        return None;
    }
    resp.into_json::<Value>().ok()
}

fn lookup_tvmaze_poster_url(
    agent: &ureq::Agent,
    query: &str,
    plan: &PosterSearchPlan,
) -> Option<(u32, String)> {
    let enc = url_encode_query(query);
    let url = format!("https://api.tvmaze.com/search/shows?q={enc}");
    let json = fetch_json(agent, &url)?;
    pick_tvmaze_artwork_url(&json, plan)
}

fn lookup_itunes_poster_url(
    agent: &ureq::Agent,
    query: &str,
    plan: &PosterSearchPlan,
    is_movie: bool,
) -> Option<(u32, String)> {
    let enc = url_encode_query(query);
    let url = if is_movie {
        format!("https://itunes.apple.com/search?term={enc}&media=movie&entity=movie&limit=10")
    } else {
        format!("https://itunes.apple.com/search?term={enc}&media=tvShow&entity=tvSeason&limit=10")
    };
    let json = fetch_json(agent, &url)?;
    pick_itunes_artwork_url_scored(&json, plan, is_movie)
}

fn download_and_cache_poster(
    agent: &ureq::Agent,
    url: &str,
    cache_dir: &Path,
    safe_id: &str,
) -> Option<PathBuf> {
    let ua = http_user_agent();
    let resp = agent.get(url).set("User-Agent", &ua).call().ok()?;
    if !(200..300).contains(&resp.status()) {
        return None;
    }

    if let Some(len) = resp
        .header("Content-Length")
        .and_then(|v| v.trim().parse::<u64>().ok())
    {
        if len == 0 || len > POSTER_MAX_BYTES {
            return None;
        }
    }

    let mut bytes = Vec::new();
    resp.into_reader()
        .take(POSTER_MAX_BYTES + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.is_empty() || (bytes.len() as u64) > POSTER_MAX_BYTES {
        return None;
    }

    let ext = validate_image_magic(&bytes)?;
    std::fs::create_dir_all(cache_dir).ok()?;

    let tmp_path = cache_dir.join(format!(
        ".{safe_id}.{}.part.{}",
        Uuid::new_v4(),
        std::process::id()
    ));
    let _guard = TempFileGuard::new(vec![tmp_path.clone()]);

    {
        let mut file = File::create(&tmp_path).ok()?;
        file.write_all(&bytes).ok()?;
        file.flush().ok()?;
    }

    let final_path = cache_dir.join(format!("{safe_id}.{ext}"));
    if atomic_rename_file(&tmp_path, &final_path) || is_non_empty_file(&final_path) {
        Some(final_path)
    } else {
        None
    }
}

fn update_best_poster_candidate(
    best: &mut Option<(u32, String)>,
    candidate: Option<(u32, String)>,
) -> bool {
    if let Some((score, url)) = candidate {
        if best.as_ref().map(|(b, _)| score > *b).unwrap_or(true) {
            *best = Some((score, url));
        }
    }
    best.as_ref()
        .map(|(s, _)| *s >= STRONG_MATCH_THRESHOLD)
        .unwrap_or(false)
}

fn fetch_online_poster(
    cache_dir: &Path,
    safe_id: &str,
    show_name: &str,
    media_type: &str,
) -> Option<PathBuf> {
    let plan = build_poster_search_plan(show_name);
    if plan.queries.is_empty() {
        return None;
    }

    let agent = build_http_agent(POSTER_CONNECT_TIMEOUT, POSTER_READ_TIMEOUT);
    let mut best: Option<(u32, String)> = None;

    if media_type == "movie" {
        for query in &plan.queries {
            if update_best_poster_candidate(
                &mut best,
                lookup_itunes_poster_url(&agent, query, &plan, true),
            ) {
                break;
            }
        }
    } else {
        for query in &plan.queries {
            if update_best_poster_candidate(
                &mut best,
                lookup_tvmaze_poster_url(&agent, query, &plan),
            ) {
                break;
            }
        }
        let has_strong = best
            .as_ref()
            .map(|(s, _)| *s >= STRONG_MATCH_THRESHOLD)
            .unwrap_or(false);
        if !has_strong {
            for query in plan.queries.iter().take(2) {
                if update_best_poster_candidate(
                    &mut best,
                    lookup_itunes_poster_url(&agent, query, &plan, false),
                ) {
                    break;
                }
            }
        }
    }

    let (_, image_url) = best?;
    download_and_cache_poster(&agent, &image_url, cache_dir, safe_id)
}

/// Resolve a show's poster, fetching online artwork (when `NOTFLIX_POSTER_FETCH` is enabled) or
/// extracting a clean frame from `sample_video_path` into `<db_dir>/thumbs/posters/` on cache miss.
pub fn ensure_show_poster(
    folder_path: &Path,
    db_dir: &Path,
    show_id: &str,
    show_name: &str,
    media_type: &str,
    sample_video_path: Option<&Path>,
) -> Option<PathBuf> {
    if let Some(existing) = resolve_show_poster(folder_path, db_dir, show_id) {
        return Some(existing);
    }

    let cache_dir = poster_cache_dir(db_dir);
    let safe_id = sanitize_episode_id(show_id);
    let miss_path = cache_dir.join(format!("{safe_id}.miss"));

    if has_fresh_miss_marker(&miss_path) {
        return None;
    }

    if env_flag_enabled("NOTFLIX_POSTER_FETCH") {
        if let Some(fetched) = fetch_online_poster(&cache_dir, &safe_id, show_name, media_type) {
            let _ = std::fs::remove_file(&miss_path);
            return Some(fetched);
        }
    }

    if let Some(video_path) = sample_video_path {
        let fallback_path = cache_dir.join(format!("{safe_id}.jpg"));
        if extract_video_frame_jpeg(video_path, &fallback_path, FALLBACK_FRAME_SEEKS) {
            let _ = std::fs::remove_file(&miss_path);
            return Some(fallback_path);
        }
    }

    let _ = std::fs::create_dir_all(&cache_dir);
    let _ = std::fs::write(&miss_path, b"");
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_and_invalidate_cached_posters() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let show_dir = tmp.path().join("show");
        let db_dir = tmp.path().join("db");
        std::fs::create_dir_all(&show_dir).unwrap();
        let cache = poster_cache_dir(&db_dir);
        std::fs::create_dir_all(&cache).unwrap();

        let cached_path = cache.join("show-1.png");
        std::fs::write(&cached_path, b"\x89PNG\r\n\x1a\nDATA").unwrap();
        assert_eq!(
            find_cached_show_poster(&db_dir, "show-1"),
            Some(cached_path.clone())
        );
        assert_eq!(
            resolve_show_poster(&show_dir, &db_dir, "show-1"),
            Some(cached_path.clone())
        );

        let local_poster = show_dir.join("poster.jpg");
        std::fs::write(&local_poster, [0xff, 0xd8, 0xff, 0xe0]).unwrap();
        assert_eq!(
            resolve_show_poster(&show_dir, &db_dir, "show-1"),
            Some(local_poster)
        );

        let miss_path = cache.join("show-1.miss");
        std::fs::write(&miss_path, b"").unwrap();
        invalidate_cached_show_poster(&db_dir, "show-1");
        assert!(find_cached_show_poster(&db_dir, "show-1").is_none());
        assert!(!miss_path.exists());
    }
}

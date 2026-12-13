//! Automatic show and movie poster fetching, local video-frame fallback, and disk caching.

use std::fmt::Write as _;
use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, SystemTime};

use regex::Regex;
use serde_json::Value;
use uuid::Uuid;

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

/// Validate image magic bytes and return the corresponding canonical file extension.
pub fn validate_image_magic(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        Some("jpg")
    } else if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("png")
    } else if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("webp")
    } else {
        None
    }
}

fn paren_year_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?:\(|\[)\s*((?:19|20)\d{2})\s*(?:\)|\])").expect("valid paren year regex")
    })
}

fn release_tag_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)\b(?:complete(?:\s+series)?|season\s+\d+|s\d+(?:e\d+)?|1080p|720p|2160p|4k|bluray|blu-ray|bdrip|dvdrip|web-dl|webrip|hdtv|x264|x265|hevc)\b",
        )
        .expect("valid release tag regex")
    })
}

fn empty_brackets_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\(\s*\)|\[\s*\]").expect("valid empty brackets regex"))
}

fn trailing_year_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\s+((?:19|20)\d{2})$").expect("valid trailing year regex"))
}

fn collapse_whitespace(input: &str) -> String {
    input.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Normalize a raw show or movie name for online poster lookup, stripping common release/quality
/// tags and extracting an optional 4-digit release year.
pub fn clean_poster_search_title(raw: &str) -> (String, Option<u16>) {
    let mut working = raw.replace(['.', '_'], " ");
    let mut year: Option<u16> = None;

    // Extract the last parenthesized/bracketed 4-digit year, e.g. "(2008)" or "[2019]".
    if let Some(last_caps) = paren_year_regex().captures_iter(&working).last() {
        if let Some(m) = last_caps.get(1) {
            year = m.as_str().parse::<u16>().ok();
        }
        if let Some(full) = last_caps.get(0) {
            let mut updated = String::with_capacity(working.len());
            updated.push_str(&working[..full.start()]);
            updated.push(' ');
            updated.push_str(&working[full.end()..]);
            working = updated;
        }
    }

    working = release_tag_regex().replace_all(&working, " ").into_owned();
    working = empty_brackets_regex()
        .replace_all(&working, " ")
        .into_owned();
    working = collapse_whitespace(&working);
    working = working
        .trim_end_matches(['-', '–', '—', ':', ','])
        .trim()
        .to_string();

    if year.is_none() {
        if let Some(caps) = trailing_year_regex().captures(&working) {
            if let Some(m) = caps.get(1) {
                year = m.as_str().parse::<u16>().ok();
            }
            if let Some(full) = caps.get(0) {
                working.truncate(full.start());
            }
        }
    }

    working = collapse_whitespace(working.trim_end_matches(['-', '–', '—', ':', ',']).trim());

    if working.is_empty() {
        (raw.trim().to_string(), year)
    } else {
        (working, year)
    }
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

fn url_encode_query(s: &str) -> String {
    let mut out = String::with_capacity(s.len() * 3);
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            let _ = write!(&mut out, "%{b:02X}");
        }
    }
    out
}

fn normalize_for_match(s: &str) -> String {
    let mut cleaned = String::with_capacity(s.len());
    for ch in s.chars() {
        if ch.is_ascii_alphanumeric() {
            cleaned.push(ch.to_ascii_lowercase());
        } else {
            cleaned.push(' ');
        }
    }
    collapse_whitespace(&cleaned)
}

fn score_title_match(
    query_norm: &str,
    candidate: &str,
    year: Option<u16>,
    release_date: Option<&str>,
) -> u32 {
    let cand_norm = normalize_for_match(candidate);
    if cand_norm.is_empty() || query_norm.is_empty() {
        return 0;
    }

    let mut score = 0u32;
    if cand_norm == query_norm {
        score += 100;
    } else if cand_norm.starts_with(query_norm) || query_norm.starts_with(&cand_norm) {
        score += 65;
    } else if cand_norm.contains(query_norm) || query_norm.contains(&cand_norm) {
        score += 50;
    } else {
        let query_tokens: Vec<&str> = query_norm.split_whitespace().collect();
        let cand_tokens: Vec<&str> = cand_norm.split_whitespace().collect();
        let matches = query_tokens
            .iter()
            .filter(|t| cand_tokens.contains(t))
            .count();
        if matches > 0 {
            score += ((matches as u32) * 30) / (query_tokens.len().max(1) as u32);
        }
    }

    if score > 0 {
        if let (Some(y), Some(rel)) = (year, release_date) {
            let year_prefix = y.to_string();
            if rel.starts_with(&year_prefix) {
                score += 40;
            }
        }
    }

    score
}

fn upgrade_itunes_artwork_url(url: &str, target_size: &str) -> String {
    let target_bb = format!("{target_size}bb");
    if url.contains("100x100bb") {
        url.replace("100x100bb", &target_bb)
    } else if url.contains("100x100") {
        url.replace("100x100", target_size)
    } else {
        url.to_string()
    }
}

fn pick_itunes_artwork_url(
    json: &Value,
    query: &str,
    year: Option<u16>,
    is_movie: bool,
) -> Option<String> {
    let results = json.get("results")?.as_array()?;
    let query_norm = normalize_for_match(query);
    let target_size = if is_movie { "600x900" } else { "600x600" };

    let mut best_score = 0u32;
    let mut best_url: Option<String> = None;

    for item in results {
        let Some(raw_url) = item.get("artworkUrl100").and_then(Value::as_str) else {
            continue;
        };
        if !(raw_url.starts_with("https://") || raw_url.starts_with("http://")) {
            continue;
        }
        let release_date = item.get("releaseDate").and_then(Value::as_str);
        let primary_title = if is_movie {
            item.get("trackName")
                .or_else(|| item.get("collectionName"))
                .and_then(Value::as_str)
        } else {
            item.get("artistName")
                .or_else(|| item.get("collectionName"))
                .and_then(Value::as_str)
        };
        let secondary_title = item.get("collectionName").and_then(Value::as_str);

        let mut score = primary_title
            .map(|t| score_title_match(&query_norm, t, year, release_date))
            .unwrap_or(0);
        if let Some(sec) = secondary_title {
            score = score.max(score_title_match(&query_norm, sec, year, release_date));
        }

        if score > best_score {
            best_score = score;
            best_url = Some(upgrade_itunes_artwork_url(raw_url, target_size));
        }
    }

    best_url
}

fn fetch_json(agent: &ureq::Agent, url: &str) -> Option<Value> {
    let ua = http_user_agent();
    let resp = agent.get(url).set("User-Agent", &ua).call().ok()?;
    if !(200..300).contains(&resp.status()) {
        return None;
    }
    resp.into_json::<Value>().ok()
}

fn lookup_tvmaze_poster_url(agent: &ureq::Agent, title: &str) -> Option<String> {
    let enc = url_encode_query(title);
    let url = format!("https://api.tvmaze.com/singlesearch/shows?q={enc}");
    let json = fetch_json(agent, &url)?;
    let img = json.get("image")?;
    let image_url = img
        .get("original")
        .or_else(|| img.get("medium"))
        .and_then(Value::as_str)?;
    if image_url.starts_with("https://") || image_url.starts_with("http://") {
        Some(image_url.to_string())
    } else {
        None
    }
}

fn lookup_itunes_poster_url(
    agent: &ureq::Agent,
    title: &str,
    year: Option<u16>,
    is_movie: bool,
) -> Option<String> {
    let enc = url_encode_query(title);
    let url = if is_movie {
        format!("https://itunes.apple.com/search?term={enc}&media=movie&entity=movie&limit=5")
    } else {
        format!("https://itunes.apple.com/search?term={enc}&media=tvShow&entity=tvSeason&limit=5")
    };
    let json = fetch_json(agent, &url)?;
    pick_itunes_artwork_url(&json, title, year, is_movie)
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

fn fetch_online_poster(
    cache_dir: &Path,
    safe_id: &str,
    show_name: &str,
    media_type: &str,
) -> Option<PathBuf> {
    let (clean_title, year) = clean_poster_search_title(show_name);
    if clean_title.is_empty() {
        return None;
    }

    let agent = build_http_agent(POSTER_CONNECT_TIMEOUT, POSTER_READ_TIMEOUT);
    let image_url = if media_type == "movie" {
        lookup_itunes_poster_url(&agent, &clean_title, year, true)
    } else {
        lookup_tvmaze_poster_url(&agent, &clean_title)
            .or_else(|| lookup_itunes_poster_url(&agent, &clean_title, year, false))
    }?;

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
    use serde_json::json;

    #[test]
    fn validate_image_magic_detects_jpeg_png_webp() {
        assert_eq!(validate_image_magic(&[0xff, 0xd8, 0xff, 0xe0]), Some("jpg"));
        assert_eq!(
            validate_image_magic(b"\x89PNG\r\n\x1a\n\x00\x00"),
            Some("png")
        );
        assert_eq!(
            validate_image_magic(b"RIFF\x12\x34\x56\x78WEBP"),
            Some("webp")
        );
        assert_eq!(validate_image_magic(b"GIF89a"), None);
        assert_eq!(validate_image_magic(&[0xff, 0xd8]), None);
        assert_eq!(validate_image_magic(b""), None);
    }

    #[test]
    fn clean_poster_search_title_strips_tags_and_extracts_years() {
        assert_eq!(
            clean_poster_search_title("Breaking.Bad.S01.1080p.BluRay.x264"),
            ("Breaking Bad".to_string(), None)
        );
        assert_eq!(
            clean_poster_search_title("Breaking Bad (2008)"),
            ("Breaking Bad".to_string(), Some(2008))
        );
        assert_eq!(
            clean_poster_search_title("The.Matrix.1999.1080p.BluRay.x265.HEVC"),
            ("The Matrix".to_string(), Some(1999))
        );
        assert_eq!(
            clean_poster_search_title("The_Office_US_Complete_Season_1_720p_WEB-DL"),
            ("The Office US".to_string(), None)
        );
        assert_eq!(
            clean_poster_search_title("2001 A Space Odyssey (1968)"),
            ("2001 A Space Odyssey".to_string(), Some(1968))
        );
        assert_eq!(
            clean_poster_search_title("1080p"),
            ("1080p".to_string(), None)
        );
    }

    #[test]
    fn url_encode_query_escapes_spaces_and_special_chars() {
        assert_eq!(url_encode_query("Breaking Bad"), "Breaking%20Bad");
        assert_eq!(
            url_encode_query("Law & Order: SVU"),
            "Law%20%26%20Order%3A%20SVU"
        );
    }

    #[test]
    fn pick_itunes_artwork_prefers_year_and_upgrades_resolution() {
        let movie_json = json!({
            "results": [
                {
                    "trackName": "Dune",
                    "releaseDate": "1984-12-14T08:00:00Z",
                    "artworkUrl100": "https://example.com/1984/100x100bb.jpg"
                },
                {
                    "trackName": "Dune",
                    "releaseDate": "2021-10-22T07:00:00Z",
                    "artworkUrl100": "https://example.com/2021/100x100bb.jpg"
                }
            ]
        });
        assert_eq!(
            pick_itunes_artwork_url(&movie_json, "Dune", Some(2021), true).as_deref(),
            Some("https://example.com/2021/600x900bb.jpg")
        );

        let tv_json = json!({
            "results": [
                {
                    "artistName": "Breaking Bad",
                    "collectionName": "Breaking Bad, Season 1",
                    "artworkUrl100": "https://example.com/bb/100x100bb.jpg"
                }
            ]
        });
        assert_eq!(
            pick_itunes_artwork_url(&tv_json, "Breaking Bad", None, false).as_deref(),
            Some("https://example.com/bb/600x600bb.jpg")
        );
    }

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

        // Local folder poster takes priority over cached poster.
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

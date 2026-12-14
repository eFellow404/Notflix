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
const MIN_SIMILARITY_SCORE: u32 = 58;
const STRONG_MATCH_THRESHOLD: u32 = 90;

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
            r"(?i)\{(?:tmdb|tvdb|imdb)-[^}]+\}|\b(?:complete(?:\s+series)?|seasons?\s+\d+(?:\s*[-–]\s*\d+)?|s\d+(?:\s*[-–]\s*s\d+|e\d+(?:\s*[-–]\s*e\d+)?)?|1080p|720p|2160p|4k|bluray|blu-ray|bdrip|dvdrip|web-dl|webrip|hdtv|x264|x265|hevc|remastered|uncut|boxset|hdr10|hdr|10bit|dubbed|subbed)\b",
        )
        .expect("valid release tag regex")
    })
}

fn empty_brackets_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\(\s*\)|\[\s*\]|\{\s*\}").expect("valid empty brackets regex"))
}

fn trailing_year_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\s+((?:19|20)\d{2})$").expect("valid trailing year regex"))
}

fn trailing_article_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)^(.+?),\s*(the|a|an)$").expect("valid trailing article regex")
    })
}

fn season_suffix_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)(?:,\s*|\s+\(|\s+)seasons?\s+\d+\)?$").expect("valid season suffix regex")
    })
}

fn collapse_whitespace(input: &str) -> String {
    input.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn split_camel_case_if_unspaced(input: &str) -> String {
    if input.contains(' ') {
        return input.to_string();
    }
    let chars: Vec<char> = input.chars().collect();
    let mut out = String::with_capacity(input.len() + 6);
    for i in 0..chars.len() {
        let ch = chars[i];
        out.push(ch);
        if i + 1 < chars.len() && ch.is_ascii_lowercase() && chars[i + 1].is_ascii_uppercase() {
            out.push(' ');
        }
    }
    out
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
    working = split_camel_case_if_unspaced(&working);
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
    if let Some(caps) = trailing_article_regex().captures(&working) {
        if let (Some(main), Some(art)) = (caps.get(1), caps.get(2)) {
            working = format!("{} {}", art.as_str(), main.as_str().trim());
        }
    }
    working = collapse_whitespace(&working);

    if working.is_empty() {
        (raw.trim().to_string(), year)
    } else {
        (working, year)
    }
}

#[derive(Debug, Clone)]
struct PosterSearchPlan {
    clean_title: String,
    match_title: String,
    year: Option<u16>,
    country_hint: Option<&'static str>,
    queries: Vec<String>,
}

fn country_tag_code(token: &str) -> Option<&'static str> {
    match token.to_ascii_lowercase().as_str() {
        "us" | "usa" | "u.s." | "u.s.a." => Some("US"),
        "uk" | "gb" | "u.k." => Some("GB"),
        "au" | "aus" => Some("AU"),
        "ca" | "can" => Some("CA"),
        "jp" | "jpn" => Some("JP"),
        _ => None,
    }
}

fn extract_country_hint(title: &str) -> (String, Option<&'static str>) {
    let trimmed = title.trim();
    if let Some((prefix, last)) = trimmed.rsplit_once(' ') {
        let stripped_last = last.trim_matches(|c: char| matches!(c, '(' | ')' | '[' | ']' | '-'));
        if let Some(code) = country_tag_code(stripped_last) {
            let main = prefix.trim_end_matches(['-', '–', '—', ':', ',', ' ']);
            if !main.is_empty() {
                return (main.to_string(), Some(code));
            }
        }
    }
    (trimmed.to_string(), None)
}

fn strip_leading_article(s: &str) -> &str {
    let lower = s.to_ascii_lowercase();
    for prefix in ["the ", "a ", "an "] {
        if lower.starts_with(prefix) && s.len() > prefix.len() {
            return s[prefix.len()..].trim();
        }
    }
    s.trim()
}

fn is_filler_folder_word(word: &str) -> bool {
    matches!(
        word.to_ascii_lowercase().as_str(),
        "show"
            | "series"
            | "tv"
            | "movie"
            | "film"
            | "collection"
            | "complete"
            | "full"
            | "copy"
            | "hd"
            | "uhd"
            | "dvd"
            | "rip"
            | "web"
            | "eng"
            | "english"
            | "episodes"
            | "eps"
    )
}

fn push_unique_query(queries: &mut Vec<String>, candidate: &str) {
    let cleaned = collapse_whitespace(candidate);
    if cleaned.len() < 2 || queries.len() >= 4 {
        return;
    }
    if !queries.iter().any(|q| q.eq_ignore_ascii_case(&cleaned)) {
        queries.push(cleaned);
    }
}

fn build_poster_search_plan(raw_name: &str) -> PosterSearchPlan {
    let (clean_title, year) = clean_poster_search_title(raw_name);
    let (match_title, country_hint) = extract_country_hint(&clean_title);

    let mut queries = Vec::new();
    push_unique_query(&mut queries, &match_title);

    if match_title.contains('&') {
        push_unique_query(&mut queries, &match_title.replace('&', " and "));
    } else if match_title.to_ascii_lowercase().contains(" and ") {
        let mut out = Vec::new();
        for w in match_title.split_whitespace() {
            out.push(if w.eq_ignore_ascii_case("and") {
                "&"
            } else {
                w
            });
        }
        push_unique_query(&mut queries, &out.join(" "));
    }

    let without_article = strip_leading_article(&match_title);
    if without_article != match_title.trim() {
        push_unique_query(&mut queries, without_article);
    }

    if let Some((prefix, _)) = match_title
        .split_once(':')
        .or_else(|| match_title.split_once(" - "))
    {
        if normalize_for_match(prefix).len() >= 3 {
            push_unique_query(&mut queries, prefix);
        }
    }

    let words: Vec<&str> = match_title.split_whitespace().collect();
    let trimmed_words: Vec<&str> = words
        .iter()
        .copied()
        .filter(|w| !is_filler_folder_word(w))
        .collect();
    if !trimmed_words.is_empty() && trimmed_words.len() < words.len() {
        push_unique_query(&mut queries, &trimmed_words.join(" "));
    } else if words.len() >= 4 {
        push_unique_query(&mut queries, &words[..3].join(" "));
    }

    PosterSearchPlan {
        clean_title,
        match_title,
        year,
        country_hint,
        queries,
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

fn fold_latin_char(ch: char) -> char {
    match ch {
        'á' | 'à' | 'â' | 'ä' | 'ã' | 'å' | 'Á' | 'À' | 'Â' | 'Ä' | 'Ã' | 'Å' => 'a',
        'é' | 'è' | 'ê' | 'ë' | 'É' | 'È' | 'Ê' | 'Ë' => 'e',
        'í' | 'ì' | 'î' | 'ï' | 'Í' | 'Ì' | 'Î' | 'Ï' => 'i',
        'ó' | 'ò' | 'ô' | 'ö' | 'õ' | 'ø' | 'Ó' | 'Ò' | 'Ô' | 'Ö' | 'Õ' | 'Ø' => 'o',
        'ú' | 'ù' | 'û' | 'ü' | 'Ú' | 'Ù' | 'Û' | 'Ü' => 'u',
        'ñ' | 'Ñ' => 'n',
        'ç' | 'Ç' => 'c',
        'ý' | 'ÿ' | 'Ý' | 'Ÿ' => 'y',
        'ž' | 'Ž' => 'z',
        'š' | 'Š' => 's',
        _ => ch,
    }
}

fn normalize_for_match(s: &str) -> String {
    let mut cleaned = String::with_capacity(s.len() + 8);
    for raw_ch in s.chars() {
        let ch = fold_latin_char(raw_ch);
        if matches!(ch, '\'' | '’' | '`') {
            continue;
        }
        if ch == '&' {
            cleaned.push_str(" and ");
        } else if ch.is_ascii_alphanumeric() {
            cleaned.push(ch.to_ascii_lowercase());
        } else {
            cleaned.push(' ');
        }
    }
    collapse_whitespace(&cleaned)
}

/// Optimal string alignment (restricted Damerau-Levenshtein) edit distance on ASCII-normalized strings.
fn damerau_levenshtein(a: &str, b: &str) -> usize {
    let ab = a.as_bytes();
    let bb = b.as_bytes();
    let n = ab.len();
    let m = bb.len();
    if n == 0 {
        return m;
    }
    if m == 0 {
        return n;
    }

    let mut dp = vec![vec![0usize; m + 1]; n + 1];
    for (i, row) in dp.iter_mut().enumerate() {
        row[0] = i;
    }
    for (j, cell) in dp[0].iter_mut().enumerate() {
        *cell = j;
    }

    for i in 1..=n {
        for j in 1..=m {
            let cost = usize::from(ab[i - 1] != bb[j - 1]);
            let mut best = (dp[i - 1][j] + 1)
                .min(dp[i][j - 1] + 1)
                .min(dp[i - 1][j - 1] + cost);
            if i > 1 && j > 1 && ab[i - 1] == bb[j - 2] && ab[i - 2] == bb[j - 1] {
                best = best.min(dp[i - 2][j - 2] + 1);
            }
            dp[i][j] = best;
        }
    }
    dp[n][m]
}

fn canonical_number_token(tok: &str) -> Option<&'static str> {
    match tok {
        "0" | "zero" => Some("0"),
        "1" | "one" | "i" => Some("1"),
        "2" | "two" | "ii" => Some("2"),
        "3" | "three" | "iii" => Some("3"),
        "4" | "four" | "iv" => Some("4"),
        "5" | "five" | "v" => Some("5"),
        "6" | "six" | "vi" => Some("6"),
        "7" | "seven" | "vii" => Some("7"),
        "8" | "eight" | "viii" => Some("8"),
        "9" | "nine" | "ix" => Some("9"),
        "10" | "ten" | "x" => Some("10"),
        "11" | "eleven" => Some("11"),
        "12" | "twelve" => Some("12"),
        "13" | "thirteen" => Some("13"),
        "14" | "fourteen" => Some("14"),
        "15" | "fifteen" => Some("15"),
        "16" | "sixteen" => Some("16"),
        "17" | "seventeen" => Some("17"),
        "18" | "eighteen" => Some("18"),
        "19" | "nineteen" => Some("19"),
        "20" | "twenty" => Some("20"),
        "99" | "ninety" => Some("99"),
        _ => None,
    }
}

fn token_match_weight(a: &str, b: &str) -> f64 {
    if a == b {
        return 1.0;
    }
    if a == "99" && b == "nine" || b == "99" && a == "nine" {
        return 0.9;
    }
    if let (Some(ca), Some(cb)) = (canonical_number_token(a), canonical_number_token(b)) {
        if ca == cb {
            return 0.95;
        }
    }
    let min_len = a.len().min(b.len());
    let max_len = a.len().max(b.len());
    if min_len >= 4 {
        let max_dist = if max_len >= 7 { 2 } else { 1 };
        let dist = damerau_levenshtein(a, b);
        if dist <= max_dist {
            return (1.0 - (dist as f64) / (max_len as f64)).max(0.65);
        }
    }
    if min_len >= 3 && (a.starts_with(b) || b.starts_with(a)) {
        return (min_len as f64) / (max_len as f64);
    }
    0.0
}

fn char_similarity_score(a: &str, b: &str) -> u32 {
    if a.is_empty() || b.is_empty() {
        return 0;
    }
    if a == b {
        return 95;
    }
    let max_len = a.len().max(b.len()) as f64;
    let dist = damerau_levenshtein(a, b) as f64;
    (((1.0 - dist / max_len).max(0.0)) * 95.0).round() as u32
}

fn token_fuzzy_similarity(a_norm: &str, b_norm: &str) -> u32 {
    let a_tokens: Vec<&str> = a_norm.split_whitespace().collect();
    let b_tokens: Vec<&str> = b_norm.split_whitespace().collect();
    if a_tokens.is_empty() || b_tokens.is_empty() {
        return 0;
    }

    let mut pairs: Vec<(usize, usize, f64)> = Vec::new();
    for (ia, ta) in a_tokens.iter().enumerate() {
        for (ib, tb) in b_tokens.iter().enumerate() {
            let w = token_match_weight(ta, tb);
            if w > 0.0 {
                pairs.push((ia, ib, w));
            }
        }
    }
    if pairs.is_empty() {
        return 0;
    }
    pairs.sort_by(|x, y| y.2.total_cmp(&x.2));

    let mut used_a = vec![false; a_tokens.len()];
    let mut used_b = vec![false; b_tokens.len()];
    let mut total_weight = 0.0;
    for (ia, ib, w) in pairs {
        if !used_a[ia] && !used_b[ib] {
            used_a[ia] = true;
            used_b[ib] = true;
            total_weight += w;
        }
    }

    if total_weight <= 0.0 {
        return 0;
    }
    let recall_a = total_weight / (a_tokens.len() as f64);
    let recall_b = total_weight / (b_tokens.len() as f64);
    let f1 = (2.0 * recall_a * recall_b) / (recall_a + recall_b);
    (f1 * 92.0).round() as u32
}

fn word_containment_score(a_norm: &str, b_norm: &str) -> u32 {
    if a_norm.is_empty() || b_norm.is_empty() {
        return 0;
    }
    let a_pad = format!(" {a_norm} ");
    let b_pad = format!(" {b_norm} ");
    if a_pad.contains(&b_pad) || b_pad.contains(&a_pad) {
        let min_len = a_norm.len().min(b_norm.len()) as f64;
        let max_len = a_norm.len().max(b_norm.len()) as f64;
        return 55 + ((min_len / max_len) * 38.0).round() as u32;
    }
    0
}

fn title_similarity_score(query: &str, candidate: &str) -> u32 {
    let q_norm = normalize_for_match(query);
    let c_norm = normalize_for_match(candidate);
    if q_norm.is_empty() || c_norm.is_empty() {
        return 0;
    }
    if q_norm == c_norm {
        return 100;
    }

    let q_art = strip_leading_article(&q_norm);
    let c_art = strip_leading_article(&c_norm);
    if q_art == c_art {
        return 96;
    }

    let q_compact = q_norm.replace(' ', "");
    let c_compact = c_norm.replace(' ', "");
    if q_compact == c_compact {
        return 95;
    }

    let mut best = char_similarity_score(&q_norm, &c_norm);
    best = best.max(char_similarity_score(q_art, c_art));
    best = best.max(char_similarity_score(&q_compact, &c_compact));
    best = best.max(word_containment_score(&q_norm, &c_norm));
    best = best.max(word_containment_score(q_art, c_art));
    best = best.max(token_fuzzy_similarity(&q_norm, &c_norm));
    best = best.max(token_fuzzy_similarity(q_art, c_art));
    best.min(99)
}

fn parse_release_year(release_date: Option<&str>) -> Option<i32> {
    let rel = release_date?.trim();
    if rel.len() < 4 {
        return None;
    }
    rel[..4].parse::<i32>().ok()
}

fn score_candidate_match(
    plan: &PosterSearchPlan,
    candidate_name: &str,
    release_date: Option<&str>,
    country_code: Option<&str>,
    api_score_hint: f64,
) -> Option<u32> {
    let sim = title_similarity_score(&plan.match_title, candidate_name)
        .max(title_similarity_score(&plan.clean_title, candidate_name));
    if sim < MIN_SIMILARITY_SCORE {
        return None;
    }

    let mut score = sim as i32;

    if let (Some(target_y), Some(cand_y)) = (plan.year, parse_release_year(release_date)) {
        let diff = (cand_y - target_y as i32).abs();
        if diff == 0 {
            score += 35;
        } else if diff == 1 {
            score += 15;
        } else if diff > 2 {
            score -= 15;
        }
    }

    if let Some(expected_country) = plan.country_hint {
        if let Some(code) = country_code {
            if code.eq_ignore_ascii_case(expected_country) {
                score += 30;
            }
        } else {
            let cand_norm = normalize_for_match(candidate_name);
            let tag_match = match expected_country {
                "US" => cand_norm
                    .split_whitespace()
                    .any(|t| t == "us" || t == "usa"),
                "GB" => cand_norm.split_whitespace().any(|t| t == "uk" || t == "gb"),
                other => cand_norm
                    .split_whitespace()
                    .any(|t| t.eq_ignore_ascii_case(other)),
            };
            if tag_match {
                score += 20;
            }
        }
    }

    let normalized_hint = if api_score_hint > 1.0 {
        api_score_hint / (api_score_hint + 10.0)
    } else {
        api_score_hint.clamp(0.0, 1.0)
    };
    score += (normalized_hint * 10.0).round() as i32;

    Some(score.max(1) as u32)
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

fn clean_itunes_tv_collection_name(raw: &str) -> String {
    season_suffix_regex().replace(raw, "").trim().to_string()
}

fn pick_itunes_artwork_url_scored(
    json: &Value,
    plan: &PosterSearchPlan,
    is_movie: bool,
) -> Option<(u32, String)> {
    let results = json.get("results")?.as_array()?;
    let target_size = if is_movie { "600x900" } else { "600x600" };

    let mut best: Option<(u32, String)> = None;

    for item in results {
        let Some(raw_url) = item.get("artworkUrl100").and_then(Value::as_str) else {
            continue;
        };
        if !(raw_url.starts_with("https://") || raw_url.starts_with("http://")) {
            continue;
        }
        let release_date = item.get("releaseDate").and_then(Value::as_str);
        let country_code = item
            .get("country")
            .and_then(Value::as_str)
            .and_then(country_tag_code);

        let mut candidates = Vec::new();
        if is_movie {
            if let Some(t) = item.get("trackName").and_then(Value::as_str) {
                candidates.push(t.to_string());
            }
            if let Some(t) = item.get("collectionName").and_then(Value::as_str) {
                candidates.push(t.to_string());
            }
        } else {
            if let Some(t) = item.get("artistName").and_then(Value::as_str) {
                candidates.push(t.to_string());
            }
            if let Some(t) = item.get("collectionName").and_then(Value::as_str) {
                let stripped = clean_itunes_tv_collection_name(t);
                if !stripped.is_empty() {
                    candidates.push(stripped);
                }
                candidates.push(t.to_string());
            }
        }

        let item_best = candidates
            .iter()
            .filter_map(|cand| score_candidate_match(plan, cand, release_date, country_code, 0.0))
            .max();

        if let Some(score) = item_best {
            let is_better = best.as_ref().map(|(b, _)| score > *b).unwrap_or(true);
            if is_better {
                best = Some((score, upgrade_itunes_artwork_url(raw_url, target_size)));
            }
        }
    }

    best
}

#[cfg(test)]
fn pick_itunes_artwork_url(
    json: &Value,
    query: &str,
    year: Option<u16>,
    is_movie: bool,
) -> Option<String> {
    let mut plan = build_poster_search_plan(query);
    if plan.year.is_none() {
        plan.year = year;
    }
    pick_itunes_artwork_url_scored(json, &plan, is_movie).map(|(_, url)| url)
}

fn pick_tvmaze_artwork_url(json: &Value, plan: &PosterSearchPlan) -> Option<(u32, String)> {
    let results = json.as_array()?;
    let mut best: Option<(u32, String)> = None;

    for entry in results {
        let Some(show) = entry.get("show") else {
            continue;
        };
        let Some(name) = show.get("name").and_then(Value::as_str) else {
            continue;
        };
        let Some(img) = show.get("image") else {
            continue;
        };
        let Some(image_url) = img
            .get("original")
            .or_else(|| img.get("medium"))
            .and_then(Value::as_str)
        else {
            continue;
        };
        if !(image_url.starts_with("https://") || image_url.starts_with("http://")) {
            continue;
        }

        let release_date = show.get("premiered").and_then(Value::as_str);
        let country_code = show
            .get("network")
            .and_then(|n| n.get("country"))
            .and_then(|c| c.get("code"))
            .and_then(Value::as_str)
            .or_else(|| {
                show.get("webChannel")
                    .and_then(|n| n.get("country"))
                    .and_then(|c| c.get("code"))
                    .and_then(Value::as_str)
            });
        let api_score = entry.get("score").and_then(Value::as_f64).unwrap_or(0.0);

        if let Some(score) =
            score_candidate_match(plan, name, release_date, country_code, api_score)
        {
            let is_better = best.as_ref().map(|(b, _)| score > *b).unwrap_or(true);
            if is_better {
                best = Some((score, image_url.to_string()));
            }
        }
    }

    best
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

    #[test]
    fn fuzzy_title_similarity_handles_typos_punctuation_articles_and_abbreviations() {
        assert!(title_similarity_score("Breakin Bad", "Breaking Bad") >= 80);
        assert!(title_similarity_score("Sienfeld", "Seinfeld") >= 75);
        assert!(title_similarity_score("Severence", "Severance") >= 80);

        assert!(title_similarity_score("Its Always Sunny", "It's Always Sunny") >= 95);
        assert_eq!(
            title_similarity_score("Rick & Morty", "Rick and Morty"),
            100
        );
        assert_eq!(title_similarity_score("Pokemon", "Pokémon"), 100);
        assert!(title_similarity_score("BreakingBad", "Breaking Bad") >= 95);
        assert!(title_similarity_score("Walking Dead", "The Walking Dead") >= 95);

        assert!(title_similarity_score("Parks and Rec", "Parks and Recreation") >= 70);
        assert!(
            title_similarity_score("Avatar Last Airbender", "Avatar: The Last Airbender") >= 70
        );

        // Unrelated shows stay below the acceptance threshold
        assert!(
            title_similarity_score("Breaking Bad", "Friends") < MIN_SIMILARITY_SCORE,
            "unrelated titles must not pass threshold"
        );
        assert!(
            title_similarity_score("Man", "The Mandalorian") < MIN_SIMILARITY_SCORE,
            "short common word must not match unrelated longer title"
        );
    }

    #[test]
    fn search_plan_handles_camelcase_trailing_articles_and_noise_variants() {
        assert_eq!(
            clean_poster_search_title("BreakingBad"),
            ("Breaking Bad".to_string(), None)
        );
        assert_eq!(
            clean_poster_search_title("Office, The"),
            ("The Office".to_string(), None)
        );
        assert_eq!(
            clean_poster_search_title("Show.Name.S01-S05.REMASTERED.HDR10.10bit.HEVC"),
            ("Show Name".to_string(), None)
        );

        let plan = build_poster_search_plan("The_Office_US_Complete_Season_1_720p_WEB-DL");
        assert_eq!(plan.clean_title, "The Office US");
        assert_eq!(plan.match_title, "The Office");
        assert_eq!(plan.country_hint, Some("US"));
        assert!(plan.queries.contains(&"The Office".to_string()));
        assert!(plan.queries.contains(&"Office".to_string()));
    }

    #[test]
    fn pick_tvmaze_artwork_disambiguates_country_year_and_rejects_unrelated() {
        let office_results = json!([
            {
                "score": 0.9,
                "show": {
                    "name": "The Office",
                    "premiered": "2001-07-09",
                    "network": { "country": { "code": "GB" } },
                    "image": { "original": "https://img.example/office-uk.jpg" }
                }
            },
            {
                "score": 0.9,
                "show": {
                    "name": "The Office",
                    "premiered": "2005-03-24",
                    "network": { "country": { "code": "US" } },
                    "image": { "original": "https://img.example/office-us.jpg" }
                }
            }
        ]);

        let us_plan = build_poster_search_plan("The Office US");
        assert_eq!(
            pick_tvmaze_artwork_url(&office_results, &us_plan).map(|(_, u)| u),
            Some("https://img.example/office-us.jpg".to_string())
        );

        let uk_plan = build_poster_search_plan("The Office UK");
        assert_eq!(
            pick_tvmaze_artwork_url(&office_results, &uk_plan).map(|(_, u)| u),
            Some("https://img.example/office-uk.jpg".to_string())
        );

        let year_2001_plan = build_poster_search_plan("The Office (2001)");
        assert_eq!(
            pick_tvmaze_artwork_url(&office_results, &year_2001_plan).map(|(_, u)| u),
            Some("https://img.example/office-uk.jpg".to_string())
        );

        // Fuzzy typo still finds the right poster
        let typo_plan = build_poster_search_plan("The Ofice");
        assert!(pick_tvmaze_artwork_url(&office_results, &typo_plan).is_some());

        // Completely unrelated query returns None instead of wrong poster
        let unrelated_plan = build_poster_search_plan("Game of Thrones");
        assert_eq!(
            pick_tvmaze_artwork_url(&office_results, &unrelated_plan),
            None
        );
    }
}

//! Pure-Rust episode intelligence and ordering engine using POSIX relative paths.

mod consensus;
mod patterns;

use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};

pub use consensus::{
    apply_three_digit_see_consensus, extract_sibling_diff_numbers, find_constant_sibling_numbers,
};
pub use patterns::{
    clean_display_title, extract_folder_context, is_extra_stem, is_pilot_stem, match_dvd_pattern,
    match_explicit_se, match_fallback_number, strip_noise,
};

/// Supported video file extensions (lowercase, with leading dot).
pub const VIDEO_EXTENSIONS: &[&str] = &[
    ".mp4", ".mkv", ".m4v", ".webm", ".avi", ".mov", ".mpg", ".mpeg", ".vob", ".ts", ".m2ts",
    ".ogv", ".wmv", ".flv",
];

/// Returns `true` if `ext` is a recognized video file extension.
///
/// Accepts either leading-dot (`".mp4"`) or bare (`"mp4"`) forms, case-insensitively.
pub fn is_video_extension(ext: &str) -> bool {
    let trimmed = ext.trim();
    let bare = trimmed.strip_prefix('.').unwrap_or(trimmed);
    !bare.is_empty()
        && VIDEO_EXTENSIONS
            .iter()
            .any(|&candidate| bare.eq_ignore_ascii_case(&candidate[1..]))
}

/// Token produced by [`natural_sort_key`] for natural alphanumeric ordering.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum NaturalToken {
    Text(String),
    Number(u64),
}

/// Split `text` into lowercase text chunks and numeric chunks for natural ordering.
///
/// Digit runs exceeding `u64::MAX` safely fall back to `NaturalToken::Text` without panicking.
pub fn natural_sort_key(text: &str) -> Vec<NaturalToken> {
    let mut tokens = Vec::new();
    let bytes = text.as_bytes();
    let mut i = 0;
    let mut text_start = 0;

    while i < bytes.len() {
        if bytes[i].is_ascii_digit() {
            tokens.push(NaturalToken::Text(text[text_start..i].to_lowercase()));
            let num_start = i;
            while i < bytes.len() && bytes[i].is_ascii_digit() {
                i += 1;
            }
            let num_str = &text[num_start..i];
            match num_str.parse::<u64>() {
                Ok(n) => tokens.push(NaturalToken::Number(n)),
                Err(_) => tokens.push(NaturalToken::Text(num_str.to_string())),
            }
            text_start = i;
        } else {
            i += 1;
        }
    }
    tokens.push(NaturalToken::Text(text[text_start..].to_lowercase()));
    tokens
}

/// Input entry for pure-Rust relative-path episode ordering.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RelativeFileEntry {
    pub relative_path: String,
    pub file_size: u64,
}

/// Intermediate representation produced by the intelligent file analyzer.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AnalyzedEpisode {
    pub file_path: String,
    pub relative_path: String,
    pub filename: String,
    pub parent_rel: String,
    pub file_size: u64,
    pub title: String,
    pub season: Option<i64>,
    pub episode_number: Option<i64>,
    pub disc: Option<i64>,
    pub is_extra: bool,
    pub is_pilot: bool,
    pub confidence: f64,
    pub sort_reason: String,
    pub raw_numeric_candidate: Option<i64>,
    pub explicit_season_episode: bool,
}

/// If a Pilot has no season but other episodes have seasons, align Pilot with the earliest season.
pub fn align_pilot_seasons(analyzed: &mut [AnalyzedEpisode]) {
    let min_season = analyzed
        .iter()
        .filter(|it| !it.is_extra)
        .filter_map(|it| it.season)
        .min();
    if let Some(min_s) = min_season {
        for it in analyzed {
            if it.is_pilot && it.season.is_none() && !it.is_extra {
                it.season = Some(min_s);
            }
        }
    }
}

/// Composite key used to sort analyzed episodes deterministically.
pub type EpisodeSortKey = (u8, (u8, i64), (u8, i64), (u8, i64), Vec<NaturalToken>);

/// Compute the deterministic sort key for an analyzed episode.
pub fn episode_sort_key(it: &AnalyzedEpisode) -> EpisodeSortKey {
    let extra_rank = u8::from(it.is_extra);
    let season_key = match it.season {
        Some(s) => (0u8, s),
        None => (1u8, 0),
    };
    let disc_key = match it.disc {
        Some(d) => (0u8, d),
        None => (1u8, 0),
    };
    let ep_key = match it.episode_number {
        Some(e) => (0u8, e),
        None => (1u8, 0),
    };
    (
        extra_rank,
        season_key,
        disc_key,
        ep_key,
        natural_sort_key(&it.relative_path),
    )
}

fn normalize_relative_posix(raw: &str) -> String {
    raw.replace('\\', "/")
        .trim_start_matches("./")
        .trim_matches('/')
        .to_string()
}

fn split_parent_filename(rel_posix: &str) -> (&str, &str) {
    match rel_posix.rsplit_once('/') {
        Some((parent, name)) => (parent, name),
        None => (".", rel_posix),
    }
}

fn file_stem(filename: &str) -> &str {
    match filename.rsplit_once('.') {
        Some((stem, _)) if !stem.is_empty() => stem,
        _ => filename,
    }
}

fn file_extension(filename: &str) -> Option<&str> {
    match filename.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() && !ext.is_empty() => Some(ext),
        _ => None,
    }
}

/// Analyze and order episodes purely from POSIX relative paths (zero filesystem access).
pub fn analyze_and_order_relative_paths(entries: &[RelativeFileEntry]) -> Vec<AnalyzedEpisode> {
    let normalized: Vec<(String, u64)> = entries
        .iter()
        .filter_map(|e| {
            let rel = normalize_relative_posix(&e.relative_path);
            let (_, fname) = split_parent_filename(&rel);
            if fname.is_empty() || !file_extension(fname).is_some_and(is_video_extension) {
                return None;
            }
            Some((rel, e.file_size))
        })
        .collect();

    if normalized.is_empty() {
        return Vec::new();
    }

    let stems: Vec<String> = normalized
        .iter()
        .map(|(rel, _)| {
            let (_, fname) = split_parent_filename(rel);
            file_stem(fname).to_string()
        })
        .collect();
    let cleaned_stems: Vec<String> = stems.iter().map(|s| strip_noise(s)).collect();

    let mut indices_by_parent: HashMap<String, Vec<usize>> = HashMap::new();
    for (idx, (rel, _)) in normalized.iter().enumerate() {
        let (parent, _) = split_parent_filename(rel);
        indices_by_parent
            .entry(parent.to_string())
            .or_default()
            .push(idx);
    }

    let constant_by_parent: HashMap<String, HashSet<String>> = indices_by_parent
        .iter()
        .map(|(parent, indices)| {
            let sibling_cleaned: Vec<&str> = indices
                .iter()
                .map(|&idx| cleaned_stems[idx].as_str())
                .collect();
            (
                parent.clone(),
                find_constant_sibling_numbers(&sibling_cleaned),
            )
        })
        .collect();

    let empty_set = HashSet::new();
    let mut analyzed: Vec<AnalyzedEpisode> = normalized
        .iter()
        .enumerate()
        .map(|(idx, (rel, file_size))| {
            let (parent, filename) = split_parent_filename(rel);
            let constants = constant_by_parent.get(parent).unwrap_or(&empty_set);
            let (mut season, mut disc, folder_extra) = extract_folder_context(rel);
            let mut is_extra = folder_extra || is_extra_stem(&stems[idx]);
            let is_pilot = is_pilot_stem(&stems[idx]);

            let mut episode_number: Option<i64> = None;
            let mut confidence = 0.45;
            let mut sort_reason = "Natural filename order".to_string();
            let mut raw_numeric: Option<i64> = None;
            let mut explicit_se = false;

            if let Some((s, ep, conf, reason)) = match_explicit_se(&cleaned_stems[idx]) {
                season = Some(s);
                episode_number = Some(ep);
                confidence = conf;
                sort_reason = reason;
                explicit_se = true;
            } else if let Some((d, ep, marks_extra, conf, reason)) =
                match_dvd_pattern(&cleaned_stems[idx], disc)
            {
                disc = d;
                episode_number = Some(ep);
                is_extra = is_extra || marks_extra;
                confidence = conf;
                sort_reason = reason;
            } else if let Some((ep, raw, conf, reason)) =
                match_fallback_number(&cleaned_stems[idx], season, constants)
            {
                episode_number = Some(ep);
                raw_numeric = raw;
                confidence = conf;
                sort_reason = reason;
            } else if is_pilot && !is_extra {
                episode_number = Some(0);
                confidence = 0.82;
                sort_reason = "Detected Pilot episode".to_string();
            }

            if is_extra && confidence < 0.70 {
                sort_reason = "Detected Extra / Bonus feature".to_string();
                confidence = 0.85;
            }

            AnalyzedEpisode {
                file_path: rel.clone(),
                relative_path: rel.clone(),
                filename: filename.to_string(),
                parent_rel: parent.to_string(),
                file_size: *file_size,
                title: String::new(),
                season,
                episode_number,
                disc,
                is_extra,
                is_pilot,
                confidence,
                sort_reason,
                raw_numeric_candidate: raw_numeric,
                explicit_season_episode: explicit_se,
            }
        })
        .collect();

    extract_sibling_diff_numbers(
        &mut analyzed,
        &cleaned_stems,
        &indices_by_parent,
        &constant_by_parent,
    );
    apply_three_digit_see_consensus(&mut analyzed);

    for ((item, stem), cleaned) in analyzed
        .iter_mut()
        .zip(stems.iter())
        .zip(cleaned_stems.iter())
    {
        item.title = clean_display_title(
            stem,
            cleaned,
            item.season,
            item.episode_number,
            item.disc,
            item.is_extra,
        );
    }

    align_pilot_seasons(&mut analyzed);
    analyzed.sort_by_cached_key(episode_sort_key);
    analyzed
}

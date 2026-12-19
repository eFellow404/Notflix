//! Subtitle path matching, folder discovery rules, and language/tag parsing.

use std::collections::HashSet;

use serde::{Deserialize, Serialize};

/// Immediate subdirectory names scanned for subtitle files (matched case-insensitively).
pub const SUBTITLE_DIR_NAMES: &[&str] = &["subs", "subtitles", "sub", "cc"];

/// Mapping from recognized ISO-639-1/2 codes and English names to `(iso_639_1, display_name)`.
const LANGUAGE_TABLE: &[(&str, &str, &str)] = &[
    ("en", "en", "English"),
    ("eng", "en", "English"),
    ("english", "en", "English"),
    ("es", "es", "Spanish"),
    ("spa", "es", "Spanish"),
    ("spanish", "es", "Spanish"),
    ("fr", "fr", "French"),
    ("fre", "fr", "French"),
    ("fra", "fr", "French"),
    ("french", "fr", "French"),
    ("de", "de", "German"),
    ("ger", "de", "German"),
    ("deu", "de", "German"),
    ("german", "de", "German"),
    ("it", "it", "Italian"),
    ("ita", "it", "Italian"),
    ("italian", "it", "Italian"),
    ("pt", "pt", "Portuguese"),
    ("por", "pt", "Portuguese"),
    ("portuguese", "pt", "Portuguese"),
    ("ja", "ja", "Japanese"),
    ("jpn", "ja", "Japanese"),
    ("japanese", "ja", "Japanese"),
    ("ko", "ko", "Korean"),
    ("kor", "ko", "Korean"),
    ("korean", "ko", "Korean"),
    ("zh", "zh", "Chinese"),
    ("chi", "zh", "Chinese"),
    ("zho", "zh", "Chinese"),
    ("chinese", "zh", "Chinese"),
    ("nl", "nl", "Dutch"),
    ("dut", "nl", "Dutch"),
    ("nld", "nl", "Dutch"),
    ("dutch", "nl", "Dutch"),
    ("ru", "ru", "Russian"),
    ("rus", "ru", "Russian"),
    ("russian", "ru", "Russian"),
    ("pl", "pl", "Polish"),
    ("pol", "pl", "Polish"),
    ("polish", "pl", "Polish"),
    ("sv", "sv", "Swedish"),
    ("swe", "sv", "Swedish"),
    ("swedish", "sv", "Swedish"),
    ("ar", "ar", "Arabic"),
    ("ara", "ar", "Arabic"),
    ("arabic", "ar", "Arabic"),
    ("hin", "hi", "Hindi"),
    ("hindi", "hi", "Hindi"),
    ("tr", "tr", "Turkish"),
    ("tur", "tr", "Turkish"),
    ("turkish", "tr", "Turkish"),
];

/// Parsed metadata for a subtitle matched against a relative video path.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RelativeSubtitleMatch {
    pub index: usize,
    pub label: String,
    pub lang: String,
    pub format: String,
    pub filename: String,
    pub relative_path: String,
    pub is_forced: bool,
}

/// Parsed label, ISO-639-1 language code, format, and forced flag for a subtitle track.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SubtitleMeta {
    pub lang: String,
    pub label: String,
    pub format: String,
    pub filename: String,
    pub is_forced: bool,
}

fn split_posix_parent_and_name(path: &str) -> (&str, &str) {
    let trimmed = path.trim_matches('/');
    match trimmed.rsplit_once('/') {
        Some((parent, name)) => (parent, name),
        None => ("", trimmed),
    }
}

fn split_file_stem_and_ext(filename: &str) -> (&str, Option<&str>) {
    match filename.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() => (stem, Some(ext)),
        _ => (filename, None),
    }
}

fn normalize_posix_path(raw: &str) -> String {
    raw.replace('\\', "/").trim_matches('/').to_string()
}

/// Return `"vtt"` or `"srt"` for recognized subtitle file extensions.
pub fn subtitle_format_from_name(name: &str) -> Option<&'static str> {
    let (_, ext_opt) = split_file_stem_and_ext(name);
    let ext = ext_opt?;
    if ext.eq_ignore_ascii_case("vtt") {
        Some("vtt")
    } else if ext.eq_ignore_ascii_case("srt") {
        Some("srt")
    } else {
        None
    }
}

/// Return `true` if `name` is a standard subtitle folder (`Subs`, `Subtitles`, `Sub`, `CC`).
pub fn is_subtitle_subdir(name: &str) -> bool {
    SUBTITLE_DIR_NAMES
        .iter()
        .any(|candidate| name.eq_ignore_ascii_case(candidate))
}

/// If `sub_stem` equals `video_stem` (case-insensitively) or begins with `<video_stem>`
/// followed by `.`, `_`, `-`, or ` `, return the suffix after `<video_stem>`.
pub fn extract_matching_suffix(
    sub_stem: &str,
    video_stem: &str,
    video_stem_lower: &str,
) -> Option<String> {
    let sub_lower = sub_stem.to_lowercase();
    if sub_lower == video_stem_lower {
        return Some(String::new());
    }

    let rest_lower = sub_lower.strip_prefix(video_stem_lower)?;
    if !rest_lower.starts_with(['.', '_', '-', ' ']) {
        return None;
    }

    // Preserve original casing of the suffix when byte boundaries align cleanly.
    if sub_stem.is_char_boundary(video_stem.len())
        && sub_stem[..video_stem.len()].to_lowercase() == video_stem_lower
    {
        Some(sub_stem[video_stem.len()..].to_string())
    } else {
        Some(rest_lower.to_string())
    }
}

fn lookup_unambiguous_language(token_lower: &str) -> Option<(&'static str, &'static str)> {
    LANGUAGE_TABLE
        .iter()
        .find(|&&(key, _, _)| key == token_lower)
        .map(|&(_, code, name)| (code, name))
}

/// Parse language code, friendly display label, and whether the track is forced
/// from a subtitle filename suffix (or whole stem inside a nested stem folder).
pub fn parse_language_and_tags(raw_suffix: &str) -> (String, String, bool) {
    let tokens: Vec<&str> = raw_suffix
        .split(['.', '_', '-', ' ', '(', ')', '[', ']'])
        .filter(|t| !t.is_empty())
        .collect();

    let mut matched_lang: Option<(&'static str, &'static str)> = None;
    let mut is_sdh = false;
    let mut is_forced = false;
    let mut is_commentary = false;
    let mut has_hi_token = false;
    let mut fallback_tokens: Vec<&str> = Vec::new();

    for &tok in &tokens {
        let lower = tok.to_ascii_lowercase();
        match lower.as_str() {
            "sdh" | "cc" => {
                is_sdh = true;
            }
            "forced" => {
                is_forced = true;
            }
            "commentary" => {
                is_commentary = true;
            }
            "hi" => {
                has_hi_token = true;
            }
            _ => {
                if let Some(lang_pair) = lookup_unambiguous_language(&lower) {
                    if matched_lang.is_none() {
                        matched_lang = Some(lang_pair);
                    }
                } else {
                    fallback_tokens.push(tok);
                }
            }
        }
    }

    // Disambiguate `hi`: when another language is already present (e.g. `en.hi.srt`),
    // `hi` denotes Hearing Impaired (SDH); otherwise treat it as ISO-639-1 Hindi.
    if has_hi_token {
        if matched_lang.is_some() {
            is_sdh = true;
        } else {
            matched_lang = Some(("hi", "Hindi"));
        }
    }

    let (lang, mut label) = match matched_lang {
        Some((code, name)) => (code.to_string(), name.to_string()),
        None => {
            let cleaned = fallback_tokens.join(" ");
            let base = if cleaned.is_empty() {
                "Subtitles".to_string()
            } else {
                cleaned
            };
            ("und".to_string(), base)
        }
    };

    if is_sdh {
        label.push_str(" (SDH)");
    }
    if is_forced {
        label.push_str(" (Forced)");
    }
    if is_commentary {
        label.push_str(" (Commentary)");
    }

    (lang, label, is_forced)
}

/// Parse subtitle language/label metadata from a POSIX relative video path and subtitle path.
pub fn parse_subtitle_label_and_lang(video_rel_path: &str, sub_rel_path: &str) -> SubtitleMeta {
    let v_norm = normalize_posix_path(video_rel_path);
    let s_norm = normalize_posix_path(sub_rel_path);
    let (_, v_name) = split_posix_parent_and_name(&v_norm);
    let (v_stem, _) = split_file_stem_and_ext(v_name);
    let v_stem_lower = v_stem.to_lowercase();

    let (s_parent, s_name) = split_posix_parent_and_name(&s_norm);
    let (s_stem, _) = split_file_stem_and_ext(s_name);
    let format = subtitle_format_from_name(s_name)
        .unwrap_or("vtt")
        .to_string();

    let (_, immediate_dir) = split_posix_parent_and_name(s_parent);
    let in_nested_stem_dir =
        !v_stem_lower.is_empty() && immediate_dir.to_lowercase() == v_stem_lower;

    let suffix = if in_nested_stem_dir {
        extract_matching_suffix(s_stem, v_stem, &v_stem_lower).unwrap_or_else(|| s_stem.to_string())
    } else {
        extract_matching_suffix(s_stem, v_stem, &v_stem_lower).unwrap_or_default()
    };
    let (lang, label, is_forced) = parse_language_and_tags(&suffix);

    SubtitleMeta {
        lang,
        label,
        format,
        filename: s_name.to_string(),
        is_forced,
    }
}

fn match_subtitle_subdir_suffix(
    s_parent: &str,
    v_parent: &str,
    s_stem: &str,
    v_stem: &str,
    v_stem_lower: &str,
) -> Option<String> {
    let rel_to_v = if v_parent.is_empty() {
        s_parent
    } else {
        s_parent.strip_prefix(v_parent)?.strip_prefix('/')?
    };
    let mut parts = rel_to_v.split('/');
    let first_dir = parts.next()?;
    if !is_subtitle_subdir(first_dir) {
        return None;
    }
    match parts.next() {
        None => extract_matching_suffix(s_stem, v_stem, v_stem_lower),
        Some(nested_dir) => {
            if parts.next().is_some() || nested_dir.to_lowercase() != v_stem_lower {
                return None;
            }
            Some(
                extract_matching_suffix(s_stem, v_stem, v_stem_lower)
                    .unwrap_or_else(|| s_stem.to_string()),
            )
        }
    }
}

/// Match subtitle tracks for a video path from a flat list of POSIX relative file paths.
///
/// Mirrors disk discovery rules: same directory, immediate `subs`/`subtitles`/`sub`/`cc`
/// subdirectory, or nested `<sub_dir>/<video_stem>/` subdirectory.
pub fn match_subtitles_for_relative_paths(
    video_rel_path: &str,
    candidate_rel_paths: &[String],
) -> Vec<RelativeSubtitleMatch> {
    let v_norm = normalize_posix_path(video_rel_path);
    let (v_parent, v_name) = split_posix_parent_and_name(&v_norm);
    let (v_stem, _) = split_file_stem_and_ext(v_name);
    if v_stem.is_empty() {
        return Vec::new();
    }
    let v_stem_lower = v_stem.to_lowercase();

    let mut seen: HashSet<String> = HashSet::new();
    let mut matches: Vec<(RelativeSubtitleMatch, String, String)> = Vec::new();

    for raw in candidate_rel_paths {
        let s_norm = normalize_posix_path(raw);
        let (s_parent, s_name) = split_posix_parent_and_name(&s_norm);
        let Some(format) = subtitle_format_from_name(s_name) else {
            continue;
        };
        let (s_stem, _) = split_file_stem_and_ext(s_name);

        let suffix = if s_parent == v_parent {
            match extract_matching_suffix(s_stem, v_stem, &v_stem_lower) {
                Some(s) => s,
                None => continue,
            }
        } else {
            match match_subtitle_subdir_suffix(s_parent, v_parent, s_stem, v_stem, &v_stem_lower) {
                Some(s) => s,
                None => continue,
            }
        };

        let path_key = s_norm.to_lowercase();
        if !seen.insert(path_key.clone()) {
            continue;
        }
        let (lang, label, is_forced) = parse_language_and_tags(&suffix);
        let filename_owned = s_name.to_string();
        let filename_lower = s_name.to_lowercase();
        matches.push((
            RelativeSubtitleMatch {
                index: 0,
                label,
                lang,
                format: format.to_string(),
                filename: filename_owned,
                relative_path: s_norm,
                is_forced,
            },
            filename_lower,
            path_key,
        ));
    }

    matches.sort_by(|a, b| {
        let a_not_en = a.0.lang != "en";
        let b_not_en = b.0.lang != "en";
        a_not_en
            .cmp(&b_not_en)
            .then_with(|| a.0.is_forced.cmp(&b.0.is_forced))
            .then_with(|| a.1.cmp(&b.1))
            .then_with(|| a.2.cmp(&b.2))
    });

    matches
        .into_iter()
        .enumerate()
        .map(|(idx, (mut m, _, _))| {
            m.index = idx;
            m
        })
        .collect()
}

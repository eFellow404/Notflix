//! Title normalization, release-tag stripping, and fallback query planning.

use std::sync::OnceLock;

use regex::Regex;
use serde::{Deserialize, Serialize};

use super::collapse_whitespace;
use super::similarity::normalize_for_match;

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

/// Normalized poster lookup plan containing candidate queries, year, and country hint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PosterSearchPlan {
    pub clean_title: String,
    pub match_title: String,
    pub year: Option<u16>,
    pub country_hint: Option<String>,
    pub queries: Vec<String>,
}

pub(super) fn country_tag_code(token: &str) -> Option<&'static str> {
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

pub(super) fn strip_leading_article(s: &str) -> &str {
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

/// Build a ranked poster search plan with deduplicated fallback queries.
pub fn build_poster_search_plan(raw_name: &str) -> PosterSearchPlan {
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
        country_hint: country_hint.map(str::to_string),
        queries,
    }
}

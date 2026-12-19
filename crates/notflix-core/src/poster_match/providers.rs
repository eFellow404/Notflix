//! TVMaze and iTunes artwork candidate scoring and URL selection.

use std::sync::OnceLock;

use regex::Regex;
use serde_json::Value;

use super::query::{country_tag_code, PosterSearchPlan};
use super::similarity::{normalize_for_match, title_similarity_score};
use super::MIN_SIMILARITY_SCORE;

fn season_suffix_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)(?:,\s*|\s+\(|\s+)seasons?\s+\d+\)?$").expect("valid season suffix regex")
    })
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

    if let Some(expected_country) = plan.country_hint.as_deref() {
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

/// Select the highest-scoring iTunes artwork URL and upgrade its resolution.
pub fn pick_itunes_artwork_url_scored(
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

/// Select the highest-scoring TVMaze show artwork URL matching `plan`.
pub fn pick_tvmaze_artwork_url(json: &Value, plan: &PosterSearchPlan) -> Option<(u32, String)> {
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

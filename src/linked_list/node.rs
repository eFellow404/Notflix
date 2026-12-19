//! Node metadata and JSON serialization types for [`super::EpisodeLinkedList`].

use serde::{Deserialize, Serialize};

#[inline]
fn round_decimals(value: f64, scale: f64) -> f64 {
    let rounded = (value * scale).round() / scale;
    if rounded == 0.0 {
        0.0
    } else {
        rounded
    }
}

/// A single episode node inside a TV show's doubly linked list.
#[derive(Debug, Clone)]
pub struct EpisodeNode {
    pub id: String,
    pub show_id: String,
    pub file_path: String,
    pub relative_path: String,
    pub filename: String,
    pub title: String,
    pub season: Option<i64>,
    pub episode_number: Option<i64>,
    pub disc: Option<i64>,
    pub is_extra: bool,
    pub confidence: f64,
    pub sort_reason: String,
    pub position_sec: f64,
    pub duration_sec: f64,
    pub watched: bool,
    pub file_size: u64,
    pub intro_start_sec: Option<f64>,
    pub intro_end_sec: Option<f64>,
    pub intro_confidence: f64,
    pub intro_source: String,
    pub outro_start_sec: Option<f64>,
    pub outro_source: String,
}

impl EpisodeNode {
    /// Compute playback progress percentage (0.0..=100.0), rounded to 1 decimal place.
    pub fn progress_percent(&self) -> f64 {
        if self.watched {
            return 100.0;
        }
        if self.duration_sec <= 0.0 {
            return 0.0;
        }
        let pct = ((self.position_sec / self.duration_sec) * 100.0).clamp(0.0, 100.0);
        round_decimals(pct, 10.0)
    }

    /// Format a short episode badge code (e.g., `"S01E02"`, `"D01·T03"`, `"EXTRA"`).
    pub fn display_code(&self) -> String {
        if self.is_extra {
            return "EXTRA".to_string();
        }
        if let (Some(season), Some(episode_number)) = (self.season, self.episode_number) {
            return format!("S{season:02}E{episode_number:02}");
        }
        if let (Some(disc), Some(episode_number)) = (self.disc, self.episode_number) {
            return format!("D{disc:02}·T{episode_number:02}");
        }
        if let Some(episode_number) = self.episode_number {
            return format!("EP {episode_number:02}");
        }
        if let Some(season) = self.season {
            return format!("S{season:02}");
        }
        if let Some(disc) = self.disc {
            return format!("DISC {disc:02}");
        }
        "EP".to_string()
    }

    /// Serialize this episode node into its API JSON representation.
    pub fn to_json(
        &self,
        prev_id: Option<String>,
        next_id: Option<String>,
        index: Option<usize>,
    ) -> EpisodeJson {
        EpisodeJson {
            id: self.id.clone(),
            show_id: self.show_id.clone(),
            file_path: self.file_path.clone(),
            relative_path: self.relative_path.clone(),
            filename: self.filename.clone(),
            title: self.title.clone(),
            season: self.season,
            episode_number: self.episode_number,
            disc: self.disc,
            is_extra: self.is_extra,
            confidence: round_decimals(self.confidence, 100.0),
            sort_reason: self.sort_reason.clone(),
            position_sec: round_decimals(self.position_sec, 100.0),
            duration_sec: round_decimals(self.duration_sec, 100.0),
            watched: self.watched,
            progress_percent: self.progress_percent(),
            file_size: self.file_size,
            intro_start_sec: self.intro_start_sec.map(|v| round_decimals(v, 100.0)),
            intro_end_sec: self.intro_end_sec.map(|v| round_decimals(v, 100.0)),
            intro_confidence: round_decimals(self.intro_confidence, 100.0),
            intro_source: self.intro_source.clone(),
            outro_start_sec: self.outro_start_sec.map(|v| round_decimals(v, 100.0)),
            outro_source: self.outro_source.clone(),
            display_code: self.display_code(),
            prev_id,
            next_id,
            index,
        }
    }
}

/// JSON representation of an [`EpisodeNode`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EpisodeJson {
    pub id: String,
    pub show_id: String,
    pub file_path: String,
    pub relative_path: String,
    pub filename: String,
    pub title: String,
    pub season: Option<i64>,
    pub episode_number: Option<i64>,
    pub disc: Option<i64>,
    pub is_extra: bool,
    pub confidence: f64,
    pub sort_reason: String,
    pub position_sec: f64,
    pub duration_sec: f64,
    pub watched: bool,
    pub progress_percent: f64,
    pub file_size: u64,
    pub intro_start_sec: Option<f64>,
    pub intro_end_sec: Option<f64>,
    pub intro_confidence: f64,
    pub intro_source: String,
    pub outro_start_sec: Option<f64>,
    pub outro_source: String,
    pub display_code: String,
    pub prev_id: Option<String>,
    pub next_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub index: Option<usize>,
}

/// JSON representation of an [`super::EpisodeLinkedList`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LinkedListJson {
    pub head_id: Option<String>,
    pub tail_id: Option<String>,
    pub current_id: Option<String>,
    pub length: usize,
    pub episodes: Vec<EpisodeJson>,
}

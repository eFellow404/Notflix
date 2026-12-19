//! Pure-Rust media intelligence, chapters, subtitles, intro/outro, and poster WASM exports.

use notflix_core::chapters;
use notflix_core::intelligence::{analyze_and_order_relative_paths, RelativeFileEntry};
use notflix_core::intro_detector::{
    bytes_to_pcm_i16, detect_season_intros_and_outros as core_detect_season_intros_and_outros,
    extract_audio_analysis_from_pcm, extract_visual_fingerprint_from_rgb24, WasmEpisodeFeatures,
    DEFAULT_AUDIO_STEP_SEC, HIGH_RES_AUDIO_SAMPLE_RATE,
};
use notflix_core::poster_match::{build_poster_search_plan, pick_tvmaze_artwork_url};
use notflix_core::subtitles::{convert_subtitle_bytes_to_vtt, parse_subtitle_label_and_lang};
use serde::Serialize;
use wasm_bindgen::prelude::*;

#[derive(Serialize)]
struct PosterPick {
    score: u32,
    url: String,
}

pub(crate) fn order_episode_paths_inner(entries_json: &str) -> Result<String, String> {
    let entries: Vec<RelativeFileEntry> = serde_json::from_str(entries_json)
        .map_err(|e| format!("invalid relative entries JSON: {e}"))?;
    let ordered = analyze_and_order_relative_paths(&entries);
    serde_json::to_string(&ordered).map_err(|e| format!("JSON encode error: {e}"))
}

fn detect_season_intros_and_outros_inner(season_features_json: &str) -> Result<String, String> {
    let features: Vec<WasmEpisodeFeatures> = serde_json::from_str(season_features_json)
        .map_err(|e| format!("invalid season features JSON: {e}"))?;
    let results = core_detect_season_intros_and_outros(&features);
    serde_json::to_string(&results).map_err(|e| format!("JSON encode error: {e}"))
}

/// Intelligently analyze and order episode relative paths from JSON.
#[wasm_bindgen]
pub fn order_episode_paths(entries_json: &str) -> Result<String, JsValue> {
    order_episode_paths_inner(entries_json).map_err(|e| JsValue::from_str(&e))
}

/// Decode raw `.srt` bytes (UTF-8 or ISO-8859-1) and convert to WebVTT.
#[wasm_bindgen]
pub fn convert_srt_to_vtt_bytes(bytes: &[u8]) -> String {
    convert_subtitle_bytes_to_vtt(bytes, "srt").unwrap_or_default()
}

/// Parse subtitle metadata (language code, display label, format, forced flag) as JSON.
#[wasm_bindgen]
pub fn parse_subtitle_meta(video_rel_path: &str, sub_rel_path: &str) -> String {
    let meta = parse_subtitle_label_and_lang(video_rel_path, sub_rel_path);
    serde_json::to_string(&meta).unwrap_or_else(|_| "{}".to_string())
}

/// Extract container chapter markers from raw MKV/WebM/MP4/M4V/MOV bytes as JSON.
#[wasm_bindgen]
pub fn extract_chapters_from_bytes(bytes: &[u8], ext: &str) -> String {
    let markers = chapters::extract_chapters_from_bytes(bytes, ext);
    serde_json::to_string(&markers).unwrap_or_else(|_| "[]".to_string())
}

/// Inspect audio track codecs from raw MKV/WebM/MP4/M4V/MOV header bytes as JSON.
#[wasm_bindgen]
pub fn inspect_audio_codecs_from_bytes(bytes: &[u8], ext: &str) -> String {
    let tracks = chapters::inspect_audio_codecs_from_bytes(bytes, ext);
    serde_json::to_string(&tracks).unwrap_or_else(|_| "[]".to_string())
}

/// Extract 8 kHz spectral+chroma audio fingerprint + 100ms RMS envelope as JSON.
#[wasm_bindgen]
pub fn analyze_audio_pcm_8khz(
    episode_id: &str,
    pcm_i16_le: &[u8],
    duration_sec: f64,
    offset_sec: f64,
) -> String {
    let pcm = bytes_to_pcm_i16(pcm_i16_le);
    let analysis = extract_audio_analysis_from_pcm(
        &pcm,
        HIGH_RES_AUDIO_SAMPLE_RATE,
        episode_id,
        DEFAULT_AUDIO_STEP_SEC,
    )
    .map(|mut a| {
        if duration_sec.is_finite() && duration_sec > 0.0 {
            a.fingerprint.duration_sec = duration_sec;
        }
        a.fingerprint = a.fingerprint.with_offset(offset_sec);
        a
    });
    serde_json::to_string(&analysis).unwrap_or_else(|_| "null".to_string())
}

/// Extract `16x12` RGB24 -> 72-dim YCbCr visual fingerprint as JSON.
#[wasm_bindgen]
pub fn analyze_visual_rgb24(
    episode_id: &str,
    rgb24: &[u8],
    step_sec: f64,
    duration_sec: f64,
    offset_sec: f64,
) -> String {
    let fp = extract_visual_fingerprint_from_rgb24(
        rgb24,
        episode_id,
        step_sec,
        duration_sec,
        offset_sec,
    );
    serde_json::to_string(&fp).unwrap_or_else(|_| "null".to_string())
}

/// Run per-season chapter → audio → visual → silence/subtitle intro & outro detection on JSON features.
#[wasm_bindgen]
pub fn detect_season_intros_and_outros(season_features_json: &str) -> Result<String, JsValue> {
    detect_season_intros_and_outros_inner(season_features_json).map_err(|e| JsValue::from_str(&e))
}

/// Build a ranked poster search plan (clean title, year, country hint, queries) as JSON.
#[wasm_bindgen]
pub fn build_poster_search_queries(raw_title: &str) -> String {
    let plan = build_poster_search_plan(raw_title);
    serde_json::to_string(&plan).unwrap_or_else(|_| "{}".to_string())
}

/// Pick the best matching TVMaze poster URL and score from TVMaze search JSON.
#[wasm_bindgen]
pub fn pick_best_tvmaze_poster(tvmaze_json: &str, raw_title: &str) -> String {
    let Ok(val) = serde_json::from_str::<serde_json::Value>(tvmaze_json) else {
        return "null".to_string();
    };
    let plan = build_poster_search_plan(raw_title);
    let pick = pick_tvmaze_artwork_url(&val, &plan).map(|(score, url)| PosterPick { score, url });
    serde_json::to_string(&pick).unwrap_or_else(|_| "null".to_string())
}

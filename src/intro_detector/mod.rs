//! Cross-episode TV intro and outro detection engine.
//! Pure fingerprinting, matching, refinement, and template logic live in `notflix_core::intro_detector`.

mod audio;
mod pipeline;
mod refine;
mod visual;

pub use crate::chapters::{
    detect_intro_from_chapters, detect_outro_from_chapters, extract_chapters, extract_mkv_chapters,
    extract_mp4_chapters, is_intro_chapter_title, is_outro_chapter_title, ChapterMarker,
};
pub use audio::{
    extract_audio_analysis, extract_audio_analysis_window, extract_audio_fingerprint,
    extract_tail_audio_fingerprint,
};
pub use notflix_core::intro_detector::{
    build_fingerprint, bytes_to_pcm_i16, detect_season_intros_and_outros, discover_intro_template,
    discover_intro_template_default, discover_outro_template, extract_audio_analysis_from_pcm,
    extract_audio_fingerprint_from_pcm, extract_visual_fingerprint_from_rgb24, find_shared_intros,
    find_shared_intros_default, find_shared_outros, guard_span_with_subtitles,
    match_episodes_against_template, match_outros_against_template, parse_vtt_cues, percentile,
    round2, snap_span_to_silence, AudioAnalysis, EpisodeFingerprint, IntroSpan, IntroTemplate,
    SubtitleCue, WasmEpisodeFeatures, WasmEpisodeSpanResult, DEFAULT_AUDIO_SCAN_SEC,
    DEFAULT_AUDIO_STEP_SEC, HIGH_RES_AUDIO_SAMPLE_RATE, MAX_INTRO_SEC, MIN_INTRO_SEC, MIN_STEP_SEC,
    VISUAL_FRAME_BYTES, VISUAL_HEIGHT, VISUAL_WIDTH,
};
pub use pipeline::{
    detect_chapters_server, detect_show_intros_server, detect_show_outros_server,
    detect_show_server, detect_show_server_with_callbacks, detect_show_server_with_chapters,
    ChapterScanResult, ServerDetectionReport, ServerEpisodeInput, ServerScanProgress,
};
pub use refine::refine_span_with_episode_subtitles;
pub use visual::{extract_tail_visual_fingerprint, extract_visual_fingerprint};

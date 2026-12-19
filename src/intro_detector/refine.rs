//! File-backed subtitle cue loading wrapper around `notflix_core::intro_detector`.

use std::path::Path;

use notflix_core::intro_detector::{
    guard_span_with_subtitles, parse_vtt_cues, IntroSpan, SubtitleCue,
};
use notflix_core::subtitles::decode_subtitle_bytes;

use crate::subtitles::discover_subtitles;

/// Load and parse cues from the episode's primary `.srt` or `.vtt` subtitle file.
pub(super) fn load_episode_subtitle_cues(video_path: &Path) -> Option<Vec<SubtitleCue>> {
    let tracks = discover_subtitles(video_path);
    let first_track = tracks.first()?;
    if !first_track.format.eq_ignore_ascii_case("srt")
        && !first_track.format.eq_ignore_ascii_case("vtt")
    {
        return None;
    }
    let bytes = std::fs::read(&first_track.path).ok()?;
    let text = decode_subtitle_bytes(&bytes);
    Some(parse_vtt_cues(&text))
}

/// Discover the primary local subtitle file for `video_path` and guard `span`
/// against overlapping spoken dialogue cues.
pub fn refine_span_with_episode_subtitles(span: &IntroSpan, video_path: &Path) -> IntroSpan {
    match load_episode_subtitle_cues(video_path) {
        Some(cues) => guard_span_with_subtitles(span, &cues),
        None => span.clone(),
    }
}

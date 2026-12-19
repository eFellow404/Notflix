//! Container chapter extraction (delegates pure parsing to `notflix-core`).

mod mkv;
mod mp4;

use std::path::Path;

pub use mkv::extract_mkv_chapters;
pub use mp4::extract_mp4_chapters;
pub use notflix_core::chapters::{
    detect_intro_from_chapters, detect_outro_from_chapters, extract_chapters_from_bytes,
    extract_chapters_from_reader, extract_mkv_chapters_from_reader,
    extract_mp4_chapters_from_reader, inspect_audio_codecs_from_bytes,
    inspect_audio_codecs_from_reader, is_intro_chapter_title, is_outro_chapter_title,
    ChapterMarker, InspectedAudioTrack,
};

/// Extract container chapters for supported video formats (MKV, WebM, MP4, M4V, MOV).
pub fn extract_chapters(file_path: &Path) -> Vec<ChapterMarker> {
    let Some(ext) = file_path.extension().and_then(|e| e.to_str()) else {
        return Vec::new();
    };
    if ext.eq_ignore_ascii_case("mkv") || ext.eq_ignore_ascii_case("webm") {
        extract_mkv_chapters(file_path)
    } else if ext.eq_ignore_ascii_case("mp4")
        || ext.eq_ignore_ascii_case("m4v")
        || ext.eq_ignore_ascii_case("mov")
    {
        extract_mp4_chapters(file_path)
    } else {
        Vec::new()
    }
}

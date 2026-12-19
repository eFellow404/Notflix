//! File-backed wrapper around `notflix_core::chapters::extract_mp4_chapters_from_reader`.

use std::fs::File;
use std::path::Path;

use super::ChapterMarker;

/// Extract Nero `chpl` chapter markers from an MP4/M4V/MOV container.
pub fn extract_mp4_chapters(file_path: &Path) -> Vec<ChapterMarker> {
    let Ok(mut file) = File::open(file_path) else {
        return Vec::new();
    };
    let Ok(meta) = file.metadata() else {
        return Vec::new();
    };
    notflix_core::chapters::extract_mp4_chapters_from_reader(&mut file, meta.len())
}

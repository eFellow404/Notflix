//! File-backed wrapper around `notflix_core::chapters::extract_mkv_chapters_from_reader`.

use std::fs::File;
use std::io::BufReader;
use std::path::Path;

use super::ChapterMarker;

/// Extract chapter markers from an MKV/WebM file without external tools.
///
/// Skips media `Cluster` elements via seeking and follows `SeekHead` pointers
/// when present so scanning multi-GB files takes milliseconds.
pub fn extract_mkv_chapters(file_path: &Path) -> Vec<ChapterMarker> {
    let Ok(file) = File::open(file_path) else {
        return Vec::new();
    };
    let Ok(meta) = file.metadata() else {
        return Vec::new();
    };
    let mut reader = BufReader::new(file);
    notflix_core::chapters::extract_mkv_chapters_from_reader(&mut reader, meta.len())
}

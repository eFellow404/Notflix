//! Subtitle auto-discovery, language/tag parsing, and SRT-to-WebVTT conversion.
//! Pure parsing & conversion live in `notflix_core::subtitles`.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

pub use notflix_core::subtitles::{
    convert_subtitle_bytes_to_vtt, decode_subtitle_bytes, extract_matching_suffix,
    is_subtitle_subdir, match_subtitles_for_relative_paths, normalize_line_endings,
    parse_language_and_tags, parse_subtitle_label_and_lang, srt_to_vtt, subtitle_format_from_name,
    RelativeSubtitleMatch, SubtitleMeta, SUBTITLE_DIR_NAMES,
};

use crate::error::{NotflixError, Result};

/// Metadata for a discovered local subtitle track associated with a video file.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SubtitleTrack {
    pub index: usize,
    pub label: String,
    pub lang: String,
    pub format: String,
    pub filename: String,
    #[serde(skip)]
    pub path: PathBuf,
}

struct DiscoveredSubtitle {
    track: SubtitleTrack,
    is_forced: bool,
    filename_lower: String,
    path_key: String,
}

fn subtitle_format(path: &Path) -> Option<&'static str> {
    let name = path.file_name()?.to_str()?;
    subtitle_format_from_name(name)
}

fn collect_matching_files_in_dir(
    dir: &Path,
    video_stem: &str,
    video_stem_lower: &str,
    match_all: bool,
    seen: &mut HashSet<String>,
    out: &mut Vec<DiscoveredSubtitle>,
) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };

    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(format) = subtitle_format(&path) else {
            continue;
        };
        let Some(sub_stem) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        let Some(filename) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };

        let suffix = if match_all {
            extract_matching_suffix(sub_stem, video_stem, video_stem_lower)
                .unwrap_or_else(|| sub_stem.to_string())
        } else {
            match extract_matching_suffix(sub_stem, video_stem, video_stem_lower) {
                Some(s) => s,
                None => continue,
            }
        };

        let path_key = path.to_string_lossy().to_lowercase();
        if !seen.insert(path_key.clone()) {
            continue;
        }

        let (lang, label, is_forced) = parse_language_and_tags(&suffix);
        let filename_lower = filename.to_lowercase();
        out.push(DiscoveredSubtitle {
            track: SubtitleTrack {
                index: 0,
                label,
                lang,
                format: format.to_string(),
                filename: filename.to_string(),
                path,
            },
            is_forced,
            filename_lower,
            path_key,
        });
    }
}

/// Scan immediate subtitle subdirectories (`Subs/`, `Subtitles/`, `Sub/`, `CC/`)
/// and any nested `<sub_dir>/<video_stem>/` folders inside them.
fn scan_subtitle_subdirs(
    parent: &Path,
    video_stem: &str,
    video_stem_lower: &str,
    seen: &mut HashSet<String>,
    out: &mut Vec<DiscoveredSubtitle>,
) {
    let Ok(parent_entries) = std::fs::read_dir(parent) else {
        return;
    };

    for entry in parent_entries.flatten() {
        let sub_dir = entry.path();
        if !sub_dir.is_dir() {
            continue;
        }
        let Some(dir_name) = sub_dir.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if !is_subtitle_subdir(dir_name) {
            continue;
        }

        collect_matching_files_in_dir(&sub_dir, video_stem, video_stem_lower, false, seen, out);

        let Ok(sub_entries) = std::fs::read_dir(&sub_dir) else {
            continue;
        };
        for sub_entry in sub_entries.flatten() {
            let nested = sub_entry.path();
            if !nested.is_dir() {
                continue;
            }
            let Some(nested_name) = nested.file_name().and_then(|s| s.to_str()) else {
                continue;
            };
            if nested_name.to_lowercase() == video_stem_lower {
                collect_matching_files_in_dir(
                    &nested,
                    video_stem,
                    video_stem_lower,
                    true,
                    seen,
                    out,
                );
            }
        }
    }
}

/// Auto-discover `.srt` and `.vtt` subtitle tracks associated with `video_path`.
pub fn discover_subtitles(video_path: &Path) -> Vec<SubtitleTrack> {
    let Some(raw_parent) = video_path.parent() else {
        return Vec::new();
    };
    let parent = if raw_parent.as_os_str().is_empty() {
        Path::new(".")
    } else {
        raw_parent
    };

    let Some(video_stem) = video_path.file_stem().and_then(|s| s.to_str()) else {
        return Vec::new();
    };
    if video_stem.is_empty() {
        return Vec::new();
    }
    let video_stem_lower = video_stem.to_lowercase();

    let mut seen = HashSet::new();
    let mut discovered = Vec::new();

    collect_matching_files_in_dir(
        parent,
        video_stem,
        &video_stem_lower,
        false,
        &mut seen,
        &mut discovered,
    );
    scan_subtitle_subdirs(
        parent,
        video_stem,
        &video_stem_lower,
        &mut seen,
        &mut discovered,
    );

    discovered.sort_by(|a, b| {
        let a_not_en = a.track.lang != "en";
        let b_not_en = b.track.lang != "en";
        a_not_en
            .cmp(&b_not_en)
            .then_with(|| a.is_forced.cmp(&b.is_forced))
            .then_with(|| a.filename_lower.cmp(&b.filename_lower))
            .then_with(|| a.path_key.cmp(&b.path_key))
    });

    discovered
        .into_iter()
        .enumerate()
        .map(|(idx, mut item)| {
            item.track.index = idx;
            item.track
        })
        .collect()
}

/// Load a discovered subtitle file from disk and return its contents as WebVTT.
pub fn load_subtitle_as_vtt(track: &SubtitleTrack) -> Result<String> {
    let bytes = std::fs::read(&track.path).map_err(|err| {
        if err.kind() == std::io::ErrorKind::NotFound {
            NotflixError::NotFound(format!("Subtitle file not found: {}", track.filename))
        } else {
            NotflixError::Io(err)
        }
    })?;

    convert_subtitle_bytes_to_vtt(&bytes, &track.format).ok_or_else(|| {
        NotflixError::BadRequest(format!("Unsupported subtitle format: {}", track.format))
    })
}

//! Intelligent scanner and episode ordering engine for DVD-ripped TV folders.
//! Pure pattern matching, consensus passes, and ordering live in `notflix_core::intelligence`.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};

use walkdir::WalkDir;

use crate::error::{NotflixError, Result};
use crate::util::{canonicalize_clean, expand_tilde};

pub use notflix_core::intelligence::{
    align_pilot_seasons, analyze_and_order_relative_paths, apply_three_digit_see_consensus,
    clean_display_title, episode_sort_key, extract_folder_context, extract_sibling_diff_numbers,
    find_constant_sibling_numbers, is_extra_stem, is_pilot_stem, is_video_extension,
    match_dvd_pattern, match_explicit_se, match_fallback_number, natural_sort_key, strip_noise,
    AnalyzedEpisode, EpisodeSortKey, NaturalToken, RelativeFileEntry, VIDEO_EXTENSIONS,
};

const IGNORED_DIRS: &[&str] = &[
    "__MACOSX",
    "@eaDir",
    ".Trashes",
    "$RECYCLE.BIN",
    ".git",
    "AUDIO_TS",
];

fn resolve_folder(folder_path: &Path) -> Result<PathBuf> {
    let expanded = expand_tilde(folder_path);
    if !expanded.exists() || !expanded.is_dir() {
        return Err(NotflixError::NotFound(format!(
            "Folder does not exist: {}",
            folder_path.display()
        )));
    }
    Ok(canonicalize_clean(&expanded).unwrap_or(expanded))
}

fn path_to_posix(path: &Path) -> String {
    let mut out = String::new();
    for component in path.components() {
        let segment = match component {
            Component::Normal(os) => os.to_string_lossy(),
            Component::CurDir => Cow::Borrowed("."),
            Component::ParentDir => Cow::Borrowed(".."),
            _ => continue,
        };
        if !out.is_empty() {
            out.push('/');
        }
        out.push_str(&segment);
    }
    if out.is_empty() {
        ".".to_string()
    } else {
        out
    }
}

fn analyze_single_file(
    root: &Path,
    file_path: &Path,
    file_size: u64,
    is_symlink: bool,
    stem: &str,
    cleaned_stem: &str,
    constant_sibling_nums: &HashSet<String>,
) -> AnalyzedEpisode {
    let rel = file_path.strip_prefix(root).unwrap_or(file_path);
    let relative_path = path_to_posix(rel);
    let parent_rel = rel
        .parent()
        .map(path_to_posix)
        .unwrap_or_else(|| ".".to_string());
    let filename = file_path
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();

    let (mut season, mut disc, folder_extra) = extract_folder_context(&relative_path);
    let mut is_extra = folder_extra || is_extra_stem(stem);
    let is_pilot = is_pilot_stem(stem);

    let mut episode_number: Option<i64> = None;
    let mut confidence = 0.45;
    let mut sort_reason = "Natural filename order".to_string();
    let mut raw_numeric: Option<i64> = None;
    let mut explicit_se = false;

    if let Some((s, ep, conf, reason)) = match_explicit_se(cleaned_stem) {
        season = Some(s);
        episode_number = Some(ep);
        confidence = conf;
        sort_reason = reason;
        explicit_se = true;
    } else if let Some((d, ep, marks_extra, conf, reason)) = match_dvd_pattern(cleaned_stem, disc) {
        disc = d;
        episode_number = Some(ep);
        is_extra = is_extra || marks_extra;
        confidence = conf;
        sort_reason = reason;
    } else if let Some((ep, raw, conf, reason)) =
        match_fallback_number(cleaned_stem, season, constant_sibling_nums)
    {
        episode_number = Some(ep);
        raw_numeric = raw;
        confidence = conf;
        sort_reason = reason;
    } else if is_pilot && !is_extra {
        episode_number = Some(0);
        confidence = 0.82;
        sort_reason = "Detected Pilot episode".to_string();
    }

    if is_extra && confidence < 0.70 {
        sort_reason = "Detected Extra / Bonus feature".to_string();
        confidence = 0.85;
    }

    let resolved_path = if is_symlink {
        canonicalize_clean(file_path).unwrap_or_else(|_| file_path.to_path_buf())
    } else {
        file_path.to_path_buf()
    };

    AnalyzedEpisode {
        file_path: resolved_path.to_string_lossy().into_owned(),
        relative_path,
        filename,
        parent_rel,
        file_size,
        title: String::new(),
        season,
        episode_number,
        disc,
        is_extra,
        is_pilot,
        confidence,
        sort_reason,
        raw_numeric_candidate: raw_numeric,
        explicit_season_episode: explicit_se,
    }
}

/// Discover video files under `root`, returning `(path, file_size, is_symlink)` tuples.
fn discover_video_files_in_root(root: &Path) -> Vec<(PathBuf, u64, bool)> {
    let mut found = Vec::new();
    let walker = WalkDir::new(root)
        .sort_by_file_name()
        .into_iter()
        .filter_entry(|entry| {
            if entry.depth() == 0 {
                return true;
            }
            let name = entry.file_name().to_string_lossy();
            if name.starts_with('.') {
                return false;
            }
            if entry.file_type().is_dir() && IGNORED_DIRS.contains(&name.as_ref()) {
                return false;
            }
            true
        });

    for entry in walker {
        let Ok(entry) = entry else {
            continue;
        };
        let ft = entry.file_type();
        let is_symlink = ft.is_symlink();
        if !ft.is_file() && !is_symlink {
            continue;
        }
        let is_video = entry
            .path()
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(is_video_extension);
        if !is_video {
            continue;
        }
        let file_size = if is_symlink {
            match std::fs::metadata(entry.path()) {
                Ok(meta) if meta.is_file() => meta.len(),
                _ => continue,
            }
        } else {
            entry.metadata().map(|m| m.len()).unwrap_or(0)
        };
        found.push((entry.into_path(), file_size, is_symlink));
    }

    found
}

/// Recursively discover video files inside `folder_path`.
pub fn discover_video_files(folder_path: &Path) -> Result<Vec<PathBuf>> {
    let root = resolve_folder(folder_path)?;
    Ok(discover_video_files_in_root(&root)
        .into_iter()
        .map(|(path, _, _)| path)
        .collect())
}

/// Scan a TV show folder and return episodes intelligently ordered.
pub fn scan_and_order_folder(folder_path: &Path) -> Result<Vec<AnalyzedEpisode>> {
    let root = resolve_folder(folder_path)?;
    let video_files = discover_video_files_in_root(&root);
    if video_files.is_empty() {
        return Ok(Vec::new());
    }

    let stems: Vec<String> = video_files
        .iter()
        .map(|(vp, _, _)| {
            vp.file_stem()
                .or_else(|| vp.file_name())
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default()
        })
        .collect();
    let cleaned_stems: Vec<String> = stems.iter().map(|s| strip_noise(s)).collect();

    let mut indices_by_parent: HashMap<String, Vec<usize>> = HashMap::new();
    for (idx, (vp, _, _)) in video_files.iter().enumerate() {
        let parent_key = vp.parent().unwrap_or(&root).to_string_lossy().into_owned();
        indices_by_parent.entry(parent_key).or_default().push(idx);
    }

    let constant_by_parent: HashMap<String, HashSet<String>> = indices_by_parent
        .iter()
        .map(|(parent, indices)| {
            let sibling_cleaned: Vec<&str> = indices
                .iter()
                .map(|&idx| cleaned_stems[idx].as_str())
                .collect();
            (
                parent.clone(),
                find_constant_sibling_numbers(&sibling_cleaned),
            )
        })
        .collect();

    let empty_set = HashSet::new();
    let mut analyzed: Vec<AnalyzedEpisode> = video_files
        .iter()
        .enumerate()
        .map(|(idx, (vp, file_size, is_symlink))| {
            let parent_key = vp.parent().unwrap_or(&root).to_string_lossy().into_owned();
            let constants = constant_by_parent.get(&parent_key).unwrap_or(&empty_set);
            analyze_single_file(
                &root,
                vp,
                *file_size,
                *is_symlink,
                &stems[idx],
                &cleaned_stems[idx],
                constants,
            )
        })
        .collect();

    extract_sibling_diff_numbers(
        &mut analyzed,
        &cleaned_stems,
        &indices_by_parent,
        &constant_by_parent,
    );
    apply_three_digit_see_consensus(&mut analyzed);

    for ((item, stem), cleaned) in analyzed
        .iter_mut()
        .zip(stems.iter())
        .zip(cleaned_stems.iter())
    {
        item.title = clean_display_title(
            stem,
            cleaned,
            item.season,
            item.episode_number,
            item.disc,
            item.is_extra,
        );
    }

    align_pilot_seasons(&mut analyzed);
    analyzed.sort_by_cached_key(episode_sort_key);

    Ok(analyzed)
}

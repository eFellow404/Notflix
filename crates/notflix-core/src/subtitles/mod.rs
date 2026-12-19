//! Pure-Rust subtitle matching, language/tag parsing, and SRT-to-WebVTT conversion.

mod matching;
mod vtt;

pub use matching::{
    extract_matching_suffix, is_subtitle_subdir, match_subtitles_for_relative_paths,
    parse_language_and_tags, parse_subtitle_label_and_lang, subtitle_format_from_name,
    RelativeSubtitleMatch, SubtitleMeta, SUBTITLE_DIR_NAMES,
};
pub use vtt::{
    convert_subtitle_bytes_to_vtt, decode_subtitle_bytes, normalize_line_endings, srt_to_vtt,
};

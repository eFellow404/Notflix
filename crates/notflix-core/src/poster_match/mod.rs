//! Pure-Rust poster search query planning, fuzzy title similarity scoring,
//! and TVMaze / iTunes artwork candidate selection.

mod providers;
mod query;
mod similarity;
#[cfg(test)]
mod tests;

use std::fmt::Write as _;

pub use providers::{pick_itunes_artwork_url_scored, pick_tvmaze_artwork_url};
pub use query::{build_poster_search_plan, clean_poster_search_title, PosterSearchPlan};
pub use similarity::{damerau_levenshtein, title_similarity_score};

/// Minimum fuzzy title similarity score accepted for online poster matches.
pub const MIN_SIMILARITY_SCORE: u32 = 58;
/// Score threshold considered strong enough to stop querying fallback providers.
pub const STRONG_MATCH_THRESHOLD: u32 = 90;

/// Validate image magic bytes and return the corresponding canonical file extension.
pub fn validate_image_magic(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        Some("jpg")
    } else if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("png")
    } else if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("webp")
    } else {
        None
    }
}

/// Percent-encode a query parameter value according to RFC 3986 unreserved characters.
pub fn url_encode_query(s: &str) -> String {
    let mut out = String::with_capacity(s.len() * 3);
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            let _ = write!(&mut out, "%{b:02X}");
        }
    }
    out
}

pub(super) fn collapse_whitespace(input: &str) -> String {
    input.split_whitespace().collect::<Vec<_>>().join(" ")
}

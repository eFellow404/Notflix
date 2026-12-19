//! SRT-to-WebVTT conversion and UTF-8 / ISO-8859-1 decoding.

/// Normalize CRLF (`\r\n`) and lone CR (`\r`) line endings to `\n` in a single pass.
pub fn normalize_line_endings(input: &str) -> String {
    if !input.contains('\r') {
        return input.to_string();
    }
    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut chunk_start = 0;
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\r' {
            out.push_str(&input[chunk_start..i]);
            out.push('\n');
            if i + 1 < bytes.len() && bytes[i + 1] == b'\n' {
                i += 2;
            } else {
                i += 1;
            }
            chunk_start = i;
        } else {
            i += 1;
        }
    }
    out.push_str(&input[chunk_start..]);
    out
}

fn is_srt_timestamp(token: &str) -> bool {
    !token.is_empty()
        && token.contains(':')
        && token
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b':' | b',' | b'.'))
}

fn convert_timing_line(line: &str) -> Option<String> {
    let (left, right) = line.split_once("-->")?;
    let start_raw = left.trim();
    if !is_srt_timestamp(start_raw) {
        return None;
    }

    let right_trimmed = right.trim_start();
    let (end_raw, settings_tail) = match right_trimmed.find(char::is_whitespace) {
        Some(pos) => (&right_trimmed[..pos], &right_trimmed[pos..]),
        None => (right_trimmed, ""),
    };
    if !is_srt_timestamp(end_raw) {
        return None;
    }

    let start_vtt = start_raw.replace(',', ".");
    let end_vtt = end_raw.replace(',', ".");
    let trailing = settings_tail.trim_end();
    if trailing.is_empty() {
        Some(format!("{start_vtt} --> {end_vtt}"))
    } else {
        Some(format!("{start_vtt} --> {end_vtt}{trailing}"))
    }
}

/// Convert SubRip (`.srt`) text to WebVTT (`.vtt`) format.
///
/// Strips UTF-8 BOM, normalizes line endings to `\n`, converts comma decimal
/// separators to dots only on cue timing lines (preserving cue settings and
/// leaving dialogue commas untouched), and prepends `"WEBVTT\n\n"`.
pub fn srt_to_vtt(srt: &str) -> String {
    let without_bom = srt.strip_prefix('\u{feff}').unwrap_or(srt);
    let normalized = normalize_line_endings(without_bom);
    let body = normalized.trim_start_matches('\n');

    let mut out = String::with_capacity(body.len() + 16);
    out.push_str("WEBVTT\n\n");

    for (i, line) in body.split('\n').enumerate() {
        if i > 0 {
            out.push('\n');
        }
        if line.contains("-->") {
            if let Some(converted) = convert_timing_line(line) {
                out.push_str(&converted);
                continue;
            }
        }
        out.push_str(line);
    }

    out
}

/// Decode subtitle bytes as UTF-8, falling back to ISO-8859-1 (Latin-1) byte-to-char decoding.
pub fn decode_subtitle_bytes(bytes: &[u8]) -> String {
    match std::str::from_utf8(bytes) {
        Ok(utf8) => utf8.to_string(),
        Err(_) => bytes.iter().map(|&b| b as char).collect::<String>(),
    }
}

/// Convert raw `.srt` or `.vtt` bytes into normalized WebVTT text.
pub fn convert_subtitle_bytes_to_vtt(bytes: &[u8], format: &str) -> Option<String> {
    let text = decode_subtitle_bytes(bytes);
    if format.eq_ignore_ascii_case("srt") {
        return Some(srt_to_vtt(&text));
    }
    if format.eq_ignore_ascii_case("vtt") {
        let without_bom = text.strip_prefix('\u{feff}').unwrap_or(&text);
        let normalized = normalize_line_endings(without_bom);
        if normalized.starts_with("WEBVTT") {
            return Some(normalized);
        }
        return Some(format!("WEBVTT\n\n{}", normalized.trim_start_matches('\n')));
    }
    None
}

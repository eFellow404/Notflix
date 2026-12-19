//! Fuzzy title similarity scoring (normalization, Damerau-Levenshtein, token matching).

use super::collapse_whitespace;
use super::query::strip_leading_article;

fn fold_latin_char(ch: char) -> char {
    match ch {
        'á' | 'à' | 'â' | 'ä' | 'ã' | 'å' | 'Á' | 'À' | 'Â' | 'Ä' | 'Ã' | 'Å' => 'a',
        'é' | 'è' | 'ê' | 'ë' | 'É' | 'È' | 'Ê' | 'Ë' => 'e',
        'í' | 'ì' | 'î' | 'ï' | 'Í' | 'Ì' | 'Î' | 'Ï' => 'i',
        'ó' | 'ò' | 'ô' | 'ö' | 'õ' | 'ø' | 'Ó' | 'Ò' | 'Ô' | 'Ö' | 'Õ' | 'Ø' => 'o',
        'ú' | 'ù' | 'û' | 'ü' | 'Ú' | 'Ù' | 'Û' | 'Ü' => 'u',
        'ñ' | 'Ñ' => 'n',
        'ç' | 'Ç' => 'c',
        'ý' | 'ÿ' | 'Ý' | 'Ÿ' => 'y',
        'ž' | 'Ž' => 'z',
        'š' | 'Š' => 's',
        _ => ch,
    }
}

pub(super) fn normalize_for_match(s: &str) -> String {
    let mut cleaned = String::with_capacity(s.len() + 8);
    for raw_ch in s.chars() {
        let ch = fold_latin_char(raw_ch);
        if matches!(ch, '\'' | '’' | '`') {
            continue;
        }
        if ch == '&' {
            cleaned.push_str(" and ");
        } else if ch.is_ascii_alphanumeric() {
            cleaned.push(ch.to_ascii_lowercase());
        } else {
            cleaned.push(' ');
        }
    }
    collapse_whitespace(&cleaned)
}

/// Optimal string alignment (restricted Damerau-Levenshtein) edit distance on ASCII-normalized strings.
pub fn damerau_levenshtein(a: &str, b: &str) -> usize {
    let ab = a.as_bytes();
    let bb = b.as_bytes();
    let n = ab.len();
    let m = bb.len();
    if n == 0 {
        return m;
    }
    if m == 0 {
        return n;
    }

    let mut dp = vec![vec![0usize; m + 1]; n + 1];
    for (i, row) in dp.iter_mut().enumerate() {
        row[0] = i;
    }
    for (j, cell) in dp[0].iter_mut().enumerate() {
        *cell = j;
    }

    for i in 1..=n {
        for j in 1..=m {
            let cost = usize::from(ab[i - 1] != bb[j - 1]);
            let mut best = (dp[i - 1][j] + 1)
                .min(dp[i][j - 1] + 1)
                .min(dp[i - 1][j - 1] + cost);
            if i > 1 && j > 1 && ab[i - 1] == bb[j - 2] && ab[i - 2] == bb[j - 1] {
                best = best.min(dp[i - 2][j - 2] + 1);
            }
            dp[i][j] = best;
        }
    }
    dp[n][m]
}

fn canonical_number_token(tok: &str) -> Option<&'static str> {
    match tok {
        "0" | "zero" => Some("0"),
        "1" | "one" | "i" => Some("1"),
        "2" | "two" | "ii" => Some("2"),
        "3" | "three" | "iii" => Some("3"),
        "4" | "four" | "iv" => Some("4"),
        "5" | "five" | "v" => Some("5"),
        "6" | "six" | "vi" => Some("6"),
        "7" | "seven" | "vii" => Some("7"),
        "8" | "eight" | "viii" => Some("8"),
        "9" | "nine" | "ix" => Some("9"),
        "10" | "ten" | "x" => Some("10"),
        "11" | "eleven" => Some("11"),
        "12" | "twelve" => Some("12"),
        "13" | "thirteen" => Some("13"),
        "14" | "fourteen" => Some("14"),
        "15" | "fifteen" => Some("15"),
        "16" | "sixteen" => Some("16"),
        "17" | "seventeen" => Some("17"),
        "18" | "eighteen" => Some("18"),
        "19" | "nineteen" => Some("19"),
        "20" | "twenty" => Some("20"),
        "99" | "ninety" => Some("99"),
        _ => None,
    }
}

fn token_match_weight(a: &str, b: &str) -> f64 {
    if a == b {
        return 1.0;
    }
    if a == "99" && b == "nine" || b == "99" && a == "nine" {
        return 0.9;
    }
    if let (Some(ca), Some(cb)) = (canonical_number_token(a), canonical_number_token(b)) {
        if ca == cb {
            return 0.95;
        }
    }
    let min_len = a.len().min(b.len());
    let max_len = a.len().max(b.len());
    if min_len >= 4 {
        let max_dist = if max_len >= 7 { 2 } else { 1 };
        let dist = damerau_levenshtein(a, b);
        if dist <= max_dist {
            return (1.0 - (dist as f64) / (max_len as f64)).max(0.65);
        }
    }
    if min_len >= 3 && (a.starts_with(b) || b.starts_with(a)) {
        return (min_len as f64) / (max_len as f64);
    }
    0.0
}

fn char_similarity_score(a: &str, b: &str) -> u32 {
    if a.is_empty() || b.is_empty() {
        return 0;
    }
    if a == b {
        return 95;
    }
    let max_len = a.len().max(b.len()) as f64;
    let dist = damerau_levenshtein(a, b) as f64;
    (((1.0 - dist / max_len).max(0.0)) * 95.0).round() as u32
}

fn token_fuzzy_similarity(a_norm: &str, b_norm: &str) -> u32 {
    let a_tokens: Vec<&str> = a_norm.split_whitespace().collect();
    let b_tokens: Vec<&str> = b_norm.split_whitespace().collect();
    if a_tokens.is_empty() || b_tokens.is_empty() {
        return 0;
    }

    let mut pairs: Vec<(usize, usize, f64)> = Vec::new();
    for (ia, ta) in a_tokens.iter().enumerate() {
        for (ib, tb) in b_tokens.iter().enumerate() {
            let w = token_match_weight(ta, tb);
            if w > 0.0 {
                pairs.push((ia, ib, w));
            }
        }
    }
    if pairs.is_empty() {
        return 0;
    }
    pairs.sort_by(|x, y| y.2.total_cmp(&x.2));

    let mut used_a = vec![false; a_tokens.len()];
    let mut used_b = vec![false; b_tokens.len()];
    let mut total_weight = 0.0;
    for (ia, ib, w) in pairs {
        if !used_a[ia] && !used_b[ib] {
            used_a[ia] = true;
            used_b[ib] = true;
            total_weight += w;
        }
    }

    if total_weight <= 0.0 {
        return 0;
    }
    let recall_a = total_weight / (a_tokens.len() as f64);
    let recall_b = total_weight / (b_tokens.len() as f64);
    let f1 = (2.0 * recall_a * recall_b) / (recall_a + recall_b);
    (f1 * 92.0).round() as u32
}

fn word_containment_score(a_norm: &str, b_norm: &str) -> u32 {
    if a_norm.is_empty() || b_norm.is_empty() {
        return 0;
    }
    let a_pad = format!(" {a_norm} ");
    let b_pad = format!(" {b_norm} ");
    if a_pad.contains(&b_pad) || b_pad.contains(&a_pad) {
        let min_len = a_norm.len().min(b_norm.len()) as f64;
        let max_len = a_norm.len().max(b_norm.len()) as f64;
        return 55 + ((min_len / max_len) * 38.0).round() as u32;
    }
    0
}

/// Compute a 0..=100 fuzzy similarity score between a search query and a candidate title.
pub fn title_similarity_score(query: &str, candidate: &str) -> u32 {
    let q_norm = normalize_for_match(query);
    let c_norm = normalize_for_match(candidate);
    if q_norm.is_empty() || c_norm.is_empty() {
        return 0;
    }
    if q_norm == c_norm {
        return 100;
    }

    let q_art = strip_leading_article(&q_norm);
    let c_art = strip_leading_article(&c_norm);
    if q_art == c_art {
        return 96;
    }

    let q_compact = q_norm.replace(' ', "");
    let c_compact = c_norm.replace(' ', "");
    if q_compact == c_compact {
        return 95;
    }

    let mut best = char_similarity_score(&q_norm, &c_norm);
    best = best.max(char_similarity_score(q_art, c_art));
    best = best.max(char_similarity_score(&q_compact, &c_compact));
    best = best.max(word_containment_score(&q_norm, &c_norm));
    best = best.max(word_containment_score(q_art, c_art));
    best = best.max(token_fuzzy_similarity(&q_norm, &c_norm));
    best = best.max(token_fuzzy_similarity(q_art, c_art));
    best.min(99)
}

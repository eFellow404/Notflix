use serde_json::{json, Value};

use super::*;

fn pick_itunes_artwork_url(
    json: &Value,
    query: &str,
    year: Option<u16>,
    is_movie: bool,
) -> Option<String> {
    let mut plan = build_poster_search_plan(query);
    if plan.year.is_none() {
        plan.year = year;
    }
    pick_itunes_artwork_url_scored(json, &plan, is_movie).map(|(_, url)| url)
}

#[test]
fn validate_image_magic_detects_jpeg_png_webp() {
    assert_eq!(validate_image_magic(&[0xff, 0xd8, 0xff, 0xe0]), Some("jpg"));
    assert_eq!(
        validate_image_magic(b"\x89PNG\r\n\x1a\n\x00\x00"),
        Some("png")
    );
    assert_eq!(
        validate_image_magic(b"RIFF\x12\x34\x56\x78WEBP"),
        Some("webp")
    );
    assert_eq!(validate_image_magic(b"GIF89a"), None);
    assert_eq!(validate_image_magic(&[0xff, 0xd8]), None);
    assert_eq!(validate_image_magic(b""), None);
}

#[test]
fn clean_poster_search_title_strips_tags_and_extracts_years() {
    assert_eq!(
        clean_poster_search_title("Breaking.Bad.S01.1080p.BluRay.x264"),
        ("Breaking Bad".to_string(), None)
    );
    assert_eq!(
        clean_poster_search_title("Breaking Bad (2008)"),
        ("Breaking Bad".to_string(), Some(2008))
    );
    assert_eq!(
        clean_poster_search_title("The.Matrix.1999.1080p.BluRay.x265.HEVC"),
        ("The Matrix".to_string(), Some(1999))
    );
    assert_eq!(
        clean_poster_search_title("The_Office_US_Complete_Season_1_720p_WEB-DL"),
        ("The Office US".to_string(), None)
    );
    assert_eq!(
        clean_poster_search_title("2001 A Space Odyssey (1968)"),
        ("2001 A Space Odyssey".to_string(), Some(1968))
    );
    assert_eq!(
        clean_poster_search_title("1080p"),
        ("1080p".to_string(), None)
    );
}

#[test]
fn url_encode_query_escapes_spaces_and_special_chars() {
    assert_eq!(url_encode_query("Breaking Bad"), "Breaking%20Bad");
    assert_eq!(
        url_encode_query("Law & Order: SVU"),
        "Law%20%26%20Order%3A%20SVU"
    );
}

#[test]
fn pick_itunes_artwork_prefers_year_and_upgrades_resolution() {
    let movie_json = json!({
        "results": [
            {
                "trackName": "Dune",
                "releaseDate": "1984-12-14T08:00:00Z",
                "artworkUrl100": "https://example.com/1984/100x100bb.jpg"
            },
            {
                "trackName": "Dune",
                "releaseDate": "2021-10-22T07:00:00Z",
                "artworkUrl100": "https://example.com/2021/100x100bb.jpg"
            }
        ]
    });
    assert_eq!(
        pick_itunes_artwork_url(&movie_json, "Dune", Some(2021), true).as_deref(),
        Some("https://example.com/2021/600x900bb.jpg")
    );

    let tv_json = json!({
        "results": [
            {
                "artistName": "Breaking Bad",
                "collectionName": "Breaking Bad, Season 1",
                "artworkUrl100": "https://example.com/bb/100x100bb.jpg"
            }
        ]
    });
    assert_eq!(
        pick_itunes_artwork_url(&tv_json, "Breaking Bad", None, false).as_deref(),
        Some("https://example.com/bb/600x600bb.jpg")
    );
}

#[test]
fn fuzzy_title_similarity_handles_typos_punctuation_articles_and_abbreviations() {
    assert!(title_similarity_score("Breakin Bad", "Breaking Bad") >= 80);
    assert!(title_similarity_score("Sienfeld", "Seinfeld") >= 75);
    assert!(title_similarity_score("Severence", "Severance") >= 80);

    assert!(title_similarity_score("Its Always Sunny", "It's Always Sunny") >= 95);
    assert_eq!(
        title_similarity_score("Rick & Morty", "Rick and Morty"),
        100
    );
    assert_eq!(title_similarity_score("Pokemon", "Pokémon"), 100);
    assert!(title_similarity_score("BreakingBad", "Breaking Bad") >= 95);
    assert!(title_similarity_score("Walking Dead", "The Walking Dead") >= 95);

    assert!(title_similarity_score("Parks and Rec", "Parks and Recreation") >= 70);
    assert!(title_similarity_score("Avatar Last Airbender", "Avatar: The Last Airbender") >= 70);

    assert!(
        title_similarity_score("Breaking Bad", "Friends") < MIN_SIMILARITY_SCORE,
        "unrelated titles must not pass threshold"
    );
    assert!(
        title_similarity_score("Man", "The Mandalorian") < MIN_SIMILARITY_SCORE,
        "short common word must not match unrelated longer title"
    );
}

#[test]
fn search_plan_handles_camelcase_trailing_articles_and_noise_variants() {
    assert_eq!(
        clean_poster_search_title("BreakingBad"),
        ("Breaking Bad".to_string(), None)
    );
    assert_eq!(
        clean_poster_search_title("Office, The"),
        ("The Office".to_string(), None)
    );
    assert_eq!(
        clean_poster_search_title("Show.Name.S01-S05.REMASTERED.HDR10.10bit.HEVC"),
        ("Show Name".to_string(), None)
    );

    let plan = build_poster_search_plan("The_Office_US_Complete_Season_1_720p_WEB-DL");
    assert_eq!(plan.clean_title, "The Office US");
    assert_eq!(plan.match_title, "The Office");
    assert_eq!(plan.country_hint.as_deref(), Some("US"));
    assert!(plan.queries.contains(&"The Office".to_string()));
    assert!(plan.queries.contains(&"Office".to_string()));
}

#[test]
fn pick_tvmaze_artwork_disambiguates_country_year_and_rejects_unrelated() {
    let office_results = json!([
        {
            "score": 0.9,
            "show": {
                "name": "The Office",
                "premiered": "2001-07-09",
                "network": { "country": { "code": "GB" } },
                "image": { "original": "https://img.example/office-uk.jpg" }
            }
        },
        {
            "score": 0.9,
            "show": {
                "name": "The Office",
                "premiered": "2005-03-24",
                "network": { "country": { "code": "US" } },
                "image": { "original": "https://img.example/office-us.jpg" }
            }
        }
    ]);

    let us_plan = build_poster_search_plan("The Office US");
    assert_eq!(
        pick_tvmaze_artwork_url(&office_results, &us_plan).map(|(_, u)| u),
        Some("https://img.example/office-us.jpg".to_string())
    );

    let uk_plan = build_poster_search_plan("The Office UK");
    assert_eq!(
        pick_tvmaze_artwork_url(&office_results, &uk_plan).map(|(_, u)| u),
        Some("https://img.example/office-uk.jpg".to_string())
    );

    let year_2001_plan = build_poster_search_plan("The Office (2001)");
    assert_eq!(
        pick_tvmaze_artwork_url(&office_results, &year_2001_plan).map(|(_, u)| u),
        Some("https://img.example/office-uk.jpg".to_string())
    );

    let typo_plan = build_poster_search_plan("The Ofice");
    assert!(pick_tvmaze_artwork_url(&office_results, &typo_plan).is_some());

    let unrelated_plan = build_poster_search_plan("Game of Thrones");
    assert_eq!(
        pick_tvmaze_artwork_url(&office_results, &unrelated_plan),
        None
    );
}

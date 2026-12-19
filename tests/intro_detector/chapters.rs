use std::collections::HashSet;
use std::fs;

use notflix::chapters as chapters_mod;
use notflix::intro_detector::{
    self as detector_mod, detect_intro_from_chapters, detect_outro_from_chapters,
    detect_show_intros_server, detect_show_outros_server, extract_mkv_chapters,
    extract_mp4_chapters, is_outro_chapter_title, ChapterMarker,
};

use crate::common::{
    build_minimal_mkv_with_chapters, build_minimal_mp4_with_chpl,
    build_mkv_with_seekhead_past_cluster,
};

#[test]
fn mkv_and_mp4_chapter_extraction_and_server_detection() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let base = tmp.path();

    let mkv_path = base.join("S01E01.mkv");
    fs::write(
        &mkv_path,
        build_minimal_mkv_with_chapters(&[
            (0.0, 25.0, "Cold Open"),
            (25.0, 88.0, "Opening Credits"),
            (88.0, 1200.0, "Act I"),
        ]),
    )
    .expect("write mkv");

    let mkv_chapters = extract_mkv_chapters(&mkv_path);
    assert_eq!(mkv_chapters.len(), 3);
    assert_eq!(mkv_chapters[1].title, "Opening Credits");
    let mkv_span = detect_intro_from_chapters(&mkv_chapters, 1200.0).expect("mkv intro span");
    assert!((mkv_span.start_sec - 25.0).abs() < 1e-6);
    assert!((mkv_span.end_sec - 88.0).abs() < 1e-6);
    assert_eq!(mkv_span.source, "chapters");

    let mp4_path = base.join("S01E02.mp4");
    fs::write(
        &mp4_path,
        build_minimal_mp4_with_chpl(&[(0.0, "Teaser"), (42.0, "Intro"), (102.0, "Main Episode")]),
    )
    .expect("write mp4");

    let mp4_chapters = extract_mp4_chapters(&mp4_path);
    assert_eq!(mp4_chapters.len(), 3);
    let mp4_span = detect_intro_from_chapters(&mp4_chapters, 1200.0).expect("mp4 intro span");
    assert!((mp4_span.start_sec - 42.0).abs() < 1e-6);
    assert!((mp4_span.end_sec - 102.0).abs() < 1e-6);

    let (detected, method) = detect_show_intros_server(
        &[
            ("ep1".to_string(), mkv_path, 1200.0),
            ("ep2".to_string(), mp4_path, 1200.0),
        ],
        false,
    );
    assert_eq!(method, "chapters");
    let keys: HashSet<&str> = detected.keys().map(|k| k.as_str()).collect();
    assert_eq!(keys, HashSet::from(["ep1", "ep2"]));
}

#[test]
fn mkv_seekhead_jumps_past_cluster_and_corrupt_files_never_panic() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let base = tmp.path();

    let seek_mkv = base.join("seekhead.mkv");
    fs::write(
        &seek_mkv,
        build_mkv_with_seekhead_past_cluster(&[
            (0.0, 10.0, "Cold Open"),
            (10.0, 55.0, "OP 1"),
            (55.0, 1400.0, "Part A"),
        ]),
    )
    .expect("write seekhead mkv");

    let chapters = extract_mkv_chapters(&seek_mkv);
    assert_eq!(chapters.len(), 3);
    assert_eq!(chapters[1].title, "OP 1");
    let span = detect_intro_from_chapters(&chapters, 1400.0).expect("seekhead intro");
    assert!((span.start_sec - 10.0).abs() < 1e-6);
    assert!((span.end_sec - 55.0).abs() < 1e-6);

    // Corrupt / truncated MKV and MP4 files must never panic
    let corrupt_mkv = base.join("corrupt.mkv");
    fs::write(
        &corrupt_mkv,
        b"\x1a\x45\xdf\xa3\x01\xff\xff\xff\xff\xff\xff\xff",
    )
    .expect("write");
    assert!(extract_mkv_chapters(&corrupt_mkv).is_empty());

    let corrupt_mp4 = base.join("corrupt.mp4");
    fs::write(
        &corrupt_mp4,
        b"\x00\x00\x00\x01moov\xff\xff\xff\xff\xff\xff\xff\xff",
    )
    .expect("write");
    assert!(extract_mp4_chapters(&corrupt_mp4).is_empty());
}

#[test]
fn chapter_bounds_reject_unreasonable_lengths() {
    let too_short = vec![
        ChapterMarker {
            start_sec: 0.0,
            end_sec: Some(5.0),
            title: "Intro".to_string(),
        },
        ChapterMarker {
            start_sec: 5.0,
            end_sec: Some(1000.0),
            title: "Episode".to_string(),
        },
    ];
    let too_long = vec![
        ChapterMarker {
            start_sec: 0.0,
            end_sec: Some(400.0),
            title: "Opening".to_string(),
        },
        ChapterMarker {
            start_sec: 400.0,
            end_sec: Some(1000.0),
            title: "Act 2".to_string(),
        },
    ];
    assert!(detect_intro_from_chapters(&too_short, 1000.0).is_none());
    assert!(detect_intro_from_chapters(&too_long, 1000.0).is_none());
}

#[test]
fn chapters_direct_import_and_intro_detector_reexports() {
    assert!(chapters_mod::is_intro_chapter_title("Opening Credits"));
    assert!(detector_mod::is_intro_chapter_title("Opening Credits"));
    assert!(detector_mod::is_intro_chapter_title("Main Title"));
    assert!(detector_mod::is_intro_chapter_title("OP1"));
    assert!(!detector_mod::is_intro_chapter_title("Episode 1"));

    let tmp = tempfile::tempdir().expect("tempdir");
    let mkv_path = tmp.path().join("ep.mkv");
    fs::write(
        &mkv_path,
        build_minimal_mkv_with_chapters(&[
            (0.0, 20.0, "Cold Open"),
            (20.0, 75.0, "Intro"),
            (75.0, 1200.0, "Act 1"),
        ]),
    )
    .expect("write mkv");

    let extracted_direct = chapters_mod::extract_chapters(&mkv_path);
    let extracted_reexport = detector_mod::extract_chapters(&mkv_path);
    assert_eq!(extracted_direct, extracted_reexport);

    let titles: Vec<&str> = extracted_direct.iter().map(|c| c.title.as_str()).collect();
    assert_eq!(titles, vec!["Cold Open", "Intro", "Act 1"]);

    let span = chapters_mod::detect_intro_from_chapters(&extracted_direct, 1200.0)
        .expect("chapter intro span");
    assert!((span.start_sec - 20.0).abs() < 1e-6);
    assert!((span.end_sec - 75.0).abs() < 1e-6);
    assert!((span.duration_sec() - 55.0).abs() < 1e-6);
}

#[test]
fn outro_chapter_title_matching_accepts_credits_and_rejects_intros() {
    for title in [
        "Credits",
        "End Credits",
        "Closing Credits",
        "Ending",
        "Ending Theme",
        "Outro",
        "ED",
        "ED1",
        "ED2",
        "ED 2",
        "Closing",
        "Closing Theme",
        "End Theme",
        "End Titles",
        "Next Time",
        "Next Episode",
        "Preview",
        "Epilogue",
        "Chapter 6: End Credits",
    ] {
        assert!(
            is_outro_chapter_title(title),
            "expected outro match for {title:?}"
        );
        assert!(
            chapters_mod::is_outro_chapter_title(title),
            "expected direct chapters match for {title:?}"
        );
    }

    for title in [
        "",
        "   ",
        "Opening",
        "Opening Credits",
        "Intro",
        "Intro Credits",
        "Cold Open",
        "Act I",
        "Chapter 1",
        "Edited Scene",
        "Redemption",
        "The Wedding",
    ] {
        assert!(
            !is_outro_chapter_title(title),
            "expected non-outro for {title:?}"
        );
    }
}

#[test]
fn detect_outro_from_chapters_rejects_early_and_accepts_final_credits() {
    let duration = 1200.0;

    // Early chapter titled "Credits" (at 5% of duration) must be rejected
    let early_only = vec![
        ChapterMarker {
            start_sec: 60.0,
            end_sec: Some(120.0),
            title: "Credits".to_string(),
        },
        ChapterMarker {
            start_sec: 120.0,
            end_sec: Some(duration),
            title: "Main Episode".to_string(),
        },
    ];
    assert!(detect_outro_from_chapters(&early_only, duration).is_none());

    // Final-35% "End Credits" (and later "Preview") picks earliest valid outro chapter
    let with_credits = vec![
        ChapterMarker {
            start_sec: 0.0,
            end_sec: Some(90.0),
            title: "Opening Credits".to_string(),
        },
        ChapterMarker {
            start_sec: 90.0,
            end_sec: Some(1110.0),
            title: "Main Episode".to_string(),
        },
        ChapterMarker {
            start_sec: 1110.0,
            end_sec: Some(1175.0),
            title: "End Credits".to_string(),
        },
        ChapterMarker {
            start_sec: 1175.0,
            end_sec: Some(1200.0),
            title: "Preview".to_string(),
        },
    ];
    let span = detect_outro_from_chapters(&with_credits, duration).expect("outro span");
    assert!((span.start_sec - 1110.0).abs() < 1e-6);
    assert!((span.end_sec - 1200.0).abs() < 1e-6);
    assert!((span.confidence - 0.96).abs() < 1e-6);
    assert_eq!(span.source, "chapter");

    // Works when duration_sec == 0.0 by deriving effective duration from chapter end_sec
    let derived = detect_outro_from_chapters(&with_credits, 0.0).expect("derived outro span");
    assert!((derived.start_sec - 1110.0).abs() < 1e-6);
    assert!((derived.end_sec - 1200.0).abs() < 1e-6);

    // Server-side chapter outro detection picks up MKV files without ffmpeg
    let tmp = tempfile::tempdir().expect("tempdir");
    let ep1_mkv = tmp.path().join("S01E01.mkv");
    fs::write(
        &ep1_mkv,
        build_minimal_mkv_with_chapters(&[
            (0.0, 60.0, "Opening Credits"),
            (60.0, 1115.0, "Episode"),
            (1115.0, 1200.0, "End Credits"),
        ]),
    )
    .expect("write mkv");
    let server_outros = detect_show_outros_server(&[("ep1".to_string(), ep1_mkv, 1200.0)], false);
    let ep1_outro = server_outros.get("ep1").expect("server chapter outro");
    assert!((ep1_outro.start_sec - 1115.0).abs() < 1e-6);
    assert_eq!(ep1_outro.source, "chapter");
}

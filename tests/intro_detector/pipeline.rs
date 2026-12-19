use std::fs;

use notflix::intro_detector::{
    detect_chapters_server, detect_show_intros_server, detect_show_server,
    detect_show_server_with_callbacks, ServerEpisodeInput,
};

use crate::common::{build_minimal_mkv_with_chapters, build_minimal_mp4_with_chpl};

#[test]
fn per_season_detection_handles_different_themes_per_season() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let base = tmp.path();

    let s1_e1 = base.join("S01E01.mkv");
    let s1_e2 = base.join("S01E02.mkv");
    let s2_e1 = base.join("S02E01.mkv");
    let s2_e2 = base.join("S02E02.mp4");

    // Season 1: 63s intro at 25..88, outro at 1115..1200
    for path in [&s1_e1, &s1_e2] {
        fs::write(
            path,
            build_minimal_mkv_with_chapters(&[
                (0.0, 25.0, "Cold Open"),
                (25.0, 88.0, "Opening Credits"),
                (88.0, 1115.0, "Episode"),
                (1115.0, 1200.0, "End Credits"),
            ]),
        )
        .expect("write s1 mkv");
    }

    // Season 2: different 45s intro at 45..90, outro at 1140..1200
    fs::write(
        &s2_e1,
        build_minimal_mkv_with_chapters(&[
            (0.0, 45.0, "Cold Open"),
            (45.0, 90.0, "Opening Credits"),
            (90.0, 1140.0, "Episode"),
            (1140.0, 1200.0, "End Credits"),
        ]),
    )
    .expect("write s2 mkv");
    fs::write(
        &s2_e2,
        build_minimal_mp4_with_chpl(&[
            (0.0, "Teaser"),
            (45.0, "Intro"),
            (90.0, "Main Episode"),
            (1140.0, "Credits"),
        ]),
    )
    .expect("write s2 mp4");

    let inputs = vec![
        ServerEpisodeInput {
            id: "s1e1".to_string(),
            path: s1_e1,
            duration_sec: 1200.0,
            season: Some(1),
        },
        ServerEpisodeInput {
            id: "s1e2".to_string(),
            path: s1_e2,
            duration_sec: 1200.0,
            season: Some(1),
        },
        ServerEpisodeInput {
            id: "s2e1".to_string(),
            path: s2_e1,
            duration_sec: 1200.0,
            season: Some(2),
        },
        ServerEpisodeInput {
            id: "s2e2".to_string(),
            path: s2_e2,
            duration_sec: 1200.0,
            season: Some(2),
        },
    ];

    let mut progress_events = Vec::new();
    let report = detect_show_server(&inputs, false, 2, |p| progress_events.push(p));

    assert_eq!(report.method, "chapters");
    assert_eq!(report.intros.len(), 4);
    assert_eq!(report.outros.len(), 4);
    assert!(!progress_events.is_empty());

    assert!((report.intros["s1e1"].start_sec - 25.0).abs() < 1e-6);
    assert!((report.intros["s1e1"].end_sec - 88.0).abs() < 1e-6);
    assert!((report.intros["s2e1"].start_sec - 45.0).abs() < 1e-6);
    assert!((report.intros["s2e1"].end_sec - 90.0).abs() < 1e-6);
    assert!((report.intros["s2e2"].start_sec - 45.0).abs() < 1e-6);
    assert!((report.intros["s2e2"].end_sec - 90.0).abs() < 1e-6);
    assert!((report.outros["s1e2"].start_sec - 1115.0).abs() < 1e-6);
    assert!((report.outros["s2e2"].start_sec - 1140.0).abs() < 1e-6);

    // Single episode without chapters reports insufficient_episodes
    let single = vec![ServerEpisodeInput {
        id: "only".to_string(),
        path: base.join("missing.mkv"),
        duration_sec: 1200.0,
        season: Some(1),
    }];
    let single_report = detect_show_server(&single, false, 1, |_| {});
    assert_eq!(single_report.method, "insufficient_episodes");
    assert!(single_report.intros.is_empty());
}

#[test]
fn detect_show_server_with_callbacks_emits_batches_incrementally() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let base = tmp.path();
    let ep1 = base.join("S01E01.mkv");
    let ep2 = base.join("S01E02.mkv");
    for p in [&ep1, &ep2] {
        fs::write(
            p,
            build_minimal_mkv_with_chapters(&[
                (0.0, 20.0, "Cold Open"),
                (20.0, 75.0, "Opening Credits"),
                (75.0, 1140.0, "Episode"),
                (1140.0, 1200.0, "End Credits"),
            ]),
        )
        .expect("write mkv");
    }

    let inputs = vec![
        ServerEpisodeInput {
            id: "ep1".to_string(),
            path: ep1,
            duration_sec: 1200.0,
            season: Some(1),
        },
        ServerEpisodeInput {
            id: "ep2".to_string(),
            path: ep2,
            duration_sec: 1200.0,
            season: Some(1),
        },
    ];

    let mut batch_intros = std::collections::HashMap::new();
    let mut batch_outros = std::collections::HashMap::new();
    let report = detect_show_server_with_callbacks(
        &inputs,
        None,
        false,
        true,
        1,
        |_| {},
        |intros, outros| {
            for (k, v) in intros {
                batch_intros.insert(k.clone(), v.clone());
            }
            for (k, v) in outros {
                batch_outros.insert(k.clone(), v.clone());
            }
        },
    );

    assert_eq!(report.method, "chapters");
    assert_eq!(batch_intros.len(), 2);
    assert_eq!(batch_outros.len(), 2);
    assert!((batch_intros["ep1"].start_sec - 20.0).abs() < 1e-6);
    assert!((batch_outros["ep2"].start_sec - 1140.0).abs() < 1e-6);
}

#[test]
fn partial_chapter_season_does_not_skip_remaining_episodes_when_chapters_incomplete() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let base = tmp.path();

    let ep1_path = base.join("ep1.mkv");
    fs::write(
        &ep1_path,
        build_minimal_mkv_with_chapters(&[
            (0.0, 10.0, "Cold Open"),
            (10.0, 55.0, "Opening"),
            (55.0, 1200.0, "Main Episode"),
        ]),
    )
    .expect("write ep1 mkv");

    let ep2_path = base.join("ep2.mkv");
    fs::write(&ep2_path, build_minimal_mkv_with_chapters(&[])).expect("write ep2 mkv");

    let inputs = vec![
        ServerEpisodeInput {
            id: "ep1".to_string(),
            path: ep1_path.clone(),
            duration_sec: 1200.0,
            season: Some(1),
        },
        ServerEpisodeInput {
            id: "ep2".to_string(),
            path: ep2_path.clone(),
            duration_sec: 1200.0,
            season: Some(1),
        },
    ];

    let chapters = detect_chapters_server(&inputs);
    assert!(chapters.intros.contains_key("ep1"));
    assert!(!chapters.intros.contains_key("ep2"));
    assert!((chapters.intros["ep1"].start_sec - 10.0).abs() < 1e-6);
    assert!((chapters.intros["ep1"].end_sec - 55.0).abs() < 1e-6);

    let (detected, method) = detect_show_intros_server(
        &[
            ("ep1".to_string(), ep1_path, 1200.0),
            ("ep2".to_string(), ep2_path, 1200.0),
        ],
        false,
    );
    assert_eq!(method, "chapters");
    assert_eq!(detected.len(), 1);
    let ep1_span = detected.get("ep1").expect("ep1 chapter intro");
    assert!((ep1_span.start_sec - 10.0).abs() < 1e-6);
    assert!((ep1_span.end_sec - 55.0).abs() < 1e-6);
    assert_eq!(ep1_span.source, "chapters");
    assert!(!detected.contains_key("ep2"));
}

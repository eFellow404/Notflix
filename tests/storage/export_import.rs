use std::collections::HashMap;

use notflix::intro_detector::IntroSpan;
use notflix::storage::NotflixStore;
use tempfile::tempdir;

use crate::common::create_show_folder;

#[test]
fn watch_history_export_and_cross_os_import_roundtrip() {
    let tmp = tempdir().expect("tempdir");
    let base = tmp.path();

    // Source library on machine A
    let src_dir = base.join("machine_a").join("Cowboy Bebop");
    create_show_folder(
        &src_dir,
        &[
            "Season 1/S01E01.mp4",
            "Season 1/S01E02.mp4",
            "Season 1/S01E03.mp4",
        ],
    );

    let store_a = NotflixStore::new(Some(base.join("a.db"))).expect("create store A");
    let (show_a, ll_a) = store_a
        .add_show(src_dir.to_str().unwrap(), Some("Cowboy Bebop"))
        .expect("add show A");
    let eps_a = ll_a.to_vec();

    store_a
        .update_progress(
            &eps_a[0].id,
            Some(1400.0),
            Some(1440.0),
            Some(true),
            Some(false),
            false,
        )
        .expect("update ep1");
    store_a
        .set_episode_intro(&eps_a[0].id, Some(15.0), Some(105.0), 0.95, "chapters")
        .expect("set ep1 intro");

    let mut outros = HashMap::new();
    outros.insert(
        eps_a[0].id.clone(),
        IntroSpan {
            start_sec: 1320.0,
            end_sec: 1440.0,
            confidence: 0.96,
            source: "chapter".to_string(),
        },
    );
    store_a
        .save_show_outros(&show_a.id, &outros, false)
        .expect("save ep1 outro");

    store_a
        .update_progress(
            &eps_a[1].id,
            Some(412.25),
            Some(1450.0),
            Some(false),
            Some(true),
            false,
        )
        .expect("update ep2");

    // Export watch history and serialize/deserialize through JSON
    let exported = store_a.export_watch_history().expect("export history");
    assert_eq!(exported.version, 1);
    assert!(!exported.exported_at.is_empty());
    assert_eq!(exported.shows.len(), 1);
    assert_eq!(exported.shows[0].name, "Cowboy Bebop");
    assert_eq!(
        exported.shows[0]
            .current_episode_relative_path
            .as_deref()
            .map(|p| p.replace('\\', "/"))
            .as_deref(),
        Some("Season 1/S01E02.mp4")
    );
    assert!(exported.shows[0].last_watched_at.is_some());

    // Simulate cross-OS backup: rewrite folder_path and relative_path to Windows style,
    // plus add an unmatched show and an extra unmatched episode.
    let json_text = serde_json::to_string(&exported).expect("serialize export");
    let mut imported_payload: notflix::storage::WatchHistoryExport =
        serde_json::from_str(&json_text).expect("deserialize export");
    imported_payload.shows[0].folder_path = r"C:\Shows\Cowboy Bebop".to_string();
    imported_payload.shows[0].current_episode_relative_path =
        Some(r"Season 1\S01E02.mp4".to_string());
    for ep in &mut imported_payload.shows[0].episodes {
        ep.relative_path = ep.relative_path.replace('/', "\\");
    }
    imported_payload.shows[0]
        .episodes
        .push(notflix::storage::ExportEpisode {
            relative_path: r"Season 1\S01E99.mp4".to_string(),
            filename: "S01E99.mp4".to_string(),
            position_sec: 10.0,
            duration_sec: 100.0,
            watched: false,
            intro_start_sec: None,
            intro_end_sec: None,
            intro_source: String::new(),
            outro_start_sec: None,
            outro_source: String::new(),
        });
    imported_payload.shows.push(notflix::storage::ExportShow {
        name: "Nonexistent Show".to_string(),
        folder_path: r"D:\Missing\Show".to_string(),
        current_episode_relative_path: None,
        last_watched_at: None,
        episodes: vec![notflix::storage::ExportEpisode {
            relative_path: "S01E01.mp4".to_string(),
            filename: "S01E01.mp4".to_string(),
            position_sec: 5.0,
            duration_sec: 100.0,
            watched: false,
            intro_start_sec: None,
            intro_end_sec: None,
            intro_source: String::new(),
            outro_start_sec: None,
            outro_source: String::new(),
        }],
    });

    // Target library on machine B with completely different path
    let dst_dir = base.join("machine_b").join("anime_folder");
    create_show_folder(
        &dst_dir,
        &[
            "season 1/S01E01.mp4",
            "season 1/S01E02.mp4",
            "season 1/S01E03.mp4",
        ],
    );

    let store_b = NotflixStore::new(Some(base.join("b.db"))).expect("create store B");
    let (show_b, _) = store_b
        .add_show(dst_dir.to_str().unwrap(), Some("cowboy bebop"))
        .expect("add show B");

    let summary = store_b
        .import_watch_history(&imported_payload)
        .expect("import history");
    assert_eq!(summary.matched_shows, 1);
    assert_eq!(summary.unmatched_shows, 1);
    assert_eq!(summary.updated_episodes, 3);
    assert_eq!(summary.skipped_episodes, 2);

    let (reloaded_show, reloaded_ll) = store_b
        .get_show(&show_b.id)
        .expect("get show B")
        .expect("show B exists");
    assert!(reloaded_show.last_watched_at.is_some());
    assert_eq!(
        reloaded_ll.current().map(|n| n.filename.as_str()),
        Some("S01E02.mp4")
    );

    let reloaded_eps = reloaded_ll.to_vec();
    assert!(reloaded_eps[0].watched);
    assert!((reloaded_eps[0].position_sec - 1400.0).abs() < 1e-6);
    assert!((reloaded_eps[0].duration_sec - 1440.0).abs() < 1e-6);
    assert_eq!(reloaded_eps[0].intro_start_sec, Some(15.0));
    assert_eq!(reloaded_eps[0].intro_end_sec, Some(105.0));
    assert_eq!(reloaded_eps[0].intro_source, "chapters");
    assert_eq!(reloaded_eps[0].outro_start_sec, Some(1320.0));
    assert_eq!(reloaded_eps[0].outro_source, "chapter");

    assert!(!reloaded_eps[1].watched);
    assert!((reloaded_eps[1].position_sec - 412.25).abs() < 1e-6);
    assert!((reloaded_eps[1].duration_sec - 1450.0).abs() < 1e-6);
}

use std::collections::HashMap;
use std::fs;

use notflix::storage::NotflixStore;
use tempfile::tempdir;

use crate::common::create_show_folder;

#[test]
fn add_persist_progress_and_rescan_preserves_timeplace() {
    let tmp = tempdir().expect("tempdir");
    let base = tmp.path();
    let show_dir = base.join("Firefly");
    create_show_folder(
        &show_dir,
        &[
            "S01E02 - The Train Job.mp4",
            "S01E01 - Serenity.mp4",
            "S01E03 - Bushwhacked.mp4",
        ],
    );

    let db_path = base.join("notflix.db");
    let store = NotflixStore::new(Some(db_path.clone())).expect("create store");

    let (show, ll) = store
        .add_show(show_dir.to_str().unwrap(), None)
        .expect("add show");
    assert_eq!(show.name, "Firefly");
    assert!(ll.validate_invariants());
    let filenames: Vec<&str> = ll.iter().map(|n| n.filename.as_str()).collect();
    assert_eq!(
        filenames,
        vec![
            "S01E01 - Serenity.mp4",
            "S01E02 - The Train Job.mp4",
            "S01E03 - Bushwhacked.mp4",
        ]
    );

    // Save timeplace on episode 1, then advance to episode 2 and save timeplace
    let ep1 = ll.head().expect("head episode");
    let updated1 = store
        .update_progress(&ep1.id, Some(142.5), Some(2500.0), None, None, false)
        .expect("update ep1")
        .expect("ep1 exists");
    assert!((updated1.position_sec - 142.5).abs() < 1e-6);
    assert!(!updated1.watched);

    let (ep2, _) = store
        .advance_next(&show.id)
        .expect("advance_next")
        .expect("ep2 exists");
    assert_eq!(ep2.filename, "S01E02 - The Train Job.mp4");
    store
        .update_progress(&ep2.id, Some(615.0), Some(2600.0), None, None, false)
        .expect("update ep2")
        .expect("ep2 updated");

    // Reopen fresh NotflixStore instance from disk and verify full linked-list recovery
    let store2 = NotflixStore::new(Some(db_path)).expect("reopen store");
    let (_, ll2) = store2
        .get_show(&show.id)
        .expect("get_show")
        .expect("show exists");
    assert!(ll2.validate_invariants());
    let cur = ll2.current().expect("current episode");
    assert_eq!(cur.filename, "S01E02 - The Train Job.mp4");
    assert!((cur.position_sec - 615.0).abs() < 1e-6);
    let prev_node = ll2
        .prev_id_of(&cur.id)
        .and_then(|id| ll2.get(id))
        .expect("prev episode");
    assert!((prev_node.position_sec - 142.5).abs() < 1e-6);

    // Add a new episode file and delete episode 3, then rescan
    fs::write(show_dir.join("S01E04 - Shindig.mp4"), b"video").expect("write ep4");
    fs::remove_file(show_dir.join("S01E03 - Bushwhacked.mp4")).expect("remove ep3");

    let (_, ll3, diff) = store2
        .rescan_show(&show.id, false)
        .expect("rescan")
        .expect("show exists");
    assert!(ll3.validate_invariants());
    assert_eq!(diff.added, 1);
    assert_eq!(diff.removed, 1);
    let filenames3: Vec<&str> = ll3.iter().map(|n| n.filename.as_str()).collect();
    assert_eq!(
        filenames3,
        vec![
            "S01E01 - Serenity.mp4",
            "S01E02 - The Train Job.mp4",
            "S01E04 - Shindig.mp4",
        ]
    );
    // Current episode and saved timestamps must survive rescan
    let cur3 = ll3.current().expect("current after rescan");
    assert_eq!(cur3.filename, "S01E02 - The Train Job.mp4");
    assert!((cur3.position_sec - 615.0).abs() < 1e-6);
}

#[test]
fn manual_reorder_persists_and_reset_restores_smart_order() {
    let tmp = tempdir().expect("tempdir");
    let base = tmp.path();
    let show_dir = base.join("MiniShow");
    create_show_folder(
        &show_dir,
        &["Episode 1.mp4", "Episode 2.mp4", "Episode 3.mp4"],
    );

    let store = NotflixStore::new(Some(base.join("db.sqlite"))).expect("create store");
    let (show, ll) = store
        .add_show(show_dir.to_str().unwrap(), None)
        .expect("add show");
    let ep3_id = ll.tail().expect("tail episode").id.clone();

    let reordered = store
        .reorder_episode(&show.id, &ep3_id, 0)
        .expect("reorder")
        .expect("reordered list");
    assert!(reordered.validate_invariants());
    let names: Vec<&str> = reordered.iter().map(|n| n.filename.as_str()).collect();
    assert_eq!(
        names,
        vec!["Episode 3.mp4", "Episode 1.mp4", "Episode 2.mp4"]
    );

    // Normal rescan preserves manual order
    let (_, ll_kept, _) = store
        .rescan_show(&show.id, false)
        .expect("rescan keep")
        .expect("show exists");
    let kept_names: Vec<&str> = ll_kept.iter().map(|n| n.filename.as_str()).collect();
    assert_eq!(
        kept_names,
        vec!["Episode 3.mp4", "Episode 1.mp4", "Episode 2.mp4"]
    );

    // Reset order restores smart sort
    let (_, ll_reset, _) = store
        .rescan_show(&show.id, true)
        .expect("rescan reset")
        .expect("show exists");
    let reset_names: Vec<&str> = ll_reset.iter().map(|n| n.filename.as_str()).collect();
    assert_eq!(
        reset_names,
        vec!["Episode 1.mp4", "Episode 2.mp4", "Episode 3.mp4"]
    );
}

#[test]
fn list_shows_returns_accurate_stats_across_multiple_shows() {
    let tmp = tempdir().expect("tempdir");
    let base = tmp.path();

    let show_a_dir = base.join("ShowAlpha");
    create_show_folder(
        &show_a_dir,
        &[
            "S01E01 - Pilot.mp4",
            "S01E02 - Second.mp4",
            "S02E01 - Return.mp4",
            "Behind The Scenes Extra.mp4",
        ],
    );

    let show_b_dir = base.join("ShowBeta");
    create_show_folder(&show_b_dir, &["S01E01.mp4", "S01E02.mp4"]);

    let show_c_dir = base.join("ShowEmpty");
    create_show_folder(&show_c_dir, &[]);

    let store = NotflixStore::new(Some(base.join("multi.db"))).expect("create store");
    let (show_a, ll_a) = store
        .add_show(show_a_dir.to_str().unwrap(), None)
        .expect("add ShowAlpha");
    let (show_b, ll_b) = store
        .add_show(show_b_dir.to_str().unwrap(), None)
        .expect("add ShowBeta");
    let (show_c, _) = store
        .add_show(show_c_dir.to_str().unwrap(), None)
        .expect("add ShowEmpty");

    let eps_a = ll_a.to_vec();
    store
        .update_progress(
            &eps_a[0].id,
            Some(1190.0),
            Some(1200.0),
            Some(true),
            None,
            false,
        )
        .expect("update eps_a[0]");
    store
        .set_episode_intro(&eps_a[0].id, Some(10.0), Some(65.0), 1.0, "manual")
        .expect("set intro");
    store.advance_next(&show_a.id).expect("advance ShowAlpha");

    let eps_b = ll_b.to_vec();
    store
        .update_progress(&eps_b[0].id, Some(50.0), Some(1000.0), None, None, false)
        .expect("update eps_b[0]");

    let listed = store.list_shows().expect("list_shows");
    assert_eq!(listed.len(), 3);
    let by_id: HashMap<&str, _> = listed.iter().map(|s| (s.show.id.as_str(), s)).collect();

    let a = by_id[show_a.id.as_str()];
    assert_eq!(a.episode_count, 4);
    assert_eq!(a.main_episode_count, 3);
    assert_eq!(a.extra_count, 1);
    assert_eq!(a.season_count, 2);
    assert_eq!(a.watched_count, 1);
    assert_eq!(a.intros_detected_count, 1);
    assert_eq!(a.current_episode.as_ref().unwrap().id, eps_a[1].id);
    assert_eq!(a.next_episode.as_ref().unwrap().id, eps_a[2].id);

    let b = by_id[show_b.id.as_str()];
    assert_eq!(b.episode_count, 2);
    assert_eq!(b.main_episode_count, 2);
    assert_eq!(b.extra_count, 0);
    assert_eq!(b.season_count, 1);
    assert_eq!(b.watched_count, 0);
    assert_eq!(b.intros_detected_count, 0);
    assert_eq!(b.current_episode.as_ref().unwrap().id, eps_b[0].id);
    assert_eq!(b.next_episode.as_ref().unwrap().id, eps_b[1].id);

    let c = by_id[show_c.id.as_str()];
    assert_eq!(c.episode_count, 0);
    assert_eq!(c.main_episode_count, 0);
    assert_eq!(c.season_count, 0);
    assert!(c.current_episode.is_none());
    assert!(c.next_episode.is_none());
}

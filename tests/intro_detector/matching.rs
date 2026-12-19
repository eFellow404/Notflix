use std::collections::HashSet;

use notflix::intro_detector::{
    build_fingerprint, discover_intro_template_default, discover_outro_template,
    extract_audio_fingerprint_from_pcm, find_shared_intros_default, find_shared_outros,
    match_episodes_against_template, match_outros_against_template,
};

use crate::common::{make_episode_vectors, perturb_vec, rand_vec, Rng};
use crate::helpers::{synth_speech_like_pcm, synth_theme_song_pcm};

#[test]
fn detects_shared_intro_with_variable_cold_opens() {
    let mut rng = Rng::new(42);
    let step = 1.5;
    // 30-frame intro = 45 seconds
    let intro_template: Vec<Vec<f64>> = (0..30).map(|_| rand_vec(&mut rng, 36)).collect();

    // Different cold-open offsets across 4 episodes:
    // Ep1: 15s (frame 10), Ep2: 60s (frame 40), Ep3: 0s (frame 0), Ep4: 90s (frame 60)
    let offsets = [("ep1", 10usize), ("ep2", 40), ("ep3", 0), ("ep4", 60)];
    let fps: Vec<_> = offsets
        .iter()
        .map(|&(ep_id, off)| {
            let raw = make_episode_vectors(&mut rng, 160, 36, Some(&intro_template), off, 8.0);
            build_fingerprint(ep_id, step, &raw, None, 0.0, "visual", 8.0)
        })
        .collect();

    let detected = find_shared_intros_default(&fps);
    let actual_keys: HashSet<&str> = detected.keys().map(|s| s.as_str()).collect();
    let expected_keys: HashSet<&str> = offsets.iter().map(|&(k, _)| k).collect();
    assert_eq!(actual_keys, expected_keys);

    for &(ep_id, off) in &offsets {
        let span = &detected[ep_id];
        let expected_start = (off as f64) * step;
        let expected_end = ((off + 30) as f64) * step;
        assert!(
            (span.start_sec - expected_start).abs() <= 3.0,
            "{ep_id}: expected start ~{expected_start}, got {}",
            span.start_sec
        );
        assert!(
            (span.end_sec - expected_end).abs() <= 3.0,
            "{ep_id}: expected end ~{expected_end}, got {}",
            span.end_sec
        );
        assert!(span.confidence >= 0.80);
        assert_eq!(span.source, "visual");
    }
}

#[test]
fn pilot_without_intro_not_falsely_tagged() {
    let mut rng = Rng::new(123);
    let step = 1.5;
    let intro_template: Vec<Vec<f64>> = (0..28).map(|_| rand_vec(&mut rng, 36)).collect(); // 42s intro

    let pilot_raw = make_episode_vectors(&mut rng, 140, 36, None, 0, 8.0);
    let ep2_raw = make_episode_vectors(&mut rng, 140, 36, Some(&intro_template), 12, 8.0);
    let ep3_raw = make_episode_vectors(&mut rng, 140, 36, Some(&intro_template), 34, 8.0);
    let ep4_raw = make_episode_vectors(&mut rng, 140, 36, Some(&intro_template), 4, 8.0);

    let fps = vec![
        build_fingerprint("pilot", step, &pilot_raw, None, 0.0, "visual", 0.0),
        build_fingerprint("ep2", step, &ep2_raw, None, 0.0, "visual", 0.0),
        build_fingerprint("ep3", step, &ep3_raw, None, 0.0, "visual", 0.0),
        build_fingerprint("ep4", step, &ep4_raw, None, 0.0, "visual", 0.0),
    ];

    let detected = find_shared_intros_default(&fps);
    assert!(!detected.contains_key("pilot"));
    assert!(detected.contains_key("ep2"));
    assert!(detected.contains_key("ep3"));
    assert!(detected.contains_key("ep4"));
    assert!((detected["ep2"].start_sec - 12.0 * step).abs() <= 3.0);
    assert!((detected["ep3"].start_sec - 34.0 * step).abs() <= 3.0);
    assert!((detected["ep4"].start_sec - 4.0 * step).abs() <= 3.0);
}

#[test]
fn black_flat_frames_do_not_produce_false_match() {
    let mut rng = Rng::new(99);
    let step = 1.5;
    let black = vec![2.0; 36];

    let mut make_with_black_gap = || {
        let mut frames: Vec<Vec<f64>> = (0..120).map(|_| rand_vec(&mut rng, 36)).collect();
        for frame in frames.iter_mut().take(60).skip(20) {
            *frame = black.clone();
        }
        frames
    };

    let ep1_raw = make_with_black_gap();
    let ep2_raw = make_with_black_gap();
    let fps = vec![
        build_fingerprint("ep1", step, &ep1_raw, None, 0.0, "visual", 8.0),
        build_fingerprint("ep2", step, &ep2_raw, None, 0.0, "visual", 8.0),
    ];

    let detected = find_shared_intros_default(&fps);
    assert!(detected.is_empty());
}

#[test]
fn consensus_trims_pre_intro_shared_by_subset_of_episodes() {
    let mut rng = Rng::new(2026);
    let step = 1.0;
    let recap_prefix: Vec<Vec<f64>> = (0..15).map(|_| rand_vec(&mut rng, 72)).collect();
    let true_intro: Vec<Vec<f64>> = (0..35).map(|_| rand_vec(&mut rng, 72)).collect();

    // Ep1 & Ep2 share a 15s recap directly before the 35s intro; Ep3 & Ep4 only have the 35s intro
    let mut ep1_raw = make_episode_vectors(&mut rng, 150, 72, Some(&true_intro), 30, 6.0);
    let mut ep2_raw = make_episode_vectors(&mut rng, 150, 72, Some(&true_intro), 50, 6.0);
    for (idx, v) in recap_prefix.iter().enumerate() {
        ep1_raw[15 + idx] = perturb_vec(&mut rng, v, 6.0);
        ep2_raw[35 + idx] = perturb_vec(&mut rng, v, 6.0);
    }
    let ep3_raw = make_episode_vectors(&mut rng, 150, 72, Some(&true_intro), 20, 6.0);
    let ep4_raw = make_episode_vectors(&mut rng, 150, 72, Some(&true_intro), 60, 6.0);

    let fps = vec![
        build_fingerprint("ep1", step, &ep1_raw, None, 0.0, "visual", 8.0),
        build_fingerprint("ep2", step, &ep2_raw, None, 0.0, "visual", 8.0),
        build_fingerprint("ep3", step, &ep3_raw, None, 0.0, "visual", 8.0),
        build_fingerprint("ep4", step, &ep4_raw, None, 0.0, "visual", 8.0),
    ];

    let detected = find_shared_intros_default(&fps);
    for (id, expected_start) in [("ep1", 30.0), ("ep2", 50.0), ("ep3", 20.0), ("ep4", 60.0)] {
        let span = &detected[id];
        assert!(
            (span.start_sec - expected_start).abs() <= 2.0,
            "{id}: expected intro start ~{expected_start}s (after recap), got {:.2}s",
            span.start_sec
        );
    }
}

#[test]
fn stray_pre_intro_frames_and_fade_do_not_shift_start_early() {
    let mut rng = Rng::new(31415);
    let step = 1.0;
    let true_intro: Vec<Vec<f64>> = (0..35).map(|_| rand_vec(&mut rng, 72)).collect();
    let stray: Vec<Vec<f64>> = (0..2).map(|_| rand_vec(&mut rng, 72)).collect();
    let black = vec![2.0; 72];

    let mut ep1_raw = make_episode_vectors(&mut rng, 140, 72, Some(&true_intro), 40, 5.0);
    let mut ep2_raw = make_episode_vectors(&mut rng, 140, 72, Some(&true_intro), 60, 5.0);

    // Put 2 stray matching frames + 4 black fade frames directly before the true intro
    ep1_raw[34..36].clone_from_slice(&stray);
    ep2_raw[54..56].clone_from_slice(&stray);
    for k in 0..4 {
        ep1_raw[36 + k] = black.clone();
        ep2_raw[56 + k] = black.clone();
    }

    let fps = vec![
        build_fingerprint("ep1", step, &ep1_raw, None, 0.0, "visual", 8.0),
        build_fingerprint("ep2", step, &ep2_raw, None, 0.0, "visual", 8.0),
    ];

    let detected = find_shared_intros_default(&fps);
    assert!(
        (detected["ep1"].start_sec - 40.0).abs() <= 2.0,
        "ep1 start bled early: {:.2}s",
        detected["ep1"].start_sec
    );
    assert!(
        (detected["ep2"].start_sec - 60.0).abs() <= 2.0,
        "ep2 start bled early: {:.2}s",
        detected["ep2"].start_sec
    );
}

#[test]
fn opening_logo_and_intro_never_bridge_real_content_gap() {
    let mut rng = Rng::new(9001);
    let step = 1.0;

    // Every episode begins with an identical 14s studio/network bumper at 0..14s,
    // followed by real unique cold-open content (16s), then the real 45s intro at 30..75s!
    // Even on diagonal d = 0 (where both bumper and intro align identically across episodes)
    // and with a couple of accidental matching frames + fades inside the cold open,
    // the detector must NEVER connect 0..14s and 30..75s across the real content.
    let opening_bumper: Vec<Vec<f64>> = (0..14).map(|_| rand_vec(&mut rng, 72)).collect();
    let true_intro: Vec<Vec<f64>> = (0..45).map(|_| rand_vec(&mut rng, 72)).collect();
    let lucky_frame = rand_vec(&mut rng, 72);
    let black = vec![2.0; 72];

    let mut fps = Vec::new();
    for (id, intro_start) in [("ep1", 30), ("ep2", 30), ("ep3", 30), ("ep4", 42)] {
        let mut frames =
            make_episode_vectors(&mut rng, 140, 72, Some(&true_intro), intro_start, 5.0);
        for (k, v) in opening_bumper.iter().enumerate() {
            frames[k] = perturb_vec(&mut rng, v, 5.0);
        }
        // Inject a fade and an isolated lucky matching frame inside the real cold open
        frames[14] = black.clone();
        frames[19] = perturb_vec(&mut rng, &lucky_frame, 4.0);
        frames[29] = black.clone();
        fps.push(build_fingerprint(
            id, step, &frames, None, 0.0, "visual", 8.0,
        ));
    }

    let detected = find_shared_intros_default(&fps);
    assert_eq!(detected.len(), 4);
    for (id, expected_start) in [("ep1", 30.0), ("ep2", 30.0), ("ep3", 30.0), ("ep4", 42.0)] {
        let span = &detected[id];
        assert!(
            (span.start_sec - expected_start).abs() <= 2.0,
            "{id}: bridged opening bumper across real content! got {:.2}s..{:.2}s (expected ~{expected_start}s..{}s)",
            span.start_sec,
            span.end_sec,
            expected_start + 45.0,
        );
        assert!(
            (span.end_sec - (expected_start + 45.0)).abs() <= 2.0,
            "{id}: end off target: got {:.2}s (expected ~{}s)",
            span.end_sec,
            expected_start + 45.0,
        );
    }
}

#[test]
fn find_shared_outros_converts_tail_offsets_and_guards_first_half() {
    let mut rng = Rng::new(8888);
    let step = 1.0;
    // 40s shared ending theme placed inside a 180s tail window
    let outro_template: Vec<Vec<f64>> = (0..40).map(|_| rand_vec(&mut rng, 48)).collect();

    // Ep1: duration 1300s, tail window covers [1120..1300], outro at tail offset 100..140 -> abs 1220..1260
    // Ep2: duration 1400s, tail window covers [1220..1400], outro at tail offset 120..160 -> abs 1340..1380
    // Ep3: duration 1250s, tail window covers [1070..1250], outro at tail offset 90..130  -> abs 1160..1200
    let cases = [
        ("ep1", 1300.0_f64, 100usize),
        ("ep2", 1400.0_f64, 120usize),
        ("ep3", 1250.0_f64, 90usize),
    ];
    let fps: Vec<_> = cases
        .iter()
        .map(|&(id, dur, tail_off)| {
            let raw = make_episode_vectors(&mut rng, 180, 48, Some(&outro_template), tail_off, 6.0);
            build_fingerprint(id, step, &raw, None, dur, "audio", 8.0)
        })
        .collect();

    let detected = find_shared_outros(&fps);
    assert_eq!(detected.len(), 3);
    for &(id, dur, tail_off) in &cases {
        let span = &detected[id];
        let window_start = dur - 180.0;
        let expected_start = window_start + (tail_off as f64) * step;
        let expected_end = expected_start + 40.0 * step;
        assert!(
            (span.start_sec - expected_start).abs() <= 2.0,
            "{id}: expected outro start ~{expected_start}, got {}",
            span.start_sec
        );
        assert!(
            (span.end_sec - expected_end).abs() <= 2.0,
            "{id}: expected outro end ~{expected_end}, got {}",
            span.end_sec
        );
        assert_eq!(span.source, "audio");
    }

    // Safety guard: if a shared sequence falls in the first 55% of a short episode
    // (duration 200s, tail window 180s -> window_start 20s, match at tail offset 10s -> abs 30s < 110s),
    // find_shared_outros must reject it.
    let short_fps: Vec<_> = ["short1", "short2"]
        .iter()
        .map(|&id| {
            let raw = make_episode_vectors(&mut rng, 180, 48, Some(&outro_template), 10, 5.0);
            build_fingerprint(id, step, &raw, None, 200.0, "audio", 8.0)
        })
        .collect();
    let short_detected = find_shared_outros(&short_fps);
    assert!(
        short_detected.is_empty(),
        "expected first-half match to be rejected, got {short_detected:?}"
    );
}

#[test]
fn correlated_color_cast_background_does_not_bleed_before_or_after_intro() {
    let mut rng = Rng::new(202601);
    let step = 1.0;
    let dim = 84usize;
    let total_frames = 340usize;
    let intro_len = 40usize;

    // Shared warm-indoor color-cast baseline added to ALL non-intro frames across every episode
    // so unrelated pre-intro and post-intro scenes have ~0.64 raw cosine similarity.
    let warm_bias: Vec<f64> = (0..dim).map(|_| rng.uniform(-70.0, 70.0)).collect();
    let intro_template: Vec<Vec<f64>> = (0..intro_len).map(|_| rand_vec(&mut rng, dim)).collect();

    let offsets = [("ep1", 20usize), ("ep2", 95), ("ep3", 185), ("ep4", 260)];
    let fps: Vec<_> = offsets
        .iter()
        .map(|&(ep_id, off)| {
            let mut frames: Vec<Vec<f64>> = (0..total_frames)
                .map(|_| {
                    warm_bias
                        .iter()
                        .map(|&b| {
                            (127.5 + 0.80 * b + 0.60 * rng.uniform(-70.0, 70.0)).clamp(0.0, 255.0)
                        })
                        .collect()
                })
                .collect();
            for (idx, base) in intro_template.iter().enumerate() {
                frames[off + idx] = perturb_vec(&mut rng, base, 5.0);
            }
            build_fingerprint(ep_id, step, &frames, None, 1320.0, "visual", 8.0)
        })
        .collect();

    // Verify our synthetic background genuinely exhibits strong (~0.55-0.75) raw cosine similarity
    let mean_bg_sim: f64 = fps[0].vectors[..20]
        .iter()
        .zip(&fps[1].vectors[..20])
        .map(|(a, b)| a.iter().zip(b).map(|(x, y)| x * y).sum::<f64>())
        .sum::<f64>()
        / 20.0;
    assert!(
        (0.50..=0.80).contains(&mean_bg_sim),
        "expected strong background correlation (~0.55-0.75), got {mean_bg_sim:.3}"
    );

    let detected = find_shared_intros_default(&fps);
    assert_eq!(detected.len(), 4);
    for &(ep_id, off) in &offsets {
        let span = &detected[ep_id];
        let expected_start = (off as f64) * step;
        let expected_end = ((off + intro_len) as f64) * step;
        assert!(
            (span.start_sec - expected_start).abs() <= 2.0,
            "{ep_id}: pre-intro bleed under correlated background! got start {:.2}s (expected ~{expected_start}s)",
            span.start_sec
        );
        assert!(
            (span.end_sec - expected_end).abs() <= 2.0,
            "{ep_id}: post-intro bleed under correlated background! got end {:.2}s (expected ~{expected_end}s)",
            span.end_sec
        );
    }
}

#[test]
fn post_intro_fade_and_coincidental_frames_do_not_bleed_end_late() {
    let mut rng = Rng::new(202602);
    let step = 1.0;
    let dim = 84usize;
    let total_frames = 180usize;
    let intro_len = 35usize;

    let true_intro: Vec<Vec<f64>> = (0..intro_len).map(|_| rand_vec(&mut rng, dim)).collect();
    let pre_coincidental: Vec<Vec<f64>> = (0..2).map(|_| rand_vec(&mut rng, dim)).collect();
    let post_coincidental: Vec<Vec<f64>> = (0..2).map(|_| rand_vec(&mut rng, dim)).collect();
    let black = vec![2.0; dim];

    let offsets = [("ep1", 25usize), ("ep2", 55), ("ep3", 85), ("ep4", 115)];
    let fps: Vec<_> = offsets
        .iter()
        .map(|&(ep_id, off)| {
            // Exact 35s intro surrounded by random background frames
            let mut frames =
                make_episode_vectors(&mut rng, total_frames, dim, Some(&true_intro), off, 5.0);
            // 2 coincidental matching frames + 3 black/flat fade frames directly before the intro
            for (k, v) in pre_coincidental.iter().enumerate() {
                frames[off - 5 + k] = perturb_vec(&mut rng, v, 4.0);
            }
            for frame in frames.iter_mut().take(off).skip(off - 3) {
                *frame = black.clone();
            }
            // 3 black/flat fade frames + 2 coincidental matching frames directly after the intro
            for frame in frames
                .iter_mut()
                .take(off + intro_len + 3)
                .skip(off + intro_len)
            {
                *frame = black.clone();
            }
            for (k, v) in post_coincidental.iter().enumerate() {
                frames[off + intro_len + 3 + k] = perturb_vec(&mut rng, v, 4.0);
            }
            build_fingerprint(ep_id, step, &frames, None, 1320.0, "visual", 8.0)
        })
        .collect();

    let detected = find_shared_intros_default(&fps);
    assert_eq!(detected.len(), 4);
    for &(ep_id, off) in &offsets {
        let span = &detected[ep_id];
        let expected_start = (off as f64) * step;
        let expected_end = ((off + intro_len) as f64) * step;
        assert!(
            (span.start_sec - expected_start).abs() <= 2.0,
            "{ep_id}: intro start bled early! got {:.2}s (expected ~{expected_start}s)",
            span.start_sec
        );
        assert!(
            (span.end_sec - expected_end).abs() <= 2.0,
            "{ep_id}: intro end bled late! got {:.2}s (expected ~{expected_end}s)",
            span.end_sec
        );
    }
}

#[test]
fn discover_template_on_reference_episodes_and_extrapolate_to_many_windowed_episodes() {
    let mut rng = Rng::new(202603);
    let step = 1.0;
    let dim = 84usize;
    let intro_len = 42usize;
    let true_intro: Vec<Vec<f64>> = (0..intro_len).map(|_| rand_vec(&mut rng, dim)).collect();

    let make_frames = |rng: &mut Rng, len: usize, intro_at: Option<usize>| -> Vec<Vec<f64>> {
        make_episode_vectors(
            rng,
            len,
            dim,
            intro_at.map(|_| true_intro.as_slice()),
            intro_at.unwrap_or(0),
            5.0,
        )
    };

    // 4 reference episodes (full 360s scans) with a 42s intro at varying timestamps
    let ref_offsets = [
        ("ref1", 10usize),
        ("ref2", 75),
        ("ref3", 160),
        ("ref4", 240),
    ];
    let ref_fps: Vec<_> = ref_offsets
        .iter()
        .map(|&(id, off)| {
            let raw = make_frames(&mut rng, 360, Some(off));
            build_fingerprint(id, step, &raw, None, 1320.0, "visual", 8.0)
        })
        .collect();

    let template =
        discover_intro_template_default(&ref_fps).expect("should discover intro template");
    let template_dur = (template.vectors.len() as f64) * template.step_sec;
    assert!(
        (template_dur - (intro_len as f64)).abs() <= 2.5,
        "expected template duration ~{intro_len}s, got {template_dur:.2}s"
    );
    assert_eq!(template.flat_flags.len(), template.vectors.len());
    assert_eq!(template.weights.len(), template.vectors.len());

    // 10 MORE episodes: 4 full scans, 4 windowed scans using `.with_offset(...)`,
    // 1 late-intro episode at 310s, and 1 pilot with NO intro.
    let mut target_fps = Vec::new();
    let mut expected_intros: Vec<(&str, f64)> = Vec::new();

    for &(id, off) in &[("ep5", 0usize), ("ep6", 50), ("ep7", 135), ("ep8", 220)] {
        let raw = make_frames(&mut rng, 360, Some(off));
        target_fps.push(build_fingerprint(
            id, step, &raw, None, 1320.0, "visual", 8.0,
        ));
        expected_intros.push((id, (off as f64) * step));
    }

    for &(id, true_start) in &[
        ("ep9", 30usize),
        ("ep10", 115),
        ("ep11", 190),
        ("ep12", 275),
    ] {
        let window_start = true_start - 10;
        let window_len = intro_len + 20;
        let raw = make_frames(&mut rng, window_len, Some(10));
        let fp = build_fingerprint(id, step, &raw, None, 1320.0, "visual", 8.0)
            .with_offset((window_start as f64) * step);
        target_fps.push(fp);
        expected_intros.push((id, (true_start as f64) * step));
    }

    // Episode whose intro is at 310s (past 300s)
    let late_raw = make_frames(&mut rng, 400, Some(310));
    target_fps.push(build_fingerprint(
        "ep13", step, &late_raw, None, 1320.0, "visual", 8.0,
    ));
    expected_intros.push(("ep13", 310.0));

    // Pilot with NO intro
    let pilot_raw = make_frames(&mut rng, 360, None);
    target_fps.push(build_fingerprint(
        "pilot", step, &pilot_raw, None, 1320.0, "visual", 8.0,
    ));

    let matched = match_episodes_against_template(&target_fps, &template);
    assert!(
        !matched.contains_key("pilot"),
        "pilot without intro should not be matched, got {:?}",
        matched.get("pilot")
    );
    assert_eq!(matched.len(), 9);

    for (id, expected_start) in expected_intros {
        let span = matched
            .get(id)
            .unwrap_or_else(|| panic!("expected template match for {id}"));
        let expected_end = expected_start + (intro_len as f64) * step;
        assert!(
            (span.start_sec - expected_start).abs() <= 2.0,
            "{id}: expected start ~{expected_start}s, got {:.2}s",
            span.start_sec
        );
        assert!(
            (span.end_sec - expected_end).abs() <= 2.0,
            "{id}: expected end ~{expected_end}s, got {:.2}s",
            span.end_sec
        );
    }
}

#[test]
fn subsecond_phase_shift_aligns_cleanly_without_boundary_bleed() {
    let sample_rate = 4000usize;
    let total_sec = 160usize;
    let theme_sec = 36usize;
    let mut rng = Rng::new(202604);

    let theme = synth_theme_song_pcm(theme_sec, sample_rate);
    let cases = [("ep1", 25.0_f64), ("ep2", 55.45), ("ep3", 88.5)];

    let fps: Vec<_> = cases
        .iter()
        .map(|&(id, start_sec)| {
            let mut pcm = synth_speech_like_pcm(&mut rng, total_sec, sample_rate);
            let start_sample = (start_sec * (sample_rate as f64)).round() as usize;
            pcm[start_sample..start_sample + theme.len()].copy_from_slice(&theme);
            extract_audio_fingerprint_from_pcm(&pcm, id, 1.0).expect(id)
        })
        .collect();

    let detected = find_shared_intros_default(&fps);
    assert_eq!(detected.len(), 3);
    for &(id, expected_start) in &cases {
        let span = &detected[id];
        let expected_end = expected_start + (theme_sec as f64);
        assert!(
            (span.start_sec - expected_start).abs() <= 2.5,
            "{id}: subsecond phase shift start off target: got {:.2}s (expected ~{expected_start:.2}s)",
            span.start_sec
        );
        assert!(
            (span.end_sec - expected_end).abs() <= 2.5,
            "{id}: subsecond phase shift end off target: got {:.2}s (expected ~{expected_end:.2}s)",
            span.end_sec
        );
    }
}

#[test]
fn discover_outro_template_and_extrapolate_to_remaining_episodes() {
    let mut rng = Rng::new(7777);
    let step = 1.0;
    let outro_template: Vec<Vec<f64>> = (0..36).map(|_| rand_vec(&mut rng, 48)).collect();

    let ref_cases = [
        ("ep1", 1300.0_f64, 95usize),
        ("ep2", 1350.0_f64, 110usize),
        ("ep3", 1280.0_f64, 88usize),
    ];
    let ref_fps: Vec<_> = ref_cases
        .iter()
        .map(|&(id, dur, tail_off)| {
            let raw = make_episode_vectors(&mut rng, 180, 48, Some(&outro_template), tail_off, 6.0);
            build_fingerprint(id, step, &raw, None, dur, "audio", 8.0)
        })
        .collect();

    let tmpl = discover_outro_template(&ref_fps).expect("should discover outro template");

    let rem_cases = [("ep4", 1420.0_f64, 102usize), ("ep5", 1260.0_f64, 120usize)];
    let rem_fps: Vec<_> = rem_cases
        .iter()
        .map(|&(id, dur, tail_off)| {
            let raw = make_episode_vectors(&mut rng, 180, 48, Some(&outro_template), tail_off, 6.0);
            build_fingerprint(id, step, &raw, None, dur, "audio", 8.0)
        })
        .collect();

    let mut all_fps = ref_fps;
    all_fps.extend(rem_fps);
    let detected = match_outros_against_template(&all_fps, &tmpl);
    assert_eq!(detected.len(), 5);
    for &(id, dur, tail_off) in ref_cases.iter().chain(rem_cases.iter()) {
        let span = &detected[id];
        let expected_start = (dur - 180.0) + (tail_off as f64) * step;
        let expected_end = expected_start + 36.0 * step;
        assert!((span.start_sec - expected_start).abs() <= 2.0);
        assert!((span.end_sec - expected_end).abs() <= 2.0);
    }

    // Unrelated tail fingerprints return None
    let unrelated: Vec<_> = ["u1", "u2", "u3"]
        .iter()
        .map(|&id| {
            let raw = make_episode_vectors(&mut rng, 180, 48, None, 0, 5.0);
            build_fingerprint(id, step, &raw, None, 1300.0, "audio", 8.0)
        })
        .collect();
    assert!(discover_outro_template(&unrelated).is_none());
}

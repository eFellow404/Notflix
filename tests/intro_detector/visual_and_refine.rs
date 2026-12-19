use std::fs;

use notflix::intro_detector::{
    extract_visual_fingerprint_from_rgb24, find_shared_intros_default, guard_span_with_subtitles,
    parse_vtt_cues, refine_span_with_episode_subtitles, snap_span_to_silence, IntroSpan,
    VISUAL_FRAME_BYTES,
};

use crate::common::Rng;
use crate::helpers::append_rgb24_clip;

#[test]
fn visual_rgb24_fingerprinting_extracts_72_dims_flags_black_and_matches_shared_intro() {
    let mut rng = Rng::new(5150);
    let step = 1.0;

    // Shared 28-second visual intro sequence
    let mut intro_rgb = Vec::with_capacity(28 * VISUAL_FRAME_BYTES);
    append_rgb24_clip(&mut intro_rgb, &mut rng, 28);

    let make_episode_rgb = |rng: &mut Rng, intro_at: usize, total: usize| -> Vec<u8> {
        let mut buf = Vec::with_capacity(total * VISUAL_FRAME_BYTES);
        append_rgb24_clip(&mut buf, rng, intro_at.saturating_sub(2));
        // Insert 2 flat black frames right before the intro
        buf.extend(std::iter::repeat_n(0u8, 2 * VISUAL_FRAME_BYTES));
        buf.extend_from_slice(&intro_rgb);
        append_rgb24_clip(&mut buf, rng, total - intro_at - 28);
        buf
    };

    let ep1_rgb = make_episode_rgb(&mut rng, 12, 100);
    let ep2_rgb = make_episode_rgb(&mut rng, 34, 100);
    let ep3_rgb = make_episode_rgb(&mut rng, 50, 100);

    let fp1 = extract_visual_fingerprint_from_rgb24(&ep1_rgb, "ep1", step, 600.0, 0.0)
        .expect("visual fp1");
    let fp2 = extract_visual_fingerprint_from_rgb24(&ep2_rgb, "ep2", step, 600.0, 0.0)
        .expect("visual fp2");
    let fp3 = extract_visual_fingerprint_from_rgb24(&ep3_rgb, "ep3", step, 600.0, 0.0)
        .expect("visual fp3");

    assert_eq!(fp1.vectors.len(), 100);
    assert_eq!(fp1.vectors[0].len(), 72);
    assert_eq!(fp1.source, "visual");
    assert!(fp1.flat_flags[10]);
    assert!(fp1.flat_flags[11]);
    assert!(!fp1.flat_flags[12]);

    let detected = find_shared_intros_default(&[fp1, fp2, fp3]);
    assert_eq!(detected.len(), 3);
    for (id, expected_start) in [("ep1", 12.0), ("ep2", 34.0), ("ep3", 50.0)] {
        let span = &detected[id];
        assert!(
            (span.start_sec - expected_start).abs() <= 1.5,
            "{id}: expected visual start ~{expected_start}s, got {:.2}s",
            span.start_sec
        );
        assert!(
            (span.end_sec - (expected_start + 28.0)).abs() <= 1.5,
            "{id}: expected visual end ~{}s, got {:.2}s",
            expected_start + 28.0,
            span.end_sec
        );
    }
}

#[test]
fn silence_snapping_aligns_boundaries_and_preserves_minimum_duration() {
    let mut rms = vec![2800.0_f64; 800]; // 80s at 0.1s resolution
                                         // Silence dip [20.0s, 20.4s) right before theme rise at 20.4s
    for s in &mut rms[200..204] {
        *s = 30.0;
    }
    // Theme active region [20.4s, 52.0s)
    for s in &mut rms[204..520] {
        *s = 5000.0;
    }
    // Silence dip [52.0s, 52.4s) right after theme ends
    for s in &mut rms[520..524] {
        *s = 25.0;
    }

    let raw = IntroSpan {
        start_sec: 19.6,
        end_sec: 52.8,
        confidence: 0.90,
        source: "audio".to_string(),
    };
    let snapped = snap_span_to_silence(&raw, &rms, 0.1);
    assert!(
        (snapped.start_sec - 20.4).abs() < 1e-6,
        "expected snapped start 20.4, got {}",
        snapped.start_sec
    );
    assert!(
        (snapped.end_sec - 52.0).abs() < 1e-6,
        "expected snapped end 52.0, got {}",
        snapped.end_sec
    );

    // Low-energy envelope returns unmodified span
    let quiet = vec![5.0_f64; 800];
    assert_eq!(snap_span_to_silence(&raw, &quiet, 0.1), raw);
}

#[test]
fn subtitle_guard_ignores_music_cues_and_protects_dialogue() {
    let vtt = "\
WEBVTT

00:00:18.500 --> 00:00:20.600
Wait, did you hear that?

00:00:22.000 --> 00:00:35.000
♪ Opening theme song lyrics ♪

00:00:40.000 --> 00:00:48.000
[Music playing]

00:00:49.000 --> 00:00:52.000
Let's get back inside.
";

    let cues = parse_vtt_cues(vtt);
    assert_eq!(cues.len(), 4);
    assert!(!cues[0].is_music);
    assert!(cues[1].is_music);
    assert!(cues[2].is_music);
    assert!(!cues[3].is_music);

    let raw = IntroSpan {
        start_sec: 20.0,
        end_sec: 50.0,
        confidence: 0.91,
        source: "audio".to_string(),
    };
    let guarded = guard_span_with_subtitles(&raw, &cues);
    assert!(
        (guarded.start_sec - 20.7).abs() < 1e-6,
        "expected start nudged past dialogue to 20.7, got {}",
        guarded.start_sec
    );
    assert!(
        (guarded.end_sec - 48.85).abs() < 1e-6,
        "expected end clamped before dialogue to 48.85, got {}",
        guarded.end_sec
    );

    // End-to-end sidecar SRT discovery + refinement
    let tmp = tempfile::tempdir().expect("tempdir");
    let video_path = tmp.path().join("Show.S01E01.mkv");
    fs::write(&video_path, b"dummy").expect("write video");
    let srt_path = tmp.path().join("Show.S01E01.en.srt");
    fs::write(
        &srt_path,
        "1\n00:00:19,000 --> 00:00:20,900\nPreviously...\n\n2\n00:00:48,800 --> 00:00:51,500\nWe're here.\n",
    )
    .expect("write srt");

    let refined = refine_span_with_episode_subtitles(&raw, &video_path);
    assert!((refined.start_sec - 21.0).abs() < 1e-6);
    assert!((refined.end_sec - 48.65).abs() < 1e-6);
}

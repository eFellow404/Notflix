use notflix::intro_detector::{
    extract_audio_analysis_from_pcm, extract_audio_fingerprint_from_pcm,
    find_shared_intros_default, DEFAULT_AUDIO_STEP_SEC, HIGH_RES_AUDIO_SAMPLE_RATE,
};

use crate::common::Rng;
use crate::helpers::{synth_speech_like_pcm, synth_theme_song_pcm};

#[test]
fn audio_fingerprint_does_not_match_unrelated_cold_open_before_intro() {
    let sample_rate = 4000usize;
    let mut rng = Rng::new(777);

    let mut ep1_pcm = synth_speech_like_pcm(&mut rng, 150, sample_rate);
    let mut ep2_pcm = synth_speech_like_pcm(&mut rng, 150, sample_rate);
    let theme = synth_theme_song_pcm(36, sample_rate);

    // Ep 1: 25s cold open -> 36s theme (25..61)
    ep1_pcm[25 * sample_rate..61 * sample_rate].copy_from_slice(&theme);
    // Ep 2: 55s cold open -> 36s theme (55..91)
    ep2_pcm[55 * sample_rate..91 * sample_rate].copy_from_slice(&theme);

    let fp1 = extract_audio_fingerprint_from_pcm(&ep1_pcm, "ep1", 1.0).expect("fp1");
    let fp2 = extract_audio_fingerprint_from_pcm(&ep2_pcm, "ep2", 1.0).expect("fp2");

    let detected = find_shared_intros_default(&[fp1, fp2]);
    assert_eq!(detected.len(), 2);

    let s1 = &detected["ep1"];
    let s2 = &detected["ep2"];
    assert!(
        (s1.start_sec - 25.0).abs() <= 2.0,
        "ep1 intro started too early/late: got {:.2}s (expected ~25.0s)",
        s1.start_sec
    );
    assert!(
        (s1.end_sec - 61.0).abs() <= 2.0,
        "ep1 intro ended off target: got {:.2}s (expected ~61.0s)",
        s1.end_sec
    );
    assert!(
        (s2.start_sec - 55.0).abs() <= 2.0,
        "ep2 intro started too early/late: got {:.2}s (expected ~55.0s)",
        s2.start_sec
    );
    assert!(
        (s2.end_sec - 91.0).abs() <= 2.0,
        "ep2 intro ended off target: got {:.2}s (expected ~91.0s)",
        s2.end_sec
    );
}

#[test]
fn opening_fanfare_and_audio_theme_never_bridge_cold_open() {
    let sample_rate = 4000usize;
    let mut rng = Rng::new(4242);

    // 10s shared studio fanfare at 0..10s, 14s unique dialogue cold open at 10..24s,
    // then 38s shared theme song at 24..62s on the exact same diagonal (d = 0).
    let fanfare = synth_theme_song_pcm(10, sample_rate);
    let theme = synth_theme_song_pcm(38, sample_rate);

    let mut ep1_pcm = synth_speech_like_pcm(&mut rng, 130, sample_rate);
    let mut ep2_pcm = synth_speech_like_pcm(&mut rng, 130, sample_rate);
    ep1_pcm[0..10 * sample_rate].copy_from_slice(&fanfare);
    ep2_pcm[0..10 * sample_rate].copy_from_slice(&fanfare);
    ep1_pcm[24 * sample_rate..62 * sample_rate].copy_from_slice(&theme);
    ep2_pcm[24 * sample_rate..62 * sample_rate].copy_from_slice(&theme);

    let fp1 = extract_audio_fingerprint_from_pcm(&ep1_pcm, "ep1", 1.0).expect("fp1");
    let fp2 = extract_audio_fingerprint_from_pcm(&ep2_pcm, "ep2", 1.0).expect("fp2");

    let detected = find_shared_intros_default(&[fp1, fp2]);
    assert_eq!(detected.len(), 2);
    for id in ["ep1", "ep2"] {
        let span = &detected[id];
        assert!(
            (span.start_sec - 24.0).abs() <= 2.0,
            "{id}: audio bridged opening fanfare across cold open! got {:.2}s..{:.2}s (expected ~24..62s)",
            span.start_sec,
            span.end_sec
        );
        assert!(
            (span.end_sec - 62.0).abs() <= 2.0,
            "{id}: audio end off target: got {:.2}s (expected ~62s)",
            span.end_sec
        );
    }
}

#[test]
fn high_res_audio_analysis_emits_spectral_plus_chroma_and_rms_envelope() {
    let sr = HIGH_RES_AUDIO_SAMPLE_RATE;
    assert_eq!(sr, 8000);
    let step = DEFAULT_AUDIO_STEP_SEC;
    let mut rng = Rng::new(8080);

    let mut ep1_pcm = synth_speech_like_pcm(&mut rng, 130, sr);
    let mut ep2_pcm = synth_speech_like_pcm(&mut rng, 130, sr);
    let mut ep3_pcm = synth_speech_like_pcm(&mut rng, 130, sr);
    let theme = synth_theme_song_pcm(32, sr);

    ep1_pcm[18 * sr..50 * sr].copy_from_slice(&theme);
    ep2_pcm[42 * sr..74 * sr].copy_from_slice(&theme);
    ep3_pcm[65 * sr..97 * sr].copy_from_slice(&theme);

    let a1 = extract_audio_analysis_from_pcm(&ep1_pcm, sr, "ep1", step).expect("a1");
    let a2 = extract_audio_analysis_from_pcm(&ep2_pcm, sr, "ep2", step).expect("a2");
    let a3 = extract_audio_analysis_from_pcm(&ep3_pcm, sr, "ep3", step).expect("a3");

    assert_eq!(a1.fingerprint.vectors[0].len(), 36);
    assert!((a1.rms_step_sec - 0.1).abs() < 1e-9);
    assert_eq!(a1.rms_envelope.len(), 130 * 10);

    // 4 kHz compatibility helper continues to emit 24-dim vectors
    let compat_4k = extract_audio_fingerprint_from_pcm(&ep1_pcm[..4000 * 60], "compat", 1.0)
        .expect("compat 4k");
    assert_eq!(compat_4k.vectors[0].len(), 24);

    let detected = find_shared_intros_default(&[a1.fingerprint, a2.fingerprint, a3.fingerprint]);
    assert_eq!(detected.len(), 3);
    for (id, expected_start) in [("ep1", 18.0), ("ep2", 42.0), ("ep3", 65.0)] {
        let span = &detected[id];
        assert!(
            (span.start_sec - expected_start).abs() <= 1.5,
            "{id}: expected start ~{expected_start}s, got {:.2}s",
            span.start_sec
        );
        assert!(
            (span.end_sec - (expected_start + 32.0)).abs() <= 1.5,
            "{id}: expected end ~{}s, got {:.2}s",
            expected_start + 32.0,
            span.end_sec
        );
    }
}

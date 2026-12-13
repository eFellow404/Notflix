//! Integration tests for cross-episode intro detection, container chapter parsing, and media helpers.

mod common;

use std::collections::HashSet;
use std::fs;
use std::path::Path;

use axum::http::{header, StatusCode};
use common::{make_episode_vectors, perturb_vec, rand_vec, Rng};
use http_body_util::BodyExt;
use notflix::chapters as chapters_mod;
use notflix::intro_detector::{
    self as detector_mod, build_fingerprint, detect_chapters_server, detect_intro_from_chapters,
    detect_outro_from_chapters, detect_show_intros_server, detect_show_outros_server,
    detect_show_server, detect_show_server_with_callbacks, discover_intro_template_default,
    discover_outro_template, extract_audio_analysis_from_pcm, extract_audio_fingerprint_from_pcm,
    extract_mkv_chapters, extract_mp4_chapters, extract_visual_fingerprint_from_rgb24,
    find_shared_intros_default, find_shared_outros, guard_span_with_subtitles,
    is_outro_chapter_title, match_episodes_against_template, match_outros_against_template,
    parse_vtt_cues, refine_span_with_episode_subtitles, snap_span_to_silence, ChapterMarker,
    IntroSpan, ServerEpisodeInput, DEFAULT_AUDIO_STEP_SEC, HIGH_RES_AUDIO_SAMPLE_RATE,
    VISUAL_FRAME_BYTES, VISUAL_HEIGHT, VISUAL_WIDTH,
};
use notflix::media::{guess_video_mime, parse_range_header, stream_video_file};

fn ebml_vint_size(n: usize) -> Vec<u8> {
    if n < 0x7f {
        vec![0x80 | (n as u8)]
    } else if n < 0x3fff {
        (0x4000u16 | (n as u16)).to_be_bytes().to_vec()
    } else {
        (0x1000_0000u32 | (n as u32)).to_be_bytes().to_vec()
    }
}

fn ebml_elem(eid_bytes: &[u8], payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(eid_bytes.len() + 4 + payload.len());
    out.extend_from_slice(eid_bytes);
    out.extend_from_slice(&ebml_vint_size(payload.len()));
    out.extend_from_slice(payload);
    out
}

fn build_mkv_chapters_el(chapters: &[(f64, f64, &str)]) -> Vec<u8> {
    let mut atoms = Vec::new();
    for &(start_s, end_s, title) in chapters {
        let start_ns = (start_s * 1_000_000_000.0) as u64;
        let end_ns = (end_s * 1_000_000_000.0) as u64;
        let disp = ebml_elem(&[0x80], &ebml_elem(&[0x85], title.as_bytes()));
        let mut body = Vec::new();
        body.extend_from_slice(&ebml_elem(&[0x91], &start_ns.to_be_bytes()));
        body.extend_from_slice(&ebml_elem(&[0x92], &end_ns.to_be_bytes()));
        body.extend_from_slice(&disp);
        atoms.extend_from_slice(&ebml_elem(&[0xb6], &body));
    }
    let edition = ebml_elem(&[0x45, 0xb9], &atoms);
    ebml_elem(&[0x10, 0x43, 0xa7, 0x70], &edition)
}

fn build_minimal_mkv_with_chapters(chapters: &[(f64, f64, &str)]) -> Vec<u8> {
    let chapters_el = build_mkv_chapters_el(chapters);
    let ebml_header = ebml_elem(
        &[0x1a, 0x45, 0xdf, 0xa3],
        &ebml_elem(&[0x42, 0x82], b"matroska"),
    );
    let segment = ebml_elem(&[0x18, 0x53, 0x80, 0x67], &chapters_el);
    let mut out = ebml_header;
    out.extend_from_slice(&segment);
    out
}

fn build_mkv_with_seekhead_past_cluster(chapters: &[(f64, f64, &str)]) -> Vec<u8> {
    let chapters_el = build_mkv_chapters_el(chapters);
    let cluster_el = ebml_elem(&[0x1f, 0x43, 0xb6, 0x75], &[0u8; 64]);

    // Build SeekHead twice so we know its exact encoded size before computing Chapters offset
    let make_seekhead = |chapters_pos: u64| {
        let mut seek_body = Vec::new();
        seek_body.extend_from_slice(&ebml_elem(&[0x53, 0xab], &[0x10, 0x43, 0xa7, 0x70]));
        seek_body.extend_from_slice(&ebml_elem(&[0x53, 0xac], &chapters_pos.to_be_bytes()));
        let seek = ebml_elem(&[0x4d, 0xbb], &seek_body);
        ebml_elem(&[0x11, 0x4d, 0x9b, 0x74], &seek)
    };
    let dummy_seekhead = make_seekhead(0);
    let chapters_pos = (dummy_seekhead.len() + cluster_el.len()) as u64;
    let seekhead = make_seekhead(chapters_pos);

    let mut seg_body = Vec::new();
    seg_body.extend_from_slice(&seekhead);
    seg_body.extend_from_slice(&cluster_el);
    seg_body.extend_from_slice(&chapters_el);

    let ebml_header = ebml_elem(
        &[0x1a, 0x45, 0xdf, 0xa3],
        &ebml_elem(&[0x42, 0x82], b"matroska"),
    );
    let segment = ebml_elem(&[0x18, 0x53, 0x80, 0x67], &seg_body);
    let mut out = ebml_header;
    out.extend_from_slice(&segment);
    out
}

fn mp4_box(box_type: &[u8; 4], payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(8 + payload.len());
    out.extend_from_slice(&((8 + payload.len()) as u32).to_be_bytes());
    out.extend_from_slice(box_type);
    out.extend_from_slice(payload);
    out
}

fn build_minimal_mp4_with_chpl(chapters: &[(f64, &str)]) -> Vec<u8> {
    let mut entries = Vec::new();
    entries.extend_from_slice(&[0x01, 0x00, 0x00, 0x00]); // version 1 + flags
    entries.extend_from_slice(&[0x00, 0x00, 0x00, 0x00]); // reserved
    entries.push(chapters.len() as u8);
    for &(start_s, title) in chapters {
        let t_100ns = (start_s * 10_000_000.0) as u64;
        let title_b = title.as_bytes();
        entries.extend_from_slice(&t_100ns.to_be_bytes());
        entries.push(title_b.len() as u8);
        entries.extend_from_slice(title_b);
    }
    let chpl = mp4_box(b"chpl", &entries);
    let udta = mp4_box(b"udta", &chpl);
    let moov = mp4_box(b"moov", &udta);
    let ftyp = mp4_box(b"ftyp", b"isom\x00\x00\x02\x00isom");
    let mut out = ftyp;
    out.extend_from_slice(&moov);
    out
}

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
fn media_parse_range_header_cases() {
    // Empty header -> None
    assert_eq!(parse_range_header("", 1000), Ok(None));

    // Standard closed range
    assert_eq!(parse_range_header("bytes=0-99", 1000), Ok(Some((0, 99))));
    assert_eq!(
        parse_range_header("bytes=100-500", 1000),
        Ok(Some((100, 500)))
    );

    // Open-ended range
    assert_eq!(parse_range_header("bytes=100-", 1000), Ok(Some((100, 999))));
    assert_eq!(parse_range_header("bytes=0-", 1000), Ok(Some((0, 999))));

    // Clamped end beyond EOF
    assert_eq!(
        parse_range_header("bytes=900-5000", 1000),
        Ok(Some((900, 999)))
    );

    // Suffix byte range
    assert_eq!(parse_range_header("bytes=-500", 1000), Ok(Some((500, 999))));
    assert_eq!(parse_range_header("bytes=-2000", 1000), Ok(Some((0, 999))));

    // Multi-range takes first spec
    assert_eq!(
        parse_range_header("bytes=10-20, 30-40", 1000),
        Ok(Some((10, 20)))
    );

    // Invalid / unsatisfiable ranges
    assert!(parse_range_header("items=0-10", 1000).is_err());
    assert!(parse_range_header("bytes=abc-def", 1000).is_err());
    assert!(parse_range_header("bytes=-", 1000).is_err());
    assert!(parse_range_header("bytes=-0", 1000).is_err());
    assert!(parse_range_header("bytes=0-10", 0).is_err());
    assert!(parse_range_header("bytes=1000-", 1000).is_err());
    assert!(parse_range_header("bytes=500-400", 1000).is_err());
}

#[test]
fn media_guess_video_mime_types() {
    assert_eq!(guess_video_mime(Path::new("show.mp4")), "video/mp4");
    assert_eq!(guess_video_mime(Path::new("show.M4V")), "video/mp4");
    assert_eq!(guess_video_mime(Path::new("show.webm")), "video/webm");
    assert_eq!(guess_video_mime(Path::new("show.mkv")), "video/x-matroska");
    assert_eq!(guess_video_mime(Path::new("show.mov")), "video/quicktime");
    assert_eq!(guess_video_mime(Path::new("show.avi")), "video/x-msvideo");
    assert_eq!(guess_video_mime(Path::new("show.ogv")), "video/ogg");
    assert_eq!(guess_video_mime(Path::new("show.mpg")), "video/mpeg");
    assert_eq!(guess_video_mime(Path::new("show.mpeg")), "video/mpeg");
    assert_eq!(guess_video_mime(Path::new("show.vob")), "video/mpeg");
    assert_eq!(guess_video_mime(Path::new("show.ts")), "video/mp2t");
    assert_eq!(guess_video_mime(Path::new("show.m2ts")), "video/mp2t");
    assert_eq!(guess_video_mime(Path::new("show.wmv")), "video/x-ms-wmv");
    assert_eq!(guess_video_mime(Path::new("show.flv")), "video/x-flv");
    assert_eq!(
        guess_video_mime(Path::new("file.unknownextxyz")),
        "application/octet-stream"
    );
}

#[tokio::test]
async fn media_stream_video_file_responses() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let video_path = tmp.path().join("clip.mp4");
    let payload = b"0123456789abcdefghijklmnopqrstuvwxyz";
    fs::write(&video_path, payload).expect("write clip");

    // 200 OK full file
    let resp = stream_video_file(&video_path, None, false).await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(resp.headers()[header::CONTENT_TYPE], "video/mp4");
    assert_eq!(resp.headers()[header::ACCEPT_RANGES], "bytes");
    assert_eq!(resp.headers()[header::CACHE_CONTROL], "no-store");
    assert_eq!(
        resp.headers()[header::CONTENT_LENGTH],
        payload.len().to_string()
    );
    let body = resp.into_body().collect().await.expect("body").to_bytes();
    assert_eq!(&body[..], payload);

    // 206 Partial Content
    let resp = stream_video_file(&video_path, Some("bytes=10-19"), false).await;
    assert_eq!(resp.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(
        resp.headers()[header::CONTENT_RANGE],
        format!("bytes 10-19/{}", payload.len())
    );
    assert_eq!(resp.headers()[header::CONTENT_LENGTH], "10");
    let body = resp.into_body().collect().await.expect("body").to_bytes();
    assert_eq!(&body[..], b"abcdefghij");

    // HEAD returns empty body with headers intact
    let resp = stream_video_file(&video_path, Some("bytes=0-9"), true).await;
    assert_eq!(resp.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(resp.headers()[header::CONTENT_LENGTH], "10");
    let body = resp.into_body().collect().await.expect("body").to_bytes();
    assert!(body.is_empty());

    // 416 Range Not Satisfiable
    let resp = stream_video_file(&video_path, Some("bytes=999-"), false).await;
    assert_eq!(resp.status(), StatusCode::RANGE_NOT_SATISFIABLE);
    assert_eq!(
        resp.headers()[header::CONTENT_RANGE],
        format!("bytes */{}", payload.len())
    );
    assert_eq!(resp.headers()[header::CONTENT_LENGTH], "0");

    // 404 Not Found
    let missing = tmp.path().join("nope.mp4");
    let resp = stream_video_file(&missing, None, false).await;
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
}

fn synth_speech_like_pcm(rng: &mut Rng, seconds: usize, sample_rate: usize) -> Vec<i16> {
    // Low-pass filtered noise mimics natural 1/f speech/dialogue spectral tilt
    let total = seconds * sample_rate;
    let mut pcm = Vec::with_capacity(total);
    let mut lp = 0.0_f64;
    for sec in 0..seconds {
        let formant = rng.uniform(110.0, 420.0);
        let amp = rng.uniform(1200.0, 3200.0);
        for s in 0..sample_rate {
            let t = ((sec * sample_rate + s) as f64) / (sample_rate as f64);
            let white = rng.uniform(-1.0, 1.0);
            lp = 0.85 * lp + 0.15 * white;
            let voice = (2.0 * std::f64::consts::PI * formant * t).sin() * 0.35;
            let val = ((lp * 1.8 + voice) * amp).clamp(-30000.0, 30000.0);
            pcm.push(val as i16);
        }
    }
    pcm
}

fn synth_theme_song_pcm(seconds: usize, sample_rate: usize) -> Vec<i16> {
    let notes = [
        220.0, 330.0, 440.0, 587.3, 659.3, 493.9, 784.0, 523.3, 392.0, 880.0,
    ];
    let mut pcm = Vec::with_capacity(seconds * sample_rate);
    for sec in 0..seconds {
        let f1 = notes[sec % notes.len()];
        let f2 = notes[(sec * 3 + 2) % notes.len()] * 1.5;
        let f3 = 95.0 + ((sec % 4) as f64) * 35.0;
        for s in 0..sample_rate {
            let t = ((sec * sample_rate + s) as f64) / (sample_rate as f64);
            let sig = 0.45 * (2.0 * std::f64::consts::PI * f1 * t).sin()
                + 0.35 * (2.0 * std::f64::consts::PI * f2 * t).sin()
                + 0.25 * (2.0 * std::f64::consts::PI * f3 * t).sin();
            pcm.push((sig * 9000.0).clamp(-30000.0, 30000.0) as i16);
        }
    }
    pcm
}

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

fn synth_rgb24_frame(rng: &mut Rng) -> Vec<u8> {
    let mut frame = vec![0u8; VISUAL_FRAME_BYTES];
    for px in 0..(VISUAL_WIDTH * VISUAL_HEIGHT) {
        let r = rng.uniform(0.0, 255.0) as u8;
        let g = rng.uniform(0.0, 255.0) as u8;
        let b = rng.uniform(0.0, 255.0) as u8;
        frame[px * 3] = r;
        frame[px * 3 + 1] = g;
        frame[px * 3 + 2] = b;
    }
    frame
}

fn append_rgb24_clip(dst: &mut Vec<u8>, rng: &mut Rng, count: usize) {
    for _ in 0..count {
        dst.extend_from_slice(&synth_rgb24_frame(rng));
    }
}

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

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use serde_json::{json, Value};

use crate::crypto::{
    derive_password_keys_inner, generate_identity_keypair_inner, hybrid_decapsulate_inner,
    hybrid_encapsulate_inner, BUNDLE_VERSION, KEM_CT_BUNDLE_LEN, MLKEM_EK_LEN, PRIVATE_BUNDLE_LEN,
    PUBLIC_BUNDLE_LEN, SHARED_SECRET_LEN,
};
use crate::media::{
    build_poster_search_queries, convert_srt_to_vtt_bytes, inspect_audio_codecs_from_bytes,
    order_episode_paths_inner, parse_subtitle_meta, pick_best_tvmaze_poster,
};

#[test]
fn argon2id_split_kdf_is_deterministic_and_separated() {
    let salt = URL_SAFE_NO_PAD.encode(b"0123456789abcdef");
    // Use small parameters for fast unit test execution.
    let r1: Value = serde_json::from_str(
        &derive_password_keys_inner("correct-horse", &salt, 1024, 1, 1).unwrap(),
    )
    .unwrap();
    let r2: Value = serde_json::from_str(
        &derive_password_keys_inner("correct-horse", &salt, 1024, 1, 1).unwrap(),
    )
    .unwrap();
    let r3: Value = serde_json::from_str(
        &derive_password_keys_inner("wrong-horse", &salt, 1024, 1, 1).unwrap(),
    )
    .unwrap();

    let auth1 = r1["auth_secret"].as_str().unwrap();
    let master1 = r1["master_key"].as_str().unwrap();
    assert_eq!(auth1, r2["auth_secret"].as_str().unwrap());
    assert_eq!(master1, r2["master_key"].as_str().unwrap());
    assert_ne!(auth1, master1);
    assert_ne!(auth1, r3["auth_secret"].as_str().unwrap());
    assert_ne!(master1, r3["master_key"].as_str().unwrap());
    assert_eq!(URL_SAFE_NO_PAD.decode(auth1).unwrap().len(), 32);
    assert_eq!(URL_SAFE_NO_PAD.decode(master1).unwrap().len(), 32);
}

#[test]
fn argon2id_rejects_short_salt() {
    let short_salt = URL_SAFE_NO_PAD.encode(b"1234");
    assert!(derive_password_keys_inner("pw", &short_salt, 1024, 1, 1).is_err());
}

#[test]
fn hybrid_mlkem1024_x25519_roundtrip_and_tamper_resistance() {
    let kp_a: Value = serde_json::from_str(&generate_identity_keypair_inner().unwrap()).unwrap();
    let pub_a = kp_a["pq_public_key"].as_str().unwrap();
    let priv_a = kp_a["pq_private_key"].as_str().unwrap();

    assert_eq!(
        URL_SAFE_NO_PAD.decode(pub_a).unwrap().len(),
        PUBLIC_BUNDLE_LEN
    );
    assert_eq!(
        URL_SAFE_NO_PAD.decode(priv_a).unwrap().len(),
        PRIVATE_BUNDLE_LEN
    );
    assert_eq!(URL_SAFE_NO_PAD.decode(pub_a).unwrap()[0], BUNDLE_VERSION);
    assert_eq!(URL_SAFE_NO_PAD.decode(priv_a).unwrap()[0], BUNDLE_VERSION);

    let enc: Value = serde_json::from_str(&hybrid_encapsulate_inner(pub_a).unwrap()).unwrap();
    let ct = enc["kem_ciphertext"].as_str().unwrap();
    let ss_send = enc["shared_secret"].as_str().unwrap();
    assert_eq!(URL_SAFE_NO_PAD.decode(ct).unwrap().len(), KEM_CT_BUNDLE_LEN);
    assert_eq!(
        URL_SAFE_NO_PAD.decode(ss_send).unwrap().len(),
        SHARED_SECRET_LEN
    );

    let ss_recv = hybrid_decapsulate_inner(priv_a, ct).unwrap();
    assert_eq!(ss_send, ss_recv);

    // Wrong recipient key must yield a different shared secret (implicit reject + different X25519 DH).
    let kp_b: Value = serde_json::from_str(&generate_identity_keypair_inner().unwrap()).unwrap();
    let priv_b = kp_b["pq_private_key"].as_str().unwrap();
    let ss_wrong_key = hybrid_decapsulate_inner(priv_b, ct).unwrap();
    assert_ne!(ss_send, ss_wrong_key);

    // Tampered ciphertext must yield a different shared secret.
    let mut ct_bytes = URL_SAFE_NO_PAD.decode(ct).unwrap();
    ct_bytes[10] ^= 0xff;
    let tampered_ct = URL_SAFE_NO_PAD.encode(&ct_bytes);
    let ss_tampered = hybrid_decapsulate_inner(priv_a, &tampered_ct).unwrap();
    assert_ne!(ss_send, ss_tampered);

    // Invalid version byte or truncated bundle must return Err.
    let mut bad_ver = ct_bytes.clone();
    bad_ver[0] = 0x99;
    assert!(hybrid_decapsulate_inner(priv_a, &URL_SAFE_NO_PAD.encode(&bad_ver)).is_err());
    assert!(hybrid_decapsulate_inner(priv_a, &URL_SAFE_NO_PAD.encode(&ct_bytes[..100])).is_err());

    // Low-order all-zero X25519 public key must be rejected.
    let mut low_order_pub = URL_SAFE_NO_PAD.decode(pub_a).unwrap();
    low_order_pub[1 + MLKEM_EK_LEN..].fill(0);
    assert!(hybrid_encapsulate_inner(&URL_SAFE_NO_PAD.encode(&low_order_pub)).is_err());
}

#[test]
fn media_intelligence_exports_work() {
    // Episode ordering
    let entries = json!([
        { "relative_path": "Season 1/Show.S01E03.mkv", "file_size": 100 },
        { "relative_path": "Season 1/Show.S01E01.mkv", "file_size": 100 },
        { "relative_path": "Season 1/Show.S01E02.mkv", "file_size": 100 },
        { "relative_path": "Season 1/poster.jpg", "file_size": 10 }
    ])
    .to_string();
    let ordered: Value =
        serde_json::from_str(&order_episode_paths_inner(&entries).unwrap()).unwrap();
    let arr = ordered.as_array().unwrap();
    assert_eq!(arr.len(), 3);
    assert_eq!(arr[0]["episode_number"].as_i64(), Some(1));
    assert_eq!(arr[1]["episode_number"].as_i64(), Some(2));
    assert_eq!(arr[2]["episode_number"].as_i64(), Some(3));

    // SRT -> VTT
    let vtt = convert_srt_to_vtt_bytes(b"1\r\n00:00:01,500 --> 00:00:03,000\r\nHello, world!\r\n");
    assert!(vtt.starts_with("WEBVTT\n\n"));
    assert!(vtt.contains("00:00:01.500 --> 00:00:03.000"));
    assert!(vtt.contains("Hello, world!"));

    // Subtitle metadata
    let meta: Value = serde_json::from_str(&parse_subtitle_meta(
        "Season 1/Ep01.mkv",
        "Season 1/Ep01.en.sdh.srt",
    ))
    .unwrap();
    assert_eq!(meta["lang"].as_str(), Some("en"));
    assert_eq!(meta["label"].as_str(), Some("English (SDH)"));

    // MP4 audio codec inspection (ac-3)
    let stsd = build_mock_mp4_with_audio(b"ac-3");
    let codecs: Value =
        serde_json::from_str(&inspect_audio_codecs_from_bytes(&stsd, "mp4")).unwrap();
    assert_eq!(codecs.as_array().unwrap().len(), 1);
    assert_eq!(codecs[0]["codec"].as_str(), Some("ac-3"));
    assert_eq!(codecs[0]["browser_compatible"].as_bool(), Some(false));

    // MKV audio codec inspection (A_EAC3 + A_OPUS)
    let mkv = build_mock_mkv_with_audio(&["A_EAC3", "A_OPUS"]);
    let mkv_codecs: Value =
        serde_json::from_str(&inspect_audio_codecs_from_bytes(&mkv, "mkv")).unwrap();
    let mc = mkv_codecs.as_array().unwrap();
    assert_eq!(mc.len(), 2);
    assert_eq!(mc[0]["codec"].as_str(), Some("eac3"));
    assert_eq!(mc[0]["browser_compatible"].as_bool(), Some(false));
    assert_eq!(mc[1]["codec"].as_str(), Some("opus"));
    assert_eq!(mc[1]["browser_compatible"].as_bool(), Some(true));

    // Poster query & TVMaze selection
    let plan: Value =
        serde_json::from_str(&build_poster_search_queries("The.Office.US.S01.1080p")).unwrap();
    assert_eq!(plan["country_hint"].as_str(), Some("US"));
    let tvmaze = json!([
        {
            "score": 0.9,
            "show": {
                "name": "The Office",
                "network": { "country": { "code": "US" } },
                "image": { "original": "https://img.example/us.jpg" }
            }
        }
    ])
    .to_string();
    let picked: Value =
        serde_json::from_str(&pick_best_tvmaze_poster(&tvmaze, "The Office US")).unwrap();
    assert_eq!(picked["url"].as_str(), Some("https://img.example/us.jpg"));
}

fn mp4_box(fourcc: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let size = (8 + body.len()) as u32;
    let mut out = Vec::with_capacity(8 + body.len());
    out.extend_from_slice(&size.to_be_bytes());
    out.extend_from_slice(fourcc);
    out.extend_from_slice(body);
    out
}

fn build_mock_mp4_with_audio(codec: &[u8; 4]) -> Vec<u8> {
    let mut hdlr_body = vec![0u8; 12];
    hdlr_body[8..12].copy_from_slice(b"soun");
    let hdlr = mp4_box(b"hdlr", &hdlr_body);

    let entry = mp4_box(codec, &[0u8; 16]);
    let mut stsd_body = Vec::new();
    stsd_body.extend_from_slice(&0u32.to_be_bytes());
    stsd_body.extend_from_slice(&1u32.to_be_bytes());
    stsd_body.extend_from_slice(&entry);
    let stsd = mp4_box(b"stsd", &stsd_body);

    let stbl = mp4_box(b"stbl", &stsd);
    let minf = mp4_box(b"minf", &stbl);
    let mut mdia_body = hdlr;
    mdia_body.extend_from_slice(&minf);
    let mdia = mp4_box(b"mdia", &mdia_body);
    let trak = mp4_box(b"trak", &mdia);
    mp4_box(b"moov", &trak)
}

fn ebml_elem(id_bytes: &[u8], payload: &[u8]) -> Vec<u8> {
    assert!(payload.len() < 127);
    let mut out = Vec::with_capacity(id_bytes.len() + 1 + payload.len());
    out.extend_from_slice(id_bytes);
    out.push(0x80 | (payload.len() as u8));
    out.extend_from_slice(payload);
    out
}

fn build_mock_mkv_with_audio(codec_ids: &[&str]) -> Vec<u8> {
    let mut tracks_payload = Vec::new();
    for cid in codec_ids {
        let mut entry_payload = ebml_elem(&[0x83], &[2u8]); // TrackType = audio (2)
        entry_payload.extend_from_slice(&ebml_elem(&[0x86], cid.as_bytes()));
        tracks_payload.extend_from_slice(&ebml_elem(&[0xae], &entry_payload));
    }
    let tracks = ebml_elem(&[0x16, 0x54, 0xae, 0x6b], &tracks_payload);
    let segment = ebml_elem(&[0x18, 0x53, 0x80, 0x67], &tracks);
    let mut out = ebml_elem(&[0x1a, 0x45, 0xdf, 0xa3], &[0x42, 0x86, 0x81, 0x01]);
    out.extend_from_slice(&segment);
    out
}

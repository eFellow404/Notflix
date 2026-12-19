//! Deterministic PRNG, fingerprint vector, and minimal MKV/MP4 container builders.

/// Tiny deterministic SplitMix64 PRNG so tests need no external `rand` crate.
pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Self {
        Self(seed)
    }

    pub fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    pub fn uniform(&mut self, low: f64, high: f64) -> f64 {
        let unit = ((self.next_u64() >> 11) as f64) * (1.0 / ((1u64 << 53) as f64));
        low + unit * (high - low)
    }
}

pub fn rand_vec(rng: &mut Rng, dim: usize) -> Vec<f64> {
    (0..dim).map(|_| rng.uniform(20.0, 235.0)).collect()
}

pub fn perturb_vec(rng: &mut Rng, vec: &[f64], noise: f64) -> Vec<f64> {
    vec.iter()
        .map(|&v| (v + rng.uniform(-noise, noise)).clamp(0.0, 255.0))
        .collect()
}

pub fn make_episode_vectors(
    rng: &mut Rng,
    total_frames: usize,
    dim: usize,
    intro_template: Option<&[Vec<f64>]>,
    intro_offset: usize,
    noise: f64,
) -> Vec<Vec<f64>> {
    let mut frames: Vec<Vec<f64>> = (0..total_frames).map(|_| rand_vec(rng, dim)).collect();
    if let Some(template) = intro_template {
        for (idx, base) in template.iter().enumerate() {
            let pos = intro_offset + idx;
            if pos < total_frames {
                frames[pos] = if noise > 0.0 {
                    perturb_vec(rng, base, noise)
                } else {
                    base.clone()
                };
            }
        }
    }
    frames
}

pub fn ebml_vint_size(n: usize) -> Vec<u8> {
    if n < 0x7f {
        vec![0x80 | (n as u8)]
    } else if n < 0x3fff {
        (0x4000u16 | (n as u16)).to_be_bytes().to_vec()
    } else {
        (0x1000_0000u32 | (n as u32)).to_be_bytes().to_vec()
    }
}

pub fn ebml_elem(eid_bytes: &[u8], payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(eid_bytes.len() + 4 + payload.len());
    out.extend_from_slice(eid_bytes);
    out.extend_from_slice(&ebml_vint_size(payload.len()));
    out.extend_from_slice(payload);
    out
}

pub fn build_mkv_chapters_el(chapters: &[(f64, f64, &str)]) -> Vec<u8> {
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

pub fn build_minimal_mkv_with_chapters(chapters: &[(f64, f64, &str)]) -> Vec<u8> {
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

pub fn build_mkv_with_seekhead_past_cluster(chapters: &[(f64, f64, &str)]) -> Vec<u8> {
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

pub fn mp4_box(box_type: &[u8; 4], payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(8 + payload.len());
    out.extend_from_slice(&((8 + payload.len()) as u32).to_be_bytes());
    out.extend_from_slice(box_type);
    out.extend_from_slice(payload);
    out
}

pub fn build_minimal_mp4_with_chpl(chapters: &[(f64, &str)]) -> Vec<u8> {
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

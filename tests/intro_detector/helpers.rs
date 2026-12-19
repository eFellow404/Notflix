use notflix::intro_detector::{VISUAL_FRAME_BYTES, VISUAL_HEIGHT, VISUAL_WIDTH};

use crate::common::Rng;

pub fn synth_speech_like_pcm(rng: &mut Rng, seconds: usize, sample_rate: usize) -> Vec<i16> {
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

pub fn synth_theme_song_pcm(seconds: usize, sample_rate: usize) -> Vec<i16> {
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

pub fn synth_rgb24_frame(rng: &mut Rng) -> Vec<u8> {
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

pub fn append_rgb24_clip(dst: &mut Vec<u8>, rng: &mut Rng, count: usize) {
    for _ in 0..count {
        dst.extend_from_slice(&synth_rgb24_frame(rng));
    }
}

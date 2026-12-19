//! Pure-Rust Radix-2 Cooley-Tukey FFT plan and spectral/chroma bin tables.

use std::borrow::Cow;
use std::f64::consts::PI;
use std::sync::LazyLock;

use super::{
    AUDIO_SAMPLE_RATE, HIGH_RES_AUDIO_SAMPLE_RATE, NUM_CHROMA_BINS, NUM_SPECTRAL_BANDS,
    SUB_WINDOW_SAMPLES_4K, SUB_WINDOW_SAMPLES_8K,
};

const C2_HZ: f64 = 65.406_391_325_149_66;

const SPECTRAL_FREQS_4K: [f64; NUM_SPECTRAL_BANDS] = [
    70.0, 81.0, 94.0, 108.0, 125.0, 145.0, 168.0, 194.0, 224.0, 260.0, 300.0, 348.0, 402.0, 466.0,
    539.0, 624.0, 722.0, 836.0, 968.0, 1120.0, 1296.0, 1500.0, 1700.0, 1920.0,
];

#[derive(Clone)]
pub(super) struct FftPlan {
    n: usize,
    sub_window: usize,
    bit_rev: Vec<usize>,
    stage_twiddles: Vec<Vec<(f64, f64)>>,
    hann: Vec<f64>,
}

impl FftPlan {
    fn new(fft_len: usize, sub_window: usize) -> Self {
        let n = fft_len.max(2).next_power_of_two();
        let bits = n.trailing_zeros() as usize;
        let bit_rev = (0..n)
            .map(|i| i.reverse_bits() >> (usize::BITS as usize - bits))
            .collect();

        let mut stage_twiddles = Vec::with_capacity(bits);
        for stage in 0..bits {
            let half = 1usize << stage;
            let len = half << 1;
            let twiddles = (0..half)
                .map(|k| {
                    let angle = -2.0 * PI * (k as f64) / (len as f64);
                    (angle.cos(), angle.sin())
                })
                .collect();
            stage_twiddles.push(twiddles);
        }

        let win_len = sub_window.min(n);
        let hann = if win_len <= 1 {
            vec![1.0; win_len]
        } else {
            let denom = (win_len - 1) as f64;
            (0..win_len)
                .map(|i| 0.5 * (1.0 - ((2.0 * PI * (i as f64)) / denom).cos()))
                .collect()
        };

        Self {
            n,
            sub_window: win_len,
            bit_rev,
            stage_twiddles,
            hann,
        }
    }

    pub(super) fn power_spectrum(
        &self,
        samples: &[i16],
        re: &mut [f64],
        im: &mut [f64],
        power_out: &mut [f64],
    ) {
        let copy_len = samples.len().min(self.sub_window);
        for i in 0..copy_len {
            re[i] = f64::from(samples[i]) * self.hann[i];
        }
        re[copy_len..self.n].fill(0.0);
        im[..self.n].fill(0.0);

        for (i, &j) in self.bit_rev.iter().enumerate() {
            if i < j {
                re.swap(i, j);
                im.swap(i, j);
            }
        }

        for (stage_idx, twiddles) in self.stage_twiddles.iter().enumerate() {
            let half = 1usize << stage_idx;
            let step = half << 1;
            for start in (0..self.n).step_by(step) {
                for (k, &(wr, wi)) in twiddles.iter().enumerate() {
                    let i0 = start + k;
                    let i1 = i0 + half;
                    let tr = re[i1] * wr - im[i1] * wi;
                    let ti = re[i1] * wi + im[i1] * wr;
                    let u_r = re[i0];
                    let u_i = im[i0];
                    re[i0] = u_r + tr;
                    im[i0] = u_i + ti;
                    re[i1] = u_r - tr;
                    im[i1] = u_i - ti;
                }
            }
        }

        let half_n = self.n / 2;
        for (dst, (&r, &im_v)) in power_out[..=half_n]
            .iter_mut()
            .zip(re[..=half_n].iter().zip(im[..=half_n].iter()))
        {
            *dst = r * r + im_v * im_v;
        }
    }
}

static FFT_PLAN_512: LazyLock<FftPlan> =
    LazyLock::new(|| FftPlan::new(SUB_WINDOW_SAMPLES_4K, SUB_WINDOW_SAMPLES_4K));

static FFT_PLAN_1024: LazyLock<FftPlan> =
    LazyLock::new(|| FftPlan::new(SUB_WINDOW_SAMPLES_8K, SUB_WINDOW_SAMPLES_8K));

static SPECTRAL_BINS_4K: LazyLock<[(usize, usize); NUM_SPECTRAL_BANDS]> =
    LazyLock::new(|| build_spectral_bins(AUDIO_SAMPLE_RATE, SUB_WINDOW_SAMPLES_4K));

static SPECTRAL_BINS_8K: LazyLock<[(usize, usize); NUM_SPECTRAL_BANDS]> =
    LazyLock::new(|| build_spectral_bins(HIGH_RES_AUDIO_SAMPLE_RATE, SUB_WINDOW_SAMPLES_8K));

static CHROMA_BINS_8K: LazyLock<Vec<(usize, usize)>> =
    LazyLock::new(|| build_chroma_bins(HIGH_RES_AUDIO_SAMPLE_RATE, SUB_WINDOW_SAMPLES_8K));

fn build_spectral_centers(sample_rate: usize) -> [f64; NUM_SPECTRAL_BANDS] {
    if sample_rate == AUDIO_SAMPLE_RATE {
        return SPECTRAL_FREQS_4K;
    }
    let mut centers = [0.0; NUM_SPECTRAL_BANDS];
    let sr = sample_rate as f64;
    let f_min = 70.0_f64;
    let f_max = (0.475 * sr).max(f_min);
    let ratio = f_max / f_min;
    for (i, freq) in centers.iter_mut().enumerate() {
        *freq = f_min * ratio.powf((i as f64) / ((NUM_SPECTRAL_BANDS - 1) as f64));
    }
    centers
}

fn build_spectral_bins(sample_rate: usize, fft_len: usize) -> [(usize, usize); NUM_SPECTRAL_BANDS] {
    let centers = build_spectral_centers(sample_rate);
    let df = (sample_rate as f64) / (fft_len as f64);
    let max_bin = (fft_len / 2).saturating_sub(1).max(1);
    let mut bins = [(1usize, 1usize); NUM_SPECTRAL_BANDS];

    for b in 0..NUM_SPECTRAL_BANDS {
        let lower_hz = if b == 0 {
            centers[0] / (centers[1] / centers[0]).sqrt()
        } else {
            (centers[b - 1] * centers[b]).sqrt()
        };
        let upper_hz = if b + 1 == NUM_SPECTRAL_BANDS {
            centers[b] * (centers[b] / centers[b - 1]).sqrt()
        } else {
            (centers[b] * centers[b + 1]).sqrt()
        };

        let center_bin = ((centers[b] / df).round() as usize).clamp(1, max_bin);
        let lo = ((lower_hz / df).round() as usize)
            .clamp(1, max_bin)
            .min(center_bin);
        let hi = ((upper_hz / df).round() as usize)
            .clamp(1, max_bin)
            .max(center_bin);
        bins[b] = (lo, hi);
    }

    bins
}

fn build_chroma_bins(sample_rate: usize, fft_len: usize) -> Vec<(usize, usize)> {
    let sr = sample_rate as f64;
    let f_max = 0.475 * sr;
    let max_bin = (fft_len / 2).saturating_sub(1).max(1);
    let mut out = Vec::new();
    for semitone in 0usize..96 {
        let freq = C2_HZ * 2.0_f64.powf((semitone as f64) / 12.0);
        if freq >= f_max {
            break;
        }
        let bin = ((freq * (fft_len as f64)) / sr).round() as usize;
        out.push((semitone % NUM_CHROMA_BINS, bin.clamp(1, max_bin)));
    }
    out
}

pub(super) fn fft_plan_for(fft_len: usize, sub_window: usize) -> Cow<'static, FftPlan> {
    if fft_len == SUB_WINDOW_SAMPLES_4K && sub_window == SUB_WINDOW_SAMPLES_4K {
        Cow::Borrowed(&*FFT_PLAN_512)
    } else if fft_len == SUB_WINDOW_SAMPLES_8K && sub_window == SUB_WINDOW_SAMPLES_8K {
        Cow::Borrowed(&*FFT_PLAN_1024)
    } else {
        Cow::Owned(FftPlan::new(fft_len, sub_window))
    }
}

pub(super) fn spectral_bins_for_rate(
    sample_rate: usize,
    fft_len: usize,
) -> Cow<'static, [(usize, usize); NUM_SPECTRAL_BANDS]> {
    if sample_rate == AUDIO_SAMPLE_RATE && fft_len == SUB_WINDOW_SAMPLES_4K {
        Cow::Borrowed(&*SPECTRAL_BINS_4K)
    } else if sample_rate == HIGH_RES_AUDIO_SAMPLE_RATE && fft_len == SUB_WINDOW_SAMPLES_8K {
        Cow::Borrowed(&*SPECTRAL_BINS_8K)
    } else {
        Cow::Owned(build_spectral_bins(sample_rate, fft_len))
    }
}

pub(super) fn chroma_bins_for_rate(
    sample_rate: usize,
    fft_len: usize,
) -> Option<Cow<'static, [(usize, usize)]>> {
    if sample_rate < HIGH_RES_AUDIO_SAMPLE_RATE {
        None
    } else if sample_rate == HIGH_RES_AUDIO_SAMPLE_RATE && fft_len == SUB_WINDOW_SAMPLES_8K {
        Some(Cow::Borrowed(CHROMA_BINS_8K.as_slice()))
    } else {
        Some(Cow::Owned(build_chroma_bins(sample_rate, fft_len)))
    }
}

pub(super) fn accumulate_spectral_bands(
    power: &[f64],
    bins: &[(usize, usize); NUM_SPECTRAL_BANDS],
    inv_n: f64,
    acc: &mut [f64; NUM_SPECTRAL_BANDS],
) {
    for (b, &(lo, hi)) in bins.iter().enumerate() {
        let mut sum = 0.0_f64;
        for &p in &power[lo..=hi] {
            sum += p;
        }
        let avg_power = sum / ((hi - lo + 1) as f64);
        acc[b] += (avg_power * inv_n).ln_1p();
    }
}

pub(super) fn accumulate_chroma_bins(
    power: &[f64],
    chroma_bins: &[(usize, usize)],
    inv_n: f64,
    sums: &mut [f64; NUM_CHROMA_BINS],
) {
    for &(pc, bin) in chroma_bins {
        sums[pc] += (power[bin] * inv_n).ln_1p();
    }
}

//! Exact pure-Rust `Gemma4AudioFeatureExtractor` log-mel spectrogram frontend
//! matching `HuggingFace` `transformers` (`feature_extraction_gemma4.py`).
//!
//! Parameters (16 kHz mono float32 waveform in `[-1, 1]`):
//! - `frame_length = 320` (20 ms), `hop_length = 160` (10 ms), `fft_length = 512`
//! - `feature_size = 128` HTK mel bins across `0..8000 Hz`, `norm = None`
//! - Periodic Hann window, magnitude spectrum (`|STFT|`), natural log `ln(mel + 0.001)`
//! - Semicausal left padding (`160` zeros), right-padded to a multiple of `128`,
//!   capped at `480_000` samples (30.0 s per window).

use std::f32::consts::PI;
use std::sync::LazyLock;

use rustfft::FftPlanner;
use rustfft::num_complex::Complex;

/// Sampling rate expected by `EmbeddingGemma` 2's audio encoder (16 kHz mono).
pub(crate) const SAMPLE_RATE_HZ: usize = 16_000;
/// Maximum audio samples per encoder window (30.0 s at 16 kHz).
pub(crate) const MAX_WINDOW_SAMPLES: usize = 480_000;
/// Number of log-mel frequency bins per frame.
pub(crate) const MEL_BINS: usize = 128;

const FRAME_LENGTH: usize = 320;
const FRAME_UNFOLD: usize = FRAME_LENGTH + 1;
const HOP_LENGTH: usize = 160;
const PAD_LEFT: usize = FRAME_LENGTH / 2;
const PAD_MULTIPLE: usize = 128;
const FFT_LENGTH: usize = 512;
const FREQ_BINS: usize = FFT_LENGTH / 2 + 1;
const MEL_FLOOR: f32 = 1e-3;
const MAX_FREQ_HZ: f64 = 8_000.0;

static HANN_WINDOW: LazyLock<[f32; FRAME_LENGTH]> = LazyLock::new(|| {
    let mut window = [0.0f32; FRAME_LENGTH];
    for (idx, slot) in window.iter_mut().enumerate() {
        let angle = 2.0 * PI * f32::from(u16::try_from(idx).expect("idx < 320")) / 320.0;
        *slot = 0.5 - 0.5 * angle.cos();
    }
    window
});

/// Precomputed HTK triangular mel filterbank in row-major `[FREQ_BINS, MEL_BINS]`.
static MEL_FILTERBANK: LazyLock<Vec<f32>> = LazyLock::new(build_htk_mel_filterbank);

/// Extracted Gemma 4 log-mel spectrogram and valid-frame boolean mask.
#[derive(Clone, Debug)]
pub(crate) struct MelSpectrogram {
    /// Row-major `[num_frames, MEL_BINS]` log-mel features with padded rows zeroed.
    pub features: Vec<f32>,
    /// Per-frame validity mask (`true` = valid audio frame, `false` = padded).
    pub mask: Vec<bool>,
    /// Number of time frames (`features.len() / MEL_BINS`).
    pub num_frames: usize,
}

fn htk_mel(freq_hz: f64) -> f64 {
    2595.0 * (1.0 + freq_hz / 700.0).log10()
}

fn htk_inv_mel(mel: f64) -> f64 {
    700.0 * (10.0_f64.powf(mel / 2595.0) - 1.0)
}

#[expect(
    clippy::cast_possible_truncation,
    reason = "filterbank weights are bounded in [0.0, 1.0] and convert cleanly to f32"
)]
fn build_htk_mel_filterbank() -> Vec<f32> {
    let min_mel = htk_mel(0.0);
    let max_mel = htk_mel(MAX_FREQ_HZ);
    let mel_edges: Vec<f64> = (0..(MEL_BINS + 2))
        .map(|i| {
            let frac = f64::from(u16::try_from(i).expect("i <= 129"))
                / f64::from(u16::try_from(MEL_BINS + 1).expect("129 fits u16"));
            htk_inv_mel(min_mel + (max_mel - min_mel) * frac)
        })
        .collect();

    let nyquist = f64::from(u32::try_from(SAMPLE_RATE_HZ).expect("16000 fits u32")) / 2.0;
    let denom = f64::from(u16::try_from(FREQ_BINS - 1).expect("256 fits u16"));
    let fft_freqs: Vec<f64> = (0..FREQ_BINS)
        .map(|k| nyquist * f64::from(u16::try_from(k).expect("k <= 256")) / denom)
        .collect();

    let mut fb = vec![0.0f32; FREQ_BINS * MEL_BINS];
    for m in 0..MEL_BINS {
        let f_left = mel_edges[m];
        let f_center = mel_edges[m + 1];
        let f_right = mel_edges[m + 2];
        for (k, &freq) in fft_freqs.iter().enumerate() {
            let down = if f_center > f_left {
                (freq - f_left) / (f_center - f_left)
            } else {
                0.0
            };
            let up = if f_right > f_center {
                (f_right - freq) / (f_right - f_center)
            } else {
                0.0
            };
            fb[k * MEL_BINS + m] = down.min(up).max(0.0) as f32;
        }
    }
    fb
}

/// Computes `Gemma4AudioFeatureExtractor` log-mel spectrogram features from
/// 16 kHz mono PCM samples in `[-1.0, 1.0]`.
pub(crate) fn extract_gemma4_log_mel(pcm_16k_mono: &[f32]) -> MelSpectrogram {
    let clipped = &pcm_16k_mono[..pcm_16k_mono.len().min(MAX_WINDOW_SAMPLES)];
    let padded_len = if clipped.is_empty() {
        PAD_MULTIPLE
    } else if clipped.len().is_multiple_of(PAD_MULTIPLE) {
        clipped.len()
    } else {
        ((clipped.len() / PAD_MULTIPLE) + 1) * PAD_MULTIPLE
    };

    let mut wave = vec![0.0f32; PAD_LEFT + padded_len];
    let mut sample_mask = vec![false; PAD_LEFT + padded_len];
    wave[PAD_LEFT..PAD_LEFT + clipped.len()].copy_from_slice(clipped);
    sample_mask[PAD_LEFT..PAD_LEFT + clipped.len()].fill(true);

    let num_frames = if wave.len() >= FRAME_UNFOLD {
        (wave.len() - FRAME_UNFOLD) / HOP_LENGTH + 1
    } else {
        0
    };

    let window = &*HANN_WINDOW;
    let fb = &*MEL_FILTERBANK;
    let mut planner = FftPlanner::<f32>::new();
    let fft = planner.plan_fft_forward(FFT_LENGTH);

    let mut features = vec![0.0f32; num_frames * MEL_BINS];
    let mut mask = vec![false; num_frames];
    let mut fft_buf = vec![Complex::new(0.0f32, 0.0f32); FFT_LENGTH];
    let mut mags = [0.0f32; FREQ_BINS];

    for frame_idx in 0..num_frames {
        let start = frame_idx * HOP_LENGTH;
        let valid = sample_mask[start + FRAME_UNFOLD - 1];
        mask[frame_idx] = valid;
        if !valid {
            continue;
        }
        for i in 0..FRAME_LENGTH {
            let sample = wave[start + i];
            let clean = if sample.is_finite() { sample } else { 0.0 };
            fft_buf[i] = Complex::new(clean * window[i], 0.0);
        }
        fft_buf[FRAME_LENGTH..FFT_LENGTH].fill(Complex::new(0.0, 0.0));
        fft.process(&mut fft_buf);

        for (mag, bin) in mags.iter_mut().zip(&fft_buf[..FREQ_BINS]) {
            *mag = bin.norm();
        }
        let out_row = &mut features[frame_idx * MEL_BINS..(frame_idx + 1) * MEL_BINS];
        for (k, &mag) in mags.iter().enumerate() {
            let fb_row = &fb[k * MEL_BINS..(k + 1) * MEL_BINS];
            for (out, &weight) in out_row.iter_mut().zip(fb_row) {
                *out += mag * weight;
            }
        }
        for out in out_row.iter_mut() {
            *out = (*out + MEL_FLOOR).ln();
        }
    }

    MelSpectrogram {
        features,
        mask,
        num_frames,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_second_sine_has_expected_frame_count_and_finite_log_mel() {
        let pcm: Vec<f32> = (0..SAMPLE_RATE_HZ)
            .map(|i| {
                let t = f32::from(u16::try_from(i).unwrap()) / 16_000.0;
                (2.0 * PI * 440.0 * t).sin() * 0.5
            })
            .collect();
        let mel = extract_gemma4_log_mel(&pcm);
        // 16000 is already a multiple of 128 -> wave len = 16160 -> (16160 - 321)/160 + 1 = 99
        assert_eq!(mel.num_frames, 99);
        assert_eq!(mel.features.len(), 99 * MEL_BINS);
        assert_eq!(mel.mask.len(), 99);
        assert!(mel.mask.iter().all(|&v| v));
        assert!(mel.features.iter().all(|v| v.is_finite()));

        // Energy near 440 Hz (lower mel bins) must exceed silent high-frequency bins.
        let mid_row = &mel.features[50 * MEL_BINS..51 * MEL_BINS];
        let low_peak = mid_row[..32]
            .iter()
            .copied()
            .fold(f32::NEG_INFINITY, f32::max);
        let high_avg = mid_row[96..128].iter().sum::<f32>() / 32.0;
        assert!(low_peak > high_avg + 3.0);
    }

    #[test]
    fn silence_hits_log_mel_floor_and_padded_tail_is_masked_and_zeroed() {
        // 16_010 samples pads right to 16_128 -> last frame crosses padded zeros.
        let pcm = vec![0.0f32; 16_010];
        let mel = extract_gemma4_log_mel(&pcm);
        assert!(mel.num_frames > 0);
        let expected_floor = MEL_FLOOR.ln();
        for (frame_idx, &valid) in mel.mask.iter().enumerate() {
            let row = &mel.features[frame_idx * MEL_BINS..(frame_idx + 1) * MEL_BINS];
            if valid {
                for &v in row {
                    assert!((v - expected_floor).abs() < 1e-5);
                }
            } else {
                assert!(row.iter().all(|&v| v == 0.0));
            }
        }
    }

    #[test]
    fn truncates_over_thirty_seconds_without_panicking() {
        let pcm = vec![0.1f32; MAX_WINDOW_SAMPLES + 16_000];
        let mel = extract_gemma4_log_mel(&pcm);
        assert_eq!(mel.num_frames, 2999);
        assert!(mel.features.iter().all(|v| v.is_finite()));
    }
}

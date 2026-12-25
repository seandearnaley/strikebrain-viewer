//! Pure-Rust 16 kHz mono audio resampling and overlapping window segmentation
//! for `EmbeddingGemma` 2 audio indexing (`ENG-16`).

use std::fs::File;
use std::path::Path;

use anyhow::{Result, anyhow, ensure};
use rubato::audioadapter_buffers::direct::InterleavedSlice;
use rubato::{Async, Fft, FixedAsync, FixedSync, Resampler as _, SincInterpolationParameters};

use super::decode::{AudioMetadata, decode_mono_from_file};

/// Sampling rate expected by `EmbeddingGemma` 2's audio encoder (16 kHz mono).
pub(crate) const TARGET_SAMPLE_RATE: u32 = 16_000;

/// Maximum clip duration encoded as a single one-shot vector: 30.0 s.
pub(crate) const ONE_SHOT_MAX_SAMPLES: usize = 30 * TARGET_SAMPLE_RATE as usize;

pub(crate) fn one_shot_frames(sample_rate: u32) -> usize {
    ONE_SHOT_MAX_SAMPLES / TARGET_SAMPLE_RATE as usize * sample_rate as usize
}

/// Segment duration for long (>30 s) recordings: 25.0 s.
pub(crate) const WINDOW_SAMPLES: usize = 25 * TARGET_SAMPLE_RATE as usize;

/// Stride between consecutive segments for long (>30 s) recordings: 20.0 s (5 s overlap).
pub(crate) const HOP_SAMPLES: usize = 20 * TARGET_SAMPLE_RATE as usize;

/// Maximum windows encoded per long audio recording (~8 min coverage), bounding
/// indexing time on multi-hour mixes and podcasts.
pub(crate) const MAX_AUDIO_WINDOWS: usize = 24;

/// Maximum audio duration decoded per file during indexing (seconds).
/// Covers `MAX_AUDIO_WINDOWS` (`23 * 20 + 25 = 485 s`) plus small resampling margin.
pub(crate) const MAX_INDEX_DECODE_SECS: u64 = 490;

/// Maximum rational denominator factor before falling back from FFT to windowed
/// sinc resampling (covers all standard sample rates: 8–192 kHz, 44.1/88.2/176.4 kHz).
const MAX_FFT_RATIO_FACTOR: usize = 2048;

/// One 16 kHz mono audio clip window with exact millisecond bounds in the source file.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct AudioWindow {
    pub(crate) samples: Vec<f32>,
    pub(crate) start_ms: u64,
    pub(crate) end_ms: u64,
}

/// Resamples a mono `f32` waveform from `src_rate` Hz to `16_000` Hz using
/// `rubato` (FFT synchronous resampler for standard rational rates, windowed
/// sinc fallback for exotic sample rates).
pub(crate) fn resample_mono_to_16k(mono: &[f32], src_rate: u32) -> Result<Vec<f32>> {
    if mono.is_empty() {
        return Ok(Vec::new());
    }
    ensure!(
        (1..=384_000).contains(&src_rate),
        "Audio sample rate out of supported range: {src_rate} Hz"
    );
    if src_rate == TARGET_SAMPLE_RATE {
        return Ok(mono.to_vec());
    }
    let src = usize::try_from(src_rate).map_err(|_| anyhow!("Sample rate overflows usize"))?;
    let dst = TARGET_SAMPLE_RATE as usize;
    let input = InterleavedSlice::new(mono, 1, mono.len())
        .map_err(|e| anyhow!("Wrap mono audio slice: {e}"))?;

    let g = gcd(src, dst);
    let out = if src / g <= MAX_FFT_RATIO_FACTOR && dst / g <= MAX_FFT_RATIO_FACTOR {
        let mut resampler = Fft::<f32>::new(src, dst, 1024, 1, FixedSync::Input)
            .map_err(|e| anyhow!("Create FFT audio resampler ({src_rate} -> 16000 Hz): {e}"))?;
        resampler
            .process_all(&input, mono.len(), None)
            .map_err(|e| anyhow!("Resample audio via FFT: {e}"))?
            .take_data()
    } else {
        let ratio = f64::from(TARGET_SAMPLE_RATE) / f64::from(src_rate);
        let params = SincInterpolationParameters::default();
        let mut resampler = Async::<f32>::new_sinc(ratio, 1.0, &params, 1024, 1, FixedAsync::Input)
            .map_err(|e| anyhow!("Create sinc audio resampler ({src_rate} -> 16000 Hz): {e}"))?;
        resampler
            .process_all(&input, mono.len(), None)
            .map_err(|e| anyhow!("Resample audio via sinc: {e}"))?
            .take_data()
    };
    Ok(out)
}

/// Splits a 16 kHz mono waveform into one-shot (`<= 30 s`) or overlapping
/// (`> 30 s`, 25 s window / 20 s hop, capped at [`MAX_AUDIO_WINDOWS`]) clips.
#[must_use]
pub(crate) fn window_pcm_16k(pcm_16k: &[f32]) -> Vec<AudioWindow> {
    if pcm_16k.is_empty() {
        return Vec::new();
    }
    if pcm_16k.len() <= ONE_SHOT_MAX_SAMPLES {
        let end_ms = samples_to_ms(pcm_16k.len()).max(1);
        return vec![AudioWindow {
            samples: pcm_16k.to_vec(),
            start_ms: 0,
            end_ms,
        }];
    }

    let mut windows = Vec::with_capacity(MAX_AUDIO_WINDOWS);
    let mut start = 0usize;
    while start < pcm_16k.len() && windows.len() < MAX_AUDIO_WINDOWS {
        let end = (start + WINDOW_SAMPLES).min(pcm_16k.len());
        // Avoid emitting a tiny (<1 s) trailing sliver already covered by the previous 5 s overlap.
        if !windows.is_empty() && end.saturating_sub(start) < TARGET_SAMPLE_RATE as usize {
            break;
        }
        windows.push(AudioWindow {
            samples: pcm_16k[start..end].to_vec(),
            start_ms: samples_to_ms(start),
            end_ms: samples_to_ms(end),
        });
        if end == pcm_16k.len() {
            break;
        }
        start = start.saturating_add(HOP_SAMPLES);
    }
    windows
}

/// Decodes an already-opened audio file to 16 kHz mono PCM plus extracted metadata,
/// ready for `EmbeddingGemma` 2 audio windowing and FTS5 metadata indexing.
pub(crate) fn decode_mono_16k_from_file(
    file: File,
    path: &Path,
) -> Result<(AudioMetadata, Vec<f32>)> {
    let (meta, mono) = decode_mono_from_file(file, path, MAX_INDEX_DECODE_SECS)?;
    ensure!(!mono.is_empty(), "Empty audio file");
    let pcm_16k = resample_mono_to_16k(&mono, meta.sample_rate)?;
    ensure!(!pcm_16k.is_empty(), "Empty resampled audio");
    Ok((meta, pcm_16k))
}

fn samples_to_ms(samples: usize) -> u64 {
    (samples as u64).saturating_mul(1000) / u64::from(TARGET_SAMPLE_RATE)
}

const fn gcd(mut a: usize, mut b: usize) -> usize {
    while b != 0 {
        let r = a % b;
        a = b;
        b = r;
    }
    a
}

#[cfg(test)]
mod tests {
    use std::f32::consts::PI;

    use super::*;
    use crate::audio::decode::write_test_wav;

    fn sine(sample_rate: u32, freq_hz: f32, secs: f32) -> Vec<f32> {
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            clippy::cast_precision_loss,
            reason = "small positive test fixture lengths"
        )]
        let len = (sample_rate as f32 * secs) as usize;
        (0..len)
            .map(|i| {
                #[expect(clippy::cast_precision_loss, reason = "test tone index")]
                let t = i as f32 / sample_rate as f32;
                (2.0 * PI * freq_hz * t).sin() * 0.6
            })
            .collect()
    }

    fn zero_crossing_freq_hz(samples: &[f32], sample_rate: u32) -> f32 {
        // Measure over the interior to skip filter edge transients.
        let margin = samples.len() / 10;
        let body = &samples[margin..samples.len().saturating_sub(margin)];
        let crossings = body
            .windows(2)
            .filter(|w| (w[0] <= 0.0 && w[1] > 0.0) || (w[0] >= 0.0 && w[1] < 0.0))
            .count();
        #[expect(clippy::cast_precision_loss, reason = "test frequency verification")]
        let secs = body.len() as f32 / sample_rate as f32;
        #[expect(clippy::cast_precision_loss, reason = "test frequency verification")]
        let cycles = crossings as f32 / 2.0;
        cycles / secs
    }

    #[test]
    fn resamples_44100_48000_and_exotic_rates_preserving_tone_frequency() {
        for rate in [16_000_u32, 44_100, 48_000, 22_051] {
            let input = sine(rate, 440.0, 1.0);
            let resampled = resample_mono_to_16k(&input, rate).unwrap();
            assert!(
                (resampled.len().cast_signed() - 16_000_isize).abs() <= 16,
                "rate {rate} produced {} samples",
                resampled.len()
            );
            let measured = zero_crossing_freq_hz(&resampled, TARGET_SAMPLE_RATE);
            assert!(
                (measured - 440.0).abs() < 10.0,
                "rate {rate} shifted 440 Hz tone to {measured:.1} Hz"
            );
        }
    }

    #[test]
    fn windowing_keeps_short_clips_one_shot_and_overlaps_long_recordings_with_cap() {
        // 12 s sample -> single one-shot clip.
        let short = vec![0.1_f32; 12 * TARGET_SAMPLE_RATE as usize];
        let one = window_pcm_16k(&short);
        assert_eq!(one.len(), 1);
        assert_eq!((one[0].start_ms, one[0].end_ms), (0, 12_000));

        // 30 s boundary -> still a single clip.
        let boundary = vec![0.1_f32; ONE_SHOT_MAX_SAMPLES];
        let exact = window_pcm_16k(&boundary);
        assert_eq!(exact.len(), 1);
        assert_eq!((exact[0].start_ms, exact[0].end_ms), (0, 30_000));

        // 65 s recording -> 3 overlapping windows: [0..25s], [20..45s], [40..65s].
        let long = vec![0.1_f32; 65 * TARGET_SAMPLE_RATE as usize];
        let segs = window_pcm_16k(&long);
        let spans: Vec<(u64, u64)> = segs.iter().map(|w| (w.start_ms, w.end_ms)).collect();
        assert_eq!(spans, [(0, 25_000), (20_000, 45_000), (40_000, 65_000)]);

        // 15-minute runaway recording -> cleanly capped at MAX_AUDIO_WINDOWS.
        let huge = vec![0.1_f32; 900 * TARGET_SAMPLE_RATE as usize];
        let capped = window_pcm_16k(&huge);
        assert_eq!(capped.len(), MAX_AUDIO_WINDOWS);
        assert_eq!(capped[0].start_ms, 0);
        assert_eq!(capped[MAX_AUDIO_WINDOWS - 1].start_ms, 460_000);
    }

    #[test]
    fn decodes_stereo_48k_wav_directly_to_16k_mono_with_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("Bass_124bpm_Fm.wav");
        let frames = 48_000_usize;
        let mut stereo_i16 = Vec::with_capacity(frames * 2);
        for i in 0..frames {
            #[expect(clippy::cast_precision_loss, reason = "test tone")]
            let t = i as f32 / 48_000.0;
            #[expect(clippy::cast_possible_truncation, reason = "bounded i16")]
            let s = ((2.0 * PI * 220.0 * t).sin() * 16_000.0) as i16;
            stereo_i16.push(s);
            stereo_i16.push(s);
        }
        write_test_wav(&path, 48_000, 2, &stereo_i16, Some(124.0), None).unwrap();

        let file = File::open(&path).unwrap();
        let (meta, pcm_16k) = decode_mono_16k_from_file(file, &path).unwrap();
        assert_eq!(meta.bpm, Some(124));
        assert_eq!(meta.musical_key.as_deref(), Some("Fm"));
        assert!(meta.fts_text().contains("124bpm"));
        assert!((pcm_16k.len().cast_signed() - 16_000_isize).abs() <= 16);
    }
}

//! Cached waveform thumbnail renderer backed by the M3 persistent [`DiskCache`].
//!
//! Renders crisp dual-layer (peak + RMS) translucent waveform bars onto a
//! transparent BGRA8 canvas so tiles blend natively on both light and dark
//! surfaces, and persists them in `DiskCache` (lossless fast PNG) so revisiting
//! a sample library loads thumbnails in `<1 ms` without re-decoding audio.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use gpui_kit::RenderImage;

use super::decode::{
    AudioMetadata, WaveformPeaks, decode_waveform_peaks_streaming, probe_audio_metadata,
};
use crate::stage::gallery::disk_cache::{
    CachedFrame, DiskCache, EntryKind, bucket_px, decode_fitted, fit_bgra_to_image,
};
use crate::stage::load::Stamp;

/// Number of vertical bars rendered in a gallery waveform thumbnail.
const THUMB_BINS: usize = 72;

pub(crate) fn waveform_thumbnail_cached(
    path: &Path,
    stamp: Stamp,
    fit: (u32, u32),
    cache: Option<&DiskCache>,
    stop: &AtomicBool,
) -> Option<(Arc<RenderImage>, AudioMetadata)> {
    if let Some(cache) = cache
        && let Some((duration_ms, image)) =
            cache.read_entry(path, stamp, fit, EntryKind::Waveform, |bytes| {
                let (duration, frame) = bytes.split_first_chunk::<8>()?;
                let (image, _) = decode_fitted(frame, fit)?;
                Some((u64::from_le_bytes(*duration), image))
            })
    {
        let meta = AudioMetadata {
            duration_ms,
            ..probe_audio_metadata(path).unwrap_or_default()
        };
        return Some((image, meta));
    }

    let (metadata, peaks) = decode_waveform_peaks_streaming(path, THUMB_BINS, stop).ok()?;
    let bucket = bucket_px(fit).clamp(128, 384);
    let width = bucket;
    let height = (bucket * 3 / 4).max(64);
    let bgra = render_waveform_bgra(&peaks, width, height);

    let frame = CachedFrame {
        width,
        height,
        whole: true,
        bgra: &bgra,
    };
    if let Some(cache) = cache
        && let Some(frame) = frame.encode()
    {
        let entry = [&metadata.duration_ms.to_le_bytes()[..], &frame].concat();
        cache.store_entry(path, stamp, fit, EntryKind::Waveform, &entry);
    }

    let (image, _) = fit_bgra_to_image(width, height, true, bgra, fit)?;
    Some((image, metadata))
}

/// Renders mirrored peak (soft outer envelope) + RMS (vivid inner core)
/// waveform bars on a transparent BGRA8 buffer.
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss,
    reason = "bounded pixel coordinates inside a <= 384x288 thumbnail canvas"
)]
fn render_waveform_bgra(peaks: &WaveformPeaks, width: u32, height: u32) -> Vec<u8> {
    let w = width as usize;
    let h = height as usize;
    let mut bgra = vec![0u8; w * h * 4];
    if peaks.buckets.is_empty() || w < 16 || h < 16 {
        return bgra;
    }

    let pad_x = (w / 14).max(6);
    let pad_y = (h / 7).max(6);
    let draw_w = w.saturating_sub(pad_x * 2).max(1);
    let draw_h = h.saturating_sub(pad_y * 2).max(1);
    let mid_y = h / 2;
    let half_h = (draw_h / 2).max(2) as f32;

    for x in pad_x..(pad_x + draw_w) {
        blend_pixel(
            &mut bgra,
            w,
            x,
            mid_y,
            crate::theme::AUDIO_THUMB_BASELINE_BGRA,
        );
    }

    // Normalize subtly against the track's own max peak so quiet samples still
    // produce readable silhouettes without clipping full-scale drums.
    let max_peak = peaks
        .buckets
        .iter()
        .map(|(p, _)| *p)
        .fold(0.0_f32, f32::max);
    let norm = if max_peak > 0.02 && max_peak < 0.85 {
        0.85 / max_peak
    } else {
        1.0
    };

    let n = peaks.buckets.len();
    let stride = draw_w as f32 / n as f32;
    let bar_w = (stride * 0.64).round().max(1.0) as usize;

    let peak_bgra = crate::theme::AUDIO_THUMB_PEAK_BGRA;
    let rms_bgra = crate::theme::AUDIO_THUMB_RMS_BGRA;

    for (i, &(peak, rms)) in peaks.buckets.iter().enumerate() {
        let x0 = pad_x + (i as f32 * stride).round() as usize;
        let x1 = (x0 + bar_w).min(pad_x + draw_w);

        let p_norm = (peak * norm).clamp(0.0, 1.0);
        let r_norm = (rms * norm).clamp(0.0, p_norm);

        let p_half = (p_norm.powf(0.85) * half_h).round().max(1.0) as usize;
        let r_half = (r_norm.powf(0.85) * half_h).round().max(1.0) as usize;

        let py0 = mid_y.saturating_sub(p_half).max(pad_y);
        let py1 = (mid_y + p_half).min(h - pad_y);
        let ry0 = mid_y.saturating_sub(r_half).max(pad_y);
        let ry1 = (mid_y + r_half).min(h - pad_y);

        for x in x0..x1 {
            for y in py0..=py1 {
                blend_pixel(&mut bgra, w, x, y, peak_bgra);
            }
            for y in ry0..=ry1 {
                blend_pixel(&mut bgra, w, x, y, rms_bgra);
            }
        }
    }
    bgra
}

fn blend_pixel(buf: &mut [u8], stride_px: usize, x: usize, y: usize, bgra: [u8; 4]) {
    let idx = (y * stride_px + x) * 4;
    if let Some(px) = buf.get_mut(idx..idx + 4) {
        px.copy_from_slice(&bgra);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::decode::write_test_wav;
    use std::f32::consts::PI;

    #[test]
    fn renders_and_caches_waveform_thumbnail_in_disk_cache() {
        let dir = tempfile::tempdir().unwrap();
        let cache_dir = tempfile::tempdir().unwrap();
        let cache = DiskCache::new(cache_dir.path().to_path_buf());
        let wav = dir.path().join("snare_124bpm_Dm.wav");
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_precision_loss,
            reason = "test tone"
        )]
        let pcm: Vec<i16> = (0..16_000)
            .map(|i| ((2.0 * PI * 220.0 * i as f32 / 16_000.0).sin() * 24_000.0) as i16)
            .collect();
        write_test_wav(&wav, 16_000, 1, &pcm, None, None).unwrap();
        let stamp = crate::stage::load::stamp(&wav).unwrap();

        let stop = AtomicBool::new(false);
        let (img1, meta1) =
            waveform_thumbnail_cached(&wav, stamp, (170, 120), Some(&cache), &stop).unwrap();
        assert_eq!(meta1.duration_ms, 1000);
        assert_eq!(meta1.bpm, Some(124));
        assert_eq!(meta1.musical_key.as_deref(), Some("Dm"));
        assert!(img1.size(0).width.0 > 0);

        let (img2, meta2) =
            waveform_thumbnail_cached(&wav, stamp, (170, 120), Some(&cache), &stop).unwrap();
        assert_eq!(meta2.duration_ms, 1000);
        assert_eq!(img2.size(0), img1.size(0));

        let video = dir.path().join("no_length.mkv");
        let pictures = [0, 1_500].map(|ms| (ms, image::RgbImage::new(16, 16)));
        crate::video::decode::write_test_mkv(&video, &pictures, Some(&pcm)).unwrap();
        let stamp_of_video = crate::stage::load::stamp(&video).unwrap();
        for read in ["decoded", "cached"] {
            let (_, meta) =
                waveform_thumbnail_cached(&video, stamp_of_video, (170, 120), Some(&cache), &stop)
                    .unwrap();
            assert_eq!(meta.duration_ms, 1000, "{read}");
        }

        let cancelled = AtomicBool::new(true);
        assert!(waveform_thumbnail_cached(&wav, stamp, (170, 120), None, &cancelled).is_none());
    }
}

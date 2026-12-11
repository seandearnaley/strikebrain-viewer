//! Persistent disk-cached video poster & contact-strip thumbnail generator
//! (`ENG-17`). Stores 1..=6 evenly sampled keyframes inside the shared M3
//! [`DiskCache`] so folder grids and search results open instantaneously and
//! hover-scrub smoothly at 60–120 fps.

use std::path::Path;
use std::sync::Arc;

use gpui_kit::RenderImage;

use super::decode::{extract_sampled_frames, probe_video_metadata};
use crate::stage::gallery::disk_cache::{CachedFrame, DiskCache, bucket_px, fit_bgra_to_image};
use crate::stage::load::Stamp;

/// Number of keyframes cached in each video's hover-scrubbing contact strip.
pub(crate) const CONTACT_FRAMES: usize = 6;

/// Cached video thumbnail strip ready for tile rendering & horizontal scrubbing.
#[derive(Clone)]
pub(crate) struct VideoStrip {
    pub(crate) frames: Vec<Arc<RenderImage>>,
    pub(crate) duration_ms: u64,
}

/// Loads (or generates and caches) a video's poster frame + contact strip in
/// `disk_cache`, returning `None` if no frames could be decoded.
pub(crate) fn video_contact_strip_cached(
    path: &Path,
    stamp: Stamp,
    fit: (u32, u32),
    disk_cache: Option<&DiskCache>,
) -> Option<VideoStrip> {
    // Fast path: check slot 1..=CONTACT_FRAMES in the persistent disk cache.
    if let Some(cache) = disk_cache
        && let Some((poster, _)) = cache.get_slot(path, stamp, fit, 1)
    {
        let mut frames = Vec::with_capacity(CONTACT_FRAMES);
        frames.push(poster);
        for slot in 2..=u8::try_from(CONTACT_FRAMES).expect("CONTACT_FRAMES <= 255") {
            if let Some((img, _)) = cache.get_slot(path, stamp, fit, slot) {
                frames.push(img);
            } else {
                break;
            }
        }
        return Some(VideoStrip {
            frames,
            duration_ms: probe_video_metadata(path).map_or(0, |m| m.duration_ms),
        });
    }

    // Store frames at bucket resolution so a later, larger tile can reuse them.
    let max_dim = bucket_px(fit).max(160);
    let (decoded_meta, sampled) = extract_sampled_frames(path, CONTACT_FRAMES, max_dim).ok()?;
    if sampled.is_empty() {
        return None;
    }

    let mut frames = Vec::with_capacity(sampled.len());
    for (idx, frame) in sampled.into_iter().enumerate() {
        let (w, h) = frame.image.dimensions();
        let mut bgra = Vec::with_capacity((w as usize) * (h as usize) * 4);
        for p in frame.image.pixels() {
            bgra.extend_from_slice(&[p[2], p[1], p[0], 255]);
        }
        if let Some(cache) = disk_cache
            && let Ok(slot) = u8::try_from(idx + 1)
        {
            cache.put_slot(
                path,
                stamp,
                fit,
                slot,
                CachedFrame {
                    width: w,
                    height: h,
                    whole: false,
                    bgra: &bgra,
                },
            );
        }
        let (image, _) = fit_bgra_to_image(w, h, false, bgra, fit)?;
        frames.push(image);
    }

    Some(VideoStrip {
        frames,
        duration_ms: decoded_meta.duration_ms,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stage::load;
    use crate::video::decode::write_test_mkv;
    use image::{Rgb, RgbImage};

    #[test]
    fn resized_strip_uses_the_full_cache_bucket() {
        let dir = tempfile::tempdir().unwrap();
        let cache = DiskCache::new(dir.path().join("thumbs"));
        let path = dir.path().join("wide.mkv");
        write_test_mkv(&path, &[(0, RgbImage::new(400, 200))], None).unwrap();
        let stamp = load::stamp(&path).unwrap();
        for width in [195, 250, 195] {
            let strip =
                video_contact_strip_cached(&path, stamp, (width, 160), Some(&cache)).unwrap();
            assert_eq!(
                strip.frames[0].size(0).width.0,
                i32::try_from(width).unwrap()
            );
        }
    }

    #[test]
    fn caches_and_reloads_video_contact_strip_frames_from_disk() {
        let dir = tempfile::tempdir().unwrap();
        let cache_dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("demo.mkv");
        let frames = vec![
            (0, RgbImage::from_pixel(120, 80, Rgb([240, 40, 40]))),
            (500, RgbImage::from_pixel(120, 80, Rgb([40, 220, 40]))),
            (1_000, RgbImage::from_pixel(120, 80, Rgb([40, 60, 240]))),
            (1_500, RgbImage::from_pixel(120, 80, Rgb([230, 230, 40]))),
        ];
        write_test_mkv(&path, &frames, None).unwrap();
        let stamp = load::stamp(&path).unwrap();
        let cache = DiskCache::new(cache_dir.path().to_path_buf());

        let first = video_contact_strip_cached(&path, stamp, (240, 180), Some(&cache)).unwrap();
        assert_eq!(first.frames.len(), 4);
        assert_eq!(first.duration_ms, 2_000);

        // Second call hits the persistent disk cache directly.
        let cached = video_contact_strip_cached(&path, stamp, (240, 180), Some(&cache)).unwrap();
        assert_eq!(cached.frames.len(), 4);
        assert_eq!(cached.duration_ms, 2_000);
    }
}

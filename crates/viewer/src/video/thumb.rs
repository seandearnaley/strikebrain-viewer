//! Persistent disk-cached video poster & contact-strip thumbnail generator
//! (`ENG-17`). Stores 1..=6 evenly sampled keyframes inside the shared M3
//! [`DiskCache`] so folder grids and search results open instantaneously and
//! hover-scrub smoothly at 60–120 fps.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use gpui_kit::RenderImage;

use super::decode::extract_sampled_frames;
use crate::stage::gallery::disk_cache::{
    CachedFrame, DiskCache, EntryKind, bucket_px, decode_fitted, fit_bgra_to_image, fnv1a_32,
};
use crate::stage::load::Stamp;

/// Number of keyframes cached in each video's hover-scrubbing contact strip.
pub(crate) const CONTACT_FRAMES: usize = 6;

/// Cached video thumbnail strip ready for tile rendering & horizontal scrubbing.
#[derive(Clone)]
pub(crate) struct VideoStrip {
    pub(crate) frames: Vec<Arc<RenderImage>>,
    pub(crate) duration_ms: u64,
}

/// Loads (or generates and caches) only the poster frame of a video while still
/// populating the full contact strip in `disk_cache` for instant hover scrub.
pub(crate) fn video_poster_cached(
    path: &Path,
    stamp: Stamp,
    fit: (u32, u32),
    disk_cache: Option<&DiskCache>,
    stop: &AtomicBool,
) -> Option<VideoStrip> {
    load_video_strip(path, stamp, fit, disk_cache, stop, true)
}

/// Loads (or generates and caches) a video's poster frame + contact strip in
/// `disk_cache`, returning `None` if no frames could be decoded.
pub(crate) fn video_contact_strip_cached(
    path: &Path,
    stamp: Stamp,
    fit: (u32, u32),
    disk_cache: Option<&DiskCache>,
    stop: &AtomicBool,
) -> Option<VideoStrip> {
    load_video_strip(path, stamp, fit, disk_cache, stop, false)
}

fn load_video_strip(
    path: &Path,
    stamp: Stamp,
    fit: (u32, u32),
    disk_cache: Option<&DiskCache>,
    stop: &AtomicBool,
    poster_only: bool,
) -> Option<VideoStrip> {
    if let Some(strip) = disk_cache.and_then(|cache| {
        cache.read_entry(path, stamp, fit, EntryKind::VideoStrip, |bytes| {
            if poster_only {
                decode_poster(bytes, fit)
            } else {
                decode_strip(bytes, fit)
            }
        })
    }) {
        return Some(strip);
    }

    let max_dim = bucket_px(fit).max(160);
    let (decoded_meta, sampled) =
        extract_sampled_frames(path, CONTACT_FRAMES, max_dim, stop).ok()?;
    if sampled.is_empty() || sampled.len() > CONTACT_FRAMES {
        return None;
    }

    let mut frames = Vec::with_capacity(if poster_only { 1 } else { sampled.len() });
    let mut encoded = disk_cache.map(|_| {
        let mut bytes = decoded_meta.duration_ms.to_le_bytes().to_vec();
        bytes.push(u8::try_from(sampled.len()).expect("at most six frames"));
        bytes
    });
    for (idx, frame) in sampled.into_iter().enumerate() {
        if stop.load(Ordering::Relaxed) {
            return None;
        }
        let (w, h) = frame.image.dimensions();
        let mut bgra = Vec::with_capacity((w as usize) * (h as usize) * 4);
        for p in frame.image.pixels() {
            bgra.extend_from_slice(&[p[2], p[1], p[0], 255]);
        }
        if let Some(bytes) = &mut encoded {
            let payload = CachedFrame {
                width: w,
                height: h,
                whole: false,
                bgra: &bgra,
            }
            .encode()?;
            bytes.extend_from_slice(&u32::try_from(payload.len()).ok()?.to_le_bytes());
            bytes.extend_from_slice(&payload);
        }
        if !poster_only || idx == 0 {
            let (image, _) = fit_bgra_to_image(w, h, false, bgra, fit)?;
            frames.push(image);
        }
    }

    if let (Some(cache), Some(mut bytes)) = (disk_cache, encoded) {
        bytes.extend_from_slice(&fnv1a_32(&bytes).to_le_bytes());
        cache.store_entry(path, stamp, fit, EntryKind::VideoStrip, &bytes);
    }
    Some(VideoStrip {
        frames,
        duration_ms: decoded_meta.duration_ms,
    })
}

fn decode_poster(bytes: &[u8], fit: (u32, u32)) -> Option<VideoStrip> {
    let (body, checksum) = bytes.split_last_chunk::<4>()?;
    if fnv1a_32(body) != u32::from_le_bytes(*checksum) {
        return None;
    }
    let (duration, body) = body.split_first_chunk::<8>()?;
    let (&count, remaining) = body.split_first()?;
    let count = usize::from(count);
    if !(1..=CONTACT_FRAMES).contains(&count) {
        return None;
    }
    let (first_len, rest) = remaining.split_first_chunk::<4>()?;
    let (first_frame, mut tail) = rest.split_at_checked(u32::from_le_bytes(*first_len) as usize)?;
    for _ in 1..count {
        let (len, rest) = tail.split_first_chunk::<4>()?;
        let (_, next) = rest.split_at_checked(u32::from_le_bytes(*len) as usize)?;
        tail = next;
    }
    if !tail.is_empty() {
        return None;
    }
    let (poster, _) = decode_fitted(first_frame, fit)?;
    Some(VideoStrip {
        frames: vec![poster],
        duration_ms: u64::from_le_bytes(*duration),
    })
}

fn decode_strip(bytes: &[u8], fit: (u32, u32)) -> Option<VideoStrip> {
    let (body, checksum) = bytes.split_last_chunk::<4>()?;
    if fnv1a_32(body) != u32::from_le_bytes(*checksum) {
        return None;
    }
    let (duration, body) = body.split_first_chunk::<8>()?;
    let (&count, mut remaining) = body.split_first()?;
    let count = usize::from(count);
    if !(1..=CONTACT_FRAMES).contains(&count) {
        return None;
    }
    let mut frames = Vec::with_capacity(count);
    for _ in 0..count {
        let (len, rest) = remaining.split_first_chunk::<4>()?;
        let (frame, tail) = rest.split_at_checked(u32::from_le_bytes(*len) as usize)?;
        frames.push(decode_fitted(frame, fit)?.0);
        remaining = tail;
    }
    remaining.is_empty().then_some(VideoStrip {
        frames,
        duration_ms: u64::from_le_bytes(*duration),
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
            let strip = video_contact_strip_cached(
                &path,
                stamp,
                (width, 160),
                Some(&cache),
                &AtomicBool::new(false),
            )
            .unwrap();
            assert_eq!(
                strip.frames[0].size(0).width.0,
                i32::try_from(width).unwrap()
            );
        }
    }

    #[test]
    fn incomplete_or_corrupt_strips_are_rebuilt_as_one_entry() {
        use std::fs;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("thumbs");
        let cache = DiskCache::new(root.clone());
        let path = dir.path().join("short.mkv");
        let clip = [
            (0, RgbImage::new(48, 32)),
            (500, RgbImage::new(48, 32)),
            (1000, RgbImage::new(48, 32)),
        ];
        write_test_mkv(&path, &clip, None).unwrap();
        let stamp = load::stamp(&path).unwrap();
        let fit = (200, 150);
        let read = || {
            video_contact_strip_cached(&path, stamp, fit, Some(&cache), &AtomicBool::new(false))
                .unwrap()
        };
        assert_eq!(read().frames.len(), 3);
        let entries: Vec<_> = fs::read_dir(&root)
            .unwrap()
            .flat_map(|dir| fs::read_dir(dir.unwrap().path()).unwrap())
            .map(|e| e.unwrap().path())
            .collect();
        assert_eq!(entries.len(), 1);
        let entry = &entries[0];
        let complete = fs::read(entry).unwrap();
        let frame_len = 4 + u32::from_le_bytes(complete[9..13].try_into().unwrap()) as usize;
        // Simulate a missing middle or final frame even with a valid checksum.
        for index in [1, 2] {
            let mut bytes = complete[..complete.len() - 4].to_vec();
            let start = 9 + index * frame_len;
            bytes.drain(start..start + frame_len);
            bytes.extend_from_slice(&fnv1a_32(&bytes).to_le_bytes());
            fs::write(entry, bytes).unwrap();
            assert_eq!(read().frames.len(), 3);
            assert_eq!(fs::read(entry).unwrap(), complete);
        }
        let mut corrupt = complete.clone();
        corrupt[0] ^= 1;
        for damaged in [&complete[..12], &corrupt] {
            fs::write(entry, damaged).unwrap();
            assert_eq!(read().frames.len(), 3);
            assert_eq!(fs::read(entry).unwrap(), complete);
        }
        // Eviction cannot leave an apparently valid poster behind.
        DiskCache::with_budget(root, complete.len() as u64 - 1).evict_if_needed();
        assert!(!entry.exists());
        assert_eq!(read().frames.len(), 3);
    }

    #[test]
    fn caches_and_reloads_video_contact_strip_frames_from_disk() {
        let dir = tempfile::tempdir().unwrap();
        let cache_dir = tempfile::tempdir().unwrap();
        let path = explorer::canonical(dir.path()).unwrap().join("demo.mkv");
        let frames = vec![
            (0, RgbImage::from_pixel(120, 80, Rgb([240, 40, 40]))),
            (500, RgbImage::from_pixel(120, 80, Rgb([40, 220, 40]))),
            (1_000, RgbImage::from_pixel(120, 80, Rgb([40, 60, 240]))),
            (1_500, RgbImage::from_pixel(120, 80, Rgb([230, 230, 40]))),
        ];
        write_test_mkv(&path, &frames, None).unwrap();
        let stamp = load::stamp(&path).unwrap();
        let cache = DiskCache::new(cache_dir.path().to_path_buf());

        let first = video_contact_strip_cached(
            &path,
            stamp,
            (240, 180),
            Some(&cache),
            &AtomicBool::new(false),
        )
        .unwrap();
        assert_eq!(first.frames.len(), 4);
        assert_eq!(first.duration_ms, 2_000);

        // Keep the original stamp but remove the source so that a warm
        // lookup must supply both the short strip and duration from disk.
        std::fs::remove_file(&path).unwrap();
        let cached = video_contact_strip_cached(
            &path,
            stamp,
            (240, 180),
            Some(&cache),
            &AtomicBool::new(false),
        )
        .unwrap();
        assert_eq!(cached.frames.len(), 4);
        assert_eq!(cached.duration_ms, 2_000);

        let poster = video_poster_cached(
            &path,
            stamp,
            (240, 180),
            Some(&cache),
            &AtomicBool::new(false),
        )
        .unwrap();
        assert_eq!(poster.frames.len(), 1);
        assert_eq!(poster.duration_ms, 2_000);
    }
}

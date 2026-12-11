//! Persistent bounded LRU disk thumbnail cache shared across Stage Folder,
//! Checked Gallery, and Stage Search grids.
//!
//! Entries are keyed by `SHA-256(canonical_path, file_size, mtime_nanos,
//! bucket_px)` and stored inside a compact `SBT1` envelope with a payload
//! checksum:
//! - Tiny thumbnails (`<= 64×64` px) stay as raw BGRA8 (zero decode latency,
//!   lossless).
//! - Larger opaque thumbnails are compressed as Q85 JPEG (~15–25 KB each, so a
//!   512 MB cap holds ~20,000+ photo thumbnails while decoding in <1 ms).
//! - Larger transparent thumbnails are compressed as fast PNG (lossless alpha).

use std::fs::{self, File};
use std::io::{self, Cursor, Write as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

use fast_image_resize::images::Image;
use fast_image_resize::{FilterType, PixelType, ResizeAlg, ResizeOptions, Resizer};
use gpui_kit::RenderImage;
use image::codecs::jpeg::JpegEncoder;
use image::codecs::png::{CompressionType, FilterType as PngFilterType, PngEncoder};
use image::{ExtendedColorType, Frame, ImageEncoder as _, ImageFormat, RgbaImage};
use sha2::{Digest as _, Sha256};

use super::super::load::Stamp;

/// Default bounded disk budget for cached thumbnails: 512 MB.
pub(crate) const DEFAULT_MAX_BYTES: u64 = 512 * 1024 * 1024;

/// File format magic (`Strikebrain Thumbnail v1`).
const MAGIC: &[u8; 4] = b"SBT1";

/// Fixed binary header size: magic (4) + width (4) + height (4) + flags (1) +
/// reserved (3) + checksum (4).
const HEADER_LEN: usize = 20;

/// Bit 0 of `flags`: the cached thumbnail is already the image's natural size.
const FLAG_WHOLE: u8 = 0x01;

/// Bits 1..=2 of `flags`: payload encoding format.
const ENCODING_MASK: u8 = 0x06;
const ENCODING_RAW_BGRA: u8 = 0x00;
const ENCODING_JPEG: u8 = 0x02;
const ENCODING_PNG: u8 = 0x04;

/// Threshold (pixel count) at or below which raw BGRA8 is stored uncompressed.
const RAW_PIXEL_THRESHOLD: usize = 64 * 64;

/// Quality for cached opaque JPEG thumbnails.
const CACHE_JPEG_QUALITY: u8 = 85;

/// Only touch a hit file's mtime for LRU tracking if it is at least this old,
/// avoiding redundant metadata writes during repeated scrolling.
const TOUCH_INTERVAL: Duration = Duration::from_secs(60);

/// Temp files older than this are treated as abandoned by a crashed writer and
/// pruned during bounded eviction sweeps.
const STALE_TMP_AGE: Duration = Duration::from_secs(300);

/// Run bounded eviction check every N writes under normal budgets.
const EVICT_CADENCE: u64 = 64;

/// Target fill watermark after LRU eviction (90% of cap) so eviction does not
/// thrash on every subsequent write.
const EVICT_WATERMARK_NUM: u64 = 9;
const EVICT_WATERMARK_DEN: u64 = 10;

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Rendered BGRA8 thumbnail frame to store in [`DiskCache`].
#[derive(Clone, Copy)]
pub(crate) struct CachedFrame<'a> {
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) whole: bool,
    pub(crate) bgra: &'a [u8],
}

struct EvictGuard<'a>(&'a AtomicBool);

impl Drop for EvictGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// Persistent LRU-evicted disk cache for rendered thumbnails.
pub(crate) struct DiskCache {
    dir: PathBuf,
    max_bytes: u64,
    writes: AtomicU64,
    evicting: AtomicBool,
}

impl std::fmt::Debug for DiskCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DiskCache")
            .field("dir", &self.dir)
            .field("max_bytes", &self.max_bytes)
            .finish_non_exhaustive()
    }
}

/// Platform default thumbnail cache directory (`<cache_dir>/thumbnails`).
pub(crate) fn default_dir() -> Option<PathBuf> {
    Some(
        crate::persist::project_dirs()?
            .cache_dir()
            .join("thumbnails"),
    )
}

/// Quantizes `fit` into clean 64 px target buckets so minor window resizes
/// share cached entries cleanly.
pub(crate) fn bucket_px(fit: (u32, u32)) -> u32 {
    fit.0.max(fit.1).max(1).div_ceil(64).saturating_mul(64)
}

/// Computes the proportional size inside `fit`, never upscaling and keeping at
/// least 1×1.
pub(crate) fn fit_dimensions(width: u32, height: u32, fit: (u32, u32)) -> (u32, u32) {
    if width == 0 || height == 0 || fit.0 == 0 || fit.1 == 0 {
        return (width.max(1), height.max(1));
    }
    if width <= fit.0 && height <= fit.1 {
        return (width, height);
    }
    let scale = (f64::from(fit.0) / f64::from(width)).min(f64::from(fit.1) / f64::from(height));
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "scale is in (0, 1] so scaled dimensions stay within u32 range"
    )]
    let w = (f64::from(width) * scale).round().max(1.0) as u32;
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "scale is in (0, 1] so scaled dimensions stay within u32 range"
    )]
    let h = (f64::from(height) * scale).round().max(1.0) as u32;
    (w.min(fit.0), h.min(fit.1))
}

impl DiskCache {
    /// Opens a thumbnail disk cache rooted at `dir` with the default 512 MB cap.
    pub(crate) fn new(dir: PathBuf) -> Self {
        Self::with_budget(dir, DEFAULT_MAX_BYTES)
    }

    /// Opens a thumbnail disk cache with an explicit byte budget.
    pub(crate) fn with_budget(dir: PathBuf, max_bytes: u64) -> Self {
        Self {
            dir,
            max_bytes,
            writes: AtomicU64::new(0),
            evicting: AtomicBool::new(false),
        }
    }

    /// Looks up a cached thumbnail for `(path, stamp, fit)`.
    ///
    /// Deletes and ignores corrupt or truncated cache files automatically so
    /// the caller regenerates cleanly.
    pub(crate) fn get(
        &self,
        path: &Path,
        stamp: Stamp,
        fit: (u32, u32),
    ) -> Option<(Arc<RenderImage>, bool)> {
        self.get_slot(path, stamp, fit, 0)
    }

    /// Looks up a cached thumbnail slot (`0` = primary, `1..=N` = video contact
    /// strip frames) for `(path, stamp, fit)`.
    pub(crate) fn get_slot(
        &self,
        path: &Path,
        stamp: Stamp,
        fit: (u32, u32),
        slot: u8,
    ) -> Option<(Arc<RenderImage>, bool)> {
        let entry_path = self.entry_path(path, stamp, fit, slot)?;
        let bytes = fs::read(&entry_path).ok()?;
        let Some((width, height, whole, pixels)) = decode_entry(&bytes) else {
            let _removed = fs::remove_file(&entry_path);
            return None;
        };
        touch_lru(&entry_path);
        fit_bgra_to_image(width, height, whole, pixels, fit)
    }

    /// Persists one rendered BGRA8 thumbnail atomically and triggers bounded
    /// LRU eviction when the cache approaches or exceeds `max_bytes`.
    pub(crate) fn put(&self, path: &Path, stamp: Stamp, fit: (u32, u32), frame: CachedFrame<'_>) {
        self.put_slot(path, stamp, fit, 0, frame);
    }

    /// Persists one rendered BGRA8 thumbnail for a specific slot (`0` = primary,
    /// `1..=N` = video contact strip frames).
    pub(crate) fn put_slot(
        &self,
        path: &Path,
        stamp: Stamp,
        fit: (u32, u32),
        slot: u8,
        frame: CachedFrame<'_>,
    ) {
        if self.max_bytes == 0 || frame.width == 0 || frame.height == 0 {
            return;
        }
        let Some(entry_path) = self.entry_path(path, stamp, fit, slot) else {
            return;
        };
        let expected_len = (frame.width as usize)
            .checked_mul(frame.height as usize)
            .and_then(|n| n.checked_mul(4));
        if expected_len != Some(frame.bgra.len()) {
            return;
        }
        let payload = encode_entry(frame.width, frame.height, frame.whole, frame.bgra);
        if payload.len() as u64 > self.max_bytes {
            return;
        }
        let Some(parent) = entry_path.parent() else {
            return;
        };
        if fs::create_dir_all(parent).is_err() {
            return;
        }
        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp = parent.join(format!(".tmp-{}-{seq}", std::process::id()));
        let written = File::create(&tmp).and_then(|mut file| {
            file.write_all(&payload)?;
            file.flush()
        });
        if written.is_err() || fs::rename(&tmp, &entry_path).is_err() {
            let _removed = fs::remove_file(&tmp);
            return;
        }
        // Check the budget on the very first write of every session (`writes == 0`)
        // as well as every `EVICT_CADENCE` writes so short sessions never let the
        // persistent cache grow unbounded across restarts.
        let writes = self.writes.fetch_add(1, Ordering::Relaxed);
        let small_budget = self.max_bytes <= 4 * 1024 * 1024;
        if small_budget || writes.is_multiple_of(EVICT_CADENCE) {
            self.evict_if_needed();
        }
    }

    /// Enforces `self.max_bytes` by removing the least-recently-used `.sbt`
    /// files until disk usage drops below the target watermark.
    pub(crate) fn evict_if_needed(&self) {
        if self
            .evicting
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            return;
        }
        let _guard = EvictGuard(&self.evicting);

        let mut entries = collect_entries(&self.dir, true);
        let mut total: u64 = entries.iter().map(|e| e.bytes).sum();
        if total <= self.max_bytes {
            return;
        }
        entries.sort_by_key(|e| e.modified);
        let target = if self.max_bytes <= 4 * 1024 * 1024 {
            self.max_bytes
        } else {
            self.max_bytes.saturating_mul(EVICT_WATERMARK_NUM) / EVICT_WATERMARK_DEN
        };
        for entry in entries {
            if total <= target {
                break;
            }
            if fs::remove_file(&entry.path).is_ok() {
                total = total.saturating_sub(entry.bytes);
            }
        }
    }

    fn entry_path(&self, path: &Path, stamp: Stamp, fit: (u32, u32), slot: u8) -> Option<PathBuf> {
        let modified_nanos = stamp.modified_nanos()?;
        let canonical = explorer::canonical(path).unwrap_or_else(|_| path.to_owned());
        let mut hasher = Sha256::new();
        hasher.update(canonical.as_os_str().as_encoded_bytes());
        hasher.update(b"\0");
        hasher.update(stamp.len().to_le_bytes());
        hasher.update(modified_nanos.to_le_bytes());
        hasher.update(bucket_px(fit).to_le_bytes());
        if slot > 0 {
            // Older video slots were fitted to the first tile in the bucket.
            hasher.update([0xFF, 2, slot]);
        }
        let digest = hex::encode(hasher.finalize());
        let shard = digest.get(..2)?;
        Some(self.dir.join(shard).join(format!("{digest}.sbt")))
    }
}

/// Downscales `pixels` (BGRA8) into `fit` if needed and wraps it in a GPUI
/// [`RenderImage`].
pub(crate) fn fit_bgra_to_image(
    width: u32,
    height: u32,
    whole: bool,
    mut pixels: Vec<u8>,
    fit: (u32, u32),
) -> Option<(Arc<RenderImage>, bool)> {
    let (final_w, final_h, final_whole) = if width <= fit.0 && height <= fit.1 {
        (width, height, whole)
    } else {
        let (dst_w, dst_h) = fit_dimensions(width, height, fit);
        pixels = resize_bgra(width, height, pixels, dst_w, dst_h)?;
        (dst_w, dst_h, false)
    };
    let rgba = RgbaImage::from_raw(final_w, final_h, pixels)?;
    Some((
        Arc::new(RenderImage::new(vec![Frame::new(rgba)])),
        final_whole,
    ))
}

struct DiskEntry {
    path: PathBuf,
    bytes: u64,
    modified: SystemTime,
}

fn collect_entries(dir: &Path, prune_stale_tmp: bool) -> Vec<DiskEntry> {
    let Ok(read_root) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let now = SystemTime::now();
    let mut entries = Vec::new();
    for item in read_root.flatten() {
        let path = item.path();
        if path.is_dir() {
            let Ok(shard) = fs::read_dir(&path) else {
                continue;
            };
            for file in shard.flatten() {
                let file_path = file.path();
                if file_path.extension().and_then(|e| e.to_str()) == Some("sbt") {
                    if let Ok(meta) = file.metadata()
                        && meta.is_file()
                    {
                        entries.push(DiskEntry {
                            path: file_path,
                            bytes: meta.len(),
                            modified: meta.modified().unwrap_or(SystemTime::UNIX_EPOCH),
                        });
                    }
                } else if prune_stale_tmp
                    && file_path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| n.starts_with(".tmp-"))
                    && let Ok(meta) = file.metadata()
                    && meta
                        .modified()
                        .ok()
                        .and_then(|m| now.duration_since(m).ok())
                        .is_some_and(|age| age >= STALE_TMP_AGE)
                {
                    let _removed = fs::remove_file(&file_path);
                }
            }
        }
    }
    entries
}

/// Returns total bytes currently used by cached thumbnails under `dir`.
pub(crate) fn disk_usage(dir: &Path) -> u64 {
    collect_entries(dir, false).iter().map(|e| e.bytes).sum()
}

/// Removes all cached thumbnail files and shard directories under `dir`.
pub(crate) fn clear(dir: &Path) -> io::Result<()> {
    if !dir.try_exists()? {
        return Ok(());
    }
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        let res = if path.is_dir() {
            fs::remove_dir_all(&path)
        } else {
            fs::remove_file(&path)
        };
        if let Err(err) = res
            && err.kind() != io::ErrorKind::NotFound
        {
            return Err(err);
        }
    }
    Ok(())
}

fn encode_entry(width: u32, height: u32, whole: bool, bgra: &[u8]) -> Vec<u8> {
    let pixel_count = (width as usize).saturating_mul(height as usize);
    let (encoding, payload_owned): (u8, Option<Vec<u8>>) = if pixel_count <= RAW_PIXEL_THRESHOLD {
        (ENCODING_RAW_BGRA, None)
    } else if bgra.as_chunks::<4>().0.iter().all(|px| px[3] == 255) {
        encode_jpeg_from_bgra(width, height, bgra)
            .map_or((ENCODING_RAW_BGRA, None), |buf| (ENCODING_JPEG, Some(buf)))
    } else {
        encode_png_from_bgra(width, height, bgra)
            .map_or((ENCODING_RAW_BGRA, None), |buf| (ENCODING_PNG, Some(buf)))
    };
    let payload = payload_owned.as_deref().unwrap_or(bgra);
    let flags = (u8::from(whole) * FLAG_WHOLE) | encoding;

    let mut out = Vec::with_capacity(HEADER_LEN + payload.len());
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&width.to_le_bytes());
    out.extend_from_slice(&height.to_le_bytes());
    out.push(flags);
    out.extend_from_slice(&[0; 3]);
    out.extend_from_slice(&fnv1a_32(payload).to_le_bytes());
    out.extend_from_slice(payload);
    out
}

fn encode_jpeg_from_bgra(width: u32, height: u32, bgra: &[u8]) -> Option<Vec<u8>> {
    let mut rgb = Vec::with_capacity(
        (width as usize)
            .checked_mul(height as usize)?
            .checked_mul(3)?,
    );
    for px in bgra.as_chunks::<4>().0 {
        rgb.extend_from_slice(&[px[2], px[1], px[0]]);
    }
    let mut out = Vec::new();
    JpegEncoder::new_with_quality(&mut out, CACHE_JPEG_QUALITY)
        .write_image(&rgb, width, height, ExtendedColorType::Rgb8)
        .ok()?;
    Some(out)
}

fn encode_png_from_bgra(width: u32, height: u32, bgra: &[u8]) -> Option<Vec<u8>> {
    let mut rgba = Vec::with_capacity(bgra.len());
    for px in bgra.as_chunks::<4>().0 {
        rgba.extend_from_slice(&[px[2], px[1], px[0], px[3]]);
    }
    let mut out = Vec::new();
    PngEncoder::new_with_quality(&mut out, CompressionType::Fast, PngFilterType::Sub)
        .write_image(&rgba, width, height, ExtendedColorType::Rgba8)
        .ok()?;
    Some(out)
}

fn decode_entry(bytes: &[u8]) -> Option<(u32, u32, bool, Vec<u8>)> {
    if bytes.len() < HEADER_LEN || bytes.get(..4) != Some(MAGIC.as_slice()) {
        return None;
    }
    let width = u32::from_le_bytes(bytes.get(4..8)?.try_into().ok()?);
    let height = u32::from_le_bytes(bytes.get(8..12)?.try_into().ok()?);
    if width == 0 || height == 0 {
        return None;
    }
    let flags = *bytes.get(12)?;
    let expected_checksum = u32::from_le_bytes(bytes.get(16..20)?.try_into().ok()?);
    let payload = bytes.get(HEADER_LEN..)?;
    if fnv1a_32(payload) != expected_checksum {
        return None;
    }
    let expected_len = (width as usize)
        .checked_mul(height as usize)?
        .checked_mul(4)?;
    let bgra = match flags & ENCODING_MASK {
        ENCODING_RAW_BGRA => {
            if payload.len() != expected_len {
                return None;
            }
            payload.to_vec()
        }
        ENCODING_JPEG => decode_jpeg_to_bgra(payload, width, height)?,
        ENCODING_PNG => decode_png_to_bgra(payload, width, height)?,
        _ => return None,
    };
    if bgra.len() != expected_len {
        return None;
    }
    Some((width, height, (flags & FLAG_WHOLE) != 0, bgra))
}

fn decode_jpeg_to_bgra(payload: &[u8], expected_w: u32, expected_h: u32) -> Option<Vec<u8>> {
    let mut decoder = jpeg_decoder::Decoder::new(Cursor::new(payload));
    let rgb = decoder.decode().ok()?;
    let info = decoder.info()?;
    if u32::from(info.width) != expected_w
        || u32::from(info.height) != expected_h
        || info.pixel_format != jpeg_decoder::PixelFormat::RGB24
    {
        return None;
    }
    let mut bgra = Vec::with_capacity(
        (expected_w as usize)
            .checked_mul(expected_h as usize)?
            .checked_mul(4)?,
    );
    for px in rgb.as_chunks::<3>().0 {
        bgra.extend_from_slice(&[px[2], px[1], px[0], 255]);
    }
    Some(bgra)
}

fn decode_png_to_bgra(payload: &[u8], expected_w: u32, expected_h: u32) -> Option<Vec<u8>> {
    let image = image::load_from_memory_with_format(payload, ImageFormat::Png).ok()?;
    if image.width() != expected_w || image.height() != expected_h {
        return None;
    }
    let mut rgba = image.into_rgba8().into_raw();
    for px in rgba.as_chunks_mut::<4>().0 {
        px.swap(0, 2);
    }
    Some(rgba)
}

fn fnv1a_32(bytes: &[u8]) -> u32 {
    let mut hash: u32 = 0x811c_9dc5;
    for &byte in bytes {
        hash ^= u32::from(byte);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    hash
}

fn touch_lru(path: &Path) {
    let Ok(meta) = fs::metadata(path) else {
        return;
    };
    let should_touch = meta
        .modified()
        .ok()
        .and_then(|m| SystemTime::now().duration_since(m).ok())
        .is_none_or(|age| age >= TOUCH_INTERVAL);
    if should_touch && let Ok(file) = fs::OpenOptions::new().write(true).open(path) {
        let _touched = file.set_modified(SystemTime::now());
    }
}

pub(crate) fn resize_bgra(
    src_w: u32,
    src_h: u32,
    src_pixels: Vec<u8>,
    dst_w: u32,
    dst_h: u32,
) -> Option<Vec<u8>> {
    let src = Image::from_vec_u8(src_w, src_h, src_pixels, PixelType::U8x4).ok()?;
    let mut dst = Image::new(dst_w, dst_h, PixelType::U8x4);
    let options = ResizeOptions::new()
        .resize_alg(ResizeAlg::Convolution(FilterType::Bilinear))
        .use_alpha(true);
    Resizer::new().resize(&src, &mut dst, &options).ok()?;
    Some(dst.into_vec())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::UNIX_EPOCH;

    #[test]
    fn cache_hit_and_mtime_or_size_invalidation() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = DiskCache::new(tmp.path().join("thumbs"));
        let source = tmp.path().join("photo.jpg");
        fs::write(&source, b"v1").unwrap();
        let meta_v1 = fs::metadata(&source).unwrap();
        let stamp_v1 = Stamp::of(&meta_v1);
        let bgra = vec![42u8; 64 * 48 * 4];

        assert!(cache.get(&source, stamp_v1, (128, 128)).is_none());
        cache.put(
            &source,
            stamp_v1,
            (128, 128),
            CachedFrame {
                width: 64,
                height: 48,
                whole: false,
                bgra: &bgra,
            },
        );

        let (img, whole) = cache.get(&source, stamp_v1, (128, 128)).unwrap();
        assert!(!whole);
        assert_eq!(img.size(0).width.0, 64);
        assert_eq!(img.size(0).height.0, 48);

        // Modifying the file invalidates the previous cache entry cleanly.
        fs::write(&source, b"version 2 longer").unwrap();
        let stamp_v2 = Stamp::of(&fs::metadata(&source).unwrap());
        assert!(cache.get(&source, stamp_v2, (128, 128)).is_none());

        // Clear removes all cached bytes.
        assert!(disk_usage(&cache.dir) > 0);
        clear(&cache.dir).unwrap();
        assert_eq!(disk_usage(&cache.dir), 0);
    }

    #[test]
    fn large_opaque_and_transparent_entries_compress_and_round_trip() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = DiskCache::new(tmp.path().join("thumbs"));

        // Large opaque thumbnail -> JPEG compressed, far smaller than raw 256*192*4 = 196 KB.
        let opaque = tmp.path().join("opaque.jpg");
        fs::write(&opaque, b"opaque").unwrap();
        let opaque_stamp = Stamp::of(&fs::metadata(&opaque).unwrap());
        let mut opaque_bgra = Vec::with_capacity(256 * 192 * 4);
        for y in 0..192u32 {
            for x in 0..256u32 {
                opaque_bgra.extend_from_slice(&[
                    u8::try_from(x).unwrap(),
                    u8::try_from(y).unwrap(),
                    180,
                    255,
                ]);
            }
        }
        cache.put(
            &opaque,
            opaque_stamp,
            (256, 192),
            CachedFrame {
                width: 256,
                height: 192,
                whole: false,
                bgra: &opaque_bgra,
            },
        );
        let opaque_entry = cache
            .entry_path(&opaque, opaque_stamp, (256, 192), 0)
            .unwrap();
        let compressed_size = fs::metadata(&opaque_entry).unwrap().len();
        assert!(
            compressed_size < 25_000,
            "opaque 256x192 JPEG cache entry should be compact, got {compressed_size} bytes"
        );
        let (img, whole) = cache.get(&opaque, opaque_stamp, (256, 192)).unwrap();
        assert!(!whole);
        assert_eq!((img.size(0).width.0, img.size(0).height.0), (256, 192));

        // Large transparent thumbnail -> PNG compressed, preserving exact alpha.
        let alpha = tmp.path().join("alpha.png");
        fs::write(&alpha, b"alpha").unwrap();
        let alpha_stamp = Stamp::of(&fs::metadata(&alpha).unwrap());
        let alpha_bgra = [20u8, 40, 200, 128].repeat(128 * 128);
        cache.put(
            &alpha,
            alpha_stamp,
            (128, 128),
            CachedFrame {
                width: 128,
                height: 128,
                whole: true,
                bgra: &alpha_bgra,
            },
        );
        let (alpha_img, alpha_whole) = cache.get(&alpha, alpha_stamp, (128, 128)).unwrap();
        assert!(alpha_whole);
        assert_eq!(&alpha_img.as_bytes(0).unwrap()[..4], [20, 40, 200, 128]);
    }

    #[test]
    fn corrupt_cache_file_is_deleted_and_returns_miss() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = DiskCache::new(tmp.path().join("thumbs"));
        let source = tmp.path().join("pic.png");
        fs::write(&source, b"img").unwrap();
        let stamp = Stamp::of(&fs::metadata(&source).unwrap());
        let bgra = vec![7u8; 16 * 16 * 4];

        cache.put(
            &source,
            stamp,
            (64, 64),
            CachedFrame {
                width: 16,
                height: 16,
                whole: true,
                bgra: &bgra,
            },
        );
        let path = cache.entry_path(&source, stamp, (64, 64), 0).unwrap();
        assert!(path.exists());

        // Corrupt a payload byte so checksum fails.
        let mut raw = fs::read(&path).unwrap();
        *raw.last_mut().unwrap() ^= 0xff;
        fs::write(&path, raw).unwrap();

        assert!(cache.get(&source, stamp, (64, 64)).is_none());
        assert!(!path.exists(), "corrupt cache entry must be removed");
    }

    #[test]
    fn lru_eviction_keeps_cache_bounded_and_preserves_newest_entries() {
        let tmp = tempfile::tempdir().unwrap();
        // Each 32x32 raw BGRA entry is 20 + 4096 = 4,116 bytes. Cap at 10,000 bytes -> holds at most 2.
        let cache = DiskCache::with_budget(tmp.path().join("thumbs"), 10_000);
        let bgra = vec![9u8; 32 * 32 * 4];
        let mut files = Vec::new();
        for i in 0..4 {
            let p = tmp.path().join(format!("img_{i}.png"));
            fs::write(&p, format!("data-{i}")).unwrap();
            let stamp = Stamp::of(&fs::metadata(&p).unwrap());
            cache.put(
                &p,
                stamp,
                (64, 64),
                CachedFrame {
                    width: 32,
                    height: 32,
                    whole: true,
                    bgra: &bgra,
                },
            );
            let entry = cache.entry_path(&p, stamp, (64, 64), 0).unwrap();
            // Assign deterministic ascending mtimes so img_0 and img_1 are oldest.
            if entry.exists() {
                File::options()
                    .write(true)
                    .open(&entry)
                    .unwrap()
                    .set_modified(UNIX_EPOCH + Duration::from_secs(1_700_000_000 + i * 100))
                    .unwrap();
            }
            files.push((p, stamp));
        }
        cache.evict_if_needed();
        assert!(disk_usage(&cache.dir) <= 10_000);
        assert!(cache.get(&files[0].0, files[0].1, (64, 64)).is_none());
        assert!(cache.get(&files[1].0, files[1].1, (64, 64)).is_none());
        assert!(cache.get(&files[2].0, files[2].1, (64, 64)).is_some());
        assert!(cache.get(&files[3].0, files[3].1, (64, 64)).is_some());
    }

    #[test]
    fn first_write_in_new_session_enforces_persistent_budget() {
        let tmp = tempfile::tempdir().unwrap();
        let cache_dir = tmp.path().join("thumbs");
        let shard = cache_dir.join("00");
        fs::create_dir_all(&shard).unwrap();
        // Seed 6 MB of older cached entries under a 5 MB (> 4 MB) normal budget so
        // `small_budget` is false and eviction depends on the session write counter.
        let budget = 5 * 1024 * 1024;
        let chunk = vec![0u8; 1024 * 1024];
        for i in 0..6u64 {
            let old = shard.join(format!("old_{i}.sbt"));
            fs::write(&old, &chunk).unwrap();
            File::options()
                .write(true)
                .open(&old)
                .unwrap()
                .set_modified(UNIX_EPOCH + Duration::from_secs(1_700_000_000 + i * 100))
                .unwrap();
        }
        assert!(disk_usage(&cache_dir) > budget);

        let cache = DiskCache::with_budget(cache_dir.clone(), budget);
        let p = tmp.path().join("fresh.png");
        fs::write(&p, b"fresh").unwrap();
        let stamp = Stamp::of(&fs::metadata(&p).unwrap());
        let bgra = vec![5u8; 16 * 16 * 4];
        cache.put(
            &p,
            stamp,
            (64, 64),
            CachedFrame {
                width: 16,
                height: 16,
                whole: true,
                bgra: &bgra,
            },
        );
        assert!(
            disk_usage(&cache_dir) <= budget,
            "first write in a new session must enforce the persistent byte budget"
        );
        assert!(cache.get(&p, stamp, (64, 64)).is_some());
    }
}

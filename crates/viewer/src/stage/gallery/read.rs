//! Reading one tile, on the background executor: the top of a text file,
//! or a picture decoded no larger than the tile at the display's scale.
//!
//! The checks are the stage's (`stage/load.rs`): only regular files, opened
//! without waiting; the engine's `viewer_for` on the first 8 KB; the
//! stage's size limits, so a tile shows what the file view would and a
//! file the file view cannot show is its kind's icon.
//!
//! JPEGs use a scaled decode when possible. Other raster images and
//! fallback JPEGs use the `image` crate. Pictures are scaled down to fit the box with its proportions kept, never
//! up, and turned as its EXIF orientation says (after scaling, so a turned
//! photo is never copied at full size). An animation keeps its first
//! frame. Anything the `image` crate does not know is tried as an SVG, as
//! GPUI does, drawn by GPUI's renderer at its own size, or at the box's
//! when that is smaller.
//!
//! A read the gallery no longer wants is told to stop: it looks before
//! reading a picture whole and before decoding it.

use std::fs;
use std::io::{self, Cursor, Read as _};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use explorer::{HEAD_LEN, Viewer, viewer_for};
use fast_image_resize::images::Image as FirImage;
use fast_image_resize::{FilterType, PixelType, ResizeAlg, ResizeOptions, Resizer};
use gpui_kit::{DevicePixels, RenderImage, SharedString, SvgRenderer, SvgSize, size};
use image::metadata::Orientation;
use image::{
    DynamicImage, GrayAlphaImage, GrayImage, ImageDecoder as _, ImageFormat, ImageReader, RgbImage,
    RgbaImage,
};

use super::super::color::SrgbConverter;
use super::super::heif;
use super::super::load::{Stamp, TEXT_LIMIT, image_limit, open_regular, read_picture};
use super::super::picture::{
    THUMBNAIL_PIXEL_BYTES, check_svg, decode_within, scales_within_limits,
};
use super::disk_cache::{self, CachedFrame, DiskCache};
use crate::pdf::{DOCUMENT_LIMIT, Refused, first_page};

const MAX_DECODE_BUFFER_BYTES: usize = 256 * 1024 * 1024;

/// The most lines of a text file a tile keeps: more than the tallest tile
/// shows at 9 px.
const HEAD_LINES: usize = 48;

/// The most characters of a line a tile keeps: more than the widest tile
/// shows at 9 px.
const HEAD_COLUMNS: usize = 160;

/// What a tile shows of a file.
#[derive(Clone)]
pub(crate) enum Read {
    /// The file is as the tile has it: the stamp matched.
    Unchanged,
    /// A picture, scaled down to the box. `whole` when it was no larger
    /// than the box: it fits any larger box as it is.
    Image {
        stamp: Stamp,
        image: Arc<RenderImage>,
        whole: bool,
    },
    /// A cached waveform thumbnail for an audio file, plus lightweight specs.
    Audio {
        stamp: Stamp,
        image: Arc<RenderImage>,
        duration_ms: u64,
        bpm: Option<u32>,
        musical_key: Option<String>,
    },
    /// A cached contact-strip of keyframes for a video file.
    Video {
        stamp: Stamp,
        frames: Vec<Arc<RenderImage>>,
        duration_ms: u64,
    },
    /// The top of a text, code or Markdown file.
    Text { stamp: Stamp, head: SharedString },
    /// Anything the file view cannot show: its kind's icon.
    Unsupported { stamp: Option<Stamp> },
    /// Told to stop before it read the picture whole or decoded it.
    Stopped,
}

impl Read {
    pub(super) fn of_failed_media(stamp: Stamp, tool_found: bool) -> Self {
        let stamp = tool_found.then_some(stamp);
        Self::Unsupported { stamp }
    }

    pub(super) fn of_refused_page(stamp: Stamp, why: Refused) -> Self {
        let stamp = (!matches!(why, Refused::Failed)).then_some(stamp);
        Self::Unsupported { stamp }
    }
}

impl std::fmt::Debug for Read {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unchanged => f.write_str("Unchanged"),
            Self::Image { image, whole, .. } => f
                .debug_struct("Image")
                .field("size", &image.size(0))
                .field("whole", whole)
                .finish_non_exhaustive(),
            Self::Audio {
                image, duration_ms, ..
            } => f
                .debug_struct("Audio")
                .field("size", &image.size(0))
                .field("duration_ms", duration_ms)
                .finish_non_exhaustive(),
            Self::Video {
                frames,
                duration_ms,
                ..
            } => f
                .debug_struct("Video")
                .field("frames", &frames.len())
                .field("duration_ms", duration_ms)
                .finish_non_exhaustive(),
            Self::Text { head, .. } => f.debug_struct("Text").field("head", head).finish(),
            Self::Unsupported { .. } => f.write_str("Unsupported"),
            Self::Stopped => f.write_str("Stopped"),
        }
    }
}

/// Reads what the tile of the file at `path`, named `name`, shows, unless
/// it is as `held`: a picture fitted inside `fit`, in device pixels. When
/// `cache` is provided, unchanged images load from the persistent thumbnail
/// disk cache without opening or re-decoding the source file. Ends early once
/// `stop` is set.
pub(crate) fn read(
    path: &Path,
    name: &str,
    held: Option<Stamp>,
    fit: (u32, u32),
    svg: &SvgRenderer,
    cache: Option<&DiskCache>,
    stop: &AtomicBool,
) -> Read {
    try_read(path, name, held, fit, svg, cache, stop).unwrap_or(Read::Unsupported { stamp: None })
}

fn try_read(
    path: &Path,
    name: &str,
    held: Option<Stamp>,
    fit: (u32, u32),
    svg: &SvgRenderer,
    cache: Option<&DiskCache>,
    stop: &AtomicBool,
) -> io::Result<Read> {
    let stopped = || stop.load(Ordering::Relaxed);
    // Follows a symlink, so a link to a FIFO is caught before it is opened.
    let metadata = fs::metadata(path)?;
    if !metadata.is_file() {
        return Ok(Read::Unsupported { stamp: None });
    }
    let meta_stamp = Stamp::of(&metadata);
    if held == Some(meta_stamp) {
        return Ok(Read::Unchanged);
    }
    if stopped() {
        return Ok(Read::Stopped);
    }
    // A cached picture was already decoded successfully. On a miss always
    // inspect the header before choosing a decoder, even for a media extension.
    let by_name = viewer_for(name, &[]);
    let is_mermaid = super::super::mermaid::is_mermaid_file(Path::new(name));
    let within_limit = match by_name {
        Viewer::Image => meta_stamp.len() <= image_limit(name, &[]),
        Viewer::Pdf => meta_stamp.len() <= DOCUMENT_LIMIT,
        Viewer::Code if is_mermaid => {
            meta_stamp.len() <= strikebrain_mermaid::MAX_SOURCE_BYTES as u64
        }
        _ => false,
    };
    if within_limit && let Some((image, whole)) = cache.and_then(|c| c.get(path, meta_stamp, fit)) {
        return Ok(Read::Image {
            stamp: meta_stamp,
            image,
            whole,
        });
    }
    let Some((mut file, metadata)) = open_regular(path)? else {
        return Ok(Read::Unsupported { stamp: None });
    };
    let stamp = Stamp::of(&metadata);
    let mut bytes = Vec::with_capacity(HEAD_LEN);
    file.by_ref()
        .take(HEAD_LEN as u64)
        .read_to_end(&mut bytes)?;
    let unsupported = Read::Unsupported { stamp: Some(stamp) };
    Ok(match viewer_for(name, &bytes) {
        Viewer::Unsupported => unsupported,
        Viewer::Image if stamp.len() > image_limit(name, &bytes) => unsupported,
        Viewer::Pdf if stamp.len() > DOCUMENT_LIMIT => unsupported,
        Viewer::Image | Viewer::Audio | Viewer::Video | Viewer::Pdf if stopped() => Read::Stopped,
        Viewer::Image => {
            if (by_name != Viewer::Image || stamp != meta_stamp)
                && let Some(cache) = cache
                && let Some((image, whole)) = cache.get(path, stamp, fit)
            {
                return Ok(Read::Image {
                    stamp,
                    image,
                    whole,
                });
            }
            let Some(bytes) = read_picture(file, bytes, stamp.len(), name)? else {
                return Ok(unsupported);
            };
            if stopped() {
                return Ok(Read::Stopped);
            }
            match picture_cached(path, stamp, &bytes, fit, svg, cache) {
                Some((image, whole)) => Read::Image {
                    stamp,
                    image,
                    whole,
                },
                None => unsupported,
            }
        }
        Viewer::Pdf => read_first_page(path, file, stamp, fit, cache, stop),
        kind @ (Viewer::Audio | Viewer::Video) => read_media(path, kind, stamp, fit, cache, stop),
        Viewer::Code
            if is_mermaid && stamp.len() <= strikebrain_mermaid::MAX_SOURCE_BYTES as u64 =>
        {
            read_mermaid_thumb(path, file, bytes, stamp, fit, svg, cache, stop)?
        }
        _ if stamp.len() > TEXT_LIMIT => unsupported,
        _ => Read::Text {
            stamp,
            head: head(&bytes, stamp.len() <= HEAD_LEN as u64),
        },
    })
}

fn read_first_page(
    path: &Path,
    file: fs::File,
    stamp: Stamp,
    fit: (u32, u32),
    cache: Option<&DiskCache>,
    stop: &AtomicBool,
) -> Read {
    let unsupported = Read::Unsupported { stamp: Some(stamp) };
    let target_box = if cache.is_some() {
        let bucket = disk_cache::bucket_px(fit);
        (bucket, bucket)
    } else {
        fit
    };
    let (tile, bgra) = match first_page(path, file, stamp, target_box, stop) {
        Ok(drawn) => drawn,
        Err(Refused::Stopped) => return Read::Stopped,
        Err(why) => return Read::of_refused_page(stamp, why),
    };
    let (width, height) = (tile.width, tile.height);
    if let Some(cache) = cache {
        let frame = CachedFrame {
            width,
            height,
            whole: false,
            bgra: &bgra,
        };
        cache.put(path, stamp, fit, frame);
    }
    disk_cache::fit_bgra_to_image(width, height, false, bgra, fit).map_or(
        unsupported,
        |(image, whole)| Read::Image {
            stamp,
            image,
            whole,
        },
    )
}

fn read_media(
    path: &Path,
    kind: Viewer,
    stamp: Stamp,
    fit: (u32, u32),
    cache: Option<&DiskCache>,
    stop: &AtomicBool,
) -> Read {
    let thumbnail = match kind {
        Viewer::Audio if stamp.len() <= crate::audio::AUDIO_FILE_LIMIT => {
            crate::audio::waveform_thumbnail_cached(path, stamp, fit, cache, stop).map(
                |(image, meta)| Read::Audio {
                    stamp,
                    image,
                    duration_ms: meta.duration_ms,
                    bpm: meta.bpm,
                    musical_key: meta.musical_key,
                },
            )
        }
        Viewer::Video if stamp.len() <= crate::video::VIDEO_FILE_LIMIT => {
            crate::video::video_poster_cached(path, stamp, fit, cache, stop).map(|strip| {
                Read::Video {
                    stamp,
                    frames: strip.frames,
                    duration_ms: strip.duration_ms,
                }
            })
        }
        _ => return Read::Unsupported { stamp: Some(stamp) },
    };
    if stop.load(Ordering::Relaxed) {
        Read::Stopped
    } else {
        let tool_found = || crate::video::ffmpeg_stamp().is_some();
        thumbnail.unwrap_or_else(|| Read::of_failed_media(stamp, tool_found()))
    }
}

static MERMAID_THUMB_RENDERER: LazyLock<strikebrain_mermaid::MermaidRenderer> =
    LazyLock::new(|| {
        let palette = crate::theme::mermaid_palette(gpui_kit::component::ThemeMode::Light);
        let theme = strikebrain_mermaid::DiagramTheme::Palette {
            appearance: strikebrain_mermaid::Appearance::Light,
            palette: Box::new(palette),
        };
        strikebrain_mermaid::MermaidRenderer::new(theme)
            .expect("mermaid thumbnail palette compiles")
    });

#[expect(
    clippy::too_many_arguments,
    reason = "matches gallery thumbnail helper inputs (path, open handle, head bytes, stamp, fit, renderer, cache, stop)"
)]
fn read_mermaid_thumb(
    path: &Path,
    file: fs::File,
    mut bytes: Vec<u8>,
    stamp: Stamp,
    fit: (u32, u32),
    svg: &SvgRenderer,
    cache: Option<&DiskCache>,
    stop: &AtomicBool,
) -> io::Result<Read> {
    if stop.load(Ordering::Relaxed) {
        return Ok(Read::Stopped);
    }
    let max_bytes = strikebrain_mermaid::MAX_SOURCE_BYTES as u64;
    let remaining = max_bytes
        .saturating_add(1)
        .saturating_sub(bytes.len() as u64);
    file.take(remaining).read_to_end(&mut bytes)?;
    if stop.load(Ordering::Relaxed) {
        return Ok(Read::Stopped);
    }
    if bytes.len() as u64 <= max_bytes {
        let source = String::from_utf8_lossy(&bytes);
        let options = strikebrain_mermaid::RenderOptions {
            timeout: Duration::from_secs(2),
            ..strikebrain_mermaid::RenderOptions::default()
        };
        let cancel = strikebrain_mermaid::CancelToken::new();
        if let Ok(diagram) = MERMAID_THUMB_RENDERER.render(&source, &options, &cancel) {
            if stop.load(Ordering::Relaxed) {
                return Ok(Read::Stopped);
            }
            if let Some((image, whole)) =
                picture_cached(path, stamp, diagram.svg.as_bytes(), fit, svg, cache)
            {
                return Ok(Read::Image {
                    stamp,
                    image,
                    whole,
                });
            }
        }
    }
    Ok(Read::Text {
        stamp,
        head: head(&bytes, bytes.len() as u64 >= stamp.len()),
    })
}

/// The top of a text: its first lines, each cut short, tabs as four
/// spaces and other control characters as spaces. `whole` when `bytes`
/// is the whole file; otherwise its last line may be cut and goes.
fn head(bytes: &[u8], whole: bool) -> SharedString {
    let text = String::from_utf8_lossy(bytes);
    let mut lines: Vec<&str> = text.lines().collect();
    if !whole && lines.len() > 1 {
        lines.pop();
    }
    let mut head = String::new();
    for (ix, line) in lines.iter().take(HEAD_LINES).enumerate() {
        if ix > 0 {
            head.push('\n');
        }
        let mut columns = 0;
        for c in line.chars() {
            let (c, width) = match c {
                '\t' => (' ', 4),
                c if c.is_control() => (' ', 1),
                c => (c, 1),
            };
            if columns + width > HEAD_COLUMNS {
                break;
            }
            columns += width;
            head.extend(std::iter::repeat_n(c, width));
        }
    }
    head.into()
}

struct RenderedThumb {
    width: u32,
    height: u32,
    whole: bool,
    bgra: Vec<u8>,
}

/// A picture from its bytes, fitted inside `fit`, and whether it already
/// fitted. When `cache` is provided, renders into the quantized bucket box so
/// multiple grid aspect ratios share one disk cache entry, stores it, and fits
/// down to `fit`.
fn picture_cached(
    path: &Path,
    stamp: Stamp,
    bytes: &[u8],
    fit: (u32, u32),
    svg: &SvgRenderer,
    cache: Option<&DiskCache>,
) -> Option<(Arc<RenderImage>, bool)> {
    let target_box = if cache.is_some() {
        let bucket = disk_cache::bucket_px(fit);
        (bucket, bucket)
    } else {
        fit
    };
    let raster = if heif::is_heif(bytes) {
        Some(heif_raster(bytes, target_box)?)
    } else if let Ok(format) = image::guess_format(bytes) {
        Some(raster(bytes, format, target_box)?)
    } else {
        None
    };
    if let Some(thumb) = raster {
        if let Some(cache) = cache {
            cache.put(
                path,
                stamp,
                fit,
                CachedFrame {
                    width: thumb.width,
                    height: thumb.height,
                    whole: thumb.whole,
                    bgra: &thumb.bgra,
                },
            );
        }
        disk_cache::fit_bgra_to_image(thumb.width, thumb.height, thumb.whole, thumb.bgra, fit)
    } else {
        let (image, whole) = vector(bytes, target_box, svg)?;
        if let Some(cache) = cache
            && let Some((w, h)) = pixels(&image)
            && let Some(bgra) = image.as_bytes(0)
        {
            cache.put(
                path,
                stamp,
                fit,
                CachedFrame {
                    width: w,
                    height: h,
                    whole,
                    bgra,
                },
            );
            if w > fit.0 || h > fit.1 {
                return disk_cache::fit_bgra_to_image(w, h, whole, bgra.to_vec(), fit);
            }
        }
        Some((image, whole))
    }
}

fn heif_raster(bytes: &[u8], target_box: (u32, u32)) -> Option<RenderedThumb> {
    let (width, height) = heif::size(bytes).ok()?;
    let whole = width <= target_box.0 && height <= target_box.1;
    let image = heif::decode_fitting(bytes, target_box, THUMBNAIL_PIXEL_BYTES).ok()?;
    dynamic_to_bgra(image, whole)
}

/// Decodes a raster picture, scales it down to fit `target_box`, and turns it
/// as its EXIF orientation says. JPEGs use DCT-scaled IDCT decoding (`1/8`,
/// `1/4`, `1/2`, `1`) followed by SIMD downscaling; other raster formats
/// decode once and downscale with SIMD (`fast_image_resize`). GPUI draws BGRA.
fn raster(bytes: &[u8], format: ImageFormat, target_box: (u32, u32)) -> Option<RenderedThumb> {
    let mut decoder = ImageReader::with_format(Cursor::new(bytes), format)
        .into_decoder()
        .ok()?;
    let orientation = decoder.orientation().ok()?;
    let icc = decoder.icc_profile().ok().flatten();
    let quarter = matches!(
        orientation,
        Orientation::Rotate90
            | Orientation::Rotate270
            | Orientation::Rotate90FlipH
            | Orientation::Rotate270FlipH
    );
    let pre_turn_box = if quarter {
        (target_box.1, target_box.0)
    } else {
        target_box
    };

    if format == ImageFormat::Jpeg
        && let Some(thumb) = decode_jpeg_fast(bytes, pre_turn_box, orientation, icc.as_deref())
    {
        return Some(thumb);
    }

    let mut image = decode_within(decoder, THUMBNAIL_PIXEL_BYTES).ok()?;
    let (orig_w, orig_h) = (image.width(), image.height());
    if orig_w == 0 || orig_h == 0 {
        return None;
    }
    let converter = SrgbConverter::from_icc(icc.as_deref());
    let is_16bit = matches!(
        image,
        DynamicImage::ImageRgb16(_)
            | DynamicImage::ImageRgba16(_)
            | DynamicImage::ImageLuma16(_)
            | DynamicImage::ImageLumaA16(_)
    );
    if is_16bit && converter.is_active() {
        converter.convert_dynamic(&mut image);
    }
    let whole = orig_w <= pre_turn_box.0 && orig_h <= pre_turn_box.1;
    let mut image = if whole {
        image
    } else {
        fast_downscale(image, pre_turn_box)?
    };
    if !is_16bit {
        converter.convert_dynamic(&mut image);
    }
    image.apply_orientation(orientation);
    dynamic_to_bgra(image, whole)
}

/// Subsampled DCT JPEG decode (`1/8`, `1/4`, `1/2`, or `1`) + SIMD final
/// resize + orientation on the tiny thumbnail. Returns `None` for CMYK/L16 or
/// any format better handled by the general `image` decoder.
fn decode_jpeg_fast(
    bytes: &[u8],
    pre_turn_box: (u32, u32),
    orientation: Orientation,
    icc: Option<&[u8]>,
) -> Option<RenderedThumb> {
    let mut dec = jpeg_decoder::Decoder::new(Cursor::new(bytes));
    dec.set_max_decoding_buffer_size(MAX_DECODE_BUFFER_BYTES);
    dec.read_info().ok()?;
    let info = dec.info().filter(|&info| scales_within_limits(info))?;
    if !matches!(
        info.pixel_format,
        jpeg_decoder::PixelFormat::RGB24 | jpeg_decoder::PixelFormat::L8
    ) {
        return None;
    }
    let (orig_w, orig_h) = (u32::from(info.width), u32::from(info.height));
    if orig_w == 0 || orig_h == 0 {
        return None;
    }
    let whole = orig_w <= pre_turn_box.0 && orig_h <= pre_turn_box.1;
    let (dst_w, dst_h) = disk_cache::fit_dimensions(orig_w, orig_h, pre_turn_box);
    if !whole {
        // `jpeg-decoder`'s `scale` selects the smallest IDCT factor where
        // EITHER axis meets the requested size. Pin the minor axis to
        // `u16::MAX` so the major axis always stays >= `dst` with zero
        // accidental upscaling on extreme aspect ratios.
        let (req_w, req_h) = if orig_w >= orig_h {
            (u16::try_from(dst_w).unwrap_or(u16::MAX), u16::MAX)
        } else {
            (u16::MAX, u16::try_from(dst_h).unwrap_or(u16::MAX))
        };
        dec.scale(req_w, req_h).ok()?;
    }
    let decoded = dec.decode().ok()?;
    let out = dec.info()?;
    let (dec_w, dec_h) = (u32::from(out.width), u32::from(out.height));
    let icc_fallback = if icc.is_none() {
        dec.icc_profile()
    } else {
        None
    };
    let converter = SrgbConverter::from_icc(icc.or(icc_fallback.as_deref()));

    let mut image = match out.pixel_format {
        jpeg_decoder::PixelFormat::RGB24 => {
            let pixels = if dec_w == dst_w && dec_h == dst_h {
                decoded
            } else {
                resize_pixels(dec_w, dec_h, decoded, dst_w, dst_h, PixelType::U8x3, false)?
            };
            DynamicImage::ImageRgb8(RgbImage::from_raw(dst_w, dst_h, pixels)?)
        }
        jpeg_decoder::PixelFormat::L8 => {
            let pixels = if dec_w == dst_w && dec_h == dst_h {
                decoded
            } else {
                resize_pixels(dec_w, dec_h, decoded, dst_w, dst_h, PixelType::U8, false)?
            };
            DynamicImage::ImageLuma8(GrayImage::from_raw(dst_w, dst_h, pixels)?)
        }
        _ => return None,
    };
    converter.convert_dynamic(&mut image);
    image.apply_orientation(orientation);
    dynamic_to_bgra(image, whole)
}

fn fast_downscale(image: DynamicImage, fit: (u32, u32)) -> Option<DynamicImage> {
    let (orig_w, orig_h) = (image.width(), image.height());
    let (dst_w, dst_h) = disk_cache::fit_dimensions(orig_w, orig_h, fit);
    match image {
        DynamicImage::ImageLuma8(gray) => {
            let resized = resize_pixels(
                orig_w,
                orig_h,
                gray.into_raw(),
                dst_w,
                dst_h,
                PixelType::U8,
                false,
            )?;
            Some(DynamicImage::ImageLuma8(GrayImage::from_raw(
                dst_w, dst_h, resized,
            )?))
        }
        DynamicImage::ImageLumaA8(gray_a) => {
            let resized = resize_pixels(
                orig_w,
                orig_h,
                gray_a.into_raw(),
                dst_w,
                dst_h,
                PixelType::U8x2,
                true,
            )?;
            Some(DynamicImage::ImageLumaA8(GrayAlphaImage::from_raw(
                dst_w, dst_h, resized,
            )?))
        }
        other if other.color().has_alpha() => {
            let rgba = other.into_rgba8().into_raw();
            let resized = resize_pixels(orig_w, orig_h, rgba, dst_w, dst_h, PixelType::U8x4, true)?;
            Some(DynamicImage::ImageRgba8(RgbaImage::from_raw(
                dst_w, dst_h, resized,
            )?))
        }
        other => {
            let rgb = other.into_rgb8().into_raw();
            let resized = resize_pixels(orig_w, orig_h, rgb, dst_w, dst_h, PixelType::U8x3, false)?;
            Some(DynamicImage::ImageRgb8(RgbImage::from_raw(
                dst_w, dst_h, resized,
            )?))
        }
    }
}

fn resize_pixels(
    src_w: u32,
    src_h: u32,
    src_pixels: Vec<u8>,
    dst_w: u32,
    dst_h: u32,
    pixel_type: PixelType,
    use_alpha: bool,
) -> Option<Vec<u8>> {
    let src = FirImage::from_vec_u8(src_w, src_h, src_pixels, pixel_type).ok()?;
    let mut dst = FirImage::new(dst_w, dst_h, pixel_type);
    // Area averaging (`Box`) for steep >4x downscales avoids oversized
    // convolution kernels; `Hamming` gives bicubic-grade sharpness at bilinear
    // cost for moderate downscales (such as 1/8 DCT JPEG -> final tile size).
    let filter = if src_w >= dst_w.saturating_mul(4) || src_h >= dst_h.saturating_mul(4) {
        FilterType::Box
    } else {
        FilterType::Hamming
    };
    let options = ResizeOptions::new()
        .resize_alg(ResizeAlg::Convolution(filter))
        .use_alpha(use_alpha);
    Resizer::new().resize(&src, &mut dst, &options).ok()?;
    Some(dst.into_vec())
}

fn dynamic_to_bgra(image: DynamicImage, whole: bool) -> Option<RenderedThumb> {
    let (width, height) = (image.width(), image.height());
    let bgra = match image {
        DynamicImage::ImageRgb8(rgb) => {
            let raw = rgb.into_raw();
            let mut out = Vec::with_capacity(
                (width as usize)
                    .checked_mul(height as usize)?
                    .checked_mul(4)?,
            );
            for px in raw.as_chunks::<3>().0 {
                out.extend_from_slice(&[px[2], px[1], px[0], 255]);
            }
            out
        }
        DynamicImage::ImageLuma8(gray) => {
            let raw = gray.into_raw();
            let mut out = Vec::with_capacity(
                (width as usize)
                    .checked_mul(height as usize)?
                    .checked_mul(4)?,
            );
            for y in raw {
                out.extend_from_slice(&[y, y, y, 255]);
            }
            out
        }
        other => {
            let mut rgba = other.into_rgba8().into_raw();
            for px in rgba.as_chunks_mut::<4>().0 {
                px.swap(0, 2);
            }
            rgba
        }
    };
    Some(RenderedThumb {
        width,
        height,
        whole,
        bgra,
    })
}

/// Draws an SVG at its own size, or at the largest size inside `fit` when
/// its own is larger. A first drawing at a sixteenth of its size, cheap,
/// tells its size and proportions; GPUI draws every scale at twice the
/// pixels, so its own size is sixteen times that drawing whatever the
/// factor. One too small to draw that way is small enough to draw as it is.
fn vector(bytes: &[u8], fit: (u32, u32), svg: &SvgRenderer) -> Option<(Arc<RenderImage>, bool)> {
    check_svg(bytes).ok()?;
    let parsed = svg.parse_svg(bytes).ok()?;
    let probe = svg
        .render_parsed(&parsed, 1. / 16.)
        .ok()
        .and_then(|image| pixels(&image));
    let mut proportions = probe;
    if probe.is_none_or(|(width, height)| width * 16 <= fit.0 && height * 16 <= fit.1) {
        let natural = svg.render_parsed(&parsed, 1.).ok()?;
        let (width, height) = pixels(&natural)?;
        if width <= fit.0 && height <= fit.1 {
            return Some((natural, true));
        }
        proportions = Some((width, height));
    }
    let (width, height) = proportions?;
    // Width alone sets the size; the height follows the picture's. The
    // first drawing's proportions, finer than the probe's, set the second.
    let mut side = scaled(fit.0, 1.).min(scaled(fit.1, f64::from(width) / f64::from(height)));
    let mut drawn = None;
    for _ in 0..3 {
        let side_px = i32::try_from(side.max(1)).ok()?;
        let image = svg
            .render_parsed(
                &parsed,
                SvgSize::Size(size(DevicePixels(side_px), DevicePixels(side_px))),
            )
            .ok()?;
        let (drawn_width, drawn_height) = pixels(&image)?;
        let ratio = f64::from(drawn_width.max(1)) / f64::from(drawn_height.max(1));
        let best = fit.0.min(scaled(fit.1, ratio)).max(1);
        let fits = drawn_height <= fit.1;
        if fits {
            drawn = Some(image);
        }
        if fits && best <= side {
            break;
        }
        side = best;
    }
    // Scaled down to its box: not its own size, so not whole.
    drawn.map(|image| (image, false))
}

/// A drawn picture's size in device pixels.
fn pixels(image: &RenderImage) -> Option<(u32, u32)> {
    let size = image.size(0);
    Some((
        u32::try_from(size.width.0).ok()?,
        u32::try_from(size.height.0).ok()?,
    ))
}

/// `side` times `scale`, rounded down, within a `u32`.
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "the product is clamped to a u32's range first"
)]
fn scaled(side: u32, scale: f64) -> u32 {
    (f64::from(side) * scale)
        .floor()
        .clamp(0., f64::from(u32::MAX)) as u32
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;
    use std::path::{Path, PathBuf};

    use gpui_kit::{SvgRenderer, TestAppContext};

    use std::sync::atomic::AtomicBool;

    use super::{HEAD_COLUMNS, HEAD_LINES, Read, head};
    use crate::stage::load::{IMAGE_LIMIT, Stamp, TEXT_LIMIT, stamp};
    use crate::stage::picture::fixtures;
    use crate::stage::raw;

    fn write(dir: &Path, name: &str, bytes: &[u8]) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, bytes).unwrap();
        path
    }

    fn encoded(image: &image::DynamicImage, format: image::ImageFormat) -> Vec<u8> {
        let mut bytes = Vec::new();
        image
            .write_to(&mut Cursor::new(&mut bytes), format)
            .unwrap();
        bytes
    }

    fn png(width: u32, height: u32) -> Vec<u8> {
        let image = image::RgbaImage::from_pixel(width, height, image::Rgba([10, 20, 30, 255]));
        encoded(
            &image::DynamicImage::ImageRgba8(image),
            image::ImageFormat::Png,
        )
    }

    /// Reads a tile, never told to stop.
    fn read(
        path: &Path,
        name: &str,
        held: Option<Stamp>,
        fit: (u32, u32),
        svg: &SvgRenderer,
    ) -> Read {
        super::read(path, name, held, fit, svg, None, &AtomicBool::new(false))
    }

    fn svg(cx: &mut TestAppContext) -> SvgRenderer {
        cx.update(|cx| cx.svg_renderer())
    }

    /// The size a read picture came out at, and whether it fitted already.
    fn picture(read: &Read) -> ((i32, i32), bool) {
        match read {
            Read::Image { image, whole, .. } => {
                let size = image.size(0);
                ((size.width.0, size.height.0), *whole)
            }
            other => panic!("a picture, not {other:?}"),
        }
    }

    #[gpui_kit::test]
    fn misleading_audio_and_video_names_use_the_decoded_tile_kind(cx: &mut TestAppContext) {
        let svg = svg(cx);
        let dir = tempfile::tempdir().unwrap();
        let still = write(dir.path(), "still.wav", &png(80, 40));
        assert_eq!(
            picture(&read(&still, "still.wav", None, (100, 100), &svg)),
            ((80, 40), true)
        );
        let sound = dir.path().join("sound.mp4");
        crate::audio::decode::write_test_wav(&sound, 16_000, 1, &[0; 1600], Some(120.0), None)
            .unwrap();
        assert!(matches!(
            read(&sound, "sound.mp4", None, (100, 100), &svg),
            Read::Audio { bpm: Some(120), .. }
        ));
    }

    #[gpui_kit::test]
    fn a_picture_is_scaled_down_to_fit_its_box_and_never_up(cx: &mut TestAppContext) {
        let svg = svg(cx);
        let dir = tempfile::tempdir().unwrap();
        let wide = write(dir.path(), "wide.png", &png(800, 400));
        assert_eq!(
            picture(&read(&wide, "wide.png", None, (256, 192), &svg)),
            ((256, 128), false)
        );
        let tall = write(dir.path(), "tall.png", &png(300, 900));
        assert_eq!(
            picture(&read(&tall, "tall.png", None, (256, 192), &svg)),
            ((64, 192), false)
        );
        let small = write(dir.path(), "small.png", &png(40, 30));
        assert_eq!(
            picture(&read(&small, "small.png", None, (256, 192), &svg)),
            ((40, 30), true)
        );
    }

    #[gpui_kit::test]
    fn a_turned_photo_is_turned_and_fitted_to_its_box(cx: &mut TestAppContext) {
        let svg = svg(cx);
        let dir = tempfile::tempdir().unwrap();
        let small = write(dir.path(), "small.jpg", &fixtures::turned_jpeg(80, 40));
        assert_eq!(
            picture(&read(&small, "small.jpg", None, (256, 192), &svg)),
            ((40, 80), true)
        );
        // Larger than its box once turned: scaled to the turned box.
        let large = write(dir.path(), "large.jpg", &fixtures::turned_jpeg(800, 400));
        let read = read(&large, "large.jpg", None, (256, 192), &svg);
        assert_eq!(picture(&read), ((96, 192), false));
        // Turned clockwise, the red left half is the top: BGRA, red last
        // of the three.
        let Read::Image { image, .. } = read else {
            panic!("a picture");
        };
        let top_left = &image.as_bytes(0).unwrap()[..4];
        assert!(top_left[2] > 150 && top_left[0] < 100, "{top_left:?}");
    }

    #[gpui_kit::test]
    fn a_camera_raw_file_past_the_picture_limit_shows_its_preview(cx: &mut TestAppContext) {
        let svg = svg(cx);
        let dir = tempfile::tempdir().unwrap();
        let jpeg = raw::fixtures::red_then_blue(160, 80);
        let raw = write(dir.path(), "shot.nef", &raw::fixtures::nikon(&jpeg, &jpeg));
        let grown = std::fs::File::options().write(true).open(&raw).unwrap();
        grown.set_len(IMAGE_LIMIT + 1).unwrap();
        let thumb = |fit| picture(&read(&raw, "shot.nef", None, fit, &svg));
        assert_eq!(thumb((256, 192)), ((80, 160), true));
        assert_eq!(thumb((40, 40)), ((20, 40), false));
    }

    #[gpui_kit::test]
    fn a_heif_photo_is_turned_once_and_fitted_to_its_box(cx: &mut TestAppContext) {
        let svg = svg(cx);
        let dir = tempfile::tempdir().unwrap();
        let photo = write(
            dir.path(),
            "photo.heic",
            crate::stage::heif::fixtures::TURNED_HEIC,
        );
        let thumb = |fit| picture(&read(&photo, "photo.heic", None, fit, &svg));
        assert_eq!(thumb((256, 192)), ((48, 64), true));
        assert_eq!(thumb((32, 32)), ((24, 32), false));
    }

    #[gpui_kit::test]
    fn a_read_told_to_stop_ends_before_its_full_read(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let path = write(dir.path(), "photo.png", &png(400, 300));
        let stopped = super::read(
            &path,
            "photo.png",
            None,
            (64, 64),
            &svg(cx),
            None,
            &AtomicBool::new(true),
        );
        assert!(matches!(stopped, Read::Stopped), "{stopped:?}");
    }

    #[gpui_kit::test]
    fn pixels_are_bgra_as_gpui_draws_them(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let red = image::RgbaImage::from_pixel(4, 4, image::Rgba([200, 10, 20, 255]));
        let path = write(
            dir.path(),
            "red.png",
            &encoded(
                &image::DynamicImage::ImageRgba8(red),
                image::ImageFormat::Png,
            ),
        );
        let Read::Image { image, .. } = read(&path, "red.png", None, (64, 64), &svg(cx)) else {
            panic!("a picture");
        };
        assert_eq!(&image.as_bytes(0).unwrap()[..4], [20, 10, 200, 255]);
    }

    #[gpui_kit::test]
    fn an_animation_keeps_its_first_frame(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let frames = [[200, 60, 60, 255], [60, 60, 200, 255]].map(|pixel| {
            image::Frame::new(image::RgbaImage::from_pixel(16, 16, image::Rgba(pixel)))
        });
        let mut bytes = Vec::new();
        image::codecs::gif::GifEncoder::new(&mut bytes)
            .encode_frames(frames)
            .unwrap();
        let path = write(dir.path(), "moving.gif", &bytes);
        let Read::Image { image, .. } = read(&path, "moving.gif", None, (64, 64), &svg(cx)) else {
            panic!("a picture");
        };
        assert_eq!(image.frame_count(), 1);
        // The first frame's red, as BGRA.
        assert_eq!(image.as_bytes(0).unwrap()[2], 200);
    }

    #[gpui_kit::test]
    fn an_svg_is_drawn_at_its_own_size_or_the_box(cx: &mut TestAppContext) {
        let svg = svg(cx);
        let dir = tempfile::tempdir().unwrap();
        let shape = |side: u32| {
            format!(
                r#"<svg xmlns="http://www.w3.org/2000/svg" width="{side}" height="{}"><rect width="{side}" height="{}" fill="red"/></svg>"#,
                side / 2,
                side / 2
            )
        };
        let small = write(dir.path(), "small.svg", shape(20).as_bytes());
        let ((width, height), whole) = picture(&read(&small, "small.svg", None, (256, 192), &svg));
        assert!(whole);
        assert!(width <= 256 && height <= 192, "{width} x {height}");
        let large = write(dir.path(), "large.svg", shape(2000).as_bytes());
        let ((width, height), whole) = picture(&read(&large, "large.svg", None, (256, 192), &svg));
        assert!(!whole);
        assert_eq!((width, height), (256, 128));
        // Tall: the box's height sets its size.
        let tall = r#"<svg xmlns="http://www.w3.org/2000/svg" width="300" height="3000"><rect width="300" height="3000" fill="red"/></svg>"#;
        let tall = write(dir.path(), "tall.svg", tall.as_bytes());
        let ((width, height), whole) = picture(&read(&tall, "tall.svg", None, (256, 192), &svg));
        assert!(!whole);
        assert_eq!((width, height), (19, 190));
        // Too small for a sixteenth of it to be drawn: its own size.
        let tiny = r#"<svg xmlns="http://www.w3.org/2000/svg" width="4" height="4"><rect width="4" height="4" fill="red"/></svg>"#;
        let tiny = write(dir.path(), "tiny.svg", tiny.as_bytes());
        let ((width, height), whole) = picture(&read(&tiny, "tiny.svg", None, (256, 192), &svg));
        assert!(whole);
        assert!(width <= 16 && height <= 16, "{width} x {height}");
    }

    #[gpui_kit::test]
    fn an_svg_never_reads_another_file(cx: &mut TestAppContext) {
        let svg = svg(cx);
        let dir = tempfile::tempdir().unwrap();
        let target = fixtures::red_png(dir.path());
        for (how, bytes) in fixtures::svgs_linked_to(&target) {
            for name in ["link.svg", "link.png"] {
                let path = write(dir.path(), name, &bytes);
                let tile = read(&path, name, None, (64, 64), &svg);
                if let Read::Image { image, .. } = &tile {
                    assert!(!fixtures::has_red(image), "{how}, as {name}");
                }
                assert!(matches!(tile, Read::Unsupported { .. }), "{how}, as {name}");
            }
        }
    }

    #[gpui_kit::test]
    fn a_picture_too_large_once_decoded_is_unsupported(cx: &mut TestAppContext) {
        let svg = svg(cx);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("large.bmp");
        fixtures::sparse_bitmap(&path, 1_000);
        let within = read(&path, "large.bmp", None, (64, 64), &svg);
        assert_eq!(picture(&within), ((64, 64), false));
        fixtures::sparse_bitmap(&path, 13_400);
        let over = read(&path, "large.bmp", None, (64, 64), &svg);
        assert!(matches!(over, Read::Unsupported { .. }), "{over:?}");
    }

    #[gpui_kit::test]
    fn a_text_tile_holds_the_top_of_its_file(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let path = write(
            dir.path(),
            "main.rs",
            b"fn main() {\n\tprintln!(\"hi\");\n}\n",
        );
        let Read::Text { head, stamp: held } = read(&path, "main.rs", None, (64, 64), &svg(cx))
        else {
            panic!("text");
        };
        assert_eq!(head.as_ref(), "fn main() {\n    println!(\"hi\");\n}");
        assert_eq!(stamp(&path), Some(held));
        // The same file again: nothing is read past its metadata.
        assert!(matches!(
            read(&path, "main.rs", Some(held), (64, 64), &svg(cx)),
            Read::Unchanged
        ));
    }

    #[test]
    fn a_head_keeps_so_many_lines_and_columns_and_drops_a_cut_line() {
        let long = "x".repeat(HEAD_COLUMNS + 10);
        let text = format!("{long}\n{}", "line\n".repeat(HEAD_LINES + 5));
        let kept = head(text.as_bytes(), true);
        let lines: Vec<&str> = kept.lines().collect();
        assert_eq!(lines.len(), HEAD_LINES);
        assert_eq!(lines[0].len(), HEAD_COLUMNS);
        // Cut by the end of the head: the last, partial line goes.
        assert_eq!(head(b"one\ntwo\nthr", false).as_ref(), "one\ntwo");
        assert_eq!(
            head(b"only one line, cut", false).as_ref(),
            "only one line, cut"
        );
        // Control characters do not reach the text system.
        assert_eq!(head(b"a\x1bb\x0cc", true).as_ref(), "a b c");
    }

    #[gpui_kit::test]
    fn what_the_file_view_cannot_show_is_unsupported(cx: &mut TestAppContext) {
        let svg = svg(cx);
        let dir = tempfile::tempdir().unwrap();
        let unsupported = |path: &Path, name: &str| {
            matches!(
                read(path, name, None, (64, 64), &svg),
                Read::Unsupported { .. }
            )
        };
        let binary = write(dir.path(), "data.bin", b"\0\x01\x02");
        assert!(unsupported(&binary, "data.bin"));
        let broken = write(dir.path(), "broken.png", b"not a png at all");
        assert!(unsupported(&broken, "broken.png"));
        let big = write(dir.path(), "big.txt", b"text head\n");
        std::fs::File::options()
            .write(true)
            .open(&big)
            .unwrap()
            .set_len(TEXT_LIMIT + 1)
            .unwrap();
        assert!(unsupported(&big, "big.txt"));
        let huge = write(dir.path(), "huge.png", &png(4, 4));
        std::fs::File::options()
            .write(true)
            .open(&huge)
            .unwrap()
            .set_len(IMAGE_LIMIT + 1)
            .unwrap();
        assert!(unsupported(&huge, "huge.png"));
        let folder = dir.path().join("folder.txt");
        std::fs::create_dir(&folder).unwrap();
        assert!(unsupported(&folder, "folder.txt"));
        assert!(unsupported(&dir.path().join("missing.txt"), "missing.txt"));
    }

    #[gpui_kit::test]
    fn subsampled_24mp_jpeg_and_extreme_aspect_jpeg_decode_accurately(cx: &mut TestAppContext) {
        let svg = svg(cx);
        let dir = tempfile::tempdir().unwrap();
        let cache = super::DiskCache::new(dir.path().join("cache"));

        // 24 MP (6000x4000) synthetic JPEG: top half warm, bottom half cool.
        let mut raw = vec![0u8; 6000 * 4000 * 3];
        for (idx, px) in raw.as_chunks_mut::<3>().0.iter_mut().enumerate() {
            if idx < 6000 * 2000 {
                px.copy_from_slice(&[210, 80, 40]);
            } else {
                px.copy_from_slice(&[40, 100, 210]);
            }
        }
        let img = image::RgbImage::from_raw(6000, 4000, raw).unwrap();
        let jpeg = encoded(
            &image::DynamicImage::ImageRgb8(img),
            image::ImageFormat::Jpeg,
        );
        let path = write(dir.path(), "photo_24mp.jpg", &jpeg);

        let cold = super::read(
            &path,
            "photo_24mp.jpg",
            None,
            (320, 240),
            &svg,
            Some(&cache),
            &AtomicBool::new(false),
        );
        assert_eq!(picture(&cold), ((320, 213), false));
        assert!(super::disk_cache::disk_usage(&dir.path().join("cache")) > 0);

        // Warm hit returns exact fitted dimensions from disk cache.
        let warm = super::read(
            &path,
            "photo_24mp.jpg",
            None,
            (320, 240),
            &svg,
            Some(&cache),
            &AtomicBool::new(false),
        );
        assert_eq!(picture(&warm), ((320, 213), false));

        // Extreme aspect ratio (2000x10) must not lose major-axis width during DCT scale.
        let banner = image::RgbImage::from_pixel(2000, 10, image::Rgb([30, 180, 90]));
        let banner_jpg = encoded(
            &image::DynamicImage::ImageRgb8(banner),
            image::ImageFormat::Jpeg,
        );
        let banner_path = write(dir.path(), "banner.jpg", &banner_jpg);
        let banner_read = read(&banner_path, "banner.jpg", None, (256, 256), &svg);
        assert_eq!(picture(&banner_read), ((256, 1), false));
    }

    #[gpui_kit::test]
    fn read_cached_invalidates_on_modification_and_recovers_from_corruption(
        cx: &mut TestAppContext,
    ) {
        let svg = svg(cx);
        let dir = tempfile::tempdir().unwrap();
        let cache_dir = dir.path().join("thumbs");
        let cache = super::DiskCache::new(cache_dir.clone());
        let path = write(dir.path(), "sample.png", &png(400, 200));
        let stop = AtomicBool::new(false);

        let first = super::read(
            &path,
            "sample.png",
            None,
            (200, 200),
            &svg,
            Some(&cache),
            &stop,
        );
        assert_eq!(picture(&first), ((200, 100), false));
        assert!(super::disk_cache::disk_usage(&cache_dir) > 0);

        // Corrupt every .sbt file on disk; next read transparently deletes and regenerates.
        for shard in std::fs::read_dir(&cache_dir).unwrap().flatten() {
            if shard.path().is_dir() {
                for entry in std::fs::read_dir(shard.path()).unwrap().flatten() {
                    std::fs::write(entry.path(), b"SBT1corrupt").unwrap();
                }
            }
        }
        let recovered = super::read(
            &path,
            "sample.png",
            None,
            (200, 200),
            &svg,
            Some(&cache),
            &stop,
        );
        assert_eq!(picture(&recovered), ((200, 100), false));

        // Overwrite with different dimensions -> mtime/size changes -> cache invalidates cleanly.
        std::fs::write(&path, png(200, 400)).unwrap();
        let updated = super::read(
            &path,
            "sample.png",
            None,
            (200, 200),
            &svg,
            Some(&cache),
            &stop,
        );
        assert_eq!(picture(&updated), ((100, 200), false));
    }

    #[gpui_kit::test]
    fn gallery_thumbnails_agree_with_stage_on_icc_profiles(cx: &mut TestAppContext) {
        use crate::stage::color::tests::{display_p3_icc, jpeg_with_icc, png_with_icc};
        let svg = svg(cx);
        let dir = tempfile::tempdir().unwrap();
        let p3 = display_p3_icc();
        let red_p3 = image::RgbImage::from_pixel(320, 240, image::Rgb([234, 51, 35]));

        let jpg_path = write(dir.path(), "p3.jpg", &jpeg_with_icc(&red_p3, Some(&p3)));
        let png_path = write(
            dir.path(),
            "p3.png",
            &png_with_icc(&image::DynamicImage::ImageRgb8(red_p3.clone()), Some(&p3)),
        );
        let raw_path = write(
            dir.path(),
            "p3.nef",
            &raw::fixtures::nikon(
                &jpeg_with_icc(&red_p3, Some(&p3)),
                &jpeg_with_icc(
                    &image::RgbImage::from_pixel(32, 24, image::Rgb([234, 51, 35])),
                    Some(&p3),
                ),
            ),
        );

        for (path, name) in [
            (&jpg_path, "p3.jpg"),
            (&png_path, "p3.png"),
            (&raw_path, "p3.nef"),
        ] {
            let Read::Image { image: thumb, .. } = read(path, name, None, (128, 128), &svg) else {
                panic!("expected thumbnail for {name}");
            };
            let stage = crate::stage::picture::read(path, &svg).unwrap();
            let thumb_px = &thumb.as_bytes(0).unwrap()[..4];
            let stage_px = &stage.image.as_bytes(0).unwrap()[..4];
            for c in 0..3 {
                assert!(
                    thumb_px[c].abs_diff(stage_px[c]) <= 4,
                    "{name}: thumb {thumb_px:?} vs stage {stage_px:?}"
                );
            }
            assert!(
                thumb_px[2] >= 248 && thumb_px[1] <= 16 && thumb_px[0] <= 16,
                "{name}: {thumb_px:?}"
            );
        }

        let linear_gray = moxcms::ColorProfile::new_gray_with_gamma(1.0)
            .encode()
            .unwrap();
        let luma_path = write(
            dir.path(),
            "gray_linear.png",
            &png_with_icc(
                &image::DynamicImage::ImageLuma8(image::GrayImage::from_pixel(
                    320,
                    240,
                    image::Luma([128]),
                )),
                Some(&linear_gray),
            ),
        );
        let luma_a_path = write(
            dir.path(),
            "gray_alpha_linear.png",
            &png_with_icc(
                &image::DynamicImage::ImageLumaA8(image::GrayAlphaImage::from_pixel(
                    320,
                    240,
                    image::LumaA([128, 200]),
                )),
                Some(&linear_gray),
            ),
        );
        for (path, name, expected_alpha) in [
            (&luma_path, "gray_linear.png", 255_u8),
            (&luma_a_path, "gray_alpha_linear.png", 200_u8),
        ] {
            let Read::Image { image: thumb, .. } = read(path, name, None, (128, 128), &svg) else {
                panic!("expected grayscale thumbnail for {name}");
            };
            let stage = crate::stage::picture::read(path, &svg).unwrap();
            let thumb_px = &thumb.as_bytes(0).unwrap()[..4];
            let stage_px = &stage.image.as_bytes(0).unwrap()[..4];
            assert_eq!(thumb_px[3], expected_alpha, "{name}: alpha");
            assert!(
                (180..=195).contains(&thumb_px[0]) && thumb_px[0].abs_diff(stage_px[0]) <= 2,
                "{name}: thumb {thumb_px:?} vs stage {stage_px:?}"
            );
        }
    }
}

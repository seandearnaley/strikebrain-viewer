//! Local file decoding, passage chunking, parallel pre-decode, and batched
//! encoding via the shared [`Actor`].
//!
//! Talks exclusively to [`Actor`] (which delegates to [`super::backend::SearchBackend`]),
//! keeping text, image, audio, and video extraction decoupled from any specific ML runtime.

use std::collections::HashMap;
use std::fs::{File, Metadata};
use std::io::{self, Cursor, Read as _, Seek as _};
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::time::Instant;

use anyhow::{Context as _, Result, ensure};
use image::metadata::Orientation;
use image::{DynamicImage, GrayImage, ImageDecoder as _, ImageFormat, ImageReader, RgbImage};
use serde_json::json;
use sha2::{Digest as _, Sha256};
use symphonia::core::errors::Error as SymphoniaError;

use super::actor::{Actor, LiveBackend, ModelLoadError};
pub(super) use super::backend::WIDTH;
use super::backend::llama::{downscale_size_for_budget, estimate_text_tokens, resize_rgb_pixels};
use super::index::PreparedFile;
use super::pack::{IndexingResources, SearchSettings};
use super::results::{MediaKind, SegmentSpan};
use super::throttle::ResourceBudget;
use crate::audio::decode::AudioMetadata;
use crate::audio::resample::{AudioWindow, decode_mono_16k_from_file, window_pcm_16k};
use crate::stage::color::SrgbConverter;
use crate::stage::heif;
use crate::stage::load::{IMAGE_LIMIT, TEXT_LIMIT, open_regular};
use crate::stage::picture::{THUMBNAIL_PIXEL_BYTES, decode_within, scales_within_limits};
use crate::stage::raw;

/// Maximum raw byte window per text passage for normal English/code prose.
pub(super) const PASSAGE_TARGET_BYTES: usize = 2048;

/// Target Gemma-estimated token window per text passage (~512 tokens sits in
/// `EmbeddingGemma` 2's highest-precision / fastest linear-throughput sweet spot
/// and prevents dense numeric TSV/XML/JSONL from ballooning past 2K tokens).
const PASSAGE_TARGET_TOKENS: usize = 512;

/// Minimum offset inside a window where we prefer a natural paragraph, line,
/// or whitespace break over a hard UTF-8 char boundary split.
const PASSAGE_MIN_SPLIT_BYTES: usize = 512;

/// Maximum passages encoded per normal text document (~64 KB dense semantic
/// coverage; FTS5 still indexes the full UTF-8 document up to `TEXT_LIMIT`).
pub(super) const MAX_PASSAGES_PER_FILE: usize = 32;

/// Average line length threshold above which a large text file (> 4 KB) is
/// treated as a minified or generated single-line bundle.
const MINIFIED_AVG_LINE_BYTES: usize = 500;

/// Maximum passages encoded for a minified/generated bundle so a 2.5 MB JS
/// bundle cannot stall background indexing for minutes.
pub(super) const MINIFIED_MAX_PASSAGES: usize = 4;

/// Byte threshold above which high-digit/symbol structured data dumps (JSONL,
/// XML, TSV, HTML exports) use evenly spaced representative passage sampling
/// instead of burning 30+ seconds embedding repetitive table rows (FTS5 still
/// indexes 100% of the document).
const STRUCTURED_DUMP_MIN_BYTES: usize = 24 * 1024;

/// Representative passages sampled evenly across start, middle, and end of a
/// large dense structured dump.
pub(super) const STRUCTURED_MAX_PASSAGES: usize = 12;

fn flush_batch_max_tokens(settings: SearchSettings) -> usize {
    ResourceBudget::for_settings(settings).flush_batch_max_tokens
}

const MAX_DECODE_BUFFER_BYTES: usize = 256 * 1024 * 1024;

/// Maximum representative keyframes encoded per video file for semantic search.
const MAX_VIDEO_INDEX_FRAMES: usize = 12;

/// Maximum frames / passages / windows encoded on demand for an unindexed seed
/// file during interactive "Find Similar" queries.
const MAX_SEED_VIDEO_FRAMES: usize = 6;
const MAX_SEED_AUDIO_WINDOWS: usize = 6;
const MAX_SEED_TEXT_PASSAGES: usize = 8;

pub(super) fn passage_batch_size(settings: SearchSettings) -> usize {
    ResourceBudget::for_settings(settings).passage_batch_size
}

pub(super) fn media_batch_size(settings: SearchSettings) -> usize {
    ResourceBudget::for_settings(settings).actor_media_batch_size
}

fn is_fatal_batch_error(error: &anyhow::Error, cancel: &AtomicBool) -> bool {
    cancel.load(Ordering::Relaxed) || error.downcast_ref::<ModelLoadError>().is_some()
}

fn decode_worker_count(item_count: usize, resources: IndexingResources) -> usize {
    item_count.min(ResourceBudget::for_host(resources, true).decode_workers)
}

/// Wall-clock stage breakdown for one encoded batch.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct StageTiming {
    pub io_ms: u64,
    pub infer_ms: u64,
}

fn elapsed_ms(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}

/// Live sub-stage events emitted while encoding a cross-file batch.
#[derive(Clone, Copy)]
pub(super) enum BatchStage<'a> {
    /// Reading and decoding a specific file prior to model inference.
    Reading(&'a str),
    /// Submitting the prepared batch to `llama-server` for embedding inference.
    Embedding,
    /// Progress after completing one sub-batch inside a larger file batch.
    EmbeddingProgress { done: usize, total: usize },
}

/// Persistent values in `files.audio_vec`. Only `Pending` is tried again.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Soundtrack {
    Pending = 0,
    Indexed = 1,
    Silent = 2,
    OverLimit = 3,
    Undecodable = 4,
}

impl Soundtrack {
    pub(super) const fn from_db(value: i64) -> Self {
        match value {
            1 => Self::Indexed,
            2 => Self::Silent,
            3 => Self::OverLimit,
            4 => Self::Undecodable,
            _ => Self::Pending,
        }
    }
}

/// Marker error: it is what the file holds that cannot be indexed, so the same
/// bytes would fail again. Any other failure is one that may pass.
#[derive(Debug)]
pub(super) struct Undecodable(anyhow::Error);

impl Undecodable {
    fn mark(error: anyhow::Error) -> anyhow::Error {
        anyhow::Error::new(Self(error))
    }

    pub(super) fn because(reason: &'static str) -> anyhow::Error {
        Self::mark(anyhow::Error::msg(reason))
    }

    fn mark_unless_unread(error: anyhow::Error) -> anyhow::Error {
        if error.chain().any(is_read_failure) {
            error
        } else {
            Self::mark(error)
        }
    }
}

impl std::fmt::Display for Undecodable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl std::error::Error for Undecodable {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.0.source()
    }
}

fn classify_video_decode_error(err: anyhow::Error, cancel: &AtomicBool) -> anyhow::Error {
    if cancel.load(Ordering::Relaxed)
        || err
            .chain()
            .any(|cause| cause.is::<crate::video::ToolTimeout>() || is_read_failure(cause))
    {
        err
    } else {
        Undecodable::mark(err)
    }
}

fn is_read_failure(cause: &(dyn std::error::Error + 'static)) -> bool {
    let read = match cause.downcast_ref::<SymphoniaError>() {
        Some(SymphoniaError::IoError(error)) => Some(error),
        _ => cause.downcast_ref::<io::Error>(),
    };
    read.is_some_and(|error| {
        !matches!(
            error.kind(),
            io::ErrorKind::UnexpectedEof | io::ErrorKind::InvalidData
        )
    })
}

/// Output of encoding one local file: normalized vectors, optional extracted
/// lexical text (UTF-8 document body or audio/video metadata tags) for FTS5,
/// and optional per-vector millisecond segment spans for windowed audio/video.
pub(super) struct EncodedFile {
    pub vectors: Vec<f32>,
    pub text: Option<String>,
    pub spans: Vec<SegmentSpan>,
    pub soundtrack: Soundtrack,
}

#[cfg(test)]
impl EncodedFile {
    pub(super) const fn vectors_only(vectors: Vec<f32>) -> Self {
        Self {
            vectors,
            text: None,
            spans: Vec::new(),
            soundtrack: Soundtrack::Pending,
        }
    }
}

/// One uncached file handed to a cross-file bulk batch encoder.
pub(super) struct BatchInput<'a> {
    pub prepared: &'a PreparedFile,
    pub relative: &'a Path,
}

/// Completed encoding for one file inside a cross-file batch, paired with the
/// opened file metadata so SQLite can verify the file did not mutate mid-encode.
pub(super) struct BatchEncoded {
    pub opened: Metadata,
    pub encoded: EncodedFile,
}

fn read_image_bytes(file: File, path: &Path) -> Result<Vec<u8>> {
    if raw::is_raw(path) {
        let preview = raw::preview(file).context("Read camera RAW file")?;
        return Ok(preview.context("Unsupported camera RAW: no preview")?.jpeg);
    }
    let len = file.metadata()?.len();
    ensure!(len <= IMAGE_LIMIT, "Image exceeds the viewer's size limit");
    let capacity = usize::try_from(len).unwrap_or(0).saturating_add(1);
    let mut bytes = Vec::with_capacity(capacity);
    file.take(IMAGE_LIMIT + 1)
        .read_to_end(&mut bytes)
        .context("Read image file")?;
    ensure!(
        bytes.len() as u64 <= IMAGE_LIMIT,
        "Image exceeds the viewer's size limit"
    );
    Ok(bytes)
}

/// Decodes, downscales to `max_soft_tokens`, and EXIF-orients a bounded local
/// image file into tightly packed RGB8. JPEGs use DCT-scaled IDCT decoding
/// (`1/8`, `1/4`, `1/2`, `1`) followed by SIMD downscaling before orientation.
pub(super) fn decode_oriented_rgb(
    file: File,
    path: &Path,
    max_soft_tokens: usize,
) -> Result<RgbImage> {
    let bytes = read_image_bytes(file, path)?;
    decode_oriented_rgb_bytes(&bytes, max_soft_tokens)
}

fn decode_oriented_rgb_bytes(bytes: &[u8], max_soft_tokens: usize) -> Result<RgbImage> {
    if heif::is_heif(bytes) {
        return decode_heif(bytes, max_soft_tokens);
    }
    let format = image::guess_format(bytes).context("Identify image format")?;
    let mut decoder = ImageReader::with_format(Cursor::new(bytes), format).into_decoder()?;
    let orientation = decoder.orientation()?;
    let icc = decoder.icc_profile().ok().flatten();

    if format == ImageFormat::Jpeg
        && let Some(rgb) = decode_jpeg_fast(bytes, max_soft_tokens, orientation, icc.as_deref())
    {
        return Ok(rgb);
    }

    let mut image = decode_within(decoder, THUMBNAIL_PIXEL_BYTES)?;
    let (orig_w, orig_h) = (image.width(), image.height());
    ensure!(orig_w > 0 && orig_h > 0, "Empty image dimensions");
    let converter = SrgbConverter::from_icc(icc.as_deref());
    let convert_before_rgb8 = !matches!(
        image,
        DynamicImage::ImageRgb8(_) | DynamicImage::ImageRgba8(_)
    );
    if convert_before_rgb8 && converter.is_active() {
        converter.convert_dynamic(&mut image);
    }
    let rgb = image.into_rgb8();
    let mut scaled =
        if let Some((dst_w, dst_h)) = downscale_size_for_budget(orig_w, orig_h, max_soft_tokens) {
            let raw = resize_rgb_pixels(orig_w, orig_h, rgb.as_raw(), dst_w, dst_h)?;
            RgbImage::from_raw(dst_w, dst_h, raw).context("Build resized RGB image")?
        } else {
            rgb
        };
    if !convert_before_rgb8 {
        converter.convert_rgb8(&mut scaled);
    }
    let mut oriented = DynamicImage::ImageRgb8(scaled);
    oriented.apply_orientation(orientation);
    Ok(oriented.into_rgb8())
}

fn decode_heif(bytes: &[u8], max_soft_tokens: usize) -> Result<RgbImage> {
    let (width, height) = heif::size(bytes)?;
    let fit = downscale_size_for_budget(width, height, max_soft_tokens).unwrap_or((width, height));
    let rgb = heif::decode_fitting(bytes, fit, THUMBNAIL_PIXEL_BYTES)?.into_rgb8();
    if rgb.dimensions() == fit {
        return Ok(rgb);
    }
    let raw = resize_rgb_pixels(rgb.width(), rgb.height(), rgb.as_raw(), fit.0, fit.1)?;
    RgbImage::from_raw(fit.0, fit.1, raw).context("Build resized RGB image")
}

fn decode_jpeg_fast(
    bytes: &[u8],
    max_soft_tokens: usize,
    orientation: Orientation,
    icc: Option<&[u8]>,
) -> Option<RgbImage> {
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
    let target = downscale_size_for_budget(orig_w, orig_h, max_soft_tokens);
    if let Some((dst_w, dst_h)) = target {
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
            let rgb = if let Some((dst_w, dst_h)) = target
                && (dec_w != dst_w || dec_h != dst_h)
            {
                let pixels = resize_rgb_pixels(dec_w, dec_h, &decoded, dst_w, dst_h).ok()?;
                RgbImage::from_raw(dst_w, dst_h, pixels)?
            } else {
                RgbImage::from_raw(dec_w, dec_h, decoded)?
            };
            DynamicImage::ImageRgb8(rgb)
        }
        jpeg_decoder::PixelFormat::L8 => {
            let mut gray = DynamicImage::ImageLuma8(GrayImage::from_raw(dec_w, dec_h, decoded)?);
            converter.convert_dynamic(&mut gray);
            let rgb = gray.into_rgb8();
            let scaled = if let Some((dst_w, dst_h)) = target
                && (dec_w != dst_w || dec_h != dst_h)
            {
                let pixels = resize_rgb_pixels(dec_w, dec_h, rgb.as_raw(), dst_w, dst_h).ok()?;
                RgbImage::from_raw(dst_w, dst_h, pixels)?
            } else {
                rgb
            };
            DynamicImage::ImageRgb8(scaled)
        }
        _ => return None,
    };

    if matches!(out.pixel_format, jpeg_decoder::PixelFormat::RGB24) {
        converter.convert_dynamic(&mut image);
    }
    image.apply_orientation(orientation);
    Some(image.into_rgb8())
}

/// Returns whether `text` looks like a minified or generated single-line bundle
/// whose average line length far exceeds normal source code or prose.
pub(super) fn is_minified_text(text: &str) -> bool {
    if text.len() <= PASSAGE_TARGET_BYTES * 2 {
        return false;
    }
    let lines = text.bytes().filter(|&b| b == b'\n').count() + 1;
    (text.len() / lines) >= MINIFIED_AVG_LINE_BYTES
}

/// Returns whether a large (`> 24 KB`) text file is a dense structured dump
/// (numeric TSV/CSV tables, JSONL records, XML/HTML exports) whose token
/// density far exceeds natural prose.
pub(super) fn is_structured_dump(text: &str) -> bool {
    if text.len() < STRUCTURED_DUMP_MIN_BYTES {
        return false;
    }
    let sample_len = text.floor_char_boundary(text.len().min(16 * 1024));
    let sample = &text.as_bytes()[..sample_len];
    if sample.is_empty() {
        return false;
    }
    let dense_bytes = sample
        .iter()
        .filter(|&&b| {
            b.is_ascii_digit()
                || matches!(
                    b,
                    b'\t'
                        | b'{'
                        | b'}'
                        | b'['
                        | b']'
                        | b'<'
                        | b'>'
                        | b'"'
                        | b':'
                        | b';'
                        | b','
                        | b'='
                )
        })
        .count();
    dense_bytes * 100 >= sample.len() * 28
}

/// Splits `text` into token-budgeted natural-boundary passages targeting
/// [`PASSAGE_TARGET_TOKENS`] (~512 Gemma tokens, capped at [`PASSAGE_TARGET_BYTES`]).
/// Large structured dumps sample evenly across the whole document so dense
/// JSONL/XML/TSV/HTML exports get full-file semantic coverage without stalling.
pub(super) fn split_passages(text: &str) -> Vec<(&str, usize)> {
    if is_minified_text(text) {
        return split_sequential_passages(text, MINIFIED_MAX_PASSAGES);
    }
    if is_structured_dump(text) {
        return sample_structured_passages(text, STRUCTURED_MAX_PASSAGES);
    }
    split_sequential_passages(text, MAX_PASSAGES_PER_FILE)
}

fn split_sequential_passages(text: &str, max_passages: usize) -> Vec<(&str, usize)> {
    let mut passages = Vec::new();
    let mut rest = text;
    let mut offset = 0;
    while !rest.is_empty() && passages.len() < max_passages {
        let cut = choose_split_offset(rest);
        let (passage, tail) = rest.split_at(cut);
        offset += cut;
        rest = tail;
        if !passage.trim().is_empty() {
            passages.push((passage, offset));
        }
    }
    passages
}

/// Evenly samples up to `max_passages` non-overlapping token-budgeted windows
/// spanning the beginning, middle, and end of a large structured dump.
fn sample_structured_passages(text: &str, max_passages: usize) -> Vec<(&str, usize)> {
    if max_passages == 0 || text.is_empty() {
        return Vec::new();
    }
    let total = text.len();
    let stride = (total / max_passages).max(1);
    let mut passages = Vec::with_capacity(max_passages);
    let mut last_end = 0usize;
    for slot in 0..max_passages {
        let raw_start = (slot * stride).max(last_end);
        if raw_start >= total {
            break;
        }
        let start = if slot == 0 {
            0
        } else {
            let aligned = text.ceil_char_boundary(raw_start);
            // Snap forward to the next newline when nearby so JSONL/TSV rows stay intact.
            let lookahead_end = text.floor_char_boundary((aligned + 256).min(total));
            text.get(aligned..lookahead_end)
                .and_then(|s| s.find('\n'))
                .map_or(aligned, |nl| aligned + nl + 1)
        };
        if start >= total {
            break;
        }
        let Some(tail) = text.get(start..) else {
            break;
        };
        let cut = choose_split_offset(tail);
        let end = start + cut;
        last_end = end;
        let Some(slice) = text.get(start..end) else {
            break;
        };
        if !slice.trim().is_empty() {
            passages.push((slice, end));
        }
    }
    passages
}

fn token_budget_byte_limit(rest: &str) -> usize {
    let max_bytes = rest.len().min(PASSAGE_TARGET_BYTES);
    let mut quarter_tokens = 0usize;
    let target_quarters = PASSAGE_TARGET_TOKENS * 4;
    let bytes = rest.as_bytes();
    let mut byte_limit = max_bytes;
    for (ix, &b) in bytes.iter().take(max_bytes).enumerate() {
        quarter_tokens += match b {
            b'0'..=b'9' | 0x80..=0xFF => 4,
            b'\t' | b'\n' | b'\r' | b'!'..=b'/' | b':'..=b'@' | b'['..=b'`' | b'{'..=b'~' => 3,
            _ => 1,
        };
        if quarter_tokens >= target_quarters {
            byte_limit = (ix + 1).max(256).min(max_bytes);
            break;
        }
    }
    rest.floor_char_boundary(byte_limit)
        .max(rest.chars().next().map_or(0, char::len_utf8))
}

fn choose_split_offset(rest: &str) -> usize {
    let limit = token_budget_byte_limit(rest);
    if limit >= rest.len() {
        return rest.len();
    }
    let min_target = (limit / 2).min(PASSAGE_MIN_SPLIT_BYTES);
    let min_split = rest.ceil_char_boundary(min_target.min(limit));
    let Some(search) = rest.get(min_split..limit) else {
        return limit;
    };
    if let Some(pos) = search.rfind("\n\n") {
        return min_split + pos + 2;
    }
    if let Some(pos) = search.rfind('\n') {
        return min_split + pos + 1;
    }
    if let Some(pos) = search.rfind([' ', '\t']) {
        return min_split + pos + 1;
    }
    limit
}

/// Formats a document passage with its normalized relative file title for
/// `EmbeddingGemma` 2 retrieval.
pub(super) fn format_passage(relative_path: &Path, passage: &str) -> String {
    let title = relative_path.to_string_lossy().replace('\\', "/");
    format!("title: {title} | text: {passage}")
}

fn read_utf8_document(file: &mut File) -> Result<String> {
    ensure!(
        file.metadata()?.len() <= TEXT_LIMIT,
        "Text exceeds the viewer's size limit"
    );
    let mut bytes = Vec::new();
    file.by_ref()
        .take(TEXT_LIMIT + 1)
        .read_to_end(&mut bytes)
        .context("Read text file")?;
    ensure!(
        bytes.len() as u64 <= TEXT_LIMIT,
        "Text exceeds the viewer's size limit"
    );
    ensure!(!bytes.contains(&0), "Unsupported binary file");
    String::from_utf8(bytes).context("Unsupported text encoding (expected UTF-8)")
}

/// Encodes an in-memory clipboard image on demand through the shared [`Actor`]
/// for zero-import Stage Search queries without writing files to disk.
pub(super) fn encode_image_bytes(
    actor: &Actor<LiveBackend>,
    bytes: &[u8],
    settings: SearchSettings,
    media_vectors_enabled: bool,
    cancel: &Arc<AtomicBool>,
) -> Result<Vec<f32>> {
    ensure!(!cancel.load(Ordering::Relaxed), "Paused");
    ensure!(
        media_vectors_enabled,
        "Media encoder is not enabled or installed"
    );
    ensure!(
        bytes.len() as u64 <= IMAGE_LIMIT,
        "Clipboard image exceeds the viewer's size limit"
    );
    let tokens = settings.vision_detail.max_tokens();
    let rgb = decode_oriented_rgb_bytes(bytes, tokens)?;
    actor.encode_image_interactive(rgb, tokens, cancel)
}

/// Encodes an in-memory 16 kHz mono audio slice through the shared audio encoder.
pub(super) fn encode_audio_slice(
    actor: &Actor<LiveBackend>,
    pcm_16k_i16: &[i16],
    media_vectors_enabled: bool,
    cancel: &Arc<AtomicBool>,
) -> Result<Vec<f32>> {
    ensure!(!cancel.load(Ordering::Relaxed), "Paused");
    ensure!(
        media_vectors_enabled,
        "Media encoder is not enabled or installed"
    );
    ensure!(!pcm_16k_i16.is_empty(), "Audio slice is empty");
    let capped = pcm_16k_i16
        .len()
        .min(crate::audio::resample::ONE_SHOT_MAX_SAMPLES);
    let clip: Vec<f32> = pcm_16k_i16[..capped]
        .iter()
        .map(|&s| f32::from(s) / 32768.0)
        .collect();
    let mut out = actor.encode_audios_interactive(vec![clip], cancel)?;
    out.pop()
        .ok_or_else(|| anyhow::anyhow!("Missing audio slice embedding"))
}

/// Encodes an unindexed seed file on demand through the shared [`Actor`] for
/// interactive cross-modal "Find Similar" queries without mutating SQLite.
pub(super) fn encode_seed_vectors(
    actor: &Actor<LiveBackend>,
    path: &Path,
    settings: SearchSettings,
    media_vectors_enabled: bool,
    cancel: &Arc<AtomicBool>,
) -> Result<Vec<f32>> {
    use explorer::{HEAD_LEN, Viewer, viewer_for};

    ensure!(!cancel.load(Ordering::Relaxed), "Paused");
    let Some((mut file, _)) = open_regular(path)? else {
        anyhow::bail!("Seed file is not a regular file");
    };
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default();
    let mut head = Vec::with_capacity(HEAD_LEN);
    file.by_ref().take(HEAD_LEN as u64).read_to_end(&mut head)?;
    let viewer = viewer_for(name, &head);

    match viewer {
        Viewer::Image => {
            ensure!(
                media_vectors_enabled,
                "Media encoder is not enabled or installed"
            );
            let (fresh, _) = open_regular(path)?.context("Seed image is no longer readable")?;
            let tokens = settings.vision_detail.max_tokens();
            let rgb = decode_oriented_rgb(fresh, path, tokens)?;
            actor.encode_image_interactive(rgb, tokens, cancel)
        }
        Viewer::Audio => {
            ensure!(
                media_vectors_enabled,
                "Media encoder is not enabled or installed"
            );
            let (fresh, _) = open_regular(path)?.context("Seed audio is no longer readable")?;
            let (_, pcm_16k) = decode_mono_16k_from_file(fresh, path)?;
            let clips: Vec<Vec<f32>> = window_pcm_16k(&pcm_16k)
                .into_iter()
                .take(MAX_SEED_AUDIO_WINDOWS)
                .map(|w| w.samples)
                .collect();
            ensure!(!clips.is_empty(), "Empty audio seed file");
            let encoded = actor.encode_audios_interactive(clips, cancel)?;
            Ok(encoded.into_iter().flatten().collect())
        }
        Viewer::Video => {
            ensure!(
                media_vectors_enabled,
                "Media encoder is not enabled or installed"
            );
            let (meta, frames) =
                crate::video::extract_index_frames(path, MAX_SEED_VIDEO_FRAMES, cancel)?;
            ensure!(!frames.is_empty(), "No decodable frames in video seed");
            let video_tokens = settings.vision_detail.video_max_tokens();
            let frame_images: Vec<RgbImage> = frames.into_iter().map(|f| f.image).collect();
            let mut vectors: Vec<f32> = actor
                .encode_images_interactive(frame_images, video_tokens, cancel)?
                .into_iter()
                .flatten()
                .collect();
            if meta.has_audio
                && let Ok(Some((fresh, _))) = open_regular(path)
                && let Ok((_, pcm)) = decode_mono_16k_from_file(fresh, path)
            {
                let clips: Vec<Vec<f32>> = window_pcm_16k(&pcm)
                    .into_iter()
                    .take(3)
                    .map(|w| w.samples)
                    .collect();
                if !clips.is_empty() {
                    vectors.extend(
                        actor
                            .encode_audios_interactive(clips, cancel)?
                            .into_iter()
                            .flatten(),
                    );
                }
            }
            Ok(vectors)
        }
        Viewer::Markdown | Viewer::Code => {
            let (mut fresh, _) =
                open_regular(path)?.context("Seed text file is no longer readable")?;
            let text = read_utf8_document(&mut fresh)?;
            let passages: Vec<String> = split_passages(&text)
                .into_iter()
                .take(MAX_SEED_TEXT_PASSAGES)
                .map(|(p, _)| format_passage(Path::new(name), p))
                .collect();
            ensure!(!passages.is_empty(), "Empty text seed file");
            let encoded = actor.encode_passages_interactive(passages, cancel)?;
            Ok(encoded.into_iter().flatten().collect())
        }
        Viewer::Pdf | Viewer::Unsupported => anyhow::bail!("Unsupported seed file format"),
    }
}

struct TextSlot {
    opened: Metadata,
    text: String,
    vecs: Vec<Vec<f32>>,
}

fn encode_text_chunk(
    actor: &Actor<LiveBackend>,
    chunk: &[(usize, usize, String)],
    file_slots: &mut [Option<TextSlot>],
    out: &mut [Option<Result<BatchEncoded>>],
    cancel: &Arc<AtomicBool>,
) -> Result<()> {
    ensure!(!cancel.load(Ordering::Relaxed), "Paused");
    let texts: Vec<String> = chunk.iter().map(|(_, _, s)| s.clone()).collect();
    match actor.encode_passages(texts, cancel) {
        Ok(encoded) => {
            ensure!(
                encoded.len() == chunk.len(),
                "Encoder returned mismatched passage count"
            );
            for ((file_idx, p_idx, _), vec) in chunk.iter().zip(encoded) {
                if let Some(slot) = file_slots[*file_idx].as_mut() {
                    slot.vecs[*p_idx] = vec;
                }
            }
            Ok(())
        }
        Err(batch_err) => {
            if is_fatal_batch_error(&batch_err, cancel) {
                return Err(batch_err);
            }
            // Isolate the offending passage/file so one bad document never
            // aborts the entire indexing pass.
            for (file_idx, p_idx, text) in chunk {
                ensure!(!cancel.load(Ordering::Relaxed), "Paused");
                if out[*file_idx].is_some() {
                    continue;
                }
                match actor.encode_passages(vec![text.clone()], cancel) {
                    Ok(mut single) => {
                        if let (Some(slot), Some(vec)) =
                            (file_slots[*file_idx].as_mut(), single.pop())
                        {
                            slot.vecs[*p_idx] = vec;
                        }
                    }
                    Err(item_err) => {
                        if is_fatal_batch_error(&item_err, cancel) {
                            return Err(item_err);
                        }
                        file_slots[*file_idx] = None;
                        out[*file_idx] = Some(Err(item_err));
                    }
                }
            }
            Ok(())
        }
    }
}

pub(super) struct DecodedTextBatch {
    work: Vec<(usize, usize, String)>,
    file_slots: Vec<Option<TextSlot>>,
    out: Vec<Option<Result<BatchEncoded>>>,
}

pub(super) fn decode_text_files_batch(
    inputs: &[BatchInput<'_>],
    resources: IndexingResources,
    cancel: &Arc<AtomicBool>,
    mut on_reading: impl FnMut(&str),
) -> Result<(DecodedTextBatch, u64)> {
    struct ReadText {
        opened: Metadata,
        text: String,
        passages: Vec<String>,
    }

    let io_started = Instant::now();
    let read_results: Vec<Option<Result<ReadText>>> = parallel_map_streaming(
        inputs,
        resources,
        cancel,
        batch_input_name,
        |name| on_reading(name),
        |input| {
            let (mut file, opened) =
                open_regular(&input.prepared.path)?.context("File is no longer readable")?;
            let text = read_utf8_document(&mut file).map_err(Undecodable::mark_unless_unread)?;
            let passages: Vec<String> = split_passages(&text)
                .into_iter()
                .map(|(chunk, _)| format_passage(input.relative, chunk))
                .collect();
            ensure!(
                !passages.is_empty(),
                Undecodable::because("Empty text file")
            );
            Ok(ReadText {
                opened,
                text,
                passages,
            })
        },
    );
    ensure!(!cancel.load(Ordering::Relaxed), "Paused");
    let io_ms = elapsed_ms(io_started);

    let mut work: Vec<(usize, usize, String)> = Vec::new();
    let mut file_slots: Vec<Option<TextSlot>> = Vec::with_capacity(inputs.len());
    let mut out: Vec<Option<Result<BatchEncoded>>> = (0..inputs.len()).map(|_| None).collect();

    for (file_idx, res) in read_results.into_iter().enumerate() {
        match res.unwrap_or_else(|| Err(anyhow::anyhow!("Paused"))) {
            Ok(read) => {
                let count = read.passages.len();
                for (p_idx, formatted) in read.passages.into_iter().enumerate() {
                    work.push((file_idx, p_idx, formatted));
                }
                file_slots.push(Some(TextSlot {
                    opened: read.opened,
                    text: read.text,
                    vecs: vec![Vec::new(); count],
                }));
            }
            Err(err) => {
                file_slots.push(None);
                out[file_idx] = Some(Err(err));
            }
        }
    }

    work.sort_by_key(|(_, _, formatted)| formatted.len());
    Ok((
        DecodedTextBatch {
            work,
            file_slots,
            out,
        },
        io_ms,
    ))
}

pub(super) fn embed_decoded_text_batch(
    actor: &Actor<LiveBackend>,
    mut decoded: DecodedTextBatch,
    cancel: &Arc<AtomicBool>,
    mut on_stage: impl FnMut(BatchStage<'_>),
) -> Result<(Vec<Result<BatchEncoded>>, u64)> {
    let total_passages = decoded.work.len();
    let infer_started = Instant::now();
    if total_passages > 0 {
        on_stage(BatchStage::Embedding);
    }
    let settings = actor.settings();
    let batch_size = passage_batch_size(settings);
    let max_tokens = flush_batch_max_tokens(settings);
    let mut done_passages = 0usize;
    let mut start = 0usize;
    while start < total_passages {
        let mut end = start;
        let mut est_tokens = 0usize;
        while end < total_passages && (end - start) < batch_size {
            let tok = estimate_text_tokens(&decoded.work[end].2);
            if end > start && est_tokens.saturating_add(tok) > max_tokens {
                break;
            }
            est_tokens = est_tokens.saturating_add(tok);
            end += 1;
        }
        encode_text_chunk(
            actor,
            &decoded.work[start..end],
            &mut decoded.file_slots,
            &mut decoded.out,
            cancel,
        )?;
        done_passages += end - start;
        if done_passages < total_passages {
            on_stage(BatchStage::EmbeddingProgress {
                done: done_passages,
                total: total_passages,
            });
        }
        start = end;
    }
    let infer_ms = if total_passages > 0 {
        elapsed_ms(infer_started)
    } else {
        0
    };

    let encoded = assemble_text_batch(decoded.out, decoded.file_slots);
    Ok((encoded, infer_ms))
}

/// Cross-file length-bucketed batch encoder for normal text files (`<= 64 KB`).
pub(super) fn encode_text_files_batch(
    actor: &Actor<LiveBackend>,
    inputs: &[BatchInput<'_>],
    cancel: &Arc<AtomicBool>,
    mut on_stage: impl FnMut(BatchStage<'_>),
) -> Result<(Vec<Result<BatchEncoded>>, StageTiming)> {
    let (decoded, io_ms) =
        decode_text_files_batch(inputs, actor.settings().resources, cancel, |name| {
            on_stage(BatchStage::Reading(name));
        })?;
    let (encoded, infer_ms) = embed_decoded_text_batch(actor, decoded, cancel, on_stage)?;
    Ok((encoded, StageTiming { io_ms, infer_ms }))
}

fn assemble_text_batch(
    out: Vec<Option<Result<BatchEncoded>>>,
    file_slots: Vec<Option<TextSlot>>,
) -> Vec<Result<BatchEncoded>> {
    out.into_iter()
        .zip(file_slots)
        .map(|(err_slot, ok_slot)| {
            if let Some(err) = err_slot {
                return err;
            }
            let slot = ok_slot.context("Missing text encoding slot")?;
            let flat: Vec<f32> = slot.vecs.into_iter().flatten().collect();
            ensure!(!flat.is_empty(), "Empty text file");
            Ok(BatchEncoded {
                opened: slot.opened,
                encoded: EncodedFile {
                    vectors: flat,
                    text: Some(slot.text),
                    spans: Vec::new(),
                    soundtrack: Soundtrack::Pending,
                },
            })
        })
        .collect()
}

fn encode_image_chunk(
    actor: &Actor<LiveBackend>,
    chunk: Vec<RgbImage>,
    max_soft_tokens: usize,
    cancel: &Arc<AtomicBool>,
    unique_vectors: &mut Vec<Result<Vec<f32>>>,
) -> Result<()> {
    ensure!(!cancel.load(Ordering::Relaxed), "Paused");
    let count = chunk.len();
    let fallback_copy = (count > 1).then(|| chunk.clone());
    match actor.encode_images(chunk, max_soft_tokens, cancel) {
        Ok(encoded) => {
            ensure!(
                encoded.len() == count,
                "Encoder returned mismatched image count"
            );
            unique_vectors.extend(encoded.into_iter().map(Ok));
            Ok(())
        }
        Err(batch_err) => {
            if is_fatal_batch_error(&batch_err, cancel) {
                return Err(batch_err);
            }
            if let Some(items) = fallback_copy {
                for img in items {
                    ensure!(!cancel.load(Ordering::Relaxed), "Paused");
                    match actor.encode_image(img, max_soft_tokens, cancel) {
                        Ok(vec) => unique_vectors.push(Ok(vec)),
                        Err(item_err) => {
                            if is_fatal_batch_error(&item_err, cancel) {
                                return Err(item_err);
                            }
                            unique_vectors.push(Err(item_err));
                        }
                    }
                }
            } else {
                unique_vectors.push(Err(batch_err));
            }
            Ok(())
        }
    }
}

/// Pre-decoded, EXIF-oriented, SIMD-downscaled, and SHA-256 deduplicated image
/// batch ready to submit to `llama-server` without touching the filesystem.
pub(super) struct DecodedImageBatch {
    unique_images: Vec<RgbImage>,
    file_map: Vec<Result<(Metadata, usize, Option<String>)>>,
}

/// Reads, hashes, decodes, EXIF-orients, and SIMD-downscales an image batch on
/// parallel workers so it can be overlapped ahead of GPU/CPU inference.
pub(super) fn decode_image_files_batch(
    inputs: &[BatchInput<'_>],
    max_soft_tokens: usize,
    resources: IndexingResources,
    cancel: &Arc<AtomicBool>,
    mut on_reading: impl FnMut(&str),
) -> Result<(DecodedImageBatch, u64)> {
    struct DecodedImg {
        opened: Metadata,
        digest: [u8; 32],
        rgb: RgbImage,
        fts_text: Option<String>,
    }

    let io_started = Instant::now();
    let decoded_results: Vec<Option<Result<DecodedImg>>> = parallel_map_streaming(
        inputs,
        resources,
        cancel,
        batch_input_name,
        |name| on_reading(name),
        |input| {
            let (file, opened) =
                open_regular(&input.prepared.path)?.context("File is no longer readable")?;
            let path = &input.prepared.path;
            let bytes = read_image_bytes(file, path).map_err(Undecodable::mark_unless_unread)?;
            let digest: [u8; 32] = Sha256::digest(&bytes).into();
            let fts_text = if raw::is_raw(path) {
                crate::metadata::extract_searchable_prompt_text(path)
            } else {
                crate::metadata::extract_searchable_prompt_bytes(&bytes)
            };
            let rgb =
                decode_oriented_rgb_bytes(&bytes, max_soft_tokens).map_err(Undecodable::mark)?;
            Ok(DecodedImg {
                opened,
                digest,
                rgb,
                fts_text,
            })
        },
    );
    ensure!(!cancel.load(Ordering::Relaxed), "Paused");
    let io_ms = elapsed_ms(io_started);

    let mut unique_index: HashMap<[u8; 32], usize> = HashMap::new();
    let mut unique_images: Vec<RgbImage> = Vec::new();
    let mut file_map: Vec<Result<(Metadata, usize, Option<String>)>> =
        Vec::with_capacity(inputs.len());

    for res in decoded_results {
        match res.unwrap_or_else(|| Err(anyhow::anyhow!("Paused"))) {
            Ok(item) => {
                let idx = if let Some(&existing) = unique_index.get(&item.digest) {
                    existing
                } else {
                    let idx = unique_images.len();
                    unique_index.insert(item.digest, idx);
                    unique_images.push(item.rgb);
                    idx
                };
                file_map.push(Ok((item.opened, idx, item.fts_text)));
            }
            Err(err) => file_map.push(Err(err)),
        }
    }

    Ok((
        DecodedImageBatch {
            unique_images,
            file_map,
        },
        io_ms,
    ))
}

fn bucket_images_by_dimensions(images: Vec<RgbImage>) -> (Vec<usize>, Vec<RgbImage>) {
    let mut indexed: Vec<(usize, RgbImage)> = images.into_iter().enumerate().collect();
    indexed.sort_by_key(|(_, img)| (img.width(), img.height()));
    let order = indexed.iter().map(|(orig_idx, _)| *orig_idx).collect();
    let sorted = indexed.into_iter().map(|(_, img)| img).collect();
    (order, sorted)
}

fn restore_by_order<T>(order: Vec<usize>, sorted: Vec<T>) -> Vec<Option<T>> {
    let mut restored: Vec<Option<T>> = (0..order.len()).map(|_| None).collect();
    for (orig_idx, value) in order.into_iter().zip(sorted) {
        restored[orig_idx] = Some(value);
    }
    restored
}

pub(super) fn embed_decoded_image_batch(
    actor: &Actor<LiveBackend>,
    decoded: DecodedImageBatch,
    max_soft_tokens: usize,
    cancel: &Arc<AtomicBool>,
    mut on_stage: impl FnMut(BatchStage<'_>),
) -> Result<(Vec<Result<BatchEncoded>>, u64)> {
    let unique_total = decoded.unique_images.len();
    let (order, sorted_images) = bucket_images_by_dimensions(decoded.unique_images);

    let mut sorted_vectors: Vec<Result<Vec<f32>>> = Vec::with_capacity(unique_total);
    let infer_started = Instant::now();
    if unique_total > 0 {
        on_stage(BatchStage::Embedding);
    }
    let batch_size = media_batch_size(actor.settings());
    let mut iter = sorted_images.into_iter();
    loop {
        let chunk: Vec<RgbImage> = iter.by_ref().take(batch_size).collect();
        if chunk.is_empty() {
            break;
        }
        encode_image_chunk(actor, chunk, max_soft_tokens, cancel, &mut sorted_vectors)?;
        if sorted_vectors.len() < unique_total {
            on_stage(BatchStage::EmbeddingProgress {
                done: sorted_vectors.len(),
                total: unique_total,
            });
        }
    }
    let infer_ms = if unique_total > 0 {
        elapsed_ms(infer_started)
    } else {
        0
    };

    let unique_vectors = restore_by_order(order, sorted_vectors);

    let results = decoded
        .file_map
        .into_iter()
        .map(|entry| {
            let (opened, idx, fts_text) = entry?;
            let vec = match unique_vectors.get(idx).and_then(Option::as_ref) {
                Some(Ok(v)) => v.clone(),
                Some(Err(err)) => return Err(anyhow::anyhow!("{err:#}")),
                None => anyhow::bail!("Missing image vector"),
            };
            Ok(BatchEncoded {
                opened,
                encoded: EncodedFile {
                    vectors: vec,
                    text: fts_text,
                    spans: Vec::new(),
                    soundtrack: Soundtrack::Pending,
                },
            })
        })
        .collect();
    Ok((results, infer_ms))
}

/// Cross-file parallel DCT/SIMD image pre-decoder + in-batch SHA-256 content
/// deduplication + batched vision inference.
pub(super) fn encode_image_files_batch(
    actor: &Actor<LiveBackend>,
    inputs: &[BatchInput<'_>],
    max_soft_tokens: usize,
    cancel: &Arc<AtomicBool>,
    mut on_stage: impl FnMut(BatchStage<'_>),
) -> Result<(Vec<Result<BatchEncoded>>, StageTiming)> {
    let (decoded, io_ms) = decode_image_files_batch(
        inputs,
        max_soft_tokens,
        actor.settings().resources,
        cancel,
        |name| {
            on_stage(BatchStage::Reading(name));
        },
    )?;
    let (results, infer_ms) =
        embed_decoded_image_batch(actor, decoded, max_soft_tokens, cancel, on_stage)?;
    Ok((results, StageTiming { io_ms, infer_ms }))
}

struct DecodedAudioFile {
    opened: Metadata,
    fts_text: Option<String>,
    windows: Vec<AudioWindow>,
}

fn fail_if_unreadable(file: &mut File) -> io::Result<()> {
    let _head = file.read(&mut [0])?;
    file.rewind()
}

fn decode_audio_windows(mut file: File, path: &Path) -> Result<(AudioMetadata, Vec<AudioWindow>)> {
    fail_if_unreadable(&mut file).context("Read audio file")?;
    let (meta, pcm_16k) =
        decode_mono_16k_from_file(file, path).map_err(Undecodable::mark_unless_unread)?;
    let windows = window_pcm_16k(&pcm_16k);
    ensure!(
        !windows.is_empty(),
        Undecodable::because("Empty audio file")
    );
    Ok((meta, windows))
}

fn decode_audio_input(input: &BatchInput<'_>) -> Result<DecodedAudioFile> {
    let (file, opened) =
        open_regular(&input.prepared.path)?.context("File is no longer readable")?;
    let (meta, windows) = decode_audio_windows(file, input.relative)?;
    let fts_text = meta.fts_text();
    Ok(DecodedAudioFile {
        opened,
        fts_text: (!fts_text.trim().is_empty()).then_some(fts_text),
        windows,
    })
}

struct AudioSlot {
    opened: Metadata,
    text: Option<String>,
    spans: Vec<SegmentSpan>,
    vecs: Vec<Vec<f32>>,
}

fn encode_audio_chunk(
    actor: &Actor<LiveBackend>,
    chunk: Vec<(usize, usize, Vec<f32>)>,
    file_slots: &mut [Option<AudioSlot>],
    out: &mut [Option<Result<BatchEncoded>>],
    cancel: &Arc<AtomicBool>,
) -> Result<()> {
    ensure!(!cancel.load(Ordering::Relaxed), "Paused");
    let coords: Vec<(usize, usize)> = chunk.iter().map(|&(f, w, _)| (f, w)).collect();
    let clips: Vec<Vec<f32>> = chunk.iter().map(|(_, _, s)| s.clone()).collect();
    match actor.encode_audios(clips, cancel) {
        Ok(encoded) => {
            ensure!(
                encoded.len() == coords.len(),
                "Encoder returned mismatched audio window count"
            );
            for ((file_idx, w_idx), vec) in coords.into_iter().zip(encoded) {
                if let Some(slot) = file_slots[file_idx].as_mut() {
                    slot.vecs[w_idx] = vec;
                }
            }
            Ok(())
        }
        Err(batch_err) => {
            if is_fatal_batch_error(&batch_err, cancel) {
                return Err(batch_err);
            }
            for (file_idx, w_idx, samples) in chunk {
                ensure!(!cancel.load(Ordering::Relaxed), "Paused");
                if out[file_idx].is_some() {
                    continue;
                }
                match actor.encode_audios(vec![samples], cancel) {
                    Ok(mut single) => {
                        if let (Some(slot), Some(vec)) =
                            (file_slots[file_idx].as_mut(), single.pop())
                        {
                            slot.vecs[w_idx] = vec;
                        }
                    }
                    Err(item_err) => {
                        if is_fatal_batch_error(&item_err, cancel) {
                            return Err(item_err);
                        }
                        file_slots[file_idx] = None;
                        out[file_idx] = Some(Err(item_err));
                    }
                }
            }
            Ok(())
        }
    }
}

pub(super) struct DecodedAudioBatch {
    work: Vec<(usize, usize, Vec<f32>)>,
    file_slots: Vec<Option<AudioSlot>>,
    out: Vec<Option<Result<BatchEncoded>>>,
}

pub(super) fn decode_audio_files_batch(
    inputs: &[BatchInput<'_>],
    resources: IndexingResources,
    cancel: &Arc<AtomicBool>,
    mut on_reading: impl FnMut(&str),
) -> Result<(DecodedAudioBatch, u64)> {
    let io_started = Instant::now();
    let decoded_results: Vec<Option<Result<DecodedAudioFile>>> = parallel_map_streaming(
        inputs,
        resources,
        cancel,
        batch_input_name,
        |name| on_reading(name),
        decode_audio_input,
    );
    ensure!(!cancel.load(Ordering::Relaxed), "Paused");
    let io_ms = elapsed_ms(io_started);

    let mut work: Vec<(usize, usize, Vec<f32>)> = Vec::new();
    let mut file_slots: Vec<Option<AudioSlot>> = Vec::with_capacity(inputs.len());
    let mut out: Vec<Option<Result<BatchEncoded>>> = (0..inputs.len()).map(|_| None).collect();

    for (file_idx, res) in decoded_results.into_iter().enumerate() {
        match res.unwrap_or_else(|| Err(anyhow::anyhow!("Paused"))) {
            Ok(decoded) => {
                let mut spans = Vec::with_capacity(decoded.windows.len());
                let count = decoded.windows.len();
                for (w_idx, window) in decoded.windows.into_iter().enumerate() {
                    spans.push(SegmentSpan {
                        start_ms: window.start_ms,
                        end_ms: window.end_ms,
                    });
                    work.push((file_idx, w_idx, window.samples));
                }
                file_slots.push(Some(AudioSlot {
                    opened: decoded.opened,
                    text: decoded.fts_text,
                    spans,
                    vecs: vec![Vec::new(); count],
                }));
            }
            Err(err) => {
                file_slots.push(None);
                out[file_idx] = Some(Err(err));
            }
        }
    }

    Ok((
        DecodedAudioBatch {
            work,
            file_slots,
            out,
        },
        io_ms,
    ))
}

pub(super) fn embed_decoded_audio_batch(
    actor: &Actor<LiveBackend>,
    mut decoded: DecodedAudioBatch,
    cancel: &Arc<AtomicBool>,
    mut on_stage: impl FnMut(BatchStage<'_>),
) -> Result<(Vec<Result<BatchEncoded>>, u64)> {
    let total_windows = decoded.work.len();
    let infer_started = Instant::now();
    if total_windows > 0 {
        on_stage(BatchStage::Embedding);
    }
    let batch_size = media_batch_size(actor.settings());
    let mut done_windows = 0usize;
    let mut iter = decoded.work.into_iter();
    loop {
        let chunk: Vec<(usize, usize, Vec<f32>)> = iter.by_ref().take(batch_size).collect();
        if chunk.is_empty() {
            break;
        }
        let count = chunk.len();
        encode_audio_chunk(
            actor,
            chunk,
            &mut decoded.file_slots,
            &mut decoded.out,
            cancel,
        )?;
        done_windows += count;
        if done_windows < total_windows {
            on_stage(BatchStage::EmbeddingProgress {
                done: done_windows,
                total: total_windows,
            });
        }
    }
    let infer_ms = if total_windows > 0 {
        elapsed_ms(infer_started)
    } else {
        0
    };

    let encoded = decoded
        .out
        .into_iter()
        .zip(decoded.file_slots)
        .map(|(err_slot, ok_slot)| {
            if let Some(err) = err_slot {
                return err;
            }
            let slot = ok_slot.context("Missing audio encoding slot")?;
            Ok(BatchEncoded {
                opened: slot.opened,
                encoded: EncodedFile {
                    vectors: slot.vecs.into_iter().flatten().collect(),
                    text: slot.text,
                    spans: slot.spans,
                    soundtrack: Soundtrack::Pending,
                },
            })
        })
        .collect();
    Ok((encoded, infer_ms))
}

/// Cross-file parallel audio decoder/resampler + batched 16 kHz audio inference.
pub(super) fn encode_audio_files_batch(
    actor: &Actor<LiveBackend>,
    inputs: &[BatchInput<'_>],
    cancel: &Arc<AtomicBool>,
    mut on_stage: impl FnMut(BatchStage<'_>),
) -> Result<(Vec<Result<BatchEncoded>>, StageTiming)> {
    let (decoded, io_ms) =
        decode_audio_files_batch(inputs, actor.settings().resources, cancel, |name| {
            on_stage(BatchStage::Reading(name));
        })?;
    let (encoded, infer_ms) = embed_decoded_audio_batch(actor, decoded, cancel, on_stage)?;
    Ok((encoded, StageTiming { io_ms, infer_ms }))
}

fn batch_input_name(input: &BatchInput<'_>) -> String {
    input
        .relative
        .file_name()
        .unwrap_or(input.relative.as_os_str())
        .to_string_lossy()
        .into_owned()
}

/// Runs `work` over `items` on several threads. The results are in the
/// items' order, one for each: `None` for those `cancel` left out.
fn parallel_map_streaming<T, R, F, L, P>(
    items: &[T],
    resources: IndexingResources,
    cancel: &AtomicBool,
    label_of: L,
    mut on_item: P,
    work: F,
) -> Vec<Option<Result<R>>>
where
    T: Sync,
    R: Send,
    F: Fn(&T) -> Result<R> + Sync,
    L: Fn(&T) -> String + Sync,
    P: FnMut(&str),
{
    let work = |item: &T| {
        catch_unwind(AssertUnwindSafe(|| work(item)))
            .unwrap_or_else(|_| Err(Undecodable::because("The decoder failed on this file")))
    };
    let workers = decode_worker_count(items.len(), resources);
    if workers <= 1 || items.len() <= 1 {
        let mut results = Vec::with_capacity(items.len());
        for item in items {
            if cancel.load(Ordering::Relaxed) {
                results.push(None);
                continue;
            }
            on_item(&label_of(item));
            results.push(Some(work(item)));
        }
        return results;
    }
    let chunk_len = items.len().div_ceil(workers);
    let mut results = Vec::with_capacity(items.len());
    std::thread::scope(|scope| {
        let (tx, rx) = mpsc::channel::<String>();
        let handles: Vec<_> = items
            .chunks(chunk_len)
            .map(|slice| {
                let f = &work;
                let l = &label_of;
                let tx = tx.clone();
                scope.spawn(move || {
                    let mut part = Vec::with_capacity(slice.len());
                    for item in slice {
                        if cancel.load(Ordering::Relaxed) {
                            part.push(None);
                            continue;
                        }
                        let _sent = tx.send(l(item));
                        part.push(Some(f(item)));
                    }
                    part
                })
            })
            .collect();
        drop(tx);
        while let Ok(name) = rx.recv() {
            on_item(&name);
        }
        for handle in handles {
            match handle.join() {
                Ok(part) => results.extend(part),
                Err(panic) => resume_unwind(panic),
            }
        }
    });
    results
}

/// Target metadata describing a local file being encoded into semantic vectors.
pub(super) struct EncodeTarget<'a> {
    pub abs_path: &'a Path,
    pub relative_path: &'a Path,
    pub kind: MediaKind,
    pub settings: SearchSettings,
    pub media_vectors_enabled: bool,
}

/// Reads and encodes a local file through the shared [`Actor`], submitting
/// uncached text passages, video frames, and audio windows in batches while
/// checkpointing long documents and multi-segment media per segment.
pub(super) fn encode_file(
    actor: &Actor<LiveBackend>,
    source: super::index::SourceFile,
    target: &EncodeTarget<'_>,
    cancel: &Arc<AtomicBool>,
    log: &super::Journal,
    mut progress: impl FnMut(usize, usize),
) -> Result<EncodedFile> {
    log.event(
        "encoding",
        serde_json::json!({"path":target.relative_path.to_string_lossy(),"kind":target.kind as u8}),
    )?;
    progress(0, 0);
    match target.kind {
        MediaKind::Image => unreachable!("images are encoded in batches, not one by one"),
        MediaKind::Audio => {
            encode_audio_file(actor, source, cancel, target.relative_path, log, progress)
        }
        MediaKind::Video => encode_video_file(actor, source, target, cancel, log, progress),
        MediaKind::Text => {
            encode_text_file(actor, source, cancel, target.relative_path, log, progress)
        }
    }
}

fn encode_text_file(
    actor: &Actor<LiveBackend>,
    mut source: super::index::SourceFile,
    cancel: &Arc<AtomicBool>,
    relative_path: &Path,
    log: &super::Journal,
    mut progress: impl FnMut(usize, usize),
) -> Result<EncodedFile> {
    let text = read_utf8_document(&mut source.file).map_err(Undecodable::mark_unless_unread)?;
    let minified = is_minified_text(&text);
    let passages = split_passages(&text);
    ensure!(
        !passages.is_empty(),
        Undecodable::because("Empty text file")
    );

    let cache_passages = text.len() as u64 > super::index::PASSAGE_CACHE_MIN;
    let mut vectors = Vec::with_capacity(passages.len() * WIDTH);
    let mut reused = 0usize;
    let mut progress_state = TextProgress {
        total_bytes: passages.last().map_or(text.len(), |&(_, end)| end).max(1),
        log_milestones: cache_passages,
        relative_path,
        log,
        milestone: 0,
        displayed: None,
        progress: &mut progress,
    };
    let (batch_size, max_tokens) = (
        passage_batch_size(actor.settings()),
        flush_batch_max_tokens(actor.settings()),
    );
    let mut pending: Vec<(String, usize)> = Vec::with_capacity(batch_size);
    let mut pending_tokens = 0usize;
    for (passage, end_offset) in passages {
        ensure!(!cancel.load(Ordering::Relaxed), "Paused");
        let formatted = format_passage(relative_path, passage);
        if cache_passages && let Some(cached) = source.cached_passage(&formatted)? {
            flush_passage_batch(
                actor,
                &source,
                &mut pending,
                cache_passages,
                cancel,
                &mut vectors,
                &mut progress_state,
            )?;
            pending_tokens = 0;
            vectors.extend(cached);
            reused += 1;
            progress_state.report(end_offset)?;
            continue;
        }
        let est_tokens = estimate_text_tokens(&formatted);
        if !pending.is_empty()
            && (pending.len() >= batch_size
                || pending_tokens.saturating_add(est_tokens) > max_tokens)
        {
            flush_passage_batch(
                actor,
                &source,
                &mut pending,
                cache_passages,
                cancel,
                &mut vectors,
                &mut progress_state,
            )?;
            pending_tokens = 0;
        }
        pending_tokens = pending_tokens.saturating_add(est_tokens);
        pending.push((formatted, end_offset));
    }
    flush_passage_batch(
        actor,
        &source,
        &mut pending,
        cache_passages,
        cancel,
        &mut vectors,
        &mut progress_state,
    )?;

    if cache_passages || minified {
        log.event(
            "document_encoded",
            json!({"path": relative_path.to_string_lossy(), "passages": vectors.len() / WIDTH, "reused": reused, "minified": minified}),
        )?;
    }
    ensure!(!vectors.is_empty(), "Empty text file");
    Ok(EncodedFile {
        vectors,
        text: Some(text),
        spans: Vec::new(),
        soundtrack: Soundtrack::Pending,
    })
}

fn video_frame_digest(timestamp_ms: u64, vision_tokens: usize, rgb: &RgbImage) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(b"video-frame:v2:");
    hasher.update(timestamp_ms.to_le_bytes());
    hasher.update((vision_tokens as u64).to_le_bytes());
    hasher.update(rgb.width().to_le_bytes());
    hasher.update(rgb.height().to_le_bytes());
    hasher.update(rgb.as_raw());
    hasher.finalize().into()
}

/// Keep the visual vectors even when an optional soundtrack cannot be
/// decoded. Only an actual audio window or a known permanent skip satisfies
/// a later audio-enabled pass for this file stamp.
fn video_audio_windows(
    file: File,
    path: &Path,
    has_audio: bool,
    enabled: bool,
) -> (Soundtrack, Vec<AudioWindow>) {
    if !has_audio {
        return (Soundtrack::Silent, Vec::new());
    }
    if file
        .metadata()
        .is_ok_and(|meta| meta.len() > crate::audio::AUDIO_FILE_LIMIT)
    {
        return (Soundtrack::OverLimit, Vec::new());
    }
    if !enabled {
        return (Soundtrack::Pending, Vec::new());
    }
    match decode_audio_windows(file, path) {
        Ok((_, windows)) => (Soundtrack::Indexed, windows),
        Err(error) if error.is::<Undecodable>() => (Soundtrack::Undecodable, Vec::new()),
        Err(_) => (Soundtrack::Pending, Vec::new()),
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal helper factoring out batched keyframe encoding from encode_video_file"
)]
fn encode_video_frames(
    actor: &Actor<LiveBackend>,
    cache: &super::index::SegmentCache<'_>,
    frames: &[crate::video::decode::DecodedVideoFrame],
    duration_ms: u64,
    cache_segments: bool,
    video_tokens: usize,
    batch_size: usize,
    cancel: &Arc<AtomicBool>,
    mut on_done: impl FnMut(usize),
) -> Result<(Vec<f32>, Vec<SegmentSpan>, usize)> {
    let mut frame_vecs: Vec<Option<Vec<f32>>> = vec![None; frames.len()];
    let mut frame_spans = Vec::with_capacity(frames.len());
    let mut uncached: Vec<(usize, Option<[u8; 32]>, RgbImage)> = Vec::new();
    let mut reused = 0usize;

    for (idx, frame) in frames.iter().enumerate() {
        let start_ms = frame.timestamp_ms;
        let end_ms = frames
            .get(idx + 1)
            .map_or(duration_ms.max(start_ms), |next| next.timestamp_ms)
            .max(start_ms);
        frame_spans.push(SegmentSpan { start_ms, end_ms });
        let digest =
            cache_segments.then(|| video_frame_digest(start_ms, video_tokens, &frame.image));
        if let Some(digest) = digest
            && let Some(cached) = cache.cached_digest(&digest)?
        {
            frame_vecs[idx] = Some(cached);
            reused += 1;
            on_done(1);
        } else {
            uncached.push((idx, digest, frame.image.clone()));
        }
    }

    let mut iter = uncached.into_iter();
    loop {
        let chunk: Vec<_> = iter.by_ref().take(batch_size).collect();
        if chunk.is_empty() {
            break;
        }
        ensure!(!cancel.load(Ordering::Relaxed), "Paused");
        let meta_info: Vec<(usize, Option<[u8; 32]>)> =
            chunk.iter().map(|&(i, d, _)| (i, d)).collect();
        let imgs: Vec<RgbImage> = chunk.into_iter().map(|(_, _, img)| img).collect();
        let encoded = actor.encode_images(imgs, video_tokens, cancel)?;
        ensure!(
            encoded.len() == meta_info.len(),
            "Mismatched video frame count"
        );
        for ((idx, digest), vec) in meta_info.into_iter().zip(encoded) {
            if let Some(digest) = digest {
                cache.store_digest(&digest, &vec)?;
            }
            frame_vecs[idx] = Some(vec);
            on_done(1);
        }
    }

    let mut flat = Vec::with_capacity(frames.len() * WIDTH);
    for vec in frame_vecs {
        flat.extend(vec.context("Missing encoded video frame vector")?);
    }
    Ok((flat, frame_spans, reused))
}

pub(super) struct DecodedVideoFile {
    pub opened: Metadata,
    meta: crate::video::decode::VideoMetadata,
    frames: Vec<crate::video::decode::DecodedVideoFrame>,
    soundtrack: Soundtrack,
    audio_windows: Vec<AudioWindow>,
}

pub(super) fn decode_video_for_index(
    abs_path: &Path,
    relative_path: &Path,
    media_vectors_enabled: bool,
    resources: IndexingResources,
    cancel: &AtomicBool,
) -> Result<(DecodedVideoFile, u64)> {
    ensure!(!cancel.load(Ordering::Relaxed), "Paused");
    let io_started = Instant::now();
    let (mut file, opened) = open_regular(abs_path)?.context("File is no longer readable")?;
    fail_if_unreadable(&mut file).context("Read video file")?;
    let max_threads = ResourceBudget::for_host(resources, true).ffmpeg_threads;
    let (meta, frames) = crate::video::extract_index_frames_with_threads(
        abs_path,
        MAX_VIDEO_INDEX_FRAMES,
        max_threads,
        cancel,
    )
    .map_err(|err| classify_video_decode_error(err, cancel))?;
    ensure!(
        !frames.is_empty(),
        Undecodable::because("No decodable frames in video")
    );
    let (soundtrack, audio_windows) =
        video_audio_windows(file, relative_path, meta.has_audio, media_vectors_enabled);
    Ok((
        DecodedVideoFile {
            opened,
            meta,
            frames,
            soundtrack,
            audio_windows,
        },
        elapsed_ms(io_started),
    ))
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal helper embedding a pre-decoded video file with resumable segment caching"
)]
pub(super) fn embed_decoded_video_file(
    actor: &Actor<LiveBackend>,
    cache: &super::index::SegmentCache<'_>,
    decoded: DecodedVideoFile,
    settings: SearchSettings,
    relative_path: &Path,
    cancel: &Arc<AtomicBool>,
    log: &super::Journal,
    mut progress: impl FnMut(usize, usize),
) -> Result<(EncodedFile, u64)> {
    let infer_started = Instant::now();
    let total_segments = decoded.frames.len() + decoded.audio_windows.len();
    let cache_segments = total_segments > 1;
    let video_tokens = settings.vision_detail.video_max_tokens();
    let batch_size = media_batch_size(settings);
    let mut done = 0usize;

    let (mut vectors, mut spans, mut reused) = encode_video_frames(
        actor,
        cache,
        &decoded.frames,
        decoded.meta.duration_ms,
        cache_segments,
        video_tokens,
        batch_size,
        cancel,
        |step| {
            done += step;
            if total_segments > 1 {
                progress(done, total_segments);
            }
        },
    )?;

    let (audio_vecs, audio_spans, audio_reused) = encode_audio_windows(
        actor,
        cache,
        decoded.audio_windows,
        cache_segments,
        batch_size,
        cancel,
        |step| {
            done += step;
            if total_segments > 1 {
                progress(done, total_segments);
            }
        },
    )?;
    reused += audio_reused;
    vectors.extend(audio_vecs);
    spans.extend(audio_spans);

    if cache_segments {
        log.event(
            "video_encoded",
            serde_json::json!({
                "path": relative_path.to_string_lossy(),
                "frames": decoded.frames.len(),
                "segments": total_segments,
                "reused": reused,
            }),
        )?;
    }

    let fts_text = decoded.meta.fts_text();
    Ok((
        EncodedFile {
            vectors,
            text: (!fts_text.trim().is_empty()).then_some(fts_text),
            spans,
            soundtrack: decoded.soundtrack,
        },
        elapsed_ms(infer_started),
    ))
}

fn encode_video_file(
    actor: &Actor<LiveBackend>,
    source: super::index::SourceFile,
    target: &EncodeTarget<'_>,
    cancel: &Arc<AtomicBool>,
    log: &super::Journal,
    progress: impl FnMut(usize, usize),
) -> Result<EncodedFile> {
    let (mut file, cache) = source.into_parts();
    fail_if_unreadable(&mut file).context("Read video file")?;
    let opened = file.metadata()?;
    let max_threads = ResourceBudget::for_host(target.settings.resources, true).ffmpeg_threads;
    let (meta, frames) = crate::video::extract_index_frames_with_threads(
        target.abs_path,
        MAX_VIDEO_INDEX_FRAMES,
        max_threads,
        cancel,
    )
    .map_err(|err| classify_video_decode_error(err, cancel))?;
    ensure!(
        !frames.is_empty(),
        Undecodable::because("No decodable frames in video")
    );
    let (soundtrack, audio_windows) = video_audio_windows(
        file,
        target.relative_path,
        meta.has_audio,
        target.media_vectors_enabled,
    );
    let decoded = DecodedVideoFile {
        opened,
        meta,
        frames,
        soundtrack,
        audio_windows,
    };
    let (encoded, _) = embed_decoded_video_file(
        actor,
        &cache,
        decoded,
        target.settings,
        target.relative_path,
        cancel,
        log,
        progress,
    )?;
    Ok(encoded)
}

fn audio_window_digest(start_ms: u64, end_ms: u64, samples: &[f32]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(b"audio:v1:");
    hasher.update(start_ms.to_le_bytes());
    hasher.update(end_ms.to_le_bytes());
    for &s in samples {
        hasher.update(s.to_le_bytes());
    }
    hasher.finalize().into()
}

fn encode_audio_windows(
    actor: &Actor<LiveBackend>,
    cache: &super::index::SegmentCache<'_>,
    windows: Vec<AudioWindow>,
    cache_windows: bool,
    batch_size: usize,
    cancel: &Arc<AtomicBool>,
    mut on_done: impl FnMut(usize),
) -> Result<(Vec<f32>, Vec<SegmentSpan>, usize)> {
    let total = windows.len();
    let mut slots: Vec<Option<Vec<f32>>> = vec![None; total];
    let mut spans = Vec::with_capacity(total);
    let mut pending: Vec<(usize, Option<[u8; 32]>, Vec<f32>)> = Vec::new();
    let mut reused = 0usize;

    for (idx, window) in windows.into_iter().enumerate() {
        let span = SegmentSpan {
            start_ms: window.start_ms,
            end_ms: window.end_ms,
        };
        spans.push(span);
        let digest =
            cache_windows.then(|| audio_window_digest(span.start_ms, span.end_ms, &window.samples));
        if let Some(digest) = digest
            && let Some(cached) = cache.cached_digest(&digest)?
        {
            slots[idx] = Some(cached);
            reused += 1;
            on_done(1);
        } else {
            pending.push((idx, digest, window.samples));
        }
    }

    let mut iter = pending.into_iter();
    loop {
        let chunk: Vec<_> = iter.by_ref().take(batch_size).collect();
        if chunk.is_empty() {
            break;
        }
        ensure!(!cancel.load(Ordering::Relaxed), "Paused");
        let meta_info: Vec<(usize, Option<[u8; 32]>)> =
            chunk.iter().map(|&(i, d, _)| (i, d)).collect();
        let clips: Vec<Vec<f32>> = chunk.into_iter().map(|(_, _, pcm)| pcm).collect();
        let encoded = actor.encode_audios(clips, cancel)?;
        ensure!(
            encoded.len() == meta_info.len(),
            "Mismatched audio window count"
        );
        for ((idx, digest), vec) in meta_info.into_iter().zip(encoded) {
            if let Some(digest) = digest {
                cache.store_digest(&digest, &vec)?;
            }
            slots[idx] = Some(vec);
            on_done(1);
        }
    }

    let mut flat = Vec::with_capacity(total * WIDTH);
    for vec in slots {
        flat.extend(vec.context("Missing encoded audio window vector")?);
    }
    Ok((flat, spans, reused))
}

fn encode_audio_file(
    actor: &Actor<LiveBackend>,
    source: super::index::SourceFile,
    cancel: &Arc<AtomicBool>,
    relative_path: &Path,
    log: &super::Journal,
    mut progress: impl FnMut(usize, usize),
) -> Result<EncodedFile> {
    let (file, cache) = source.into_parts();
    let (meta, windows) = decode_audio_windows(file, relative_path)?;

    let total_windows = windows.len();
    let cache_windows = total_windows > 1;
    let batch_size = media_batch_size(actor.settings());
    let mut done = 0usize;
    let (vectors, spans, reused) = encode_audio_windows(
        actor,
        &cache,
        windows,
        cache_windows,
        batch_size,
        cancel,
        |step| {
            done += step;
            if total_windows > 1 {
                progress(done, total_windows);
            }
        },
    )?;

    if cache_windows {
        log.event(
            "audio_encoded",
            serde_json::json!({
                "path": relative_path.to_string_lossy(),
                "windows": total_windows,
                "reused": reused,
            }),
        )?;
    }
    let fts_text = meta.fts_text();
    Ok(EncodedFile {
        vectors,
        text: (!fts_text.trim().is_empty()).then_some(fts_text),
        spans,
        soundtrack: Soundtrack::Pending,
    })
}

struct TextProgress<'a, F> {
    total_bytes: usize,
    log_milestones: bool,
    relative_path: &'a Path,
    log: &'a super::Journal,
    milestone: usize,
    displayed: Option<usize>,
    progress: &'a mut F,
}

impl<F: FnMut(usize, usize)> TextProgress<'_, F> {
    fn report(&mut self, done: usize) -> Result<()> {
        let percent = done.saturating_mul(100) / self.total_bytes;
        if self.displayed != Some(percent) {
            (self.progress)(done, self.total_bytes);
            self.displayed = Some(percent);
        }
        let part = done.saturating_mul(20) / self.total_bytes;
        if part > self.milestone && self.log_milestones {
            self.log.event(
                "text_progress",
                serde_json::json!({
                    "path": self.relative_path.to_string_lossy(),
                    "bytes": done,
                    "total_bytes": self.total_bytes,
                }),
            )?;
            self.milestone = part;
        }
        Ok(())
    }
}

fn flush_passage_batch<F: FnMut(usize, usize)>(
    actor: &Actor<LiveBackend>,
    source: &super::index::SourceFile,
    pending: &mut Vec<(String, usize)>,
    cache_passages: bool,
    cancel: &Arc<AtomicBool>,
    vectors: &mut Vec<f32>,
    progress: &mut TextProgress<'_, F>,
) -> Result<()> {
    if pending.is_empty() {
        return Ok(());
    }
    let batch = std::mem::take(pending);
    let formatted: Vec<String> = batch.iter().map(|(text, _)| text.clone()).collect();
    let encoded: Vec<Option<Vec<f32>>> = match actor.encode_passages(formatted, cancel) {
        Ok(vecs) => {
            ensure!(
                vecs.len() == batch.len(),
                "Encoder returned mismatched passage count"
            );
            vecs.into_iter().map(Some).collect()
        }
        Err(batch_err) => {
            if is_fatal_batch_error(&batch_err, cancel) {
                return Err(batch_err);
            }
            let texts = batch.iter().map(|(text, _)| text.as_str());
            let single =
                encode_one_by_one(texts, cancel, !vectors.is_empty(), batch_err, |text| {
                    Ok(actor.encode_passages(vec![text.to_owned()], cancel)?.pop())
                })?;
            let missing = single.iter().filter(|vector| vector.is_none()).count();
            if missing > 0 {
                progress.log.event(
                    "passages_skipped",
                    json!({"path": progress.relative_path.to_string_lossy(), "count": missing}),
                )?;
            }
            single
        }
    };
    for ((formatted_text, end_offset), maybe_vector) in batch.into_iter().zip(encoded) {
        if let Some(vector) = maybe_vector {
            if cache_passages {
                source.store_passage(&formatted_text, &vector)?;
            }
            vectors.extend(vector);
        }
        progress.report(end_offset)?;
    }
    Ok(())
}

/// Encodes each passage of a batch that failed whole, so that one malformed
/// passage does not cost the file. When none of several can be encoded it is
/// the encoder that failed, not they: the file fails with `batch_error`, to be
/// tried again, rather than being kept as finished with a gap in it. One alone
/// is taken to be malformed if others of the file were encoded (`begun`).
fn encode_one_by_one<'a>(
    texts: impl Iterator<Item = &'a str>,
    cancel: &AtomicBool,
    begun: bool,
    batch_error: anyhow::Error,
    mut encode: impl FnMut(&str) -> Result<Option<Vec<f32>>>,
) -> Result<Vec<Option<Vec<f32>>>> {
    let mut vectors = Vec::new();
    for text in texts {
        ensure!(!cancel.load(Ordering::Relaxed), "Paused");
        vectors.push(match encode(text) {
            Ok(vector) => vector,
            Err(error) if is_fatal_batch_error(&error, cancel) => return Err(error),
            Err(_) => None,
        });
    }
    if vectors.iter().all(Option::is_none) && (vectors.len() > 1 || !begun) {
        return Err(batch_error);
    }
    Ok(vectors)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_decoder_that_panics_fails_its_file_and_no_other() {
        let files: Vec<usize> = (0..16).collect();
        let cancel = AtomicBool::new(false);
        let results = parallel_map_streaming(
            &files,
            IndexingResources::Max,
            &cancel,
            ToString::to_string,
            |_| {},
            |&file| {
                assert_ne!(file, 5, "a damaged picture");
                ensure!(file != 9, "not a picture");
                Ok(file)
            },
        );
        assert_eq!(results.len(), files.len());
        for (file, result) in results.into_iter().enumerate() {
            match (file, result.unwrap()) {
                (5, Err(error)) => assert!(error.to_string().contains("decoder failed")),
                (9, Err(error)) => assert_eq!(error.to_string(), "not a picture"),
                (file, result) => assert_eq!(result.unwrap(), file),
            }
        }
    }

    #[test]
    fn a_document_loses_a_malformed_passage_and_not_a_whole_batch() {
        let cancel = AtomicBool::new(false);
        let encode = |passages: &[&str], begun, answers: fn(&str) -> bool| {
            let failed = anyhow::anyhow!("The server went away");
            encode_one_by_one(passages.iter().copied(), &cancel, begun, failed, |text| {
                ensure!(answers(text), "no");
                Ok(Some(vec![1.0]))
            })
        };
        let several = ["one", "bad", "three"];
        let some = encode(&several, false, |text| text != "bad").unwrap();
        assert_eq!(some, [Some(vec![1.0]), None, Some(vec![1.0])]);
        let none = encode(&several, true, |_| false).unwrap_err();
        assert_eq!(none.to_string(), "The server went away");
        // The last passage of a file, left over from its full batches.
        assert_eq!(encode(&["bad"], true, |_| false).unwrap(), [None]);
        encode(&["bad"], false, |_| false).unwrap_err();
    }

    #[test]
    fn soundtrack_windows_distinguish_disabled_silent_failed_and_oversized_audio() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("soundtrack.mkv");
        let probe = |has_audio, enabled| {
            video_audio_windows(File::open(&path).unwrap(), &path, has_audio, enabled)
        };
        crate::video::decode::write_test_mkv(
            &path,
            &[(0, RgbImage::new(16, 16))],
            Some(&[0; 1600]),
        )
        .unwrap();
        assert_eq!(probe(true, false).0, Soundtrack::Pending);
        let (status, windows) = probe(true, true);
        assert_eq!(status, Soundtrack::Indexed);
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].end_ms, 100);
        std::fs::write(&path, b"unsupported codec").unwrap();
        assert_eq!(probe(false, true).0, Soundtrack::Silent);
        assert_eq!(probe(true, true).0, Soundtrack::Undecodable);
        let unreadable = File::options().write(true).open(&path).unwrap();
        let (status, _) = video_audio_windows(unreadable, &path, true, true);
        assert_eq!(status, Soundtrack::Pending, "the probe hides a failed read");
        let file = File::create(&path).unwrap();
        file.set_len(crate::audio::AUDIO_FILE_LIMIT).unwrap();
        assert_eq!(probe(true, false).0, Soundtrack::Pending);
        file.set_len(crate::audio::AUDIO_FILE_LIMIT + 1).unwrap();
        assert_eq!(probe(true, true).0, Soundtrack::OverLimit);
        assert!(
            crate::audio::decode_audio(&path, 8)
                .unwrap_err()
                .to_string()
                .contains("size limit")
        );
    }

    #[test]
    fn split_passages_prefers_natural_paragraph_and_line_boundaries() {
        let para_a = format!("{}\n\n", "alpha word ".repeat(180));
        let para_b = format!("{}\n", "beta line ".repeat(180));
        let text = format!("{para_a}{para_b}");
        let passages = split_passages(&text);
        assert_eq!(passages.len(), 2);
        assert_eq!(passages[0].0, para_a);
        assert_eq!(passages[1].0, para_b);
    }

    #[test]
    fn split_passages_respects_utf8_boundaries_without_spaces() {
        let text = "é".repeat(3000);
        let passages = split_passages(&text);
        assert!(passages.len() >= 2);
        for (chunk, _) in &passages {
            assert!(chunk.len() <= PASSAGE_TARGET_BYTES);
            assert!(chunk.chars().all(|c| c == 'é'));
        }
    }

    #[test]
    fn dense_structured_dump_uses_bounded_even_sampling_and_token_sized_windows() {
        let row = "2026-01-15\t12.4\tmg/dL\t[10.0-15.0]\tOK\tREF#991283\n";
        let dump = row.repeat(2_000);
        assert!(dump.len() > 80_000);
        assert!(is_structured_dump(&dump));
        let passages = split_passages(&dump);
        assert_eq!(passages.len(), STRUCTURED_MAX_PASSAGES);
        for &(chunk, _) in &passages {
            assert!(
                estimate_text_tokens(chunk) <= PASSAGE_TARGET_TOKENS + 64,
                "dense passage must stay near 512 estimated tokens"
            );
        }
        // First passage starts near the beginning and last reaches near the end of the file.
        assert!(passages.first().unwrap().1 < 2_000);
        assert!(passages.last().unwrap().1 > dump.len() * 3 / 4);
    }

    #[test]
    fn minified_bundle_guard_caps_passages_on_multi_megabyte_single_line() {
        let bundle = "function a(x){return x+1;}".repeat(100_000);
        assert!(bundle.len() > 2_500_000);
        assert!(is_minified_text(&bundle));
        let passages = split_passages(&bundle);
        assert_eq!(passages.len(), MINIFIED_MAX_PASSAGES);
    }

    #[test]
    fn format_passage_normalizes_separators() {
        assert_eq!(
            format_passage(Path::new("src\\lib.rs"), "fn main() {}"),
            "title: src/lib.rs | text: fn main() {}"
        );
    }

    #[test]
    fn a_picture_too_large_once_decoded_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("large.bmp");
        crate::stage::picture::fixtures::sparse_bitmap(&path, 13_400);
        let Err(refused) = decode_oriented_rgb(File::open(&path).unwrap(), &path, 140) else {
            panic!("it was decoded");
        };
        assert!(
            matches!(refused.downcast_ref(), Some(image::ImageError::Limits(_))),
            "{refused}"
        );
    }

    #[test]
    fn dct_jpeg_decode_downscales_and_applies_exif_orientation() {
        let width = 1920_u32;
        let height = 1080_u32;
        let image = RgbImage::from_fn(width, height, |x, _| {
            if x < width / 2 {
                image::Rgb([220, 20, 20])
            } else {
                image::Rgb([20, 20, 220])
            }
        });
        let mut plain = Vec::new();
        DynamicImage::ImageRgb8(image)
            .write_to(&mut Cursor::new(&mut plain), ImageFormat::Jpeg)
            .unwrap();
        // APP1 EXIF Orientation = 6 (90° clockwise).
        let exif: &[u8] =
            b"Exif\0\0MM\0\x2a\0\0\0\x08\0\x01\x01\x12\0\x03\0\0\0\x01\0\x06\0\0\0\0\0\0";
        let len = u16::try_from(exif.len() + 2).unwrap().to_be_bytes();
        let mut jpeg = plain[..2].to_vec();
        jpeg.extend([0xFF, 0xE1]);
        jpeg.extend(len);
        jpeg.extend(exif);
        jpeg.extend(&plain[2..]);

        let rgb = decode_oriented_rgb_bytes(&jpeg, 140).unwrap();
        // Original 1920x1080 downscales to 720x384 (120 soft tokens <= 140),
        // then EXIF Rotate90 swaps to 384x720.
        assert_eq!((rgb.width(), rgb.height()), (384, 720));
        // Red left half rotated 90° CW lands at top.
        let top = rgb.get_pixel(192, 20);
        let bottom = rgb.get_pixel(192, 700);
        assert!(top[0] > 150 && top[2] < 100, "top={top:?}");
        assert!(bottom[2] > 150 && bottom[0] < 100, "bottom={bottom:?}");
    }

    #[test]
    fn a_heif_photo_reaches_the_encoder_upright() {
        let rgb = decode_oriented_rgb_bytes(heif::fixtures::TURNED_HEIC, 140).unwrap();
        let expected = downscale_size_for_budget(48, 64, 140).unwrap_or((48, 64));
        assert_eq!(rgb.dimensions(), expected);
        assert!(heif::fixtures::has_quarters(
            &rgb,
            [
                heif::fixtures::BLUE,
                heif::fixtures::RED,
                heif::fixtures::WHITE,
                heif::fixtures::GREEN
            ]
        ));
    }

    #[test]
    fn only_a_failure_of_the_content_is_marked_undecodable() {
        let marked = |error| Undecodable::mark_unless_unread(error).is::<Undecodable>();
        let io = |code| io::Error::from_raw_os_error(code);
        assert!(!marked(io(5).into()));
        assert!(!marked(anyhow::Error::new(io(5)).context("Read text file")));
        let packet = SymphoniaError::IoError(io(5));
        assert!(!marked(
            anyhow::Error::new(packet).context("read audio packet")
        ));
        let cut_short = io::Error::from(io::ErrorKind::UnexpectedEof);
        assert!(marked(SymphoniaError::IoError(cut_short).into()));
        assert!(marked(SymphoniaError::Unsupported("codec").into()));

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tone.wav");
        crate::audio::decode::write_test_wav(&path, 16_000, 1, &[0; 800], None, None).unwrap();
        let unreadable = File::options().write(true).open(&path).unwrap();
        let error = decode_audio_windows(unreadable, &path).unwrap_err();
        assert!(!error.is::<Undecodable>(), "{error:#}");
        let timeout = anyhow::anyhow!("Media tool timed out");
        assert!(!timeout.is::<Undecodable>());

        let latin = || {
            let decoded = String::from_utf8(vec![0xe9]).context("Unsupported text encoding");
            decoded.unwrap_err()
        };
        let marked = Undecodable::mark(latin());
        assert_eq!(format!("{marked:#}"), format!("{:#}", latin()));
    }

    #[test]
    fn image_dimension_bucketing_groups_equal_sizes_and_restores_original_order() {
        let dims = [(300, 100), (64, 64), (300, 100), (120, 80), (64, 64)];
        let images: Vec<RgbImage> = dims
            .iter()
            .enumerate()
            .map(|(idx, &(w, h))| {
                RgbImage::from_pixel(w, h, image::Rgb([u8::try_from(idx).unwrap(), 0, 0]))
            })
            .collect();
        let (order, sorted) = bucket_images_by_dimensions(images);
        let sorted_dims: Vec<(u32, u32)> = sorted.iter().map(RgbImage::dimensions).collect();
        assert_eq!(
            sorted_dims,
            [(64, 64), (64, 64), (120, 80), (300, 100), (300, 100)]
        );
        let encoded_tags: Vec<u8> = sorted.iter().map(|img| img.get_pixel(0, 0)[0]).collect();
        let restored: Vec<u8> = restore_by_order(order, encoded_tags)
            .into_iter()
            .map(Option::unwrap)
            .collect();
        assert_eq!(restored, [0, 1, 2, 3, 4]);
    }

    #[test]
    fn text_flush_token_budget_scales_with_compute_and_resource_tier() {
        use super::super::pack::ComputeMode;

        let gpu_max = SearchSettings {
            compute: ComputeMode::Auto,
            resources: IndexingResources::Max,
            ..SearchSettings::default()
        };
        let gpu_bal = SearchSettings {
            compute: ComputeMode::Auto,
            resources: IndexingResources::Balanced,
            ..SearchSettings::default()
        };
        let gpu_low = SearchSettings {
            compute: ComputeMode::Auto,
            resources: IndexingResources::Low,
            ..SearchSettings::default()
        };
        let cpu_max = SearchSettings {
            compute: ComputeMode::Cpu,
            resources: IndexingResources::Max,
            ..SearchSettings::default()
        };
        assert_eq!(flush_batch_max_tokens(gpu_max), 12_288);
        assert_eq!(passage_batch_size(gpu_max), 32);
        assert_eq!(flush_batch_max_tokens(gpu_bal), 6_144);
        assert_eq!(passage_batch_size(gpu_bal), 16);
        assert_eq!(flush_batch_max_tokens(gpu_low), 2_048);
        assert_eq!(passage_batch_size(gpu_low), 4);
        assert_eq!(flush_batch_max_tokens(cpu_max), 4_096);
        assert_eq!(passage_batch_size(cpu_max), 8);
        assert_eq!(decode_worker_count(8, IndexingResources::Low), 1);
    }
}

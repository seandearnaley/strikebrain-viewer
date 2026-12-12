//! Local file decoding, passage chunking, and encoding via the shared [`Actor`].
//!
//! Talks exclusively to [`Actor`] (which delegates to [`super::backend::SearchBackend`]),
//! keeping text/image extraction decoupled from any specific ML runtime.

use std::io::{BufReader, Read as _};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context as _, Result, ensure};
use image::{DynamicImage, ImageDecoder as _, ImageReader, RgbImage};
use sha2::{Digest as _, Sha256};

use super::actor::{Actor, LiveBackend};
pub(super) use super::backend::WIDTH;
use super::pack::ModelProfile;
use super::results::{MediaKind, SegmentSpan};
use crate::audio::resample::{AudioWindow, decode_mono_16k_from_file, window_pcm_16k};
use crate::stage::load::{IMAGE_LIMIT, TEXT_LIMIT};

/// Target window size per text passage (~750–900 tokens, cleanly inside
/// `EmbeddingGemma` 2's 8K context while cutting dispatches 3× vs. 1 KB).
pub(super) const PASSAGE_TARGET_BYTES: usize = 3072;

/// Minimum offset inside a window where we prefer a natural paragraph, line,
/// or whitespace break over a hard UTF-8 char boundary split.
const PASSAGE_MIN_SPLIT_BYTES: usize = 1536;

/// Maximum passages encoded per normal text document (~192 KB dense semantic
/// coverage; FTS5 still indexes the full UTF-8 document up to `TEXT_LIMIT`).
pub(super) const MAX_PASSAGES_PER_FILE: usize = 64;

/// Average line length threshold above which a large text file (> 6 KB) is
/// treated as a minified or generated single-line bundle.
const MINIFIED_AVG_LINE_BYTES: usize = 500;

/// Maximum passages encoded for a minified/generated bundle so a 2.5 MB JS
/// bundle cannot stall background indexing for minutes.
pub(super) const MINIFIED_MAX_PASSAGES: usize = 4;

fn passage_batch_size(profile: ModelProfile) -> usize {
    match profile {
        // ONNX CPU packs micro-batches cleanly (~2× faster throughput at batch=4).
        ModelProfile::CompactQ8 => 4,
        // Lattice Metal runs one sequence per GPU dispatch; yielding after each
        // passage keeps interactive query preemption under ~30 ms.
        ModelProfile::FullBf16 => {
            #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
            {
                1
            }
            #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
            {
                4
            }
        }
    }
}

/// Persistent values in `files.audio_vec`. Old value 1 only meant that the
/// module was enabled, so verify those rows once on the next audio pass.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Soundtrack {
    Pending = 0,
    Indexed = 2,
    Silent = 3,
    OverLimit = 4,
}

impl Soundtrack {
    pub(super) fn from_db(value: Option<i64>) -> Self {
        match value {
            Some(2) => Self::Indexed,
            Some(3) => Self::Silent,
            Some(4) => Self::OverLimit,
            _ => Self::Pending,
        }
    }
}

/// Output of encoding one local file: normalized vectors, optional extracted
/// lexical text (UTF-8 document body or audio metadata tags) for FTS5, and
/// optional per-vector millisecond segment spans for windowed audio/video.
pub(super) struct EncodedFile {
    pub vectors: Vec<f32>,
    pub text: Option<String>,
    pub spans: Vec<SegmentSpan>,
    pub soundtrack: Soundtrack,
}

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

/// Decodes and EXIF-orients a bounded local image file into tightly packed RGB8.
pub(super) fn decode_oriented_rgb(file: std::fs::File) -> Result<RgbImage> {
    ensure!(
        file.metadata()?.len() <= IMAGE_LIMIT,
        "Image exceeds the viewer's size limit"
    );
    let mut decoder = ImageReader::new(BufReader::new(file))
        .with_guessed_format()?
        .into_decoder()?;
    let orientation = decoder.orientation()?;
    let mut image = DynamicImage::from_decoder(decoder)?;
    image.apply_orientation(orientation);
    Ok(image.into_rgb8())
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

/// Splits `text` into natural-boundary passages targeting [`PASSAGE_TARGET_BYTES`],
/// preferring paragraph (`\n\n`), line (`\n`), and whitespace breaks, and capping
/// total passages (tightly for minified/generated bundles).
pub(super) fn split_passages(text: &str) -> Vec<(&str, usize)> {
    let max_passages = if is_minified_text(text) {
        MINIFIED_MAX_PASSAGES
    } else {
        MAX_PASSAGES_PER_FILE
    };
    let mut passages = Vec::new();
    let mut rest = text;
    let mut offset = 0;
    while !rest.is_empty() && passages.len() < max_passages {
        let cut = if rest.len() <= PASSAGE_TARGET_BYTES {
            rest.len()
        } else {
            choose_split_offset(rest)
        };
        let (passage, tail) = rest.split_at(cut);
        offset += cut;
        rest = tail;
        if !passage.trim().is_empty() {
            passages.push((passage, offset));
        }
    }
    passages
}

fn choose_split_offset(rest: &str) -> usize {
    let limit = rest.floor_char_boundary(PASSAGE_TARGET_BYTES);
    let min_split = rest.ceil_char_boundary(PASSAGE_MIN_SPLIT_BYTES.min(limit));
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

fn read_utf8_document(file: &mut std::fs::File) -> Result<String> {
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

/// Maximum representative keyframes encoded per video file for semantic search.
const MAX_VIDEO_INDEX_FRAMES: usize = 12;

/// Maximum frames / passages / windows encoded on demand for an unindexed seed
/// file during interactive "Find Similar" queries.
const MAX_SEED_VIDEO_FRAMES: usize = 6;
const MAX_SEED_AUDIO_WINDOWS: usize = 6;
const MAX_SEED_TEXT_PASSAGES: usize = 8;

/// Encodes an unindexed seed file on demand through the shared [`Actor`] for
/// interactive cross-modal "Find Similar" queries without mutating SQLite.
pub(super) fn encode_seed_vectors(
    actor: &Actor<LiveBackend>,
    path: &Path,
    audio_vectors_enabled: bool,
    cancel: &Arc<AtomicBool>,
) -> Result<Vec<f32>> {
    use explorer::{HEAD_LEN, Viewer, viewer_for};

    ensure!(!cancel.load(Ordering::Relaxed), "Paused");
    let Some((mut file, _)) = crate::stage::load::open_regular(path)? else {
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
            let (fresh, _) = crate::stage::load::open_regular(path)?
                .context("Seed image is no longer readable")?;
            let rgb = decode_oriented_rgb(fresh)?;
            actor.encode_image(rgb, cancel)
        }
        Viewer::Audio => {
            ensure!(
                audio_vectors_enabled,
                "Audio encoder module is not installed"
            );
            let (fresh, _) = crate::stage::load::open_regular(path)?
                .context("Seed audio is no longer readable")?;
            let (_, pcm_16k) = decode_mono_16k_from_file(fresh, path)?;
            let windows = window_pcm_16k(&pcm_16k);
            ensure!(!windows.is_empty(), "Empty audio seed file");
            let mut vectors = Vec::with_capacity(windows.len().min(MAX_SEED_AUDIO_WINDOWS) * WIDTH);
            for window in windows.into_iter().take(MAX_SEED_AUDIO_WINDOWS) {
                ensure!(!cancel.load(Ordering::Relaxed), "Paused");
                vectors.extend(actor.encode_audio(window.samples, cancel)?);
            }
            Ok(vectors)
        }
        Viewer::Video => {
            let (meta, frames) =
                crate::video::extract_index_frames(path, MAX_SEED_VIDEO_FRAMES, cancel)?;
            ensure!(!frames.is_empty(), "No decodable frames in video seed");
            let mut vectors = Vec::with_capacity(frames.len() * WIDTH);
            for frame in frames {
                ensure!(!cancel.load(Ordering::Relaxed), "Paused");
                vectors.extend(actor.encode_image(frame.image, cancel)?);
            }
            if meta.has_audio
                && audio_vectors_enabled
                && let Ok(Some((fresh, _))) = crate::stage::load::open_regular(path)
                && let Ok((_, pcm)) = decode_mono_16k_from_file(fresh, path)
            {
                for window in window_pcm_16k(&pcm).into_iter().take(3) {
                    ensure!(!cancel.load(Ordering::Relaxed), "Paused");
                    vectors.extend(actor.encode_audio(window.samples, cancel)?);
                }
            }
            Ok(vectors)
        }
        Viewer::Markdown | Viewer::Code => {
            let (mut fresh, _) = crate::stage::load::open_regular(path)?
                .context("Seed text file is no longer readable")?;
            let text = read_utf8_document(&mut fresh)?;
            let passages: Vec<String> = split_passages(&text)
                .into_iter()
                .take(MAX_SEED_TEXT_PASSAGES)
                .map(|(p, _)| format_passage(Path::new(name), p))
                .collect();
            ensure!(!passages.is_empty(), "Empty text seed file");
            let encoded = actor.encode_passages(passages, cancel)?;
            Ok(encoded.into_iter().flatten().collect())
        }
        Viewer::Unsupported => anyhow::bail!("Unsupported seed file format"),
    }
}

/// Target metadata describing a local file being encoded into semantic vectors.
pub(super) struct EncodeTarget<'a> {
    pub abs_path: &'a Path,
    pub relative_path: &'a Path,
    pub kind: MediaKind,
    pub audio_vectors_enabled: bool,
}

/// Reads and encodes a local file through the shared [`Actor`], submitting
/// uncached text passages in small preemption-friendly batches and checkpointing
/// long text documents, multi-window audio recordings, and video frames per segment.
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
        MediaKind::Image => {
            let rgb = decode_oriented_rgb(source.file)?;
            let vectors = actor.encode_image(rgb, cancel)?;
            Ok(EncodedFile::vectors_only(vectors))
        }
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
    let text = read_utf8_document(&mut source.file)?;
    let minified = is_minified_text(&text);
    let passages = split_passages(&text);
    ensure!(!passages.is_empty(), "Empty text file");

    let cache_passages = text.len() as u64 > super::index::PASSAGE_CACHE_MIN;
    let mut vectors = Vec::with_capacity(passages.len() * WIDTH);
    let mut reused = 0usize;
    let mut milestone = 0usize;
    let mut displayed = None;
    let total_bytes = passages.last().map_or(text.len(), |&(_, end)| end).max(1);

    let batch_size = passage_batch_size(actor.profile());
    let mut pending: Vec<(String, usize)> = Vec::with_capacity(batch_size);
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
                relative_path,
                total_bytes,
                log,
                &mut milestone,
                &mut displayed,
                &mut progress,
            )?;
            vectors.extend(cached);
            reused += 1;
            report_text_progress(
                end_offset,
                total_bytes,
                cache_passages,
                relative_path,
                log,
                &mut milestone,
                &mut displayed,
                &mut progress,
            )?;
            continue;
        }
        pending.push((formatted, end_offset));
        if pending.len() >= batch_size {
            flush_passage_batch(
                actor,
                &source,
                &mut pending,
                cache_passages,
                cancel,
                &mut vectors,
                relative_path,
                total_bytes,
                log,
                &mut milestone,
                &mut displayed,
                &mut progress,
            )?;
        }
    }
    flush_passage_batch(
        actor,
        &source,
        &mut pending,
        cache_passages,
        cancel,
        &mut vectors,
        relative_path,
        total_bytes,
        log,
        &mut milestone,
        &mut displayed,
        &mut progress,
    )?;

    if cache_passages || minified {
        log.event(
            "document_encoded",
            serde_json::json!({"path": relative_path.to_string_lossy(), "passages": vectors.len() / WIDTH, "reused": reused, "minified": minified}),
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

fn video_frame_digest(timestamp_ms: u64, rgb: &RgbImage) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(b"video-frame:v1:");
    hasher.update(timestamp_ms.to_le_bytes());
    hasher.update(rgb.width().to_le_bytes());
    hasher.update(rgb.height().to_le_bytes());
    hasher.update(rgb.as_raw());
    hasher.finalize().into()
}

/// Keep the visual vectors even when an optional soundtrack cannot be
/// decoded. Only an actual audio window or a known permanent skip satisfies
/// a later audio-enabled pass for this file stamp.
fn video_audio_windows(
    file: std::fs::File,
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
    if enabled && let Ok((_, pcm)) = decode_mono_16k_from_file(file, path) {
        let windows = window_pcm_16k(&pcm);
        if !windows.is_empty() {
            return (Soundtrack::Indexed, windows);
        }
    }
    (Soundtrack::Pending, Vec::new())
}

fn encode_video_file(
    actor: &Actor<LiveBackend>,
    source: super::index::SourceFile,
    target: &EncodeTarget<'_>,
    cancel: &Arc<AtomicBool>,
    log: &super::Journal,
    mut progress: impl FnMut(usize, usize),
) -> Result<EncodedFile> {
    let (file, cache) = source.into_parts();
    let (meta, frames) =
        crate::video::extract_index_frames(target.abs_path, MAX_VIDEO_INDEX_FRAMES, cancel)?;
    ensure!(!frames.is_empty(), "No decodable frames in video");

    let (soundtrack, audio_windows) = video_audio_windows(
        file,
        target.relative_path,
        meta.has_audio,
        target.audio_vectors_enabled,
    );
    let total_segments = frames.len() + audio_windows.len();
    let cache_segments = total_segments > 1;
    let mut vectors = Vec::with_capacity(total_segments * WIDTH);
    let mut spans = Vec::with_capacity(total_segments);
    let mut reused = 0usize;
    let mut done = 0usize;

    for idx in 0..frames.len() {
        ensure!(!cancel.load(Ordering::Relaxed), "Paused");
        let start_ms = frames[idx].timestamp_ms;
        let end_ms = frames
            .get(idx + 1)
            .map_or(meta.duration_ms.max(start_ms), |next| next.timestamp_ms)
            .max(start_ms);
        let span = SegmentSpan { start_ms, end_ms };
        let digest = cache_segments.then(|| video_frame_digest(start_ms, &frames[idx].image));
        let vec = if let Some(digest) = digest
            && let Some(cached) = cache.cached_digest(&digest)?
        {
            reused += 1;
            cached
        } else {
            let encoded = actor.encode_image(frames[idx].image.clone(), cancel)?;
            if let Some(digest) = digest {
                cache.store_digest(&digest, &encoded)?;
            }
            encoded
        };
        vectors.extend(vec);
        spans.push(span);
        done += 1;
        if total_segments > 1 {
            progress(done, total_segments);
        }
    }

    for window in audio_windows {
        ensure!(!cancel.load(Ordering::Relaxed), "Paused");
        let span = SegmentSpan {
            start_ms: window.start_ms,
            end_ms: window.end_ms,
        };
        let digest = cache_segments
            .then(|| audio_window_digest(span.start_ms, span.end_ms, &window.samples));
        let vec = if let Some(digest) = digest
            && let Some(cached) = cache.cached_digest(&digest)?
        {
            reused += 1;
            cached
        } else {
            let encoded = actor.encode_audio(window.samples, cancel)?;
            if let Some(digest) = digest {
                cache.store_digest(&digest, &encoded)?;
            }
            encoded
        };
        vectors.extend(vec);
        spans.push(span);
        done += 1;
        if total_segments > 1 {
            progress(done, total_segments);
        }
    }

    if cache_segments {
        log.event(
            "video_encoded",
            serde_json::json!({
                "path": target.relative_path.to_string_lossy(),
                "frames": frames.len(),
                "segments": total_segments,
                "reused": reused,
            }),
        )?;
    }

    let fts_text = meta.fts_text();
    Ok(EncodedFile {
        vectors,
        text: (!fts_text.trim().is_empty()).then_some(fts_text),
        spans,
        soundtrack,
    })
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

fn encode_audio_file(
    actor: &Actor<LiveBackend>,
    source: super::index::SourceFile,
    cancel: &Arc<AtomicBool>,
    relative_path: &Path,
    log: &super::Journal,
    mut progress: impl FnMut(usize, usize),
) -> Result<EncodedFile> {
    let (file, cache) = source.into_parts();
    let (meta, pcm_16k) = decode_mono_16k_from_file(file, relative_path)?;
    let windows = window_pcm_16k(&pcm_16k);
    ensure!(!windows.is_empty(), "Empty audio file");

    let cache_windows = windows.len() > 1;
    let total_windows = windows.len();
    let mut vectors = Vec::with_capacity(total_windows * WIDTH);
    let mut spans = Vec::with_capacity(total_windows);
    let mut reused = 0usize;

    for (idx, window) in windows.into_iter().enumerate() {
        ensure!(!cancel.load(Ordering::Relaxed), "Paused");
        let span = SegmentSpan {
            start_ms: window.start_ms,
            end_ms: window.end_ms,
        };
        let digest =
            cache_windows.then(|| audio_window_digest(span.start_ms, span.end_ms, &window.samples));
        let vec = if let Some(digest) = digest
            && let Some(cached) = cache.cached_digest(&digest)?
        {
            reused += 1;
            cached
        } else {
            let encoded = actor.encode_audio(window.samples, cancel)?;
            if let Some(digest) = digest {
                cache.store_digest(&digest, &encoded)?;
            }
            encoded
        };
        vectors.extend(vec);
        spans.push(span);
        if total_windows > 1 {
            progress(idx + 1, total_windows);
        }
    }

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

#[expect(
    clippy::too_many_arguments,
    reason = "internal batch helper keeping encode_file concise and free of duplicate progress logic"
)]
fn flush_passage_batch(
    actor: &Actor<LiveBackend>,
    source: &super::index::SourceFile,
    pending: &mut Vec<(String, usize)>,
    cache_passages: bool,
    cancel: &Arc<AtomicBool>,
    vectors: &mut Vec<f32>,
    relative_path: &Path,
    total_bytes: usize,
    log: &super::Journal,
    milestone: &mut usize,
    displayed: &mut Option<usize>,
    progress: &mut impl FnMut(usize, usize),
) -> Result<()> {
    if pending.is_empty() {
        return Ok(());
    }
    let batch = std::mem::take(pending);
    let formatted: Vec<String> = batch.iter().map(|(text, _)| text.clone()).collect();
    let encoded = actor.encode_passages(formatted, cancel)?;
    ensure!(
        encoded.len() == batch.len(),
        "Encoder returned mismatched passage count"
    );
    for ((formatted_text, end_offset), vector) in batch.into_iter().zip(encoded) {
        if cache_passages {
            source.store_passage(&formatted_text, &vector)?;
        }
        vectors.extend(vector);
        report_text_progress(
            end_offset,
            total_bytes,
            cache_passages,
            relative_path,
            log,
            milestone,
            displayed,
            progress,
        )?;
    }
    Ok(())
}

#[expect(
    clippy::too_many_arguments,
    reason = "progress reporting helper shared between cached and freshly encoded passages"
)]
fn report_text_progress(
    done: usize,
    total: usize,
    log_milestones: bool,
    relative_path: &Path,
    log: &super::Journal,
    milestone: &mut usize,
    displayed: &mut Option<usize>,
    progress: &mut impl FnMut(usize, usize),
) -> Result<()> {
    let percent = done.saturating_mul(100) / total;
    if *displayed != Some(percent) {
        progress(done, total);
        *displayed = Some(percent);
    }
    let part = done.saturating_mul(20) / total;
    if part > *milestone && log_milestones {
        log.event(
            "text_progress",
            serde_json::json!({
                "path": relative_path.to_string_lossy(),
                "bytes": done,
                "total_bytes": total,
            }),
        )?;
        *milestone = part;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn soundtrack_windows_distinguish_disabled_silent_failed_and_oversized_audio() {
        use std::fs::File;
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
        assert_eq!(probe(true, true).0, Soundtrack::Pending);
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
        assert_eq!(Soundtrack::from_db(Some(1)), Soundtrack::Pending);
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
        assert_eq!(passages.len(), 2);
        for (chunk, _) in &passages {
            assert!(chunk.len() <= PASSAGE_TARGET_BYTES);
            assert!(chunk.chars().all(|c| c == 'é'));
        }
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
    fn large_normal_source_file_is_not_flagged_minified_and_respects_max_cap() {
        let line = "let value = compute_metric(input, config);\n";
        let huge_source = line.repeat(10_000);
        assert!(!is_minified_text(&huge_source));
        let passages = split_passages(&huge_source);
        assert_eq!(passages.len(), MAX_PASSAGES_PER_FILE);
    }

    #[test]
    fn format_passage_uses_titled_document_format_with_normalized_slashes() {
        let formatted = format_passage(Path::new("src/search/hybrid.rs"), "fn fuse() {}");
        assert_eq!(
            formatted,
            "title: src/search/hybrid.rs | text: fn fuse() {}"
        );
    }
}

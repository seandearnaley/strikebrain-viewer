//! The encoder only accepts local files. Its output is normalized by the
//! vendor at the requested Matryoshka width.
use std::io::{BufReader, Read as _};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context as _, Result, ensure};
use image::{DynamicImage, ImageDecoder as _, ImageReader};
use lattice_model_embeddinggemma2::EmbeddingGemma2Model;
use lattice_model_embeddinggemma2::image::EmbeddingGemma2Rgb8Image;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
use lattice_model_embeddinggemma2::metal::MetalEmbeddingGemma2State;
use lattice_model_embeddinggemma2::model::{
    EmbeddingGemma2Part, EmbeddingGemma2Task, format_titled_document,
};

use super::actor::{Actor, LiveBackend};
use crate::stage::load::{IMAGE_LIMIT, TEXT_LIMIT};

pub(super) const WIDTH: usize = 256;

/// Target window size per text passage (~750–900 tokens, cleanly inside
/// `EmbeddingGemma` 2's 8K context while cutting GPU dispatches 3× vs. 1 KB).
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

/// Number of uncached passages submitted per background actor job.
///
/// Metal runs one sequence per forward pass, so submitting one passage per job
/// keeps interactive query preemption latency under a single GPU dispatch
/// (`<100 ms`). CPU packs multiple sequences via `encode_ids_batch`.
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
const PASSAGE_BATCH_SIZE: usize = 1;
#[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
const PASSAGE_BATCH_SIZE: usize = 4;

/// Output of encoding one local file: normalized vectors plus the extracted
/// UTF-8 document text (for text files) so FTS5 indexes it in the same pass.
pub(super) struct EncodedFile {
    pub vectors: Vec<f32>,
    pub text: Option<String>,
}

impl EncodedFile {
    pub(super) const fn vectors_only(vectors: Vec<f32>) -> Self {
        Self {
            vectors,
            text: None,
        }
    }
}

pub(super) struct Encoder {
    model: EmbeddingGemma2Model,
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    metal: MetalEmbeddingGemma2State,
}

impl Encoder {
    pub(super) fn load(dir: &Path) -> Result<Self> {
        let model = EmbeddingGemma2Model::from_model_dir(dir)?;
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        let metal = MetalEmbeddingGemma2State::new(&model)?;
        Ok(Self {
            model,
            #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
            metal,
        })
    }

    fn encode_formatted_single(&mut self, formatted: &str) -> Result<Vec<f32>> {
        let ids = self.model.tokenize(formatted)?;
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        let vectors = self
            .model
            .encode_ids_at_widths_metal(&mut self.metal, &ids, &[WIDTH])?;
        #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
        let vectors = self.model.encode_ids_at_widths(&ids, &[WIDTH])?;
        vectors.into_iter().next().context("Missing text embedding")
    }

    pub(super) fn query(&mut self, text: &str) -> Result<Vec<f32>> {
        self.encode_formatted_single(&EmbeddingGemma2Task::Query.format(text))
    }

    /// Encodes a batch of already-formatted document passages.
    pub(super) fn encode_formatted_passages(
        &mut self,
        formatted_passages: &[String],
        cancel: &AtomicBool,
    ) -> Result<Vec<Vec<f32>>> {
        if formatted_passages.is_empty() {
            return Ok(Vec::new());
        }
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        {
            let mut out = Vec::with_capacity(formatted_passages.len());
            for formatted in formatted_passages {
                ensure!(!cancel.load(Ordering::Relaxed), "Paused");
                out.push(self.encode_formatted_single(formatted)?);
            }
            Ok(out)
        }
        #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
        {
            ensure!(!cancel.load(Ordering::Relaxed), "Paused");
            if formatted_passages.len() == 1 {
                return Ok(vec![self.encode_formatted_single(&formatted_passages[0])?]);
            }
            let mut batch = Vec::with_capacity(formatted_passages.len());
            for formatted in formatted_passages {
                ensure!(!cancel.load(Ordering::Relaxed), "Paused");
                batch.push(self.model.tokenize(formatted)?);
            }
            ensure!(!cancel.load(Ordering::Relaxed), "Paused");
            Ok(self.model.encode_ids_batch(&batch, WIDTH)?)
        }
    }

    pub(super) fn encode_image_vectors(
        &mut self,
        file: std::fs::File,
        cancel: &AtomicBool,
    ) -> Result<Vec<f32>> {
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
        let rgb = image.into_rgb8();
        let part = EmbeddingGemma2Part::Image(EmbeddingGemma2Rgb8Image::new(
            rgb.width() as usize,
            rgb.height() as usize,
            rgb.into_raw(),
        )?);
        let mut cancelled = || cancel.load(Ordering::Relaxed);
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        let (encoded, _) = self.model.encode_parts_at_widths_metal(
            &mut self.metal,
            &[part],
            &[WIDTH],
            &mut cancelled,
        )?;
        #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
        let encoded = self
            .model
            .encode_parts_at_widths(&[part], &[WIDTH], &mut cancelled)?;
        encoded
            .embeddings
            .into_iter()
            .next()
            .context("Missing image embedding")
    }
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
    format_titled_document(&title, passage)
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

/// Reads and encodes a local file through the shared [`Actor`], submitting
/// uncached text passages in small preemption-friendly batches so interactive
/// queries never wait on a full document.
pub(super) fn encode_file(
    actor: &Actor<LiveBackend>,
    mut source: super::index::SourceFile,
    picture: bool,
    cancel: &Arc<AtomicBool>,
    relative_path: &Path,
    log: &super::Journal,
    mut progress: impl FnMut(usize, usize),
) -> Result<EncodedFile> {
    log.event(
        "encoding",
        serde_json::json!({"path":relative_path.to_string_lossy(),"image":picture}),
    )?;
    progress(0, 0);
    if picture {
        let vectors = actor.encode_image(source.file, cancel)?;
        return Ok(EncodedFile::vectors_only(vectors));
    }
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

    // Flush uncached passages in small batches so CPU packs forward passes and
    // Metal yields back to the actor's priority queue between every passage.
    let mut pending: Vec<(String, usize)> = Vec::with_capacity(PASSAGE_BATCH_SIZE);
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
        if pending.len() >= PASSAGE_BATCH_SIZE {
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
            serde_json::json!({
                "path": relative_path.to_string_lossy(),
                "passages": vectors.len() / WIDTH,
                "reused": reused,
                "minified": minified,
            }),
        )?;
    }
    ensure!(!vectors.is_empty(), "Empty text file");
    Ok(EncodedFile {
        vectors,
        text: Some(text),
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
        let text = "é".repeat(3000); // 6,000 UTF-8 bytes, zero whitespace
        let passages = split_passages(&text);
        assert_eq!(passages.len(), 2);
        for (chunk, _) in &passages {
            assert!(chunk.len() <= PASSAGE_TARGET_BYTES);
            assert!(chunk.chars().all(|c| c == 'é'));
        }
    }

    #[test]
    fn minified_bundle_guard_caps_passages_on_multi_megabyte_single_line() {
        // Simulates a 2.5 MB minified JS bundle (previously 2,485 GPU dispatches).
        let bundle = "function a(x){return x+1;}".repeat(100_000);
        assert!(bundle.len() > 2_500_000);
        assert!(is_minified_text(&bundle));
        let passages = split_passages(&bundle);
        assert_eq!(passages.len(), MINIFIED_MAX_PASSAGES);
    }

    #[test]
    fn large_normal_source_file_is_not_flagged_minified_and_respects_max_cap() {
        let line = "let value = compute_metric(input, config);\n";
        let huge_source = line.repeat(10_000); // ~430 KB normal code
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

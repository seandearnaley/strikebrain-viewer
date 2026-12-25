//! Cache-friendly contiguous `f16` vector slab with a 256-bit binary sign
//! quantization funnel (`[u64; 4]` Hamming prefilter via hardware `popcnt`).
//!
//! Stores every loaded 256-dim embedding sequentially in flat buffers rather than
//! per-file heap allocations, plus a dense L2-normalized unit centroid per file.
//! Below [`BINARY_FUNNEL_THRESHOLD`] live vectors, scoring runs exact `f16`
//! dot products directly over the contiguous slab. At or above the threshold, a
//! two-stage funnel scans 32-byte binary sign codes to shortlist candidate files
//! in linear time and reranks every shortlisted file with exact `f16` cosine.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use explorer::KindFilter;
use half::f16;
use half::slice::HalfFloatSliceExt as _;

use super::Entry;
use super::encoder::WIDTH;
use super::results::{
    FileFilter, Hit, MatchProvenance, MediaKind, SegmentSpan, SemanticHeatmap, SemanticSpan,
};

/// Minimum number of live vectors before activating the two-stage binary
/// Hamming shortlist funnel. Below this count, exact contiguous `f16` scanning
/// already completes in sub-millisecond time.
pub(crate) const BINARY_FUNNEL_THRESHOLD: usize = 2048;

const SHORTLIST_MULTIPLIER: usize = 16;
const SHORTLIST_MIN: usize = 512;
const SHORTLIST_MAX: usize = 4096;
const COMPACT_MIN_SLOTS: usize = 1024;
const MAX_DIRECT_SEED_VECTORS: usize = 12;
const ROCCHIO_ALPHA: f32 = 1.0;
const ROCCHIO_BETA: f32 = 0.65;
const TOMBSTONE: u32 = u32::MAX;

const _: () = assert!(WIDTH == 256, "BinaryCode assumes 256-dim embeddings");

/// 256-bit sign-quantized binary embedding (`4 × u64` = 32 bytes).
/// Bit `i` is `1` when dimension `i` is non-negative (`>= 0.0`).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct BinaryCode(pub [u64; 4]);

impl BinaryCode {
    /// Quantizes a 256-dim `f32` vector into a 256-bit sign code.
    #[must_use]
    pub(crate) fn from_f32(vector: &[f32]) -> Self {
        let mut words = [0_u64; 4];
        for (word_idx, chunk) in vector.as_chunks::<64>().0.iter().take(4).enumerate() {
            let mut bits = 0_u64;
            for (bit_idx, &val) in chunk.iter().enumerate() {
                if val >= 0.0 {
                    bits |= 1_u64 << bit_idx;
                }
            }
            words[word_idx] = bits;
        }
        Self(words)
    }

    /// Quantizes a 256-dim `f16` vector into a 256-bit sign code without
    /// floating-point conversion.
    #[must_use]
    pub(crate) fn from_f16(vector: &[f16]) -> Self {
        let mut words = [0_u64; 4];
        for (word_idx, chunk) in vector.as_chunks::<64>().0.iter().take(4).enumerate() {
            let mut bits = 0_u64;
            for (bit_idx, &val) in chunk.iter().enumerate() {
                let raw = val.to_bits();
                // IEEE-754 half precision: non-negative iff sign bit is 0 or value is -0.0
                // (all 15 exponent and mantissa bits zero).
                let is_non_negative = (raw & 0x8000) == 0 || raw.trailing_zeros() >= 15;
                if is_non_negative {
                    bits |= 1_u64 << bit_idx;
                }
            }
            words[word_idx] = bits;
        }
        Self(words)
    }

    /// Hamming distance in `0..=256` between two binary sign codes.
    #[inline]
    #[must_use]
    pub(crate) const fn hamming_distance(self, other: Self) -> u32 {
        (self.0[0] ^ other.0[0]).count_ones()
            + (self.0[1] ^ other.0[1]).count_ones()
            + (self.0[2] ^ other.0[2]).count_ones()
            + (self.0[3] ^ other.0[3]).count_ones()
    }
}

#[inline]
pub(crate) fn dot(a: &[f32; WIDTH], b: &[f32; WIDTH]) -> f32 {
    let mut lanes = [0.0_f32; 8];
    for (a, b) in a.as_chunks::<8>().0.iter().zip(b.as_chunks::<8>().0) {
        for i in 0..8 {
            lanes[i] += a[i] * b[i];
        }
    }
    lanes.iter().sum()
}

#[inline]
fn dot_f16_f32(
    half_vec: &[f16; WIDTH],
    query_vec: &[f32; WIDTH],
    scratch: &mut [f32; WIDTH],
) -> f32 {
    half_vec.convert_to_f32_slice(scratch);
    dot(scratch, query_vec)
}

/// Computes the L2-normalized centroid of one or more packed `WIDTH`-dim `f32` vectors.
pub(crate) fn centroid_unit_f32(vectors: &[f32]) -> Vec<f32> {
    let mut sum = vec![0.0_f32; WIDTH];
    for chunk in vectors.as_chunks::<WIDTH>().0 {
        for (acc, &val) in sum.iter_mut().zip(chunk) {
            *acc += val;
        }
    }
    normalize_in_place(&mut sum);
    sum
}

/// Combines positive and negative seed embeddings (and an optional text query
/// anchor) via Rocchio vector algebra: `norm(alpha * mean(v+) - beta * mean(v-))`.
///
/// Each input slice may hold one or more packed `WIDTH`-dim vectors; multi-segment
/// seeds are mean-pooled to a unit centroid before blending so long files do not
/// drown out single-vector images.
pub(crate) fn combine_rocchio(
    positives: &[Vec<f32>],
    negatives: &[Vec<f32>],
    text_anchor: Option<&[f32]>,
) -> Option<Vec<f32>> {
    let pos_centroids: Vec<Vec<f32>> = positives
        .iter()
        .filter(|v| v.len() >= WIDTH)
        .map(|v| centroid_unit_f32(v))
        .collect();
    let neg_centroids: Vec<Vec<f32>> = negatives
        .iter()
        .filter(|v| v.len() >= WIDTH)
        .map(|v| centroid_unit_f32(v))
        .collect();
    let anchor = text_anchor.filter(|v| v.len() == WIDTH);

    if pos_centroids.is_empty() && neg_centroids.is_empty() {
        return anchor.map(<[f32]>::to_vec);
    }

    let mut combined = vec![0.0_f32; WIDTH];
    if !pos_centroids.is_empty() {
        let pos_flat: Vec<f32> = pos_centroids.into_iter().flatten().collect();
        let pos_mean = centroid_unit_f32(&pos_flat);
        for (acc, &val) in combined.iter_mut().zip(&pos_mean) {
            *acc += ROCCHIO_ALPHA * val;
        }
    } else if let Some(text_vec) = anchor {
        for (acc, &val) in combined.iter_mut().zip(text_vec) {
            *acc += ROCCHIO_ALPHA * val;
        }
    }

    if !neg_centroids.is_empty() {
        let neg_flat: Vec<f32> = neg_centroids.into_iter().flatten().collect();
        let neg_mean = centroid_unit_f32(&neg_flat);
        for (acc, &val) in combined.iter_mut().zip(&neg_mean) {
            *acc -= ROCCHIO_BETA * val;
        }
    }

    let norm = combined.iter().map(|&v| v * v).sum::<f32>().sqrt();
    if !norm.is_finite() || norm <= f32::EPSILON {
        return None;
    }
    for val in &mut combined {
        *val /= norm;
    }
    Some(combined)
}

fn centroid_unit_f16(vectors: &[f16]) -> [f16; WIDTH] {
    let chunks = vectors.as_chunks::<WIDTH>().0;
    let mut out = [f16::ZERO; WIDTH];
    if chunks.is_empty() {
        return out;
    }
    if chunks.len() == 1 {
        out.copy_from_slice(&chunks[0]);
        return out;
    }
    let mut scratch = [0.0_f32; WIDTH];
    let mut sum = [0.0_f32; WIDTH];
    for chunk in chunks {
        chunk.convert_to_f32_slice(&mut scratch);
        for (acc, &val) in sum.iter_mut().zip(&scratch) {
            *acc += val;
        }
    }
    normalize_in_place(&mut sum);
    out.convert_from_f32_slice(&sum);
    out
}

fn normalize_in_place(vec: &mut [f32]) {
    let norm = vec.iter().map(|&v| v * v).sum::<f32>().sqrt();
    if norm.is_finite() && norm > f32::EPSILON {
        for val in vec {
            *val /= norm;
        }
    }
}

#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "cosine score is clamped to 0.0..=1.0 before scaling to 0..=100 without falsely rounding non-exact matches up to 100"
)]
pub(crate) fn similarity_pct(score: f32) -> u8 {
    let clamped = score.clamp(0.0, 1.0);
    if clamped >= 0.9999 {
        100
    } else {
        ((clamped * 100.0).round() as u8).min(99)
    }
}

fn score_to_pct(score: f32) -> u8 {
    similarity_pct(score)
}

/// Minimum peak cosine similarity required before displaying a sub-file
/// semantic relevance sparkline.
const HEATMAP_MIN_PEAK: f32 = 0.15;

/// Scores every stored sub-file segment (`vectors`, packed in `WIDTH`-dim `f16`
/// slices) against a normalized `WIDTH`-dim `query_vector` and produces a
/// normalized [`SemanticHeatmap`] for Audio, Video, or Text views.
///
/// Returns `None` when the file has fewer than two segments (no sub-file
/// distribution to visualize) or its peak relevance sits below [`HEATMAP_MIN_PEAK`].
#[expect(
    clippy::cast_precision_loss,
    reason = "segment indices, timestamps, and byte offsets normalize cleanly to 0..=1 fractions"
)]
pub(super) fn score_segments_to_heatmap(
    path: &Path,
    vectors: &[f16],
    spans: &[SegmentSpan],
    query_vector: &[f32],
    text_contents: Option<&str>,
) -> Option<SemanticHeatmap> {
    let query_vector: &[f32; WIDTH] = query_vector.try_into().ok()?;
    let chunks = vectors.as_chunks::<WIDTH>().0;
    if chunks.len() < 2 {
        return None;
    }
    let mut scratch = [0.0_f32; WIDTH];
    let mut scores = Vec::with_capacity(chunks.len());
    let mut peak = f32::NEG_INFINITY;
    let mut min_score = f32::INFINITY;
    let mut peak_index = 0usize;
    for (idx, chunk) in chunks.iter().enumerate() {
        let score = dot_f16_f32(chunk, query_vector, &mut scratch);
        if score > peak {
            peak = score;
            peak_index = idx;
        }
        if score < min_score {
            min_score = score;
        }
        scores.push(score);
    }
    if !peak.is_finite() || peak < HEATMAP_MIN_PEAK {
        return None;
    }
    let flat_band = (peak - min_score) < 0.04;
    let floor = (peak * 0.45).max(0.10).min(min_score.max(0.10));
    let denom = (peak - floor).max(0.05);
    let intensity_for = |score: f32| -> f32 {
        if flat_band {
            score.clamp(0.0, 1.0)
        } else {
            ((score - floor) / denom).clamp(0.0, 1.0)
        }
    };

    let count = chunks.len();
    let mut out = Vec::with_capacity(count);
    if spans.len() == count {
        let total_ms = spans.iter().map(|s| s.end_ms).max().unwrap_or(1).max(1) as f32;
        for (span, score) in spans.iter().zip(scores) {
            let start_frac = (span.start_ms as f32 / total_ms).clamp(0.0, 1.0);
            let end_frac = (span.end_ms as f32 / total_ms).clamp(start_frac, 1.0);
            out.push(SemanticSpan {
                start_frac,
                end_frac,
                score,
                intensity: intensity_for(score),
                start_ms: Some(span.start_ms),
                byte_offset: None,
            });
        }
    } else {
        let passages = text_contents.map(super::encoder::split_passages);
        let total_bytes = text_contents.map_or(0, str::len);
        if let Some(passages) = passages.filter(|p| p.len() == count && total_bytes > 0) {
            let total_f = total_bytes as f32;
            for ((chunk, end_offset), score) in passages.into_iter().zip(scores) {
                let start_byte = end_offset.saturating_sub(chunk.len());
                let start_frac = (start_byte as f32 / total_f).clamp(0.0, 1.0);
                let end_frac = (end_offset as f32 / total_f).clamp(start_frac, 1.0);
                out.push(SemanticSpan {
                    start_frac,
                    end_frac,
                    score,
                    intensity: intensity_for(score),
                    start_ms: None,
                    byte_offset: Some(start_byte),
                });
            }
        } else {
            for (idx, score) in scores.into_iter().enumerate() {
                let start_frac = idx as f32 / count as f32;
                let end_frac = (idx + 1) as f32 / count as f32;
                let byte_offset = (total_bytes > 0).then(|| idx * total_bytes / count);
                out.push(SemanticSpan {
                    start_frac,
                    end_frac,
                    score,
                    intensity: intensity_for(score),
                    start_ms: None,
                    byte_offset,
                });
            }
        }
    }

    Some(SemanticHeatmap {
        path: path.to_path_buf(),
        spans: out,
        peak_index,
    })
}

/// Lightweight dense centroid view of one live file in [`VectorSlab`], used
/// by kNN graph construction, perceptual duplicate detection, topic clustering,
/// and Phase 3 Atlas projection (`STR-66`).
#[derive(Clone, Debug)]
pub(crate) struct CentroidItem {
    pub path: PathBuf,
    pub kind: MediaKind,
    pub size: u64,
    pub modified: i64,
    pub centroid: [f32; WIDTH],
}

#[derive(Clone, Debug)]
struct FileRecord {
    hit: Hit,
    spans: Vec<SegmentSpan>,
    vec_start: usize,
    vec_count: usize,
}

/// Contiguous in-memory vector slab supporting incremental updates, O(1)
/// deletion with automatic compaction, per-file centroids, and two-stage binary
/// Hamming prefiltering at scale.
#[derive(Clone, Debug, Default)]
pub(crate) struct VectorSlab {
    files: Vec<FileRecord>,
    file_kinds: Vec<MediaKind>,
    positions: HashMap<PathBuf, usize>,
    counts: [usize; 4],
    /// Flat packed segment vectors (`slot * WIDTH .. (slot + 1) * WIDTH`).
    vectors: Vec<f16>,
    /// 256-bit sign codes aligned 1:1 with segment vector slots in `vectors`.
    codes: Vec<BinaryCode>,
    /// Owning file index per segment vector slot, or [`TOMBSTONE`] if dead.
    vec_owner: Vec<u32>,
    /// Flat packed L2-normalized file centroids (`file_idx * WIDTH ..`).
    centroids: Vec<f16>,
    /// Count of live (non-tombstoned) segment vectors.
    live_vectors: usize,
}

pub(crate) struct SlabFileSegments {
    pub size: u64,
    pub modified: i64,
    pub vectors: Vec<f16>,
    pub spans: Vec<SegmentSpan>,
}

impl VectorSlab {
    /// Builds a slab from an iterator of [`Entry`] values, deduplicating by path.
    pub(crate) fn from_entries(entries: impl IntoIterator<Item = Entry>) -> Self {
        let iter = entries.into_iter();
        let (lower, _) = iter.size_hint();
        let mut slab = Self {
            files: Vec::with_capacity(lower),
            file_kinds: Vec::with_capacity(lower),
            positions: HashMap::with_capacity(lower),
            counts: [0; 4],
            vectors: Vec::with_capacity(lower.saturating_mul(WIDTH)),
            codes: Vec::with_capacity(lower),
            vec_owner: Vec::with_capacity(lower),
            centroids: Vec::with_capacity(lower.saturating_mul(WIDTH)),
            live_vectors: 0,
        };
        for entry in iter {
            if !slab.positions.contains_key(&entry.hit.path) {
                slab.upsert(entry);
            }
        }
        slab
    }

    /// Number of indexed files stored in this slab.
    #[cfg(test)]
    #[must_use]
    pub(crate) const fn len(&self) -> usize {
        self.files.len()
    }

    /// Returns `true` when no indexed files are present.
    #[must_use]
    pub(crate) const fn is_empty(&self) -> bool {
        self.files.is_empty()
    }

    /// Number of indexed files matching `kind`.
    #[must_use]
    pub(crate) const fn indexed_count(&self, kind: KindFilter) -> usize {
        match kind {
            KindFilter::All => self.files.len(),
            KindFilter::Images => self.counts[MediaKind::Image.as_index()],
            KindFilter::Audio => self.counts[MediaKind::Audio.as_index()],
            KindFilter::Video => self.counts[MediaKind::Video.as_index()],
            KindFilter::Text => self.counts[MediaKind::Text.as_index()],
        }
    }

    pub(crate) fn has_current_entry(&self, path: &Path, size: u64, modified: i64) -> bool {
        self.positions
            .get(path)
            .and_then(|&idx| self.files.get(idx))
            .is_some_and(|rec| rec.hit.size == size && rec.hit.modified == modified)
    }

    pub(crate) fn kind_of(&self, path: &Path) -> Option<MediaKind> {
        self.positions
            .get(path)
            .and_then(|&idx| self.file_kinds.get(idx).copied())
    }

    pub(crate) fn paths(&self) -> impl Iterator<Item = &Path> {
        self.positions.keys().map(PathBuf::as_path)
    }

    pub(crate) fn indexed_count_in_scope(&self, kind: KindFilter, scope: &Path) -> usize {
        self.files
            .iter()
            .filter(|file| file.hit.kind.matches_filter(kind) && file.hit.path.starts_with(scope))
            .count()
    }

    /// Inserts or replaces one indexed file and its packed segment vectors.
    pub(crate) fn upsert(&mut self, entry: Entry) {
        let vec_count = entry.vectors.len() / WIDTH;
        if vec_count == 0 {
            return;
        }
        let usable = vec_count * WIDTH;
        let vec_slice = &entry.vectors[..usable];
        let centroid = centroid_unit_f16(vec_slice);

        if let Some(&file_idx) = self.positions.get(&entry.hit.path) {
            let old = &self.files[file_idx];
            self.counts[old.hit.kind.as_index()] -= 1;
            self.counts[entry.hit.kind.as_index()] += 1;
            self.file_kinds[file_idx] = entry.hit.kind;
            let centroid_start = file_idx * WIDTH;
            self.centroids[centroid_start..centroid_start + WIDTH].copy_from_slice(&centroid);

            // Reuse existing slot range in place when vector count matches;
            // otherwise tombstone the old range and append the new vectors.
            if old.vec_count == vec_count {
                let start = old.vec_start;
                self.vectors[start * WIDTH..(start + vec_count) * WIDTH].copy_from_slice(vec_slice);
                for (offset, chunk) in vec_slice.as_chunks::<WIDTH>().0.iter().enumerate() {
                    self.codes[start + offset] = BinaryCode::from_f16(chunk);
                }
                self.files[file_idx].hit = entry.hit;
                self.files[file_idx].spans = entry.spans;
            } else {
                let old_start = old.vec_start;
                let old_count = old.vec_count;
                self.vec_owner[old_start..old_start + old_count].fill(TOMBSTONE);
                self.live_vectors -= old_count;
                let vec_start = self.append_vectors(file_idx, vec_slice);
                self.files[file_idx] = FileRecord {
                    hit: entry.hit,
                    spans: entry.spans,
                    vec_start,
                    vec_count,
                };
                self.maybe_compact();
            }
            return;
        }

        let file_idx = self.files.len();
        let vec_start = self.append_vectors(file_idx, vec_slice);
        self.counts[entry.hit.kind.as_index()] += 1;
        self.positions.insert(entry.hit.path.clone(), file_idx);
        self.file_kinds.push(entry.hit.kind);
        self.centroids.extend_from_slice(&centroid);
        self.files.push(FileRecord {
            hit: entry.hit,
            spans: entry.spans,
            vec_start,
            vec_count,
        });
    }

    fn append_vectors(&mut self, file_idx: usize, vec_slice: &[f16]) -> usize {
        let vec_start = self.codes.len();
        let owner = u32::try_from(file_idx).expect("file index fits in u32");
        self.vectors.extend_from_slice(vec_slice);
        for chunk in vec_slice.as_chunks::<WIDTH>().0 {
            self.codes.push(BinaryCode::from_f16(chunk));
            self.vec_owner.push(owner);
        }
        self.live_vectors += vec_slice.len() / WIDTH;
        vec_start
    }

    /// Removes `paths` from the slab in O(1) per file, compacting dead vector
    /// slots once fragmentation exceeds 25%.
    pub(crate) fn remove_paths(&mut self, paths: &[PathBuf]) -> bool {
        let mut removed_any = false;
        for path in paths {
            let Some(file_idx) = self.positions.remove(path) else {
                continue;
            };
            removed_any = true;
            let removed = self.files.swap_remove(file_idx);
            self.file_kinds.swap_remove(file_idx);
            self.counts[removed.hit.kind.as_index()] -= 1;

            // Swap-remove centroid slice for `file_idx`.
            let last_centroid_start = self.centroids.len() - WIDTH;
            let target_start = file_idx * WIDTH;
            if target_start != last_centroid_start {
                self.centroids.copy_within(
                    last_centroid_start..last_centroid_start + WIDTH,
                    target_start,
                );
            }
            self.centroids.truncate(last_centroid_start);

            // Tombstone the removed file's segment vector slots.
            self.vec_owner[removed.vec_start..removed.vec_start + removed.vec_count]
                .fill(TOMBSTONE);
            self.live_vectors -= removed.vec_count;

            // Fix up the swapped-in file's position map and vector owner tags.
            if let Some(swapped) = self.files.get(file_idx) {
                self.positions.insert(swapped.hit.path.clone(), file_idx);
                let new_owner = u32::try_from(file_idx).expect("file index fits in u32");
                self.vec_owner[swapped.vec_start..swapped.vec_start + swapped.vec_count]
                    .fill(new_owner);
            }
        }
        if removed_any {
            self.maybe_compact();
        }
        removed_any
    }

    fn maybe_compact(&mut self) {
        let total = self.codes.len();
        let dead = total.saturating_sub(self.live_vectors);
        if total >= COMPACT_MIN_SLOTS && dead * 4 > total {
            self.compact();
        }
    }

    fn compact(&mut self) {
        let mut new_vectors = Vec::with_capacity(self.live_vectors * WIDTH);
        let mut new_codes = Vec::with_capacity(self.live_vectors);
        let mut new_owner = Vec::with_capacity(self.live_vectors);

        for (file_idx, record) in self.files.iter_mut().enumerate() {
            let old_start = record.vec_start;
            let count = record.vec_count;
            let new_start = new_codes.len();
            let owner = u32::try_from(file_idx).expect("file index fits in u32");
            new_vectors
                .extend_from_slice(&self.vectors[old_start * WIDTH..(old_start + count) * WIDTH]);
            new_codes.extend_from_slice(&self.codes[old_start..old_start + count]);
            new_owner.resize(new_start + count, owner);
            record.vec_start = new_start;
        }

        self.vectors = new_vectors;
        self.codes = new_codes;
        self.vec_owner = new_owner;
        self.live_vectors = self.codes.len();
    }

    /// Reads all stored segment vectors for `path` as `f32` (for Find Similar seeds).
    /// When the file has more than 12 segments, returns its precomputed unit
    /// centroid directly to avoid redundant mean-pooling.
    pub(crate) fn seed_vectors_for(&self, path: &Path) -> Option<Vec<f32>> {
        let &file_idx = self.positions.get(path)?;
        let record = self.files.get(file_idx)?;
        if record.vec_count == 0 {
            return None;
        }
        if record.vec_count > MAX_DIRECT_SEED_VECTORS {
            let start = file_idx * WIDTH;
            let mut out = vec![0.0_f32; WIDTH];
            self.centroids[start..start + WIDTH].convert_to_f32_slice(&mut out);
            return Some(out);
        }
        let start = record.vec_start * WIDTH;
        let len = record.vec_count * WIDTH;
        let mut out = vec![0.0_f32; len];
        self.vectors[start..start + len].convert_to_f32_slice(&mut out);
        Some(out)
    }

    /// Ranks indexed files against one unit-normalized `WIDTH`-dim `query_vec`.
    #[cfg(test)]
    pub(crate) fn rank_semantic(
        &self,
        query_vec: &[f32],
        filter: FileFilter,
        min_score: f32,
        limit: usize,
    ) -> Vec<Hit> {
        self.rank_semantic_scored(query_vec, None, None, filter, min_score, limit)
            .into_iter()
            .map(|(_, hit)| hit)
            .collect()
    }

    pub(crate) fn rank_semantic_scored(
        &self,
        query_vec: &[f32],
        scope: Option<&Path>,
        shadowed: Option<&Self>,
        filter: FileFilter,
        min_score: f32,
        limit: usize,
    ) -> Vec<(f32, Hit)> {
        let Ok(query_vec) = query_vec.try_into() else {
            return Vec::new();
        };
        let excluded = self.build_exclude_set_with(&[], shadowed);
        self.rank_queries_with_threshold(
            &[query_vec],
            scope,
            &excluded,
            filter,
            min_score,
            limit,
            BINARY_FUNNEL_THRESHOLD,
        )
    }

    /// Ranks indexed files by cosine similarity to `seed_vectors` (one or more
    /// packed `WIDTH`-dim unit embeddings), excluding every path in `exclude`.
    pub(crate) fn rank_similar_excluding(
        &self,
        seed_vectors: &[f32],
        exclude: &[PathBuf],
        filter: FileFilter,
        min_score: f32,
        limit: usize,
    ) -> Vec<Hit> {
        self.rank_similar_excluding_scored(
            seed_vectors,
            None,
            exclude,
            None,
            filter,
            min_score,
            limit,
        )
        .into_iter()
        .map(|(_, hit)| hit)
        .collect()
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "similarity ranking threads seeds, scope, explicit exclusions, shadowed overlay slab, filter, threshold, and limit"
    )]
    pub(crate) fn rank_similar_excluding_scored(
        &self,
        seed_vectors: &[f32],
        scope: Option<&Path>,
        exclude: &[PathBuf],
        shadowed: Option<&Self>,
        filter: FileFilter,
        min_score: f32,
        limit: usize,
    ) -> Vec<(f32, Hit)> {
        let seed_count = seed_vectors.len() / WIDTH;
        if seed_count == 0 || limit == 0 {
            return Vec::new();
        }
        let centroid =
            (seed_count > MAX_DIRECT_SEED_VECTORS).then(|| centroid_unit_f32(seed_vectors));
        let queries = centroid.as_deref().unwrap_or(seed_vectors);
        let queries: Vec<&[f32; WIDTH]> = queries.as_chunks().0.iter().collect();
        let excluded = self.build_exclude_set_with(exclude, shadowed);
        self.rank_queries_with_threshold(
            &queries,
            scope,
            &excluded,
            filter,
            min_score,
            limit,
            BINARY_FUNNEL_THRESHOLD,
        )
    }

    fn build_exclude_set_with(&self, paths: &[PathBuf], shadowed: Option<&Self>) -> ExcludeSet {
        let mut first: Option<usize> = None;
        let mut many: Option<HashSet<usize>> = None;
        let mut insert = |idx: usize| {
            if let Some(set) = &mut many {
                set.insert(idx);
            } else if let Some(prev) = first {
                if prev != idx {
                    let mut set = HashSet::new();
                    set.insert(prev);
                    set.insert(idx);
                    many = Some(set);
                }
            } else {
                first = Some(idx);
            }
        };
        for path in paths {
            if let Some(&idx) = self.positions.get(path) {
                insert(idx);
            }
        }
        if let Some(overlay) = shadowed {
            for path in overlay.paths() {
                if let Some(&idx) = self.positions.get(path) {
                    insert(idx);
                }
            }
        }
        match (many, first) {
            (Some(set), _) => ExcludeSet::Many(set),
            (None, Some(idx)) => ExcludeSet::One(idx),
            (None, None) => ExcludeSet::None,
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "internal ranking entry threads query vectors, optional scope, exclusions, filter, threshold, and limit"
    )]
    fn rank_queries_with_threshold(
        &self,
        queries: &[&[f32; WIDTH]],
        scope: Option<&Path>,
        excluded: &ExcludeSet,
        filter: FileFilter,
        min_score: f32,
        limit: usize,
        funnel_threshold: usize,
    ) -> Vec<(f32, Hit)> {
        if queries.is_empty() || limit == 0 || self.files.is_empty() {
            return Vec::new();
        }
        if self.live_vectors >= funnel_threshold {
            self.rank_funnel(queries, scope, excluded, filter, min_score, limit)
        } else {
            self.rank_exact(queries, scope, excluded, filter, min_score, limit)
        }
    }

    fn admits(
        &self,
        file_idx: usize,
        scope: Option<&Path>,
        excluded: &ExcludeSet,
        filter: FileFilter,
    ) -> bool {
        if excluded.contains(file_idx) || !filter.admits_kind(self.file_kinds[file_idx]) {
            return false;
        }
        if let Some(dir) = scope
            && !self.files[file_idx].hit.path.starts_with(dir)
        {
            return false;
        }
        !filter.reads_metadata() || {
            let hit = &self.files[file_idx].hit;
            filter.admits(hit.kind, hit.size, hit.modified)
        }
    }

    fn rank_exact(
        &self,
        queries: &[&[f32; WIDTH]],
        folder: Option<&Path>,
        excluded: &ExcludeSet,
        filter: FileFilter,
        min_score: f32,
        limit: usize,
    ) -> Vec<(f32, Hit)> {
        let mut scratch = [0.0_f32; WIDTH];
        let mut top: Vec<(f32, usize, usize)> = Vec::with_capacity(limit.min(self.files.len()));

        for (file_idx, record) in self.files.iter().enumerate() {
            if !self.admits(file_idx, folder, excluded, filter) {
                continue;
            }
            let (score, best_vec) = self.best_file_cosine(record, queries, &mut scratch);
            if score < min_score || !score.is_finite() {
                continue;
            }
            insert_top(&mut top, limit, (score, file_idx, best_vec));
        }
        self.materialize_scored_hits(top)
    }

    fn rank_funnel(
        &self,
        queries: &[&[f32; WIDTH]],
        folder: Option<&Path>,
        excluded: &ExcludeSet,
        filter: FileFilter,
        min_score: f32,
        limit: usize,
    ) -> Vec<(f32, Hit)> {
        let query_codes: Vec<BinaryCode> =
            queries.iter().map(|q| BinaryCode::from_f32(*q)).collect();
        let mut best_hamming = vec![u16::MAX; self.files.len()];
        let admitted: Vec<bool> = (0..self.files.len())
            .map(|file_idx| self.admits(file_idx, folder, excluded, filter))
            .collect();

        // Stage 1: linear scan over 32-byte binary codes.
        if query_codes.len() == 1 {
            let qcode = query_codes[0];
            for (&code, &owner) in self.codes.iter().zip(&self.vec_owner) {
                if owner == TOMBSTONE {
                    continue;
                }
                let file_idx = owner as usize;
                if !admitted[file_idx] {
                    continue;
                }
                #[expect(
                    clippy::cast_possible_truncation,
                    reason = "256-bit Hamming distance is always in 0..=256 and fits in u16"
                )]
                let dist = code.hamming_distance(qcode) as u16;
                if dist < best_hamming[file_idx] {
                    best_hamming[file_idx] = dist;
                }
            }
        } else {
            for (&code, &owner) in self.codes.iter().zip(&self.vec_owner) {
                if owner == TOMBSTONE {
                    continue;
                }
                let file_idx = owner as usize;
                if !admitted[file_idx] {
                    continue;
                }
                let mut best_d = u32::MAX;
                for &qcode in &query_codes {
                    let d = code.hamming_distance(qcode);
                    if d < best_d {
                        best_d = d;
                    }
                }
                #[expect(
                    clippy::cast_possible_truncation,
                    reason = "256-bit Hamming distance is always in 0..=256 and fits in u16"
                )]
                let dist = best_d as u16;
                if dist < best_hamming[file_idx] {
                    best_hamming[file_idx] = dist;
                }
            }
        }

        let mut shortlist: Vec<(u16, usize)> = best_hamming
            .into_iter()
            .enumerate()
            .filter_map(|(file_idx, dist)| (dist != u16::MAX).then_some((dist, file_idx)))
            .collect();
        let shortlist_cap = limit
            .saturating_mul(SHORTLIST_MULTIPLIER)
            .clamp(SHORTLIST_MIN, SHORTLIST_MAX);
        if shortlist.len() > shortlist_cap {
            shortlist.select_nth_unstable_by_key(shortlist_cap, |&(dist, _)| dist);
            shortlist.truncate(shortlist_cap);
        }

        // Stage 2: exact f16 cosine rerank across every shortlisted file.
        let mut scratch = [0.0_f32; WIDTH];
        let mut top: Vec<(f32, usize, usize)> = Vec::with_capacity(limit.min(shortlist.len()));
        for (_, file_idx) in shortlist {
            let record = &self.files[file_idx];
            let (score, best_vec) = self.best_file_cosine(record, queries, &mut scratch);
            if score < min_score || !score.is_finite() {
                continue;
            }
            insert_top(&mut top, limit, (score, file_idx, best_vec));
        }
        self.materialize_scored_hits(top)
    }

    fn best_file_cosine(
        &self,
        record: &FileRecord,
        queries: &[&[f32; WIDTH]],
        scratch: &mut [f32; WIDTH],
    ) -> (f32, usize) {
        let start = record.vec_start * WIDTH;
        let end = (record.vec_start + record.vec_count) * WIDTH;
        let slice = &self.vectors[start..end];
        let mut best = f32::NEG_INFINITY;
        let mut best_idx = 0usize;

        for (seg_idx, chunk) in slice.as_chunks::<WIDTH>().0.iter().enumerate() {
            chunk.convert_to_f32_slice(scratch);
            for query in queries {
                let score = dot(scratch, query);
                if score > best {
                    best = score;
                    best_idx = seg_idx;
                }
            }
        }
        (best, best_idx)
    }

    fn materialize_scored_hits(&self, top: Vec<(f32, usize, usize)>) -> Vec<(f32, Hit)> {
        top.into_iter()
            .map(|(score, file_idx, best_vec)| {
                let record = &self.files[file_idx];
                let mut hit = record.hit.clone();
                hit.provenance = MatchProvenance {
                    semantic: true,
                    score_pct: Some(score_to_pct(score)),
                    ..MatchProvenance::default()
                };
                hit.span = record.spans.get(best_vec).copied();
                (score, hit)
            })
            .collect()
    }

    /// Exports every live file's L2-normalized centroid sorted deterministically
    /// by path for kNN graph construction, duplicate clustering, topic grouping,
    /// and 2D Atlas projection.
    pub(crate) fn centroid_items(&self) -> Vec<CentroidItem> {
        self.centroid_items_matching(|_| true)
    }

    pub(crate) fn centroid_items_in_scope(&self, scope: &Path) -> Vec<CentroidItem> {
        self.centroid_items_matching(|path| path.starts_with(scope))
    }

    fn centroid_items_matching(&self, predicate: impl Fn(&Path) -> bool) -> Vec<CentroidItem> {
        let mut items = Vec::with_capacity(self.positions.len());
        let mut scratch = [0.0_f32; WIDTH];
        for (idx, record) in self.files.iter().enumerate() {
            if !predicate(&record.hit.path) {
                continue;
            }
            let c_start = idx * WIDTH;
            let c_slice = &self.centroids[c_start..c_start + WIDTH];
            c_slice.convert_to_f32_slice(&mut scratch);
            normalize_in_place(&mut scratch);
            items.push(CentroidItem {
                path: record.hit.path.clone(),
                kind: record.hit.kind,
                size: record.hit.size,
                modified: record.hit.modified,
                centroid: scratch,
            });
        }
        items.sort_by(|a, b| a.path.cmp(&b.path));
        items
    }

    #[cfg(test)]
    pub(crate) fn entries_in_scope(&self, scope: &Path) -> Vec<Entry> {
        let mut out = Vec::with_capacity(self.files.len());
        for record in &self.files {
            if !record.hit.path.starts_with(scope) {
                continue;
            }
            let start = record.vec_start * WIDTH;
            let end = (record.vec_start + record.vec_count) * WIDTH;
            out.push(Entry {
                hit: record.hit.clone(),
                vectors: self.vectors[start..end].to_vec(),
                spans: record.spans.clone(),
            });
        }
        out
    }

    pub(crate) fn centroid_for(&self, path: &Path) -> Option<[f32; WIDTH]> {
        let &idx = self.positions.get(path)?;
        let c_start = idx * WIDTH;
        let mut out = [0.0_f32; WIDTH];
        self.centroids[c_start..c_start + WIDTH].convert_to_f32_slice(&mut out);
        normalize_in_place(&mut out);
        Some(out)
    }

    pub(crate) fn visit_centroids(&self, mut visit: impl FnMut(&Path, MediaKind, &[f32; WIDTH])) {
        let mut scratch = [0.0_f32; WIDTH];
        for (idx, record) in self.files.iter().enumerate() {
            let start = idx * WIDTH;
            self.centroids[start..start + WIDTH].convert_to_f32_slice(&mut scratch);
            visit(&record.hit.path, record.hit.kind, &scratch);
        }
    }

    pub(crate) fn sample_background_centroids(
        &self,
        exclude: &HashSet<&Path>,
        max_samples: usize,
    ) -> Vec<[f32; WIDTH]> {
        if max_samples == 0 || self.files.is_empty() {
            return Vec::new();
        }
        let mut indices: Vec<usize> = self
            .files
            .iter()
            .enumerate()
            .filter_map(|(ix, rec)| (!exclude.contains(rec.hit.path.as_path())).then_some(ix))
            .collect();
        if indices.is_empty() {
            return Vec::new();
        }
        indices.sort_by(|&a, &b| self.files[a].hit.path.cmp(&self.files[b].hit.path));
        let count = indices.len().min(max_samples);
        let mut out = Vec::with_capacity(count);
        let mut scratch = [0.0_f32; WIDTH];
        for step in 0..count {
            let pick = if count == indices.len() {
                step
            } else {
                (step * indices.len()) / count
            };
            let idx = indices[pick];
            let c_start = idx * WIDTH;
            self.centroids[c_start..c_start + WIDTH].convert_to_f32_slice(&mut scratch);
            normalize_in_place(&mut scratch);
            out.push(scratch);
        }
        out
    }

    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "a probability is clamped to 0..=1 before it is scaled to a percentage"
    )]
    pub(crate) fn rank_linear_probe(
        &self,
        scope: Option<&Path>,
        weights: &[f32],
        bias: f32,
        filter: FileFilter,
        min_prob: f32,
        limit: usize,
    ) -> Vec<(f32, Hit)> {
        let Ok(weights) = weights.try_into() else {
            return Vec::new();
        };
        if limit == 0 || self.files.is_empty() {
            return Vec::new();
        }
        let mut scratch = [0.0_f32; WIDTH];
        let mut top: Vec<(f32, usize, usize)> = Vec::with_capacity(limit.min(self.files.len()));

        for (file_idx, record) in self.files.iter().enumerate() {
            if !self.admits(file_idx, scope, &ExcludeSet::None, filter) {
                continue;
            }
            let start = record.vec_start * WIDTH;
            let end = (record.vec_start + record.vec_count) * WIDTH;
            let mut best_logit = f32::NEG_INFINITY;
            let mut best_seg = 0_usize;
            for (seg_idx, chunk) in self.vectors[start..end]
                .as_chunks::<WIDTH>()
                .0
                .iter()
                .enumerate()
            {
                let logit = dot_f16_f32(chunk, weights, &mut scratch) + bias;
                if logit > best_logit {
                    best_logit = logit;
                    best_seg = seg_idx;
                }
            }
            let prob = super::concepts::sigmoid(best_logit);
            if !prob.is_finite() || prob < min_prob {
                continue;
            }
            insert_top(&mut top, limit, (prob, file_idx, best_seg));
        }

        top.into_iter()
            .map(|(prob, file_idx, best_seg)| {
                let record = &self.files[file_idx];
                let mut hit = record.hit.clone();
                hit.provenance = MatchProvenance {
                    semantic: true,
                    score_pct: Some((prob * 100.0).round().clamp(0.0, 100.0) as u8),
                    ..MatchProvenance::default()
                };
                hit.span = record.spans.get(best_seg).copied();
                (prob, hit)
            })
            .collect()
    }

    pub(crate) fn file_segments(&self, path: &Path) -> Option<SlabFileSegments> {
        let &file_idx = self.positions.get(path)?;
        let record = self.files.get(file_idx)?;
        if record.vec_count == 0 {
            return None;
        }
        let start = record.vec_start * WIDTH;
        let end = (record.vec_start + record.vec_count) * WIDTH;
        Some(SlabFileSegments {
            size: record.hit.size,
            modified: record.hit.modified,
            vectors: self.vectors[start..end].to_vec(),
            spans: record.spans.clone(),
        })
    }

    #[must_use]
    pub(crate) fn approx_bytes(&self) -> usize {
        self.vectors.len() * size_of::<f16>()
            + self.centroids.len() * size_of::<f16>()
            + self.codes.len() * size_of::<BinaryCode>()
            + self.vec_owner.len() * size_of::<u32>()
            + self.files.len() * 160
    }

    #[cfg(test)]
    pub(super) fn contains_path(&self, path: &Path) -> bool {
        self.positions.contains_key(path)
    }

    #[cfg(test)]
    pub(super) fn live_vector_count(&self) -> usize {
        self.live_vectors
    }

    #[cfg(test)]
    pub(super) fn allocated_vector_slots(&self) -> usize {
        self.codes.len()
    }
}

enum ExcludeSet {
    None,
    One(usize),
    Many(HashSet<usize>),
}

impl ExcludeSet {
    #[inline]
    fn contains(&self, idx: usize) -> bool {
        match self {
            Self::None => false,
            Self::One(only) => *only == idx,
            Self::Many(set) => set.contains(&idx),
        }
    }
}

fn insert_top(top: &mut Vec<(f32, usize, usize)>, limit: usize, item: (f32, usize, usize)) {
    let pos = top.partition_point(|(other, _, _)| *other >= item.0);
    if pos < limit {
        top.insert(pos, item);
        top.truncate(limit);
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    pub(in crate::search) fn synthetic_unit_vec(mut seed: u64) -> Vec<f32> {
        let mut out = Vec::with_capacity(WIDTH);
        let mut norm_sq = 0.0_f32;
        for _ in 0..WIDTH {
            seed = seed
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            #[expect(
                clippy::cast_precision_loss,
                reason = "deterministic test PRNG maps u32 to -1.0..=1.0"
            )]
            let v = (((seed >> 32) as u32) as f32 / (u32::MAX as f32)) * 2.0 - 1.0;
            norm_sq += v * v;
            out.push(v);
        }
        let inv = norm_sq.sqrt().recip();
        for v in &mut out {
            *v *= inv;
        }
        out
    }

    pub(in crate::search) fn blend_unit(a: &[f32], b: &[f32], weight_a: f32) -> Vec<f32> {
        let weight_b = 1.0 - weight_a;
        let mut out: Vec<f32> = a
            .iter()
            .zip(b)
            .map(|(&x, &y)| x * weight_a + y * weight_b)
            .collect();
        normalize_in_place(&mut out);
        out
    }

    fn f32s_to_f16s(vals: &[f32]) -> Vec<f16> {
        let mut out = vec![f16::ZERO; vals.len()];
        out.convert_from_f32_slice(vals);
        out
    }

    fn entry(path: &str, kind: MediaKind, vecs: Vec<f16>, spans: Vec<SegmentSpan>) -> Entry {
        Entry {
            hit: Hit {
                path: PathBuf::from(path),
                kind,
                size: 1024,
                modified: 1,
                provenance: MatchProvenance::default(),
                snippet: None,
                span: None,
            },
            vectors: vecs,
            spans,
        }
    }

    #[test]
    fn binary_code_matches_f32_and_f16_including_negative_zero() {
        let mut f32_vec = synthetic_unit_vec(7);
        f32_vec[0] = -0.0;
        f32_vec[1] = 0.0;
        f32_vec[2] = -0.25;
        f32_vec[3] = 0.25;
        let f16_vec = f32s_to_f16s(&f32_vec);
        assert_eq!(
            BinaryCode::from_f32(&f32_vec),
            BinaryCode::from_f16(&f16_vec)
        );
        assert_eq!(
            BinaryCode::from_f32(&f32_vec).hamming_distance(BinaryCode::from_f16(&f16_vec)),
            0
        );
    }

    #[test]
    fn the_dot_product_is_a_plain_sums_and_half_precision_keeps_it_within_a_thousandth() {
        let mut scratch = [0.0; WIDTH];
        for seed in 1..=64 {
            let a = synthetic_unit_vec(seed);
            let b = blend_unit(&a, &synthetic_unit_vec(seed + 1_000), 0.6);
            let plain: f32 = a.iter().zip(&b).map(|(x, y)| x * y).sum();
            let (a, b) = (a.as_array().unwrap(), b.as_array().unwrap());
            assert!((dot(a, b) - plain).abs() < 1e-5);
            let half = f32s_to_f16s(a);
            let from_half = dot_f16_f32(half.as_array().unwrap(), b, &mut scratch);
            assert!((from_half - plain).abs() < 1e-3);
        }
    }

    #[test]
    fn binary_funnel_achieves_high_recall_parity_against_exact_scan() {
        let query = synthetic_unit_vec(999_999);
        let total_files = 3_000_usize;
        let mut entries = Vec::with_capacity(total_files);

        // Plant 40 strong semantic matches blended with `query`, plus 2,960
        // random background unit vectors across all four modalities.
        for i in 0..total_files {
            let kind = match i % 4 {
                0 => MediaKind::Text,
                1 => MediaKind::Image,
                2 => MediaKind::Audio,
                _ => MediaKind::Video,
            };
            let base = synthetic_unit_vec(i as u64 + 1);
            let vec_f32 = if i < 40 {
                #[expect(clippy::cast_precision_loss, reason = "small test loop index")]
                let w = 0.85 - (i as f32) * 0.01;
                blend_unit(&query, &base, w)
            } else {
                base
            };
            entries.push(entry(
                &format!("/lib/file_{i:04}.dat"),
                kind,
                f32s_to_f16s(&vec_f32),
                Vec::new(),
            ));
        }

        let slab = VectorSlab::from_entries(entries);
        assert!(slab.live_vector_count() >= BINARY_FUNNEL_THRESHOLD);

        let exact = slab.rank_queries_with_threshold(
            &[query.as_slice().try_into().unwrap()],
            None,
            &ExcludeSet::None,
            KindFilter::All.into(),
            0.15,
            20,
            usize::MAX,
        );
        let funnel = slab.rank_semantic(&query, KindFilter::All.into(), 0.15, 20);

        assert_eq!(exact.len(), 20);
        assert_eq!(funnel.len(), 20);

        let exact_paths: HashSet<&PathBuf> = exact.iter().map(|(_, h)| &h.path).collect();
        let overlap = funnel
            .iter()
            .filter(|h| exact_paths.contains(&h.path))
            .count();
        assert_eq!(
            overlap, 20,
            "funnel top-20 should recover all 20 planted matches on 3,000 vectors"
        );
        assert_eq!(funnel[0].path, exact[0].1.path);
    }

    #[test]
    fn a_date_filter_reaches_past_the_shortlist_to_the_one_recent_file() {
        use super::super::results::{ModifiedFilter, SearchOptions, unix_now_ns};

        let query = synthetic_unit_vec(999_999);
        let same = f32s_to_f16s(&query);
        let mut entries: Vec<Entry> = (0..=SHORTLIST_MAX)
            .map(|i| {
                entry(
                    &format!("/lib/old_{i}.png"),
                    MediaKind::Image,
                    same.clone(),
                    Vec::new(),
                )
            })
            .collect();
        let less_alike = blend_unit(&query, &synthetic_unit_vec(7), 0.6);
        let mut recent = entry(
            "/lib/recent.png",
            MediaKind::Image,
            f32s_to_f16s(&less_alike),
            Vec::new(),
        );
        recent.hit.modified = unix_now_ns();
        entries.push(recent);
        let slab = VectorSlab::from_entries(entries);
        let today = SearchOptions {
            modified: ModifiedFilter::Day,
            ..SearchOptions::default()
        };
        let filter = FileFilter::new(KindFilter::All, today);
        let hits = slab.rank_semantic(&query, filter, 0.15, SHORTLIST_MAX);
        let paths: Vec<_> = hits.iter().map(|hit| hit.path.as_path()).collect();
        assert_eq!(paths, [Path::new("/lib/recent.png")]);
    }

    #[test]
    fn incremental_upsert_remove_and_compaction_keep_slab_consistent() {
        let mut slab = VectorSlab::default();
        let anchor = synthetic_unit_vec(101);
        let other = synthetic_unit_vec(202);

        // Insert 1,200 files so removing >25% exercises automatic compaction.
        for i in 0..1_200_usize {
            let v = if i == 500 {
                anchor.clone()
            } else {
                synthetic_unit_vec(i as u64 + 1000)
            };
            slab.upsert(entry(
                &format!("/work/item_{i:04}.txt"),
                MediaKind::Text,
                f32s_to_f16s(&v),
                Vec::new(),
            ));
        }
        assert_eq!(slab.len(), 1_200);
        assert_eq!(slab.live_vector_count(), 1_200);

        // Replace item_0500 with a multi-segment audio entry (different vector count).
        let mut two_segs = f32s_to_f16s(&other);
        two_segs.extend(f32s_to_f16s(&anchor));
        let spans = vec![
            SegmentSpan {
                start_ms: 0,
                end_ms: 10_000,
            },
            SegmentSpan {
                start_ms: 10_000,
                end_ms: 20_000,
            },
        ];
        slab.upsert(entry(
            "/work/item_0500.txt",
            MediaKind::Audio,
            two_segs,
            spans,
        ));
        assert_eq!(slab.indexed_count(KindFilter::Audio), 1);
        assert_eq!(slab.indexed_count(KindFilter::Text), 1_199);

        // Remove 400 files to cross the 25% tombstone threshold and trigger compaction.
        let to_remove: Vec<PathBuf> = (0..400)
            .map(|i| PathBuf::from(format!("/work/item_{i:04}.txt")))
            .collect();
        assert!(slab.remove_paths(&to_remove));
        assert_eq!(slab.len(), 800);
        assert_eq!(slab.live_vector_count(), 801);
        assert_eq!(
            slab.allocated_vector_slots(),
            slab.live_vector_count(),
            "compaction should reclaim dead slots once dead ratio > 25%"
        );

        // Verify the replaced multi-segment entry still ranks #1 with segment span #2.
        let hits = slab.rank_semantic(&anchor, KindFilter::Audio.into(), 0.5, 5);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].path, PathBuf::from("/work/item_0500.txt"));
        assert_eq!(
            hits[0].span,
            Some(SegmentSpan {
                start_ms: 10_000,
                end_ms: 20_000,
            })
        );
    }

    #[test]
    fn seed_vectors_for_returns_centroid_for_long_multi_segment_files() {
        let mut slab = VectorSlab::default();
        let dir = synthetic_unit_vec(77);
        let mut vecs = Vec::with_capacity(16 * WIDTH);
        for _ in 0..16 {
            vecs.extend(f32s_to_f16s(&dir));
        }
        let path = PathBuf::from("/docs/long.md");
        slab.upsert(entry("/docs/long.md", MediaKind::Text, vecs, Vec::new()));

        let seed = slab.seed_vectors_for(&path).expect("seed vectors present");
        assert_eq!(
            seed.len(),
            WIDTH,
            "files with >12 segments should return their single precomputed unit centroid"
        );
        let sim: f32 = seed.iter().zip(&dir).map(|(a, b)| a * b).sum();
        assert!(
            sim > 0.995,
            "centroid cosine {sim} should match source direction"
        );
    }

    #[test]
    fn combine_rocchio_steers_toward_positives_and_away_from_negatives() {
        let mut axis_a = vec![0.0_f32; WIDTH];
        axis_a[0] = 1.0;
        let mut axis_b = vec![0.0_f32; WIDTH];
        axis_b[1] = 1.0;
        let ab = blend_unit(&axis_a, &axis_b, 0.5);

        let steered =
            combine_rocchio(&[ab], &[axis_b.clone()], None).expect("non-zero steered vector");
        let sim_a: f32 = steered.iter().zip(&axis_a).map(|(x, y)| x * y).sum();
        let sim_b: f32 = steered.iter().zip(&axis_b).map(|(x, y)| x * y).sum();
        assert!(
            sim_a > 0.9 && sim_a > sim_b + 0.8,
            "expected strong pull toward axis_a ({sim_a:.3}) over axis_b ({sim_b:.3})"
        );

        let text_steered = combine_rocchio(
            &[],
            &[axis_b.clone()],
            Some(&blend_unit(&axis_a, &axis_b, 0.5)),
        )
        .expect("text + negative vector");
        let t_a: f32 = text_steered.iter().zip(&axis_a).map(|(x, y)| x * y).sum();
        let t_b: f32 = text_steered.iter().zip(&axis_b).map(|(x, y)| x * y).sum();
        assert!(t_a > t_b + 0.8);
    }

    #[test]
    fn score_segments_to_heatmap_maps_media_timestamps_and_text_passages() {
        let mut q = vec![0.0_f32; WIDTH];
        q[0] = 1.0;

        let make_seg = |cos: f32| -> Vec<f16> {
            let mut v = vec![0.0_f32; WIDTH];
            v[0] = cos;
            v[1] = (1.0 - cos * cos).max(0.0).sqrt();
            let mut out = vec![f16::ZERO; WIDTH];
            out.convert_from_f32_slice(&v);
            out
        };

        assert!(
            score_segments_to_heatmap(
                Path::new("short.wav"),
                &make_seg(0.9),
                &[SegmentSpan {
                    start_ms: 0,
                    end_ms: 5_000,
                }],
                &q,
                None,
            )
            .is_none()
        );

        let mut media_vecs = Vec::new();
        media_vecs.extend(make_seg(0.20));
        media_vecs.extend(make_seg(0.95));
        media_vecs.extend(make_seg(0.55));
        let spans = vec![
            SegmentSpan {
                start_ms: 0,
                end_ms: 10_000,
            },
            SegmentSpan {
                start_ms: 10_000,
                end_ms: 20_000,
            },
            SegmentSpan {
                start_ms: 20_000,
                end_ms: 30_000,
            },
        ];
        let hm = score_segments_to_heatmap(Path::new("mix.wav"), &media_vecs, &spans, &q, None)
            .expect("multi-segment audio produces heatmap");
        assert_eq!(hm.peak_index, 1);
        assert_eq!(hm.spans.len(), 3);
        assert_eq!(hm.spans[1].start_ms, Some(10_000));
        assert!((hm.spans[1].intensity - 1.0).abs() < 1e-4);
        assert!(hm.spans[0].intensity < hm.spans[2].intensity);
        assert!(hm.spans[2].intensity < hm.spans[1].intensity);

        let text = "line one\nline two\nline three\nline four\n";
        let text_hm =
            score_segments_to_heatmap(Path::new("notes.txt"), &media_vecs, &[], &q, Some(text))
                .expect("multi-passage text produces heatmap");
        assert_eq!(text_hm.peak_index, 1);
        assert_eq!(text_hm.spans[0].byte_offset, Some(0));
        assert!(text_hm.spans[1].byte_offset.unwrap() > 0);
    }
}

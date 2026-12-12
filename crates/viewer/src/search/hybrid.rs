//! Three-signal hybrid search (filename/path, SQLite FTS5, semantic vectors)
//! combined via Reciprocal Rank Fusion (RRF) with multi-root scope support and
//! two-phase progressive delivery.

use std::cmp::Ordering;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
use std::sync::mpsc::Receiver;
use std::time::Instant;

use anyhow::{Result, ensure};
use explorer::{Kind, KindFilter, NodeId, Tree, compare_names, is_binary_extension};
use half::f16;
use half::slice::HalfFloatSliceExt as _;
use serde_json::json;

use super::actor;
use super::diagnostics::Journal;
use super::encoder;
use super::fts::{self, FtsHit};
use super::index;
use super::library::{Read, ReconcileDelta};
use super::pack::{self, ModelProfile};
use super::results::{Hit, LIMIT, MatchProvenance, MediaKind, Query};
use super::{Entry, Results};

/// Standard RRF damping constant.
pub(crate) const RRF_K: f32 = 60.0;

/// Calibrated minimum cosine similarity for normalized 256-dim `EmbeddingGemma` 2
/// vectors so unrelated low-similarity tail files are excluded cleanly while
/// preserving cross-modal visual recall.
pub(crate) const MIN_SEMANTIC_SCORE: f32 = 0.20;

/// Minimum cosine similarity for cross-modal "Find Similar" queries (`ENG-18`).
pub(crate) const MIN_SIMILAR_SCORE: f32 = 0.15;

const W_FILENAME: f32 = 1.2;
const W_FTS: f32 = 1.1;
const W_SEMANTIC: f32 = 1.0;
const W_SIMILAR: f32 = 1.35;
const EXACT_BASENAME_BONUS: f32 = 0.015;

/// Candidate depth fetched per signal before RRF fusion.
const SIGNAL_LIMIT: usize = LIMIT * 2;

/// Target folder scope for a hybrid search query.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) enum SearchScope {
    /// Every open root folder in the workspace.
    #[default]
    AllFolders,
    /// A single root folder or any subfolder inside an open root.
    Folder(PathBuf),
}

/// Resolves `scope` against open workspace `roots` into `(index_root, sub_scope)`
/// pairs suitable for querying per-root SQLite databases.
pub(crate) fn resolve_scopes(roots: &[PathBuf], scope: &SearchScope) -> Vec<(PathBuf, PathBuf)> {
    match scope {
        SearchScope::AllFolders => roots.iter().map(|r| (r.clone(), r.clone())).collect(),
        SearchScope::Folder(dir) => {
            if let Some(owner) = roots
                .iter()
                .filter(|root| dir.starts_with(root))
                .max_by_key(|root| root.components().count())
            {
                return vec![(owner.clone(), dir.clone())];
            }
            let children: Vec<_> = roots
                .iter()
                .filter(|root| root.starts_with(dir))
                .map(|r| (r.clone(), r.clone()))
                .collect();
            if !children.is_empty() {
                return children;
            }
            vec![(dir.clone(), dir.clone())]
        }
    }
}

/// One in-memory filename/path match from `explorer::Tree`.
#[derive(Clone, Debug)]
pub(crate) struct FilenameHit {
    pub hit: Hit,
    pub score: u32,
    pub exact_basename: bool,
}

/// Ranks files in `tree` by basename and ancestor-path lexical relevance.
///
/// Uses a single DFS stack pass over `explorer::Tree` so non-matching nodes
/// perform zero heap allocations, resolving 50k-file workspaces well under 20 ms.
fn rank_filenames(
    tree: &Tree,
    scope: &SearchScope,
    query: &Query,
    limit: usize,
    store: Option<&Path>,
    memory: &mut fts::MemoryFts,
    cancel: &AtomicBool,
) -> Vec<FilenameHit> {
    let trimmed = query.text.trim();
    if trimmed.is_empty() || limit == 0 {
        return Vec::new();
    }
    // Match Tree::lower_name's per-character lowercase mapping.
    let needle: String = trimmed.chars().flat_map(char::to_lowercase).collect();
    let tokens: Vec<&str> = needle
        .split(|c: char| c.is_whitespace() || c == '/' || c == '\\')
        .filter(|s| !s.is_empty())
        .take(64)
        .collect();
    if tokens.is_empty() {
        return Vec::new();
    }
    let all_mask: u64 = if tokens.len() >= 64 {
        u64::MAX
    } else {
        (1_u64 << tokens.len()) - 1
    };

    let excluded = store.and_then(|dir| explorer::canonical(dir).ok());
    let ranges = scope_ranges(tree, scope);
    let mut hits = Vec::new();
    let mut ancestor_stack: Vec<(usize, u64)> = Vec::with_capacity(32);

    for range in ranges {
        ancestor_stack.clear();
        for id in tree.ids().skip(range.start).take(range.len()) {
            if cancel.load(AtomicOrdering::Relaxed) {
                return Vec::new();
            }
            let raw_idx = id.index();
            if id == NodeId::ROOT {
                continue;
            }
            while ancestor_stack
                .last()
                .is_some_and(|&(end, _)| raw_idx >= end)
            {
                ancestor_stack.pop();
            }
            let parent_mask = ancestor_stack.last().map_or(0, |&(_, mask)| mask);
            let kind = tree.kind(id);
            if kind.is_folder() {
                let dir_mask = token_mask(tree.lower_name(id), &tokens);
                ancestor_stack.push((tree.subtree(id).end, parent_mask | dir_mask));
                continue;
            }
            if kind != Kind::File {
                continue;
            }
            let ext = tree.extension(id);
            let lower = tree.lower_name(id);
            let name_mask = token_mask(lower, &tokens);
            if (parent_mask | name_mask) != all_mask {
                continue;
            }
            let path = tree.abs_path(id);
            if excluded.as_ref().is_some_and(|dir| path.starts_with(dir)) {
                continue;
            }
            let media_kind = memory.classify(id, &path);
            if !media_kind.matches_filter(query.kind)
                || (query.kind == KindFilter::Text && is_binary_extension(ext))
            {
                continue;
            }
            let (rank_score, exact_basename) = score_filename(
                tree.name(id),
                lower,
                ext,
                &needle,
                &tokens,
                name_mask,
                all_mask,
            );
            hits.push(FilenameHit {
                hit: Hit {
                    path,
                    kind: media_kind,
                    size: tree.display_size(id).unwrap_or(0),
                    modified: 0,
                    provenance: MatchProvenance {
                        filename: true,
                        ..MatchProvenance::default()
                    },
                    snippet: None,
                    span: None,
                },
                score: rank_score,
                exact_basename,
            });
            // A folder match can include an entire library. Keep at most two
            // batches of candidates and only sort the final shortlist.
            if hits.len() == limit.saturating_mul(2) {
                trim_candidates(&mut hits, limit);
            }
        }
    }

    trim_candidates(&mut hits, limit);
    hits.sort_unstable_by(filename_order);
    fill_metadata(&mut hits, cancel);
    hits
}

fn filename_order(a: &FilenameHit, b: &FilenameHit) -> Ordering {
    b.score
        .cmp(&a.score)
        .then_with(|| compare_names(file_name(&a.hit.path), file_name(&b.hit.path)))
        .then_with(|| a.hit.path.cmp(&b.hit.path))
}

fn trim_candidates(hits: &mut Vec<FilenameHit>, limit: usize) {
    if hits.len() > limit {
        hits.select_nth_unstable_by(limit, filename_order);
        hits.truncate(limit);
    }
}

fn fill_metadata(hits: &mut [FilenameHit], cancel: &AtomicBool) {
    for item in hits {
        if cancel.load(AtomicOrdering::Relaxed) {
            return;
        }
        if let Ok(meta) = std::fs::symlink_metadata(&item.hit.path) {
            if item.hit.size == 0 {
                item.hit.size = meta.len();
            }
            item.hit.modified = fts::file_stamp(&meta);
        }
    }
}

fn scope_ranges(tree: &Tree, scope: &SearchScope) -> Vec<std::ops::Range<usize>> {
    match scope {
        SearchScope::AllFolders => std::iter::once(1..tree.ids().len()).collect(),
        SearchScope::Folder(dir) => {
            if let Some(node) = tree.find_abs(dir) {
                return std::iter::once(tree.subtree(node)).collect();
            }
            let mut ranges = Vec::new();
            for folder in tree.folders() {
                if tree.abs_path(folder).starts_with(dir) {
                    ranges.push(tree.subtree(folder));
                }
            }
            ranges
        }
    }
}

fn token_mask(lower: &str, tokens: &[&str]) -> u64 {
    let mut mask = 0;
    for (i, &tok) in tokens.iter().enumerate() {
        if lower.contains(tok) {
            mask |= 1_u64 << i;
        }
    }
    mask
}

fn score_filename(
    name: &str,
    lower: &str,
    ext: &str,
    needle: &str,
    tokens: &[&str],
    name_mask: u64,
    all_mask: u64,
) -> (u32, bool) {
    let exact = lower == needle
        || (!ext.is_empty()
            && lower
                .rsplit_once('.')
                .is_some_and(|(stem, _)| stem == needle));
    let mut score: u32 = if exact {
        1_000
    } else if lower.starts_with(needle) {
        650
    } else if lower.contains(needle) {
        450 + if matches_word_boundary(name, needle) {
            100
        } else {
            0
        }
    } else if name_mask == all_mask {
        let boundary_hits = tokens
            .iter()
            .filter(|tok| matches_word_boundary(name, tok))
            .count()
            .min(8);
        let boundary_bonus = u32::try_from(boundary_hits).unwrap_or(8) * 25;
        350 + boundary_bonus
    } else {
        150 + name_mask.count_ones() * 40
    };
    // Prefer shorter, tighter basenames on equal match tiers.
    let len_bonus = 64_u32.saturating_sub(u32::try_from(name.len()).unwrap_or(64));
    score += len_bonus;
    (score, exact)
}

fn matches_word_boundary(name: &str, lower_token: &str) -> bool {
    if !name.is_ascii() || !lower_token.is_ascii() || lower_token.is_empty() {
        return false;
    }
    let h = name.as_bytes();
    let n = lower_token.as_bytes();
    for (idx, window) in h.windows(n.len()).enumerate() {
        if window.eq_ignore_ascii_case(n) {
            if idx == 0 {
                return true;
            }
            let prev = h[idx - 1];
            let curr = h[idx];
            if !prev.is_ascii_alphanumeric()
                || (prev.is_ascii_lowercase() && curr.is_ascii_uppercase())
            {
                return true;
            }
        }
    }
    false
}

/// Ranks indexed `entries` by cosine similarity to `seed_vectors` (one or more
/// `WIDTH`-dim unit embeddings), excluding `exclude` (the seed file itself) and
/// honoring `kind` for both same-modal and cross-modal similarity pivots.
pub(crate) fn rank_similar(
    entries: &[Entry],
    seed_vectors: &[f32],
    exclude: &Path,
    kind: KindFilter,
    limit: usize,
) -> Vec<Hit> {
    let seed_count = seed_vectors.len() / encoder::WIDTH;
    if seed_count == 0 || limit == 0 {
        return Vec::new();
    }
    let centroid = (seed_count > 12).then(|| centroid_unit(seed_vectors));
    let mut top: Vec<(f32, usize, usize)> = Vec::with_capacity(limit.min(entries.len()));

    for (i, entry) in entries.iter().enumerate() {
        if entry.hit.path == exclude || !entry.hit.kind.matches_filter(kind) {
            continue;
        }
        let (score, best_vec) = if let Some(ref mean) = centroid {
            best_cosine(&entry.vectors, mean)
        } else {
            let mut best = (f32::NEG_INFINITY, 0usize);
            for seed_slice in seed_vectors.as_chunks::<{ encoder::WIDTH }>().0 {
                let cand = best_cosine(&entry.vectors, seed_slice);
                if cand.0 > best.0 {
                    best = cand;
                }
            }
            best
        };
        if score < MIN_SIMILAR_SCORE || !score.is_finite() {
            continue;
        }
        let pos = top.partition_point(|(other, _, _)| *other >= score);
        if pos < limit {
            top.insert(pos, (score, i, best_vec));
            top.truncate(limit);
        }
    }

    top.into_iter()
        .map(|(_, i, best_vec)| {
            let entry = &entries[i];
            let mut hit = entry.hit.clone();
            hit.provenance = MatchProvenance {
                semantic: true,
                ..MatchProvenance::default()
            };
            hit.span = entry.spans.get(best_vec).copied();
            hit
        })
        .collect()
}

fn centroid_unit(vectors: &[f32]) -> Vec<f32> {
    let mut sum = vec![0.0_f32; encoder::WIDTH];
    for chunk in vectors.as_chunks::<{ encoder::WIDTH }>().0 {
        for (acc, &val) in sum.iter_mut().zip(chunk) {
            *acc += val;
        }
    }
    let norm = sum.iter().map(|v| v * v).sum::<f32>().sqrt();
    if norm > f32::EPSILON {
        for val in &mut sum {
            *val /= norm;
        }
    }
    sum
}

/// Scores vector entries against `query_vec` and filters out candidates below
/// [`MIN_SEMANTIC_SCORE`], returning hits ordered by descending cosine score
/// with the matched segment [`super::SegmentSpan`] when present.
pub(crate) fn rank_semantic(
    entries: &[Entry],
    query_vec: &[f32],
    kind: KindFilter,
    limit: usize,
) -> Vec<Hit> {
    if query_vec.is_empty() || limit == 0 {
        return Vec::new();
    }
    let mut top: Vec<(f32, usize, usize)> = Vec::with_capacity(limit.min(entries.len()));
    for (i, entry) in entries.iter().enumerate() {
        if !entry.hit.kind.matches_filter(kind) {
            continue;
        }
        let (score, best_vec) = best_cosine(&entry.vectors, query_vec);
        if score < MIN_SEMANTIC_SCORE || !score.is_finite() {
            continue;
        }
        let pos = top.partition_point(|(other, _, _)| *other >= score);
        if pos < limit {
            top.insert(pos, (score, i, best_vec));
            top.truncate(limit);
        }
    }
    top.into_iter()
        .map(|(_, i, best_vec)| {
            let entry = &entries[i];
            let mut hit = entry.hit.clone();
            hit.provenance = MatchProvenance {
                semantic: true,
                ..MatchProvenance::default()
            };
            hit.span = entry.spans.get(best_vec).copied();
            hit
        })
        .collect()
}

pub(super) fn best_cosine(vectors: &[f16], query_vec: &[f32]) -> (f32, usize) {
    if query_vec.len() != encoder::WIDTH || vectors.is_empty() {
        return (f32::NEG_INFINITY, 0);
    }
    let mut scratch = [0.0_f32; encoder::WIDTH];
    let mut best = f32::NEG_INFINITY;
    let mut best_idx = 0usize;
    for (idx, chunk) in vectors
        .as_chunks::<{ encoder::WIDTH }>()
        .0
        .iter()
        .enumerate()
    {
        chunk.convert_to_f32_slice(&mut scratch);
        let mut acc = [0.0_f32; 8];
        for (a, b) in scratch
            .as_chunks::<8>()
            .0
            .iter()
            .zip(query_vec.as_chunks::<8>().0)
        {
            for i in 0..8 {
                acc[i] = a[i].mul_add(b[i], acc[i]);
            }
        }
        let dot = (acc[0] + acc[1]) + (acc[2] + acc[3]) + (acc[4] + acc[5]) + (acc[6] + acc[7]);
        if dot > best {
            best = dot;
            best_idx = idx;
        }
    }
    (best, best_idx)
}

#[cfg(test)]
pub(super) fn max_cosine(vectors: &[f16], query_vec: &[f32]) -> f32 {
    best_cosine(vectors, query_vec).0
}

struct RrfAcc {
    hit: Hit,
    score: f32,
}

fn add_rrf_signal(
    merged: &mut HashMap<PathBuf, RrfAcc>,
    hit: &Hit,
    contribution: f32,
    apply_provenance: fn(&mut MatchProvenance),
) {
    merged
        .entry(hit.path.clone())
        .and_modify(|acc| {
            acc.score += contribution;
            apply_provenance(&mut acc.hit.provenance);
            if acc.hit.snippet.is_none() && hit.snippet.is_some() {
                acc.hit.snippet.clone_from(&hit.snippet);
            }
            if acc.hit.span.is_none() && hit.span.is_some() {
                acc.hit.span = hit.span;
            }
            if acc.hit.size == 0 {
                acc.hit.size = hit.size;
            }
            if acc.hit.modified == 0 {
                acc.hit.modified = hit.modified;
            }
        })
        .or_insert_with(|| {
            let mut copy = hit.clone();
            apply_provenance(&mut copy.provenance);
            RrfAcc {
                hit: copy,
                score: contribution,
            }
        });
}

/// Fuses ranked filename, FTS5 lexical, and semantic lists using standard
/// Reciprocal Rank Fusion (`score = sum(w_i / (k + rank_i))`, `k = 60`).
pub(crate) fn fuse_rrf(
    filenames: &[FilenameHit],
    fts_hits: &[FtsHit],
    semantic: &[Hit],
    limit: usize,
) -> Vec<Hit> {
    fuse_rrf_with_similar(filenames, fts_hits, semantic, &[], limit)
}

/// Fuses ranked filename, FTS5 lexical, text-semantic, and example-similarity
/// lists using Reciprocal Rank Fusion (`ENG-18`).
pub(crate) fn fuse_rrf_with_similar(
    filenames: &[FilenameHit],
    fts_hits: &[FtsHit],
    semantic: &[Hit],
    similar: &[Hit],
    limit: usize,
) -> Vec<Hit> {
    if limit == 0 {
        return Vec::new();
    }
    let mut merged: HashMap<PathBuf, RrfAcc> = HashMap::new();

    for (idx, item) in filenames.iter().enumerate() {
        #[expect(
            clippy::cast_precision_loss,
            reason = "ranked candidate indices are bounded by SIGNAL_LIMIT (200)"
        )]
        let rank = (idx + 1) as f32;
        let boost = if item.exact_basename {
            EXACT_BASENAME_BONUS
        } else {
            0.0
        };
        add_rrf_signal(
            &mut merged,
            &item.hit,
            W_FILENAME / (RRF_K + rank) + boost,
            |p| p.filename = true,
        );
    }

    for (idx, item) in fts_hits.iter().enumerate() {
        #[expect(
            clippy::cast_precision_loss,
            reason = "ranked candidate indices are bounded by SIGNAL_LIMIT (200)"
        )]
        let rank = (idx + 1) as f32;
        add_rrf_signal(&mut merged, &item.hit, W_FTS / (RRF_K + rank), |p| {
            p.lexical = true;
        });
    }

    for (idx, item) in semantic.iter().enumerate() {
        #[expect(
            clippy::cast_precision_loss,
            reason = "ranked candidate indices are bounded by SIGNAL_LIMIT (200)"
        )]
        let rank = (idx + 1) as f32;
        add_rrf_signal(&mut merged, item, W_SEMANTIC / (RRF_K + rank), |p| {
            p.semantic = true;
        });
    }

    for (idx, item) in similar.iter().enumerate() {
        #[expect(
            clippy::cast_precision_loss,
            reason = "ranked candidate indices are bounded by SIGNAL_LIMIT (200)"
        )]
        let rank = (idx + 1) as f32;
        add_rrf_signal(&mut merged, item, W_SIMILAR / (RRF_K + rank), |p| {
            p.semantic = true;
        });
    }

    let mut ranked: Vec<RrfAcc> = merged.into_values().collect();
    ranked.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(Ordering::Equal)
            .then_with(|| compare_names(file_name(&a.hit.path), file_name(&b.hit.path)))
            .then_with(|| a.hit.path.cmp(&b.hit.path))
    });
    ranked.truncate(limit);
    ranked.into_iter().map(|acc| acc.hit).collect()
}

/// Runs FTS5 across every `(root, sub_scope)` pair in scope and merges hits by
/// BM25 score across roots. Uses the on-disk SQLite FTS5 index where populated
/// and falls back to `memory_fts` (populated lazily in RAM with zero disk writes)
/// so full-text content search works immediately even without the semantic model.
#[expect(
    clippy::too_many_arguments,
    reason = "multi-root FTS5 query threads store, active profile, resolved scopes, tree, query, limit, cache, and cancellation"
)]
pub(crate) fn query_fts_with_memory(
    store: Option<&Path>,
    profile: ModelProfile,
    scopes: &[(PathBuf, PathBuf)],
    tree: Option<&Tree>,
    query: &Query,
    limit: usize,
    mut memory_fts: Option<&mut fts::MemoryFts>,
    cancel: &AtomicBool,
) -> Result<Vec<FtsHit>> {
    if query.kind == KindFilter::Images || query.text.trim().is_empty() || limit == 0 {
        return Ok(Vec::new());
    }
    let mut combined = Vec::new();
    for (root, sub_scope) in scopes {
        if cancel.load(AtomicOrdering::Relaxed) {
            break;
        }
        let mut hits = if let (Some(tree), Some(mem)) = (tree, memory_fts.as_deref_mut()) {
            mem.sync_scope(store, profile, tree, root, sub_scope, cancel)?;
            if cancel.load(AtomicOrdering::Relaxed) {
                break;
            }
            mem.query_scope(
                store,
                profile,
                root,
                sub_scope,
                &query.text,
                query.kind,
                limit,
            )?
        } else if let Some(store) = store {
            fts::query_root(
                store,
                profile,
                root,
                sub_scope,
                &query.text,
                query.kind,
                limit,
            )?
        } else {
            Vec::new()
        };
        combined.append(&mut hits);
    }
    combined.sort_by(|a, b| {
        a.bm25
            .partial_cmp(&b.bm25)
            .unwrap_or(Ordering::Equal)
            .then_with(|| compare_names(file_name(&a.hit.path), file_name(&b.hit.path)))
            .then_with(|| a.hit.path.cmp(&b.hit.path))
    });
    combined.truncate(limit);
    Ok(combined)
}

/// Executes Phase 1 lexical search (in-memory filename/path + multi-root FTS5)
/// fused via RRF. Works immediately even when no semantic model is downloaded.
#[cfg(test)]
pub(crate) fn phase1_lexical(
    store: Option<&Path>,
    profile: ModelProfile,
    roots: &[PathBuf],
    scope: &SearchScope,
    tree: Option<&Tree>,
    query: &Query,
) -> Result<(Vec<FilenameHit>, Vec<FtsHit>, Vec<Hit>)> {
    let mut memory = fts::MemoryFts::new();
    let cancel = AtomicBool::new(false);
    phase1_lexical_live(
        store,
        profile,
        roots,
        scope,
        tree,
        query,
        &mut memory,
        &cancel,
    )
}

/// Executes Phase 1 lexical search using a reusable in-memory FTS5 cache for
/// roots without an on-disk SQLite FTS5 table yet.
#[expect(
    clippy::too_many_arguments,
    reason = "Phase 1 lexical execution threads store, active model profile, scope, tree, query, and FTS cache"
)]
pub(crate) fn phase1_lexical_live(
    store: Option<&Path>,
    profile: ModelProfile,
    roots: &[PathBuf],
    scope: &SearchScope,
    tree: Option<&Tree>,
    query: &Query,
    memory_fts: &mut fts::MemoryFts,
    cancel: &AtomicBool,
) -> Result<(Vec<FilenameHit>, Vec<FtsHit>, Vec<Hit>)> {
    let scopes = resolve_scopes(roots, scope);
    let filenames = tree.map_or_default(|t| {
        rank_filenames(t, scope, query, SIGNAL_LIMIT, store, memory_fts, cancel)
    });
    let fts_hits = query_fts_with_memory(
        store,
        profile,
        &scopes,
        tree,
        query,
        SIGNAL_LIMIT,
        Some(memory_fts),
        cancel,
    )?;
    let fused = fuse_rrf(&filenames, &fts_hits, &[], LIMIT);
    Ok((filenames, fts_hits, fused))
}

/// Executes a zero-re-encode "Find Similar" query directly against cached SQLite
/// vectors (plus optional lexical refinement) without invoking any ML model.
#[expect(
    clippy::too_many_arguments,
    reason = "offline similarity search threads store, profile, roots, scope, tree, query, FTS cache, and cancellation"
)]
pub(crate) fn find_similar_cached(
    store: Option<&Path>,
    profile: ModelProfile,
    roots: &[PathBuf],
    scope: &SearchScope,
    tree: Option<&Tree>,
    query: &Query,
    memory_fts: &mut fts::MemoryFts,
    cancel: &AtomicBool,
) -> Result<Results> {
    let Some(seed_path) = query.seed.as_deref() else {
        let (_, _, hits) = phase1_lexical_live(
            store, profile, roots, scope, tree, query, memory_fts, cancel,
        )?;
        return Ok(Results {
            query: query.clone(),
            hits,
            complete: true,
            semantic_pending: false,
            ..Results::default()
        });
    };
    let scopes = resolve_scopes(roots, scope);
    let mut filenames = tree.map_or_default(|t| {
        rank_filenames(t, scope, query, SIGNAL_LIMIT, store, memory_fts, cancel)
    });
    filenames.retain(|item| item.hit.path != seed_path);
    let mut fts_hits = query_fts_with_memory(
        store,
        profile,
        &scopes,
        tree,
        query,
        SIGNAL_LIMIT,
        Some(memory_fts),
        cancel,
    )?;
    fts_hits.retain(|item| item.hit.path != seed_path);

    let (similar, indexed) = if let Some(store) = store {
        let vec_store = MultiRootVectors::load(store, profile, scopes)?;
        let indexed = vec_store.indexed_count(query.kind);
        let seed_vecs = vec_store.vectors_for(seed_path).or_else(|| {
            roots.iter().find_map(|root| {
                index::read_file_vectors(store, profile, root, seed_path)
                    .ok()
                    .flatten()
            })
        });
        let hits = seed_vecs.map_or_else(Vec::new, |vecs| {
            rank_similar(
                &vec_store.entries,
                &vecs,
                seed_path,
                query.kind,
                SIGNAL_LIMIT,
            )
        });
        (hits, indexed)
    } else {
        (Vec::new(), 0)
    };
    let fused = fuse_rrf_with_similar(&filenames, &fts_hits, &[], &similar, LIMIT);
    Ok(Results {
        query: query.clone(),
        hits: fused,
        indexed,
        total: indexed,
        complete: true,
        semantic_pending: false,
        ..Results::default()
    })
}

/// Multi-root vector cache backing Phase 2 semantic scoring.
struct MultiRootVectors {
    scopes: Vec<(PathBuf, PathBuf)>,
    entries: Vec<Entry>,
    positions: HashMap<PathBuf, usize>,
    counts: [usize; 4],
}

impl MultiRootVectors {
    fn load(store: &Path, profile: ModelProfile, scopes: Vec<(PathBuf, PathBuf)>) -> Result<Self> {
        let mut entries = Vec::new();
        let mut positions = HashMap::new();
        let mut counts = [0usize; 4];
        for (root, sub_scope) in &scopes {
            for entry in index::library_entries(store, profile, root, sub_scope)? {
                if positions.contains_key(&entry.hit.path) {
                    continue;
                }
                counts[entry.hit.kind.as_index()] += 1;
                let idx = entries.len();
                positions.insert(entry.hit.path.clone(), idx);
                entries.push(entry);
            }
        }
        Ok(Self {
            scopes,
            entries,
            positions,
            counts,
        })
    }

    fn in_scope(&self, path: &Path) -> bool {
        self.scopes
            .iter()
            .any(|(_, sub_scope)| path.starts_with(sub_scope))
    }

    fn include(&mut self, delta: Vec<Entry>) {
        for entry in delta {
            if !self.in_scope(&entry.hit.path) {
                continue;
            }
            if let Some(&i) = self.positions.get(&entry.hit.path) {
                self.counts[self.entries[i].hit.kind.as_index()] -= 1;
                self.counts[entry.hit.kind.as_index()] += 1;
                self.entries[i] = entry;
            } else {
                self.counts[entry.hit.kind.as_index()] += 1;
                let i = self.entries.len();
                self.positions.insert(entry.hit.path.clone(), i);
                self.entries.push(entry);
            }
        }
    }

    fn remove_paths(&mut self, removed: &[PathBuf]) -> bool {
        let mut any = false;
        for path in removed {
            if let Some(idx) = self.positions.remove(path) {
                let entry = self.entries.swap_remove(idx);
                self.counts[entry.hit.kind.as_index()] -= 1;
                if let Some(swapped) = self.entries.get(idx) {
                    self.positions.insert(swapped.hit.path.clone(), idx);
                }
                any = true;
            }
        }
        any
    }

    fn vectors_for(&self, path: &Path) -> Option<Vec<f32>> {
        let &idx = self.positions.get(path)?;
        let raw = &self.entries.get(idx)?.vectors;
        if raw.is_empty() {
            return None;
        }
        let mut out = vec![0.0_f32; raw.len()];
        raw.convert_to_f32_slice(&mut out);
        Some(out)
    }

    fn indexed_count(&self, kind: KindFilter) -> usize {
        match kind {
            KindFilter::All => self.entries.len(),
            KindFilter::Images => self.counts[MediaKind::Image.as_index()],
            KindFilter::Audio => self.counts[MediaKind::Audio.as_index()],
            KindFilter::Video => self.counts[MediaKind::Video.as_index()],
            KindFilter::Text => self.counts[MediaKind::Text.as_index()],
        }
    }
}

/// Parameters for a two-phase progressive multi-root hybrid search session.
pub(crate) struct HybridRequest {
    pub store: Option<PathBuf>,
    pub profile: ModelProfile,
    pub roots: Vec<PathBuf>,
    pub scope: SearchScope,
    pub tree: Option<Arc<Tree>>,
    pub query: Query,
}

struct HybridSession {
    store: Option<PathBuf>,
    profile: ModelProfile,
    roots: Vec<PathBuf>,
    scope: SearchScope,
    scopes: Vec<(PathBuf, PathBuf)>,
    tree: Option<Arc<Tree>>,
    model_ready: bool,
    vectors: Option<MultiRootVectors>,
    memory_fts: fts::MemoryFts,
    last_query_text: Option<String>,
    last_query_vec: Vec<f32>,
    last_seed_path: Option<PathBuf>,
    last_seed_vecs: Vec<f32>,
    lease: Option<std::fs::File>,
}

impl HybridSession {
    fn new(request: &HybridRequest) -> Self {
        let scopes = resolve_scopes(&request.roots, &request.scope);
        let model_ready = request
            .store
            .as_deref()
            .is_some_and(|dir| pack::installed_for(dir, request.profile));
        Self {
            store: request.store.clone(),
            profile: request.profile,
            roots: request.roots.clone(),
            scope: request.scope.clone(),
            scopes,
            tree: request.tree.clone(),
            model_ready,
            vectors: None,
            memory_fts: fts::MemoryFts::new(),
            last_query_text: None,
            last_query_vec: Vec::new(),
            last_seed_path: None,
            last_seed_vecs: Vec::new(),
            lease: None,
        }
    }

    fn ensure_vectors_loaded(&mut self) -> Result<()> {
        if self.vectors.is_none()
            && let Some(store) = self.store.as_deref()
        {
            self.vectors = Some(MultiRootVectors::load(
                store,
                self.profile,
                self.scopes.clone(),
            )?);
        }
        Ok(())
    }

    fn resolve_seed_vectors(
        &mut self,
        seed_path: &Path,
        cancel: &Arc<AtomicBool>,
    ) -> Result<Option<Vec<f32>>> {
        if self.last_seed_path.as_deref() == Some(seed_path) && !self.last_seed_vecs.is_empty() {
            return Ok(Some(self.last_seed_vecs.clone()));
        }
        self.ensure_vectors_loaded()?;
        // 1. Instant RAM vector cache hit (<0.1 ms, zero SQLite/model work).
        if let Some(vecs) = self.vectors.as_ref().and_then(|v| v.vectors_for(seed_path)) {
            self.last_seed_path = Some(seed_path.to_owned());
            self.last_seed_vecs.clone_from(&vecs);
            return Ok(Some(vecs));
        }
        // 2. Direct per-root SQLite lookup (covers seed outside narrowed scope).
        if let Some(store) = self.store.as_deref() {
            for root in &self.roots {
                if let Some(vecs) = index::read_file_vectors(store, self.profile, root, seed_path)?
                {
                    self.last_seed_path = Some(seed_path.to_owned());
                    self.last_seed_vecs.clone_from(&vecs);
                    return Ok(Some(vecs));
                }
            }
        }
        // 3. On-demand single-file encoding fallback when the model is installed.
        if self.model_ready
            && let Some(store) = self.store.clone()
        {
            if self.lease.is_none() {
                self.lease = Some(pack::lease(&store)?);
            }
            let actor = actor::for_store(&store, self.profile);
            let audio_enabled = self.profile.supports_audio() && pack::audio_installed(&store);
            let vecs = encoder::encode_seed_vectors(&actor, seed_path, audio_enabled, cancel)?;
            self.last_seed_path = Some(seed_path.to_owned());
            self.last_seed_vecs.clone_from(&vecs);
            return Ok(Some(vecs));
        }
        Ok(None)
    }

    fn run_similar_query(
        &mut self,
        query: &Query,
        seed_path: &Path,
        cancel: &Arc<AtomicBool>,
        log: Option<&Journal>,
        publish: &mut impl FnMut(Results),
    ) -> Result<()> {
        let started = Instant::now();
        let (mut filenames, mut fts_hits, _) = phase1_lexical_live(
            self.store.as_deref(),
            self.profile,
            &self.roots,
            &self.scope,
            self.tree.as_deref(),
            query,
            &mut self.memory_fts,
            cancel,
        )?;
        filenames.retain(|item| item.hit.path != seed_path);
        fts_hits.retain(|item| item.hit.path != seed_path);

        self.ensure_vectors_loaded()?;
        let seed_vecs = self.resolve_seed_vectors(seed_path, cancel)?;
        let vec_store = self.vectors.as_ref();
        let indexed = vec_store.map_or(0, |v| v.indexed_count(query.kind));
        let similar_hits = match (vec_store, seed_vecs.as_deref()) {
            (Some(store), Some(vecs)) if !store.entries.is_empty() => {
                rank_similar(&store.entries, vecs, seed_path, query.kind, SIGNAL_LIMIT)
            }
            _ => Vec::new(),
        };

        let mut text_semantic = Vec::new();
        if self.model_ready
            && !query.text.trim().is_empty()
            && let (Some(store), Some(vec_store)) = (self.store.clone(), self.vectors.as_ref())
            && !vec_store.entries.is_empty()
        {
            if self.lease.is_none() {
                self.lease = Some(pack::lease(&store)?);
            }
            if self.last_query_text.as_deref() != Some(query.text.as_str()) {
                let shared = actor::for_store(&store, self.profile);
                self.last_query_vec = shared.encode_query(&query.text)?;
                self.last_query_text = Some(query.text.clone());
            }
            text_semantic = rank_semantic(
                &vec_store.entries,
                &self.last_query_vec,
                query.kind,
                SIGNAL_LIMIT,
            );
            text_semantic.retain(|hit| hit.path != seed_path);
        }

        let fused =
            fuse_rrf_with_similar(&filenames, &fts_hits, &text_semantic, &similar_hits, LIMIT);
        publish(Results {
            query: query.clone(),
            hits: fused,
            indexed,
            total: indexed,
            complete: true,
            semantic_pending: false,
            ..Results::default()
        });
        if let Some(log) = log {
            log.event(
                "hybrid_similar",
                json!({
                    "similar": similar_hits.len(),
                    "text_semantic": text_semantic.len(),
                    "ms": started.elapsed().as_millis(),
                }),
            )?;
        }
        Ok(())
    }

    fn run_query(
        &mut self,
        query: &Query,
        cancel: &Arc<AtomicBool>,
        log: Option<&Journal>,
        publish: &mut impl FnMut(Results),
    ) -> Result<()> {
        ensure!(!cancel.load(AtomicOrdering::Relaxed), "Paused");
        if let Some(seed_path) = query.seed.clone() {
            return self.run_similar_query(query, &seed_path, cancel, log, publish);
        }
        let phase1_start = Instant::now();
        let (filenames, fts_hits, lexical_fused) = phase1_lexical_live(
            self.store.as_deref(),
            self.profile,
            &self.roots,
            &self.scope,
            self.tree.as_deref(),
            query,
            &mut self.memory_fts,
            cancel,
        )?;
        let indexed_now = self
            .vectors
            .as_ref()
            .map_or(0, |v| v.indexed_count(query.kind));
        let will_run_semantic = self.model_ready && !query.text.trim().is_empty();
        publish(Results {
            query: query.clone(),
            hits: lexical_fused,
            indexed: indexed_now,
            total: indexed_now,
            complete: !will_run_semantic,
            semantic_pending: will_run_semantic,
            ..Results::default()
        });
        if let Some(log) = log {
            log.event(
                "hybrid_phase1",
                json!({
                    "filenames": filenames.len(),
                    "fts": fts_hits.len(),
                    "ms": phase1_start.elapsed().as_millis(),
                }),
            )?;
        }
        if will_run_semantic {
            self.run_phase2(query, &filenames, &fts_hits, cancel, log, publish)?;
        }
        Ok(())
    }

    fn run_phase2(
        &mut self,
        query: &Query,
        filenames: &[FilenameHit],
        fts_hits: &[FtsHit],
        cancel: &AtomicBool,
        log: Option<&Journal>,
        publish: &mut impl FnMut(Results),
    ) -> Result<()> {
        let Some(store) = self.store.clone() else {
            return Ok(());
        };
        ensure!(!cancel.load(AtomicOrdering::Relaxed), "Paused");
        let phase2_start = Instant::now();
        if self.lease.is_none() {
            self.lease = Some(pack::lease(&store)?);
        }
        if self.vectors.is_none() {
            self.vectors = Some(MultiRootVectors::load(
                &store,
                self.profile,
                self.scopes.clone(),
            )?);
        }
        let vec_store = self.vectors.as_ref().expect("vector cache loaded");
        let semantic_hits = if vec_store.entries.is_empty() {
            Vec::new()
        } else {
            if self.last_query_text.as_deref() != Some(query.text.as_str()) {
                let shared = actor::for_store(&store, self.profile);
                self.last_query_vec = shared.encode_query(&query.text)?;
                self.last_query_text = Some(query.text.clone());
            }
            rank_semantic(
                &vec_store.entries,
                &self.last_query_vec,
                query.kind,
                SIGNAL_LIMIT,
            )
        };
        let fused = fuse_rrf(filenames, fts_hits, &semantic_hits, LIMIT);
        let indexed = vec_store.indexed_count(query.kind);
        publish(Results {
            query: query.clone(),
            hits: fused,
            indexed,
            total: indexed,
            complete: true,
            semantic_pending: false,
            ..Results::default()
        });
        if let Some(log) = log {
            log.event(
                "hybrid_phase2",
                json!({
                    "entries": vec_store.entries.len(),
                    "semantic": semantic_hits.len(),
                    "ms": phase2_start.elapsed().as_millis(),
                }),
            )?;
        }
        Ok(())
    }

    fn apply_commands(
        &mut self,
        first: Read,
        commands: &Receiver<Read>,
        current_query: &mut Query,
    ) -> Result<bool> {
        let mut next_query = None;
        let mut reload = false;
        let mut changed = false;
        for command in std::iter::once(first).chain(commands.try_iter()) {
            match command {
                Read::Query(q) => next_query = Some(q),
                Read::Committed(delta) => {
                    if let Some(seed) = self.last_seed_path.as_deref()
                        && delta.iter().any(|entry| entry.hit.path == seed)
                    {
                        self.last_seed_path = None;
                        self.last_seed_vecs.clear();
                    }
                    if let Some(vec_store) = self.vectors.as_mut() {
                        vec_store.include(delta);
                    }
                    self.memory_fts.clear();
                    changed = true;
                }
                Read::Reconciled(ReconcileDelta::Pruned(paths)) => {
                    if let Some(seed) = self.last_seed_path.as_deref()
                        && paths.iter().any(|p| p == seed)
                    {
                        self.last_seed_path = None;
                        self.last_seed_vecs.clear();
                    }
                    self.memory_fts.clear();
                    if let Some(vec_store) = self.vectors.as_mut() {
                        if vec_store.remove_paths(&paths) {
                            changed = true;
                        }
                    } else {
                        changed = true;
                    }
                }
                Read::Reconciled(ReconcileDelta::ReloadAll) => {
                    self.last_seed_path = None;
                    self.last_seed_vecs.clear();
                    self.memory_fts.clear();
                    reload = true;
                    changed = true;
                }
            }
        }
        if reload && let Some(store) = self.store.as_deref() {
            self.vectors = Some(MultiRootVectors::load(
                store,
                self.profile,
                self.scopes.clone(),
            )?);
        }
        if let Some(next) = next_query {
            // The UI suppresses duplicate requests. It can still send A, B, A
            // before we drain the queue, so the final A needs a completion.
            *current_query = next;
            return Ok(true);
        }
        Ok(changed)
    }
}

/// Runs a persistent two-phase hybrid search worker:
///
/// 1. Phase 1 immediately computes filename/path + SQLite FTS5 results fused
///    with RRF and publishes them (no model required).
/// 2. Phase 2 (when the semantic model is installed) encodes the query, scores
///    indexed vectors across every root in scope above [`MIN_SEMANTIC_SCORE`],
///    and publishes the full 3-signal RRF fusion.
pub(crate) fn run_hybrid(
    request: HybridRequest,
    cancel: &Arc<AtomicBool>,
    commands: &Receiver<Read>,
    mut publish: impl FnMut(Results),
) -> Result<()> {
    let mut session = HybridSession::new(&request);
    let mut current_query = request.query;
    let mut run_body = |session: &mut HybridSession, log: Option<&Journal>| -> Result<()> {
        loop {
            session.run_query(&current_query, cancel, log, &mut publish)?;
            loop {
                let Ok(cmd) = commands.recv() else {
                    return Ok(());
                };
                if session.apply_commands(cmd, commands, &mut current_query)? {
                    break;
                }
            }
        }
    };

    if session.model_ready
        && let Some(store) = session.store.clone()
    {
        let folder = match &session.scope {
            SearchScope::AllFolders => session.roots.first().cloned(),
            SearchScope::Folder(dir) => Some(dir.clone()),
        };
        Journal::run(&store, "hybrid_search", folder.as_deref(), cancel, |log| {
            run_body(&mut session, Some(log))
        })
    } else {
        run_body(&mut session, None)
    }
}

fn file_name(path: &Path) -> &str {
    path.file_name()
        .and_then(|s| s.to_str())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::search::encoder::WIDTH;
    use crate::search::index::Index;

    fn unit_vec(axis: usize) -> Vec<f32> {
        let mut v = vec![0.0_f32; WIDTH];
        v[axis] = 1.0;
        v
    }

    fn blend_vec(a: usize, b: usize, weight_a: f32) -> Vec<f32> {
        let mut v = vec![0.0_f32; WIDTH];
        let weight_b = (1.0 - weight_a * weight_a).max(0.0).sqrt();
        v[a] = weight_a;
        v[b] = weight_b;
        v
    }

    fn unit_f16(axis: usize) -> Vec<f16> {
        index::f32_to_f16(&unit_vec(axis))
    }

    fn blend_f16(a: usize, b: usize, weight_a: f32) -> Vec<f16> {
        index::f32_to_f16(&blend_vec(a, b, weight_a))
    }

    fn make_hit(path: &str, image: bool) -> Hit {
        Hit {
            path: PathBuf::from(path),
            kind: if image {
                MediaKind::Image
            } else {
                MediaKind::from_path(Path::new(path))
            },
            size: 100,
            modified: 1,
            provenance: MatchProvenance::default(),
            snippet: None,
            span: None,
        }
    }

    #[test]
    fn rrf_consensus_and_exact_basename_outrank_single_signal_hits() {
        let exact = FilenameHit {
            hit: make_hit("/repo/Cargo.toml", false),
            score: 1054,
            exact_basename: true,
        };
        let consensus_file = FilenameHit {
            hit: make_hit("/repo/src/hybrid_search.rs", false),
            score: 650,
            exact_basename: false,
        };
        let fts = vec![
            FtsHit {
                hit: Hit {
                    provenance: MatchProvenance {
                        lexical: true,
                        ..MatchProvenance::default()
                    },
                    snippet: Some(super::super::results::Snippet {
                        text: "fn hybrid_search()".into(),
                        line: 12,
                        byte_offset: 80,
                        match_len: 13,
                    }),
                    ..make_hit("/repo/src/hybrid_search.rs", false)
                },
                bm25: -4.2,
            },
            FtsHit {
                hit: make_hit("/repo/docs/other.md", false),
                bm25: -1.1,
            },
        ];
        let semantic = vec![
            make_hit("/repo/assets/ocean.png", true),
            make_hit("/repo/src/hybrid_search.rs", false),
        ];

        // Multi-signal consensus (filename + FTS5 + semantic) beats every single-signal hit.
        let fused = fuse_rrf(&[consensus_file], &fts, &semantic, 10);
        assert_eq!(fused[0].path, PathBuf::from("/repo/src/hybrid_search.rs"));
        assert!(fused[0].provenance.filename);
        assert!(fused[0].provenance.lexical);
        assert!(fused[0].provenance.semantic);
        assert_eq!(fused[0].snippet.as_ref().unwrap().line, 12);

        // Exact basename beats a non-exact single-signal semantic hit.
        let exact_fused = fuse_rrf(&[exact], &[], &semantic[..1], 10);
        assert_eq!(exact_fused[0].path, PathBuf::from("/repo/Cargo.toml"));
    }

    #[test]
    fn semantic_cutoff_drops_noisy_low_similarity_tail_hits() {
        let query = unit_vec(0);
        let entries = vec![
            Entry {
                hit: make_hit("/repo/relevant.png", true),
                vectors: blend_f16(0, 1, 0.45),
                spans: Vec::new(),
            },
            Entry {
                hit: make_hit("/repo/borderline.png", true),
                vectors: blend_f16(0, 1, 0.22),
                spans: Vec::new(),
            },
            Entry {
                hit: make_hit("/repo/noise.png", true),
                vectors: blend_f16(0, 1, 0.12),
                spans: Vec::new(),
            },
            Entry {
                hit: make_hit("/repo/opposite.png", true),
                vectors: unit_f16(2),
                spans: Vec::new(),
            },
        ];

        let ranked = rank_semantic(&entries, &query, KindFilter::All, 10);
        let paths: Vec<_> = ranked.iter().map(|h| h.path.clone()).collect();
        assert_eq!(
            paths,
            [
                PathBuf::from("/repo/relevant.png"),
                PathBuf::from("/repo/borderline.png"),
            ]
        );
    }

    #[test]
    fn search_skips_its_store_even_when_opened_inside_it() {
        let tmp = tempfile::tempdir().unwrap();
        let root = explorer::canonical(tmp.path()).unwrap();
        let store = root.join("store");
        let logs = store.join("logs");
        let sibling = root.join("store-backup");
        std::fs::create_dir_all(&logs).unwrap();
        std::fs::create_dir(&sibling).unwrap();
        let wanted = sibling.join("needle.txt");
        std::fs::write(&wanted, "needle").unwrap();
        std::fs::write(logs.join("needle.jsonl"), "needle").unwrap();
        let query = Query {
            text: "needle".into(),
            ..Query::default()
        };
        for folder in [&root, &logs] {
            let tree =
                explorer::scan(folder, explorer::ScanOptions::default(), &false.into()).unwrap();
            let (names, bodies, hits) = phase1_lexical(
                Some(&store),
                ModelProfile::CompactQ8,
                std::slice::from_ref(folder),
                &SearchScope::AllFolders,
                Some(&tree),
                &query,
            )
            .unwrap();
            let expected = usize::from(folder == &root);
            assert_eq!(names.len(), expected);
            assert_eq!(bodies.len(), expected);
            assert_eq!(hits.len(), expected);
            if expected > 0 {
                assert_eq!(hits[0].path, wanted);
            }
        }
    }

    #[test]
    fn phase1_lexical_spans_multiple_roots_and_works_without_a_model() {
        let tmp = tempfile::tempdir().unwrap();
        let store = tmp.path().join("store");
        let root_a = tmp.path().join("alpha");
        let root_b = tmp.path().join("beta");
        std::fs::create_dir_all(root_a.join("src")).unwrap();
        std::fs::create_dir_all(root_b.join("notes")).unwrap();

        let file_a = root_a.join("src").join("rrf_engine.rs");
        let file_b = root_b.join("notes").join("design.md");
        std::fs::write(&file_a, "pub fn reciprocal_rank() {}\n").unwrap();
        std::fs::write(
            &file_b,
            "Reciprocal rank fusion blends lexical and vector hits.\n",
        )
        .unwrap();

        // Populate FTS5 in both roots without installing any neural model.
        let profile = ModelProfile::CompactQ8;
        let mut idx_a = Index::open(&store, profile, &root_a).unwrap();
        idx_a
            .upsert_text_for_test(
                file_a.strip_prefix(&root_a).unwrap().to_str().unwrap(),
                28,
                1,
                "pub fn reciprocal_rank() {}\n",
            )
            .unwrap();
        drop(idx_a);
        let mut idx_b = Index::open(&store, profile, &root_b).unwrap();
        idx_b
            .upsert_text_for_test(
                file_b.strip_prefix(&root_b).unwrap().to_str().unwrap(),
                58,
                1,
                "Reciprocal rank fusion blends lexical and vector hits.\n",
            )
            .unwrap();
        drop(idx_b);

        let tree_a =
            explorer::scan(&root_a, explorer::ScanOptions::default(), &false.into()).unwrap();
        let tree_b =
            explorer::scan(&root_b, explorer::ScanOptions::default(), &false.into()).unwrap();
        let mut explorer = explorer::Explorer::empty();
        explorer.add_folder(&tree_a, 0, None).unwrap();
        explorer.add_folder(&tree_b, 1, None).unwrap();
        let joined = Arc::clone(explorer.tree());
        let roots = vec![root_a.clone(), root_b.clone()];

        // AllFolders returns matches from both roots without a downloaded model.
        let query = Query {
            text: "reciprocal".into(),
            kind: KindFilter::All,
            seed: None,
        };
        let (_, _, all_hits) = phase1_lexical(
            Some(&store),
            profile,
            &roots,
            &SearchScope::AllFolders,
            Some(&joined),
            &query,
        )
        .unwrap();
        let all_paths: Vec<_> = all_hits.iter().map(|h| h.path.clone()).collect();
        assert!(all_paths.contains(&file_a));
        assert!(all_paths.contains(&file_b));

        // Single-root scope narrows strictly to root_b.
        let (_, _, b_hits) = phase1_lexical(
            Some(&store),
            profile,
            &roots,
            &SearchScope::Folder(root_b.clone()),
            Some(&joined),
            &query,
        )
        .unwrap();
        assert_eq!(b_hits.len(), 1);
        assert_eq!(b_hits[0].path, file_b);

        // Two-phase run_hybrid degrades gracefully with no model installed.
        let (tx, rx) = std::sync::mpsc::channel();
        drop(tx);
        let mut published = Vec::new();
        run_hybrid(
            HybridRequest {
                store: Some(store),
                profile,
                roots,
                scope: SearchScope::AllFolders,
                tree: Some(joined),
                query,
            },
            &Arc::new(AtomicBool::new(false)),
            &rx,
            |res| published.push(res),
        )
        .unwrap();
        assert_eq!(published.len(), 1);
        assert!(published[0].complete);
        assert!(!published[0].semantic_pending);
        assert_eq!(published[0].hits.len(), 2);
    }

    #[test]
    fn bounded_ranking_preserves_exact_mixed_case_stems_and_ties() {
        let paths: Vec<_> = (0..100)
            .map(|n| format!("folder{n}/KICK_{n}.wav"))
            .collect();
        let mut refs: Vec<_> = paths.iter().map(String::as_str).collect();
        refs.extend(["z/Kick.WAV", "x/kick.Wav", "Y/kick.wav", "Café.MP3"]);
        let tree = Tree::from_paths(&refs).unwrap();
        let rank = |text: &str, limit| {
            rank_filenames(
                &tree,
                &SearchScope::AllFolders,
                &Query {
                    text: text.into(),
                    ..Query::default()
                },
                limit,
                None,
                &mut fts::MemoryFts::new(),
                &false.into(),
            )
        };
        let all = rank("kick", refs.len());
        let best = rank("kick", 7);
        assert_eq!(best.len(), 7);
        for (actual, expected) in best.iter().zip(&all) {
            assert_eq!(actual.hit.path, expected.hit.path);
        }
        assert!(best.iter().take(3).all(|item| item.exact_basename));
        assert!(rank("CAFÉ", 1)[0].exact_basename);
    }

    #[test]
    fn phase1_filename_rank_stays_fast_on_fifty_thousand_files() {
        let mut paths = Vec::with_capacity(50_000);
        for dir in 0..250 {
            for file in 0..200 {
                paths.push(format!("pack_{dir:03}/asset_{file:03}.txt"));
            }
        }
        paths[25_000] = "pack_125/drums/kick_128bpm.wav".to_owned();
        let refs: Vec<&str> = paths.iter().map(String::as_str).collect();
        let tree = Tree::from_paths(&refs).unwrap();

        let query = Query {
            text: "drums kick 128bpm".into(),
            kind: KindFilter::All,
            seed: None,
        };
        let started = Instant::now();
        let hits = rank_filenames(
            &tree,
            &SearchScope::AllFolders,
            &query,
            LIMIT,
            None,
            &mut fts::MemoryFts::new(),
            &false.into(),
        );
        let elapsed = started.elapsed();

        assert_eq!(hits.len(), 1);
        assert_eq!(
            hits[0].hit.path,
            PathBuf::from("pack_125/drums/kick_128bpm.wav")
        );
        // Guard generous debug-mode budget (release is ~1–2 ms).
        assert!(
            elapsed.as_millis() < 250,
            "50k filename search took {} ms",
            elapsed.as_millis()
        );
    }

    #[test]
    fn filename_only_results_carry_modification_times_for_newest_sort() {
        let tmp = tempfile::tempdir().unwrap();
        let root = explorer::canonical(tmp.path()).unwrap();
        let older = root.join("photo-alpha.png");
        let newer = root.join("photo-zeta.png");
        std::fs::write(&older, b"a").unwrap();
        std::fs::write(&newer, b"b").unwrap();

        let base = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
        std::fs::File::options()
            .write(true)
            .open(&older)
            .unwrap()
            .set_modified(base)
            .unwrap();
        std::fs::File::options()
            .write(true)
            .open(&newer)
            .unwrap()
            .set_modified(base + std::time::Duration::from_secs(3600))
            .unwrap();

        let tree = explorer::scan(&root, explorer::ScanOptions::default(), &false.into()).unwrap();
        let query = Query {
            text: "photo".into(),
            kind: KindFilter::Images,
            seed: None,
        };
        let hits: Vec<Hit> = rank_filenames(
            &tree,
            &SearchScope::AllFolders,
            &query,
            LIMIT,
            None,
            &mut fts::MemoryFts::new(),
            &false.into(),
        )
        .into_iter()
        .map(|h| h.hit)
        .collect();
        let sorted = super::super::results::Order::Newest.sorted(&hits);
        assert_eq!(sorted.len(), 2);
        assert_eq!(sorted[0].path, newer);
        assert_eq!(sorted[1].path, older);
        assert!(sorted[0].modified > sorted[1].modified);
    }

    #[test]
    fn f16_max_cosine_stays_within_0_001_of_f32_baseline() {
        // Deterministic pseudo-random normalized 256-dim query and passage vectors.
        let make_norm = |seed: u64| -> Vec<f32> {
            let mut state = seed;
            let mut v = Vec::with_capacity(WIDTH);
            for _ in 0..WIDTH {
                state = state
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1);
                #[expect(
                    clippy::cast_precision_loss,
                    reason = "deterministic test vector generator"
                )]
                let x = ((state >> 33) as f32) / (u32::MAX as f32) * 2.0 - 1.0;
                v.push(x);
            }
            let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt();
            for x in &mut v {
                *x /= norm;
            }
            v
        };
        let query = make_norm(42);
        let doc = make_norm(99);
        let expected: f32 = query.iter().zip(&doc).map(|(a, b)| a * b).sum();
        let half_doc = index::f32_to_f16(&doc);
        let actual = max_cosine(&half_doc, &query);
        assert!(
            (actual - expected).abs() < 0.001,
            "f16 cosine drift too large: expected {expected}, got {actual}"
        );
    }

    #[test]
    fn incremental_reconcile_updates_and_prunes_in_memory_without_sqlite_reload() {
        let root = PathBuf::from("/workspace");
        let keep = root.join("keep.md");
        let drop_a = root.join("drop_a.png");
        let added = root.join("added.md");
        let mut store = MultiRootVectors {
            scopes: vec![(root.clone(), root)],
            entries: vec![
                Entry {
                    hit: make_hit(keep.to_str().unwrap(), false),
                    vectors: unit_f16(0),
                    spans: Vec::new(),
                },
                Entry {
                    hit: make_hit(drop_a.to_str().unwrap(), true),
                    vectors: unit_f16(1),
                    spans: Vec::new(),
                },
            ],
            positions: HashMap::from([(keep.clone(), 0), (drop_a.clone(), 1)]),
            counts: [1, 1, 0, 0],
        };
        store.include(vec![Entry {
            hit: make_hit(added.to_str().unwrap(), false),
            vectors: unit_f16(2),
            spans: Vec::new(),
        }]);
        assert_eq!(store.indexed_count(KindFilter::All), 3);
        assert_eq!(store.indexed_count(KindFilter::Images), 1);

        // Removing `drop_a` via incremental delta updates entries, positions, and image count in O(1).
        assert!(store.remove_paths(std::slice::from_ref(&drop_a)));
        assert_eq!(store.indexed_count(KindFilter::All), 2);
        assert_eq!(store.indexed_count(KindFilter::Images), 0);
        assert_eq!(store.indexed_count(KindFilter::Text), 2);
        assert!(!store.positions.contains_key(&drop_a));
        assert_eq!(store.entries[store.positions[&added]].hit.path, added);
        assert_eq!(store.entries[store.positions[&keep]].hit.path, keep);
    }

    #[test]
    fn windowed_audio_semantic_rank_returns_best_segment_timestamp_and_fuses_via_rrf() {
        use super::super::results::SegmentSpan;

        let stem = PathBuf::from("/samples/funky_bass_120bpm_stem.wav");
        let generic = PathBuf::from("/samples/SAMPLE_042.wav");
        let note = PathBuf::from("/samples/bass_notes.md");

        // 3 overlapping windows on `stem`: window #2 (40s..65s) matches axis 0 strongly.
        let mut stem_vecs = Vec::with_capacity(3 * WIDTH);
        stem_vecs.extend(unit_f16(1));
        stem_vecs.extend(unit_f16(2));
        stem_vecs.extend(blend_f16(0, 1, 0.92));
        let stem_spans = vec![
            SegmentSpan {
                start_ms: 0,
                end_ms: 25_000,
            },
            SegmentSpan {
                start_ms: 20_000,
                end_ms: 45_000,
            },
            SegmentSpan {
                start_ms: 40_000,
                end_ms: 65_000,
            },
        ];

        let entries = vec![
            Entry {
                hit: make_hit(stem.to_str().unwrap(), false),
                vectors: stem_vecs,
                spans: stem_spans,
            },
            Entry {
                hit: make_hit(generic.to_str().unwrap(), false),
                vectors: blend_f16(0, 1, 0.78),
                spans: vec![SegmentSpan {
                    start_ms: 0,
                    end_ms: 4_500,
                }],
            },
            Entry {
                hit: make_hit(note.to_str().unwrap(), false),
                vectors: blend_f16(0, 1, 0.95),
                spans: Vec::new(),
            },
        ];

        // KindFilter::Audio excludes text notes and returns both audio files,
        // including the generic-named sample, with exact best-segment spans.
        let query = unit_vec(0);
        let semantic = rank_semantic(&entries, &query, KindFilter::Audio, 10);
        assert_eq!(semantic.len(), 2);
        assert_eq!(semantic[0].path, stem);
        assert_eq!(
            semantic[0].span,
            Some(SegmentSpan {
                start_ms: 40_000,
                end_ms: 65_000
            })
        );
        assert_eq!(semantic[1].path, generic);
        assert_eq!(
            semantic[1].span,
            Some(SegmentSpan {
                start_ms: 0,
                end_ms: 4_500
            })
        );

        // Hybrid RRF fusing filename + audio metadata FTS5 + semantic preserves
        // the matched segment timestamp alongside all three provenance flags.
        let filenames = vec![FilenameHit {
            hit: make_hit(stem.to_str().unwrap(), false),
            score: 450,
            exact_basename: false,
        }];
        let fts_hits = vec![FtsHit {
            hit: make_hit(stem.to_str().unwrap(), false),
            bm25: -3.5,
        }];
        let fused = fuse_rrf(&filenames, &fts_hits, &semantic, 10);
        assert_eq!(fused[0].path, stem);
        assert!(fused[0].provenance.filename);
        assert!(fused[0].provenance.lexical);
        assert!(fused[0].provenance.semantic);
        assert_eq!(
            fused[0].span,
            Some(SegmentSpan {
                start_ms: 40_000,
                end_ms: 65_000
            })
        );
    }

    fn write_media(path: &Path, kind: MediaKind) {
        let rgb = image::RgbImage::new(16, 16);
        match kind {
            MediaKind::Audio => {
                crate::audio::decode::write_test_wav(
                    path,
                    16_000,
                    1,
                    &[0; 1600],
                    Some(120.0),
                    None,
                )
                .unwrap();
            }
            MediaKind::Video => {
                crate::video::decode::write_test_mkv(path, &[(0, rgb)], None).unwrap();
            }
            MediaKind::Image => rgb.save_with_format(path, image::ImageFormat::Png).unwrap(),
            MediaKind::Text => unreachable!(),
        }
    }

    #[test]
    fn signatures_agree_in_previews_filtered_search_and_indexed_hits() {
        use crate::stage::load::{self, Held, Loaded};
        let tmp = tempfile::tempdir().unwrap();
        let root = explorer::canonical(tmp.path()).unwrap();
        let store = tempfile::tempdir().unwrap();
        let profile = ModelProfile::CompactQ8;
        let cancel = AtomicBool::new(false);
        let cases = [
            ("sound", MediaKind::Audio, KindFilter::Audio, "120bpm"),
            ("sound.jpg", MediaKind::Audio, KindFilter::Audio, "120bpm"),
            ("film", MediaKind::Video, KindFilter::Video, "mjpeg"),
            ("film.wav", MediaKind::Video, KindFilter::Video, "mjpeg"),
            ("still", MediaKind::Image, KindFilter::Images, ""),
            ("still.mp4", MediaKind::Image, KindFilter::Images, ""),
        ];
        for (name, kind, _, _) in cases {
            let path = root.join(name);
            write_media(&path, kind);
        }
        let tree = explorer::scan(&root, explorer::ScanOptions::default(), &cancel).unwrap();
        for indexed in [false, true] {
            let mut memory = fts::MemoryFts::new();
            let mut vectors = Vec::new();
            if indexed {
                let mut db = Index::open(store.path(), profile, &root).unwrap();
                for (name, kind, _, _) in cases {
                    vectors.push(
                        db.checkpoint(&root.join(name), kind, true, false, |_| {
                            Ok(encoder::EncodedFile::vectors_only(unit_vec(0)))
                        })
                        .unwrap()
                        .unwrap()
                        .hit,
                    );
                }
            }
            for (name, kind, filter, token) in cases {
                let path = root.join(name);
                let mut query = |text: &str, kind| {
                    phase1_lexical_live(
                        Some(store.path()),
                        profile,
                        std::slice::from_ref(&root),
                        &SearchScope::AllFolders,
                        Some(&tree),
                        &Query {
                            text: text.into(),
                            kind,
                            seed: None,
                        },
                        &mut memory,
                        &cancel,
                    )
                    .unwrap()
                };
                let (names, _, _) = query(name, filter);
                assert!(
                    names
                        .iter()
                        .any(|n| n.hit.path == path && n.hit.kind == kind),
                    "{name}"
                );
                assert!(query(name, KindFilter::Text).2.is_empty());
                let unfiltered = query(name, KindFilter::All).0;
                let fused = fuse_rrf(&unfiltered, &[], &vectors, LIMIT);
                let hit = fused.iter().find(|h| h.path == path).unwrap();
                assert_eq!(hit.kind, kind);
                assert_eq!(hit.provenance.semantic, indexed);
                if !token.is_empty() {
                    let hits = query(token, filter).1;
                    assert!(
                        hits.iter().any(|h| h.hit.path == path
                            && h.hit.kind == kind
                            && h.hit.snippet.is_none()),
                        "{name} {token} indexed={indexed}"
                    );
                }
                let actual = match load::load(&path, name, Held::default(), &cancel) {
                    Loaded::Image(_) => MediaKind::Image,
                    Loaded::Audio { .. } => MediaKind::Audio,
                    Loaded::Video { .. } => MediaKind::Video,
                    _ => panic!("failed preview of {name}"),
                };
                assert_eq!(actual, kind);
            }
        }
    }

    #[test]
    fn phase1_audio_metadata_fts_finds_generic_wav_by_embedded_bpm_without_model() {
        let tmp = tempfile::tempdir().unwrap();
        let root = explorer::canonical(tmp.path()).unwrap();
        let wav = root.join("SAMPLE_042.wav");
        let doc = root.join("session.md");
        crate::audio::decode::write_test_wav(&wav, 16_000, 1, &[0i16; 1600], Some(120.0), None)
            .unwrap();
        std::fs::write(&doc, "Session tempo is 120bpm in notes.\n").unwrap();

        let tree = explorer::scan(&root, explorer::ScanOptions::default(), &false.into()).unwrap();
        let query = Query {
            text: "120bpm".into(),
            kind: KindFilter::Audio,
            seed: None,
        };
        let (_, fts_hits, fused) = phase1_lexical(
            None,
            ModelProfile::CompactQ8,
            std::slice::from_ref(&root),
            &SearchScope::AllFolders,
            Some(&tree),
            &query,
        )
        .unwrap();

        assert_eq!(fts_hits.len(), 1);
        assert_eq!(fts_hits[0].hit.path, wav);
        assert_eq!(fts_hits[0].hit.kind, MediaKind::Audio);
        assert!(fts_hits[0].hit.snippet.is_none());
        assert_eq!(fused.len(), 1);
        assert_eq!(fused[0].path, wav);
        assert!(fused[0].provenance.lexical);
    }

    #[test]
    fn video_semantic_ranking_filters_by_kind_and_returns_matched_frame_timestamp() {
        use super::super::results::SegmentSpan;

        let clip = PathBuf::from("/workspace/broll/city_reel.mp4");
        let photo = PathBuf::from("/workspace/broll/city_still.png");
        let mut clip_vecs = Vec::new();
        // Frame 0 @ 0 ms orthogonal, Frame 1 @ 8_500 ms matches query strongly, Frame 2 @ 18_000 ms weak.
        clip_vecs.extend(blend_f16(0, 1, 0.05));
        clip_vecs.extend(blend_f16(0, 1, 0.94));
        clip_vecs.extend(blend_f16(0, 1, 0.25));
        let clip_spans = vec![
            SegmentSpan {
                start_ms: 0,
                end_ms: 8_500,
            },
            SegmentSpan {
                start_ms: 8_500,
                end_ms: 18_000,
            },
            SegmentSpan {
                start_ms: 18_000,
                end_ms: 25_000,
            },
        ];

        let entries = vec![
            Entry {
                hit: make_hit(clip.to_str().unwrap(), false),
                vectors: clip_vecs,
                spans: clip_spans,
            },
            Entry {
                hit: make_hit(photo.to_str().unwrap(), true),
                vectors: blend_f16(0, 1, 0.96),
                spans: Vec::new(),
            },
        ];

        let query = unit_vec(0);
        let video_only = rank_semantic(&entries, &query, KindFilter::Video, 10);
        assert_eq!(video_only.len(), 1);
        assert_eq!(video_only[0].path, clip);
        assert_eq!(video_only[0].kind, MediaKind::Video);
        assert_eq!(
            video_only[0].span,
            Some(SegmentSpan {
                start_ms: 8_500,
                end_ms: 18_000
            })
        );
    }

    fn seed_cross_modal_similar_fixture() -> (
        tempfile::TempDir,
        tempfile::TempDir,
        PathBuf,
        [PathBuf; 6],
        Tree,
    ) {
        use super::super::results::SegmentSpan;

        let tmp = tempfile::tempdir().unwrap();
        let root = explorer::canonical(tmp.path()).unwrap();
        let store_dir = tempfile::tempdir().unwrap();
        let seed_wav = root.join("kick_808.wav");
        let close_wav = root.join("kick_909.wav");
        let close_img = root.join("drum_machine.png");
        let close_vid = root.join("studio_clip.mp4");
        let note_txt = root.join("kick_notes.md");
        let far_txt = root.join("unrelated.txt");

        std::fs::write(&seed_wav, b"wav-seed").unwrap();
        std::fs::write(&close_wav, b"wav-close").unwrap();
        std::fs::write(&close_img, b"png-close").unwrap();
        std::fs::write(&close_vid, b"mp4-close").unwrap();
        std::fs::write(&note_txt, "Analog 808 kick synthesis patch notes.\n").unwrap();
        std::fs::write(&far_txt, "Grocery list for Tuesday.\n").unwrap();

        let blend_f32 = |a: usize, b: usize, w: f32| -> Vec<f32> {
            let mut v = vec![0.0_f32; WIDTH];
            v[a] = w;
            v[b] = (1.0 - w * w).sqrt();
            v
        };
        let mut close_vid_vecs = Vec::with_capacity(2 * WIDTH);
        close_vid_vecs.extend(blend_f32(3, 4, 0.99));
        close_vid_vecs.extend(blend_f32(0, 1, 0.91));

        super::super::seed_vectors_for_test(
            store_dir.path(),
            &root,
            &[
                (
                    &seed_wav,
                    unit_vec(0),
                    vec![SegmentSpan {
                        start_ms: 0,
                        end_ms: 2_000,
                    }],
                ),
                (
                    &close_wav,
                    blend_f32(0, 1, 0.96),
                    vec![SegmentSpan {
                        start_ms: 20_000,
                        end_ms: 45_000,
                    }],
                ),
                (&close_img, blend_f32(0, 1, 0.88), Vec::new()),
                (
                    &close_vid,
                    close_vid_vecs,
                    vec![
                        SegmentSpan {
                            start_ms: 0,
                            end_ms: 8_000,
                        },
                        SegmentSpan {
                            start_ms: 8_000,
                            end_ms: 16_000,
                        },
                    ],
                ),
                (&note_txt, blend_f32(0, 1, 0.72), Vec::new()),
                (&far_txt, unit_vec(5), Vec::new()),
            ],
        )
        .unwrap();

        let tree = explorer::scan(&root, explorer::ScanOptions::default(), &false.into()).unwrap();
        (
            tmp,
            store_dir,
            root,
            [seed_wav, close_wav, close_img, close_vid, note_txt, far_txt],
            tree,
        )
    }

    #[test]
    fn find_similar_cached_ranks_cross_modal_neighbors_and_supports_refinement() {
        use super::super::results::SegmentSpan;

        let (
            _tmp,
            store_dir,
            root,
            [seed_wav, close_wav, close_img, close_vid, note_txt, far_txt],
            tree,
        ) = seed_cross_modal_similar_fixture();
        let store = store_dir.path();
        let profile = super::super::resolve_profile(Some(store), None);
        let mut memory_fts = fts::MemoryFts::new();
        let cancel = AtomicBool::new(false);

        let started = Instant::now();
        let all = find_similar_cached(
            Some(store),
            profile,
            std::slice::from_ref(&root),
            &SearchScope::AllFolders,
            Some(&tree),
            &Query {
                text: String::new(),
                kind: KindFilter::All,
                seed: Some(seed_wav.clone()),
            },
            &mut memory_fts,
            &cancel,
        )
        .unwrap();
        let elapsed = started.elapsed();
        assert!(
            elapsed.as_millis() < 200,
            "SQLite cached similarity lookup took {} ms",
            elapsed.as_millis()
        );
        let paths: Vec<_> = all.hits.iter().map(|h| h.path.clone()).collect();
        assert_eq!(
            paths,
            vec![
                close_wav.clone(),
                close_vid.clone(),
                close_img.clone(),
                note_txt.clone()
            ]
        );
        assert!(
            !paths.contains(&seed_wav),
            "seed file itself must be excluded"
        );
        assert!(
            !paths.contains(&far_txt),
            "unrelated vector must stay below threshold"
        );
        assert_eq!(
            all.hits[0].span,
            Some(SegmentSpan {
                start_ms: 20_000,
                end_ms: 45_000
            })
        );
        assert_eq!(
            all.hits[1].span,
            Some(SegmentSpan {
                start_ms: 8_000,
                end_ms: 16_000
            })
        );
    }

    #[test]
    fn find_similar_cached_filters_modalities_and_fuses_text_refinement() {
        let (
            _tmp,
            store_dir,
            root,
            [
                seed_wav,
                close_wav,
                close_img,
                _close_vid,
                note_txt,
                _far_txt,
            ],
            tree,
        ) = seed_cross_modal_similar_fixture();
        let store = store_dir.path();
        let profile = super::super::resolve_profile(Some(store), None);
        let mut memory_fts = fts::MemoryFts::new();
        let cancel = AtomicBool::new(false);

        let audio_only = find_similar_cached(
            Some(store),
            profile,
            std::slice::from_ref(&root),
            &SearchScope::AllFolders,
            Some(&tree),
            &Query {
                text: String::new(),
                kind: KindFilter::Audio,
                seed: Some(seed_wav.clone()),
            },
            &mut memory_fts,
            &cancel,
        )
        .unwrap();
        assert_eq!(audio_only.hits.len(), 1);
        assert_eq!(audio_only.hits[0].path, close_wav);

        let image_only = find_similar_cached(
            Some(store),
            profile,
            std::slice::from_ref(&root),
            &SearchScope::AllFolders,
            Some(&tree),
            &Query {
                text: String::new(),
                kind: KindFilter::Images,
                seed: Some(seed_wav.clone()),
            },
            &mut memory_fts,
            &cancel,
        )
        .unwrap();
        assert_eq!(image_only.hits.len(), 1);
        assert_eq!(image_only.hits[0].path, close_img);

        let refined = find_similar_cached(
            Some(store),
            profile,
            std::slice::from_ref(&root),
            &SearchScope::AllFolders,
            Some(&tree),
            &Query {
                text: "synthesis patch notes".into(),
                kind: KindFilter::All,
                seed: Some(seed_wav),
            },
            &mut memory_fts,
            &cancel,
        )
        .unwrap();
        assert_eq!(refined.hits[0].path, note_txt);
        assert!(refined.hits[0].provenance.semantic);
        assert!(refined.hits[0].provenance.lexical);
    }

    #[test]
    fn read_file_vectors_roundtrips_and_invalidates_when_file_changes() {
        let tmp = tempfile::tempdir().unwrap();
        let root = explorer::canonical(tmp.path()).unwrap();
        let store_dir = tempfile::tempdir().unwrap();
        let store = store_dir.path();
        let profile = super::super::resolve_profile(Some(store), None);

        let sample = root.join("synth.wav");
        std::fs::write(&sample, b"initial-bytes").unwrap();
        super::super::seed_vectors_for_test(store, &root, &[(&sample, unit_vec(3), Vec::new())])
            .unwrap();

        let loaded = index::read_file_vectors(store, profile, &root, &sample)
            .unwrap()
            .expect("indexed seed vectors read cleanly");
        assert_eq!(loaded.len(), WIDTH);
        assert!((loaded[3] - 1.0).abs() < 0.01);

        // Modifying file length invalidates the cached SQLite vector row.
        std::fs::write(&sample, b"updated-longer-bytes").unwrap();
        assert!(
            index::read_file_vectors(store, profile, &root, &sample)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn coalesced_edit_back_to_the_original_query_still_finishes() {
        let original = Query {
            text: "kick".into(),
            ..Query::default()
        };
        let (tx, rx) = std::sync::mpsc::channel();
        tx.send(Read::Query(Query {
            text: "kicks".into(),
            ..Query::default()
        }))
        .unwrap();
        tx.send(Read::Query(original.clone())).unwrap();
        drop(tx);
        let mut replies = Vec::new();
        run_hybrid(
            HybridRequest {
                store: None,
                profile: ModelProfile::CompactQ8,
                roots: Vec::new(),
                scope: SearchScope::AllFolders,
                tree: None,
                query: original.clone(),
            },
            &Arc::new(AtomicBool::new(false)),
            &rx,
            |results| replies.push(results),
        )
        .unwrap();
        assert_eq!(replies.len(), 2);
        assert!(replies[1].complete);
        assert_eq!(replies[1].query, original);
    }

    #[test]
    fn run_hybrid_similar_caches_seed_and_switches_modalities_over_channel() {
        let tmp = tempfile::tempdir().unwrap();
        let root = explorer::canonical(tmp.path()).unwrap();
        let store_dir = tempfile::tempdir().unwrap();
        let store = store_dir.path().to_owned();
        let profile = super::super::resolve_profile(Some(&store), None);

        let seed = root.join("seed.png");
        let audio = root.join("matching_loop.wav");
        let img = root.join("matching_frame.png");
        std::fs::write(&seed, b"a").unwrap();
        std::fs::write(&audio, b"b").unwrap();
        std::fs::write(&img, b"c").unwrap();

        let mut near = vec![0.0_f32; WIDTH];
        near[0] = 0.9;
        near[1] = (1.0 - 0.81_f32).sqrt();
        super::super::seed_vectors_for_test(
            &store,
            &root,
            &[
                (&seed, unit_vec(0), Vec::new()),
                (&audio, near.clone(), Vec::new()),
                (&img, near, Vec::new()),
            ],
        )
        .unwrap();

        let tree = Arc::new(
            explorer::scan(&root, explorer::ScanOptions::default(), &false.into()).unwrap(),
        );
        let (tx, rx) = std::sync::mpsc::channel();
        tx.send(Read::Query(Query {
            text: String::new(),
            kind: KindFilter::Audio,
            seed: Some(seed.clone()),
        }))
        .unwrap();
        drop(tx);

        let mut published = Vec::new();
        run_hybrid(
            HybridRequest {
                store: Some(store),
                profile,
                roots: vec![root],
                scope: SearchScope::AllFolders,
                tree: Some(tree),
                query: Query {
                    text: String::new(),
                    kind: KindFilter::All,
                    seed: Some(seed),
                },
            },
            &Arc::new(AtomicBool::new(false)),
            &rx,
            |res| published.push(res),
        )
        .unwrap();

        assert_eq!(published.len(), 2);
        assert_eq!(
            published[0].hits.len(),
            2,
            "All modality returns audio + image"
        );
        assert_eq!(published[1].hits.len(), 1, "Audio modality narrows cleanly");
        assert_eq!(published[1].hits[0].path, audio);
    }
}

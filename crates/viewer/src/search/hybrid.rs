//! Three-signal hybrid search (filename/path, SQLite FTS5, semantic vectors)
//! combined via Reciprocal Rank Fusion (RRF) with multi-root scope support and
//! two-phase progressive delivery.

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering as AtomicOrdering};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::{Arc, PoisonError, RwLock};
use std::time::{Duration, Instant};

use anyhow::{Result, ensure};
use explorer::{Kind, KindFilter, NodeId, Tree, compare_names, is_binary_extension};
use serde_json::json;

use super::actor;
use super::diagnostics::Journal;
use super::encoder;
use super::fts::{self, FtsHit};
use super::index;
use super::library::{Read, ReconcileDelta};
use super::pack::{self, ModelProfile, SearchSettings};
use super::results::{
    FileFilter, Hit, LIMIT, MatchProvenance, MediaKind, Query, SearchOptions, SeedPolarity,
    SeedTarget, unix_now_ns,
};
use super::slab::{VectorSlab, combine_rocchio};
use super::{Entry, Results};

/// Quiet typing window before running semantic query encoding on keystrokes.
/// Phase 1 lexical matches still publish immediately on every keystroke, and
/// filter/mode/seed/Enter actions bypass this window completely.
const TYPING_SEMANTIC_DEBOUNCE: Duration = Duration::from_millis(120);
/// Minimum interval between silent background-indexing re-ranks so active
/// indexing streams new matches gently without flickering the grid 10×/sec.
const COMMIT_REFRESH_COOLDOWN: Duration = Duration::from_millis(1200);

/// Standard RRF damping constant.
pub(crate) const RRF_K: f32 = 60.0;

pub(super) const W_FILENAME: f32 = 1.2;
pub(super) const W_FTS: f32 = 1.1;
pub(super) const W_SEMANTIC: f32 = 1.0;
const W_SIMILAR: f32 = 1.35;
pub(super) const EXACT_BASENAME_BONUS: f32 = 0.015;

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

fn match_filename_metadata(
    path: &Path,
    tree_size: Option<u64>,
    options: SearchOptions,
    now_ns: Option<i64>,
) -> Option<(u64, i64)> {
    let mut size = tree_size.unwrap_or(0);
    let mut modified = 0_i64;
    if let Some(now) = now_ns {
        if let Ok(meta) = std::fs::symlink_metadata(path) {
            if size == 0 {
                size = meta.len();
            }
            modified = index::file_stamp(&meta);
        }
        if !options.matches_metadata(size, modified, now) {
            return None;
        }
    }
    Some((size, modified))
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
    let needle = explorer::lowercase(trimmed);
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

    let now_ns = query.options.has_metadata_filters().then(unix_now_ns);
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
            let media_kind = memory.classify(tree.hold(id), &path);
            if !media_kind.matches_filter(query.kind)
                || (query.kind == KindFilter::Text && is_binary_extension(ext))
            {
                continue;
            }
            let Some((size, modified)) =
                match_filename_metadata(&path, tree.display_size(id), query.options, now_ns)
            else {
                continue;
            };
            let (rank_score, exact_basename) = score_filename(
                tree.name(id),
                lower,
                ext,
                &needle,
                &tokens,
                name_mask,
                all_mask,
            );
            hits.push(build_filename_hit(
                path,
                media_kind,
                (size, modified),
                (rank_score, exact_basename),
            ));
            if hits.len() == limit.saturating_mul(2) {
                trim_candidates(&mut hits, limit);
            }
        }
    }

    trim_candidates(&mut hits, limit);
    hits.sort_unstable_by(filename_order);
    hits
}

fn build_filename_hit(
    path: PathBuf,
    kind: MediaKind,
    (size, modified): (u64, i64),
    (score, exact_basename): (u32, bool),
) -> FilenameHit {
    FilenameHit {
        hit: Hit {
            path,
            kind,
            size,
            modified,
            provenance: MatchProvenance {
                filename: true,
                ..MatchProvenance::default()
            },
            snippet: None,
            span: None,
        },
        score,
        exact_basename,
    }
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

/// Dates the files of `shown` found by name alone, in `filenames` too for the next
/// ranking. Each is a read from what may be a slow share, so `stopped` is asked first.
fn date_shown(shown: &mut [Hit], filenames: &mut [FilenameHit], stopped: impl Fn() -> bool) {
    let mut kept: HashMap<&Path, (&mut u64, &mut i64)> = filenames
        .iter_mut()
        .map(|FilenameHit { hit, .. }| (hit.path.as_path(), (&mut hit.size, &mut hit.modified)))
        .collect();
    for hit in shown.iter_mut().filter(|hit| hit.modified == 0) {
        if stopped() {
            return;
        }
        let Ok(meta) = std::fs::symlink_metadata(&hit.path) else {
            continue;
        };
        if hit.size == 0 {
            hit.size = meta.len();
        }
        hit.modified = index::file_stamp(&meta);
        if let Some((size, modified)) = kept.get_mut(hit.path.as_path()) {
            **size = hit.size;
            **modified = hit.modified;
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

pub(super) fn token_mask(lower: &str, tokens: &[&str]) -> u64 {
    let mut mask = 0;
    for (i, &tok) in tokens.iter().enumerate() {
        if lower.contains(tok) {
            mask |= 1_u64 << i;
        }
    }
    mask
}

pub(super) fn score_filename(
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

/// Scores vector entries against `query_vec` with the balanced similarity
/// threshold, returning hits ordered by descending cosine score with the
/// matched segment [`super::SegmentSpan`] when present.
#[cfg(test)]
pub(crate) fn rank_semantic(
    entries: &[Entry],
    query_vec: &[f32],
    kind: KindFilter,
    limit: usize,
) -> Vec<Hit> {
    let slab = VectorSlab::from_entries(entries.iter().cloned());
    slab.rank_semantic(
        query_vec,
        kind.into(),
        super::Sensitivity::Balanced.semantic_min_score(),
        limit,
    )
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
            acc.hit.provenance.score_pct =
                acc.hit.provenance.score_pct.max(hit.provenance.score_pct);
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
#[cfg(test)]
pub(crate) fn fuse_rrf(
    filenames: &[FilenameHit],
    fts_hits: &[FtsHit],
    semantic: &[Hit],
    limit: usize,
) -> Vec<Hit> {
    fuse_rrf_with_similar_capped(filenames, fts_hits, semantic, &[], limit).0
}

fn fuse_rrf_capped(
    filenames: &[FilenameHit],
    fts_hits: &[FtsHit],
    semantic: &[Hit],
    limit: usize,
) -> (Vec<Hit>, bool) {
    fuse_rrf_with_similar_capped(filenames, fts_hits, semantic, &[], limit)
}

/// Fuses ranked filename, FTS5 lexical, text-semantic, and example-similarity
/// lists using Reciprocal Rank Fusion (`ENG-18`).
fn fuse_rrf_with_similar_capped(
    filenames: &[FilenameHit],
    fts_hits: &[FtsHit],
    semantic: &[Hit],
    similar: &[Hit],
    limit: usize,
) -> (Vec<Hit>, bool) {
    if limit == 0 {
        return (Vec::new(), false);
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
    let capped = ranked.len() > limit;
    ranked.truncate(limit);
    (ranked.into_iter().map(|acc| acc.hit).collect(), capped)
}

/// Runs FTS5 across every `(root, sub_scope)` pair in scope and interleaves the
/// roots' hits by rank. Uses the on-disk SQLite FTS5 index where populated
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
    if query.text.trim().is_empty() || limit == 0 {
        return Ok(Vec::new());
    }
    if let (Some(tree), Some(mem)) = (tree, memory_fts.as_deref_mut()) {
        for (root, sub_scope) in scopes {
            if cancel.load(AtomicOrdering::Relaxed) {
                return Ok(Vec::new());
            }
            mem.sync_scope(store, profile, tree, root, sub_scope, cancel)?;
        }
    }
    let filter = FileFilter::new(query.kind, query.options);
    fts::every_word_else_any(&query.text, filter, limit, |search| {
        let mut lists: Vec<Vec<FtsHit>> = Vec::with_capacity(scopes.len());
        for (root, sub_scope) in scopes {
            if cancel.load(AtomicOrdering::Relaxed) {
                break;
            }
            let hits = if let Some(mem) = memory_fts.as_deref()
                && tree.is_some()
            {
                mem.query_scope(store, profile, root, sub_scope, search)?
            } else if let Some(store) = store {
                fts::query_disk(store, profile, root, sub_scope, search, None)?
            } else {
                Vec::new()
            };
            if !hits.is_empty() {
                lists.push(hits);
            }
        }
        Ok(fts::interleave_ranked_fts(lists, limit))
    })
}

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
    let mut signals = lexical_signals(
        store,
        profile,
        roots,
        scope,
        tree,
        query,
        &mut memory,
        &cancel,
    )?;
    let (hits, _) = signals.fuse_dated(query, &cancel);
    Ok((signals.filenames, signals.fts_hits, hits))
}

pub(crate) struct Phase1Lexical {
    pub hits: Vec<Hit>,
    pub capped: bool,
    pub unscanned_images: usize,
}

#[derive(Default)]
struct LexicalSignals {
    filenames: Vec<FilenameHit>,
    fts_hits: Vec<FtsHit>,
    unscanned_images: usize,
}

impl LexicalSignals {
    fn fuse_dated(&mut self, query: &Query, cancel: &AtomicBool) -> (Vec<Hit>, bool) {
        let limit = query.options.limit.count();
        let (mut hits, capped) = fuse_rrf_capped(&self.filenames, &self.fts_hits, &[], limit);
        date_shown(&mut hits, &mut self.filenames, || {
            cancel.load(AtomicOrdering::Relaxed)
        });
        (hits, capped)
    }
}

/// Searches by name and text alone, for when there is no model.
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
) -> Result<Phase1Lexical> {
    let mut signals = lexical_signals(
        store, profile, roots, scope, tree, query, memory_fts, cancel,
    )?;
    let (hits, capped) = signals.fuse_dated(query, cancel);
    Ok(Phase1Lexical {
        hits,
        capped,
        unscanned_images: signals.unscanned_images,
    })
}

#[expect(
    clippy::too_many_arguments,
    reason = "the lexical signals need the store, profile, scope, tree, query, and FTS cache"
)]
fn lexical_signals(
    store: Option<&Path>,
    profile: ModelProfile,
    roots: &[PathBuf],
    scope: &SearchScope,
    tree: Option<&Tree>,
    query: &Query,
    memory_fts: &mut fts::MemoryFts,
    cancel: &AtomicBool,
) -> Result<LexicalSignals> {
    if !query.options.mode.includes_lexical() {
        return Ok(LexicalSignals::default());
    }
    let limit = query.options.limit.count();
    let signal_depth = limit.saturating_add(1).max(SIGNAL_LIMIT);
    let scopes = resolve_scopes(roots, scope);
    let mut filenames = tree.map_or_default(|t| {
        rank_filenames(t, scope, query, signal_depth, store, memory_fts, cancel)
    });
    let mut fts_hits = query_fts_with_memory(
        store,
        profile,
        &scopes,
        tree,
        query,
        signal_depth,
        Some(memory_fts),
        cancel,
    )?;
    let excluded = query.excluded_paths();
    filenames.retain(|item| !excluded.contains(&item.hit.path));
    fts_hits.retain(|item| !excluded.contains(&item.hit.path));
    let unscanned_images = if MediaKind::Image.matches_filter(query.kind) {
        memory_fts.skipped_images(&scopes)
    } else {
        0
    };
    Ok(LexicalSignals {
        filenames,
        fts_hits,
        unscanned_images,
    })
}

/// Scores a multi-seed Rocchio query against `slab`, preserving multi-segment
/// matching when exactly one positive seed (and no negative seeds) is active.
fn algebra_query_vector(
    positives: &[Vec<f32>],
    negatives: &[Vec<f32>],
    text_anchor: Option<&[f32]>,
) -> Option<Arc<[f32]>> {
    if positives.len() == 1 && negatives.is_empty() {
        let first = &positives[0];
        if first.len() == encoder::WIDTH {
            return Some(Arc::from(first.as_slice()));
        }
        if first.len() > encoder::WIDTH {
            return Some(Arc::from(super::slab::centroid_unit_f32(first)));
        }
    }
    combine_rocchio(positives, negatives, text_anchor).map(Arc::from)
}

#[expect(
    clippy::too_many_arguments,
    reason = "scores positive/negative seed sets with optional text anchor and exclusions"
)]
fn score_seed_algebra(
    vectors: &MultiRootVectors,
    positives: &[Vec<f32>],
    negatives: &[Vec<f32>],
    text_anchor: Option<&[f32]>,
    excluded: &[PathBuf],
    filter: FileFilter,
    min_score: f32,
    limit: usize,
) -> Vec<Hit> {
    if vectors.is_empty() || limit == 0 {
        return Vec::new();
    }
    if positives.len() == 1 && negatives.is_empty() {
        return vectors.rank_similar_excluding(&positives[0], excluded, filter, min_score, limit);
    }
    let Some(combined) = combine_rocchio(positives, negatives, text_anchor) else {
        return Vec::new();
    };
    vectors.rank_similar_excluding(&combined, excluded, filter, min_score, limit)
}

/// Executes a zero-re-encode "Find Similar" / multi-seed query directly against
/// cached SQLite vectors (plus optional lexical refinement) without invoking any ML model.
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
    if !query.has_seeds() {
        let phase1 = phase1_lexical_live(
            store, profile, roots, scope, tree, query, memory_fts, cancel,
        )?;
        return Ok(Results {
            query: query.clone(),
            hits: phase1.hits,
            capped: phase1.capped,
            unscanned_images: phase1.unscanned_images,
            complete: true,
            semantic_pending: false,
            ..Results::default()
        });
    }
    let excluded = query.excluded_paths();
    let limit = query.options.limit.count();
    let signal_depth = limit.saturating_add(1).max(SIGNAL_LIMIT);
    let scopes = resolve_scopes(roots, scope);
    let LexicalSignals {
        mut filenames,
        fts_hits,
        unscanned_images,
    } = lexical_signals(
        store, profile, roots, scope, tree, query, memory_fts, cancel,
    )?;
    let (similar, indexed, query_vector) = if let Some(store) = store {
        let vec_store = MultiRootVectors::load(store, profile, scopes)?;
        let indexed = vec_store.indexed_count(query.kind);
        let (positives, negatives) =
            collect_seed_vectors(store, profile, roots, &vec_store, &query.seeds);
        let hits = score_seed_algebra(
            &vec_store,
            &positives,
            &negatives,
            None,
            &excluded,
            FileFilter::new(query.kind, query.options),
            query.options.sensitivity.similar_min_score(),
            signal_depth,
        );
        let qvec = algebra_query_vector(&positives, &negatives, None);
        (hits, indexed, qvec)
    } else {
        (Vec::new(), 0, None)
    };
    let (mut fused, capped) =
        fuse_rrf_with_similar_capped(&filenames, &fts_hits, &[], &similar, limit);
    date_shown(&mut fused, &mut filenames, || {
        cancel.load(AtomicOrdering::Relaxed)
    });
    Ok(Results {
        query: query.clone(),
        hits: fused,
        capped,
        unscanned_images,
        indexed,
        total: indexed,
        complete: true,
        semantic_pending: false,
        query_vector,
        ..Results::default()
    })
}

fn collect_seed_vectors(
    store: &Path,
    profile: ModelProfile,
    roots: &[PathBuf],
    vec_store: &MultiRootVectors,
    seeds: &[super::results::SeedTerm],
) -> (Vec<Vec<f32>>, Vec<Vec<f32>>) {
    let mut positives = Vec::new();
    let mut negatives = Vec::new();
    for seed in seeds {
        let Some(seed_path) = seed.target.file_path() else {
            continue;
        };
        let vecs = vec_store.vectors_for(seed_path).or_else(|| {
            roots.iter().find_map(|root| {
                index::read_file_vectors(store, profile, root, seed_path)
                    .ok()
                    .flatten()
            })
        });
        if let Some(v) = vecs {
            match seed.polarity {
                SeedPolarity::Positive => positives.push(v),
                SeedPolarity::Negative => negatives.push(v),
            }
        }
    }
    (positives, negatives)
}

pub(crate) fn find_similar_with_steering(
    store: Option<&Path>,
    settings: SearchSettings,
    roots: &[PathBuf],
    tree: Option<&Tree>,
    query: &Query,
    limit: usize,
    cancel: &AtomicBool,
) -> Result<Vec<Hit>> {
    if limit == 0 || roots.is_empty() || cancel.load(AtomicOrdering::Relaxed) {
        return Ok(Vec::new());
    }
    let excluded = query.excluded_paths();
    let signal_depth = limit.saturating_add(1).max(SIGNAL_LIMIT);
    let scope = SearchScope::AllFolders;
    let scopes = resolve_scopes(roots, &scope);
    let mut memory_fts = fts::MemoryFts::new();
    let has_text = !query.text.trim().is_empty();
    let (filenames, fts_hits) = if has_text && query.options.mode.includes_lexical() {
        let mut filenames = tree.map_or_default(|t| {
            rank_filenames(
                t,
                &scope,
                query,
                signal_depth,
                store,
                &mut memory_fts,
                cancel,
            )
        });
        filenames.retain(|item| !excluded.contains(&item.hit.path));
        if cancel.load(AtomicOrdering::Relaxed) {
            return Ok(Vec::new());
        }
        let mut fts_hits = query_fts_with_memory(
            store,
            settings.profile,
            &scopes,
            tree,
            query,
            signal_depth,
            Some(&mut memory_fts),
            cancel,
        )?;
        fts_hits.retain(|item| !excluded.contains(&item.hit.path));
        (filenames, fts_hits)
    } else {
        (Vec::new(), Vec::new())
    };
    if cancel.load(AtomicOrdering::Relaxed) {
        return Ok(Vec::new());
    }
    let (similar, text_semantic) = if let Some(store) = store {
        let vec_store = MultiRootVectors::load(store, settings.profile, scopes)?;
        let (positives, negatives) =
            collect_seed_vectors(store, settings.profile, roots, &vec_store, &query.seeds);
        if cancel.load(AtomicOrdering::Relaxed) {
            return Ok(Vec::new());
        }
        let text_anchor = if has_text {
            super::backend::encode_query_read_only(store, settings, query.text.trim()).ok()
        } else {
            None
        };
        if cancel.load(AtomicOrdering::Relaxed) {
            return Ok(Vec::new());
        }
        let filter = FileFilter::new(query.kind, query.options);
        let similar_hits = score_seed_algebra(
            &vec_store,
            &positives,
            &negatives,
            text_anchor.as_deref(),
            &excluded,
            filter,
            query.options.sensitivity.similar_min_score(),
            signal_depth,
        );
        let mut text_sem = Vec::new();
        if let Some(vector) = text_anchor.as_deref().filter(|_| !positives.is_empty()) {
            text_sem = vec_store.rank_semantic(
                vector,
                filter,
                query.options.sensitivity.semantic_min_score(),
                signal_depth,
            );
            text_sem.retain(|hit| !excluded.contains(&hit.path));
        }
        (similar_hits, text_sem)
    } else {
        (Vec::new(), Vec::new())
    };
    let (fused, _) =
        fuse_rrf_with_similar_capped(&filenames, &fts_hits, &text_semantic, &similar, limit);
    Ok(fused)
}

/// Fast zero-inference nearest-neighbor lookup for the Stage Related rail
/// (`STR-65`, `STR-103`): scores directly off the shared resident `VectorSlab`
/// cache across single- and multi-root workspaces in sub-millisecond time.
pub(crate) fn find_related_cached(
    store: &Path,
    profile: ModelProfile,
    roots: &[PathBuf],
    target: &Path,
    limit: usize,
    cancel: &AtomicBool,
) -> Result<Vec<Hit>> {
    if limit == 0 || roots.is_empty() || cancel.load(AtomicOrdering::Relaxed) {
        return Ok(Vec::new());
    }
    let min_score = super::results::Sensitivity::Balanced.similar_min_score();
    super::slab_cache::related_hits(store, profile, roots, target, min_score, limit)
}

struct ScopedSlab {
    root: PathBuf,
    scope: Option<PathBuf>,
    slab: Arc<RwLock<VectorSlab>>,
}

impl ScopedSlab {
    fn contains_path(&self, path: &Path) -> bool {
        self.scope
            .as_deref()
            .map_or_else(|| path.starts_with(&self.root), |dir| path.starts_with(dir))
    }

    fn indexed_count(&self, kind: KindFilter) -> usize {
        let guard = self.slab.read().unwrap_or_else(PoisonError::into_inner);
        self.scope.as_deref().map_or_else(
            || guard.indexed_count(kind),
            |dir| guard.indexed_count_in_scope(kind, dir),
        )
    }

    fn is_empty(&self) -> bool {
        let guard = self.slab.read().unwrap_or_else(PoisonError::into_inner);
        self.scope.as_deref().map_or_else(
            || guard.is_empty(),
            |dir| guard.indexed_count_in_scope(KindFilter::All, dir) == 0,
        )
    }
}

/// Multi-root vector view backed directly by shared resident [`VectorSlab`]s.
struct MultiRootVectors {
    slabs: Vec<ScopedSlab>,
    overlay: VectorSlab,
}

impl MultiRootVectors {
    fn load(store: &Path, profile: ModelProfile, scopes: Vec<(PathBuf, PathBuf)>) -> Result<Self> {
        let mut slabs = Vec::with_capacity(scopes.len());
        for (root, sub_scope) in scopes {
            let slab = super::slab_cache::get_or_load(store, profile, &root)?;
            let scope = (sub_scope != root).then_some(sub_scope);
            slabs.push(ScopedSlab { root, scope, slab });
        }
        Ok(Self {
            slabs,
            overlay: VectorSlab::default(),
        })
    }

    fn in_scope(&self, path: &Path) -> bool {
        self.slabs.iter().any(|s| s.contains_path(path))
    }

    fn is_empty(&self) -> bool {
        self.overlay.is_empty() && self.slabs.iter().all(ScopedSlab::is_empty)
    }

    fn len(&self) -> usize {
        self.indexed_count(KindFilter::All)
    }

    fn include(&mut self, delta: Vec<Entry>) {
        for entry in delta {
            if !self.in_scope(&entry.hit.path) {
                continue;
            }
            let in_shared = self.slabs.iter().any(|s| {
                s.contains_path(&entry.hit.path)
                    && s.slab
                        .read()
                        .unwrap_or_else(PoisonError::into_inner)
                        .has_current_entry(&entry.hit.path, entry.hit.size, entry.hit.modified)
            });
            if in_shared {
                self.overlay
                    .remove_paths(std::slice::from_ref(&entry.hit.path));
            } else {
                self.overlay.upsert(entry);
            }
        }
    }

    fn remove_paths(&mut self, removed: &[PathBuf]) -> bool {
        let removed_overlay = self.overlay.remove_paths(removed);
        removed_overlay || removed.iter().any(|p| self.in_scope(p))
    }

    fn still_holds(&self, removed: &[PathBuf]) -> bool {
        self.slabs.iter().any(|scoped| {
            let slab = scoped.slab.read().unwrap_or_else(PoisonError::into_inner);
            removed.iter().any(|path| slab.kind_of(path).is_some())
        })
    }

    fn vectors_for(&self, path: &Path) -> Option<Vec<f32>> {
        if let Some(vecs) = self.overlay.seed_vectors_for(path) {
            return Some(vecs);
        }
        for scoped in &self.slabs {
            if scoped.contains_path(path) {
                let guard = scoped.slab.read().unwrap_or_else(PoisonError::into_inner);
                if let Some(vecs) = guard.seed_vectors_for(path) {
                    return Some(vecs);
                }
            }
        }
        None
    }

    fn indexed_count(&self, kind: KindFilter) -> usize {
        let shared: usize = self.slabs.iter().map(|s| s.indexed_count(kind)).sum();
        if self.overlay.is_empty() {
            return shared;
        }
        let mut shadowed = 0_usize;
        for path in self.overlay.paths() {
            for scoped in &self.slabs {
                if scoped.contains_path(path) {
                    let guard = scoped.slab.read().unwrap_or_else(PoisonError::into_inner);
                    if guard.kind_of(path).is_some_and(|k| k.matches_filter(kind)) {
                        shadowed += 1;
                        break;
                    }
                }
            }
        }
        shared
            .saturating_sub(shadowed)
            .saturating_add(self.overlay.indexed_count(kind))
    }

    fn rank_semantic(
        &self,
        vector: &[f32],
        filter: FileFilter,
        min_score: f32,
        limit: usize,
    ) -> Vec<Hit> {
        if self.slabs.len() == 1 && self.overlay.is_empty() {
            let scoped = &self.slabs[0];
            let guard = scoped.slab.read().unwrap_or_else(PoisonError::into_inner);
            return guard
                .rank_semantic_scored(
                    vector,
                    scoped.scope.as_deref(),
                    None,
                    filter,
                    min_score,
                    limit,
                )
                .into_iter()
                .map(|(_, hit)| hit)
                .collect();
        }
        let shadowed = (!self.overlay.is_empty()).then_some(&self.overlay);
        let mut combined = Vec::new();
        for scoped in &self.slabs {
            let guard = scoped.slab.read().unwrap_or_else(PoisonError::into_inner);
            combined.extend(guard.rank_semantic_scored(
                vector,
                scoped.scope.as_deref(),
                shadowed,
                filter,
                min_score,
                limit,
            ));
        }
        if !self.overlay.is_empty() {
            combined.extend(
                self.overlay
                    .rank_semantic_scored(vector, None, None, filter, min_score, limit),
            );
        }
        merge_scored_hits(combined, limit)
    }

    fn rank_similar_excluding(
        &self,
        seed_vectors: &[f32],
        excluded: &[PathBuf],
        filter: FileFilter,
        min_score: f32,
        limit: usize,
    ) -> Vec<Hit> {
        if self.slabs.len() == 1 && self.overlay.is_empty() {
            let scoped = &self.slabs[0];
            let guard = scoped.slab.read().unwrap_or_else(PoisonError::into_inner);
            return guard
                .rank_similar_excluding_scored(
                    seed_vectors,
                    scoped.scope.as_deref(),
                    excluded,
                    None,
                    filter,
                    min_score,
                    limit,
                )
                .into_iter()
                .map(|(_, hit)| hit)
                .collect();
        }
        let shadowed = (!self.overlay.is_empty()).then_some(&self.overlay);
        let mut combined = Vec::new();
        for scoped in &self.slabs {
            let guard = scoped.slab.read().unwrap_or_else(PoisonError::into_inner);
            combined.extend(guard.rank_similar_excluding_scored(
                seed_vectors,
                scoped.scope.as_deref(),
                excluded,
                shadowed,
                filter,
                min_score,
                limit,
            ));
        }
        if !self.overlay.is_empty() {
            combined.extend(self.overlay.rank_similar_excluding_scored(
                seed_vectors,
                None,
                excluded,
                None,
                filter,
                min_score,
                limit,
            ));
        }
        merge_scored_hits(combined, limit)
    }

    fn rank_text(&self, vector: &[f32], query: &Query) -> Vec<Hit> {
        self.rank_semantic(
            vector,
            FileFilter::new(query.kind, query.options),
            query.options.sensitivity.semantic_min_score(),
            query
                .options
                .limit
                .count()
                .saturating_add(1)
                .max(SIGNAL_LIMIT),
        )
    }
}

fn merge_scored_hits(mut combined: Vec<(f32, Hit)>, limit: usize) -> Vec<Hit> {
    combined.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.path.cmp(&b.1.path)));
    let mut seen = HashSet::with_capacity(combined.len().min(limit));
    let mut out = Vec::with_capacity(combined.len().min(limit));
    for (_, hit) in combined {
        if seen.insert(hit.path.clone()) {
            out.push(hit);
            if out.len() >= limit {
                break;
            }
        }
    }
    out
}

/// Parameters for a two-phase progressive multi-root hybrid search session.
pub(crate) struct HybridRequest {
    pub store: Option<PathBuf>,
    pub settings: SearchSettings,
    pub roots: Vec<PathBuf>,
    pub scope: SearchScope,
    pub tree: Option<Arc<Tree>>,
    pub query: Query,
    /// Shared monotonic epoch incremented by the UI on each new query/filter
    /// change so stale Phase 1/2 work aborts immediately.
    pub epoch: Option<Arc<AtomicU64>>,
}

struct HybridSession {
    store: Option<PathBuf>,
    settings: SearchSettings,
    roots: Vec<PathBuf>,
    scope: SearchScope,
    scopes: Vec<(PathBuf, PathBuf)>,
    tree: Option<Arc<Tree>>,
    epoch: Option<Arc<AtomicU64>>,
    model_ready: bool,
    vectors: Option<MultiRootVectors>,
    memory_fts: fts::MemoryFts,
    /// The text encoded last, with its vector.
    encoded_text: Option<(String, Vec<f32>)>,
    /// Encodes a query's text; a test stands in for the model here.
    encode_query: fn(&Path, SearchSettings, &str) -> Result<Vec<f32>>,
    seed_cache: HashMap<SeedTarget, Vec<f32>>,
    last_filenames: Vec<FilenameHit>,
    last_fts_hits: Vec<FtsHit>,
    last_published_signature: (usize, Vec<PathBuf>),
    last_commit_refresh: Instant,
    pending_commit_refresh: bool,
    lease: Option<std::fs::File>,
}

enum CommandOutcome {
    Idle,
    /// Enter was pressed: a query waiting for typing to pause goes on now.
    Flushed,
    RunQuery(NextQuery),
    SilentRefresh,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct NextQuery {
    immediate: bool,
}

impl HybridSession {
    fn new(request: &HybridRequest) -> Self {
        let scopes = resolve_scopes(&request.roots, &request.scope);
        let model_ready = request
            .store
            .as_deref()
            .is_some_and(|dir| pack::installed_for(dir, request.settings.profile));
        Self {
            store: request.store.clone(),
            settings: request.settings,
            roots: request.roots.clone(),
            scope: request.scope.clone(),
            scopes,
            tree: request.tree.clone(),
            epoch: request.epoch.clone(),
            model_ready,
            vectors: None,
            memory_fts: fts::MemoryFts::new(),
            encoded_text: None,
            encode_query: |store, settings, text| {
                actor::for_store(store, settings).encode_query(text)
            },
            seed_cache: HashMap::new(),
            last_filenames: Vec::new(),
            last_fts_hits: Vec::new(),
            last_published_signature: (0, Vec::new()),
            last_commit_refresh: Instant::now(),
            pending_commit_refresh: false,
            lease: None,
        }
    }

    fn current_epoch(&self) -> u64 {
        self.epoch
            .as_ref()
            .map_or(0, |e| e.load(AtomicOrdering::Relaxed))
    }

    fn is_superseded(&self, cancel: &AtomicBool, started_epoch: u64) -> bool {
        cancel.load(AtomicOrdering::Relaxed) || self.current_epoch() != started_epoch
    }

    fn record_published(&mut self, results: &Results) {
        self.last_published_signature = (
            results.indexed,
            results.hits.iter().map(|h| h.path.clone()).collect(),
        );
    }

    fn ensure_vectors_loaded(&mut self) -> Result<()> {
        if self.vectors.is_none()
            && let Some(store) = self.store.as_deref()
        {
            self.vectors = Some(MultiRootVectors::load(
                store,
                self.settings.profile,
                self.scopes.clone(),
            )?);
        }
        Ok(())
    }

    fn resolve_seed_target(
        &mut self,
        target: &SeedTarget,
        cancel: &Arc<AtomicBool>,
    ) -> Result<Option<Vec<f32>>> {
        if let Some(cached) = self.seed_cache.get(target) {
            return Ok(Some(cached.clone()));
        }
        self.ensure_vectors_loaded()?;
        match target {
            SeedTarget::File(seed_path) => {
                // 1. Instant RAM vector cache hit (<0.1 ms, zero SQLite/model work).
                if let Some(vecs) = self.vectors.as_ref().and_then(|v| v.vectors_for(seed_path)) {
                    self.seed_cache.insert(target.clone(), vecs.clone());
                    return Ok(Some(vecs));
                }
                // 2. Direct per-root SQLite lookup (covers seed outside narrowed scope).
                if let Some(store) = self.store.as_deref() {
                    for root in &self.roots {
                        if let Some(vecs) =
                            index::read_file_vectors(store, self.settings.profile, root, seed_path)?
                        {
                            self.seed_cache.insert(target.clone(), vecs.clone());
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
                    let actor = actor::for_store(&store, self.settings);
                    let media_enabled = self.settings.media_enabled
                        && pack::media_installed_for(&store, self.settings.profile);
                    let vecs = encoder::encode_seed_vectors(
                        &actor,
                        seed_path,
                        self.settings,
                        media_enabled,
                        cancel,
                    )?;
                    self.seed_cache.insert(target.clone(), vecs.clone());
                    return Ok(Some(vecs));
                }
                Ok(None)
            }
            SeedTarget::ClipboardImage { bytes, .. } => {
                if self.model_ready
                    && let Some(store) = self.store.clone()
                {
                    if self.lease.is_none() {
                        self.lease = Some(pack::lease(&store)?);
                    }
                    let actor = actor::for_store(&store, self.settings);
                    let media_enabled = self.settings.media_enabled
                        && pack::media_installed_for(&store, self.settings.profile);
                    let vecs = encoder::encode_image_bytes(
                        &actor,
                        bytes,
                        self.settings,
                        media_enabled,
                        cancel,
                    )?;
                    self.seed_cache.insert(target.clone(), vecs.clone());
                    return Ok(Some(vecs));
                }
                Ok(None)
            }
            SeedTarget::AudioSlice { pcm_16k, .. } => {
                if self.model_ready
                    && let Some(store) = self.store.clone()
                {
                    if self.lease.is_none() {
                        self.lease = Some(pack::lease(&store)?);
                    }
                    let actor = actor::for_store(&store, self.settings);
                    let media_enabled = self.settings.media_enabled
                        && pack::media_installed_for(&store, self.settings.profile);
                    let vecs = encoder::encode_audio_slice(&actor, pcm_16k, media_enabled, cancel)?;
                    self.seed_cache.insert(target.clone(), vecs.clone());
                    return Ok(Some(vecs));
                }
                Ok(None)
            }
        }
    }

    /// Whether the model has a part in ranking `query` by its text.
    fn wants_text_vector(&self, query: &Query) -> bool {
        self.model_ready && query.options.mode.includes_semantic() && !query.text.trim().is_empty()
    }

    /// The vector of `query`'s own text, once it is encoded.
    fn text_vector(&self, query: &Query) -> Option<&[f32]> {
        self.encoded_text
            .as_ref()
            .filter(|(text, _)| *text == query.text && self.wants_text_vector(query))
            .map(|(_, vector)| vector.as_slice())
    }

    /// Encodes `query`'s text, if the model has a part in ranking it and
    /// there are files to compare it with.
    fn encode_text(&mut self, query: &Query) -> Result<()> {
        if !self.awaits_encoding(query) {
            return Ok(());
        }
        let Some(store) = self.store.as_deref() else {
            return Ok(());
        };
        if self.lease.is_none() {
            self.lease = Some(pack::lease(store)?);
        }
        let vector = (self.encode_query)(store, self.settings, &query.text)?;
        self.encoded_text = Some((query.text.clone(), vector));
        Ok(())
    }

    fn resolve_cached_seeds(&self, query: &Query) -> (Vec<Vec<f32>>, Vec<Vec<f32>>) {
        let mut positives = Vec::new();
        let mut negatives = Vec::new();
        let Some(vec_store) = self.vectors.as_ref() else {
            return (positives, negatives);
        };
        for seed in &query.seeds {
            let vecs = self.seed_cache.get(&seed.target).cloned().or_else(|| {
                seed.target
                    .file_path()
                    .and_then(|p| vec_store.vectors_for(p))
            });
            if let Some(v) = vecs {
                match seed.polarity {
                    SeedPolarity::Positive => positives.push(v),
                    SeedPolarity::Negative => negatives.push(v),
                }
            }
        }
        (positives, negatives)
    }

    fn score_similar_signals(
        &self,
        query: &Query,
        positives: &[Vec<f32>],
        negatives: &[Vec<f32>],
        excluded: &[PathBuf],
        signal_depth: usize,
    ) -> (usize, Vec<Hit>, Vec<Hit>) {
        let Some(vec_store) = self.vectors.as_ref() else {
            return (0, Vec::new(), Vec::new());
        };
        let indexed = vec_store.indexed_count(query.kind);
        let text_anchor = self.text_vector(query);
        let filter = FileFilter::new(query.kind, query.options);
        let similar_hits = score_seed_algebra(
            vec_store,
            positives,
            negatives,
            text_anchor,
            excluded,
            filter,
            query.options.sensitivity.similar_min_score(),
            signal_depth,
        );
        let mut text_semantic = Vec::new();
        if let Some(vector) = text_anchor.filter(|_| !positives.is_empty()) {
            text_semantic = vec_store.rank_semantic(
                vector,
                filter,
                query.options.sensitivity.semantic_min_score(),
                signal_depth,
            );
            text_semantic.retain(|hit| !excluded.contains(&hit.path));
        }
        (indexed, similar_hits, text_semantic)
    }

    fn run_similar_query(
        &mut self,
        query: &Query,
        started_epoch: u64,
        cancel: &Arc<AtomicBool>,
        log: Option<&Journal>,
        publish: &mut impl FnMut(Results),
    ) -> Result<()> {
        let started = Instant::now();
        let excluded = query.excluded_paths();
        let limit = query.options.limit.count();
        let signal_depth = limit.saturating_add(1).max(SIGNAL_LIMIT);
        let LexicalSignals {
            mut filenames,
            fts_hits,
            unscanned_images,
        } = lexical_signals(
            self.store.as_deref(),
            self.settings.profile,
            &self.roots,
            &self.scope,
            self.tree.as_deref(),
            query,
            &mut self.memory_fts,
            cancel,
        )?;
        if self.is_superseded(cancel, started_epoch) {
            return Ok(());
        }

        self.ensure_vectors_loaded()?;
        let mut positives = Vec::new();
        let mut negatives = Vec::new();
        for seed in &query.seeds {
            if self.is_superseded(cancel, started_epoch) {
                return Ok(());
            }
            if let Some(vecs) = self.resolve_seed_target(&seed.target, cancel)? {
                match seed.polarity {
                    SeedPolarity::Positive => positives.push(vecs),
                    SeedPolarity::Negative => negatives.push(vecs),
                }
            }
        }
        if self.is_superseded(cancel, started_epoch) {
            return Ok(());
        }
        self.encode_text(query)?;
        if self.is_superseded(cancel, started_epoch) {
            return Ok(());
        }
        let query_vector = algebra_query_vector(&positives, &negatives, self.text_vector(query));
        let (indexed, similar_hits, text_semantic) =
            self.score_similar_signals(query, &positives, &negatives, &excluded, signal_depth);
        let (mut fused, capped) = fuse_rrf_with_similar_capped(
            &filenames,
            &fts_hits,
            &text_semantic,
            &similar_hits,
            limit,
        );
        date_shown(&mut fused, &mut filenames, || {
            self.is_superseded(cancel, started_epoch)
        });
        if self.is_superseded(cancel, started_epoch) {
            return Ok(());
        }
        self.last_filenames = filenames;
        self.last_fts_hits = fts_hits;
        let out = Results {
            query: query.clone(),
            hits: fused,
            capped,
            unscanned_images,
            indexed,
            total: indexed,
            complete: true,
            semantic_pending: false,
            query_vector,
            ..Results::default()
        };
        self.record_published(&out);
        publish(out);
        if let Some(log) = log {
            log.event(
                "hybrid_similar",
                json!({
                    "seeds": query.seeds.len(),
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
        query: &mut Query,
        immediate: bool,
        commands: &Receiver<Read>,
        cancel: &Arc<AtomicBool>,
        log: Option<&Journal>,
        publish: &mut impl FnMut(Results),
    ) -> Result<Option<NextQuery>> {
        ensure!(!cancel.load(AtomicOrdering::Relaxed), "Paused");
        let started_epoch = self.current_epoch();
        if query.is_empty() {
            self.last_filenames.clear();
            self.last_fts_hits.clear();
            self.last_published_signature = (0, Vec::new());
            return Ok(None);
        }
        if query.has_seeds() {
            self.run_similar_query(query, started_epoch, cancel, log, publish)?;
            return Ok(None);
        }

        let will_run_semantic = self.wants_text_vector(query);
        if !self.run_phase1(
            query,
            will_run_semantic,
            started_epoch,
            cancel,
            log,
            publish,
        )? {
            return Ok(None);
        }
        if !will_run_semantic {
            return Ok(None);
        }

        // Smart typing debounce: coalesce rapid keystrokes before calling the
        // GPU/CPU query encoder, while executing filter/mode/Enter immediately.
        let needs_encode = self.text_vector(query).is_none();
        if !immediate
            && needs_encode
            && let Some(next) = self.debounce_before_semantic(commands, query)?
        {
            return Ok(Some(next));
        }
        if self.is_superseded(cancel, started_epoch) {
            return Ok(None);
        }

        self.run_phase2(query, cancel, started_epoch, log, publish)?;
        Ok(None)
    }

    /// Runs Phase 1a (instant filenames) and Phase 1b (FTS5 / memory lexical),
    /// returning `false` if a newer query superseded this one mid-flight.
    fn run_phase1(
        &mut self,
        query: &Query,
        will_run_semantic: bool,
        started_epoch: u64,
        cancel: &Arc<AtomicBool>,
        log: Option<&Journal>,
        publish: &mut impl FnMut(Results),
    ) -> Result<bool> {
        let phase1_start = Instant::now();
        let limit = query.options.limit.count();
        let signal_depth = limit.saturating_add(1).max(SIGNAL_LIMIT);
        let indexed_now = self
            .vectors
            .as_ref()
            .map_or(0, |v| v.indexed_count(query.kind));

        // Phase 1a: Instant in-memory filename/path hits (zero FTS/SMB stall).
        let mut filenames = if query.options.mode.includes_lexical() {
            self.tree.as_deref().map_or_default(|t| {
                rank_filenames(
                    t,
                    &self.scope,
                    query,
                    signal_depth,
                    self.store.as_deref(),
                    &mut self.memory_fts,
                    cancel,
                )
            })
        } else {
            Vec::new()
        };
        if self.is_superseded(cancel, started_epoch) {
            return Ok(false);
        }
        let will_run_fts = query.options.mode.includes_lexical() && !query.text.trim().is_empty();
        if !filenames.is_empty() && (will_run_fts || will_run_semantic) {
            let (hits, capped) = fuse_rrf_capped(&filenames, &[], &[], limit);
            publish(Results {
                query: query.clone(),
                hits,
                capped,
                indexed: indexed_now,
                total: indexed_now,
                complete: false,
                semantic_pending: will_run_semantic,
                ..Results::default()
            });
        }

        // Phase 1b: SQLite FTS5 + in-memory lexical body/tag search.
        let fts_hits = if will_run_fts {
            query_fts_with_memory(
                self.store.as_deref(),
                self.settings.profile,
                &self.scopes,
                self.tree.as_deref(),
                query,
                signal_depth,
                Some(&mut self.memory_fts),
                cancel,
            )?
        } else {
            Vec::new()
        };
        let (mut hits, capped) = fuse_rrf_capped(&filenames, &fts_hits, &[], limit);
        date_shown(&mut hits, &mut filenames, || {
            self.is_superseded(cancel, started_epoch)
        });
        if self.is_superseded(cancel, started_epoch) {
            return Ok(false);
        }

        let unscanned_images = if will_run_fts && MediaKind::Image.matches_filter(query.kind) {
            self.memory_fts.skipped_images(&self.scopes)
        } else {
            0
        };
        let phase1_results = Results {
            query: query.clone(),
            hits,
            capped,
            unscanned_images,
            indexed: indexed_now,
            total: indexed_now,
            complete: !will_run_semantic,
            semantic_pending: will_run_semantic,
            ..Results::default()
        };
        if !will_run_semantic {
            self.record_published(&phase1_results);
        }
        publish(phase1_results);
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

        self.last_filenames = filenames;
        self.last_fts_hits = fts_hits;
        Ok(true)
    }

    fn debounce_before_semantic(
        &mut self,
        commands: &Receiver<Read>,
        current_query: &mut Query,
    ) -> Result<Option<NextQuery>> {
        let deadline = Instant::now() + TYPING_SEMANTIC_DEBOUNCE;
        while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
            match commands.recv_timeout(remaining) {
                Ok(cmd) => match self.apply_commands(cmd, commands, current_query)? {
                    CommandOutcome::RunQuery(next) => return Ok(Some(next)),
                    CommandOutcome::Flushed => return Ok(None),
                    CommandOutcome::SilentRefresh | CommandOutcome::Idle => {}
                },
                Err(RecvTimeoutError::Timeout) => break,
                Err(RecvTimeoutError::Disconnected) => return Ok(None),
            }
        }
        Ok(None)
    }

    fn date_shown(&mut self, shown: &mut [Hit], stopped: impl Fn(&Self) -> bool) {
        let mut filenames = std::mem::take(&mut self.last_filenames);
        date_shown(shown, &mut filenames, || stopped(self));
        self.last_filenames = filenames;
    }

    fn fuse_with_lexical(&self, query: &Query, mut semantic: Vec<Hit>) -> (Vec<Hit>, bool) {
        let limit = query.options.limit.count();
        if query.options.mode.includes_lexical() {
            fuse_rrf_capped(&self.last_filenames, &self.last_fts_hits, &semantic, limit)
        } else {
            let capped = semantic.len() > limit;
            semantic.truncate(limit);
            (semantic, capped)
        }
    }

    fn run_phase2(
        &mut self,
        query: &Query,
        cancel: &AtomicBool,
        started_epoch: u64,
        log: Option<&Journal>,
        publish: &mut impl FnMut(Results),
    ) -> Result<()> {
        let Some(store) = self.store.clone() else {
            return Ok(());
        };
        if self.is_superseded(cancel, started_epoch) {
            return Ok(());
        }
        let phase2_start = Instant::now();
        if self.lease.is_none() {
            self.lease = Some(pack::lease(&store)?);
        }
        self.ensure_vectors_loaded()?;
        if self.is_superseded(cancel, started_epoch) {
            return Ok(());
        }
        self.encode_text(query)?;
        if self.is_superseded(cancel, started_epoch) {
            return Ok(());
        }
        let vec_store = self.vectors.as_ref().expect("vector cache loaded");
        let text_vector = self.text_vector(query);
        let semantic_hits = text_vector.map_or_default(|vector| vec_store.rank_text(vector, query));
        let semantic = semantic_hits.len();
        let (mut fused, capped) = self.fuse_with_lexical(query, semantic_hits);
        let indexed = vec_store.indexed_count(query.kind);
        let entries_len = vec_store.len();
        let query_vector = text_vector.map(Arc::from);
        self.date_shown(&mut fused, |it| it.is_superseded(cancel, started_epoch));
        if self.is_superseded(cancel, started_epoch) {
            return Ok(());
        }
        let unscanned_images = if query.options.mode.includes_lexical()
            && !query.text.trim().is_empty()
            && MediaKind::Image.matches_filter(query.kind)
        {
            self.memory_fts.skipped_images(&self.scopes)
        } else {
            0
        };
        let out = Results {
            query: query.clone(),
            hits: fused,
            capped,
            unscanned_images,
            indexed,
            total: indexed,
            complete: true,
            semantic_pending: false,
            query_vector,
            ..Results::default()
        };
        self.record_published(&out);
        publish(out);
        if let Some(log) = log {
            log.event(
                "hybrid_phase2",
                json!({
                    "entries": entries_len,
                    "semantic": semantic,
                    "ms": phase2_start.elapsed().as_millis(),
                }),
            )?;
        }
        Ok(())
    }

    /// Re-scores the active query silently in RAM after background indexing
    /// commits new vectors, publishing only when ranked hits or index count change.
    fn refresh_from_committed(
        &mut self,
        query: &Query,
        cancel: &AtomicBool,
        publish: &mut impl FnMut(Results),
    ) {
        self.pending_commit_refresh = false;
        self.last_commit_refresh = Instant::now();
        if query.is_empty() || (!query.options.mode.includes_semantic() && !query.has_seeds()) {
            return;
        }
        let Some(vec_store) = self.vectors.as_ref() else {
            return;
        };
        let limit = query.options.limit.count();
        let signal_depth = limit.saturating_add(1).max(SIGNAL_LIMIT);
        let indexed = vec_store.indexed_count(query.kind);
        let (mut fused, capped, query_vector) = if query.has_seeds() {
            let (positives, negatives) = self.resolve_cached_seeds(query);
            if positives.is_empty() && negatives.is_empty() {
                return;
            }
            let excluded = query.excluded_paths();
            let qvec = algebra_query_vector(&positives, &negatives, self.text_vector(query));
            let (_, similar, text_sem) =
                self.score_similar_signals(query, &positives, &negatives, &excluded, signal_depth);
            let (fused, capped) = fuse_rrf_with_similar_capped(
                &self.last_filenames,
                &self.last_fts_hits,
                &text_sem,
                &similar,
                limit,
            );
            (fused, capped, qvec)
        } else {
            let Some(vector) = self.text_vector(query) else {
                return;
            };
            let (hits, capped) = self.fuse_with_lexical(query, vec_store.rank_text(vector, query));
            (hits, capped, Some(Arc::from(vector)))
        };
        let signature = (indexed, fused.iter().map(|h| h.path.clone()).collect());
        if signature == self.last_published_signature {
            return;
        }
        let epoch = self.current_epoch();
        self.date_shown(&mut fused, |it| it.is_superseded(cancel, epoch));
        if self.is_superseded(cancel, epoch) {
            return;
        }
        let unscanned_images = if query.options.mode.includes_lexical()
            && !query.text.trim().is_empty()
            && MediaKind::Image.matches_filter(query.kind)
        {
            self.memory_fts.skipped_images(&self.scopes)
        } else {
            0
        };
        let out = Results {
            query: query.clone(),
            hits: fused,
            capped,
            unscanned_images,
            indexed,
            total: indexed,
            complete: true,
            semantic_pending: false,
            query_vector,
            ..Results::default()
        };
        self.record_published(&out);
        publish(out);
    }

    fn apply_commands(
        &mut self,
        first: Read,
        commands: &Receiver<Read>,
        current_query: &mut Query,
    ) -> Result<CommandOutcome> {
        let mut next_query: Option<(Query, bool)> = None;
        let mut flushed = false;
        let mut reload = false;
        let mut reconciled_changed = false;
        let mut committed_any = false;
        for command in std::iter::once(first).chain(commands.try_iter()) {
            match command {
                Read::Query { query, immediate } => {
                    let imm = immediate || next_query.as_ref().is_some_and(|(_, prev)| *prev);
                    next_query = Some((query, imm));
                }
                Read::Flush => {
                    flushed = true;
                }
                Read::Committed(delta) => {
                    for entry in &delta {
                        let key = SeedTarget::File(entry.hit.path.clone());
                        if let Some(cached) = self.seed_cache.get_mut(&key) {
                            *cached = entry.vectors.iter().map(|v| v.to_f32()).collect();
                        }
                    }
                    self.memory_fts.on_committed(&delta);
                    if let Some(vec_store) = self.vectors.as_mut() {
                        vec_store.include(delta);
                    }
                    committed_any = true;
                }
                Read::Reconciled(ReconcileDelta::Pruned(paths)) => {
                    for p in &paths {
                        self.seed_cache.remove(&SeedTarget::File(p.clone()));
                    }
                    self.memory_fts.on_pruned(&paths);
                    if let Some(vec_store) = self.vectors.as_mut() {
                        if vec_store.remove_paths(&paths) {
                            reconciled_changed = true;
                        }
                        reload |= vec_store.still_holds(&paths);
                    } else {
                        reconciled_changed = true;
                    }
                }
                Read::Reconciled(ReconcileDelta::ReloadAll) => {
                    self.seed_cache
                        .retain(|target, _| !matches!(target, SeedTarget::File(_)));
                    self.memory_fts.clear();
                    reload = true;
                    reconciled_changed = true;
                }
            }
        }
        if reload && let Some(store) = self.store.as_deref() {
            self.vectors = Some(MultiRootVectors::load(
                store,
                self.settings.profile,
                self.scopes.clone(),
            )?);
        }
        if let Some((next, immediate)) = next_query {
            *current_query = next;
            return Ok(CommandOutcome::RunQuery(NextQuery {
                immediate: immediate || flushed,
            }));
        }
        if reconciled_changed {
            return Ok(CommandOutcome::RunQuery(NextQuery { immediate: true }));
        }
        self.pending_commit_refresh |= committed_any;
        if flushed {
            return Ok(CommandOutcome::Flushed);
        }
        if committed_any && self.last_commit_refresh.elapsed() >= COMMIT_REFRESH_COOLDOWN {
            return Ok(CommandOutcome::SilentRefresh);
        }
        Ok(CommandOutcome::Idle)
    }

    /// Whether `query` was ranked without its vector, for want of files to
    /// compare it with, and now there are some.
    fn awaits_encoding(&self, query: &Query) -> bool {
        self.wants_text_vector(query)
            && self.text_vector(query).is_none()
            && self.vectors.as_ref().is_some_and(|v| !v.is_empty())
    }

    /// Answers `query`, then whatever `commands` asks for, until its sender
    /// goes.
    fn serve(
        &mut self,
        mut query: Query,
        cancel: &Arc<AtomicBool>,
        commands: &Receiver<Read>,
        log: Option<&Journal>,
        publish: &mut impl FnMut(Results),
    ) -> Result<()> {
        let mut immediate = true;
        loop {
            if let Some(next) =
                self.run_query(&mut query, immediate, commands, cancel, log, publish)?
            {
                immediate = next.immediate;
                continue;
            }
            immediate = loop {
                let command = if self.pending_commit_refresh {
                    let wait =
                        COMMIT_REFRESH_COOLDOWN.saturating_sub(self.last_commit_refresh.elapsed());
                    match commands.recv_timeout(wait) {
                        Ok(command) => command,
                        Err(RecvTimeoutError::Timeout) => {
                            self.refresh_from_committed(&query, cancel, publish);
                            continue;
                        }
                        Err(RecvTimeoutError::Disconnected) => return Ok(()),
                    }
                } else {
                    match commands.recv() {
                        Ok(command) => command,
                        Err(_) => return Ok(()),
                    }
                };
                match self.apply_commands(command, commands, &mut query)? {
                    CommandOutcome::RunQuery(next) => break next.immediate,
                    _ if self.awaits_encoding(&query) => break true,
                    CommandOutcome::SilentRefresh => {
                        self.refresh_from_committed(&query, cancel, publish);
                    }
                    CommandOutcome::Flushed | CommandOutcome::Idle => {}
                }
            };
        }
    }
}

/// Runs a persistent two-phase hybrid search worker:
///
/// 1. Phase 1 immediately computes filename/path + SQLite FTS5 results fused
///    with RRF and publishes them (no model required).
/// 2. Phase 2 (when the semantic model is installed) coalesces rapid keystrokes,
///    encodes the query, scores indexed vectors across every root in scope,
///    and publishes the full 3-signal RRF fusion.
pub(crate) fn run_hybrid(
    request: HybridRequest,
    cancel: &Arc<AtomicBool>,
    commands: &Receiver<Read>,
    mut publish: impl FnMut(Results),
) -> Result<()> {
    let mut session = HybridSession::new(&request);
    let query = request.query;
    if session.model_ready
        && let Some(store) = session.store.clone()
    {
        let folder = match &session.scope {
            SearchScope::AllFolders => session.roots.first().cloned(),
            SearchScope::Folder(dir) => Some(dir.clone()),
        };
        Journal::run(&store, "hybrid_search", folder.as_deref(), cancel, |log| {
            session.serve(query, cancel, commands, Some(log), &mut publish)
        })
    } else {
        session.serve(query, cancel, commands, None, &mut publish)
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
    use half::f16;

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
            },
            FtsHit {
                hit: make_hit("/repo/docs/other.md", false),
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
                ModelProfile::BalancedQ8,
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
        let profile = ModelProfile::BalancedQ8;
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
            ..Query::default()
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
                settings: SearchSettings {
                    profile,
                    ..SearchSettings::default()
                },
                roots,
                scope: SearchScope::AllFolders,
                tree: Some(joined),
                query,
                epoch: None,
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
            ..Query::default()
        };
        let mut fts = fts::MemoryFts::new();
        let hits = rank_filenames(
            &tree,
            &SearchScope::AllFolders,
            &query,
            LIMIT,
            None,
            &mut fts,
            &false.into(),
        );

        assert_eq!(hits.len(), 1);
        assert_eq!(
            hits[0].hit.path,
            PathBuf::from("pack_125/drums/kick_128bpm.wav")
        );
        // Deterministic multi-match cap and negative query over the same 50k FTS index.
        let broad = rank_filenames(
            &tree,
            &SearchScope::AllFolders,
            &Query {
                text: "pack_125".into(),
                kind: KindFilter::All,
                ..Query::default()
            },
            LIMIT,
            None,
            &mut fts,
            &false.into(),
        );
        assert_eq!(broad.len(), LIMIT);
        assert!(broad.iter().all(|h| h.hit.path.starts_with("pack_125")));
        let none = rank_filenames(
            &tree,
            &SearchScope::AllFolders,
            &Query {
                text: "nonexistent_token_xyz".into(),
                kind: KindFilter::All,
                ..Query::default()
            },
            LIMIT,
            None,
            &mut fts,
            &false.into(),
        );
        assert!(none.is_empty());
    }

    #[test]
    fn a_filename_is_found_however_its_accents_are_stored() {
        let names = ["ren\u{e9}.txt", "rene\u{301}.md"];
        let tree = Tree::from_paths(&names).unwrap();
        for text in ["ren\u{e9}", "rene\u{301}"] {
            let query = Query {
                text: text.into(),
                ..Query::default()
            };
            let hits = rank_filenames(
                &tree,
                &SearchScope::AllFolders,
                &query,
                LIMIT,
                None,
                &mut fts::MemoryFts::new(),
                &false.into(),
            );
            assert_eq!(hits.len(), 2, "{text:?}");
            assert!(hits.iter().all(|hit| hit.exact_basename), "{text:?}");
        }
    }

    fn photos_an_hour_apart(count: usize) -> (tempfile::TempDir, PathBuf, Tree) {
        let tmp = tempfile::tempdir().unwrap();
        let root = explorer::canonical(tmp.path()).unwrap();
        let first = std::time::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        for ix in 0..count {
            let file = std::fs::File::create(root.join(format!("photo-{ix:03}.png"))).unwrap();
            let hours = u32::try_from(ix).unwrap();
            file.set_modified(first + Duration::from_secs(3600) * hours)
                .unwrap();
        }
        let tree = explorer::scan(&root, explorer::ScanOptions::default(), &false.into()).unwrap();
        (tmp, root, tree)
    }

    fn photo_query(limit: super::super::results::ResultLimit) -> Query {
        Query {
            text: "photo".into(),
            kind: KindFilter::Images,
            options: SearchOptions {
                limit,
                ..SearchOptions::default()
            },
            ..Query::default()
        }
    }

    fn assert_newest_first(hits: &[Hit], root: &Path, count: usize) {
        let sorted = super::super::results::Order::Newest.sorted(hits);
        let names: Vec<_> = sorted.iter().map(|hit| hit.path.clone()).collect();
        let newest_first: Vec<_> = (0..count)
            .rev()
            .map(|ix| root.join(format!("photo-{ix:03}.png")))
            .collect();
        assert_eq!(names, newest_first);
    }

    #[test]
    fn files_found_by_name_alone_sort_by_newest_however_many_there_are() {
        let (_tmp, root, tree) = photos_an_hour_apart(60);
        let query = photo_query(super::super::results::ResultLimit::Top100);
        let (_, _, hits) = phase1_lexical(
            None,
            ModelProfile::BalancedQ8,
            std::slice::from_ref(&root),
            &SearchScope::AllFolders,
            Some(&tree),
            &query,
        )
        .unwrap();
        assert_newest_first(&hits, &root, 60);

        let mut published = Vec::new();
        let (_, commands) = std::sync::mpsc::channel();
        run_hybrid(
            HybridRequest {
                store: None,
                settings: SearchSettings::default(),
                roots: vec![root.clone()],
                scope: SearchScope::AllFolders,
                tree: Some(Arc::new(tree)),
                query,
                epoch: None,
            },
            &Arc::default(),
            &commands,
            |results| published.push(results),
        )
        .unwrap();
        assert_newest_first(&published.last().unwrap().hits, &root, 60);
    }

    #[test]
    fn a_search_that_is_stopped_reads_no_more_dates() {
        let (_tmp, root, tree) = photos_an_hour_apart(40);
        let mut filenames = rank_filenames(
            &tree,
            &SearchScope::AllFolders,
            &photo_query(super::super::results::ResultLimit::Top50),
            LIMIT,
            None,
            &mut fts::MemoryFts::new(),
            &false.into(),
        );
        let (mut hits, _) = fuse_rrf_capped(&filenames, &[], &[], LIMIT);
        assert_eq!(hits.len(), 40);
        let asked = std::cell::Cell::new(0);
        date_shown(&mut hits, &mut filenames, || {
            asked.replace(asked.get() + 1) == 3
        });
        assert_eq!(hits.iter().filter(|hit| hit.modified > 0).count(), 3);
        assert_eq!(asked.get(), 4);
        assert_eq!(hits[0].path, root.join("photo-000.png"));
    }

    #[test]
    fn only_the_files_shown_are_read_for_their_dates() {
        let (_tmp, root, tree) = photos_an_hour_apart(60);
        let (filenames, _, hits) = phase1_lexical(
            None,
            ModelProfile::BalancedQ8,
            std::slice::from_ref(&root),
            &SearchScope::AllFolders,
            Some(&tree),
            &photo_query(super::super::results::ResultLimit::Top50),
        )
        .unwrap();
        assert!(hits.iter().all(|hit| hit.modified > 0));
        let dated = |item: &&FilenameHit| item.hit.modified > 0;
        assert_eq!(filenames.iter().filter(dated).count(), 50);
        assert_eq!(filenames.len(), 60);
    }

    #[test]
    fn incremental_reconcile_updates_and_prunes_in_memory_without_sqlite_reload() {
        let root = PathBuf::from("/workspace");
        let keep = root.join("keep.md");
        let drop_a = root.join("drop_a.png");
        let added = root.join("added.md");
        let mut store = MultiRootVectors {
            slabs: vec![ScopedSlab {
                root,
                scope: None,
                slab: Arc::new(RwLock::new(VectorSlab::default())),
            }],
            overlay: VectorSlab::from_entries([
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
            ]),
        };
        store.include(vec![Entry {
            hit: make_hit(added.to_str().unwrap(), false),
            vectors: unit_f16(2),
            spans: Vec::new(),
        }]);
        assert_eq!(store.indexed_count(KindFilter::All), 3);
        assert_eq!(store.indexed_count(KindFilter::Images), 1);

        assert!(store.remove_paths(std::slice::from_ref(&drop_a)));
        assert_eq!(store.indexed_count(KindFilter::All), 2);
        assert_eq!(store.indexed_count(KindFilter::Images), 0);
        assert_eq!(store.indexed_count(KindFilter::Text), 2);
        assert!(!store.overlay.contains_path(&drop_a));
        assert!(store.overlay.contains_path(&added));
        assert!(store.overlay.contains_path(&keep));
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
        let profile = ModelProfile::BalancedQ8;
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
                        db.checkpoint_and_read(
                            &root.join(name),
                            kind,
                            index::CheckPolicy::default(),
                            |_| Ok(encoder::EncodedFile::vectors_only(unit_vec(0))),
                        )
                        .unwrap()
                        .hit,
                    );
                }
            }
            for (name, kind, filter, token) in cases {
                let path = root.join(name);
                let mut query = |text: &str, kind| {
                    lexical_signals(
                        Some(store.path()),
                        profile,
                        std::slice::from_ref(&root),
                        &SearchScope::AllFolders,
                        Some(&tree),
                        &Query {
                            text: text.into(),
                            kind,
                            ..Query::default()
                        },
                        &mut memory,
                        &cancel,
                    )
                    .unwrap()
                };
                let names = query(name, filter).filenames;
                assert!(
                    names
                        .iter()
                        .any(|n| n.hit.path == path && n.hit.kind == kind),
                    "{name}"
                );
                let as_text = query(name, KindFilter::Text);
                assert!(as_text.filenames.is_empty() && as_text.fts_hits.is_empty());
                let unfiltered = query(name, KindFilter::All).filenames;
                let fused = fuse_rrf(&unfiltered, &[], &vectors, LIMIT);
                let hit = fused.iter().find(|h| h.path == path).unwrap();
                assert_eq!(hit.kind, kind);
                assert_eq!(hit.provenance.semantic, indexed);
                if !token.is_empty() {
                    let hits = query(token, filter).fts_hits;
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
            ..Query::default()
        };
        let (_, fts_hits, fused) = phase1_lexical(
            None,
            ModelProfile::BalancedQ8,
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
                seeds: vec![super::super::results::SeedTerm::positive_file(
                    seed_wav.clone(),
                )],
                ..Query::default()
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
                seeds: vec![super::super::results::SeedTerm::positive_file(
                    seed_wav.clone(),
                )],
                ..Query::default()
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
                seeds: vec![super::super::results::SeedTerm::positive_file(
                    seed_wav.clone(),
                )],
                ..Query::default()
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
                seeds: vec![super::super::results::SeedTerm::positive_file(seed_wav)],
                ..Query::default()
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
        tx.send(Read::Query {
            query: Query {
                text: "kicks".into(),
                ..Query::default()
            },
            immediate: true,
        })
        .unwrap();
        tx.send(Read::Query {
            query: original.clone(),
            immediate: true,
        })
        .unwrap();
        drop(tx);
        let mut replies = Vec::new();
        run_hybrid(
            HybridRequest {
                store: None,
                settings: SearchSettings::default(),
                roots: Vec::new(),
                scope: SearchScope::AllFolders,
                tree: None,
                query: original.clone(),
                epoch: None,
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

    /// A search of `/library`, whose model encodes every text alike.
    fn session_with_model(store: &Path, query: &Query) -> HybridSession {
        let mut session = HybridSession::new(&HybridRequest {
            store: Some(store.to_owned()),
            settings: SearchSettings::default(),
            roots: vec!["/library".into()],
            scope: SearchScope::AllFolders,
            tree: None,
            query: query.clone(),
            epoch: None,
        });
        session.model_ready = true;
        session.encode_query = |_, _, _| Ok(unit_vec(0));
        session
    }

    #[test]
    fn a_search_of_an_empty_index_ranks_by_meaning_once_files_arrive() {
        let store = tempfile::tempdir().unwrap();
        let query = Query {
            text: "sunset".into(),
            ..Query::default()
        };
        let (tx, rx) = std::sync::mpsc::channel();
        let entry = Entry {
            hit: make_hit("/library/beach.png", true),
            vectors: unit_f16(0),
            spans: Vec::new(),
        };
        tx.send(Read::Committed(vec![entry])).unwrap();
        drop(tx);
        let mut replies = Vec::new();
        session_with_model(store.path(), &query)
            .serve(query, &Arc::default(), &rx, None, &mut |results| {
                replies.push(results);
            })
            .unwrap();
        let last = replies.last().unwrap();
        assert!(last.complete);
        assert_eq!(last.hits.len(), 1);
        assert_eq!(last.hits[0].path, Path::new("/library/beach.png"));
    }

    #[test]
    fn a_query_is_never_ranked_by_another_ones_text() {
        use super::super::results::SearchMode;

        let store = tempfile::tempdir().unwrap();
        let query = |text: &str, mode| Query {
            text: text.into(),
            options: SearchOptions {
                mode,
                ..SearchOptions::default()
            },
            ..Query::default()
        };
        let sunset = query("sunset", SearchMode::default());
        let mut session = session_with_model(store.path(), &sunset);
        session.encoded_text = Some(("sunset".into(), unit_vec(0)));
        assert!(session.text_vector(&sunset).is_some());
        for other in [
            query("notes", SearchMode::default()),
            query("sunset", SearchMode::Exact),
        ] {
            assert_eq!(session.text_vector(&other), None);
        }
    }

    #[test]
    fn enter_ends_the_wait_for_typing_to_pause() {
        let store = tempfile::tempdir().unwrap();
        let mut query = Query::default();
        let mut session = session_with_model(store.path(), &query);
        let (tx, rx) = std::sync::mpsc::channel();
        // A busy machine can hold one try up, never all of them.
        let went_on_early = (0..20).any(|_| {
            tx.send(Read::Flush).unwrap();
            let started = Instant::now();
            let next = session.debounce_before_semantic(&rx, &mut query).unwrap();
            assert_eq!(next, None);
            started.elapsed() < TYPING_SEMANTIC_DEBOUNCE
        });
        assert!(went_on_early);
    }

    #[test]
    fn a_filter_picked_while_typing_settles_is_not_made_to_wait_as_typing_is() {
        let store = tempfile::tempdir().unwrap();
        let mut query = Query::default();
        let mut session = session_with_model(store.path(), &query);
        let (tx, rx) = std::sync::mpsc::channel();
        for immediate in [true, false] {
            tx.send(Read::Query {
                query: Query::default(),
                immediate,
            })
            .unwrap();
            let next = session.debounce_before_semantic(&rx, &mut query).unwrap();
            assert_eq!(next, Some(NextQuery { immediate }));
        }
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
        tx.send(Read::Query {
            query: Query {
                text: String::new(),
                kind: KindFilter::Audio,
                seeds: vec![super::super::results::SeedTerm::positive_file(seed.clone())],
                ..Query::default()
            },
            immediate: true,
        })
        .unwrap();
        drop(tx);

        let mut published = Vec::new();
        run_hybrid(
            HybridRequest {
                store: Some(store),
                settings: SearchSettings {
                    profile,
                    ..SearchSettings::default()
                },
                roots: vec![root],
                scope: SearchScope::AllFolders,
                tree: Some(tree),
                query: Query {
                    text: String::new(),
                    kind: KindFilter::All,
                    seeds: vec![super::super::results::SeedTerm::positive_file(seed)],
                    ..Query::default()
                },
                epoch: None,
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
        assert_eq!(published[1].hits[0].provenance.score_pct, Some(90));
    }

    #[test]
    fn find_similar_cached_blends_positive_and_subtracts_negative_seeds() {
        use super::super::results::{SeedPolarity, SeedTerm};

        let tmp = tempfile::tempdir().unwrap();
        let root = explorer::canonical(tmp.path()).unwrap();
        let store_dir = tempfile::tempdir().unwrap();
        let store = store_dir.path();
        let profile = super::super::resolve_profile(Some(store), None);

        let pos_a = root.join("pos_a.wav");
        let pos_b = root.join("pos_b.wav");
        let neg = root.join("neg.wav");
        let target_blend = root.join("blend.wav");
        let near_neg = root.join("near_neg.wav");
        for f in [&pos_a, &pos_b, &neg, &target_blend, &near_neg] {
            std::fs::write(f, b"data").unwrap();
        }

        let vec3 = |a: f32, b: f32, c: f32| -> Vec<f32> {
            let mut v = vec![0.0_f32; WIDTH];
            let norm = (a * a + b * b + c * c).sqrt();
            v[0] = a / norm;
            v[1] = b / norm;
            v[2] = c / norm;
            v
        };
        super::super::seed_vectors_for_test(
            store,
            &root,
            &[
                (&pos_a, vec3(1.0, 0.0, 0.0), Vec::new()),
                (&pos_b, vec3(0.0, 1.0, 0.0), Vec::new()),
                (&neg, vec3(0.0, 0.0, 1.0), Vec::new()),
                (&target_blend, vec3(0.7, 0.7, 0.0), Vec::new()),
                (&near_neg, vec3(0.5, 0.5, 0.8), Vec::new()),
            ],
        )
        .unwrap();

        let tree = explorer::scan(&root, explorer::ScanOptions::default(), &false.into()).unwrap();
        let mut memory_fts = fts::MemoryFts::new();
        let cancel = AtomicBool::new(false);

        let out = find_similar_cached(
            Some(store),
            profile,
            std::slice::from_ref(&root),
            &SearchScope::AllFolders,
            Some(&tree),
            &Query {
                text: String::new(),
                kind: KindFilter::All,
                seeds: vec![
                    SeedTerm::positive_file(pos_a.clone()),
                    SeedTerm::positive_file(pos_b.clone()),
                    SeedTerm::file(neg.clone(), SeedPolarity::Negative),
                ],
                ..Query::default()
            },
            &mut memory_fts,
            &cancel,
        )
        .unwrap();

        let paths: Vec<_> = out.hits.iter().map(|h| h.path.clone()).collect();
        assert!(!paths.contains(&pos_a));
        assert!(!paths.contains(&pos_b));
        assert!(!paths.contains(&neg));
        assert_eq!(
            paths.first(),
            Some(&target_blend),
            "positive blend minus negative seed must rank pure blend first"
        );
        if let Some(neg_pos) = paths.iter().position(|p| p == &near_neg) {
            assert!(neg_pos > 0);
        }
    }

    #[test]
    fn a_date_filter_finds_the_one_recent_document_among_thousands_that_match_better() {
        let dir = tempfile::tempdir().unwrap();
        let (store, root) = (dir.path().join("store"), dir.path().join("library"));
        let profile = ModelProfile::default();
        let mut index = Index::open(&store, profile, &root).unwrap();
        index.begin_batch().unwrap();
        for n in 0..3_300 {
            let name = format!("old-{n}.md");
            index.upsert_text_for_test(&name, 6, 1, "report").unwrap();
        }
        let long = format!("report{}", " filler".repeat(50));
        let now = unix_now_ns();
        index
            .upsert_text_for_test("new.md", 400, now, &long)
            .unwrap();
        index.commit_batch().unwrap();
        drop(index);
        let query = Query {
            text: "report".into(),
            options: SearchOptions {
                modified: super::super::results::ModifiedFilter::Day,
                ..SearchOptions::default()
            },
            ..Query::default()
        };
        let (_, hits, _) = phase1_lexical(
            Some(&store),
            profile,
            std::slice::from_ref(&root),
            &SearchScope::AllFolders,
            None,
            &query,
        )
        .unwrap();
        let paths: Vec<_> = hits.iter().map(|item| item.hit.path.clone()).collect();
        assert_eq!(paths, [root.join("new.md")]);
    }

    #[test]
    fn a_size_filter_finds_the_one_large_file_among_hundreds_more_similar() {
        let dir = tempfile::tempdir().unwrap();
        let root = explorer::canonical(dir.path()).unwrap();
        let store = tempfile::tempdir().unwrap();
        let mut vectors = Vec::new();
        let seed = root.join("seed.png");
        std::fs::write(&seed, "seed").unwrap();
        vectors.push((seed.clone(), unit_vec(0)));
        for n in 0..260 {
            let small = root.join(format!("small-{n}.png"));
            std::fs::write(&small, "small").unwrap();
            vectors.push((small, unit_vec(0)));
        }
        let large = root.join("large.png");
        let file = std::fs::File::create(&large).unwrap();
        file.set_len(2 * 1024 * 1024).unwrap();
        vectors.push((large.clone(), blend_vec(0, 1, 0.8)));
        let vectors: Vec<_> = vectors
            .iter()
            .map(|(path, vector)| (path.as_path(), vector.clone(), Vec::new()))
            .collect();
        super::super::seed_vectors_for_test(store.path(), &root, &vectors).unwrap();
        let query = Query {
            seeds: vec![super::super::results::SeedTerm::positive_file(seed)],
            options: SearchOptions {
                size: crate::search::SizeFilter::Between1And50Mb,
                ..SearchOptions::default()
            },
            ..Query::default()
        };
        let found = find_similar_cached(
            Some(store.path()),
            super::super::resolve_profile(Some(store.path()), None),
            std::slice::from_ref(&root),
            &SearchScope::AllFolders,
            None,
            &query,
            &mut fts::MemoryFts::new(),
            &AtomicBool::new(false),
        )
        .unwrap();
        let paths: Vec<_> = found.hits.iter().map(|hit| hit.path.clone()).collect();
        assert_eq!(paths, [large]);
    }

    #[test]
    fn a_document_with_any_of_the_words_shows_only_where_none_anywhere_has_them_all() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("store");
        let roots = ["a", "b"].map(|name| dir.path().join(name));
        let profile = ModelProfile::default();
        for (root, body) in roots.iter().zip(["quarterly revenue report", "report"]) {
            let mut index = Index::open(&store, profile, root).unwrap();
            index.upsert_text_for_test("note.md", 9, 1, body).unwrap();
        }
        let found = |text: &str| {
            let query = Query {
                text: text.into(),
                ..Query::default()
            };
            let all = SearchScope::AllFolders;
            let (_, hits, _) =
                phase1_lexical(Some(&store), profile, &roots, &all, None, &query).unwrap();
            let paths = hits.into_iter().map(|item| item.hit.path);
            paths.collect::<Vec<_>>()
        };
        let notes = roots.each_ref().map(|root| root.join("note.md"));
        assert_eq!(found("quarterly report"), notes[..1]);
        assert_eq!(found("missing report"), notes);
    }

    #[test]
    fn phase1_honors_search_mode_size_filter_and_limit() {
        let dir = tempfile::tempdir().unwrap();
        let root = explorer::canonical(dir.path()).unwrap();
        let small = root.join("sample-small.txt");
        let large = root.join("sample-large.bin");
        std::fs::write(&small, "small sample").unwrap();
        std::fs::File::create(&large)
            .unwrap()
            .set_len(2 * 1024 * 1024)
            .unwrap();
        let tree = explorer::scan(&root, explorer::ScanOptions::default(), &false.into()).unwrap();
        let mut memory = fts::MemoryFts::new();
        let cancel = AtomicBool::new(false);

        let all = phase1_lexical_live(
            None,
            ModelProfile::default(),
            std::slice::from_ref(&root),
            &SearchScope::AllFolders,
            Some(&tree),
            &Query {
                text: "sample".into(),
                ..Query::default()
            },
            &mut memory,
            &cancel,
        )
        .unwrap()
        .hits;
        assert_eq!(all.len(), 2);

        let only_small = phase1_lexical_live(
            None,
            ModelProfile::default(),
            std::slice::from_ref(&root),
            &SearchScope::AllFolders,
            Some(&tree),
            &Query {
                text: "sample".into(),
                options: SearchOptions {
                    mode: crate::search::SearchMode::Exact,
                    size: crate::search::SizeFilter::Under1Mb,
                    ..SearchOptions::default()
                },
                ..Query::default()
            },
            &mut memory,
            &cancel,
        )
        .unwrap()
        .hits;
        assert_eq!(only_small.len(), 1);
        assert_eq!(only_small[0].path, small);

        // Pure Semantic mode skips lexical filename/FTS recall cleanly.
        let semantic_only = phase1_lexical_live(
            None,
            ModelProfile::default(),
            std::slice::from_ref(&root),
            &SearchScope::AllFolders,
            Some(&tree),
            &Query {
                text: "sample".into(),
                options: SearchOptions {
                    mode: crate::search::SearchMode::Semantic,
                    ..SearchOptions::default()
                },
                ..Query::default()
            },
            &mut memory,
            &cancel,
        )
        .unwrap()
        .hits;
        assert!(semantic_only.is_empty());
    }

    #[test]
    fn multi_root_vectors_shares_resident_slabs_and_matches_combined_ranking() {
        let tmp = tempfile::tempdir().unwrap();
        let store = tmp.path().join("store");
        let root_a = tmp.path().join("alpha");
        let root_b = tmp.path().join("beta");
        std::fs::create_dir_all(root_a.join("keep")).unwrap();
        std::fs::create_dir_all(root_a.join("skip")).unwrap();
        std::fs::create_dir_all(&root_b).unwrap();

        let a_keep = root_a.join("keep/a.txt");
        let a_skip = root_a.join("skip/s.txt");
        let b_top = root_b.join("b.txt");
        for p in [&a_keep, &a_skip, &b_top] {
            std::fs::write(p, "text").unwrap();
        }
        let profile = ModelProfile::BalancedQ8;
        crate::search::seed_vectors_for_test(
            &store,
            &root_a,
            &[
                (a_keep.as_path(), blend_vec(0, 1, 0.85), Vec::new()),
                (a_skip.as_path(), blend_vec(0, 1, 0.99), Vec::new()),
            ],
        )
        .unwrap();
        crate::search::seed_vectors_for_test(
            &store,
            &root_b,
            &[(b_top.as_path(), blend_vec(0, 1, 0.92), Vec::new())],
        )
        .unwrap();

        let cached_a = super::super::slab_cache::get_or_load(&store, profile, &root_a).unwrap();
        let cached_b = super::super::slab_cache::get_or_load(&store, profile, &root_b).unwrap();

        let all = MultiRootVectors::load(
            &store,
            profile,
            vec![
                (root_a.clone(), root_a.clone()),
                (root_b.clone(), root_b.clone()),
            ],
        )
        .unwrap();
        assert!(Arc::ptr_eq(&all.slabs[0].slab, &cached_a));
        assert!(Arc::ptr_eq(&all.slabs[1].slab, &cached_b));
        assert!(all.overlay.is_empty());
        assert_eq!(all.indexed_count(KindFilter::All), 3);

        let q = Query {
            text: "q".into(),
            ..Query::default()
        };
        let ranked_all: Vec<_> = all
            .rank_text(&unit_vec(0), &q)
            .into_iter()
            .map(|h| h.path)
            .collect();
        assert_eq!(
            ranked_all,
            vec![a_skip.clone(), b_top.clone(), a_keep.clone()]
        );

        let scoped =
            MultiRootVectors::load(&store, profile, vec![(root_a.clone(), root_a.join("keep"))])
                .unwrap();
        assert!(Arc::ptr_eq(&scoped.slabs[0].slab, &cached_a));
        assert_eq!(scoped.indexed_count(KindFilter::All), 1);
        let ranked_scoped: Vec<_> = scoped
            .rank_text(&unit_vec(0), &q)
            .into_iter()
            .map(|h| h.path)
            .collect();
        assert_eq!(ranked_scoped, vec![a_keep.clone()]);

        let mut live = all;
        let fresh = root_b.join("c.txt");
        std::fs::write(&fresh, "new").unwrap();
        let entry = Entry {
            hit: Hit {
                path: fresh.clone(),
                kind: MediaKind::Text,
                size: 3,
                modified: 42,
                provenance: MatchProvenance::default(),
                snippet: None,
                span: None,
            },
            vectors: unit_f16(0),
            spans: Vec::new(),
        };
        super::super::slab_cache::record_commits(
            &store,
            profile,
            &root_b,
            std::slice::from_ref(&entry),
        );
        live.include(vec![entry]);
        assert!(live.overlay.is_empty());
        assert_eq!(live.indexed_count(KindFilter::All), 4);
        assert!(live.remove_paths(std::slice::from_ref(&fresh)));
    }

    #[test]
    fn multi_root_vectors_overlay_shadows_stale_slab_without_double_counting() {
        let tmp = tempfile::tempdir().unwrap();
        let store = tmp.path().join("store");
        let root = explorer::canonical(tmp.path()).unwrap().join("a");
        std::fs::create_dir_all(&root).unwrap();
        let file = root.join("one.txt");
        std::fs::write(&file, "one").unwrap();
        let profile = super::super::resolve_profile(Some(&store), None);
        let mut idx = Index::open(&store, profile, &root).unwrap();
        idx.vectors(&file, |_| Ok(unit_vec(0))).unwrap();
        drop(idx);

        let mut live = MultiRootVectors::load(&store, profile, vec![(root.clone(), root)]).unwrap();
        assert_eq!(live.indexed_count(KindFilter::All), 1);
        let shadow = Entry {
            hit: Hit {
                path: file.clone(),
                kind: MediaKind::Text,
                size: 99,
                modified: 999,
                provenance: MatchProvenance::default(),
                snippet: None,
                span: None,
            },
            vectors: unit_f16(1),
            spans: Vec::new(),
        };
        live.include(vec![shadow]);
        assert_eq!(live.indexed_count(KindFilter::All), 1);
        let q = Query {
            text: "q".into(),
            ..Query::default()
        };
        assert!(
            !live
                .rank_text(&unit_vec(0), &q)
                .iter()
                .any(|h| h.path == file)
        );
    }

    #[test]
    fn overlay_shadowing_top_slab_candidates_still_returns_next_unshadowed_matches() {
        let tmp = tempfile::tempdir().unwrap();
        let store = tmp.path().join("store");
        let root = explorer::canonical(tmp.path()).unwrap().join("a");
        std::fs::create_dir_all(&root).unwrap();
        let top_a = root.join("a.txt");
        let top_b = root.join("b.txt");
        let fallback_c = root.join("c.txt");
        std::fs::write(&top_a, "a").unwrap();
        std::fs::write(&top_b, "b").unwrap();
        std::fs::write(&fallback_c, "c").unwrap();
        let profile = super::super::resolve_profile(Some(&store), None);
        let mut idx = Index::open(&store, profile, &root).unwrap();
        idx.vectors(&top_a, |_| Ok(unit_vec(0))).unwrap();
        idx.vectors(&top_b, |_| {
            let mut v = vec![0.0_f32; WIDTH];
            v[0] = 0.95;
            v[2] = (1.0_f32 - 0.95 * 0.95).sqrt();
            Ok(v)
        })
        .unwrap();
        idx.vectors(&fallback_c, |_| {
            let mut v = vec![0.0_f32; WIDTH];
            v[0] = 0.85;
            v[3] = (1.0_f32 - 0.85 * 0.85).sqrt();
            Ok(v)
        })
        .unwrap();
        drop(idx);

        let mut live = MultiRootVectors::load(&store, profile, vec![(root.clone(), root)]).unwrap();
        let shadow = |path: &PathBuf| Entry {
            hit: Hit {
                path: path.clone(),
                kind: MediaKind::Text,
                size: 50,
                modified: 500,
                provenance: MatchProvenance::default(),
                snippet: None,
                span: None,
            },
            vectors: unit_f16(1),
            spans: Vec::new(),
        };
        live.include(vec![shadow(&top_a), shadow(&top_b)]);

        let filter = FileFilter::new(KindFilter::All, SearchOptions::default());
        let semantic_hits = live.rank_semantic(&unit_vec(0), filter, 0.2, 1);
        assert_eq!(semantic_hits.len(), 1);
        assert_eq!(semantic_hits[0].path, fallback_c);

        let similar_hits = live.rank_similar_excluding(&unit_vec(0), &[], filter, 0.2, 1);
        assert_eq!(similar_hits.len(), 1);
        assert_eq!(similar_hits[0].path, fallback_c);
    }

    #[test]
    fn image_prompt_fts_works_under_kind_filter_images() {
        let tmp = tempfile::tempdir().unwrap();
        let root = explorer::canonical(tmp.path()).unwrap();
        let store = tmp.path().join("store");
        let profile = super::super::resolve_profile(Some(&store), None);
        let img = root.join("render.png");
        let mut base = Vec::new();
        image::RgbImage::from_pixel(4, 4, image::Rgb([10, 20, 30]))
            .write_to(
                &mut std::io::Cursor::new(&mut base),
                image::ImageFormat::Png,
            )
            .unwrap();
        let iend_pos = base.len() - 12;
        let payload = b"parameters\0iridescent dragon citadel\nSteps: 20, Sampler: Euler";
        let mut out = Vec::new();
        out.extend_from_slice(&base[..iend_pos]);
        out.extend_from_slice(&u32::try_from(payload.len()).unwrap().to_be_bytes());
        out.extend_from_slice(b"tEXt");
        out.extend_from_slice(payload);
        out.extend_from_slice(&0_u32.to_be_bytes());
        out.extend_from_slice(&base[iend_pos..]);
        std::fs::write(&img, &out).unwrap();

        let mut idx = Index::open(&store, profile, &root).unwrap();
        idx.index_media_metadata_only(&img, MediaKind::Image)
            .unwrap();
        drop(idx);

        let tree = explorer::scan(
            &root,
            explorer::ScanOptions::default(),
            &AtomicBool::new(false),
        )
        .unwrap();
        let query = Query {
            text: "iridescent dragon".into(),
            kind: KindFilter::Images,
            ..Query::default()
        };
        let (_, fts_hits, fused) = phase1_lexical(
            Some(&store),
            profile,
            std::slice::from_ref(&root),
            &SearchScope::AllFolders,
            Some(&tree),
            &query,
        )
        .unwrap();
        assert_eq!(fts_hits.len(), 1);
        assert_eq!(fts_hits[0].hit.path, img);
        assert_eq!(fused.len(), 1);
        assert_eq!(fused[0].path, img);
    }

    #[test]
    fn an_open_search_drops_what_a_pass_removed_after_an_interrupted_one() {
        let dir = tempfile::tempdir().unwrap();
        let root = explorer::canonical(dir.path()).unwrap();
        let store = tempfile::tempdir().unwrap();
        let store = store.path();
        let [kept, dropped, late] = ["kept.txt", "dropped.txt", "late.txt"].map(|name| {
            let path = root.join(name);
            std::fs::write(&path, name).unwrap();
            path
        });
        let query = Query {
            text: "sunset".into(),
            ..Query::default()
        };
        let mut session = session_with_model(store, &query);
        let profile = session.settings.profile;
        let index = |files: &[&PathBuf]| {
            let mut db = Index::open(store, profile, &root).unwrap();
            for file in files {
                db.vectors(file, |_| Ok(unit_vec(0))).unwrap();
            }
            db
        };
        drop(index(&[&kept, &dropped]));
        session.scopes = vec![(root.clone(), root.clone())];
        session.vectors =
            Some(MultiRootVectors::load(store, profile, session.scopes.clone()).unwrap());

        drop(index(&[&late]));
        super::super::slab_cache::record_pass_began(store, profile, &root);
        let removed = index(&[&kept, &late]).reconcile().unwrap();
        assert_eq!(removed, [dropped]);
        super::super::slab_cache::record_pruned(store, profile, &root, &removed);

        let (_tx, rx) = std::sync::mpsc::channel();
        let pruned = Read::Reconciled(ReconcileDelta::Pruned(removed));
        session
            .apply_commands(pruned, &rx, &mut query.clone())
            .unwrap();
        let ranked = session.vectors.unwrap().rank_text(&unit_vec(0), &query);
        let mut paths: Vec<_> = ranked.into_iter().map(|hit| hit.path).collect();
        paths.sort();
        assert_eq!(paths, [kept, late]);
    }
}

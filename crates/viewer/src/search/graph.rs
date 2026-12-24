//! Pure-Rust semantic graph, perceptual near-duplicate detection, and
//! deterministic unsupervised topic clustering over cached `VectorSlab`
//! centroids (`STR-66`).
//!
//! Zero `unsafe` code, zero UI dependencies, and 100% deterministic across
//! runs and platforms. Powers:
//! - Warm SQLite `neighbors` top-k lookup for the Stage Related rail (`STR-65`)
//! - Perceptual Near-Duplicates cleanup in Storage view (`STR-67`)
//! - Similarity stacks, topic grouping, and By Topic Storage treemap (`STR-68`)
//! - Phase 3 2D Semantic Atlas kNN adjacency & cluster coordinates (`STR-69`)

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::PoisonError;

use anyhow::Result;

use super::encoder::WIDTH;
use super::fts;
use super::index;
use super::pack::ModelProfile;
use super::results::MediaKind;
use super::slab::{BINARY_FUNNEL_THRESHOLD, BinaryCode, CentroidItem};
use super::slab_cache;

const PARALLEL_WORK_MIN: usize = 256;
const DUPLICATE_LSH_MIN: usize = 4_096;
const LSH_BANDS: usize = 25;
const LSH_BITS: usize = 10;
const LSH_BUCKETS: usize = 1 << LSH_BITS;
const LSH_MASK: u64 = (LSH_BUCKETS as u64) - 1;
pub(crate) const INCREMENTAL_NEIGHBOR_MAX: usize = 128;

fn graph_worker_count(work_items: usize) -> usize {
    if work_items < PARALLEL_WORK_MIN {
        return 1;
    }
    let cores = std::thread::available_parallelism().map_or(2, NonZeroUsize::get);
    cores.clamp(1, 12).min(work_items / 64).max(1)
}

/// Default top-k neighbors persisted per indexed file in SQLite `neighbors`.
pub(crate) const DEFAULT_KNN_K: usize = 16;

/// Minimum cosine similarity required for an edge to enter the kNN graph.
pub(crate) const DEFAULT_KNN_MIN_SCORE: f32 = 0.35;

/// Shortlist width when using 256-bit binary Hamming prefilter for large graphs.
const GRAPH_SHORTLIST: usize = 256;

/// Sensitivity presets for perceptual near-duplicate clustering (`STR-67`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum DuplicateSensitivity {
    /// Strict perceptual match (`>= 0.97` cosine): nearly identical frames/renders.
    Strict,
    /// Balanced perceptual match (`>= 0.94` cosine): bursts, crops, format re-encodes.
    #[default]
    Balanced,
    /// Broad perceptual match (`>= 0.90` cosine): closely related takes/variants.
    Broad,
}

impl DuplicateSensitivity {
    pub(crate) const fn threshold(self) -> f32 {
        match self {
            Self::Strict => 0.97,
            Self::Balanced => 0.94,
            Self::Broad => 0.90,
        }
    }

    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::Strict => "Strict 97%",
            Self::Balanced => "Balanced 94%",
            Self::Broad => "Broad 90%",
        }
    }
}

/// One directed weighted neighbor edge in the semantic kNN graph.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct NeighborEdge {
    pub dst: PathBuf,
    pub score: f32,
}

/// Complete sparse kNN adjacency list keyed by canonical source file path.
#[derive(Clone, Debug, Default)]
pub(crate) struct NeighborGraph {
    pub edges: HashMap<PathBuf, Vec<NeighborEdge>>,
}

/// One file inside a detected perceptual near-duplicate group.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct DuplicateMember {
    pub path: PathBuf,
    pub size: u64,
    pub similarity_to_keeper: f32,
    pub is_keeper: bool,
    /// Near enough to the keeper itself to go in its favour. A file can be in
    /// the group without: it is like another member, not like the keeper.
    pub is_redundant: bool,
}

/// One perceptual near-duplicate cluster with an automatically recommended
/// keeper, and the bytes its redundant members take.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct DuplicateGroup {
    pub id: usize,
    pub keeper: DuplicateMember,
    pub members: Vec<DuplicateMember>,
    pub avg_similarity: f32,
    pub reclaimable_bytes: u64,
}

impl DuplicateGroup {
    /// The members the keeper stands for, which can be deleted.
    pub(crate) fn redundant(&self) -> impl Iterator<Item = &DuplicateMember> {
        self.members.iter().filter(|member| member.is_redundant)
    }
}

/// One file assigned to a semantic topic cluster.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct TopicFile {
    pub path: PathBuf,
    pub size: u64,
    pub similarity: f32,
}

/// One deterministic unsupervised semantic topic cluster with zero-LLM label.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct TopicCluster {
    pub id: usize,
    pub label: String,
    pub total_bytes: u64,
    pub files: Vec<TopicFile>,
}

/// Complete Phase 3 Semantic Atlas data snapshot for one root (`STR-69`):
/// per-file L2-normalized centroids, and any persisted 2D Atlas projection
/// coordinates from SQLite `atlas_coords`.
#[derive(Clone, Debug, Default)]
pub(crate) struct AtlasSeedData {
    pub items: Vec<CentroidItem>,
    pub coords: Vec<index::AtlasCoord>,
}

/// Loads centroids (from the shared resident `VectorSlab`) and any persisted
/// 2D Atlas coordinates for `(root, scope)`.
pub(crate) fn load_atlas_seed_data(
    store: &Path,
    profile: ModelProfile,
    root: &Path,
    scope: &Path,
) -> Result<AtlasSeedData> {
    let slab = slab_cache::get_or_load(store, profile, root)?;
    let items = {
        let guard = slab.read().unwrap_or_else(PoisonError::into_inner);
        if scope.starts_with(root) && scope != root {
            guard.centroid_items_in_scope(scope)
        } else {
            guard.centroid_items()
        }
    };
    let coords = index::read_atlas_coords(store, profile, root, scope)?;
    Ok(AtlasSeedData { items, coords })
}

/// Persists computed 2D Semantic Atlas coordinates and cluster IDs into
/// `root`'s SQLite `atlas_coords` table under `scope` (`STR-69`, `STR-103`).
pub(crate) fn save_atlas_coords(
    store: &Path,
    profile: ModelProfile,
    root: &Path,
    scope: &Path,
    coords: &[index::AtlasCoord],
) -> Result<()> {
    index::write_atlas_coords(store, profile, root, scope, coords)
}

/// Loads all indexed centroids under `scope` across matching open `roots` into
/// a sorted list of [`CentroidItem`]s directly from the shared resident slab cache.
pub(crate) fn load_scope_centroids(
    store: &Path,
    profile: ModelProfile,
    roots: &[PathBuf],
    scope: &Path,
) -> Result<Vec<CentroidItem>> {
    slab_cache::centroids_for_scope(store, profile, roots, scope)
}

/// Maximum indexed files in a root for eager all-pairs SQLite `neighbors` table
/// precomputation at the end of background indexing. Larger libraries (e.g.
/// 100K+ media archives) compute Related neighbors dynamically on `VectorSlab`.
pub(crate) const MAX_EAGER_GRAPH_FILES: usize = 8_000;

/// Rebuilds and persists the top-`DEFAULT_KNN_K` kNN neighbor graph for `root`
/// into its SQLite `neighbors` table, returning how many source nodes were
/// written. Skips cleanly on cancellation or huge roots above [`MAX_EAGER_GRAPH_FILES`].
pub(crate) fn refresh_root_neighbors(
    store: &Path,
    profile: ModelProfile,
    root: &Path,
    cancel: &std::sync::atomic::AtomicBool,
) -> Result<usize> {
    if cancel.load(std::sync::atomic::Ordering::Relaxed) {
        return Ok(0);
    }
    let slab = slab_cache::get_or_load(store, profile, root)?;
    let items = {
        let guard = slab.read().unwrap_or_else(PoisonError::into_inner);
        if guard.is_empty() || guard.len() > MAX_EAGER_GRAPH_FILES {
            return Ok(0);
        }
        guard.centroid_items()
    };
    let graph = build_knn_graph_with_cancel(&items, DEFAULT_KNN_K, DEFAULT_KNN_MIN_SCORE, cancel);
    if cancel.load(std::sync::atomic::Ordering::Relaxed) {
        return Ok(0);
    }
    let rows: Vec<(PathBuf, Vec<(PathBuf, f32)>)> = graph
        .edges
        .into_iter()
        .map(|(src, edges)| {
            let pairs = edges.into_iter().map(|e| (e.dst, e.score)).collect();
            (src, pairs)
        })
        .collect();
    let count = rows.len();
    index::write_neighbors(store, profile, root, &rows)?;
    Ok(count)
}

pub(crate) fn update_root_neighbors_incremental(
    store: &Path,
    profile: ModelProfile,
    root: &Path,
    changed_paths: &[PathBuf],
    cancel: &std::sync::atomic::AtomicBool,
) -> Result<usize> {
    if cancel.load(std::sync::atomic::Ordering::Relaxed) {
        return Ok(0);
    }
    let slab = slab_cache::get_or_load(store, profile, root)?;
    let items = {
        let guard = slab.read().unwrap_or_else(PoisonError::into_inner);
        if guard.len() < 2 || guard.len() > MAX_EAGER_GRAPH_FILES {
            return Ok(0);
        }
        guard.centroid_items()
    };
    let existing = index::neighbor_source_count(store, profile, root)?;
    let can_incremental = !changed_paths.is_empty()
        && changed_paths.len() <= INCREMENTAL_NEIGHBOR_MAX
        && existing >= items.len().saturating_sub(changed_paths.len()) / 2
        && existing > 0;
    if !can_incremental {
        return refresh_root_neighbors(store, profile, root, cancel);
    }

    let changed_set: HashSet<&Path> = changed_paths.iter().map(PathBuf::as_path).collect();
    let mut dirty_indices: HashSet<usize> = HashSet::new();
    let mut changed_indices = Vec::new();
    for (idx, item) in items.iter().enumerate() {
        if changed_set.contains(item.path.as_path()) {
            dirty_indices.insert(idx);
            changed_indices.push(idx);
        }
    }
    if changed_indices.is_empty() {
        return refresh_root_neighbors(store, profile, root, cancel);
    }
    for &c_idx in &changed_indices {
        let vc = &items[c_idx].centroid;
        for (j, other) in items.iter().enumerate() {
            if j != c_idx && dot_f32(vc, &other.centroid) >= DEFAULT_KNN_MIN_SCORE {
                dirty_indices.insert(j);
            }
        }
    }
    if dirty_indices.len() * 2 >= items.len() {
        return refresh_root_neighbors(store, profile, root, cancel);
    }

    let mut targets: Vec<usize> = dirty_indices.into_iter().collect();
    targets.sort_unstable();
    let use_funnel = items.len() >= BINARY_FUNNEL_THRESHOLD;
    let codes: Vec<BinaryCode> = if use_funnel {
        items
            .iter()
            .map(|item| BinaryCode::from_f32(&item.centroid))
            .collect()
    } else {
        Vec::new()
    };
    let shortlist_k = GRAPH_SHORTLIST
        .max(DEFAULT_KNN_K * 8)
        .min(items.len().saturating_sub(1));
    let mut rows = Vec::with_capacity(targets.len());
    for i in targets {
        if cancel.load(std::sync::atomic::Ordering::Relaxed) {
            return Ok(0);
        }
        let edges = compute_node_neighbors(
            i,
            &items,
            &codes,
            use_funnel,
            shortlist_k,
            DEFAULT_KNN_K,
            DEFAULT_KNN_MIN_SCORE,
        );
        let pairs = edges.into_iter().map(|e| (e.dst, e.score)).collect();
        rows.push((items[i].path.clone(), pairs));
    }
    let count = rows.len();
    index::write_neighbors(store, profile, root, &rows)?;
    Ok(count)
}

fn compute_node_neighbors(
    i: usize,
    items: &[CentroidItem],
    codes: &[BinaryCode],
    use_funnel: bool,
    shortlist_k: usize,
    k: usize,
    min_score: f32,
) -> Vec<NeighborEdge> {
    let src = &items[i];
    let mut scored: Vec<(f32, usize)> = if use_funnel {
        let q_code = codes[i];
        let mut hamming: Vec<(u32, usize)> = codes
            .iter()
            .enumerate()
            .filter(|&(j, _)| j != i)
            .map(|(j, c)| (q_code.hamming_distance(*c), j))
            .collect();
        if hamming.len() > shortlist_k {
            hamming.select_nth_unstable_by_key(shortlist_k, |&(d, j)| (d, j));
            hamming.truncate(shortlist_k);
        }
        hamming
            .into_iter()
            .filter_map(|(_, j)| {
                let s = dot_f32(&src.centroid, &items[j].centroid);
                (s >= min_score).then_some((s, j))
            })
            .collect()
    } else {
        items
            .iter()
            .enumerate()
            .filter(|&(j, _)| j != i)
            .filter_map(|(j, dst)| {
                let s = dot_f32(&src.centroid, &dst.centroid);
                (s >= min_score).then_some((s, j))
            })
            .collect()
    };

    scored.sort_by(|a, b| {
        b.0.total_cmp(&a.0)
            .then_with(|| items[a.1].path.cmp(&items[b.1].path))
    });
    scored.truncate(k);
    scored
        .into_iter()
        .map(|(score, j)| NeighborEdge {
            dst: items[j].path.clone(),
            score,
        })
        .collect()
}

/// Builds a deterministic top-`k` semantic kNN graph over `items` (excluding
/// self-loops and edges below `min_score`). Uses a 256-bit binary Hamming
/// shortlist when `items.len() >= BINARY_FUNNEL_THRESHOLD` and parallelizes
/// cleanly across cores via `std::thread::scope` (`STR-103`).
pub(crate) fn build_knn_graph_with_cancel(
    items: &[CentroidItem],
    k: usize,
    min_score: f32,
    cancel: &std::sync::atomic::AtomicBool,
) -> NeighborGraph {
    let n = items.len();
    if n < 2 || k == 0 {
        return NeighborGraph::default();
    }
    let use_funnel = n >= BINARY_FUNNEL_THRESHOLD;
    let codes: Vec<BinaryCode> = if use_funnel {
        items
            .iter()
            .map(|item| BinaryCode::from_f32(&item.centroid))
            .collect()
    } else {
        Vec::new()
    };
    let shortlist_k = GRAPH_SHORTLIST.max(k * 8).min(n.saturating_sub(1));
    let workers = graph_worker_count(n);
    if workers <= 1 {
        let mut edges = HashMap::with_capacity(n);
        for (i, src) in items.iter().enumerate() {
            if i % 64 == 0 && cancel.load(std::sync::atomic::Ordering::Relaxed) {
                return NeighborGraph::default();
            }
            let list =
                compute_node_neighbors(i, items, &codes, use_funnel, shortlist_k, k, min_score);
            edges.insert(src.path.clone(), list);
        }
        return NeighborGraph { edges };
    }

    let chunk_size = n.div_ceil(workers);
    let mut parts: Vec<Vec<(usize, Vec<NeighborEdge>)>> = Vec::with_capacity(workers);
    std::thread::scope(|scope| {
        let mut handles = Vec::with_capacity(workers);
        for w in 0..workers {
            let start = w * chunk_size;
            let end = (start + chunk_size).min(n);
            if start >= end {
                continue;
            }
            let codes_ref = &codes;
            handles.push(scope.spawn(move || {
                let mut local = Vec::with_capacity(end - start);
                for i in start..end {
                    if (i - start).is_multiple_of(32)
                        && cancel.load(std::sync::atomic::Ordering::Relaxed)
                    {
                        return Vec::new();
                    }
                    let list = compute_node_neighbors(
                        i,
                        items,
                        codes_ref,
                        use_funnel,
                        shortlist_k,
                        k,
                        min_score,
                    );
                    local.push((i, list));
                }
                local
            }));
        }
        for handle in handles {
            if let Ok(part) = handle.join() {
                parts.push(part);
            }
        }
    });
    if cancel.load(std::sync::atomic::Ordering::Relaxed) {
        return NeighborGraph::default();
    }
    let mut edges = HashMap::with_capacity(n);
    for part in parts {
        for (i, list) in part {
            edges.insert(items[i].path.clone(), list);
        }
    }
    NeighborGraph { edges }
}

/// Detects perceptual near-duplicate groups among same-modality files whose
/// centroid cosine similarity meets or exceeds `min_similarity`.
pub(crate) fn detect_near_duplicates(
    items: &[CentroidItem],
    min_similarity: f32,
) -> Vec<DuplicateGroup> {
    let n = items.len();
    if n < 2 {
        return Vec::new();
    }
    let threshold = min_similarity.clamp(0.5, 1.0);
    let mut by_kind: [Vec<usize>; 4] = [Vec::new(), Vec::new(), Vec::new(), Vec::new()];
    for (idx, item) in items.iter().enumerate() {
        by_kind[item.kind.as_index()].push(idx);
    }

    let mut groups: Vec<DuplicateGroup> = Vec::new();
    for indices in by_kind {
        if indices.len() < 2 {
            continue;
        }
        collect_kind_duplicates(items, &indices, threshold, &mut groups);
    }

    groups.sort_by(|a, b| {
        b.reclaimable_bytes
            .cmp(&a.reclaimable_bytes)
            .then_with(|| b.members.len().cmp(&a.members.len()))
            .then_with(|| a.keeper.path.cmp(&b.keeper.path))
    });
    for (id, group) in groups.iter_mut().enumerate() {
        group.id = id;
    }
    groups
}

#[inline]
fn lsh_band_key(code: BinaryCode, band: usize) -> usize {
    let bit_pos = band * LSH_BITS;
    let word_idx = bit_pos / 64;
    let shift = bit_pos % 64;
    let low = code.0[word_idx] >> shift;
    let combined = if shift + LSH_BITS <= 64 {
        low
    } else {
        low | (code.0[word_idx + 1] << (64 - shift))
    };
    usize::try_from(combined & LSH_MASK).unwrap_or(0)
}

fn find_duplicate_pairs_exact(
    items: &[CentroidItem],
    indices: &[usize],
    codes: &[BinaryCode],
    use_funnel: bool,
    threshold: f32,
) -> Vec<(usize, usize)> {
    let m = indices.len();
    let max_hamming = 72_u32;
    let workers = graph_worker_count(m);
    if workers <= 1 {
        let mut pairs = Vec::new();
        for a in 0..m {
            let va = &items[indices[a]].centroid;
            for b in (a + 1)..m {
                if use_funnel && codes[a].hamming_distance(codes[b]) > max_hamming {
                    continue;
                }
                if dot_f32(va, &items[indices[b]].centroid) >= threshold {
                    pairs.push((a, b));
                }
            }
        }
        return pairs;
    }

    // Strided round-robin rows keep triangle work evenly balanced across threads.
    let mut all_pairs = Vec::new();
    std::thread::scope(|scope| {
        let mut handles = Vec::with_capacity(workers);
        for w in 0..workers {
            handles.push(scope.spawn(move || {
                let mut local = Vec::new();
                let mut a = w;
                while a < m {
                    let va = &items[indices[a]].centroid;
                    for b in (a + 1)..m {
                        if use_funnel && codes[a].hamming_distance(codes[b]) > max_hamming {
                            continue;
                        }
                        if dot_f32(va, &items[indices[b]].centroid) >= threshold {
                            local.push((a, b));
                        }
                    }
                    a += workers;
                }
                local
            }));
        }
        for handle in handles {
            if let Ok(local) = handle.join() {
                all_pairs.extend(local);
            }
        }
    });
    all_pairs
}

fn find_duplicate_pairs_lsh(
    items: &[CentroidItem],
    indices: &[usize],
    codes: &[BinaryCode],
    threshold: f32,
) -> Vec<(usize, usize)> {
    let m = indices.len();
    let max_hamming = 72_u32;
    let mut tables: Vec<Vec<Vec<u32>>> = (0..LSH_BANDS)
        .map(|_| vec![Vec::new(); LSH_BUCKETS])
        .collect();
    for (local, &code) in codes.iter().enumerate() {
        let tag = u32::try_from(local).expect("duplicate cluster index fits u32");
        for (band, table) in tables.iter_mut().enumerate() {
            table[lsh_band_key(code, band)].push(tag);
        }
    }

    let workers = graph_worker_count(m);
    let tables_ref = &tables;
    let mut all_pairs = Vec::new();
    std::thread::scope(|scope| {
        let mut handles = Vec::with_capacity(workers);
        for w in 0..workers {
            handles.push(scope.spawn(move || {
                let mut local_pairs = Vec::new();
                let mut seen_epoch = vec![0_u32; m];
                let mut epoch = 0_u32;
                let mut a = w;
                while a < m {
                    epoch = epoch.wrapping_add(1);
                    if epoch == 0 {
                        seen_epoch.fill(0);
                        epoch = 1;
                    }
                    let ca = codes[a];
                    let va = &items[indices[a]].centroid;
                    for (band, table) in tables_ref.iter().enumerate() {
                        for &b_u32 in &table[lsh_band_key(ca, band)] {
                            let b = b_u32 as usize;
                            if b <= a || seen_epoch[b] == epoch {
                                continue;
                            }
                            seen_epoch[b] = epoch;
                            if ca.hamming_distance(codes[b]) > max_hamming {
                                continue;
                            }
                            if dot_f32(va, &items[indices[b]].centroid) >= threshold {
                                local_pairs.push((a, b));
                            }
                        }
                    }
                    a += workers;
                }
                local_pairs
            }));
        }
        for handle in handles {
            if let Ok(local) = handle.join() {
                all_pairs.extend(local);
            }
        }
    });
    all_pairs
}

fn collect_kind_duplicates(
    items: &[CentroidItem],
    indices: &[usize],
    threshold: f32,
    out: &mut Vec<DuplicateGroup>,
) {
    let m = indices.len();
    let mut uf = UnionFind::new(m);
    let use_funnel = m >= BINARY_FUNNEL_THRESHOLD || m >= DUPLICATE_LSH_MIN;
    let codes: Vec<BinaryCode> = if use_funnel {
        indices
            .iter()
            .map(|&idx| BinaryCode::from_f32(&items[idx].centroid))
            .collect()
    } else {
        Vec::new()
    };

    let pairs = if m >= DUPLICATE_LSH_MIN {
        find_duplicate_pairs_lsh(items, indices, &codes, threshold)
    } else {
        find_duplicate_pairs_exact(items, indices, &codes, use_funnel, threshold)
    };
    for (a, b) in pairs {
        uf.union(a, b);
    }

    let mut buckets: HashMap<usize, Vec<usize>> = HashMap::new();
    for (local, &item_idx) in indices.iter().enumerate() {
        buckets.entry(uf.find(local)).or_default().push(item_idx);
    }

    for comp in buckets.into_values() {
        if comp.len() < 2 {
            continue;
        }
        let keeper_idx = *comp
            .iter()
            .max_by(|&&a, &&b| compare_keeper_quality(&items[a], &items[b]))
            .expect("non-empty duplicate component");
        let keeper_item = &items[keeper_idx];
        let mut members: Vec<DuplicateMember> = comp
            .iter()
            .map(|&idx| {
                let item = &items[idx];
                let is_keeper = idx == keeper_idx;
                let sim = if is_keeper {
                    1.0
                } else {
                    dot_f32(&keeper_item.centroid, &item.centroid).clamp(0.0, 1.0)
                };
                DuplicateMember {
                    path: item.path.clone(),
                    size: item.size,
                    similarity_to_keeper: sim,
                    is_keeper,
                    is_redundant: !is_keeper && sim >= threshold,
                }
            })
            .collect();
        members.sort_by(|a, b| {
            b.is_keeper
                .cmp(&a.is_keeper)
                .then_with(|| b.similarity_to_keeper.total_cmp(&a.similarity_to_keeper))
                .then_with(|| b.size.cmp(&a.size))
                .then_with(|| a.path.cmp(&b.path))
        });

        let mut reclaimable = 0_u64;
        let mut sim_sum = 0.0_f32;
        let mut non_keepers = 0_usize;
        for m in &members {
            if m.is_redundant {
                reclaimable = reclaimable.saturating_add(m.size);
            }
            if !m.is_keeper {
                sim_sum += m.similarity_to_keeper;
                non_keepers += 1;
            }
        }
        #[expect(clippy::cast_precision_loss, reason = "group member count fits f32")]
        let avg_similarity = if non_keepers > 0 {
            sim_sum / non_keepers as f32
        } else {
            1.0
        };
        let keeper = members[0].clone();
        out.push(DuplicateGroup {
            id: 0,
            keeper,
            members,
            avg_similarity,
            reclaimable_bytes: reclaimable,
        });
    }
}

/// Deterministic keeper preference: higher-fidelity format tier > larger size >
/// newer modification timestamp > shorter/lexicographically earlier path.
fn compare_keeper_quality(a: &CentroidItem, b: &CentroidItem) -> Ordering {
    format_quality_tier(&a.path, a.kind)
        .cmp(&format_quality_tier(&b.path, b.kind))
        .then_with(|| a.size.cmp(&b.size))
        .then_with(|| a.modified.cmp(&b.modified))
        .then_with(|| b.path.as_os_str().len().cmp(&a.path.as_os_str().len()))
        .then_with(|| b.path.cmp(&a.path))
}

fn format_quality_tier(path: &Path, kind: MediaKind) -> u8 {
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .map(str::to_lowercase);
    let ext = ext.as_deref().unwrap_or("");
    match kind {
        MediaKind::Image => match ext {
            "dng" | "raw" | "cr2" | "nef" | "arw" | "tif" | "tiff" | "exr" => 3,
            "png" | "svg" | "bmp" => 2,
            "webp" | "heic" | "avif" => 1,
            _ => 0,
        },
        MediaKind::Audio => match ext {
            "wav" | "aif" | "aiff" | "flac" | "alac" => 2,
            "m4a" | "aac" | "opus" => 1,
            _ => 0,
        },
        MediaKind::Video => match ext {
            "mov" | "mkv" | "prores" => 2,
            "mp4" | "webm" => 1,
            _ => 0,
        },
        MediaKind::Text => 0,
    }
}

/// Partitions `items` into deterministic unsupervised semantic topic clusters
/// via spherical k-means++ and synthesizes zero-LLM human-readable topic labels.
pub(crate) fn cluster_topics(
    items: &[CentroidItem],
    max_clusters: Option<usize>,
) -> Vec<TopicCluster> {
    let n = items.len();
    if n == 0 {
        return Vec::new();
    }
    let k = max_clusters
        .unwrap_or_else(|| default_cluster_count(n))
        .clamp(1, n);
    if k == 1 {
        let centroid = mean_centroid(items.iter().map(|i| &i.centroid));
        return vec![finalize_cluster(
            0,
            items,
            &(0..n).collect::<Vec<_>>(),
            &centroid,
        )];
    }

    // Deterministic farthest-point spherical k-means++ initialization.
    let mut centroids: Vec<[f32; WIDTH]> = Vec::with_capacity(k);
    centroids.push(items[0].centroid);
    let mut max_sim = vec![-1.0_f32; n];
    for _ in 1..k {
        let last = centroids.last().expect("at least one centroid");
        let mut farthest_idx = 0usize;
        let mut lowest_sim = f32::INFINITY;
        for (i, item) in items.iter().enumerate() {
            let s = dot_f32(&item.centroid, last);
            if s > max_sim[i] {
                max_sim[i] = s;
            }
            if max_sim[i] < lowest_sim {
                lowest_sim = max_sim[i];
                farthest_idx = i;
            }
        }
        centroids.push(items[farthest_idx].centroid);
    }

    let mut assignments = vec![0usize; n];
    for _iter in 0..20 {
        let mut changed = false;
        for (i, item) in items.iter().enumerate() {
            let mut best_c = 0usize;
            let mut best_s = f32::NEG_INFINITY;
            for (c_idx, c_vec) in centroids.iter().enumerate() {
                let s = dot_f32(&item.centroid, c_vec);
                if s > best_s {
                    best_s = s;
                    best_c = c_idx;
                }
            }
            if assignments[i] != best_c {
                assignments[i] = best_c;
                changed = true;
            }
        }
        if !changed {
            break;
        }
        let mut grouped: Vec<Vec<usize>> = vec![Vec::new(); k];
        for (i, &c) in assignments.iter().enumerate() {
            grouped[c].push(i);
        }
        for (c_idx, members) in grouped.iter().enumerate() {
            if !members.is_empty() {
                centroids[c_idx] = mean_centroid(members.iter().map(|&idx| &items[idx].centroid));
            }
        }
    }

    let mut grouped: Vec<Vec<usize>> = vec![Vec::new(); k];
    for (i, &c) in assignments.iter().enumerate() {
        grouped[c].push(i);
    }
    let mut clusters: Vec<TopicCluster> = grouped
        .into_iter()
        .enumerate()
        .filter(|(_, members)| !members.is_empty())
        .map(|(c_idx, members)| finalize_cluster(c_idx, items, &members, &centroids[c_idx]))
        .collect();

    clusters.sort_by(|a, b| {
        b.total_bytes
            .cmp(&a.total_bytes)
            .then_with(|| b.files.len().cmp(&a.files.len()))
            .then_with(|| a.label.cmp(&b.label))
    });
    for (id, cluster) in clusters.iter_mut().enumerate() {
        cluster.id = id;
    }
    // In the order they are shown.
    disambiguate_labels(&mut clusters);
    clusters
}

#[expect(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "sqrt heuristic maps file count cleanly to 2..=12 clusters"
)]
fn default_cluster_count(n: usize) -> usize {
    if n <= 3 {
        return 1;
    }
    ((n as f32).sqrt().round() as usize).clamp(2, 12).min(n)
}

fn finalize_cluster(
    id: usize,
    items: &[CentroidItem],
    member_indices: &[usize],
    centroid: &[f32; WIDTH],
) -> TopicCluster {
    let mut kind_counts = [0usize; 4];
    let mut total_bytes = 0_u64;
    let mut files = Vec::with_capacity(member_indices.len());
    let mut paths = Vec::with_capacity(member_indices.len());
    for &idx in member_indices {
        let item = &items[idx];
        kind_counts[item.kind.as_index()] += 1;
        total_bytes = total_bytes.saturating_add(item.size);
        paths.push(item.path.as_path());
        files.push(TopicFile {
            path: item.path.clone(),
            size: item.size,
            similarity: dot_f32(&item.centroid, centroid).clamp(0.0, 1.0),
        });
    }
    files.sort_by(|a, b| {
        b.similarity
            .total_cmp(&a.similarity)
            .then_with(|| a.path.cmp(&b.path))
    });
    let dominant_idx = kind_counts
        .iter()
        .enumerate()
        .max_by_key(|&(ix, &cnt)| (cnt, std::cmp::Reverse(ix)))
        .map_or(0, |(ix, _)| ix);
    let dominant_kind = match dominant_idx {
        1 => MediaKind::Image,
        2 => MediaKind::Audio,
        3 => MediaKind::Video,
        _ => MediaKind::Text,
    };
    let label = synthesize_topic_label(&paths, dominant_kind);
    TopicCluster {
        id,
        label,
        total_bytes,
        files,
    }
}

/// Synthesizes a concise 1–2 word topic label from path folder names and file
/// stems without calling any LLM.
pub(crate) fn synthesize_topic_label(paths: &[&Path], dominant_kind: MediaKind) -> String {
    const STOP: &[&str] = &[
        "img",
        "dsc",
        "pic",
        "vid",
        "mov",
        "rec",
        "aud",
        "snd",
        "doc",
        "file",
        "copy",
        "final",
        "new",
        "old",
        "tmp",
        "temp",
        "untitled",
        "screenshot",
        "screen",
        "shot",
        "capture",
        "export",
        "output",
        "assets",
        "files",
        "data",
        "src",
        "dist",
        "build",
        "var",
        "users",
        "home",
        "documents",
        "downloads",
        "desktop",
        "library",
        "the",
        "and",
        "for",
        "with",
        "from",
    ];
    let mut weights: HashMap<String, usize> = HashMap::new();
    for path in paths {
        let mut seen_in_file: HashSet<String> = HashSet::new();
        if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
            for tok in split_tokens(stem) {
                if !STOP.contains(&tok.as_str()) && seen_in_file.insert(tok.clone()) {
                    *weights.entry(tok).or_insert(0) += 2;
                }
            }
        }
        if let Some(parent) = path
            .parent()
            .and_then(Path::file_name)
            .and_then(|s| s.to_str())
        {
            for tok in split_tokens(parent) {
                if !STOP.contains(&tok.as_str()) && seen_in_file.insert(tok.clone()) {
                    *weights.entry(tok).or_insert(0) += 3;
                }
            }
        }
    }
    let mut ranked: Vec<(String, usize)> = weights.into_iter().collect();
    ranked.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    if ranked.is_empty() {
        return fallback_kind_label(dominant_kind).to_owned();
    }
    let top_weight = ranked[0].1;
    let mut words = vec![title_case(&ranked[0].0)];
    if let Some((second, w)) = ranked.get(1)
        && *w * 2 >= top_weight
    {
        words.push(title_case(second));
    }
    words.join(" ")
}

fn disambiguate_labels(clusters: &mut [TopicCluster]) {
    let mut totals: HashMap<String, usize> = HashMap::new();
    for c in clusters.iter() {
        *totals.entry(c.label.clone()).or_insert(0) += 1;
    }
    let mut seen: HashMap<String, usize> = HashMap::new();
    for c in clusters.iter_mut() {
        if totals.get(&c.label).copied().unwrap_or(0) > 1 {
            let count = seen.entry(c.label.clone()).or_insert(0);
            *count += 1;
            c.label = format!("{} {}", c.label, *count);
        }
    }
}

fn split_tokens(raw: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut prev_lower = false;
    for ch in raw.chars() {
        if fts::is_accent(ch) && !cur.is_empty() {
            cur.push(ch);
        } else if ch.is_alphanumeric() {
            if ch.is_uppercase() && prev_lower {
                push_token(&mut out, &mut cur);
            }
            cur.extend(ch.to_lowercase());
            prev_lower = ch.is_lowercase();
        } else {
            push_token(&mut out, &mut cur);
            prev_lower = false;
        }
    }
    push_token(&mut out, &mut cur);
    out
}

fn push_token(out: &mut Vec<String>, cur: &mut String) {
    // Two characters make a word where each is one, as in Chinese, and are
    // too few to mean much in an alphabet.
    let fewest = if cur.chars().any(|c| c >= '\u{2e80}') {
        2
    } else {
        3
    };
    if cur.chars().count() >= fewest && !cur.chars().all(char::is_numeric) {
        out.push(std::mem::take(cur));
    } else {
        cur.clear();
    }
}

fn title_case(word: &str) -> String {
    let mut chars = word.chars();
    let Some(first) = chars.next() else {
        return String::new();
    };
    let mut out = String::with_capacity(word.len());
    out.extend(first.to_uppercase());
    out.push_str(chars.as_str());
    out
}

const fn fallback_kind_label(kind: MediaKind) -> &'static str {
    match kind {
        MediaKind::Image => "Images",
        MediaKind::Audio => "Audio",
        MediaKind::Video => "Videos",
        MediaKind::Text => "Documents",
    }
}

fn dot_f32(a: &[f32; WIDTH], b: &[f32; WIDTH]) -> f32 {
    let mut acc = [0.0_f32; 8];
    for (ca, cb) in a.as_chunks::<8>().0.iter().zip(b.as_chunks::<8>().0) {
        for i in 0..8 {
            acc[i] = ca[i].mul_add(cb[i], acc[i]);
        }
    }
    (acc[0] + acc[1]) + (acc[2] + acc[3]) + (acc[4] + acc[5]) + (acc[6] + acc[7])
}

fn mean_centroid<'a>(vecs: impl Iterator<Item = &'a [f32; WIDTH]>) -> [f32; WIDTH] {
    let mut sum = [0.0_f32; WIDTH];
    for v in vecs {
        for (acc, &x) in sum.iter_mut().zip(v) {
            *acc += x;
        }
    }
    let norm = sum.iter().map(|&x| x * x).sum::<f32>().sqrt();
    if norm.is_finite() && norm > f32::EPSILON {
        for x in &mut sum {
            *x /= norm;
        }
    }
    sum
}

struct UnionFind {
    parent: Vec<usize>,
    rank: Vec<u8>,
}

impl UnionFind {
    fn new(n: usize) -> Self {
        Self {
            parent: (0..n).collect(),
            rank: vec![0; n],
        }
    }

    fn find(&mut self, mut x: usize) -> usize {
        while self.parent[x] != x {
            let next = self.parent[x];
            self.parent[x] = self.parent[next];
            x = next;
        }
        x
    }

    fn union(&mut self, a: usize, b: usize) {
        let ra = self.find(a);
        let rb = self.find(b);
        if ra == rb {
            return;
        }
        match self.rank[ra].cmp(&self.rank[rb]) {
            Ordering::Less => self.parent[ra] = rb,
            Ordering::Greater => self.parent[rb] = ra,
            Ordering::Equal => {
                self.parent[rb] = ra;
                self.rank[ra] = self.rank[ra].saturating_add(1);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unit_axis(axis: usize, jitter_axis: usize, jitter: f32) -> [f32; WIDTH] {
        let mut v = [0.0_f32; WIDTH];
        v[axis % WIDTH] = 1.0;
        v[jitter_axis % WIDTH] += jitter;
        let norm = v.iter().map(|&x| x * x).sum::<f32>().sqrt();
        for x in &mut v {
            *x /= norm;
        }
        v
    }

    fn make_item(path: &str, kind: MediaKind, size: u64, centroid: &[f32; WIDTH]) -> CentroidItem {
        CentroidItem {
            path: PathBuf::from(path),
            kind,
            size,
            modified: 1_000,
            centroid: *centroid,
        }
    }

    #[test]
    fn knn_graph_and_sqlite_neighbors_roundtrip_and_prune_stale_rows() {
        let tmp = tempfile::tempdir().unwrap();
        let root = explorer::canonical(tmp.path()).unwrap();
        let store_dir = tempfile::tempdir().unwrap();
        let store = store_dir.path();
        let profile = super::super::resolve_profile(Some(store), None);

        let a = root.join("kick_a.wav");
        let b = root.join("kick_b.wav");
        let c = root.join("synth_pad.wav");
        for f in [&a, &b, &c] {
            std::fs::write(f, b"audio-bytes").unwrap();
        }
        super::super::seed_vectors_for_test(
            store,
            &root,
            &[
                (&a, unit_axis(0, 1, 0.0).to_vec(), Vec::new()),
                (&b, unit_axis(0, 1, 0.1).to_vec(), Vec::new()),
                (&c, unit_axis(4, 5, 0.0).to_vec(), Vec::new()),
            ],
        )
        .unwrap();

        let written = refresh_root_neighbors(
            store,
            profile,
            &root,
            &std::sync::atomic::AtomicBool::new(false),
        )
        .unwrap();
        assert_eq!(written, 3);

        let neighbors = index::read_neighbors(store, profile, &root, &a, 8).unwrap();
        assert_eq!(neighbors.len(), 1);
        assert_eq!(neighbors[0].0, b);
        assert!(neighbors[0].1 > 0.98);

        // Related lookup hits warm SQLite neighbors cleanly.
        let related = super::super::hybrid::find_related_cached(
            store,
            profile,
            std::slice::from_ref(&root),
            &a,
            8,
            &std::sync::atomic::AtomicBool::new(false),
        )
        .unwrap();
        assert_eq!(related.len(), 1);
        assert_eq!(related[0].path, b);

        // Atlas coords roundtrip cleanly for Phase 3 readiness.
        let coords = vec![index::AtlasCoord {
            path: a.clone(),
            cluster_id: Some(2),
            x: Some(0.25),
            y: Some(-0.75),
        }];
        index::write_atlas_coords(store, profile, &root, &root, &coords).unwrap();
        let loaded = index::read_atlas_coords(store, profile, &root, &root).unwrap();
        assert_eq!(loaded, coords);

        // Scope centroid loader reads indexed items deterministically.
        let scoped =
            load_scope_centroids(store, profile, std::slice::from_ref(&root), &root).unwrap();
        assert_eq!(scoped.len(), 3);

        // AtlasSeedData holds the centroids and the persisted coordinates.
        save_atlas_coords(
            store,
            profile,
            &root,
            &root,
            &[index::AtlasCoord {
                path: a.clone(),
                cluster_id: Some(0),
                x: Some(0.5),
                y: Some(-0.25),
            }],
        )
        .unwrap();
        let atlas = load_atlas_seed_data(store, profile, &root, &root).unwrap();
        assert_eq!(atlas.items.len(), 3);
        assert_eq!(atlas.coords.len(), 1);
        assert_eq!(atlas.coords[0].path, a);
        assert_eq!(atlas.coords[0].x, Some(0.5));

        // Reconciling with empty `seen` prunes stale rows from `neighbors` and `atlas_coords` too.
        let mut db = index::Index::open(store, profile, &root).unwrap();
        db.reconcile_scope(&root, explorer::KindFilter::All)
            .unwrap();
        assert_eq!(
            index::read_neighbors(store, profile, &root, &a, 8).unwrap(),
            Vec::new()
        );
        assert_eq!(
            index::read_atlas_coords(store, profile, &root, &root).unwrap(),
            Vec::new()
        );
    }

    #[test]
    fn a_topic_is_named_in_the_files_own_script() {
        let label = |paths: &[&str]| {
            let paths: Vec<&Path> = paths.iter().map(Path::new).collect();
            synthesize_topic_label(&paths, MediaKind::Text)
        };
        assert_eq!(label(&["/x/Море.txt", "/x/море_2.txt"]), "Море");
        assert_eq!(label(&["/x/東京.txt", "/x/東京-夜.txt"]), "東京");
        // As macOS may store it: a letter, then its accent.
        assert_eq!(label(&["/x/man\u{303}ana.txt"]), "Man\u{303}ana");
        assert_eq!(label(&["/x/ÉtéSoleil.txt"]), "Soleil Été");
        assert_eq!(label(&["/x/ab.txt", "/x/12345.txt"]), "Documents");
    }

    #[test]
    fn topics_of_one_name_are_numbered_in_the_order_shown() {
        let items = [
            ("/sea/a.txt", 0, 10),
            ("/sea/b.txt", 2, 5_000),
            ("/sea/c.txt", 4, 300),
        ]
        .map(|(path, axis, size)| {
            make_item(path, MediaKind::Text, size, &unit_axis(axis, axis + 1, 0.0))
        });
        let topics = cluster_topics(&items, Some(3));
        let shown: Vec<_> = topics
            .iter()
            .map(|topic| (topic.label.as_str(), topic.total_bytes))
            .collect();
        assert_eq!(shown, [("Sea 1", 5_000), ("Sea 2", 300), ("Sea 3", 10)]);
    }

    #[test]
    fn a_changed_files_place_in_the_atlas_is_forgotten() {
        let tmp = tempfile::tempdir().unwrap();
        let store = tmp.path().join("store");
        let root = tmp.path().join("library");
        std::fs::create_dir(&root).unwrap();
        let (changed, kept) = (root.join("changed.txt"), root.join("kept.txt"));
        let seed = |path: &Path, text: &str| {
            std::fs::write(path, text).unwrap();
            let vector = unit_axis(0, 1, 0.05).to_vec();
            crate::search::seed_vectors_for_test(&store, &root, &[(path, vector, Vec::new())])
                .unwrap();
        };
        seed(&changed, "one");
        seed(&kept, "one");
        let profile = crate::search::resolve_profile(Some(&store), None);
        let place = |path: &PathBuf| index::AtlasCoord {
            path: path.clone(),
            cluster_id: Some(0),
            x: Some(0.5),
            y: Some(0.5),
        };
        save_atlas_coords(
            &store,
            profile,
            &root,
            &root,
            &[place(&changed), place(&kept)],
        )
        .unwrap();
        seed(&changed, "one and two");
        let placed = index::read_atlas_coords(&store, profile, &root, &root).unwrap();
        assert_eq!(placed.len(), 1);
        assert_eq!(placed[0].path, kept);
    }

    #[test]
    fn lsh_duplicate_pairs_match_exact_pairs_on_clustered_corpus() {
        let mut items = Vec::new();
        for cluster in 0..16 {
            let base_axis = (cluster * 7) % (WIDTH - 2);
            for variant in 0..4 {
                #[expect(clippy::cast_precision_loss, reason = "small test counter")]
                let tilt = (variant as f32) * 0.04;
                let path = format!("/lib/c{cluster:02}_v{variant}.jpg");
                items.push(make_item(
                    &path,
                    MediaKind::Image,
                    1000,
                    &unit_axis(base_axis, base_axis + 1, tilt),
                ));
            }
        }
        let indices: Vec<usize> = (0..items.len()).collect();
        let codes: Vec<BinaryCode> = items
            .iter()
            .map(|it| BinaryCode::from_f32(&it.centroid))
            .collect();
        let mut exact = find_duplicate_pairs_exact(&items, &indices, &codes, true, 0.94);
        let mut lsh = find_duplicate_pairs_lsh(&items, &indices, &codes, 0.94);
        exact.sort_unstable();
        lsh.sort_unstable();
        assert_eq!(
            lsh, exact,
            "25x10-bit LSH must match exact near-duplicate pairs"
        );
    }

    #[test]
    fn incremental_neighbor_update_updates_only_affected_nodes_accurately() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path();
        let root = dir.path().join("lib");
        std::fs::create_dir_all(&root).unwrap();
        let profile = ModelProfile::BalancedQ8;
        let cancel = std::sync::atomic::AtomicBool::new(false);

        let mut files = Vec::new();
        let mut seeded = Vec::new();
        for cluster in 0..4 {
            let axis = cluster * 16;
            for copy in 0..2 {
                let p = root.join(format!("c{cluster}_{copy}.txt"));
                std::fs::write(&p, format!("cluster {cluster} copy {copy}")).unwrap();
                let jitter = if copy == 0 { 0.0 } else { 0.08 };
                files.push(p);
                seeded.push(unit_axis(axis, axis + 1, jitter).to_vec());
            }
        }
        let seed_refs: Vec<(&Path, Vec<f32>, Vec<super::super::results::SegmentSpan>)> = files
            .iter()
            .zip(seeded)
            .map(|(p, v)| (p.as_path(), v, Vec::new()))
            .collect();
        super::super::seed_vectors_for_test(store, &root, &seed_refs).unwrap();
        assert_eq!(
            refresh_root_neighbors(store, profile, &root, &cancel).unwrap(),
            8
        );

        let added = root.join("c0_2.txt");
        std::fs::write(&added, "cluster 0 copy 2").unwrap();
        let v_added = unit_axis(0, 1, 0.04).to_vec();
        super::super::seed_vectors_for_test(store, &root, &[(&added, v_added, Vec::new())])
            .unwrap();
        let updated = update_root_neighbors_incremental(
            store,
            profile,
            &root,
            std::slice::from_ref(&added),
            &cancel,
        )
        .unwrap();
        assert_eq!(
            updated, 3,
            "only added node and cluster 0 neighbors refresh"
        );
        let nbs = index::read_neighbors(store, profile, &root, &added, 4).unwrap();
        assert_eq!(nbs.len(), 2);
        let c0_nbs = index::read_neighbors(store, profile, &root, &files[0], 4).unwrap();
        assert!(c0_nbs.iter().any(|(p, _)| p == &added));
        let c3_nbs = index::read_neighbors(store, profile, &root, &files[6], 4).unwrap();
        assert_eq!(
            c3_nbs.first().map(|(p, _)| p.as_path()),
            Some(files[7].as_path())
        );
    }

    #[test]
    fn near_duplicate_detector_prefers_lossless_keeper_and_computes_reclaimable_bytes() {
        assert_eq!(DuplicateSensitivity::Strict.label(), "Strict 97%");
        assert_eq!(DuplicateSensitivity::Broad.label(), "Broad 90%");
        let items = vec![
            make_item(
                "/lib/shot_01.jpg",
                MediaKind::Image,
                1_200_000,
                &unit_axis(0, 1, 0.05),
            ),
            make_item(
                "/lib/shot_01.png",
                MediaKind::Image,
                4_500_000,
                &unit_axis(0, 1, 0.0),
            ),
            make_item(
                "/lib/shot_01_small.jpg",
                MediaKind::Image,
                300_000,
                &unit_axis(0, 1, 0.08),
            ),
            // Different modality with identical vector must NOT merge into image group.
            make_item(
                "/lib/shot_01.wav",
                MediaKind::Audio,
                9_000_000,
                &unit_axis(0, 1, 0.0),
            ),
            // Unrelated image stays singleton.
            make_item(
                "/lib/other.png",
                MediaKind::Image,
                2_000_000,
                &unit_axis(9, 10, 0.0),
            ),
        ];

        let groups = detect_near_duplicates(&items, DuplicateSensitivity::Balanced.threshold());
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].keeper.path, PathBuf::from("/lib/shot_01.png"));
        assert_eq!(groups[0].members.len(), 3);
        assert_eq!(groups[0].reclaimable_bytes, 1_500_000);
        assert!(groups[0].avg_similarity > 0.94);
    }

    #[test]
    fn a_file_like_another_copy_but_not_like_the_keeper_is_not_redundant() {
        // Each a step of 19.9° from the one before, which is 94% alike.
        let shots = [
            ("/burst/0.png", 0.0_f32, 900),
            ("/burst/1.jpg", 19.9, 70),
            ("/burst/2.jpg", 39.8, 5),
        ];
        let items = shots.map(|(path, degrees, size)| {
            let (sin, cos) = degrees.to_radians().sin_cos();
            let mut vector = [0.0; WIDTH];
            (vector[0], vector[1]) = (cos, sin);
            make_item(path, MediaKind::Image, size, &vector)
        });
        let groups = detect_near_duplicates(&items, DuplicateSensitivity::Balanced.threshold());
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].keeper.path, Path::new("/burst/0.png"));
        assert_eq!(groups[0].members.len(), 3);
        let redundant: Vec<_> = groups[0].redundant().map(|m| m.path.as_path()).collect();
        assert_eq!(redundant, [Path::new("/burst/1.jpg")]);
        assert_eq!(groups[0].reclaimable_bytes, 70);
    }

    #[test]
    fn topic_clustering_partitions_distinct_clusters_deterministically_with_clean_labels() {
        let items = vec![
            make_item(
                "/drums/kick_808.wav",
                MediaKind::Audio,
                500,
                &unit_axis(0, 1, 0.0),
            ),
            make_item(
                "/drums/kick_909.wav",
                MediaKind::Audio,
                600,
                &unit_axis(0, 1, 0.08),
            ),
            make_item(
                "/drums/snare_loop.wav",
                MediaKind::Audio,
                700,
                &unit_axis(0, 2, 0.05),
            ),
            make_item(
                "/sunset/beach_golden.png",
                MediaKind::Image,
                4_000,
                &unit_axis(8, 9, 0.0),
            ),
            make_item(
                "/sunset/beach_waves.png",
                MediaKind::Image,
                5_000,
                &unit_axis(8, 9, 0.1),
            ),
            make_item(
                "/sunset/ocean_horizon.png",
                MediaKind::Image,
                3_000,
                &unit_axis(8, 10, 0.05),
            ),
        ];

        let clusters = cluster_topics(&items, Some(2));
        assert_eq!(clusters.len(), 2);
        // Sorted by total_bytes descending: Sunset images (12,000 B) first, Drums audio (1,800 B) second.
        assert_eq!(clusters[0].total_bytes, 12_000);
        assert!(clusters[0].label.contains("Sunset"));
        assert_eq!(clusters[1].total_bytes, 1_800);
        assert!(clusters[1].label.contains("Drums"));

        // Second call produces byte-for-byte identical deterministic results.
        let again = cluster_topics(&items, Some(2));
        assert_eq!(clusters, again);
    }
}

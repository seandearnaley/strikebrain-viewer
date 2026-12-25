//! Pure-Rust semantic graph, perceptual near-duplicate detection, and
//! deterministic unsupervised topic clustering over cached `VectorSlab`
//! centroids (`STR-66`).
//!
//! Zero `unsafe` code, zero UI dependencies, and 100% deterministic across
//! runs and platforms. Powers:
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
use super::slab::{BINARY_FUNNEL_THRESHOLD, BinaryCode, CentroidItem, dot};
use super::slab_cache;

const PARALLEL_WORK_MIN: usize = 256;
const DUPLICATE_LSH_MIN: usize = 4_096;
const LSH_BANDS: usize = 25;
const LSH_BITS: usize = 10;
const LSH_BUCKETS: usize = 1 << LSH_BITS;
const LSH_MASK: u64 = (LSH_BUCKETS as u64) - 1;

pub(super) fn graph_worker_count(work_items: usize) -> usize {
    if work_items < PARALLEL_WORK_MIN {
        return 1;
    }
    let cores = std::thread::available_parallelism().map_or(2, NonZeroUsize::get);
    cores.clamp(1, 12).min(work_items / 64).max(1)
}

/// Default top-k neighbors per indexed file.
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
    pub kind: MediaKind,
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
                let s = dot(&src.centroid, &items[j].centroid);
                (s >= min_score).then_some((s, j))
            })
            .collect()
    } else {
        items
            .iter()
            .enumerate()
            .filter(|&(j, _)| j != i)
            .filter_map(|(j, dst)| {
                let s = dot(&src.centroid, &dst.centroid);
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
    cancel: &std::sync::atomic::AtomicBool,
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
        collect_kind_duplicates(items, &indices, threshold, cancel, &mut groups);
        if cancel.load(std::sync::atomic::Ordering::Relaxed) {
            return Vec::new();
        }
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

fn union_duplicates_exact(
    items: &[CentroidItem],
    indices: &[usize],
    codes: &[BinaryCode],
    use_funnel: bool,
    threshold: f32,
    cancel: &std::sync::atomic::AtomicBool,
    uf: &mut UnionFind,
) {
    let m = indices.len();
    let max_hamming = 72_u32;
    let workers = graph_worker_count(m);
    if workers <= 1 {
        for a in (0..m).take_while(|_| !cancel.load(std::sync::atomic::Ordering::Relaxed)) {
            let va = &items[indices[a]].centroid;
            for b in (a + 1)..m {
                if uf.find(a) == uf.find(b) {
                    continue;
                }
                if use_funnel && codes[a].hamming_distance(codes[b]) > max_hamming {
                    continue;
                }
                if dot(va, &items[indices[b]].centroid) >= threshold {
                    uf.union(a, b);
                }
            }
        }
        return;
    }

    // Strided round-robin rows keep triangle work evenly balanced across threads.
    std::thread::scope(|scope| {
        let mut handles = Vec::with_capacity(workers);
        for w in 0..workers {
            handles.push(scope.spawn(move || {
                let mut local = UnionFind::new(m);
                let mut a = w;
                while a < m && !cancel.load(std::sync::atomic::Ordering::Relaxed) {
                    let va = &items[indices[a]].centroid;
                    for b in (a + 1)..m {
                        if local.find(a) == local.find(b) {
                            continue;
                        }
                        if use_funnel && codes[a].hamming_distance(codes[b]) > max_hamming {
                            continue;
                        }
                        if dot(va, &items[indices[b]].centroid) >= threshold {
                            local.union(a, b);
                        }
                    }
                    a += workers;
                }
                local
            }));
        }
        for handle in handles {
            if let Ok(mut local) = handle.join() {
                for i in 0..m {
                    let root = local.find(i);
                    if root != i {
                        uf.union(i, root);
                    }
                }
            }
        }
    });
}

fn union_duplicates_lsh(
    items: &[CentroidItem],
    indices: &[usize],
    codes: &[BinaryCode],
    threshold: f32,
    cancel: &std::sync::atomic::AtomicBool,
    uf: &mut UnionFind,
) {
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
    std::thread::scope(|scope| {
        let mut handles = Vec::with_capacity(workers);
        for w in 0..workers {
            handles.push(scope.spawn(move || {
                let mut local = UnionFind::new(m);
                let mut seen_epoch = vec![0_u32; m];
                let mut epoch = 0_u32;
                let mut a = w;
                while a < m && !cancel.load(std::sync::atomic::Ordering::Relaxed) {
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
                            if local.find(a) == local.find(b) {
                                continue;
                            }
                            if ca.hamming_distance(codes[b]) > max_hamming {
                                continue;
                            }
                            if dot(va, &items[indices[b]].centroid) >= threshold {
                                local.union(a, b);
                            }
                        }
                    }
                    a += workers;
                }
                local
            }));
        }
        for handle in handles {
            if let Ok(mut local) = handle.join() {
                for i in 0..m {
                    let root = local.find(i);
                    if root != i {
                        uf.union(i, root);
                    }
                }
            }
        }
    });
}

fn collect_kind_duplicates(
    items: &[CentroidItem],
    indices: &[usize],
    threshold: f32,
    cancel: &std::sync::atomic::AtomicBool,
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

    if m >= DUPLICATE_LSH_MIN {
        union_duplicates_lsh(items, indices, &codes, threshold, cancel, &mut uf);
    } else {
        union_duplicates_exact(
            items, indices, &codes, use_funnel, threshold, cancel, &mut uf,
        );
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
                    dot(&keeper_item.centroid, &item.centroid).clamp(0.0, 1.0)
                };
                DuplicateMember {
                    path: item.path.clone(),
                    kind: item.kind,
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

/// Size comes before format: a thumbnail or a proxy may be in a better format
/// than the file it was made from.
fn compare_keeper_quality(a: &CentroidItem, b: &CentroidItem) -> Ordering {
    let format = |item: &CentroidItem| format_quality_tier(&item.path, item.kind);
    a.size
        .cmp(&b.size)
        .then_with(|| format(a).cmp(&format(b)))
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
        MediaKind::Image if explorer::is_camera_raw_extension(ext) => 3,
        MediaKind::Image => match ext {
            "tif" | "tiff" | "exr" => 3,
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
            let s = dot(&item.centroid, last);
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
                let s = dot(&item.centroid, c_vec);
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
            similarity: dot(&item.centroid, centroid).clamp(0.0, 1.0),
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
    fn related_files_and_atlas_coords_follow_the_index() {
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
            x: 0.25,
            y: -0.75,
        }];
        index::write_atlas_coords(store, profile, &root, &root, &coords).unwrap();
        let loaded = index::read_atlas_coords(store, profile, &root, &root).unwrap();
        assert_eq!(loaded, coords);

        // Scope centroid loader reads indexed items deterministically.
        let scoped =
            load_scope_centroids(store, profile, std::slice::from_ref(&root), &root).unwrap();
        assert_eq!(scoped.len(), 3);

        // AtlasSeedData holds the centroids and the persisted coordinates.
        index::write_atlas_coords(
            store,
            profile,
            &root,
            &root,
            &[index::AtlasCoord {
                path: a.clone(),
                x: 0.5,
                y: -0.25,
            }],
        )
        .unwrap();
        let atlas = load_atlas_seed_data(store, profile, &root, &root).unwrap();
        assert_eq!(atlas.items.len(), 3);
        assert_eq!(atlas.coords.len(), 1);
        assert_eq!(atlas.coords[0].path, a);
        assert_eq!((atlas.coords[0].x, atlas.coords[0].y), (0.5, -0.25));

        // Reconciling with empty `seen` prunes stale rows from `atlas_coords` too.
        let mut db = index::Index::open(store, profile, &root).unwrap();
        db.reconcile().unwrap();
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
            x: 0.5,
            y: 0.5,
        };
        index::write_atlas_coords(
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
    fn banding_misses_at_most_one_near_duplicate_pair_in_a_hundred() {
        use super::super::slab::tests::{blend_unit, synthetic_unit_vec};

        let mut items = Vec::new();
        for shot in 0..150 {
            let original = synthetic_unit_vec(shot);
            for (take, likeness) in [0.90, 0.84, 0.79, 0.75].into_iter().enumerate() {
                let noise = synthetic_unit_vec(1_000_000 + shot * 10 + take as u64);
                let centroid = blend_unit(&original, &noise, likeness);
                let path = format!("/lib/{shot}-{take}.jpg");
                let centroid = centroid.as_array().unwrap();
                items.push(make_item(&path, MediaKind::Image, 1_000, centroid));
            }
        }
        let indices: Vec<usize> = (0..items.len()).collect();
        let codes: Vec<BinaryCode> = items
            .iter()
            .map(|item| BinaryCode::from_f32(&item.centroid))
            .collect();
        let go_on = std::sync::atomic::AtomicBool::new(false);
        let stop = std::sync::atomic::AtomicBool::new(true);
        let grouped = |uf: &mut UnionFind| -> HashSet<(usize, usize)> {
            let mut pairs = HashSet::new();
            for a in 0..items.len() {
                for b in (a + 1)..items.len() {
                    if uf.find(a) == uf.find(b) {
                        pairs.insert((a, b));
                    }
                }
            }
            pairs
        };
        for sensitivity in [
            DuplicateSensitivity::Strict,
            DuplicateSensitivity::Balanced,
            DuplicateSensitivity::Broad,
        ] {
            let least = sensitivity.threshold();
            let mut uf_exact = UnionFind::new(items.len());
            let mut uf_lsh = UnionFind::new(items.len());
            union_duplicates_exact(
                &items,
                &indices,
                &codes,
                false,
                least,
                &go_on,
                &mut uf_exact,
            );
            union_duplicates_lsh(&items, &indices, &codes, least, &go_on, &mut uf_lsh);
            let alike = grouped(&mut uf_exact);
            let found = grouped(&mut uf_lsh);
            assert!(alike.len() >= 100, "{sensitivity:?} compares too few pairs");
            assert!(found.is_subset(&alike));
            assert!(found.len() * 100 >= alike.len() * 99);

            let mut uf_exact_stop = UnionFind::new(items.len());
            let mut uf_lsh_stop = UnionFind::new(items.len());
            union_duplicates_exact(
                &items,
                &indices,
                &codes,
                false,
                least,
                &stop,
                &mut uf_exact_stop,
            );
            union_duplicates_lsh(&items, &indices, &codes, least, &stop, &mut uf_lsh_stop);
            assert!(grouped(&mut uf_exact_stop).is_empty());
            assert!(grouped(&mut uf_lsh_stop).is_empty());
            assert_eq!(detect_near_duplicates(&items, least, &stop), vec![]);
        }
    }

    #[test]
    fn near_duplicate_detector_keeps_the_original_and_computes_reclaimable_bytes() {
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

        let threshold = DuplicateSensitivity::Balanced.threshold();
        let groups = detect_near_duplicates(
            &items,
            threshold,
            &std::sync::atomic::AtomicBool::new(false),
        );
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].keeper.path, PathBuf::from("/lib/shot_01.png"));
        assert_eq!(groups[0].members.len(), 3);
        assert_eq!(groups[0].reclaimable_bytes, 1_500_000);
        assert!(groups[0].avg_similarity > 0.94);
    }

    #[test]
    fn the_largest_copy_is_kept_and_then_the_better_format() {
        use MediaKind::{Audio, Image, Video};
        let keeper = |kind, files: [(&str, u64); 2]| {
            let items =
                files.map(|(name, size)| make_item(name, kind, size, &unit_axis(0, 1, 0.0)));
            let never = std::sync::atomic::AtomicBool::new(false);
            let least = DuplicateSensitivity::Balanced.threshold();
            let groups = detect_near_duplicates(&items, least, &never);
            assert_eq!(groups.len(), 1);
            let ticked: Vec<_> = groups[0].redundant().map(|m| m.path.clone()).collect();
            assert_eq!(ticked.len(), 1);
            assert_ne!(ticked[0], groups[0].keeper.path);
            groups[0].keeper.path.to_str().unwrap().to_owned()
        };
        let photo = [("photo_thumb.png", 20_000), ("photo.jpg", 8_000_000)];
        assert_eq!(keeper(Image, photo), "photo.jpg");
        let film = [("proxy.mov", 3_000_000), ("film.mp4", 900_000_000)];
        assert_eq!(keeper(Video, film), "film.mp4");
        let song = [("song.mp3", 5_000_000), ("song.flac", 30_000_000)];
        assert_eq!(keeper(Audio, song), "song.flac");
        let alike_in_size = [("scan.png", 7_000), ("scan.jpg", 7_000)];
        assert_eq!(keeper(Image, alike_in_size), "scan.png");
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
        let threshold = DuplicateSensitivity::Balanced.threshold();
        let groups = detect_near_duplicates(
            &items,
            threshold,
            &std::sync::atomic::AtomicBool::new(false),
        );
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

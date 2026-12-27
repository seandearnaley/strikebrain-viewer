//! Headless, zero-`unsafe` 2D Semantic Atlas projection engine, spatial
//! [`QuadTree`], cluster convex-hull builder, SQLite `atlas_coords` warm-start
//! cache, and linear **2D Concept Compass** projector (`STR-70`).
//!
//! Designed with zero UI dependencies so projection quality, determinism,
//! warm-start caching, and spatial hit-testing are verified directly via unit
//! tests and ready to stream frames at 60–120 fps to the GPUI Atlas canvas.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context as _, Result};

use super::actor;
use super::backend::WIDTH;
use super::concepts::unit_direction;
use super::graph::{
    DEFAULT_KNN_K, DEFAULT_KNN_MIN_SCORE, build_knn_graph_with_cancel, cluster_topics,
    load_atlas_seed_data,
};
use super::index::{AtlasCoord, write_atlas_coords};
use super::pack::{self, ModelProfile, SearchSettings};
use super::results::MediaKind;
use super::slab::{CentroidItem, dot};

/// Normalized 2D coordinate inside the Semantic Atlas (`[-1.0, 1.0]^2`).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct Point2D {
    pub x: f32,
    pub y: f32,
}

impl Point2D {
    pub(crate) const fn new(x: f32, y: f32) -> Self {
        Self { x, y }
    }

    pub(crate) fn dist_sq(self, other: Self) -> f32 {
        let dx = self.x - other.x;
        let dy = self.y - other.y;
        dx * dx + dy * dy
    }

    pub(crate) fn is_finite(self) -> bool {
        self.x.is_finite() && self.y.is_finite()
    }
}

/// One projected file node inside the Semantic Atlas.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct AtlasNode {
    pub path: PathBuf,
    pub kind: MediaKind,
    pub size: u64,
    pub modified: i64,
    pub cluster_id: usize,
    pub pos: Point2D,
}

/// One semantic topic cluster's convex-hull backdrop and floating label anchor.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ClusterHull {
    pub id: usize,
    pub label: String,
    pub count: usize,
    pub centroid: Point2D,
    pub polygon: Vec<Point2D>,
}

/// One high-affinity semantic bridge linking two files of *different* modalities
/// (e.g., Image ↔ Audio, Video ↔ Text).
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct CrossModalBridge {
    pub src: usize,
    pub dst: usize,
    pub score: f32,
}

/// Complete laid-out Semantic Atlas ready for GPU canvas rendering and hit-testing.
#[derive(Clone, Debug, Default)]
pub(crate) struct AtlasLayout {
    pub nodes: Vec<AtlasNode>,
    /// Per-node L2-normalized 256d centroids parallel to `nodes` (for instant Concept Compass).
    pub centroids: Vec<[f32; WIDTH]>,
    pub clusters: Vec<ClusterHull>,
    /// Per-node top semantic neighbors as `(neighbor_node_index, cosine_score)`.
    pub neighbors: Vec<Vec<(usize, f32)>>,
    /// Top deduplicated cross-modal kNN bridges sorted by descending similarity.
    pub bridges: Vec<CrossModalBridge>,
    /// Spatial index over `nodes[i].pos` for frustum culling, hover, and lasso.
    pub quadtree: QuadTree,
    /// `true` when every coordinate was served directly from SQLite `atlas_coords`.
    pub from_cache: bool,
}

/// Progressive snapshot emitted while `PaCMAP` optimizes coordinates.
#[derive(Clone, Debug)]
pub(crate) struct AtlasFrame {
    pub positions: Vec<Point2D>,
    pub step: usize,
    pub total_steps: usize,
}

/// Maximum coordinate magnitude after normalization (leaves breathing room at viewport edges).
const NORMALIZED_EXTENT: f32 = 0.92;

/// Total `PaCMAP` optimization iterations for a fresh full layout.
const PACMAP_STEPS: usize = 120;

/// Short local polish iterations when warm-starting incrementally added files.
const INCREMENTAL_STEPS: usize = 24;

/// Minimum cosine similarity for surfacing a cross-modal bridge.
const BRIDGE_MIN_SCORE: f32 = 0.55;

/// Maximum global cross-modal bridges retained per Atlas layout.
const MAX_GLOBAL_BRIDGES: usize = 40;

// ---------------------------------------------------------------------------
// Spatial QuadTree (frustum culling, O(log N) hover hit-test, polygon lasso)
// ---------------------------------------------------------------------------

const QUAD_CAPACITY: usize = 16;
const QUAD_MAX_DEPTH: usize = 10;

#[derive(Clone, Copy, Debug)]
struct Rect2D {
    min_x: f32,
    min_y: f32,
    max_x: f32,
    max_y: f32,
}

impl Rect2D {
    const fn new(min_x: f32, min_y: f32, max_x: f32, max_y: f32) -> Self {
        Self {
            min_x,
            min_y,
            max_x,
            max_y,
        }
    }

    fn contains(self, p: Point2D) -> bool {
        p.x >= self.min_x && p.x <= self.max_x && p.y >= self.min_y && p.y <= self.max_y
    }

    fn intersects(self, other: Self) -> bool {
        self.min_x <= other.max_x
            && self.max_x >= other.min_x
            && self.min_y <= other.max_y
            && self.max_y >= other.min_y
    }

    fn min_dist_sq_to_point(self, p: Point2D) -> f32 {
        let dx = if p.x < self.min_x {
            self.min_x - p.x
        } else if p.x > self.max_x {
            p.x - self.max_x
        } else {
            0.0
        };
        let dy = if p.y < self.min_y {
            self.min_y - p.y
        } else if p.y > self.max_y {
            p.y - self.max_y
        } else {
            0.0
        };
        dx * dx + dy * dy
    }

    fn quadrants(self) -> [Self; 4] {
        let mid_x = f32::midpoint(self.min_x, self.max_x);
        let mid_y = f32::midpoint(self.min_y, self.max_y);
        [
            Self::new(self.min_x, self.min_y, mid_x, mid_y),
            Self::new(mid_x, self.min_y, self.max_x, mid_y),
            Self::new(self.min_x, mid_y, mid_x, self.max_y),
            Self::new(mid_x, mid_y, self.max_x, self.max_y),
        ]
    }
}

#[derive(Clone, Debug)]
struct QuadNode {
    bounds: Rect2D,
    items: Vec<(usize, Point2D)>,
    children: Option<Box<[QuadNode; 4]>>,
}

impl QuadNode {
    fn new(bounds: Rect2D) -> Self {
        Self {
            bounds,
            items: Vec::new(),
            children: None,
        }
    }

    fn insert(&mut self, index: usize, pos: Point2D, depth: usize) {
        if !self.bounds.contains(pos) {
            return;
        }
        if self.children.is_some() {
            let q = self.child_slot(pos);
            if let Some(children) = &mut self.children {
                children[q].insert(index, pos, depth + 1);
            }
            return;
        }
        self.items.push((index, pos));
        if self.items.len() > QUAD_CAPACITY && depth < QUAD_MAX_DEPTH {
            self.subdivide(depth);
        }
    }

    fn child_slot(&self, pos: Point2D) -> usize {
        let mid_x = f32::midpoint(self.bounds.min_x, self.bounds.max_x);
        let mid_y = f32::midpoint(self.bounds.min_y, self.bounds.max_y);
        usize::from(pos.x >= mid_x) + (usize::from(pos.y >= mid_y) << 1)
    }

    fn subdivide(&mut self, depth: usize) {
        let quads = self.bounds.quadrants();
        let mut children = Box::new([
            Self::new(quads[0]),
            Self::new(quads[1]),
            Self::new(quads[2]),
            Self::new(quads[3]),
        ]);
        let existing = std::mem::take(&mut self.items);
        for (idx, pos) in existing {
            let q = self.child_slot(pos);
            children[q].insert(idx, pos, depth + 1);
        }
        self.children = Some(children);
    }

    fn query_rect(&self, query: Rect2D, out: &mut Vec<usize>) {
        if !self.bounds.intersects(query) {
            return;
        }
        for &(idx, pos) in &self.items {
            if query.contains(pos) {
                out.push(idx);
            }
        }
        if let Some(children) = &self.children {
            for child in children.as_ref() {
                child.query_rect(query, out);
            }
        }
    }

    fn nearest_where(
        &self,
        target: Point2D,
        best_idx: &mut Option<usize>,
        best_dist_sq: &mut f32,
        accept: &mut impl FnMut(usize) -> bool,
    ) {
        if self.bounds.min_dist_sq_to_point(target) > *best_dist_sq {
            return;
        }
        for &(idx, pos) in &self.items {
            if !accept(idx) {
                continue;
            }
            let d2 = pos.dist_sq(target);
            if d2 <= *best_dist_sq {
                let is_better = d2 < *best_dist_sq || best_idx.is_none_or(|prev| idx < prev);
                if is_better {
                    *best_dist_sq = d2;
                    *best_idx = Some(idx);
                }
            }
        }
        if let Some(children) = &self.children {
            let mut order = [0usize, 1, 2, 3];
            order.sort_by(|&a, &b| {
                children[a]
                    .bounds
                    .min_dist_sq_to_point(target)
                    .total_cmp(&children[b].bounds.min_dist_sq_to_point(target))
            });
            for slot in order {
                children[slot].nearest_where(target, best_idx, best_dist_sq, accept);
            }
        }
    }
}

/// 2D spatial quadtree over projected Atlas points for fast frustum culling,
/// cursor hover hit-testing, and freehand lasso selection.
#[derive(Clone, Debug)]
pub(crate) struct QuadTree {
    root: QuadNode,
    points: Vec<Point2D>,
}

impl Default for QuadTree {
    fn default() -> Self {
        Self {
            root: QuadNode::new(Rect2D::new(-1.1, -1.1, 1.1, 1.1)),
            points: Vec::new(),
        }
    }
}

impl QuadTree {
    /// Builds a spatial quadtree covering every point in `points`.
    pub(crate) fn build(points: &[Point2D]) -> Self {
        let mut min_x = -1.05_f32;
        let mut min_y = -1.05_f32;
        let mut max_x = 1.05_f32;
        let mut max_y = 1.05_f32;
        for &p in points {
            if p.is_finite() {
                min_x = min_x.min(p.x - 0.05);
                min_y = min_y.min(p.y - 0.05);
                max_x = max_x.max(p.x + 0.05);
                max_y = max_y.max(p.y + 0.05);
            }
        }
        let mut root = QuadNode::new(Rect2D::new(min_x, min_y, max_x, max_y));
        for (idx, &pos) in points.iter().enumerate() {
            if pos.is_finite() {
                root.insert(idx, pos, 0);
            }
        }
        Self {
            root,
            points: points.to_vec(),
        }
    }

    /// Appends every point index inside `[min_x, max_x] × [min_y, max_y]` to `out`.
    pub(crate) fn query_rect(
        &self,
        min_x: f32,
        min_y: f32,
        max_x: f32,
        max_y: f32,
        out: &mut Vec<usize>,
    ) {
        let rect = Rect2D::new(
            min_x.min(max_x),
            min_y.min(max_y),
            min_x.max(max_x),
            min_y.max(max_y),
        );
        self.root.query_rect(rect, out);
    }

    /// Returns sorted point indices strictly inside the closed `polygon` (freehand lasso).
    pub(crate) fn query_polygon(&self, polygon: &[Point2D]) -> Vec<usize> {
        if polygon.len() < 3 {
            return Vec::new();
        }
        let mut min_x = f32::INFINITY;
        let mut min_y = f32::INFINITY;
        let mut max_x = f32::NEG_INFINITY;
        let mut max_y = f32::NEG_INFINITY;
        for &p in polygon {
            min_x = min_x.min(p.x);
            min_y = min_y.min(p.y);
            max_x = max_x.max(p.x);
            max_y = max_y.max(p.y);
        }
        let mut candidates = Vec::new();
        self.query_rect(min_x, min_y, max_x, max_y, &mut candidates);
        let mut hits: Vec<usize> = candidates
            .into_iter()
            .filter(|&idx| {
                self.points
                    .get(idx)
                    .is_some_and(|&pt| point_in_polygon(pt, polygon))
            })
            .collect();
        hits.sort_unstable();
        hits
    }

    /// Finds the nearest point to `target` within `max_radius` matching `accept`.
    pub(crate) fn nearest_where(
        &self,
        target: Point2D,
        max_radius: f32,
        mut accept: impl FnMut(usize) -> bool,
    ) -> Option<(usize, f32)> {
        if max_radius < 0.0 || !target.is_finite() {
            return None;
        }
        let mut best_idx = None;
        let mut best_dist_sq = max_radius * max_radius;
        self.root
            .nearest_where(target, &mut best_idx, &mut best_dist_sq, &mut accept);
        best_idx.map(|idx| (idx, best_dist_sq.sqrt()))
    }

    /// Finds the nearest point to `target` within `max_radius`, returning `(index, distance)`.
    #[cfg(test)]
    pub(crate) fn nearest(&self, target: Point2D, max_radius: f32) -> Option<(usize, f32)> {
        self.nearest_where(target, max_radius, |_| true)
    }
}

/// Ray-casting even-odd point-in-polygon test.
fn point_in_polygon(pt: Point2D, polygon: &[Point2D]) -> bool {
    let mut inside = false;
    let n = polygon.len();
    let mut j = n - 1;
    for i in 0..n {
        let a = polygon[i];
        let b = polygon[j];
        let straddles = (a.y > pt.y) != (b.y > pt.y);
        if straddles {
            let x_intersect = (b.x - a.x) * (pt.y - a.y) / (b.y - a.y) + a.x;
            if pt.x < x_intersect {
                inside = !inside;
            }
        }
        j = i;
    }
    inside
}

// ---------------------------------------------------------------------------
// PCA Initialization + Progressive 3-Phase PaCMAP Optimization
// ---------------------------------------------------------------------------

/// Deterministic fast 2D PCA initialization via centered power iteration.
/// Runs in O(N · WIDTH) and never emits NaNs even on identical/collinear vectors.
#[expect(
    clippy::cast_precision_loss,
    reason = "count-based mean and circular fallback angles need display precision only"
)]
pub(crate) fn pca_init_2d(items: &[CentroidItem]) -> Vec<Point2D> {
    let n = items.len();
    if n == 0 {
        return Vec::new();
    }
    if n == 1 {
        return vec![Point2D::new(0.0, 0.0)];
    }

    let mut mean = [0.0_f32; WIDTH];
    for item in items {
        for (m, &v) in mean.iter_mut().zip(&item.centroid) {
            *m += v;
        }
    }
    let inv_n = 1.0 / (n as f32);
    for m in &mut mean {
        *m *= inv_n;
    }

    let u1 = power_iteration_axis(items, &mean, None, 0);
    let u2 = power_iteration_axis(items, &mean, Some(&u1), 1);

    let mut coords: Vec<Point2D> = items
        .iter()
        .map(|item| {
            let mut x = 0.0_f32;
            let mut y = 0.0_f32;
            for d in 0..WIDTH {
                let c = item.centroid[d] - mean[d];
                x += c * u1[d];
                y += c * u2[d];
            }
            Point2D::new(x, y)
        })
        .collect();

    let spread_x = axis_spread(&coords, |p| p.x);
    let spread_y = axis_spread(&coords, |p| p.y);
    if spread_x < 1e-6 && spread_y < 1e-6 {
        // Degenerate identical embeddings: arrange cleanly on a small deterministic circle.
        for (i, pt) in coords.iter_mut().enumerate() {
            let angle = (i as f32) * std::f32::consts::TAU / (n as f32);
            *pt = Point2D::new(0.45 * angle.cos(), 0.45 * angle.sin());
        }
        return coords;
    }
    if spread_y < 1e-6 {
        // Rank-1 collinear data: keep true X and add slight deterministic Y spread.
        for (i, pt) in coords.iter_mut().enumerate() {
            let phase = ((i as f32) * 2.399_963).sin() * 0.08 * spread_x;
            pt.y = phase;
        }
    }
    normalize_positions(&mut coords);
    coords
}

fn power_iteration_axis(
    items: &[CentroidItem],
    mean: &[f32; WIDTH],
    orth: Option<&[f32; WIDTH]>,
    seed_salt: u64,
) -> [f32; WIDTH] {
    let mut axis = [0.0_f32; WIDTH];
    let mut rng = XorShift64::new(0x5A17_A71A_5000_0001 ^ seed_salt.wrapping_mul(0x9E37_79B9));
    for slot in &mut axis {
        *slot = rng.next_signed();
    }
    if let Some(prev) = orth {
        orthogonalize(&mut axis, prev);
    }
    normalize_vec(&mut axis);

    let mut next = [0.0_f32; WIDTH];
    for _ in 0..16 {
        next.fill(0.0);
        for item in items {
            let mut proj = 0.0_f32;
            for d in 0..WIDTH {
                proj += (item.centroid[d] - mean[d]) * axis[d];
            }
            for d in 0..WIDTH {
                next[d] += proj * (item.centroid[d] - mean[d]);
            }
        }
        if let Some(prev) = orth {
            orthogonalize(&mut next, prev);
        }
        let norm = normalize_vec(&mut next);
        if norm < 1e-9 {
            break;
        }
        axis = next;
    }
    axis
}

fn orthogonalize(v: &mut [f32; WIDTH], basis: &[f32; WIDTH]) {
    let proj = dot(v, basis);
    for (slot, &b) in v.iter_mut().zip(basis) {
        *slot -= proj * b;
    }
}

fn normalize_vec(v: &mut [f32; WIDTH]) -> f32 {
    let norm = v.iter().map(|&x| x * x).sum::<f32>().sqrt();
    if norm > 1e-9 {
        let inv = 1.0 / norm;
        for slot in v.iter_mut() {
            *slot *= inv;
        }
    }
    norm
}

/// Runs progressive `PaCMAP`-style 2D embedding starting from `initial` positions
/// (or PCA if `initial` is `None`), emitting intermediate [`AtlasFrame`]s via
/// `on_progress` and aborting cleanly if `cancel` is raised.
pub(crate) fn compute_pacmap_positions(
    items: &[CentroidItem],
    neighbors: &[Vec<(usize, f32)>],
    initial: Option<Vec<Point2D>>,
    fixed_mask: Option<&[bool]>,
    steps: usize,
    cancel: &AtomicBool,
    mut on_progress: impl FnMut(AtlasFrame),
) -> Vec<Point2D> {
    let n = items.len();
    if n == 0 {
        return Vec::new();
    }
    let has_anchors = fixed_mask.is_some_and(|m| m.len() == n && m.iter().any(|&f| f));
    if n <= 2 {
        let mut pts = initial.unwrap_or_else(|| pca_init_2d(items));
        if !has_anchors {
            normalize_positions(&mut pts);
        }
        on_progress(AtlasFrame {
            positions: pts.clone(),
            step: 0,
            total_steps: 0,
        });
        return pts;
    }

    let mut pos = initial.unwrap_or_else(|| pca_init_2d(items));
    let anchors = has_anchors.then(|| pos.clone());
    if !has_anchors {
        normalize_positions(&mut pos);
    }
    on_progress(AtlasFrame {
        positions: pos.clone(),
        step: 0,
        total_steps: steps,
    });
    if steps == 0 || cancel.load(Ordering::Relaxed) {
        return pos;
    }

    // Build deterministic Near, Mid-Near, and Further pair sets.
    let pairs = build_pacmap_pairs(items, neighbors);

    let world_scale = 3.0_f32;
    for pt in &mut pos {
        pt.x *= world_scale;
        pt.y *= world_scale;
    }

    let mut m_x = vec![0.0_f32; n];
    let mut m_y = vec![0.0_f32; n];
    let mut v_x = vec![0.0_f32; n];
    let mut v_y = vec![0.0_f32; n];
    let mut g_x = vec![0.0_f32; n];
    let mut g_y = vec![0.0_f32; n];

    let beta1 = 0.9_f32;
    let beta2 = 0.999_f32;
    let eps = 1e-7_f32;
    let lr = if has_anchors { 0.25_f32 } else { 0.45_f32 };
    let mut b1_pow = 1.0_f32;
    let mut b2_pow = 1.0_f32;

    for step in 0..steps {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        g_x.fill(0.0);
        g_y.fill(0.0);

        let (w_nb, w_mn, w_fp) = pacmap_weights(step, steps);
        accumulate_pair_gradients(&pos, &pairs.near, w_nb, 10.0, true, &mut g_x, &mut g_y);
        if w_mn > 0.0 {
            accumulate_pair_gradients(
                &pos,
                &pairs.mid_near,
                w_mn,
                10_000.0,
                true,
                &mut g_x,
                &mut g_y,
            );
        }
        accumulate_pair_gradients(&pos, &pairs.further, w_fp, 1.0, false, &mut g_x, &mut g_y);

        b1_pow *= beta1;
        b2_pow *= beta2;
        let inv_b1 = 1.0 / (1.0 - b1_pow);
        let inv_b2 = 1.0 / (1.0 - b2_pow);

        for i in 0..n {
            if fixed_mask.is_some_and(|mask| mask[i]) {
                continue;
            }
            let gx = g_x[i].clamp(-8.0, 8.0);
            let gy = g_y[i].clamp(-8.0, 8.0);
            m_x[i] = beta1 * m_x[i] + (1.0 - beta1) * gx;
            m_y[i] = beta1 * m_y[i] + (1.0 - beta1) * gy;
            v_x[i] = beta2 * v_x[i] + (1.0 - beta2) * gx * gx;
            v_y[i] = beta2 * v_y[i] + (1.0 - beta2) * gy * gy;

            let dx = lr * (m_x[i] * inv_b1) / ((v_x[i] * inv_b2).sqrt() + eps);
            let dy = lr * (m_y[i] * inv_b1) / ((v_y[i] * inv_b2).sqrt() + eps);

            pos[i].x -= dx;
            pos[i].y -= dy;
        }

        let completed = step + 1;
        if completed == steps || completed % 30 == 0 {
            let snapshot = finalize_positions(&pos, world_scale, fixed_mask, anchors.as_deref());
            on_progress(AtlasFrame {
                positions: snapshot,
                step: completed,
                total_steps: steps,
            });
        }
    }

    finalize_positions(&pos, world_scale, fixed_mask, anchors.as_deref())
}

fn finalize_positions(
    raw: &[Point2D],
    world_scale: f32,
    fixed_mask: Option<&[bool]>,
    anchors: Option<&[Point2D]>,
) -> Vec<Point2D> {
    if let (Some(mask), Some(anchors)) = (fixed_mask, anchors) {
        let inv = 1.0 / world_scale;
        return raw
            .iter()
            .enumerate()
            .map(|(i, pt)| {
                if mask[i] {
                    anchors[i]
                } else {
                    Point2D::new(
                        (pt.x * inv).clamp(-NORMALIZED_EXTENT, NORMALIZED_EXTENT),
                        (pt.y * inv).clamp(-NORMALIZED_EXTENT, NORMALIZED_EXTENT),
                    )
                }
            })
            .collect();
    }
    let mut out = raw.to_vec();
    normalize_positions(&mut out);
    out
}

#[expect(
    clippy::cast_precision_loss,
    reason = "iteration progress ratio maps cleanly to smooth PaCMAP weights"
)]
fn pacmap_weights(step: usize, total: usize) -> (f32, f32, f32) {
    if total <= INCREMENTAL_STEPS {
        // Local incremental polish stays in Phase 3 (preserve existing global layout).
        return (1.2, 0.0, 1.0);
    }
    let phase1_end = total / 4;
    let phase2_end = total / 2;
    if step < phase1_end {
        let t = (step as f32) / (phase1_end.max(1) as f32);
        let w_mn = 1000.0 * (1.0 - t) + 3.0 * t;
        (2.0, w_mn, 1.0)
    } else if step < phase2_end {
        (3.0, 3.0, 1.0)
    } else {
        (1.0, 0.0, 1.0)
    }
}

fn accumulate_pair_gradients(
    pos: &[Point2D],
    pairs: &[(usize, usize)],
    weight: f32,
    denom_c: f32,
    attractive: bool,
    g_x: &mut [f32],
    g_y: &mut [f32],
) {
    let scale = if attractive {
        weight * 2.0 * denom_c
    } else {
        -weight * 2.0
    };
    for &(i, j) in pairs {
        let dx = pos[i].x - pos[j].x;
        let dy = pos[i].y - pos[j].y;
        let d2 = dx * dx + dy * dy + 1.0;
        let denom = denom_c + d2;
        let coeff = scale / (denom * denom);
        let gx = coeff * dx;
        let gy = coeff * dy;
        g_x[i] += gx;
        g_y[i] += gy;
        g_x[j] -= gx;
        g_y[j] -= gy;
    }
}

struct PacmapPairs {
    near: Vec<(usize, usize)>,
    mid_near: Vec<(usize, usize)>,
    further: Vec<(usize, usize)>,
}

fn build_pacmap_pairs(items: &[CentroidItem], neighbors: &[Vec<(usize, f32)>]) -> PacmapPairs {
    let n = items.len();
    let near_k = 10.min(n.saturating_sub(1));
    let mn_k = 4.min(n.saturating_sub(1));
    let fp_k = 16.min(n.saturating_sub(1));

    let mut near = Vec::with_capacity(n * near_k);
    let mut mid_near = Vec::with_capacity(n * mn_k);
    let mut further = Vec::with_capacity(n * fp_k);
    let mut rng = XorShift64::new(0xC0DE_A71A_5EED_0070 ^ (n as u64));

    for i in 0..n {
        let mut nb_set: HashSet<usize> = HashSet::with_capacity(near_k + 1);
        nb_set.insert(i);
        for &(j, _) in neighbors[i].iter().take(near_k) {
            if j != i {
                near.push((i, j));
                nb_set.insert(j);
            }
        }
        // Mid-near pairs: sample 6 candidates per slot, pick 2nd-closest in cosine distance.
        for _ in 0..mn_k {
            let mut candidates = [(f32::INFINITY, 0usize); 6];
            let mut count = 0usize;
            for _ in 0..12 {
                if count == 6 {
                    break;
                }
                let cand = rng.next_index(n);
                if cand != i {
                    let dist = 1.0 - dot(&items[i].centroid, &items[cand].centroid);
                    candidates[count] = (dist, cand);
                    count += 1;
                }
            }
            if count > 0 {
                candidates[..count].sort_by(|a, b| a.0.total_cmp(&b.0));
                let pick = candidates[1.min(count - 1)].1;
                mid_near.push((i, pick));
            }
        }
        // Further pairs: deterministic random non-neighbors for clean cluster separation.
        let mut added = 0usize;
        let mut tries = 0usize;
        while added < fp_k && tries < fp_k * 4 {
            tries += 1;
            let cand = rng.next_index(n);
            if !nb_set.contains(&cand) {
                further.push((i, cand));
                added += 1;
            }
        }
    }
    PacmapPairs {
        near,
        mid_near,
        further,
    }
}

// ---------------------------------------------------------------------------
// Warm-Start SQLite Cache + Full Atlas Assembly
// ---------------------------------------------------------------------------

/// Loads (or progressively computes and caches) a complete [`AtlasLayout`] for
/// `items` across `roots`, streaming progressive layout frames via `on_progress`.
pub(crate) fn build_or_load_atlas(
    store: &Path,
    profile: ModelProfile,
    roots: &[PathBuf],
    scope: &Path,
    cancel: &AtomicBool,
    mut on_progress: impl FnMut(AtlasFrame),
) -> Result<AtlasLayout> {
    let mut items: Vec<CentroidItem> = Vec::new();
    let mut cached_coords: HashMap<PathBuf, Point2D> = HashMap::new();
    let mut root_for_path: HashMap<PathBuf, PathBuf> = HashMap::new();

    for root in roots {
        if !scope.starts_with(root) && !root.starts_with(scope) {
            continue;
        }
        if cancel.load(Ordering::Relaxed) {
            return Ok(AtlasLayout::default());
        }
        let seed = load_atlas_seed_data(store, profile, root, scope)?;
        for coord in seed.coords {
            let pt = Point2D::new(coord.x, coord.y);
            if pt.is_finite() {
                cached_coords.insert(coord.path, pt);
            }
        }
        for item in seed.items {
            if scope.starts_with(root) && !item.path.starts_with(scope) {
                continue;
            }
            root_for_path.insert(item.path.clone(), root.clone());
            items.push(item);
        }
    }

    items.sort_by(|a, b| a.path.cmp(&b.path));
    items.dedup_by(|a, b| a.path == b.path);

    if items.is_empty() {
        return Ok(AtlasLayout::default());
    }

    let layout = assemble_atlas_layout(&items, &cached_coords, cancel, &mut on_progress);

    if !layout.from_cache && !cancel.load(Ordering::Relaxed) {
        let mut by_root: HashMap<PathBuf, Vec<AtlasCoord>> = HashMap::new();
        for node in &layout.nodes {
            if let Some(root) = root_for_path.get(&node.path) {
                by_root.entry(root.clone()).or_default().push(AtlasCoord {
                    path: node.path.clone(),
                    x: node.pos.x,
                    y: node.pos.y,
                });
            }
        }
        for (root, coords) in by_root {
            let _saved = write_atlas_coords(store, profile, &root, scope, &coords);
        }
    }

    Ok(layout)
}

/// Pure in-memory Atlas assembly from `items` and optional warm-start `cached_coords`.
pub(crate) fn assemble_atlas_layout(
    items: &[CentroidItem],
    cached_coords: &HashMap<PathBuf, Point2D>,
    cancel: &AtomicBool,
    on_progress: &mut impl FnMut(AtlasFrame),
) -> AtlasLayout {
    let n = items.len();
    if n == 0 {
        return AtlasLayout::default();
    }

    let path_to_idx: HashMap<&Path, usize> = items
        .iter()
        .enumerate()
        .map(|(i, item)| (item.path.as_path(), i))
        .collect();

    let graph = build_knn_graph_with_cancel(items, DEFAULT_KNN_K, DEFAULT_KNN_MIN_SCORE, cancel);
    if cancel.load(Ordering::Relaxed) {
        return AtlasLayout::default();
    }
    let mut neighbors: Vec<Vec<(usize, f32)>> = vec![Vec::new(); n];
    for (src_path, edges) in &graph.edges {
        if let Some(&src_idx) = path_to_idx.get(src_path.as_path()) {
            let mut list: Vec<(usize, f32)> = edges
                .iter()
                .filter_map(|e| path_to_idx.get(e.dst.as_path()).map(|&dst| (dst, e.score)))
                .collect();
            list.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
            neighbors[src_idx] = list;
        }
    }

    let clusters_raw = cluster_topics(items, None);
    let mut cluster_of = vec![0usize; n];
    for cluster in &clusters_raw {
        for file in &cluster.files {
            if let Some(&idx) = path_to_idx.get(file.path.as_path()) {
                cluster_of[idx] = cluster.id;
            }
        }
    }

    let cached_hits = items
        .iter()
        .filter(|item| cached_coords.contains_key(&item.path))
        .count();

    let (positions, from_cache) = if cached_hits == n {
        let pts: Vec<Point2D> = items.iter().map(|item| cached_coords[&item.path]).collect();
        on_progress(AtlasFrame {
            positions: pts.clone(),
            step: 0,
            total_steps: 0,
        });
        (pts, true)
    } else if cached_hits * 2 >= n && cached_hits >= 2 {
        let initial = warm_start_positions(items, &neighbors, cached_coords);
        let fixed: Vec<bool> = items
            .iter()
            .map(|item| cached_coords.contains_key(&item.path))
            .collect();
        let pts = compute_pacmap_positions(
            items,
            &neighbors,
            Some(initial),
            Some(&fixed),
            INCREMENTAL_STEPS,
            cancel,
            on_progress,
        );
        (pts, false)
    } else {
        let pts = compute_pacmap_positions(
            items,
            &neighbors,
            None,
            None,
            PACMAP_STEPS,
            cancel,
            on_progress,
        );
        (pts, false)
    };

    let nodes: Vec<AtlasNode> = items
        .iter()
        .enumerate()
        .map(|(i, item)| AtlasNode {
            path: item.path.clone(),
            kind: item.kind,
            size: item.size,
            modified: item.modified,
            cluster_id: cluster_of[i],
            pos: positions[i],
        })
        .collect();

    let centroids: Vec<[f32; WIDTH]> = items.iter().map(|item| item.centroid).collect();
    let clusters = build_cluster_hulls(&clusters_raw, &path_to_idx, &positions);
    let bridges = collect_cross_modal_bridges(items, &neighbors);
    let quadtree = QuadTree::build(&positions);

    AtlasLayout {
        nodes,
        centroids,
        clusters,
        neighbors,
        bridges,
        quadtree,
        from_cache,
    }
}

#[expect(
    clippy::cast_precision_loss,
    reason = "deterministic micro-jitter for isolated new files uses small index phase"
)]
fn warm_start_positions(
    items: &[CentroidItem],
    neighbors: &[Vec<(usize, f32)>],
    cached_coords: &HashMap<PathBuf, Point2D>,
) -> Vec<Point2D> {
    let pca = pca_init_2d(items);
    let mut out = Vec::with_capacity(items.len());
    for (i, item) in items.iter().enumerate() {
        if let Some(&pt) = cached_coords.get(&item.path) {
            out.push(pt);
            continue;
        }
        let mut wx = 0.0_f32;
        let mut wy = 0.0_f32;
        let mut wsum = 0.0_f32;
        for &(nb, sim) in &neighbors[i] {
            if let Some(&nb_pt) = cached_coords.get(&items[nb].path) {
                let w = sim.max(0.05);
                wx += nb_pt.x * w;
                wy += nb_pt.y * w;
                wsum += w;
            }
        }
        if wsum > 0.0 {
            let jitter = 0.015;
            let angle = (i as f32) * 2.399_963;
            out.push(Point2D::new(
                wx / wsum + jitter * angle.cos(),
                wy / wsum + jitter * angle.sin(),
            ));
        } else {
            out.push(pca[i]);
        }
    }
    out
}

fn collect_cross_modal_bridges(
    items: &[CentroidItem],
    neighbors: &[Vec<(usize, f32)>],
) -> Vec<CrossModalBridge> {
    let mut seen: HashSet<(usize, usize)> = HashSet::new();
    let mut bridges = Vec::new();
    for (src, edges) in neighbors.iter().enumerate() {
        for &(dst, score) in edges {
            if score < BRIDGE_MIN_SCORE || items[src].kind == items[dst].kind {
                continue;
            }
            let key = if src < dst { (src, dst) } else { (dst, src) };
            if seen.insert(key) {
                bridges.push(CrossModalBridge {
                    src: key.0,
                    dst: key.1,
                    score,
                });
            }
        }
    }
    bridges.sort_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then_with(|| a.src.cmp(&b.src))
            .then_with(|| a.dst.cmp(&b.dst))
    });
    bridges.truncate(MAX_GLOBAL_BRIDGES);
    bridges
}

// ---------------------------------------------------------------------------
// Cluster Convex Hulls (Andrew's Monotone Chain)
// ---------------------------------------------------------------------------

#[expect(
    clippy::cast_precision_loss,
    reason = "cluster member counts are small integers converted for centroid mean"
)]
fn build_cluster_hulls(
    clusters: &[super::graph::TopicCluster],
    path_to_idx: &HashMap<&Path, usize>,
    positions: &[Point2D],
) -> Vec<ClusterHull> {
    clusters
        .iter()
        .filter_map(|cluster| {
            let pts: Vec<Point2D> = cluster
                .files
                .iter()
                .filter_map(|f| path_to_idx.get(f.path.as_path()).map(|&i| positions[i]))
                .collect();
            if pts.is_empty() {
                return None;
            }
            let inv = 1.0 / (pts.len() as f32);
            let centroid = Point2D::new(
                pts.iter().map(|p| p.x).sum::<f32>() * inv,
                pts.iter().map(|p| p.y).sum::<f32>() * inv,
            );
            let polygon = convex_hull(&pts);
            Some(ClusterHull {
                id: cluster.id,
                label: cluster.label.clone(),
                count: pts.len(),
                centroid,
                polygon,
            })
        })
        .collect()
}

/// Computes the counter-clockwise convex hull of `points` via Andrew's monotone chain.
pub(crate) fn convex_hull(points: &[Point2D]) -> Vec<Point2D> {
    if points.len() <= 2 {
        return points.to_vec();
    }
    let mut sorted = points.to_vec();
    sorted.sort_by(|a, b| a.x.total_cmp(&b.x).then_with(|| a.y.total_cmp(&b.y)));
    sorted.dedup_by(|a, b| (a.x - b.x).abs() < 1e-6 && (a.y - b.y).abs() < 1e-6);
    if sorted.len() <= 2 {
        return sorted;
    }

    let mut lower: Vec<Point2D> = Vec::with_capacity(sorted.len());
    for &p in &sorted {
        while lower.len() >= 2 && cross(lower[lower.len() - 2], lower[lower.len() - 1], p) <= 0.0 {
            lower.pop();
        }
        lower.push(p);
    }
    let mut upper: Vec<Point2D> = Vec::with_capacity(sorted.len());
    for &p in sorted.iter().rev() {
        while upper.len() >= 2 && cross(upper[upper.len() - 2], upper[upper.len() - 1], p) <= 0.0 {
            upper.pop();
        }
        upper.push(p);
    }
    lower.pop();
    upper.pop();
    lower.extend(upper);
    lower
}

fn cross(o: Point2D, a: Point2D, b: Point2D) -> f32 {
    (a.x - o.x) * (b.y - o.y) - (a.y - o.y) * (b.x - o.x)
}

// ---------------------------------------------------------------------------
// 2D Concept Compass Linear Projection (< 2 ms for 100k vectors)
// ---------------------------------------------------------------------------

/// Projects raw 256d `centroids` linearly onto two opposing semantic pole axes
/// (`x_axis = norm(x_pos - x_neg)` and `y_axis = norm(y_pos - y_neg)`).
///
/// Positive pole matches land toward `+NORMALIZED_EXTENT`, negative pole matches
/// toward `-NORMALIZED_EXTENT`, and neutral/orthogonal items stay centered at `0`.
pub(crate) fn project_compass_centroids(
    centroids: &[[f32; WIDTH]],
    x_neg: &[f32; WIDTH],
    x_pos: &[f32; WIDTH],
    y_neg: &[f32; WIDTH],
    y_pos: &[f32; WIDTH],
) -> Vec<Point2D> {
    if centroids.is_empty() {
        return Vec::new();
    }
    let ax = difference_axis(x_pos, x_neg);
    let ay = difference_axis(y_pos, y_neg);

    let mut raw: Vec<Point2D> = centroids
        .iter()
        .map(|centroid| {
            let x = dot(centroid, &ax);
            let y = dot(centroid, &ay);
            Point2D::new(x, y)
        })
        .collect();

    // Symmetric max-abs scaling per axis preserves true semantic sign around 0.
    let max_x = raw
        .iter()
        .map(|p| p.x.abs())
        .fold(0.0_f32, f32::max)
        .max(1e-5);
    let max_y = raw
        .iter()
        .map(|p| p.y.abs())
        .fold(0.0_f32, f32::max)
        .max(1e-5);

    for pt in &mut raw {
        pt.x = (pt.x / max_x) * NORMALIZED_EXTENT;
        pt.y = (pt.y / max_y) * NORMALIZED_EXTENT;
    }
    raw
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum ConceptPole {
    Encoded([f32; WIDTH]),
    FromFileNames([f32; WIDTH]),
}

/// Resolves a Concept Compass text pole into an L2-normalized `WIDTH`-dim vector.
///
/// Uses the shared resident `llama.cpp` inference actor when the local model
/// pack is installed; otherwise falls back to averaging centroids of indexed
/// nodes whose filenames match tokens from `phrase`.
pub(crate) fn resolve_concept_pole(
    store: &Path,
    settings: SearchSettings,
    phrase: &str,
    nodes: &[AtlasNode],
    centroids: &[[f32; WIDTH]],
) -> Result<ConceptPole> {
    let trimmed = phrase.trim();
    anyhow::ensure!(!trimmed.is_empty(), "Concept axis pole cannot be empty");
    let _lease = pack::lease(store)?;
    let encoded = pack::installed_for(store, settings.profile)
        .then(|| actor::for_store(store, settings).encode_query(trimmed));
    concept_pole(trimmed, encoded, nodes, centroids)
}

fn concept_pole(
    phrase: &str,
    encoded: Option<Result<Vec<f32>>>,
    nodes: &[AtlasNode],
    centroids: &[[f32; WIDTH]],
) -> Result<ConceptPole> {
    if let Some(encoded) = encoded {
        let direction = unit_direction(&encoded?);
        let direction = direction.context("Search model returned an invalid vector")?;
        return Ok(ConceptPole::Encoded(direction));
    }
    lexical_centroid_pole(phrase, nodes, centroids)
        .map(ConceptPole::FromFileNames)
        .with_context(|| format!("Install search model or pin a file for \"{phrase}\""))
}

fn lexical_centroid_pole(
    phrase: &str,
    nodes: &[AtlasNode],
    centroids: &[[f32; WIDTH]],
) -> Option<[f32; WIDTH]> {
    let tokens: Vec<String> = phrase
        .split(|c: char| !c.is_alphanumeric())
        .filter(|s| !s.is_empty())
        .map(str::to_lowercase)
        .collect();
    if tokens.is_empty() {
        return None;
    }
    let mut sum = [0.0_f32; WIDTH];
    let mut hits = 0usize;
    for (node, centroid) in nodes.iter().zip(centroids) {
        let name = node.path.file_name().unwrap_or_default();
        let name = name.to_string_lossy().to_lowercase();
        if tokens.iter().any(|tok| name.contains(tok)) {
            for (slot, &v) in sum.iter_mut().zip(centroid) {
                *slot += v;
            }
            hits += 1;
        }
    }
    if hits == 0 || normalize_vec(&mut sum) <= 1e-6 {
        return None;
    }
    Some(sum)
}

fn difference_axis(pos: &[f32; WIDTH], neg: &[f32; WIDTH]) -> [f32; WIDTH] {
    let mut diff = [0.0_f32; WIDTH];
    for d in 0..WIDTH {
        diff[d] = pos[d] - neg[d];
    }
    normalize_vec(&mut diff);
    diff
}

// ---------------------------------------------------------------------------
// Normalization & Math Helpers
// ---------------------------------------------------------------------------

fn axis_spread(pts: &[Point2D], get: impl Fn(Point2D) -> f32) -> f32 {
    let mut lo = f32::INFINITY;
    let mut hi = f32::NEG_INFINITY;
    for &p in pts {
        let v = get(p);
        lo = lo.min(v);
        hi = hi.max(v);
    }
    (hi - lo).max(0.0)
}

/// Centers and scales `pts` isotropically into `[-NORMALIZED_EXTENT, NORMALIZED_EXTENT]^2`.
fn normalize_positions(pts: &mut [Point2D]) {
    if pts.is_empty() {
        return;
    }
    let mut min_x = f32::INFINITY;
    let mut max_x = f32::NEG_INFINITY;
    let mut min_y = f32::INFINITY;
    let mut max_y = f32::NEG_INFINITY;
    for &p in pts.iter() {
        if p.is_finite() {
            min_x = min_x.min(p.x);
            max_x = max_x.max(p.x);
            min_y = min_y.min(p.y);
            max_y = max_y.max(p.y);
        }
    }
    if !min_x.is_finite() {
        for p in pts.iter_mut() {
            *p = Point2D::default();
        }
        return;
    }
    let cx = f32::midpoint(min_x, max_x);
    let cy = f32::midpoint(min_y, max_y);
    let half_span = ((max_x - min_x) * 0.5).max((max_y - min_y) * 0.5);
    let scale = if half_span > 1e-6 {
        NORMALIZED_EXTENT / half_span
    } else {
        1.0
    };
    for p in pts.iter_mut() {
        if p.is_finite() {
            p.x = (p.x - cx) * scale;
            p.y = (p.y - cy) * scale;
        } else {
            *p = Point2D::default();
        }
    }
}

/// Fast deterministic PRNG (zero external crate needed).
struct XorShift64(u64);

impl XorShift64 {
    const fn new(seed: u64) -> Self {
        Self(if seed == 0 {
            0x9E37_79B9_7F4A_7C15
        } else {
            seed
        })
    }

    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    #[expect(
        clippy::cast_possible_truncation,
        reason = "modulo by slice length guarantees result fits usize"
    )]
    fn next_index(&mut self, bound: usize) -> usize {
        (self.next_u64() % (bound as u64)) as usize
    }

    #[expect(
        clippy::cast_precision_loss,
        reason = "24-bit mantissa fraction maps cleanly to [-1.0, 1.0]"
    )]
    fn next_signed(&mut self) -> f32 {
        let unit = ((self.next_u64() >> 40) as f32) / ((1u32 << 24) as f32);
        unit * 2.0 - 1.0
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::AtomicBool;

    use super::{
        AtlasNode, ConceptPole, Point2D, QuadTree, assemble_atlas_layout, build_or_load_atlas,
        concept_pole, convex_hull, project_compass_centroids,
    };
    use crate::search::backend::WIDTH;
    use crate::search::pack::ModelProfile;
    use crate::search::results::MediaKind;
    use crate::search::slab::CentroidItem;

    fn noisy_axis(axis: usize, sub_axis: usize, eps: f32) -> [f32; WIDTH] {
        let mut v = [0.0_f32; WIDTH];
        v[axis] = 1.0;
        v[sub_axis] = eps;
        let norm = v.iter().map(|&x| x * x).sum::<f32>().sqrt();
        for x in &mut v {
            *x /= norm;
        }
        v
    }

    #[test]
    fn a_phrase_is_found_in_file_names_of_any_script_only_without_a_model() {
        let node = |path: &str| AtlasNode {
            path: PathBuf::from(path),
            kind: MediaKind::Text,
            size: 1,
            modified: 0,
            cluster_id: 0,
            pos: Point2D::new(0., 0.),
        };
        let nodes = [node("/ärger/meer.txt"), node("/lib/ÄRGER.txt")];
        let centroids = [noisy_axis(0, 5, 0.), noisy_axis(1, 5, 0.)];
        let found = concept_pole("Ärger", None, &nodes, &centroids).unwrap();
        let by_its_name_not_its_folders = ConceptPole::FromFileNames(centroids[1]);
        assert_eq!(found, by_its_name_not_its_folders);

        let encoded = noisy_axis(2, 5, 0.);
        let found = concept_pole("Ärger", Some(Ok(encoded.to_vec())), &nodes, &centroids);
        assert_eq!(found.unwrap(), ConceptPole::Encoded(encoded));
        for (answer, told) in [
            (Err(anyhow::anyhow!("Out of memory")), "Out of memory"),
            (Ok(Vec::new()), "Search model returned an invalid vector"),
        ] {
            let error = concept_pole("Ärger", Some(answer), &nodes, &centroids).unwrap_err();
            assert_eq!(error.to_string(), told);
        }
    }

    #[test]
    fn a_build_no_longer_wanted_stops_before_the_long_part() {
        let items = vec![
            make_item("/a.txt", MediaKind::Text, &noisy_axis(0, 5, 0.1)),
            make_item("/b.txt", MediaKind::Text, &noisy_axis(0, 6, 0.1)),
        ];
        let mut frames = 0;
        let cancel = AtomicBool::new(true);
        let layout = assemble_atlas_layout(&items, &HashMap::new(), &cancel, &mut |_| frames += 1);
        assert_eq!((layout.nodes.len(), frames), (0, 0));
    }

    fn make_item(path: &str, kind: MediaKind, centroid: &[f32; WIDTH]) -> CentroidItem {
        CentroidItem {
            path: PathBuf::from(path),
            kind,
            size: 2_048,
            modified: 100,
            centroid: *centroid,
        }
    }

    #[test]
    #[expect(
        clippy::cast_precision_loss,
        reason = "small loop and pair counts convert to f32 cleanly in unit tests"
    )]
    fn pacmap_separates_orthogonal_clusters_deterministically_and_streams_frames() {
        let mut items = Vec::new();
        for i in 0..8 {
            let eps = 0.04 * ((i + 1) as f32);
            items.push(make_item(
                &format!("/lib/ocean/wave_{i}.jpg"),
                MediaKind::Image,
                &noisy_axis(0, 10 + i, eps),
            ));
            items.push(make_item(
                &format!("/lib/synth/pad_{i}.wav"),
                MediaKind::Audio,
                &noisy_axis(1, 20 + i, eps),
            ));
            items.push(make_item(
                &format!("/lib/code/mod_{i}.rs"),
                MediaKind::Text,
                &noisy_axis(2, 30 + i, eps),
            ));
        }

        let cancel = AtomicBool::new(false);
        let mut frames = Vec::new();
        let layout_a = assemble_atlas_layout(&items, &HashMap::new(), &cancel, &mut |f| {
            frames.push(f);
        });
        let layout_b = assemble_atlas_layout(&items, &HashMap::new(), &cancel, &mut |_| {});

        assert!(
            frames.len() >= 3,
            "streams initial PCA + intermediate + final"
        );
        assert_eq!(frames.first().unwrap().step, 0);
        let last = frames.last().unwrap();
        assert_eq!(last.step, last.total_steps);
        assert_eq!(last.positions.len(), items.len());
        assert_eq!(
            layout_a.nodes, layout_b.nodes,
            "layout is 100% deterministic"
        );
        assert!(layout_a.clusters.len() >= 3);
        assert!(!layout_a.from_cache);
        assert!(
            !layout_a.neighbors[0].is_empty()
                && layout_a.neighbors[0].iter().all(|&(nb, _)| nb % 3 == 0),
            "node 0's kNN neighbors stay inside its true semantic group"
        );
        let (nearest_idx, _) = layout_a
            .quadtree
            .nearest(layout_a.nodes[0].pos, 0.01)
            .expect("quadtree indexes node 0 at its exact position");
        assert_eq!(nearest_idx, 0);

        // Verify intra-group distances are dramatically smaller than inter-group distances.
        let mut intra_sum = 0.0_f32;
        let mut intra_cnt = 0usize;
        let mut inter_sum = 0.0_f32;
        let mut inter_cnt = 0usize;
        for i in 0..layout_a.nodes.len() {
            for j in (i + 1)..layout_a.nodes.len() {
                let d = layout_a.nodes[i].pos.dist_sq(layout_a.nodes[j].pos).sqrt();
                if i % 3 == j % 3 {
                    intra_sum += d;
                    intra_cnt += 1;
                } else {
                    inter_sum += d;
                    inter_cnt += 1;
                }
            }
        }
        let mean_intra = intra_sum / (intra_cnt as f32);
        let mean_inter = inter_sum / (inter_cnt as f32);
        assert!(
            mean_inter > mean_intra * 2.5,
            "semantic groups should be well separated (intra={mean_intra:.3}, inter={mean_inter:.3})"
        );
    }

    #[test]
    fn sqlite_atlas_cache_serves_warm_start_and_places_incremental_files() {
        let dir = tempfile::tempdir().unwrap();
        let root = explorer::canonical(dir.path()).unwrap();
        let store = tempfile::tempdir().unwrap();
        let profile = ModelProfile::BalancedQ8;

        let f1 = root.join("ocean_a.jpg");
        let f2 = root.join("ocean_b.wav");
        let f3 = root.join("forest_a.txt");
        let f4 = root.join("forest_b.txt");
        for p in [&f1, &f2, &f3, &f4] {
            fs::write(p, b"data").unwrap();
        }
        let v_ocean = noisy_axis(0, 1, 0.05);
        let v_ocean_wav = noisy_axis(0, 2, 0.08);
        let v_forest = noisy_axis(3, 4, 0.05);
        let v_forest_2 = noisy_axis(3, 5, 0.08);

        crate::search::seed_vectors_for_test(
            store.path(),
            &root,
            &[
                (&f1, v_ocean.to_vec(), Vec::new()),
                (&f2, v_ocean_wav.to_vec(), Vec::new()),
                (&f3, v_forest.to_vec(), Vec::new()),
                (&f4, v_forest_2.to_vec(), Vec::new()),
            ],
        )
        .unwrap();

        let cancel = AtomicBool::new(false);
        let first = build_or_load_atlas(
            store.path(),
            profile,
            std::slice::from_ref(&root),
            &root,
            &cancel,
            |_| {},
        )
        .unwrap();
        assert!(!first.from_cache);
        assert_eq!(first.nodes.len(), 4);
        assert!(
            !first.bridges.is_empty(),
            "ocean_a.jpg <-> ocean_b.wav forms a cross-modal Image <-> Audio bridge"
        );

        // Second load hits SQLite `atlas_coords` with zero optimization steps.
        let warm = build_or_load_atlas(
            store.path(),
            profile,
            std::slice::from_ref(&root),
            &root,
            &cancel,
            |_| {},
        )
        .unwrap();
        assert!(warm.from_cache);
        assert_eq!(warm.nodes, first.nodes);

        // Adding a 5th file triggers incremental warm-start placement.
        let f5 = root.join("ocean_c.jpg");
        fs::write(&f5, b"more").unwrap();
        let v_ocean_3 = noisy_axis(0, 6, 0.06);
        crate::search::seed_vectors_for_test(
            store.path(),
            &root,
            &[
                (&f1, v_ocean.to_vec(), Vec::new()),
                (&f2, v_ocean_wav.to_vec(), Vec::new()),
                (&f3, v_forest.to_vec(), Vec::new()),
                (&f4, v_forest_2.to_vec(), Vec::new()),
                (&f5, v_ocean_3.to_vec(), Vec::new()),
            ],
        )
        .unwrap();
        let updated = build_or_load_atlas(
            store.path(),
            profile,
            std::slice::from_ref(&root),
            &root,
            &cancel,
            |_| {},
        )
        .unwrap();
        assert!(!updated.from_cache);
        assert_eq!(updated.nodes.len(), 5);
        let pos_f1 = updated.nodes.iter().find(|n| n.path == f1).unwrap().pos;
        let pos_f3 = updated.nodes.iter().find(|n| n.path == f3).unwrap().pos;
        let pos_f5 = updated.nodes.iter().find(|n| n.path == f5).unwrap().pos;
        assert!(
            pos_f5.dist_sq(pos_f1) < pos_f5.dist_sq(pos_f3),
            "incremental ocean file should land near existing ocean files"
        );
        let orig_f1 = first.nodes.iter().find(|n| n.path == f1).unwrap().pos;
        let orig_f3 = first.nodes.iter().find(|n| n.path == f3).unwrap().pos;
        assert!(
            pos_f1.dist_sq(orig_f1) < 1e-10 && pos_f3.dist_sq(orig_f3) < 1e-10,
            "existing Atlas anchors must not drift when appending one new file"
        );
    }

    #[test]
    fn subfolder_atlas_scopes_stay_isolated_from_parent_root_map() {
        let dir = tempfile::tempdir().unwrap();
        let store = tempfile::tempdir().unwrap();
        let root = explorer::canonical(dir.path()).unwrap();
        let sub_a = root.join("sub_a");
        let sub_b = root.join("sub_b");
        fs::create_dir_all(&sub_a).unwrap();
        fs::create_dir_all(&sub_b).unwrap();
        let a1 = sub_a.join("a1.jpg");
        let a2 = sub_a.join("a2.jpg");
        let b1 = sub_b.join("b1.jpg");
        let b2 = sub_b.join("b2.jpg");
        for p in [&a1, &a2, &b1, &b2] {
            fs::write(p, b"x").unwrap();
        }
        crate::search::seed_vectors_for_test(
            store.path(),
            &root,
            &[
                (&a1, noisy_axis(0, 1, 0.01).to_vec(), Vec::new()),
                (&a2, noisy_axis(0, 2, 0.04).to_vec(), Vec::new()),
                (&b1, noisy_axis(50, 3, 0.01).to_vec(), Vec::new()),
                (&b2, noisy_axis(50, 4, 0.04).to_vec(), Vec::new()),
            ],
        )
        .unwrap();

        let profile = ModelProfile::BalancedQ8;
        let cancel = AtomicBool::new(false);
        let map_a = build_or_load_atlas(
            store.path(),
            profile,
            std::slice::from_ref(&root),
            &sub_a,
            &cancel,
            |_| {},
        )
        .unwrap();
        let map_b = build_or_load_atlas(
            store.path(),
            profile,
            std::slice::from_ref(&root),
            &sub_b,
            &cancel,
            |_| {},
        )
        .unwrap();
        assert_eq!(map_a.nodes.len(), 2);
        assert_eq!(map_b.nodes.len(), 2);

        let parent = build_or_load_atlas(
            store.path(),
            profile,
            std::slice::from_ref(&root),
            &root,
            &cancel,
            |_| {},
        )
        .unwrap();
        assert!(!parent.from_cache);
        assert_eq!(parent.nodes.len(), 4);

        // Re-opening sub_a still serves sub_a's own cached map cleanly.
        let map_a_again = build_or_load_atlas(
            store.path(),
            profile,
            std::slice::from_ref(&root),
            &sub_a,
            &cancel,
            |_| {},
        )
        .unwrap();
        assert!(map_a_again.from_cache);
        assert_eq!(map_a_again.nodes, map_a.nodes);
    }

    #[test]
    fn quadtree_rect_nearest_and_polygon_match_brute_force() {
        let mut pts = Vec::new();
        for col in 0u8..10 {
            for row in 0u8..10 {
                let x = -0.9 + f32::from(col) * 0.2;
                let y = -0.9 + f32::from(row) * 0.2;
                pts.push(Point2D::new(x, y));
            }
        }
        let qt = QuadTree::build(&pts);

        // Rect query equivalence.
        let mut rect_hits = Vec::new();
        qt.query_rect(-0.35, -0.15, 0.35, 0.55, &mut rect_hits);
        rect_hits.sort_unstable();
        let expected_rect: Vec<usize> = pts
            .iter()
            .enumerate()
            .filter(|(_, p)| p.x >= -0.35 && p.x <= 0.35 && p.y >= -0.15 && p.y <= 0.55)
            .map(|(i, _)| i)
            .collect();
        assert_eq!(rect_hits, expected_rect);

        // Nearest query equivalence.
        let probe = Point2D::new(0.11, -0.29);
        let (qt_idx, qt_dist) = qt.nearest(probe, 0.3).expect("finds nearest point");
        let (brute_idx, brute_d2) = pts
            .iter()
            .enumerate()
            .map(|(i, &p)| (i, p.dist_sq(probe)))
            .min_by(|a, b| a.1.total_cmp(&b.1))
            .unwrap();
        assert_eq!(qt_idx, brute_idx);
        assert!((qt_dist - brute_d2.sqrt()).abs() < 1e-5);
        assert!(qt.nearest(Point2D::new(5.0, 5.0), 0.1).is_none());

        // Polygon (diamond lasso centered at origin).
        let diamond = [
            Point2D::new(0.0, -0.45),
            Point2D::new(0.45, 0.0),
            Point2D::new(0.0, 0.45),
            Point2D::new(-0.45, 0.0),
        ];
        let poly_hits = qt.query_polygon(&diamond);
        let expected_poly: Vec<usize> = pts
            .iter()
            .enumerate()
            .filter(|(_, p)| p.x.abs() + p.y.abs() < 0.449)
            .map(|(i, _)| i)
            .collect();
        assert_eq!(poly_hits, expected_poly);

        // Convex hull of a square plus interior point keeps the 4 corners.
        let hull = convex_hull(&[
            Point2D::new(0.0, 0.0),
            Point2D::new(1.0, 0.0),
            Point2D::new(1.0, 1.0),
            Point2D::new(0.0, 1.0),
            Point2D::new(0.5, 0.5),
        ]);
        assert_eq!(hull.len(), 4);
    }

    #[test]
    fn concept_compass_projects_positive_negative_and_neutral_poles_accurately() {
        let mut calm = [0.0_f32; WIDTH];
        calm[0] = 1.0;
        let mut energetic = [0.0_f32; WIDTH];
        energetic[1] = 1.0;
        let mut organic = [0.0_f32; WIDTH];
        organic[2] = 1.0;
        let mut technical = [0.0_f32; WIDTH];
        technical[3] = 1.0;
        let mut neutral = [0.0_f32; WIDTH];
        neutral[4] = 1.0;

        let centroids = [calm, energetic, organic, technical, neutral];
        let projected =
            project_compass_centroids(&centroids, &calm, &energetic, &organic, &technical);
        assert!(projected[0].x < -0.8, "calm sits at negative X");
        assert!(projected[1].x > 0.8, "energetic sits at positive X");
        assert!(projected[2].y < -0.8, "organic sits at negative Y");
        assert!(projected[3].y > 0.8, "technical sits at positive Y");
        assert!(
            projected[4].x.abs() < 1e-4 && projected[4].y.abs() < 1e-4,
            "neutral stays centered at origin"
        );
    }

    #[test]
    fn a_layout_that_outlives_its_index_does_not_bring_it_back() {
        let dir = tempfile::tempdir().unwrap();
        let root = explorer::canonical(dir.path()).unwrap();
        let store = tempfile::tempdir().unwrap();
        let profile = ModelProfile::BalancedQ8;
        let files = [root.join("a.txt"), root.join("b.txt")];
        for file in &files {
            fs::write(file, b"data").unwrap();
        }
        let vectors = [noisy_axis(0, 1, 0.05), noisy_axis(3, 4, 0.05)];
        crate::search::seed_vectors_for_test(
            store.path(),
            &root,
            &[
                (&files[0], vectors[0].to_vec(), Vec::new()),
                (&files[1], vectors[1].to_vec(), Vec::new()),
            ],
        )
        .unwrap();
        let index = crate::search::index::index_path(store.path(), profile, &root);
        let layout = build_or_load_atlas(
            store.path(),
            profile,
            std::slice::from_ref(&root),
            &root,
            &AtomicBool::new(false),
            |_| {
                if index.exists() {
                    crate::search::index::delete_index(&index).unwrap();
                }
            },
        )
        .unwrap();
        assert_eq!(layout.nodes.len(), 2);
        assert!(!index.exists());
    }
}

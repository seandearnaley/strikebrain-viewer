use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashSet};

use super::backend::WIDTH;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum GeodesicMode {
    #[default]
    Slerp,
    ShortestPath,
}

impl GeodesicMode {
    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::Slerp => "Slerp",
            Self::ShortestPath => "Manifold",
        }
    }
}

#[must_use]
pub(crate) fn build_geodesic_path(
    centroids: &[[f32; WIDTH]],
    neighbors: &[Vec<(usize, f32)>],
    start: usize,
    end: usize,
    steps: usize,
    mode: GeodesicMode,
) -> Vec<usize> {
    let n = centroids.len();
    if start >= n || end >= n {
        return Vec::new();
    }
    if start == end || steps <= 1 {
        return vec![start];
    }
    let steps = steps.clamp(2, n);
    match mode {
        GeodesicMode::Slerp => slerp_waypoints(centroids, start, end, steps),
        GeodesicMode::ShortestPath => manifold_shortest_path(neighbors, n, start, end, steps)
            .unwrap_or_else(|| slerp_waypoints(centroids, start, end, steps)),
    }
}

#[expect(
    clippy::cast_precision_loss,
    reason = "small storyboard step counts convert cleanly to f32"
)]
fn slerp_waypoints(
    centroids: &[[f32; WIDTH]],
    start: usize,
    end: usize,
    steps: usize,
) -> Vec<usize> {
    let a = &centroids[start];
    let b = &centroids[end];
    let dot = dot_256(a, b).clamp(-1.0, 1.0);
    let omega = dot.acos();
    let sin_omega = omega.sin();

    let mut path = Vec::with_capacity(steps);
    let mut used = HashSet::with_capacity(steps);
    path.push(start);
    used.insert(start);
    used.insert(end);

    let interior = steps.saturating_sub(2);
    for k in 1..=interior {
        let t = (k as f32) / ((steps - 1) as f32);
        let mut target = [0.0_f32; WIDTH];
        if sin_omega > 1e-4 {
            let wa = ((1.0 - t) * omega).sin() / sin_omega;
            let wb = (t * omega).sin() / sin_omega;
            for i in 0..WIDTH {
                target[i] = wa.mul_add(a[i], wb * b[i]);
            }
        } else {
            for i in 0..WIDTH {
                target[i] = (1.0 - t).mul_add(a[i], t * b[i]);
            }
        }
        let norm = target.iter().map(|&v| v * v).sum::<f32>().sqrt();
        if norm > f32::EPSILON {
            for val in &mut target {
                *val /= norm;
            }
        }

        let mut best_idx = None;
        let mut best_sim = f32::NEG_INFINITY;
        for (idx, vec) in centroids.iter().enumerate() {
            if used.contains(&idx) {
                continue;
            }
            let sim = dot_256(&target, vec);
            if sim > best_sim {
                best_sim = sim;
                best_idx = Some(idx);
            }
        }
        if let Some(pick) = best_idx {
            used.insert(pick);
            path.push(pick);
        }
    }
    path.push(end);
    path
}

#[derive(Clone, Copy)]
struct QueueEntry {
    cost: f32,
    node: usize,
}

impl PartialEq for QueueEntry {
    fn eq(&self, other: &Self) -> bool {
        self.node == other.node && self.cost.to_bits() == other.cost.to_bits()
    }
}

impl Eq for QueueEntry {}

impl PartialOrd for QueueEntry {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for QueueEntry {
    fn cmp(&self, other: &Self) -> Ordering {
        other
            .cost
            .total_cmp(&self.cost)
            .then_with(|| other.node.cmp(&self.node))
    }
}

fn manifold_shortest_path(
    neighbors: &[Vec<(usize, f32)>],
    n: usize,
    start: usize,
    end: usize,
    max_steps: usize,
) -> Option<Vec<usize>> {
    if neighbors.len() != n {
        return None;
    }
    let mut adj: Vec<Vec<(usize, f32)>> = vec![Vec::new(); n];
    for (u, list) in neighbors.iter().enumerate() {
        for &(v, sim) in list {
            if v < n && v != u {
                let weight = (1.0 - sim.clamp(0.0, 1.0)) + 0.02;
                adj[u].push((v, weight));
                adj[v].push((u, weight));
            }
        }
    }

    let mut dist = vec![f32::INFINITY; n];
    let mut prev = vec![usize::MAX; n];
    let mut heap = BinaryHeap::new();
    dist[start] = 0.0;
    heap.push(QueueEntry {
        cost: 0.0,
        node: start,
    });

    while let Some(QueueEntry { cost, node }) = heap.pop() {
        if node == end {
            break;
        }
        if cost > dist[node] {
            continue;
        }
        for &(next, w) in &adj[node] {
            let cand = cost + w;
            if cand < dist[next] {
                dist[next] = cand;
                prev[next] = node;
                heap.push(QueueEntry {
                    cost: cand,
                    node: next,
                });
            }
        }
    }

    if !dist[end].is_finite() {
        return None;
    }
    let mut rev = Vec::new();
    let mut cur = end;
    while cur != usize::MAX {
        rev.push(cur);
        if cur == start {
            break;
        }
        cur = prev[cur];
    }
    if rev.last() != Some(&start) {
        return None;
    }
    rev.reverse();

    if rev.len() <= max_steps {
        return Some(rev);
    }
    let mut sampled = Vec::with_capacity(max_steps);
    let last = rev.len() - 1;
    for step in 0..max_steps {
        let idx = (step * last) / (max_steps - 1);
        sampled.push(rev[idx]);
    }
    sampled.dedup();
    Some(sampled)
}

#[inline]
fn dot_256(a: &[f32; WIDTH], b: &[f32; WIDTH]) -> f32 {
    let mut acc = [0.0_f32; 8];
    for (ca, cb) in a.as_chunks::<8>().0.iter().zip(b.as_chunks::<8>().0) {
        for i in 0..8 {
            acc[i] = ca[i].mul_add(cb[i], acc[i]);
        }
    }
    (acc[0] + acc[1]) + (acc[2] + acc[3]) + (acc[4] + acc[5]) + (acc[6] + acc[7])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn angle_vec(rad: f32) -> [f32; WIDTH] {
        let mut v = [0.0_f32; WIDTH];
        v[0] = rad.cos();
        v[1] = rad.sin();
        v
    }

    #[test]
    fn slerp_walks_smoothly_along_arc_with_unique_waypoints() {
        let centroids = vec![
            angle_vec(0.0),
            angle_vec(0.4),
            angle_vec(0.8),
            angle_vec(1.2),
            angle_vec(1.55),
        ];
        let path = build_geodesic_path(&centroids, &[], 0, 4, 5, GeodesicMode::Slerp);
        assert_eq!(path, vec![0, 1, 2, 3, 4]);
    }

    #[test]
    fn manifold_shortest_path_follows_knn_bridge_and_falls_back_when_disconnected() {
        let centroids = vec![
            angle_vec(0.0),
            angle_vec(0.5),
            angle_vec(1.0),
            angle_vec(1.5),
        ];
        let neighbors = vec![
            vec![(1, 0.9)],
            vec![(0, 0.9), (2, 0.9)],
            vec![(1, 0.9), (3, 0.9)],
            vec![(2, 0.9)],
        ];
        let path = build_geodesic_path(&centroids, &neighbors, 0, 3, 6, GeodesicMode::ShortestPath);
        assert_eq!(path, vec![0, 1, 2, 3]);

        let disconnected = vec![vec![], vec![], vec![], vec![]];
        let fallback = build_geodesic_path(
            &centroids,
            &disconnected,
            0,
            3,
            4,
            GeodesicMode::ShortestPath,
        );
        assert_eq!(fallback.first(), Some(&0));
        assert_eq!(fallback.last(), Some(&3));
        assert_eq!(fallback.len(), 4);
    }
}

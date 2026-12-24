use std::path::PathBuf;

use super::backend::WIDTH;
use super::results::MediaKind;
use super::slab::CentroidItem;

const COVERAGE_THRESHOLD: f32 = 0.65;

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct DiffItem {
    pub path: PathBuf,
    pub kind: MediaKind,
    pub size: u64,
    pub score: f32,
    pub closest_path: Option<PathBuf>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct FolderDiffReport {
    pub folder_a: PathBuf,
    pub folder_b: PathBuf,
    pub count_a: usize,
    pub count_b: usize,
    pub overlap_pct: u8,
    pub gaps_in_b: Vec<DiffItem>,
    pub gaps_in_a: Vec<DiffItem>,
    pub outliers_a: Vec<DiffItem>,
}

#[expect(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "folder semantic overlap percentage computed over bounded file counts"
)]
#[must_use]
pub(crate) fn compare_folder_centroids(
    folder_a: PathBuf,
    items_a: &[CentroidItem],
    folder_b: PathBuf,
    items_b: &[CentroidItem],
    limit: usize,
) -> FolderDiffReport {
    let mut covered = 0_usize;
    let total = items_a.len().saturating_add(items_b.len());

    let mut gaps_in_b = Vec::with_capacity(items_a.len());
    for a in items_a {
        let (best_sim, closest) = nearest_in(&a.centroid, items_b);
        if best_sim >= COVERAGE_THRESHOLD {
            covered += 1;
        }
        gaps_in_b.push(DiffItem {
            path: a.path.clone(),
            kind: a.kind,
            size: a.size,
            score: best_sim.max(0.0),
            closest_path: closest,
        });
    }
    gaps_in_b.sort_by(|x, y| {
        x.score
            .total_cmp(&y.score)
            .then_with(|| x.path.cmp(&y.path))
    });
    gaps_in_b.truncate(limit);

    let mut gaps_in_a = Vec::with_capacity(items_b.len());
    for b in items_b {
        let (best_sim, closest) = nearest_in(&b.centroid, items_a);
        if best_sim >= COVERAGE_THRESHOLD {
            covered += 1;
        }
        gaps_in_a.push(DiffItem {
            path: b.path.clone(),
            kind: b.kind,
            size: b.size,
            score: best_sim.max(0.0),
            closest_path: closest,
        });
    }
    gaps_in_a.sort_by(|x, y| {
        x.score
            .total_cmp(&y.score)
            .then_with(|| x.path.cmp(&y.path))
    });
    gaps_in_a.truncate(limit);

    let overlap_pct = if total == 0 {
        0
    } else {
        ((covered as f32 / total as f32) * 100.0)
            .round()
            .clamp(0.0, 100.0) as u8
    };

    let outliers_a = compute_outliers(items_a, limit);

    FolderDiffReport {
        folder_a,
        folder_b,
        count_a: items_a.len(),
        count_b: items_b.len(),
        overlap_pct,
        gaps_in_b,
        gaps_in_a,
        outliers_a,
    }
}

fn nearest_in(vec: &[f32; WIDTH], pool: &[CentroidItem]) -> (f32, Option<PathBuf>) {
    let mut best = 0.0_f32;
    let mut closest = None;
    for item in pool {
        let sim = dot_256(vec, &item.centroid);
        if closest.is_none() || sim > best {
            best = sim;
            closest = Some(item.path.clone());
        }
    }
    (best, closest)
}

fn compute_outliers(items: &[CentroidItem], limit: usize) -> Vec<DiffItem> {
    if items.len() < 3 || limit == 0 {
        return Vec::new();
    }
    let mut mean = [0.0_f32; WIDTH];
    for item in items {
        for (acc, &val) in mean.iter_mut().zip(&item.centroid) {
            *acc += val;
        }
    }
    let norm = mean.iter().map(|&v| v * v).sum::<f32>().sqrt();
    if !norm.is_finite() || norm <= f32::EPSILON {
        return Vec::new();
    }
    for val in &mut mean {
        *val /= norm;
    }

    let mut out: Vec<DiffItem> = items
        .iter()
        .map(|item| DiffItem {
            path: item.path.clone(),
            kind: item.kind,
            size: item.size,
            score: dot_256(&item.centroid, &mean).clamp(0.0, 1.0),
            closest_path: None,
        })
        .collect();
    out.sort_by(|x, y| {
        x.score
            .total_cmp(&y.score)
            .then_with(|| x.path.cmp(&y.path))
    });
    out.truncate(limit);
    out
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

    fn item(name: &str, axis: usize) -> CentroidItem {
        let mut c = [0.0_f32; WIDTH];
        c[axis] = 1.0;
        CentroidItem {
            path: PathBuf::from(name),
            kind: MediaKind::Text,
            size: 100,
            modified: 1,
            centroid: c,
        }
    }

    #[test]
    fn compare_folder_centroids_detects_gaps_overlap_and_outliers() {
        let a = vec![
            item("/a/shared1.txt", 0),
            item("/a/shared2.txt", 0),
            item("/a/gap_only_a.txt", 5),
        ];
        let b = vec![item("/b/shared.txt", 0), item("/b/unique_b.txt", 9)];

        let report = compare_folder_centroids(PathBuf::from("/a"), &a, PathBuf::from("/b"), &b, 10);
        assert_eq!(report.count_a, 3);
        assert_eq!(report.count_b, 2);
        assert_eq!(report.overlap_pct, 60);
        assert_eq!(report.gaps_in_b[0].path, PathBuf::from("/a/gap_only_a.txt"));
        assert!(report.gaps_in_b[0].score < 0.05);
        assert_eq!(report.gaps_in_a[0].path, PathBuf::from("/b/unique_b.txt"));
        assert_eq!(
            report.outliers_a[0].path,
            PathBuf::from("/a/gap_only_a.txt")
        );
    }
}

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use super::backend::WIDTH;
use super::graph::graph_worker_count;
use super::slab::{CentroidItem, dot};

const COVERAGE_THRESHOLD: f32 = 0.65;

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct DiffItem {
    pub path: PathBuf,
    pub size: u64,
    pub score: f32,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Gaps {
    pub total: usize,
    pub least_like: Vec<DiffItem>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct FolderDiffReport {
    pub folder_a: PathBuf,
    pub folder_b: PathBuf,
    pub overlap_pct: usize,
    pub gaps_in_b: Gaps,
    pub gaps_in_a: Gaps,
    pub outliers_a: Vec<DiffItem>,
}

pub(crate) fn is_as_indexed(path: &Path, size: u64, modified: i64) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|meta| {
        meta.is_file()
            && meta.len() == size
            && super::index::stamp(&meta).is_ok_and(|now| now == modified)
    })
}

#[must_use]
pub(crate) fn compare_folder_centroids(
    folder_a: PathBuf,
    items_a: &[CentroidItem],
    folder_b: PathBuf,
    items_b: &[CentroidItem],
    limit: usize,
    cancel: &AtomicBool,
) -> Option<FolderDiffReport> {
    let (best_a, best_b) = best_scores(items_a, items_b, cancel)?;
    let gaps_in_b = gaps(items_a, &best_a, limit);
    let gaps_in_a = gaps(items_b, &best_b, limit);
    let total = items_a.len() + items_b.len();
    let covered = total - gaps_in_b.total - gaps_in_a.total;
    Some(FolderDiffReport {
        folder_a,
        folder_b,
        overlap_pct: (covered * 100).checked_div(total).unwrap_or(0),
        gaps_in_b,
        gaps_in_a,
        outliers_a: compute_outliers(items_a, limit),
    })
}

fn best_scores(
    a: &[CentroidItem],
    b: &[CentroidItem],
    cancel: &AtomicBool,
) -> Option<(Vec<f32>, Vec<f32>)> {
    let rows = a.len().div_ceil(graph_worker_count(a.len())).max(1);
    let score_rows = |rows: &[CentroidItem]| {
        let mut best_b = vec![0.0_f32; b.len()];
        let mut best_a = Vec::with_capacity(rows.len());
        for item in rows {
            if cancel.load(Ordering::Relaxed) {
                return None;
            }
            let mut best = 0.0_f32;
            for (other, best_other) in b.iter().zip(&mut best_b) {
                let score = dot(&item.centroid, &other.centroid);
                best = best.max(score);
                *best_other = best_other.max(score);
            }
            best_a.push(best);
        }
        Some((best_a, best_b))
    };
    std::thread::scope(|scope| {
        let workers: Vec<_> = a
            .chunks(rows)
            .map(|rows| scope.spawn(|| score_rows(rows)))
            .collect();
        let mut best = (Vec::with_capacity(a.len()), vec![0.0_f32; b.len()]);
        for worker in workers {
            let (best_a, best_b) = worker.join().expect("scoring vectors does not panic")?;
            best.0.extend(best_a);
            for (best, score) in best.1.iter_mut().zip(best_b) {
                *best = best.max(score);
            }
        }
        Some(best)
    })
}

fn gaps(items: &[CentroidItem], best: &[f32], limit: usize) -> Gaps {
    let scored = items.iter().zip(best.iter().copied());
    let missing: Vec<_> = scored
        .filter(|(_, score)| *score < COVERAGE_THRESHOLD)
        .collect();
    Gaps {
        total: missing.len(),
        least_like: lowest(missing, limit),
    }
}

fn lowest(mut scored: Vec<(&CentroidItem, f32)>, limit: usize) -> Vec<DiffItem> {
    scored.sort_by(|(a, score_a), (b, score_b)| {
        score_a.total_cmp(score_b).then_with(|| a.path.cmp(&b.path))
    });
    scored.truncate(limit);
    let items = scored.into_iter().map(|(item, score)| DiffItem {
        path: item.path.clone(),
        size: item.size,
        score,
    });
    items.collect()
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

    let scored = items
        .iter()
        .map(|item| (item, dot(&item.centroid, &mean).clamp(0.0, 1.0)));
    lowest(scored.collect(), limit)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::search::results::MediaKind;

    fn compare(a: &[CentroidItem], b: &[CentroidItem], limit: usize) -> FolderDiffReport {
        let (folder_a, folder_b) = (PathBuf::from("/a"), PathBuf::from("/b"));
        let go_on = AtomicBool::new(false);
        compare_folder_centroids(folder_a, a, folder_b, b, limit, &go_on).unwrap()
    }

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
    fn a_folder_misses_nothing_of_itself() {
        let files = [0, 5, 9].map(|axis| item(&format!("/a/{axis}.txt"), axis));
        let report = compare(&files, &files, 10);
        assert_eq!(report.overlap_pct, 100);
        assert_eq!(report.gaps_in_a, Gaps::default());
        assert_eq!(report.gaps_in_b, Gaps::default());
    }

    #[test]
    fn every_missing_file_counts_though_few_are_listed() {
        let gone: Vec<_> = (0..40)
            .map(|n| item(&format!("/a/{n:02}.txt"), 5))
            .collect();
        let report = compare(&gone, &[item("/b/other.txt", 9)], 25);
        assert_eq!(report.gaps_in_b.total, 40);
        assert_eq!(report.gaps_in_b.least_like.len(), 25);
    }

    #[test]
    fn one_missing_file_is_never_a_full_overlap() {
        let mut files = vec![item("/a/same.txt", 0); 999];
        files.push(item("/a/gap.txt", 5));
        let report = compare(&files, &[item("/b/same.txt", 0)], 25);
        assert_eq!((report.overlap_pct, report.gaps_in_b.total), (99, 1));
    }

    #[test]
    fn each_side_has_its_own_best_whatever_thread_found_it() {
        let a: Vec<_> = (0..1_000)
            .map(|n| item(&format!("/a/{n:04}.txt"), n % 200))
            .collect();
        let b: Vec<_> = (100..256)
            .map(|n| item(&format!("/b/{n}.txt"), n))
            .collect();
        let report = compare(&a, &b, 1_000);
        let missing = |gaps: &Gaps| (gaps.total, gaps.least_like[0].path.clone());
        assert_eq!(missing(&report.gaps_in_b), (500, "/a/0000.txt".into()));
        assert_eq!(missing(&report.gaps_in_a), (56, "/b/200.txt".into()));
    }

    #[test]
    fn a_comparison_told_to_stop_has_no_answer() {
        let files = [item("/a/x.txt", 0)];
        let (a, b, stop) = (PathBuf::new(), PathBuf::new(), AtomicBool::new(true));
        assert_eq!(
            compare_folder_centroids(a, &files, b, &files, 25, &stop),
            None
        );
    }

    #[test]
    fn only_a_file_as_it_was_indexed_is_as_indexed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.txt");
        std::fs::write(&path, "one").unwrap();
        let modified = crate::search::index::stamp(&path.metadata().unwrap()).unwrap();
        assert!(is_as_indexed(&path, 3, modified));
        assert!(!is_as_indexed(&path, 4, modified));
        assert!(!is_as_indexed(&path, 3, modified + 1));
        assert!(!is_as_indexed(&dir.path().join("gone"), 3, modified));
        #[cfg(unix)]
        {
            let link = dir.path().join("link.txt");
            std::os::unix::fs::symlink(&path, &link).unwrap();
            assert!(!is_as_indexed(&link, 3, modified), "a link holds no copy");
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

        let report = compare(&a, &b, 10);
        assert_eq!(report.overlap_pct, 60);
        assert_eq!((report.gaps_in_b.total, report.gaps_in_a.total), (1, 1));
        let gap = &report.gaps_in_b.least_like[0];
        assert_eq!(gap.path, PathBuf::from("/a/gap_only_a.txt"));
        assert!(gap.score < 0.05);
        assert_eq!(
            report.gaps_in_a.least_like[0].path,
            PathBuf::from("/b/unique_b.txt")
        );
        assert_eq!(
            report.outliers_a[0].path,
            PathBuf::from("/a/gap_only_a.txt")
        );
    }
}

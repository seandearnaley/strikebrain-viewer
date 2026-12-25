//! Pure squarified treemap layout (Bruls, Huizing, van Wijk) returning
//! axis-aligned pixel rectangles for one folder and optional nested children.
//!
//! When a folder has more positive-size children than the per-level tile cap,
//! the remainder folds into an explicit [`TreemapTarget::Others`] tile carrying
//! their exact summed bytes so 100% of area is conserved at every depth.

use explorer::{SizeMetric, StorageId, StorageKind, StorageReport, StorageSlice};

/// What one treemap tile represents.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum TreemapTarget {
    /// A concrete directory, file, or `[N Files]` node in the report.
    Node(StorageId),
    /// Aggregated remainder of positive-size children past the per-level tile cap.
    Others {
        /// Folder whose remaining children were folded into this tile.
        parent: StorageId,
        /// Number of folded positive-size children.
        count: usize,
        /// Exact summed bytes of all folded children for the active metric.
        bytes: u64,
    },
}

/// One laid-out tile inside a treemap canvas.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct TreemapRect {
    /// Concrete node or aggregated `Others` group represented by this rectangle.
    pub(super) target: TreemapTarget,
    /// Left offset in pixels.
    pub(super) x: f32,
    /// Top offset in pixels.
    pub(super) y: f32,
    /// Width in pixels.
    pub(super) w: f32,
    /// Height in pixels.
    pub(super) h: f32,
    /// 0 for direct children of the focused folder, 1 for nested grandchildren.
    pub(super) depth: u8,
    /// Share of the root focused folder's bytes (`0.0..=1.0`).
    pub(super) share: f32,
    /// Whether this rect acts as a framed parent header containing nested children.
    pub(super) container: bool,
}

/// One weighted input item for squarifying.
#[derive(Clone, Copy, Debug)]
struct Item {
    target: TreemapTarget,
    weight: f64,
}

/// Height reserved at the top of a large directory container for its title strip.
pub(super) const HEADER_HEIGHT: f32 = 20.0;

/// Minimum inset inside a directory container around its nested tiles.
const INNER_PAD: f32 = 2.0;

/// Minimum container dimensions required before subdividing it into grandchildren.
const NEST_MIN_W: f32 = 88.0;
const NEST_MIN_H: f32 = 64.0;

/// Maximum top-level tiles drawn at depth 0 (including an `Others` tile when capped).
pub(super) const MAX_TILES: usize = 28;

/// Maximum nested tiles drawn inside one directory container (including `Others` when capped).
const MAX_NESTED_TILES: usize = 12;

/// Computes a squarified treemap of `root`'s children within `width x height`.
/// Large directories are subdivided one level deeper so internal space hogs show immediately.
/// All positive-size children are accounted for without distorting tile areas.
#[cfg(test)]
pub(super) fn layout(
    report: &StorageReport,
    slice: &StorageSlice,
    root: StorageId,
    metric: SizeMetric,
    width: f32,
    height: f32,
) -> Vec<TreemapRect> {
    let sorted = slice.children_sorted(report, root, metric);
    layout_with_children(report, slice, root, &sorted, metric, width, height)
}

#[expect(
    clippy::cast_possible_truncation,
    reason = "shares convert f64 ratios to f32 display proportions"
)]
pub(super) fn layout_with_children(
    report: &StorageReport,
    slice: &StorageSlice,
    root: StorageId,
    sorted_children: &[StorageId],
    metric: SizeMetric,
    width: f32,
    height: f32,
) -> Vec<TreemapRect> {
    if width <= 1.0 || height <= 1.0 {
        return Vec::new();
    }
    let items = capped_items_from(report, slice, root, sorted_children, metric, MAX_TILES);
    if items.is_empty() {
        return Vec::new();
    }
    let total_f: f64 = items.iter().map(|i| i.weight).sum();
    if total_f <= 0.0 {
        return Vec::new();
    }

    let mut out = Vec::with_capacity(items.len() * 2);
    let top_rects = squarify(&items, (0.0, 0.0, width, height));
    for (item, (x, y, w, h)) in top_rects {
        let share = (item.weight / total_f).clamp(0.0, 1.0) as f32;
        if let TreemapTarget::Node(id) = item.target {
            let node = report.node(id);
            let can_nest = node.kind == StorageKind::Dir
                && w >= NEST_MIN_W
                && h >= NEST_MIN_H
                && !report.children(id).is_empty();
            if can_nest {
                let sub_items = capped_items(report, slice, id, metric, MAX_NESTED_TILES);
                if !sub_items.is_empty() {
                    out.push(TreemapRect {
                        target: item.target,
                        x,
                        y,
                        w,
                        h,
                        depth: 0,
                        share,
                        container: true,
                    });
                    let inner_x = x + INNER_PAD;
                    let inner_y = y + HEADER_HEIGHT;
                    let inner_w = (w - INNER_PAD * 2.0).max(0.0);
                    let inner_h = (h - HEADER_HEIGHT - INNER_PAD).max(0.0);
                    for (sub, (sx, sy, sw, sh)) in
                        squarify(&sub_items, (inner_x, inner_y, inner_w, inner_h))
                    {
                        if sw >= 2.0 && sh >= 2.0 {
                            out.push(TreemapRect {
                                target: sub.target,
                                x: sx,
                                y: sy,
                                w: sw,
                                h: sh,
                                depth: 1,
                                share: (sub.weight / total_f).clamp(0.0, 1.0) as f32,
                                container: false,
                            });
                        }
                    }
                    continue;
                }
            }
        }
        out.push(TreemapRect {
            target: item.target,
            x,
            y,
            w,
            h,
            depth: 0,
            share,
            container: false,
        });
    }
    out
}

/// Collects positive-size children of `parent`, keeping at most `cap` tiles and
/// folding any overflow into one [`TreemapTarget::Others`] tile so total weight
/// is strictly conserved.
fn capped_items(
    report: &StorageReport,
    slice: &StorageSlice,
    parent: StorageId,
    metric: SizeMetric,
    cap: usize,
) -> Vec<Item> {
    let sorted = slice.children_sorted(report, parent, metric);
    capped_items_from(report, slice, parent, &sorted, metric, cap)
}

#[expect(
    clippy::cast_precision_loss,
    reason = "byte counts are converted to floating point only for proportional pixel layout"
)]
fn capped_items_from(
    report: &StorageReport,
    slice: &StorageSlice,
    parent: StorageId,
    sorted_children: &[StorageId],
    metric: SizeMetric,
    cap: usize,
) -> Vec<Item> {
    let positive: Vec<(StorageId, u64)> = sorted_children
        .iter()
        .copied()
        .filter_map(|id| {
            let bytes = slice.size(report, id).get(metric);
            (bytes > 0).then_some((id, bytes))
        })
        .collect();
    if positive.len() <= cap || cap < 2 {
        return positive
            .into_iter()
            .map(|(id, bytes)| Item {
                target: TreemapTarget::Node(id),
                weight: bytes as f64,
            })
            .collect();
    }
    let keep = cap - 1;
    let mut items = Vec::with_capacity(cap);
    for &(id, bytes) in &positive[..keep] {
        items.push(Item {
            target: TreemapTarget::Node(id),
            weight: bytes as f64,
        });
    }
    let rest = &positive[keep..];
    let rest_bytes: u64 = rest
        .iter()
        .fold(0_u64, |acc, &(_, b)| acc.saturating_add(b));
    if rest_bytes > 0 {
        items.push(Item {
            target: TreemapTarget::Others {
                parent,
                count: rest.len(),
                bytes: rest_bytes,
            },
            weight: rest_bytes as f64,
        });
    }
    items
}

/// Squarifies indexed positive weights (sorted largest-first) inside `(x, y, w, h)`,
/// returning `(input_index, (x, y, w, h))` with exact area conservation.
pub(super) fn squarify_weights(
    weights: &[f64],
    bounds: (f32, f32, f32, f32),
) -> Vec<(usize, (f32, f32, f32, f32))> {
    let items: Vec<(usize, f64)> = weights
        .iter()
        .copied()
        .enumerate()
        .filter(|&(_, w)| w > 0.0)
        .collect();
    squarify_generic(&items, bounds)
}

/// Squarifies `items` (sorted largest-first) inside `(x, y, w, h)`.
fn squarify(items: &[Item], bounds: (f32, f32, f32, f32)) -> Vec<(Item, (f32, f32, f32, f32))> {
    let keyed: Vec<(Item, f64)> = items.iter().map(|&item| (item, item.weight)).collect();
    squarify_generic(&keyed, bounds)
}

#[expect(
    clippy::cast_possible_truncation,
    reason = "screen coordinates in pixels are comfortably within f32"
)]
fn squarify_generic<T: Copy>(
    items: &[(T, f64)],
    bounds: (f32, f32, f32, f32),
) -> Vec<(T, (f32, f32, f32, f32))> {
    let (mut left, mut top, mut width, mut height) = (
        f64::from(bounds.0),
        f64::from(bounds.1),
        f64::from(bounds.2),
        f64::from(bounds.3),
    );
    let mut remaining_weight: f64 = items.iter().map(|&(_, w)| w).sum();
    if remaining_weight <= 0.0 || width <= 0.0 || height <= 0.0 {
        return Vec::new();
    }

    let mut out = Vec::with_capacity(items.len());
    let mut idx = 0;
    while idx < items.len() && width > 0.0 && height > 0.0 && remaining_weight > 0.0 {
        let short = width.min(height);
        let area_scale = (width * height) / remaining_weight;
        let mut row: Vec<(T, f64)> = Vec::new();
        let mut row_area = 0.0;
        let mut best_worst = f64::INFINITY;

        while idx < items.len() {
            let candidate = items[idx];
            let cand_area = candidate.1 * area_scale;
            let new_sum = row_area + cand_area;
            let mut worst = 0.0_f64;
            for &(_, weight) in row.iter().chain(std::iter::once(&candidate)) {
                let area = weight * area_scale;
                if area <= 0.0 {
                    continue;
                }
                let s2 = short * short;
                let ratio =
                    ((s2 * area) / (new_sum * new_sum)).max((new_sum * new_sum) / (s2 * area));
                worst = worst.max(ratio);
            }
            if row.is_empty() || worst <= best_worst {
                row.push(candidate);
                row_area = new_sum;
                best_worst = worst;
                idx += 1;
            } else {
                break;
            }
        }

        let row_weight: f64 = row.iter().map(|&(_, w)| w).sum();
        if row_area <= 0.0 || row_weight <= 0.0 {
            break;
        }
        if width >= height {
            let strip_w = (row_area / height).min(width);
            let mut cursor_y = top;
            for (pos, &(item, weight)) in row.iter().enumerate() {
                let item_h = if pos + 1 == row.len() {
                    (top + height - cursor_y).max(0.0)
                } else {
                    ((weight / row_weight) * height).max(0.0)
                };
                out.push((
                    item,
                    (left as f32, cursor_y as f32, strip_w as f32, item_h as f32),
                ));
                cursor_y += item_h;
            }
            left += strip_w;
            width = (width - strip_w).max(0.0);
        } else {
            let strip_h = (row_area / width).min(height);
            let mut cursor_x = left;
            for (pos, &(item, weight)) in row.iter().enumerate() {
                let item_w = if pos + 1 == row.len() {
                    (left + width - cursor_x).max(0.0)
                } else {
                    ((weight / row_weight) * width).max(0.0)
                };
                out.push((
                    item,
                    (cursor_x as f32, top as f32, item_w as f32, strip_h as f32),
                ));
                cursor_x += item_w;
            }
            top += strip_h;
            height = (height - strip_h).max(0.0);
        }
        remaining_weight -= row_weight;
    }
    out
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::atomic::AtomicBool;

    use explorer::{KindFilter, Query, SizeMetric, StorageFilter, StorageId, scan_storage};

    use super::{MAX_NESTED_TILES, MAX_TILES, TreemapTarget, layout};

    #[test]
    fn treemap_fills_area_without_exceeding_bounds() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("big")).unwrap();
        fs::write(dir.path().join("big/a.bin"), vec![1_u8; 6000]).unwrap();
        fs::write(dir.path().join("big/b.bin"), vec![1_u8; 3000]).unwrap();
        fs::write(dir.path().join("small.txt"), vec![2_u8; 1000]).unwrap();

        let report = scan_storage(dir.path(), &AtomicBool::new(false), None).unwrap();
        let slice = report.slice(&StorageFilter::default());
        let rects = layout(
            &report,
            &slice,
            StorageId::ROOT,
            SizeMetric::Logical,
            600.0,
            400.0,
        );
        assert_ne!(rects, []);
        let top_area: f32 = rects
            .iter()
            .filter(|r| r.depth == 0)
            .map(|r| r.w * r.h)
            .sum();
        assert!((top_area - 240_000.0).abs() < 2.0, "top area {top_area}");
        for r in &rects {
            assert!(r.x >= -0.1 && r.y >= -0.1, "{r:?}");
            assert!(r.x + r.w <= 600.1 && r.y + r.h <= 400.1, "{r:?}");
        }
        assert!(
            rects.iter().any(|r| r.depth == 1),
            "nested child tiles emitted"
        );
    }

    #[test]
    fn treemap_conserves_area_past_tile_cap_at_both_depths() {
        let dir = tempfile::tempdir().unwrap();
        let count = 40;
        for i in 0..count {
            let sub = dir.path().join(format!("dir_{i:02}"));
            fs::create_dir(&sub).unwrap();
            fs::write(sub.join("data.bin"), vec![1_u8; 1000]).unwrap();
        }
        let report = scan_storage(dir.path(), &AtomicBool::new(false), None).unwrap();
        let slice = report.slice(&StorageFilter::default());
        let canvas_area = 600.0_f32 * 400.0;
        let rects = layout(
            &report,
            &slice,
            StorageId::ROOT,
            SizeMetric::Logical,
            600.0,
            400.0,
        );
        let top: Vec<_> = rects.iter().filter(|r| r.depth == 0).collect();
        assert_eq!(top.len(), MAX_TILES);
        let others = top
            .iter()
            .find(|r| matches!(r.target, TreemapTarget::Others { .. }))
            .expect("explicit Others tile");
        assert_eq!(
            others.target,
            TreemapTarget::Others {
                parent: StorageId::ROOT,
                count: count - (MAX_TILES - 1),
                bytes: ((count - (MAX_TILES - 1)) * 1000) as u64,
            }
        );
        // Each concrete tile must occupy 1/40th of canvas (not 1/28th).
        let expected_one = canvas_area / 40.0;
        let first_concrete = top
            .iter()
            .find(|r| matches!(r.target, TreemapTarget::Node(_)))
            .unwrap();
        let actual_one = first_concrete.w * first_concrete.h;
        assert!(
            (actual_one - expected_one).abs() < expected_one * 0.02,
            "expected {expected_one}, got {actual_one}"
        );
        let expected_others = canvas_area * (13.0 / 40.0);
        let actual_others = others.w * others.h;
        assert!(
            (actual_others - expected_others).abs() < expected_others * 0.02,
            "expected {expected_others}, got {actual_others}"
        );

        // Nested conservation inside one large parent folder with 20 equal subdirs.
        let nested_dir = tempfile::tempdir().unwrap();
        for i in 0..20 {
            let sub = nested_dir.path().join(format!("big/sub_{i:02}"));
            fs::create_dir_all(&sub).unwrap();
            fs::write(sub.join("f.bin"), vec![1_u8; 1000]).unwrap();
        }
        let nested_report = scan_storage(nested_dir.path(), &AtomicBool::new(false), None).unwrap();
        let nested_slice = nested_report.slice(&StorageFilter::default());
        let nested_rects = layout(
            &nested_report,
            &nested_slice,
            StorageId::ROOT,
            SizeMetric::Logical,
            600.0,
            400.0,
        );
        let depth1: Vec<_> = nested_rects.iter().filter(|r| r.depth == 1).collect();
        assert_eq!(depth1.len(), MAX_NESTED_TILES);
        assert!(depth1.iter().any(|r| matches!(
            r.target,
            TreemapTarget::Others {
                count: 9,
                bytes: 9000,
                ..
            }
        )));
    }

    #[test]
    fn treemap_respects_storage_slice_filter() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("photos")).unwrap();
        fs::create_dir_all(dir.path().join("code")).unwrap();
        fs::write(dir.path().join("photos/a.png"), vec![1_u8; 2000]).unwrap();
        fs::write(dir.path().join("code/main.rs"), vec![2_u8; 8000]).unwrap();

        let report = scan_storage(dir.path(), &AtomicBool::new(false), None).unwrap();
        let filter = StorageFilter {
            kind: KindFilter::Images,
            query: Query::default(),
            bucket: None,
        };
        let slice = report.slice(&filter);
        let rects = layout(
            &report,
            &slice,
            StorageId::ROOT,
            SizeMetric::Logical,
            600.0,
            400.0,
        );
        let top: Vec<_> = rects.iter().filter(|r| r.depth == 0).collect();
        assert_eq!(top.len(), 1);
        assert!((top[0].share - 1.0).abs() < 0.001);
    }

    #[test]
    fn treemap_handles_zero_size_and_tiny_bounds() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("empty.txt"), b"").unwrap();
        let report = scan_storage(dir.path(), &AtomicBool::new(false), None).unwrap();
        let slice = report.slice(&StorageFilter::default());
        assert_eq!(
            layout(
                &report,
                &slice,
                StorageId::ROOT,
                SizeMetric::Logical,
                0.0,
                0.0
            ),
            []
        );
        assert_eq!(
            layout(
                &report,
                &slice,
                StorageId::ROOT,
                SizeMetric::Logical,
                400.0,
                300.0
            ),
            []
        );
    }
}

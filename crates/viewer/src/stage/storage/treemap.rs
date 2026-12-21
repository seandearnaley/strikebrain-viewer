//! Pure squarified treemap layout (Bruls, Huizing, van Wijk) returning
//! axis-aligned pixel rectangles for one folder and optional nested children.

use explorer::{SizeMetric, StorageId, StorageKind, StorageReport};

/// One laid-out tile inside a treemap canvas.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct TreemapRect {
    /// Node represented by this rectangle.
    pub(super) id: StorageId,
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
    id: StorageId,
    weight: f64,
}

/// Height reserved at the top of a large directory container for its title strip.
pub(super) const HEADER_HEIGHT: f32 = 20.0;

/// Minimum inset inside a directory container around its nested tiles.
const INNER_PAD: f32 = 2.0;

/// Minimum container dimensions required before subdividing it into grandchildren.
const NEST_MIN_W: f32 = 88.0;
const NEST_MIN_H: f32 = 64.0;

/// Maximum direct children drawn individually at one level so dense folders stay crisp.
const MAX_TILES: usize = 28;

/// Computes a squarified treemap of `root`'s children within `width x height`.
/// Large directories are subdivided one level deeper so internal space hogs show immediately.
#[expect(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    reason = "byte counts are converted to floating point only for proportional pixel layout"
)]
pub(super) fn layout(
    report: &StorageReport,
    root: StorageId,
    metric: SizeMetric,
    width: f32,
    height: f32,
) -> Vec<TreemapRect> {
    if width <= 1.0 || height <= 1.0 {
        return Vec::new();
    }
    let total_bytes = report.node(root).size.get(metric);
    if total_bytes == 0 {
        return Vec::new();
    }
    let total_f = total_bytes as f64;
    let items: Vec<Item> = report
        .children_sorted(root, metric)
        .into_iter()
        .filter_map(|id| {
            let bytes = report.node(id).size.get(metric);
            (bytes > 0).then_some(Item {
                id,
                weight: bytes as f64,
            })
        })
        .take(MAX_TILES)
        .collect();

    let mut out = Vec::with_capacity(items.len() * 2);
    let top_rects = squarify(&items, (0.0, 0.0, width, height));
    for (item, (x, y, w, h)) in top_rects {
        let node = report.node(item.id);
        let share = (item.weight / total_f).clamp(0.0, 1.0) as f32;
        let can_nest = node.kind == StorageKind::Dir
            && w >= NEST_MIN_W
            && h >= NEST_MIN_H
            && !report.children(item.id).is_empty();
        if can_nest {
            let sub_items: Vec<Item> = report
                .children_sorted(item.id, metric)
                .into_iter()
                .filter_map(|cid| {
                    let bytes = report.node(cid).size.get(metric);
                    (bytes > 0).then_some(Item {
                        id: cid,
                        weight: bytes as f64,
                    })
                })
                .take(12)
                .collect();
            if !sub_items.is_empty() {
                out.push(TreemapRect {
                    id: item.id,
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
                            id: sub.id,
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
        out.push(TreemapRect {
            id: item.id,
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

/// Squarifies `items` (sorted largest-first) inside `(x, y, w, h)`.
#[expect(
    clippy::cast_possible_truncation,
    reason = "screen coordinates in pixels are comfortably within f32"
)]
fn squarify(items: &[Item], bounds: (f32, f32, f32, f32)) -> Vec<(Item, (f32, f32, f32, f32))> {
    let (mut left, mut top, mut width, mut height) = (
        f64::from(bounds.0),
        f64::from(bounds.1),
        f64::from(bounds.2),
        f64::from(bounds.3),
    );
    let mut remaining_weight: f64 = items.iter().map(|i| i.weight).sum();
    if remaining_weight <= 0.0 || width <= 0.0 || height <= 0.0 {
        return Vec::new();
    }

    let mut out = Vec::with_capacity(items.len());
    let mut idx = 0;
    while idx < items.len() && width > 0.0 && height > 0.0 && remaining_weight > 0.0 {
        let short = width.min(height);
        let area_scale = (width * height) / remaining_weight;
        let mut row: Vec<Item> = Vec::new();
        let mut row_area = 0.0;
        let mut best_worst = f64::INFINITY;

        while idx < items.len() {
            let candidate = items[idx];
            let cand_area = candidate.weight * area_scale;
            let new_sum = row_area + cand_area;
            let mut worst = 0.0_f64;
            for item in row.iter().chain(std::iter::once(&candidate)) {
                let area = item.weight * area_scale;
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

        let row_weight: f64 = row.iter().map(|i| i.weight).sum();
        if row_area <= 0.0 || row_weight <= 0.0 {
            break;
        }
        if width >= height {
            let strip_w = (row_area / height).min(width);
            let mut cursor_y = top;
            for (pos, item) in row.iter().enumerate() {
                let item_h = if pos + 1 == row.len() {
                    (top + height - cursor_y).max(0.0)
                } else {
                    ((item.weight / row_weight) * height).max(0.0)
                };
                out.push((
                    *item,
                    (left as f32, cursor_y as f32, strip_w as f32, item_h as f32),
                ));
                cursor_y += item_h;
            }
            left += strip_w;
            width = (width - strip_w).max(0.0);
        } else {
            let strip_h = (row_area / width).min(height);
            let mut cursor_x = left;
            for (pos, item) in row.iter().enumerate() {
                let item_w = if pos + 1 == row.len() {
                    (left + width - cursor_x).max(0.0)
                } else {
                    ((item.weight / row_weight) * width).max(0.0)
                };
                out.push((
                    *item,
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

    use explorer::{SizeMetric, StorageId, scan_storage};

    use super::layout;

    #[test]
    fn treemap_fills_area_without_exceeding_bounds() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("big")).unwrap();
        fs::write(dir.path().join("big/a.bin"), vec![1_u8; 6000]).unwrap();
        fs::write(dir.path().join("big/b.bin"), vec![1_u8; 3000]).unwrap();
        fs::write(dir.path().join("small.txt"), vec![2_u8; 1000]).unwrap();

        let report = scan_storage(dir.path(), &AtomicBool::new(false), None).unwrap();
        let rects = layout(&report, StorageId::ROOT, SizeMetric::Logical, 600.0, 400.0);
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
    fn treemap_handles_zero_size_and_tiny_bounds() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("empty.txt"), b"").unwrap();
        let report = scan_storage(dir.path(), &AtomicBool::new(false), None).unwrap();
        assert_eq!(
            layout(&report, StorageId::ROOT, SizeMetric::Logical, 0.0, 0.0),
            []
        );
        assert_eq!(
            layout(&report, StorageId::ROOT, SizeMetric::Logical, 400.0, 300.0),
            []
        );
    }
}

//! Instant visibility-bucket, content-kind, and text-query slicing over an
//! already-scanned [`StorageReport`], requiring zero disk I/O.

use crate::{KindFilter, Query, compare_names};

use super::{
    ExtensionStat, HiddenBucket, SizeMetric, SizePair, StorageBuckets, StorageId, StorageKind,
    StorageNode, StorageReport, TopFile,
};

/// Filter parameters applied to a [`StorageReport`] without rescanning disk.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StorageFilter {
    /// Optional visibility bucket restriction (`None` includes all buckets).
    pub bucket: Option<HiddenBucket>,
    /// Content kind filter from the sidebar (`KindFilter::All` includes every file).
    pub kind: KindFilter,
    /// Parsed sidebar filter query (include terms and `-exclude` terms).
    pub query: Query,
}

impl StorageFilter {
    /// Whether no bucket, kind, or text query filter is active.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.bucket.is_none() && self.kind == KindFilter::All && self.query.is_empty()
    }
}

/// Precomputed filtered view over one [`StorageReport`].
///
/// When `query` is empty, slicing runs in O(1) per node with zero heap
/// allocation. When `query` is non-empty, one linear pass propagates include
/// and `-exclude` matches bottom-up across the report's BFS-ordered arena.
#[derive(Clone, Debug)]
pub struct StorageSlice {
    bucket: Option<HiddenBucket>,
    kind: KindFilter,
    query_active: bool,
    matched: Vec<bool>,
    sizes: Vec<SizePair>,
}

impl StorageSlice {
    /// Builds a slice of `report` matching `filter`.
    #[must_use]
    pub fn new(report: &StorageReport, filter: &StorageFilter) -> Self {
        let bucket = filter.bucket;
        let kind = filter.kind;
        if filter.query.is_empty() {
            return Self {
                bucket,
                kind,
                query_active: false,
                matched: Vec::new(),
                sizes: Vec::new(),
            };
        }

        let n = report.node_count();
        let mut excluded = vec![false; n];
        let mut self_match = vec![false; n];
        let mut ancestor_match = vec![false; n];
        let include_empty = filter.query.include().is_empty();

        // Nodes in `StorageReport` are emitted in BFS order, so every parent
        // index is strictly smaller than its children's indices.
        for (i, node) in report.nodes.iter().enumerate() {
            if i == 0 {
                self_match[0] = include_empty;
                continue;
            }
            let parent_ix = node.parent.map_or(0, StorageId::index);
            let is_group = node.kind == StorageKind::FileGroup;
            excluded[i] =
                excluded[parent_ix] || (!is_group && filter.query.matches_excluded(&node.name));
            if !excluded[i] {
                ancestor_match[i] =
                    parent_ix > 0 && (ancestor_match[parent_ix] || self_match[parent_ix]);
                self_match[i] = if is_group {
                    include_empty
                } else {
                    filter.query.matches_included(&node.name)
                };
            }
        }

        let mut matched = vec![false; n];
        let mut sizes = vec![SizePair::default(); n];
        let mut has_excluded = vec![false; n];

        for (i, node) in report.nodes.iter().enumerate().rev() {
            if excluded[i] {
                has_excluded[i] = true;
                continue;
            }
            let children = report.children(node.id);
            let mut child_sum = SizePair::default();
            let mut any_child_matched = false;
            let mut any_child_excluded = false;
            for &cid in children {
                let cix = cid.index();
                if has_excluded[cix] {
                    any_child_excluded = true;
                }
                if matched[cix] {
                    any_child_matched = true;
                    child_sum.add_assign(sizes[cix]);
                }
            }
            has_excluded[i] = any_child_excluded;

            let base = node_base_size(node, bucket, kind);
            let non_zero = base.logical > 0 || base.allocated > 0;
            let pass_kind_bucket = (bucket.is_none() && kind == KindFilter::All) || non_zero;

            if i > 0 && (self_match[i] || ancestor_match[i]) {
                if any_child_excluded {
                    sizes[i] = child_sum;
                    matched[i] = any_child_matched;
                } else {
                    sizes[i] = base;
                    matched[i] = pass_kind_bucket;
                }
            } else if i == 0 && include_empty && !any_child_excluded {
                sizes[0] = base;
                matched[0] = pass_kind_bucket;
            } else {
                sizes[i] = child_sum;
                matched[i] = any_child_matched;
            }
        }

        Self {
            bucket,
            kind,
            query_active: true,
            matched,
            sizes,
        }
    }

    /// Whether any filter constraint (bucket, kind, or query) is active.
    #[must_use]
    pub const fn is_filtered(&self) -> bool {
        self.bucket.is_some() || !matches!(self.kind, KindFilter::All) || self.query_active
    }

    /// Sliced logical and allocated byte counts for `id`.
    #[must_use]
    pub fn size(&self, report: &StorageReport, id: StorageId) -> SizePair {
        if self.query_active {
            self.sizes[id.index()]
        } else {
            node_base_size(report.node(id), self.bucket, self.kind)
        }
    }

    /// Whether `id` passes this slice.
    #[must_use]
    pub fn is_visible(&self, report: &StorageReport, id: StorageId) -> bool {
        if self.query_active {
            return self.matched[id.index()];
        }
        if !self.is_filtered() {
            return true;
        }
        let s = node_base_size(report.node(id), self.bucket, self.kind);
        s.logical > 0 || s.allocated > 0
    }

    /// Direct children of `id` passing this slice, sorted largest-first by `metric`.
    #[must_use]
    pub fn children_sorted(
        &self,
        report: &StorageReport,
        id: StorageId,
        metric: SizeMetric,
    ) -> Vec<StorageId> {
        if !self.is_filtered() {
            return report.children_sorted(id, metric);
        }
        let other = match metric {
            SizeMetric::Allocated => SizeMetric::Logical,
            SizeMetric::Logical => SizeMetric::Allocated,
        };
        let mut children: Vec<StorageId> = report
            .children(id)
            .iter()
            .copied()
            .filter(|&cid| self.is_visible(report, cid))
            .collect();
        children.sort_by(|&a, &b| {
            let sa = self.size(report, a);
            let sb = self.size(report, b);
            sb.get(metric)
                .cmp(&sa.get(metric))
                .then_with(|| sb.get(other).cmp(&sa.get(other)))
                .then_with(|| compare_names(&report.node(a).name, &report.node(b).name))
        });
        children
    }

    /// Effective visibility buckets for `focus` under this slice.
    #[must_use]
    pub fn buckets(&self, report: &StorageReport, focus: StorageId) -> StorageBuckets {
        if !self.query_active && self.kind == KindFilter::All {
            return report.node(focus).buckets;
        }
        let mut out = StorageBuckets::default();
        self.accumulate_buckets(report, focus, &mut out);
        out
    }

    fn accumulate_buckets(&self, report: &StorageReport, id: StorageId, out: &mut StorageBuckets) {
        if !self.is_visible(report, id) {
            return;
        }
        let node = report.node(id);
        let size = self.size(report, id);
        if node.flags.is_hidden() {
            out.add(node.flags.bucket(), size);
            return;
        }
        if self.kind == KindFilter::All && size == node.size {
            out.add_assign(node.buckets);
            return;
        }
        let children = report.children(id);
        if children.is_empty() {
            out.add(HiddenBucket::Visible, size);
            return;
        }
        for &cid in children {
            self.accumulate_buckets(report, cid, out);
        }
    }
}

fn node_base_size(node: &StorageNode, bucket: Option<HiddenBucket>, kind: KindFilter) -> SizePair {
    match (bucket, kind) {
        (None, KindFilter::All) => node.size,
        (Some(b), KindFilter::All) => node.buckets.get(b),
        (None, k) => node.kinds.size_for(node.size, k),
        (Some(b), k) => {
            let kind_size = node.kinds.size_for(node.size, k);
            if node.kind == StorageKind::File {
                if node.flags.bucket() == b {
                    kind_size
                } else {
                    SizePair::default()
                }
            } else if b != HiddenBucket::Visible && node.flags.bucket() == b {
                // Ignored, .git, and Dotfile flags propagate to every descendant.
                kind_size
            } else {
                let bucket_size = node.buckets.get(b);
                SizePair {
                    logical: bucket_size.logical.min(kind_size.logical),
                    allocated: bucket_size.allocated.min(kind_size.allocated),
                }
            }
        }
    }
}

impl StorageReport {
    /// Builds a [`StorageSlice`] for `filter` without touching disk.
    #[must_use]
    pub fn slice(&self, filter: &StorageFilter) -> StorageSlice {
        StorageSlice::new(self, filter)
    }

    /// Extensions matching `filter`, paired with their effective [`SizePair`],
    /// sorted largest-first by `metric`.
    #[must_use]
    pub fn extensions_filtered(
        &self,
        metric: SizeMetric,
        filter: &StorageFilter,
    ) -> Vec<(&ExtensionStat, SizePair)> {
        let mut list: Vec<(&ExtensionStat, SizePair)> = self
            .extensions
            .iter()
            .filter_map(|stat| {
                if !filter.kind.passes(&stat.ext) {
                    return None;
                }
                if !filter.query.is_empty() {
                    let haystack = if stat.ext.is_empty() {
                        "(no ext)".to_owned()
                    } else {
                        format!(".{}", stat.ext)
                    };
                    if !filter.query.matches(&haystack) {
                        return None;
                    }
                }
                let size = filter
                    .bucket
                    .map_or(stat.size, |bucket| stat.buckets.get(bucket));
                if filter.bucket.is_some() && size.logical == 0 && size.allocated == 0 {
                    return None;
                }
                Some((stat, size))
            })
            .collect();
        list.sort_by(|(a, sa), (b, sb)| {
            sb.get(metric)
                .cmp(&sa.get(metric))
                .then_with(|| b.files.cmp(&a.files))
                .then_with(|| compare_names(&a.ext, &b.ext))
        });
        list
    }

    /// Top largest files matching `filter`, sourced from the matching
    /// [`KindFilter`] top-K pool and ranked by `metric`.
    #[must_use]
    pub fn top_files_filtered(&self, metric: SizeMetric, filter: &StorageFilter) -> Vec<&TopFile> {
        self.top_files_for(metric, filter.kind)
            .iter()
            .filter(|file| {
                filter
                    .bucket
                    .is_none_or(|bucket| file.flags.bucket() == bucket)
                    && (filter.query.is_empty() || filter.query.matches(&file.rel_path))
            })
            .collect()
    }
}

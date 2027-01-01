//! Instant visibility-bucket, content-kind, and text-query slicing over an
//! already-scanned [`StorageReport`], requiring zero disk I/O.

use crate::tree::push_lowercase;
use crate::{KindFilter, Query, compare_names};

use super::{
    ExtensionStat, HiddenBucket, SizeMetric, SizePair, StorageBuckets, StorageId, StorageKind,
    StorageNode, StorageReport, TopFile, slot_passes,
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
/// A bucket alone reads the report's own figures. A kind or a query is one
/// pass over the report, which works out what each node keeps of its bytes,
/// by bucket: every size and bucket total is then a lookup, and a folder's
/// is always the sum of what it shows.
#[derive(Clone, Debug)]
pub struct StorageSlice {
    bucket: Option<HiddenBucket>,
    kind: KindFilter,
    /// `None` with no kind and no query.
    kept: Option<Kept>,
}

/// What the kind and the query leave, by node.
#[derive(Clone, Debug)]
struct Kept {
    buckets: Vec<StorageBuckets>,
    /// Whether the node shows: it passes, or something in it does.
    shows: Vec<bool>,
}

impl Kept {
    fn new(report: &StorageReport, kind: KindFilter, query: &Query) -> Self {
        let passes = passing(report, query);
        let count = report.node_count();
        let mut kept = Self {
            buckets: vec![StorageBuckets::default(); count],
            shows: vec![false; count],
        };
        // A folder's children have larger ids: each is done before it.
        for node in report.nodes.iter().rev() {
            let ix = node.id.index();
            let (buckets, shows) = match node.kind {
                _ if !passes[ix] && node.kind != StorageKind::Dir => Default::default(),
                StorageKind::File if slot_passes(node.slot, kind) => (node.buckets, true),
                StorageKind::FileGroup => {
                    let buckets = report.group_buckets(node, kind);
                    let shows = kind == KindFilter::All || buckets.total() != SizePair::default();
                    (buckets, shows)
                }
                StorageKind::File => Default::default(),
                StorageKind::Dir | StorageKind::Unreadable => {
                    let mut buckets = StorageBuckets::default();
                    let mut shows =
                        passes[ix] && kind == KindFilter::All && !query.include().is_empty();
                    for child in report.children(node.id) {
                        buckets.add_assign(kept.buckets[child.index()]);
                        shows |= kept.shows[child.index()];
                    }
                    (buckets, shows)
                }
            };
            kept.buckets[ix] = buckets;
            kept.shows[ix] = shows;
        }
        kept
    }
}

/// Which nodes pass `query` by their names, as the sidebar's filter decides:
/// each include term is in the node's name or that of a folder above it, the
/// scanned one included, and no exclude term is in any of them. A group of
/// files has no name of its own.
fn passing(report: &StorageReport, query: &Query) -> Vec<bool> {
    let mut passes = vec![true; report.node_count()];
    let mut name = String::new();
    // A parent has a smaller id than its children: it is done before them.
    let mut found = vec![0_u64; passes.len()];
    for terms in query.include().chunks(64) {
        let every = u64::MAX >> (64 - terms.len());
        for node in &report.nodes {
            let above = node.parent.map_or(0, |parent| found[parent.index()]);
            let own = if above == every || node.kind == StorageKind::FileGroup {
                0
            } else {
                lowercase_into(&mut name, &node.name);
                (0..terms.len())
                    .filter(|&bit| name.contains(terms[bit].as_str()))
                    .fold(0, |own, bit| own | 1 << bit)
            };
            found[node.id.index()] = above | own;
            passes[node.id.index()] &= above | own == every;
        }
    }
    if !query.exclude().is_empty() {
        let mut excluded = vec![false; passes.len()];
        for node in &report.nodes {
            let ix = node.id.index();
            excluded[ix] = node.parent.is_some_and(|parent| excluded[parent.index()])
                || node.kind != StorageKind::FileGroup && {
                    lowercase_into(&mut name, &node.name);
                    query.exclude().iter().any(|term| name.contains(term))
                };
            passes[ix] &= !excluded[ix];
        }
    }
    passes
}

fn lowercase_into(lower: &mut String, name: &str) {
    lower.clear();
    push_lowercase(lower, name);
}

impl StorageSlice {
    /// Builds a slice of `report` matching `filter`.
    #[must_use]
    pub fn new(report: &StorageReport, filter: &StorageFilter) -> Self {
        let whole = filter.kind == KindFilter::All && filter.query.is_empty();
        Self {
            bucket: filter.bucket,
            kind: filter.kind,
            kept: (!whole).then(|| Kept::new(report, filter.kind, &filter.query)),
        }
    }

    /// Whether any filter constraint (bucket, kind, or query) is active.
    #[must_use]
    pub const fn is_filtered(&self) -> bool {
        self.bucket.is_some() || self.kept.is_some()
    }

    /// Sliced logical and allocated byte counts for `id`.
    #[must_use]
    pub fn size(&self, report: &StorageReport, id: StorageId) -> SizePair {
        let buckets = self.buckets(report, id);
        self.bucket
            .map_or_else(|| buckets.total(), |bucket| buckets.get(bucket))
    }

    /// Whether `id` passes this slice. Under a bucket, a node with no bytes
    /// in it does not.
    #[must_use]
    pub fn is_visible(&self, report: &StorageReport, id: StorageId) -> bool {
        let shows = self.kept.as_ref().is_none_or(|kept| kept.shows[id.index()]);
        shows && (self.bucket.is_none() || self.size(report, id) != SizePair::default())
    }

    /// How many files of the `[N Files]` group `id` pass this slice.
    #[must_use]
    pub fn group_files(&self, report: &StorageReport, id: StorageId) -> u64 {
        let group = report.groups.binary_search_by_key(&id, |(id, _)| *id);
        let Some(at) = group.ok().filter(|_| self.is_visible(report, id)) else {
            return 0;
        };
        let extensions = report.groups[at].1.extensions.iter();
        extensions
            .filter(|stat| self.kind.passes(&stat.ext))
            .map(|stat| stat.files_for(self.bucket))
            .sum()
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

    /// What the kind and the query leave of `focus`, by visibility bucket.
    #[must_use]
    pub fn buckets(&self, report: &StorageReport, focus: StorageId) -> StorageBuckets {
        match &self.kept {
            Some(kept) => kept.buckets[focus.index()],
            None => report.node(focus).buckets,
        }
    }
}

impl StorageReport {
    /// The bytes a `[N Files]` group holds of `kind`, by bucket.
    pub(super) fn group_buckets(&self, group: &StorageNode, kind: KindFilter) -> StorageBuckets {
        if kind == KindFilter::All {
            return group.buckets;
        }
        self.groups
            .binary_search_by_key(&group.id, |(id, _)| *id)
            .map_or_else(
                |_| StorageBuckets::default(),
                |at| self.groups[at].1.kinds.of(kind),
            )
    }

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
                let files = stat.files_for(filter.bucket);
                if filter.bucket.is_some() && files == 0 && size.logical == 0 && size.allocated == 0
                {
                    return None;
                }
                Some((stat, size))
            })
            .collect();
        list.sort_by(|(a, sa), (b, sb)| {
            sb.get(metric)
                .cmp(&sa.get(metric))
                .then_with(|| b.files_for(filter.bucket).cmp(&a.files_for(filter.bucket)))
                .then_with(|| compare_names(&a.ext, &b.ext))
        });
        list
    }

    /// Top largest files matching `filter`, sourced from the matching
    /// [`KindFilter`] or visibility-bucket top-K pool and ranked by `metric`.
    #[must_use]
    pub fn top_files_filtered(&self, metric: SizeMetric, filter: &StorageFilter) -> Vec<&TopFile> {
        let root = &self.node(StorageId::ROOT).name;
        let passes = |file: &TopFile| {
            let names = std::iter::once(&**root).chain(file.rel_path.split('/'));
            filter.query.matches_names(names)
        };
        let pool = match (filter.kind, filter.bucket) {
            (KindFilter::All, Some(bucket)) => self.top_files_for_bucket(metric, bucket),
            _ => self.top_files_for(metric, filter.kind),
        };
        pool.iter()
            .filter(|file| {
                filter
                    .bucket
                    .is_none_or(|bucket| file.flags.bucket() == bucket)
                    && passes(file)
            })
            .collect()
    }
}

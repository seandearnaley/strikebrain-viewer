//! Disk usage analysis: full recursive scan including `.gitignore`d folders,
//! dotfiles, and `.git`, tracking both logical file sizes and allocated space
//! on disk, with hidden-space partitioning, per-kind byte buckets, hardlink
//! deduplication, macOS `getattrlistbulk` acceleration, extension totals,
//! top files, instant zero-I/O slicing, and live progressive snapshots.

mod bulk;
mod slice;

use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap, HashSet, VecDeque};
use std::ffi::OsStr;
use std::fs;
use std::ops::Range;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};

use ignore::Match;
use ignore::gitignore::{Gitignore, GitignoreBuilder};

use crate::scan::{inside_git_work_tree, resolve_root};
use crate::tree::{extension_of, push_lowercase};
use crate::{
    Kind, KindFilter, ScanError, TreeError, compare_names, is_audio_extension, is_binary_extension,
    is_image_extension, is_video_extension,
};

pub use bulk::allocated_bytes;
pub use slice::{StorageFilter, StorageSlice};

/// Maximum number of individual direct files kept under one folder node; any
/// remaining smaller direct files fold into a synthetic `[N Files]` node.
const MAX_DIRECT_FILES: usize = 16;

/// Maximum number of largest files kept per metric: of the whole report, of
/// each kind and of each visibility bucket.
const MAX_TOP_FILES: usize = 100;

const BUCKET_SLOTS: usize = 4;

/// Maximum worker threads for storage scanning. Matches `scan/sizes.rs`: on
/// macOS, more than 5 threads doing metadata reads contend on vnode recycling.
const MAX_STORAGE_THREADS: usize = 5;

/// Queue length above which workers switch from breadth-first (discovering
/// top-level folders promptly) to depth-first (completing subtrees and keeping
/// the queue bounded).
const BFS_QUEUE_LIMIT: usize = 256;

/// Wait before emitting the very first partial snapshot so tiny folders finish
/// cleanly in one shot without an intermediate redraw while larger folders
/// paint promptly.
const FIRST_SNAPSHOT_DELAY: Duration = Duration::from_millis(80);

/// Floor and ceiling for spacing progressive snapshots. Actual delay adapts to
/// `last_build * 8` so snapshot assembly stays under ~12% of one core.
const MIN_SNAPSHOT_INTERVAL: Duration = Duration::from_millis(150);
const MAX_SNAPSHOT_INTERVAL: Duration = Duration::from_secs(8);

/// Maximum wall time a worker buffers local stats before flushing into shared
/// counters, keeping progress smooth on slow or network folders.
const FLUSH_INTERVAL: Duration = Duration::from_millis(50);

/// Folder key for the scanned root directory.
const ROOT_KEY: usize = 0;

/// Number of mutually exclusive content-kind buckets (`Images`, `Audio`, `Video`, `Text`).
const KIND_SLOTS: usize = 4;

/// Which byte measurement to display and rank by.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum SizeMetric {
    /// Bytes allocated on disk (POSIX `st_blocks * 512` / macOS `ATTR_FILE_ALLOCSIZE`,
    /// deduplicated across Unix hardlinks, or cluster-rounded on non-Unix).
    #[default]
    Allocated,
    /// Logical file length (`Metadata::len`).
    Logical,
}

/// Both logical and allocated byte counts for a file or subtree.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct SizePair {
    /// Sum of logical file lengths (`Metadata::len`).
    pub logical: u64,
    /// Sum of allocated disk bytes.
    pub allocated: u64,
}

impl SizePair {
    /// Returns the size for the requested `metric`.
    #[must_use]
    pub const fn get(self, metric: SizeMetric) -> u64 {
        match metric {
            SizeMetric::Allocated => self.allocated,
            SizeMetric::Logical => self.logical,
        }
    }

    /// Adds `other` using saturating arithmetic.
    pub const fn add_assign(&mut self, other: Self) {
        self.logical = self.logical.saturating_add(other.logical);
        self.allocated = self.allocated.saturating_add(other.allocated);
    }

    const fn sub_assign(&mut self, other: Self) {
        self.logical = self.logical.saturating_sub(other.logical);
        self.allocated = self.allocated.saturating_sub(other.allocated);
    }
}

/// Live counters emitted alongside progressive storage snapshots.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StorageProgress {
    /// Total entries visited so far (files + folders).
    pub items_seen: u64,
    /// Running logical and allocated byte totals measured so far.
    pub size: SizePair,
}

/// Exclusive primary category for every file so the partition sums to 100%.
/// Precedence: [`Self::Git`] > [`Self::Ignored`] > [`Self::Dotfile`] > [`Self::Visible`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum HiddenBucket {
    /// Regular non-hidden, non-ignored entry.
    #[default]
    Visible,
    /// Matched by `.gitignore`, `.ignore`, `.git/info/exclude`, or global git excludes.
    Ignored,
    /// Inside `.git` (or `.git` itself).
    Git,
    /// Name starts with `.` (or lives under a dot-prefixed folder) and is not `.git`/ignored.
    Dotfile,
}

impl HiddenBucket {
    pub(super) const fn index(self) -> usize {
        match self {
            Self::Visible => 0,
            Self::Ignored => 1,
            Self::Git => 2,
            Self::Dotfile => 3,
        }
    }
}

/// Why an entry is considered hidden or opaque in normal views.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct HiddenFlags(u8);

impl HiddenFlags {
    /// Normal visible entry.
    pub const NONE: Self = Self(0);
    /// Name starts with `.` or entry resides inside a dot-prefixed directory.
    pub const DOTFILE: Self = Self(1 << 0);
    /// Excluded by gitignore / ignore rules or inside an ignored directory.
    pub const IGNORED: Self = Self(1 << 1);
    /// `.git` directory or one of its descendants.
    pub const GIT_INTERNAL: Self = Self(1 << 2);

    /// Whether the entry is a dotfile or inside one.
    #[must_use]
    pub const fn is_dotfile(self) -> bool {
        self.0 & Self::DOTFILE.0 != 0
    }

    /// Whether the entry is excluded by ignore rules.
    #[must_use]
    pub const fn is_ignored(self) -> bool {
        self.0 & Self::IGNORED.0 != 0
    }

    /// Whether the entry is `.git` or inside `.git`.
    #[must_use]
    pub const fn is_git_internal(self) -> bool {
        self.0 & Self::GIT_INTERNAL.0 != 0
    }

    /// Exclusive partition bucket for summing bytes without double-counting.
    #[must_use]
    pub const fn bucket(self) -> HiddenBucket {
        if self.is_git_internal() {
            HiddenBucket::Git
        } else if self.is_ignored() {
            HiddenBucket::Ignored
        } else if self.is_dotfile() {
            HiddenBucket::Dotfile
        } else {
            HiddenBucket::Visible
        }
    }

    /// Short badge label for hidden entries.
    #[must_use]
    pub const fn label(self) -> Option<&'static str> {
        match self.bucket() {
            HiddenBucket::Git => Some(".git"),
            HiddenBucket::Ignored => Some("Ignored"),
            HiddenBucket::Dotfile => Some("Hidden"),
            HiddenBucket::Visible => None,
        }
    }

    const fn with(self, flag: Self) -> Self {
        Self(self.0 | flag.0)
    }
}

/// Partition of a node's bytes into mutually exclusive visibility buckets.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StorageBuckets {
    /// Normal files shown by default in the explorer.
    pub visible: SizePair,
    /// Files skipped by ignore rules (excluding `.git`).
    pub ignored: SizePair,
    /// Files inside `.git`.
    pub git: SizePair,
    /// Dotfiles / dot-folder contents (excluding `.git` and ignored).
    pub dotfile: SizePair,
}

impl StorageBuckets {
    /// Returns the bytes in `bucket`.
    #[must_use]
    pub const fn get(self, bucket: HiddenBucket) -> SizePair {
        match bucket {
            HiddenBucket::Visible => self.visible,
            HiddenBucket::Ignored => self.ignored,
            HiddenBucket::Git => self.git,
            HiddenBucket::Dotfile => self.dotfile,
        }
    }

    /// Total bytes across all four buckets.
    #[must_use]
    pub const fn total(self) -> SizePair {
        SizePair {
            logical: self
                .visible
                .logical
                .saturating_add(self.ignored.logical)
                .saturating_add(self.git.logical)
                .saturating_add(self.dotfile.logical),
            allocated: self
                .visible
                .allocated
                .saturating_add(self.ignored.allocated)
                .saturating_add(self.git.allocated)
                .saturating_add(self.dotfile.allocated),
        }
    }

    /// Total non-visible bytes (`ignored + git + dotfile`).
    #[must_use]
    pub const fn hidden(self) -> SizePair {
        SizePair {
            logical: self
                .ignored
                .logical
                .saturating_add(self.git.logical)
                .saturating_add(self.dotfile.logical),
            allocated: self
                .ignored
                .allocated
                .saturating_add(self.git.allocated)
                .saturating_add(self.dotfile.allocated),
        }
    }

    pub(super) const fn add(&mut self, bucket: HiddenBucket, size: SizePair) {
        match bucket {
            HiddenBucket::Visible => self.visible.add_assign(size),
            HiddenBucket::Ignored => self.ignored.add_assign(size),
            HiddenBucket::Git => self.git.add_assign(size),
            HiddenBucket::Dotfile => self.dotfile.add_assign(size),
        }
    }

    pub(super) const fn add_assign(&mut self, other: Self) {
        self.visible.add_assign(other.visible);
        self.ignored.add_assign(other.ignored);
        self.git.add_assign(other.git);
        self.dotfile.add_assign(other.dotfile);
    }

    const fn sub(&mut self, bucket: HiddenBucket, size: SizePair) {
        match bucket {
            HiddenBucket::Visible => self.visible.sub_assign(size),
            HiddenBucket::Ignored => self.ignored.sub_assign(size),
            HiddenBucket::Git => self.git.sub_assign(size),
            HiddenBucket::Dotfile => self.dotfile.sub_assign(size),
        }
    }

    const fn sub_assign(&mut self, other: Self) {
        self.visible.sub_assign(other.visible);
        self.ignored.sub_assign(other.ignored);
        self.git.sub_assign(other.git);
        self.dotfile.sub_assign(other.dotfile);
    }
}

/// Bytes by content kind, in the slots of [`kind_filter_index`], and within
/// each by visibility. Known binary formats ([`is_binary_extension`])
/// are in none.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct KindBuckets([StorageBuckets; KIND_SLOTS]);

impl KindBuckets {
    fn add(&mut self, slot: Option<u8>, bucket: HiddenBucket, size: SizePair) {
        if let Some(slot) = slot {
            self.0[usize::from(slot)].add(bucket, size);
        }
    }

    /// The bytes of `kind`; none for [`KindFilter::All`], which has no slot.
    fn of(&self, kind: KindFilter) -> StorageBuckets {
        kind_filter_index(kind).map_or_else(StorageBuckets::default, |slot| self.0[slot])
    }
}

/// Whether a file in this content slot passes `kind`.
fn slot_passes(slot: Option<u8>, kind: KindFilter) -> bool {
    kind_filter_index(kind).is_none_or(|wanted| slot.map(usize::from) == Some(wanted))
}

fn kind_slot_for_ext(ext: &str) -> Option<u8> {
    if is_image_extension(ext) {
        Some(0)
    } else if is_audio_extension(ext) {
        Some(1)
    } else if is_video_extension(ext) {
        Some(2)
    } else if !is_binary_extension(ext) {
        Some(3)
    } else {
        None
    }
}

const fn kind_filter_index(kind: KindFilter) -> Option<usize> {
    match kind {
        KindFilter::All => None,
        KindFilter::Images => Some(0),
        KindFilter::Audio => Some(1),
        KindFilter::Video => Some(2),
        KindFilter::Text => Some(3),
    }
}

/// Identifier of one node in a [`StorageReport`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct StorageId(u32);

impl StorageId {
    /// The scanned root node.
    pub const ROOT: Self = Self(0);

    /// Wraps a raw id.
    #[must_use]
    pub const fn new(raw: u32) -> Self {
        Self(raw)
    }

    /// Returns the array index of this id.
    #[must_use]
    pub const fn index(self) -> usize {
        self.0 as usize
    }
}

/// Kind of entry in a [`StorageReport`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum StorageKind {
    /// Directory with measured subtree totals.
    Dir,
    /// Individual direct file (or symlink).
    File,
    /// Synthetic bucket holding direct files beyond the per-folder display limit.
    FileGroup,
    /// Directory whose listing could not be read.
    Unreadable,
}

/// One node (folder, file, or `[N Files]` group) in a [`StorageReport`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StorageNode {
    /// This node's id.
    pub id: StorageId,
    /// Parent folder id, or `None` for the root.
    pub parent: Option<StorageId>,
    /// Display name (or `[N Files]` for [`StorageKind::FileGroup`]).
    pub name: Arc<str>,
    /// Path relative to [`StorageReport::root`] with `/` separators. Empty for root and file groups.
    pub rel_path: Arc<str>,
    /// What kind of node this represents.
    pub kind: StorageKind,
    /// Total logical and allocated bytes in this subtree.
    pub size: SizePair,
    /// Mutually exclusive partition of `size` by visibility.
    pub buckets: StorageBuckets,
    /// Total file (and symlink) count in this subtree.
    pub files: u64,
    /// Total descendant folder count (excluding self).
    pub folders: u64,
    /// Hidden classification of this node itself.
    pub flags: HiddenFlags,
    /// A file's content slot ([`kind_filter_index`]).
    slot: Option<u8>,
    children: Range<usize>,
}

/// Aggregated space usage for one lowercase file extension (`""` means no extension).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExtensionStat {
    /// Lowercase extension without leading dot, or `""` for extensionless files.
    pub ext: Arc<str>,
    /// Total bytes across all files with this extension.
    pub size: SizePair,
    /// Visibility bucket partition across all files with this extension.
    pub buckets: StorageBuckets,
    /// Number of files with this extension.
    pub files: u64,
    /// Per-visibility-bucket file counts (`[visible, ignored, git, dotfile]`).
    pub bucket_files: [u64; 4],
}

impl ExtensionStat {
    /// Returns the number of files matching `bucket`, or total files when `None`.
    #[must_use]
    pub const fn files_for(&self, bucket: Option<HiddenBucket>) -> u64 {
        match bucket {
            Some(b) => self.bucket_files[b.index()],
            None => self.files,
        }
    }
}

/// One of the largest files discovered in a storage scan.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TopFile {
    /// Path relative to [`StorageReport::root`] with `/` separators.
    pub rel_path: Arc<str>,
    /// File name.
    pub name: Arc<str>,
    /// Lowercase extension without leading dot.
    pub ext: Arc<str>,
    /// Logical and allocated bytes.
    pub size: SizePair,
    /// Hidden classification of this file.
    pub flags: HiddenFlags,
    native_rel_path: Option<Box<Path>>,
}

#[derive(Clone, Debug, Default)]
struct GroupData {
    kinds: KindBuckets,
    extensions: Vec<ExtensionStat>,
    ignored: Vec<Arc<str>>,
}

/// Complete or partial disk usage snapshot of one root directory (or single file).
#[derive(Clone, Debug)]
pub struct StorageReport {
    root: PathBuf,
    nodes: Vec<StorageNode>,
    native_names: Vec<(StorageId, Box<OsStr>)>,
    child_ids: Vec<StorageId>,
    /// What each `[N Files]` group holds by kind and extension, in id order.
    groups: Vec<(StorageId, Box<GroupData>)>,
    extensions: Vec<ExtensionStat>,
    top_allocated: Vec<TopFile>,
    top_logical: Vec<TopFile>,
    top_allocated_by_kind: [Vec<TopFile>; KIND_SLOTS],
    top_logical_by_kind: [Vec<TopFile>; KIND_SLOTS],
    top_allocated_by_bucket: [Vec<TopFile>; BUCKET_SLOTS],
    top_logical_by_bucket: [Vec<TopFile>; BUCKET_SLOTS],
    unreadable_count: u64,
}

impl StorageReport {
    /// Canonical path of the scanned root.
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Returns the node for `id`.
    ///
    /// # Panics
    ///
    /// Panics if `id` is out of bounds for this report.
    #[must_use]
    pub fn node(&self, id: StorageId) -> &StorageNode {
        &self.nodes[id.index()]
    }

    /// Total number of nodes in the report.
    #[must_use]
    pub fn node_count(&self) -> usize {
        self.nodes.len()
    }

    /// Direct child ids of `id`, in arbitrary stored order.
    #[must_use]
    pub fn children(&self, id: StorageId) -> &[StorageId] {
        let range = self.nodes[id.index()].children.clone();
        &self.child_ids[range]
    }

    /// Direct child ids of `id`, sorted largest-first by `metric`, then by the
    /// other metric descending, then naturally by name ascending.
    #[must_use]
    pub fn children_sorted(&self, id: StorageId, metric: SizeMetric) -> Vec<StorageId> {
        let other = match metric {
            SizeMetric::Allocated => SizeMetric::Logical,
            SizeMetric::Logical => SizeMetric::Allocated,
        };
        let mut children = self.children(id).to_vec();
        children.sort_by(|&a, &b| {
            let na = &self.nodes[a.index()];
            let nb = &self.nodes[b.index()];
            nb.size
                .get(metric)
                .cmp(&na.size.get(metric))
                .then_with(|| nb.size.get(other).cmp(&na.size.get(other)))
                .then_with(|| compare_names(&na.name, &nb.name))
        });
        children
    }

    /// Ancestor chain from [`StorageId::ROOT`] down to and including `id`.
    #[must_use]
    pub fn ancestors(&self, id: StorageId) -> Vec<StorageId> {
        let mut chain = Vec::new();
        let mut cursor = Some(id);
        while let Some(node_id) = cursor {
            chain.push(node_id);
            cursor = self.nodes[node_id.index()].parent;
        }
        chain.reverse();
        chain
    }

    fn native_name(&self, id: StorageId) -> &OsStr {
        self.native_names
            .binary_search_by_key(&id, |(named, _)| *named)
            .map_or_else(
                |_| OsStr::new(&*self.nodes[id.index()].name),
                |at| &*self.native_names[at].1,
            )
    }

    /// Resolves an absolute path inside [`Self::root`] to its node id, if stored.
    #[must_use]
    pub fn node_for_abs(&self, abs: &Path) -> Option<StorageId> {
        let below = abs.strip_prefix(&self.root).ok()?;
        let mut node = StorageId::ROOT;
        for part in below.components() {
            let Component::Normal(name) = part else {
                return None;
            };
            node = self.children(node).iter().copied().find(|&child| {
                self.node(child).kind != StorageKind::FileGroup && self.native_name(child) == name
            })?;
        }
        Some(node)
    }

    /// The bucket of the file at `abs`, if the report has it, folded away or not.
    #[must_use]
    pub fn file_bucket(&self, abs: &Path) -> Option<HiddenBucket> {
        if let Some(id) = self.node_for_abs(abs) {
            return Some(self.node(id).flags.bucket());
        }
        let folder = self.node_for_abs(abs.parent()?)?;
        let name = abs.file_name()?.to_string_lossy();
        let mut children = self.children(folder).iter();
        let group = children.find(|&&child| self.node(child).kind == StorageKind::FileGroup)?;
        let at = self
            .groups
            .binary_search_by_key(group, |(id, _)| *id)
            .ok()?;
        let mut flags = self.node(folder).flags.with(name_flags(&name));
        let ignored = &self.groups[at].1.ignored;
        if ignored
            .binary_search_by(|held| (**held).cmp(&*name))
            .is_ok()
        {
            flags = flags.with(HiddenFlags::IGNORED);
        }
        Some(flags.bucket())
    }

    /// Returns the absolute path of `id` on disk. For [`StorageKind::FileGroup`],
    /// returns the parent folder's path.
    #[must_use]
    pub fn abs_path(&self, id: StorageId) -> PathBuf {
        let mut path = self.root.clone();
        let below_root = self.ancestors(id).into_iter().skip(1);
        path.extend(
            below_root
                .filter(|&id| self.node(id).kind != StorageKind::FileGroup)
                .map(|id| self.native_name(id)),
        );
        path
    }

    /// Returns the absolute path of `file` on disk.
    #[must_use]
    pub fn top_file_path(&self, file: &TopFile) -> PathBuf {
        if self.node(StorageId::ROOT).kind == StorageKind::File {
            return self.root.clone();
        }
        file.native_rel_path.as_deref().map_or_else(
            || {
                let mut path = self.root.clone();
                path.extend(file.rel_path.split('/'));
                path
            },
            |rel| self.root.join(rel),
        )
    }

    /// Largest files across the scanned root ranked by `metric`.
    #[must_use]
    pub fn top_files(&self, metric: SizeMetric) -> &[TopFile] {
        match metric {
            SizeMetric::Allocated => &self.top_allocated,
            SizeMetric::Logical => &self.top_logical,
        }
    }

    /// Largest files matching `kind` across the scanned root ranked by `metric`.
    #[must_use]
    pub fn top_files_for(&self, metric: SizeMetric, kind: KindFilter) -> &[TopFile] {
        let Some(slot) = kind_filter_index(kind) else {
            return self.top_files(metric);
        };
        match metric {
            SizeMetric::Allocated => &self.top_allocated_by_kind[slot],
            SizeMetric::Logical => &self.top_logical_by_kind[slot],
        }
    }

    /// Largest files in `bucket` across the scanned root ranked by `metric`.
    #[must_use]
    pub fn top_files_for_bucket(&self, metric: SizeMetric, bucket: HiddenBucket) -> &[TopFile] {
        let slot = bucket.index();
        match metric {
            SizeMetric::Allocated => &self.top_allocated_by_bucket[slot],
            SizeMetric::Logical => &self.top_logical_by_bucket[slot],
        }
    }

    /// Total count of unreadable folders discovered.
    #[must_use]
    pub const fn unreadable_count(&self) -> u64 {
        self.unreadable_count
    }

    /// Prunes `removed` and their descendants in memory, or `None` if unchanged.
    #[must_use]
    pub fn without_paths(&self, removed: &[PathBuf]) -> Option<Self> {
        let relevant: Vec<&Path> = removed
            .iter()
            .map(PathBuf::as_path)
            .filter(|path| *path != self.root && path.starts_with(&self.root))
            .collect();
        if relevant.is_empty() {
            return None;
        }
        let matches_removed = |candidate: &Path| {
            relevant
                .iter()
                .any(|&target| candidate == target || candidate.starts_with(target))
        };

        let (removed_mask, mut any_change) = self.mark_removed_nodes(&relevant);
        let folded = self.collect_folded_removals(&removed_mask, &matches_removed);
        any_change |= folded.any_change;
        if !any_change && !self.any_extra_top_removed(&matches_removed) {
            return None;
        }
        let mut ext_deltas = folded.ext_deltas;
        let mut group_ext_removals: Vec<&ExtensionStat> = Vec::new();
        for (ix, node) in self.nodes.iter().enumerate() {
            if !removed_mask[ix] {
                continue;
            }
            if node.kind == StorageKind::File {
                ext_deltas.push((ext_of(&node.name), node.flags.bucket(), node.size));
            } else if node.kind == StorageKind::FileGroup
                && let Ok(at) = self.groups.binary_search_by_key(&node.id, |(id, _)| *id)
            {
                group_ext_removals.extend(self.groups[at].1.extensions.iter());
            }
        }

        let compacted = self.compact_after_prune(&removed_mask, &folded.group_delta);
        let extensions = prune_extensions(&self.extensions, ext_deltas, &group_ext_removals);
        let filter_top = |list: &[TopFile]| -> Vec<TopFile> {
            list.iter()
                .filter(|tf| !matches_removed(&self.top_file_path(tf)))
                .cloned()
                .collect()
        };

        Some(Self {
            root: self.root.clone(),
            nodes: compacted.nodes,
            native_names: compacted.native_names,
            child_ids: compacted.child_ids,
            groups: compacted.groups,
            extensions,
            top_allocated: filter_top(&self.top_allocated),
            top_logical: filter_top(&self.top_logical),
            top_allocated_by_kind: std::array::from_fn(|i| {
                filter_top(&self.top_allocated_by_kind[i])
            }),
            top_logical_by_kind: std::array::from_fn(|i| filter_top(&self.top_logical_by_kind[i])),
            top_allocated_by_bucket: std::array::from_fn(|i| {
                filter_top(&self.top_allocated_by_bucket[i])
            }),
            top_logical_by_bucket: std::array::from_fn(|i| {
                filter_top(&self.top_logical_by_bucket[i])
            }),
            unreadable_count: compacted.unreadable_count,
        })
    }

    fn mark_removed_nodes(&self, relevant: &[&Path]) -> (Vec<bool>, bool) {
        let mut removed_mask = vec![false; self.nodes.len()];
        let mut any_change = false;
        for &path in relevant {
            if let Some(id) = self.node_for_abs(path)
                && id != StorageId::ROOT
                && !removed_mask[id.index()]
            {
                let mut stack = vec![id];
                while let Some(cur) = stack.pop() {
                    if removed_mask[cur.index()] {
                        continue;
                    }
                    removed_mask[cur.index()] = true;
                    stack.extend_from_slice(self.children(cur));
                }
                any_change = true;
            }
        }
        (removed_mask, any_change)
    }

    fn collect_folded_removals(
        &self,
        removed_mask: &[bool],
        matches_removed: &impl Fn(&Path) -> bool,
    ) -> FoldedRemovals {
        let mut group_delta: HashMap<StorageId, GroupDelta> = HashMap::new();
        let mut ext_deltas: Vec<ExtDelta> = Vec::new();
        let mut seen_folded: HashSet<PathBuf> = HashSet::new();
        let mut any_change = false;
        let all_tops = self
            .top_allocated
            .iter()
            .chain(&self.top_logical)
            .chain(self.top_allocated_by_kind.iter().flatten())
            .chain(self.top_logical_by_kind.iter().flatten())
            .chain(self.top_allocated_by_bucket.iter().flatten())
            .chain(self.top_logical_by_bucket.iter().flatten());
        for tf in all_tops {
            let abs = self.top_file_path(tf);
            if !matches_removed(&abs) {
                continue;
            }
            any_change = true;
            if self.node_for_abs(&abs).is_none() && seen_folded.insert(abs.clone()) {
                let Some(parent_id) = abs.parent().and_then(|p| self.node_for_abs(p)) else {
                    continue;
                };
                if removed_mask[parent_id.index()] {
                    continue;
                }
                let bucket = tf.flags.bucket();
                ext_deltas.push((Arc::clone(&tf.ext), bucket, tf.size));
                if let Some(&group_id) = self
                    .children(parent_id)
                    .iter()
                    .find(|&&cid| self.node(cid).kind == StorageKind::FileGroup)
                {
                    let entry = group_delta.entry(group_id).or_default();
                    entry.buckets.add(bucket, tf.size);
                    entry.kinds.add(kind_slot_for_ext(&tf.ext), bucket, tf.size);
                    entry
                        .ext_deltas
                        .push((Arc::clone(&tf.ext), bucket, tf.size));
                    entry.files += 1;
                }
            }
        }
        FoldedRemovals {
            group_delta,
            ext_deltas,
            any_change,
        }
    }

    fn any_extra_top_removed(&self, matches_removed: &impl Fn(&Path) -> bool) -> bool {
        self.top_allocated_by_kind
            .iter()
            .chain(&self.top_logical_by_kind)
            .chain(&self.top_allocated_by_bucket)
            .chain(&self.top_logical_by_bucket)
            .flatten()
            .any(|tf| matches_removed(&self.top_file_path(tf)))
    }

    fn compact_after_prune(
        &self,
        removed_mask: &[bool],
        group_delta: &HashMap<StorageId, GroupDelta>,
    ) -> CompactedNodes {
        let mut old_to_new: Vec<Option<StorageId>> = vec![None; self.nodes.len()];
        let mut new_nodes: Vec<StorageNode> = Vec::with_capacity(self.nodes.len());
        let mut new_native_names: Vec<(StorageId, Box<OsStr>)> = Vec::new();
        let mut new_groups: Vec<(StorageId, Box<GroupData>)> = Vec::new();

        for (ix, old) in self.nodes.iter().enumerate() {
            if removed_mask[ix] {
                continue;
            }
            let mut node = old.clone();
            let new_id =
                StorageId::new(u32::try_from(new_nodes.len()).expect("pruned report fits in u32"));
            if node.kind == StorageKind::FileGroup
                && !self.update_group_node(old.id, new_id, &mut node, group_delta, &mut new_groups)
            {
                continue;
            }
            old_to_new[ix] = Some(new_id);
            node.id = new_id;
            node.parent = old.parent.and_then(|p| old_to_new[p.index()]);
            node.children = 0..0;
            if let Ok(at) = self
                .native_names
                .binary_search_by_key(&old.id, |(id, _)| *id)
            {
                new_native_names.push((new_id, self.native_names[at].1.clone()));
            }
            new_nodes.push(node);
        }

        let mut buckets_by_parent: Vec<Vec<StorageId>> = vec![Vec::new(); new_nodes.len()];
        for node in &new_nodes {
            if let Some(parent) = node.parent {
                buckets_by_parent[parent.index()].push(node.id);
            }
        }
        let mut new_child_ids = Vec::with_capacity(new_nodes.len());
        for (ix, children) in buckets_by_parent.into_iter().enumerate() {
            let start = new_child_ids.len();
            new_child_ids.extend(children);
            new_nodes[ix].children = start..new_child_ids.len();
        }

        let unreadable_count = rollup_pruned_nodes(&mut new_nodes, &new_child_ids);
        CompactedNodes {
            nodes: new_nodes,
            native_names: new_native_names,
            child_ids: new_child_ids,
            groups: new_groups,
            unreadable_count,
        }
    }

    fn update_group_node(
        &self,
        old_id: StorageId,
        new_id: StorageId,
        node: &mut StorageNode,
        group_delta: &HashMap<StorageId, GroupDelta>,
        new_groups: &mut Vec<(StorageId, Box<GroupData>)>,
    ) -> bool {
        if let Some(delta) = group_delta.get(&old_id) {
            node.files = node.files.saturating_sub(delta.files);
            if node.files == 0 {
                return false;
            }
            node.buckets.sub_assign(delta.buckets);
            node.size = node.buckets.total();
            node.flags = group_flags(node.buckets);
            node.name = match node.files {
                1 => Arc::from("[1 File]"),
                count => Arc::from(format!("[{count} Files]")),
            };
            if let Ok(at) = self.groups.binary_search_by_key(&old_id, |(id, _)| *id) {
                let mut data = (*self.groups[at].1).clone();
                for slot in 0..KIND_SLOTS {
                    data.kinds.0[slot].sub_assign(delta.kinds.0[slot]);
                }
                data.extensions = prune_extensions(&data.extensions, delta.ext_deltas.clone(), &[]);
                new_groups.push((new_id, Box::new(data)));
            }
        } else if let Ok(at) = self.groups.binary_search_by_key(&old_id, |(id, _)| *id) {
            new_groups.push((new_id, self.groups[at].1.clone()));
        }
        true
    }
}

type ExtDelta = (Arc<str>, HiddenBucket, SizePair);

#[derive(Default)]
struct GroupDelta {
    buckets: StorageBuckets,
    kinds: KindBuckets,
    ext_deltas: Vec<ExtDelta>,
    files: u64,
}

struct FoldedRemovals {
    group_delta: HashMap<StorageId, GroupDelta>,
    ext_deltas: Vec<ExtDelta>,
    any_change: bool,
}

struct CompactedNodes {
    nodes: Vec<StorageNode>,
    native_names: Vec<(StorageId, Box<OsStr>)>,
    child_ids: Vec<StorageId>,
    groups: Vec<(StorageId, Box<GroupData>)>,
    unreadable_count: u64,
}

fn rollup_pruned_nodes(nodes: &mut [StorageNode], child_ids: &[StorageId]) -> u64 {
    let mut unreadable_count = 0_u64;
    for ix in (0..nodes.len()).rev() {
        match nodes[ix].kind {
            StorageKind::Dir => {
                let range = nodes[ix].children.clone();
                let mut buckets = StorageBuckets::default();
                let mut files = 0_u64;
                let mut folders = 0_u64;
                for &child_id in &child_ids[range] {
                    let child = &nodes[child_id.index()];
                    buckets.add_assign(child.buckets);
                    files = files.saturating_add(child.files);
                    if matches!(child.kind, StorageKind::Dir | StorageKind::Unreadable) {
                        folders = folders.saturating_add(1).saturating_add(child.folders);
                    }
                }
                nodes[ix].buckets = buckets;
                nodes[ix].size = buckets.total();
                nodes[ix].files = files;
                nodes[ix].folders = folders;
            }
            StorageKind::Unreadable => {
                unreadable_count += 1;
            }
            StorageKind::File | StorageKind::FileGroup => {}
        }
    }
    unreadable_count
}

fn prune_extensions(
    extensions: &[ExtensionStat],
    ext_deltas: Vec<(Arc<str>, HiddenBucket, SizePair)>,
    group_ext_removals: &[&ExtensionStat],
) -> Vec<ExtensionStat> {
    let mut out = extensions.to_vec();
    if ext_deltas.is_empty() && group_ext_removals.is_empty() {
        return out;
    }
    let ext_index: HashMap<Arc<str>, usize> = out
        .iter()
        .enumerate()
        .map(|(i, stat)| (Arc::clone(&stat.ext), i))
        .collect();
    for (ext, bucket, size) in ext_deltas {
        if let Some(&idx) = ext_index.get(&ext) {
            let stat = &mut out[idx];
            stat.size.sub_assign(size);
            stat.buckets.sub(bucket, size);
            stat.files = stat.files.saturating_sub(1);
            let bi = bucket.index();
            stat.bucket_files[bi] = stat.bucket_files[bi].saturating_sub(1);
        }
    }
    for removed in group_ext_removals {
        if let Some(&idx) = ext_index.get(&removed.ext) {
            let stat = &mut out[idx];
            stat.size.sub_assign(removed.size);
            stat.buckets.sub_assign(removed.buckets);
            stat.files = stat.files.saturating_sub(removed.files);
            for (dst_c, src_c) in stat.bucket_files.iter_mut().zip(removed.bucket_files) {
                *dst_c = dst_c.saturating_sub(src_c);
            }
        }
    }
    out.retain(|stat| stat.files > 0 || stat.size.logical > 0 || stat.size.allocated > 0);
    out
}

/// Scans `root` for full disk usage, including `.gitignore`d files, dotfiles,
/// and `.git`, without following symlinks. Hardlinked inodes are counted once
/// in `allocated` bytes and per-entry in `logical` bytes.
///
/// Pass `progress` to observe entry counts from another thread while the scan
/// runs. Setting `cancel` aborts the walk and returns [`ScanError::Cancelled`].
///
/// # Errors
///
/// Returns [`ScanError::Root`] when `root` cannot be resolved or read,
/// [`ScanError::Cancelled`] when cancelled, and [`ScanError::Tree`] past `u32`
/// node limits.
pub fn scan_storage(
    root: &Path,
    cancel: &AtomicBool,
    progress: Option<&AtomicU64>,
) -> Result<StorageReport, ScanError> {
    scan_storage_progressive(root, cancel, progress, |_, _| {})
}

/// Scans `root` like [`scan_storage`], emitting live partial [`StorageReport`]
/// snapshots via `on_snapshot` as folders are scanned.
///
/// Snapshot cadence adapts automatically to tree size so snapshot assembly never
/// dominates scan time on very large directories.
///
/// # Errors
///
/// Returns [`ScanError::Root`] when `root` cannot be resolved or read,
/// [`ScanError::Cancelled`] when cancelled, and [`ScanError::Tree`] past `u32`
/// node limits.
pub fn scan_storage_progressive<F>(
    root: &Path,
    cancel: &AtomicBool,
    progress: Option<&AtomicU64>,
    on_snapshot: F,
) -> Result<StorageReport, ScanError>
where
    F: FnMut(StorageReport, StorageProgress) + Send,
{
    let (root, single_file) = resolve_root(root)?;
    if let Some(logical) = single_file {
        return single_file_report(root, logical);
    }
    if cancel.load(Ordering::Relaxed) {
        return Err(ScanError::Cancelled);
    }

    let root_name: Arc<str> = Arc::from(
        root.file_name()
            .unwrap_or(root.as_os_str())
            .to_string_lossy()
            .as_ref(),
    );
    let root_ignore = IgnoreLayer::for_root(&root);
    let threads =
        std::thread::available_parallelism().map_or(1, |n| n.get().min(MAX_STORAGE_THREADS));

    let shared = SharedScan {
        root: root.clone(),
        cancel,
        progress,
        counters: Counters::default(),
        hardlinks: bulk::SeenHardlinks::default(),
        queue: Mutex::new(WorkQueue {
            items: VecDeque::from([WorkItem {
                dir_id: ROOT_KEY,
                abs_path: root.clone(),
                rel_os: PathBuf::new(),
                ignore: root_ignore,
            }]),
            active: 0,
        }),
        wake: Condvar::new(),
        state: Mutex::new(ScanState {
            dirs: vec![DirData::root(root_name)],
            ..ScanState::default()
        }),
        root_error: Mutex::new(None),
        snapshot: Mutex::new(SnapshotGate {
            next_due: Instant::now() + FIRST_SNAPSHOT_DELAY,
            callback: on_snapshot,
        }),
    };

    std::thread::scope(|scope| {
        for _ in 0..threads {
            scope.spawn(|| worker_loop(&shared));
        }
    });

    if let Some(err) = shared
        .root_error
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .take()
    {
        return Err(ScanError::Root(err));
    }
    if cancel.load(Ordering::Relaxed) {
        return Err(ScanError::Cancelled);
    }

    let state = shared
        .state
        .into_inner()
        .unwrap_or_else(PoisonError::into_inner);
    build_report(&root, state)
}

fn single_file_report(root: PathBuf, logical: u64) -> Result<StorageReport, ScanError> {
    let meta = fs::symlink_metadata(&root).map_err(ScanError::Root)?;
    let size = SizePair {
        logical,
        allocated: allocated_bytes(&meta),
    };
    let name: Arc<str> = Arc::from(
        root.file_name()
            .unwrap_or(root.as_os_str())
            .to_string_lossy()
            .as_ref(),
    );
    let flags = name_flags(&name);
    let mut buckets = StorageBuckets::default();
    buckets.add(flags.bucket(), size);
    let ext = ext_of(&name);
    let slot = kind_slot_for_ext(&ext);
    let top = TopFile {
        rel_path: Arc::clone(&name),
        name: Arc::clone(&name),
        ext: Arc::clone(&ext),
        size,
        flags,
        native_rel_path: None,
    };
    let mut top_allocated_by_kind: [Vec<TopFile>; KIND_SLOTS] = std::array::from_fn(|_| Vec::new());
    let mut top_logical_by_kind: [Vec<TopFile>; KIND_SLOTS] = std::array::from_fn(|_| Vec::new());
    if let Some(ix) = slot.map(usize::from) {
        top_allocated_by_kind[ix].push(top.clone());
        top_logical_by_kind[ix].push(top.clone());
    }
    let mut top_allocated_by_bucket: [Vec<TopFile>; BUCKET_SLOTS] =
        std::array::from_fn(|_| Vec::new());
    let mut top_logical_by_bucket: [Vec<TopFile>; BUCKET_SLOTS] =
        std::array::from_fn(|_| Vec::new());
    top_allocated_by_bucket[flags.bucket().index()].push(top.clone());
    top_logical_by_bucket[flags.bucket().index()].push(top.clone());
    Ok(StorageReport {
        root,
        nodes: vec![StorageNode {
            id: StorageId::ROOT,
            parent: None,
            name,
            rel_path: Arc::from(""),
            kind: StorageKind::File,
            size,
            buckets,
            files: 1,
            folders: 0,
            flags,
            slot,
            children: 0..0,
        }],
        native_names: Vec::new(),
        child_ids: Vec::new(),
        groups: Vec::new(),
        extensions: vec![{
            let mut bucket_files = [0_u64; 4];
            bucket_files[flags.bucket().index()] = 1;
            ExtensionStat {
                ext,
                size,
                buckets,
                files: 1,
                bucket_files,
            }
        }],
        top_allocated: vec![top.clone()],
        top_logical: vec![top],
        top_allocated_by_kind,
        top_logical_by_kind,
        top_allocated_by_bucket,
        top_logical_by_bucket,
        unreadable_count: 0,
    })
}

fn name_flags(name: &str) -> HiddenFlags {
    if name == ".git" {
        HiddenFlags::GIT_INTERNAL
    } else if name.starts_with('.') {
        HiddenFlags::DOTFILE
    } else {
        HiddenFlags::NONE
    }
}

fn ext_of(name: &str) -> Arc<str> {
    let mut lower = String::new();
    push_lowercase(&mut lower, name);
    Arc::from(extension_of(&lower))
}

#[derive(Default)]
struct Counters {
    items: AtomicU64,
    allocated: AtomicU64,
    logical: AtomicU64,
}

impl Counters {
    fn snapshot(&self) -> StorageProgress {
        StorageProgress {
            items_seen: self.items.load(Ordering::Relaxed),
            size: SizePair {
                logical: self.logical.load(Ordering::Relaxed),
                allocated: self.allocated.load(Ordering::Relaxed),
            },
        }
    }
}

struct IgnoreLayer {
    parent: Option<Arc<Self>>,
    ignore: Gitignore,
    gitignore: Gitignore,
    git_exclude: Gitignore,
    has_git: bool,
    global: Arc<Gitignore>,
    require_git: bool,
}

impl IgnoreLayer {
    fn for_root(root: &Path) -> Arc<Self> {
        let global = Arc::new(GitignoreBuilder::new(root).build_global().0);
        let in_git = inside_git_work_tree(root);
        let mut layer = Arc::new(Self {
            parent: None,
            ignore: Gitignore::empty(),
            gitignore: Gitignore::empty(),
            git_exclude: Gitignore::empty(),
            has_git: false,
            global,
            require_git: in_git,
        });
        if !in_git {
            return layer;
        }
        let mut ancestors: Vec<&Path> = root.ancestors().skip(1).collect();
        ancestors.reverse();
        for ancestor in ancestors {
            let git_meta = fs::symlink_metadata(ancestor.join(".git")).ok();
            let has_git = git_meta
                .as_ref()
                .is_some_and(|m| m.file_type().is_dir() || m.file_type().is_file());
            let ignore = load_ignore_file(&ancestor.join(".ignore"));
            let gitignore = load_ignore_file(&ancestor.join(".gitignore"));
            let git_exclude = git_meta.map_or_else(Gitignore::empty, |meta| {
                let ft = meta.file_type();
                if ft.is_dir() {
                    load_git_exclude(ancestor, &ancestor.join(".git"))
                } else if ft.is_file() {
                    resolve_git_commondir(ancestor).map_or_else(Gitignore::empty, |git_dir| {
                        load_git_exclude(ancestor, &git_dir)
                    })
                } else {
                    Gitignore::empty()
                }
            });
            if has_git || !ignore.is_empty() || !gitignore.is_empty() || !git_exclude.is_empty() {
                layer = Arc::new(Self {
                    parent: Some(Arc::clone(&layer)),
                    ignore,
                    gitignore,
                    git_exclude,
                    has_git,
                    global: Arc::clone(&layer.global),
                    require_git: true,
                });
            }
        }
        layer
    }

    fn for_dir(self: &Arc<Self>, dir: &Path, entries: &[bulk::DirEntryMeta]) -> Arc<Self> {
        let mut has_ignore = false;
        let mut has_gitignore = false;
        let mut git_kind = None;
        for entry in entries {
            if entry.file_name == ".ignore" && entry.kind == Kind::File {
                has_ignore = true;
            } else if entry.file_name == ".gitignore" && entry.kind == Kind::File {
                has_gitignore = true;
            } else if entry.file_name == ".git" {
                git_kind = Some(entry.kind);
            }
        }
        if !has_ignore && !has_gitignore && git_kind.is_none() {
            return Arc::clone(self);
        }
        let ignore = if has_ignore {
            load_ignore_file(&dir.join(".ignore"))
        } else {
            Gitignore::empty()
        };
        let gitignore = if has_gitignore {
            load_ignore_file(&dir.join(".gitignore"))
        } else {
            Gitignore::empty()
        };
        let has_git = matches!(git_kind, Some(Kind::Dir | Kind::File));
        let git_exclude = match git_kind {
            Some(Kind::Dir) => load_git_exclude(dir, &dir.join(".git")),
            Some(Kind::File) => resolve_git_commondir(dir)
                .map_or_else(Gitignore::empty, |git_dir| load_git_exclude(dir, &git_dir)),
            _ => Gitignore::empty(),
        };
        if !has_git && ignore.is_empty() && gitignore.is_empty() && git_exclude.is_empty() {
            return Arc::clone(self);
        }
        Arc::new(Self {
            parent: Some(Arc::clone(self)),
            ignore,
            gitignore,
            git_exclude,
            has_git,
            global: Arc::clone(&self.global),
            require_git: self.require_git,
        })
    }

    fn is_ignored(&self, abs_path: &Path, is_dir: bool) -> bool {
        let mut m_ignore = Match::None;
        let mut m_gi = Match::None;
        let mut m_gi_exclude = Match::None;
        let mut saw_git = false;
        let mut any_git = !self.require_git;
        let mut cur = Some(self);
        while let Some(node) = cur {
            if node.has_git {
                any_git = true;
            }
            if m_ignore.is_none() {
                m_ignore = node.ignore.matched(abs_path, is_dir);
            }
            if !saw_git && m_gi.is_none() {
                m_gi = node.gitignore.matched(abs_path, is_dir);
            }
            if !saw_git && m_gi_exclude.is_none() {
                m_gi_exclude = node.git_exclude.matched(abs_path, is_dir);
            }
            saw_git |= node.has_git;
            cur = node.parent.as_deref();
        }
        if !any_git {
            m_gi = Match::None;
            m_gi_exclude = Match::None;
        }
        let m_global = if any_git {
            self.global.matched(abs_path, is_dir)
        } else {
            Match::None
        };
        m_ignore.or(m_gi).or(m_gi_exclude).or(m_global).is_ignore()
    }
}

const MAX_IGNORE_FILE_BYTES: u64 = 1024 * 1024;
const MAX_GIT_POINTER_BYTES: u64 = 8 * 1024;

fn read_bounded_regular_file(path: &Path, max_bytes: u64) -> Option<String> {
    use std::io::Read as _;
    let meta = fs::symlink_metadata(path).ok()?;
    if !meta.file_type().is_file() || meta.len() > max_bytes {
        return None;
    }
    let file = fs::File::open(path).ok()?;
    if !file.metadata().ok()?.file_type().is_file() {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(max_bytes).read_to_end(&mut bytes).ok()?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

fn build_gitignore_from_text(root: &Path, from: &Path, text: &str) -> Gitignore {
    let mut builder = GitignoreBuilder::new(root);
    for (ix, line) in text.lines().enumerate() {
        let line = if ix == 0 {
            line.trim_start_matches('\u{feff}')
        } else {
            line
        };
        drop(builder.add_line(Some(from.to_path_buf()), line));
    }
    builder.build().unwrap_or_else(|_| Gitignore::empty())
}

fn load_ignore_file(path: &Path) -> Gitignore {
    let Some(root) = path.parent() else {
        return Gitignore::empty();
    };
    read_bounded_regular_file(path, MAX_IGNORE_FILE_BYTES).map_or_else(Gitignore::empty, |text| {
        build_gitignore_from_text(root, path, &text)
    })
}

fn load_git_exclude(root: &Path, git_dir: &Path) -> Gitignore {
    let path = git_dir.join("info").join("exclude");
    read_bounded_regular_file(&path, MAX_IGNORE_FILE_BYTES).map_or_else(Gitignore::empty, |text| {
        build_gitignore_from_text(root, &path, &text)
    })
}

fn resolve_git_commondir(dir: &Path) -> Option<PathBuf> {
    let text = read_bounded_regular_file(&dir.join(".git"), MAX_GIT_POINTER_BYTES)?;
    let raw = text.lines().next()?.strip_prefix("gitdir:")?.trim();
    if raw.is_empty() {
        return None;
    }
    let git_dir = Path::new(raw);
    let git_dir = if git_dir.is_absolute() {
        git_dir.to_path_buf()
    } else {
        dir.join(git_dir)
    };
    if let Some(common) =
        read_bounded_regular_file(&git_dir.join("commondir"), MAX_GIT_POINTER_BYTES)
    {
        let common = common.trim();
        if !common.is_empty() {
            let path = Path::new(common);
            return Some(if path.is_absolute() {
                path.to_path_buf()
            } else {
                git_dir.join(path)
            });
        }
    }
    Some(git_dir)
}

struct WorkItem {
    dir_id: usize,
    abs_path: PathBuf,
    rel_os: PathBuf,
    ignore: Arc<IgnoreLayer>,
}

struct WorkQueue {
    items: VecDeque<WorkItem>,
    active: usize,
}

struct SnapshotGate<F> {
    next_due: Instant,
    callback: F,
}

struct SharedScan<'a, F> {
    root: PathBuf,
    cancel: &'a AtomicBool,
    progress: Option<&'a AtomicU64>,
    counters: Counters,
    hardlinks: bulk::SeenHardlinks,
    queue: Mutex<WorkQueue>,
    wake: Condvar,
    state: Mutex<ScanState>,
    root_error: Mutex<Option<std::io::Error>>,
    snapshot: Mutex<SnapshotGate<F>>,
}

#[derive(Clone)]
struct DirData {
    name: Arc<str>,
    native_name: Option<Box<OsStr>>,
    rel_path: Arc<str>,
    flags: HiddenFlags,
    unreadable: bool,
    own_buckets: StorageBuckets,
    own_files: u64,
    child_dirs: Vec<usize>,
    top_direct: Vec<DirectFile>,
    remainder: Option<Remainder>,
}

/// The direct files of a folder past those shown on their own.
#[derive(Clone, Debug, Default)]
struct Remainder {
    count: u64,
    buckets: StorageBuckets,
    kinds: Box<KindBuckets>,
    extensions: HashMap<Arc<str>, ExtensionStat>,
    ignored: Vec<Arc<str>>,
}

impl DirData {
    fn root(name: Arc<str>) -> Self {
        Self::new(name, None, Arc::from(""), HiddenFlags::NONE)
    }

    fn new(
        name: Arc<str>,
        native_name: Option<Box<OsStr>>,
        rel_path: Arc<str>,
        flags: HiddenFlags,
    ) -> Self {
        Self {
            name,
            native_name,
            rel_path,
            flags,
            unreadable: false,
            own_buckets: StorageBuckets::default(),
            own_files: 0,
            child_dirs: Vec::new(),
            top_direct: Vec::new(),
            remainder: None,
        }
    }
}

#[derive(Clone, Debug)]
struct DirectFile {
    name: Arc<str>,
    native_name: Option<Box<OsStr>>,
    size: SizePair,
    flags: HiddenFlags,
    kind_slot: Option<u8>,
}

#[derive(Clone, Debug)]
struct RankedFile {
    score: u64,
    other: u64,
    file: TopFile,
}

impl PartialEq for RankedFile {
    fn eq(&self, other: &Self) -> bool {
        self.score == other.score
            && self.other == other.other
            && self.file.rel_path == other.file.rel_path
    }
}

impl Eq for RankedFile {}

impl PartialOrd for RankedFile {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for RankedFile {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.score
            .cmp(&other.score)
            .then_with(|| self.other.cmp(&other.other))
            .then_with(|| compare_names(&other.file.rel_path, &self.file.rel_path))
    }
}

#[derive(Clone, Default)]
struct ScanState {
    dirs: Vec<DirData>,
    ext_map: HashMap<Arc<str>, ExtensionStat>,
    top_alloc: BinaryHeap<Reverse<RankedFile>>,
    top_logic: BinaryHeap<Reverse<RankedFile>>,
    top_alloc_kind: [BinaryHeap<Reverse<RankedFile>>; KIND_SLOTS],
    top_logic_kind: [BinaryHeap<Reverse<RankedFile>>; KIND_SLOTS],
    top_alloc_bucket: [BinaryHeap<Reverse<RankedFile>>; BUCKET_SLOTS],
    top_logic_bucket: [BinaryHeap<Reverse<RankedFile>>; BUCKET_SLOTS],
    unreadable_count: u64,
}

struct WorkerStats {
    ext_map: HashMap<Arc<str>, ExtensionStat>,
    top_alloc: BinaryHeap<Reverse<RankedFile>>,
    top_logic: BinaryHeap<Reverse<RankedFile>>,
    top_alloc_kind: [BinaryHeap<Reverse<RankedFile>>; KIND_SLOTS],
    top_logic_kind: [BinaryHeap<Reverse<RankedFile>>; KIND_SLOTS],
    top_alloc_bucket: [BinaryHeap<Reverse<RankedFile>>; BUCKET_SLOTS],
    top_logic_bucket: [BinaryHeap<Reverse<RankedFile>>; BUCKET_SLOTS],
    lower_buf: String,
    #[cfg(target_os = "macos")]
    bulk_buf: Vec<u8>,
    items: u64,
    size: SizePair,
    last_flush: Instant,
}

impl Default for WorkerStats {
    fn default() -> Self {
        Self {
            ext_map: HashMap::new(),
            top_alloc: BinaryHeap::new(),
            top_logic: BinaryHeap::new(),
            top_alloc_kind: std::array::from_fn(|_| BinaryHeap::new()),
            top_logic_kind: std::array::from_fn(|_| BinaryHeap::new()),
            top_alloc_bucket: std::array::from_fn(|_| BinaryHeap::new()),
            top_logic_bucket: std::array::from_fn(|_| BinaryHeap::new()),
            lower_buf: String::new(),
            #[cfg(target_os = "macos")]
            bulk_buf: Vec::new(),
            items: 0,
            size: SizePair::default(),
            last_flush: Instant::now(),
        }
    }
}

impl WorkerStats {
    fn is_empty(&self) -> bool {
        self.items == 0
            && self.ext_map.is_empty()
            && self.top_alloc.is_empty()
            && self.top_logic.is_empty()
            && self.top_alloc_kind.iter().all(BinaryHeap::is_empty)
            && self.top_logic_kind.iter().all(BinaryHeap::is_empty)
            && self.top_alloc_bucket.iter().all(BinaryHeap::is_empty)
            && self.top_logic_bucket.iter().all(BinaryHeap::is_empty)
    }

    fn record_extension(&mut self, ext: &str, bucket: HiddenBucket, size: SizePair) -> Arc<str> {
        if let Some(stat) = self.ext_map.get_mut(ext) {
            stat.size.add_assign(size);
            stat.buckets.add(bucket, size);
            stat.files += 1;
            stat.bucket_files[bucket.index()] += 1;
            Arc::clone(&stat.ext)
        } else {
            let owned: Arc<str> = Arc::from(ext);
            let mut buckets = StorageBuckets::default();
            buckets.add(bucket, size);
            let mut bucket_files = [0_u64; 4];
            bucket_files[bucket.index()] = 1;
            self.ext_map.insert(
                Arc::clone(&owned),
                ExtensionStat {
                    ext: Arc::clone(&owned),
                    size,
                    buckets,
                    files: 1,
                    bucket_files,
                },
            );
            owned
        }
    }

    fn record_file(
        &mut self,
        parent_rel: &str,
        name: &str,
        native_rel_path: Option<&Path>,
        size: SizePair,
        flags: HiddenFlags,
    ) -> Option<u8> {
        self.lower_buf.clear();
        push_lowercase(&mut self.lower_buf, name);
        let ext = extension_of(&self.lower_buf).to_owned();
        let kind_slot = kind_slot_for_ext(&ext);
        let bucket = flags.bucket();
        let owned_ext = self.record_extension(&ext, bucket, size);

        self.record_top_file(
            parent_rel,
            name,
            native_rel_path,
            owned_ext,
            size,
            flags,
            kind_slot,
            bucket,
        );
        self.items += 1;
        self.size.add_assign(size);
        kind_slot
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "updates all top-file heaps for one scanned entry without intermediate structs"
    )]
    fn record_top_file(
        &mut self,
        parent_rel: &str,
        name: &str,
        native_rel_path: Option<&Path>,
        owned_ext: Arc<str>,
        size: SizePair,
        flags: HiddenFlags,
        kind_slot: Option<u8>,
        bucket: HiddenBucket,
    ) {
        let kind_ix = kind_slot.map(usize::from);
        let bucket_ix = bucket.index();
        let (alloc, logic) = (size.allocated, size.logical);
        let mut joined_rel: Option<Arc<str>> = None;
        let mut check = |heap: &BinaryHeap<Reverse<RankedFile>>, score, other| {
            should_insert_top(
                heap,
                MAX_TOP_FILES,
                score,
                other,
                parent_rel,
                name,
                &mut joined_rel,
            )
        };
        let want_alloc = check(&self.top_alloc, alloc, logic);
        let want_logic = check(&self.top_logic, logic, alloc);
        let want_kind_alloc =
            kind_ix.is_some_and(|ix| check(&self.top_alloc_kind[ix], alloc, logic));
        let want_kind_logic =
            kind_ix.is_some_and(|ix| check(&self.top_logic_kind[ix], logic, alloc));
        let want_bucket_alloc = check(&self.top_alloc_bucket[bucket_ix], alloc, logic);
        let want_bucket_logic = check(&self.top_logic_bucket[bucket_ix], logic, alloc);
        if !(want_alloc
            || want_logic
            || want_kind_alloc
            || want_kind_logic
            || want_bucket_alloc
            || want_bucket_logic)
        {
            return;
        }
        let rel_path = joined_rel.unwrap_or_else(|| join_rel(parent_rel, name));
        let top = TopFile {
            rel_path,
            name: Arc::from(name),
            ext: owned_ext,
            size,
            flags,
            native_rel_path: native_rel_path.map(Box::from),
        };
        if want_alloc {
            insert_top(
                &mut self.top_alloc,
                MAX_TOP_FILES,
                alloc,
                logic,
                top.clone(),
            );
        }
        if want_logic {
            insert_top(
                &mut self.top_logic,
                MAX_TOP_FILES,
                logic,
                alloc,
                top.clone(),
            );
        }
        if let Some(ix) = kind_ix {
            if want_kind_alloc {
                insert_top(
                    &mut self.top_alloc_kind[ix],
                    MAX_TOP_FILES,
                    alloc,
                    logic,
                    top.clone(),
                );
            }
            if want_kind_logic {
                insert_top(
                    &mut self.top_logic_kind[ix],
                    MAX_TOP_FILES,
                    logic,
                    alloc,
                    top.clone(),
                );
            }
        }
        if want_bucket_alloc {
            insert_top(
                &mut self.top_alloc_bucket[bucket_ix],
                MAX_TOP_FILES,
                alloc,
                logic,
                top.clone(),
            );
        }
        if want_bucket_logic {
            insert_top(
                &mut self.top_logic_bucket[bucket_ix],
                MAX_TOP_FILES,
                logic,
                alloc,
                top,
            );
        }
    }

    fn flush_into(
        &mut self,
        state: &mut ScanState,
        counters: &Counters,
        progress: Option<&AtomicU64>,
    ) {
        if self.items > 0 {
            counters.items.fetch_add(self.items, Ordering::Relaxed);
            counters
                .allocated
                .fetch_add(self.size.allocated, Ordering::Relaxed);
            counters
                .logical
                .fetch_add(self.size.logical, Ordering::Relaxed);
            if let Some(atom) = progress {
                atom.fetch_add(self.items, Ordering::Relaxed);
            }
            self.items = 0;
            self.size = SizePair::default();
        }
        merge_ext_map(&mut state.ext_map, &mut self.ext_map);
        merge_top_heap(&mut state.top_alloc, &mut self.top_alloc, MAX_TOP_FILES);
        merge_top_heap(&mut state.top_logic, &mut self.top_logic, MAX_TOP_FILES);
        for ix in 0..KIND_SLOTS {
            merge_top_heap(
                &mut state.top_alloc_kind[ix],
                &mut self.top_alloc_kind[ix],
                MAX_TOP_FILES,
            );
            merge_top_heap(
                &mut state.top_logic_kind[ix],
                &mut self.top_logic_kind[ix],
                MAX_TOP_FILES,
            );
        }
        for ix in 0..BUCKET_SLOTS {
            merge_top_heap(
                &mut state.top_alloc_bucket[ix],
                &mut self.top_alloc_bucket[ix],
                MAX_TOP_FILES,
            );
            merge_top_heap(
                &mut state.top_logic_bucket[ix],
                &mut self.top_logic_bucket[ix],
                MAX_TOP_FILES,
            );
        }
        self.last_flush = Instant::now();
    }
}

fn should_insert_top(
    heap: &BinaryHeap<Reverse<RankedFile>>,
    cap: usize,
    score: u64,
    other: u64,
    parent_rel: &str,
    name: &str,
    joined_rel: &mut Option<Arc<str>>,
) -> bool {
    if heap.len() < cap {
        return true;
    }
    let Some(smallest) = heap.peek() else {
        return true;
    };
    match (score, other).cmp(&(smallest.0.score, smallest.0.other)) {
        std::cmp::Ordering::Greater => true,
        std::cmp::Ordering::Less => false,
        std::cmp::Ordering::Equal => {
            let rel = joined_rel.get_or_insert_with(|| join_rel(parent_rel, name));
            compare_names(rel, &smallest.0.file.rel_path) == std::cmp::Ordering::Less
        }
    }
}

fn insert_top(
    heap: &mut BinaryHeap<Reverse<RankedFile>>,
    cap: usize,
    score: u64,
    other: u64,
    file: TopFile,
) {
    heap.push(Reverse(RankedFile { score, other, file }));
    if heap.len() > cap {
        heap.pop();
    }
}

fn merge_ext_map(
    dst: &mut HashMap<Arc<str>, ExtensionStat>,
    src: &mut HashMap<Arc<str>, ExtensionStat>,
) {
    for (ext, part) in src.drain() {
        if let Some(existing) = dst.get_mut(&ext) {
            existing.size.add_assign(part.size);
            existing.buckets.add_assign(part.buckets);
            existing.files += part.files;
            for (dst_c, src_c) in existing.bucket_files.iter_mut().zip(part.bucket_files) {
                *dst_c += src_c;
            }
        } else {
            dst.insert(ext, part);
        }
    }
}

fn merge_top_heap(
    dst: &mut BinaryHeap<Reverse<RankedFile>>,
    src: &mut BinaryHeap<Reverse<RankedFile>>,
    cap: usize,
) {
    for item in src.drain() {
        if dst.len() < cap {
            dst.push(item);
        } else if let Some(smallest) = dst.peek()
            && item.0 > smallest.0
        {
            dst.pop();
            dst.push(item);
        }
    }
}

fn finish_top(heap: BinaryHeap<Reverse<RankedFile>>) -> Vec<TopFile> {
    let mut items: Vec<RankedFile> = heap.into_iter().map(|r| r.0).collect();
    items.sort_by(|a, b| b.cmp(a));
    items.into_iter().map(|r| r.file).collect()
}

fn worker_loop<F: FnMut(StorageReport, StorageProgress) + Send>(shared: &SharedScan<'_, F>) {
    let mut totals = WorkerStats::default();
    let mut dirs_since_flush = 0_u32;

    while let Some(item) = next_work_item(shared) {
        if shared.cancel.load(Ordering::Relaxed) {
            finish_work_item(shared);
            break;
        }

        let (parent_rel, parent_flags) = {
            let state = shared.state.lock().unwrap_or_else(PoisonError::into_inner);
            let dir = &state.dirs[item.dir_id];
            (Arc::clone(&dir.rel_path), dir.flags)
        };

        let result = scan_dir(
            &item.abs_path,
            &item.rel_os,
            &parent_rel,
            parent_flags,
            &item.ignore,
            shared.cancel,
            &shared.hardlinks,
            &mut totals,
        );

        commit_dir_result(
            shared,
            item.dir_id,
            result,
            &mut totals,
            &mut dirs_since_flush,
        );
        finish_work_item(shared);
        maybe_emit_snapshot(shared);
    }

    if !totals.is_empty() {
        let mut state = shared.state.lock().unwrap_or_else(PoisonError::into_inner);
        totals.flush_into(&mut state, &shared.counters, shared.progress);
    }
}

fn next_work_item<F>(shared: &SharedScan<'_, F>) -> Option<WorkItem> {
    let mut queue = shared.queue.lock().unwrap_or_else(PoisonError::into_inner);
    loop {
        if shared.cancel.load(Ordering::Relaxed) {
            return None;
        }
        let next = if queue.items.len() > BFS_QUEUE_LIMIT {
            queue.items.pop_back()
        } else {
            queue.items.pop_front()
        };
        if let Some(item) = next {
            queue.active += 1;
            return Some(item);
        }
        if queue.active == 0 {
            return None;
        }
        queue = shared
            .wake
            .wait(queue)
            .unwrap_or_else(PoisonError::into_inner);
    }
}

fn finish_work_item<F>(shared: &SharedScan<'_, F>) {
    let mut queue = shared.queue.lock().unwrap_or_else(PoisonError::into_inner);
    queue.active -= 1;
    if shared.cancel.load(Ordering::Relaxed) || (queue.items.is_empty() && queue.active == 0) {
        shared.wake.notify_all();
    }
}

struct ScannedDir {
    own_buckets: StorageBuckets,
    own_files: u64,
    top_direct: Vec<DirectFile>,
    remainder: Option<Remainder>,
    subdirs: Vec<PendingSubdir>,
}

struct PendingSubdir {
    name: Arc<str>,
    native_name: Option<Box<OsStr>>,
    rel_path: Arc<str>,
    rel_os: PathBuf,
    abs_path: PathBuf,
    flags: HiddenFlags,
    ignore: Arc<IgnoreLayer>,
}

#[expect(
    clippy::too_many_arguments,
    reason = "worker directory scan receives pre-allocated path, ignore layer, and stats buffers"
)]
fn scan_dir(
    dir_path: &Path,
    parent_rel_os: &Path,
    parent_rel: &str,
    parent_flags: HiddenFlags,
    parent_ignore: &Arc<IgnoreLayer>,
    cancel: &AtomicBool,
    hardlinks: &bulk::SeenHardlinks,
    totals: &mut WorkerStats,
) -> Result<ScannedDir, std::io::Error> {
    #[cfg(target_os = "macos")]
    let listing = bulk::read_dir_listing(dir_path, cancel, &mut totals.bulk_buf)?;
    #[cfg(not(target_os = "macos"))]
    let listing = bulk::read_dir_listing(dir_path, cancel)?;

    let dir_ignore = if parent_flags.is_git_internal() || parent_flags.is_ignored() {
        Arc::clone(parent_ignore)
    } else {
        parent_ignore.for_dir(dir_path, &listing.entries)
    };

    let mut path_buf = dir_path.to_path_buf();
    let mut rel_buf = parent_rel_os.to_path_buf();
    let mut own_buckets = StorageBuckets::default();
    let mut own_files = 0_u64;
    let mut direct_files = DirectTracker {
        in_ignored: parent_flags.is_ignored(),
        ..DirectTracker::default()
    };
    let mut subdirs = Vec::new();

    for (ix, entry) in listing.entries.into_iter().enumerate() {
        if ix.is_multiple_of(256) && cancel.load(Ordering::Relaxed) {
            break;
        }
        path_buf.push(&entry.file_name);
        rel_buf.push(&entry.file_name);
        let is_dir = entry.kind == Kind::Dir;
        let flags = classify_entry(parent_flags, &entry.name, &path_buf, is_dir, &dir_ignore);
        if is_dir {
            subdirs.push(PendingSubdir {
                rel_path: join_rel(parent_rel, &entry.name),
                rel_os: rel_buf.clone(),
                abs_path: path_buf.clone(),
                name: Arc::from(entry.name.as_str()),
                native_name: entry.native_name(),
                flags,
                ignore: Arc::clone(&dir_ignore),
            });
            totals.items += 1;
        } else {
            let measured = entry
                .measured
                .unwrap_or_else(|| bulk::measure_file_portable(&path_buf));
            let size = hardlinks.deduplicate(measured);
            own_buckets.add(flags.bucket(), size);
            own_files += 1;
            let native_rel_path = rel_buf.to_str().is_none().then_some(rel_buf.as_path());
            let kind_slot =
                totals.record_file(parent_rel, &entry.name, native_rel_path, size, flags);
            direct_files.push(DirectFile {
                name: Arc::from(entry.name.as_str()),
                native_name: entry.native_name(),
                size,
                flags,
                kind_slot,
            });
        }
        path_buf.pop();
        rel_buf.pop();
    }

    Ok(ScannedDir {
        own_buckets,
        own_files,
        top_direct: direct_files.top,
        remainder: direct_files.remainder,
        subdirs,
    })
}

fn classify_entry(
    parent_flags: HiddenFlags,
    name: &str,
    abs_path: &Path,
    is_dir: bool,
    ignore: &IgnoreLayer,
) -> HiddenFlags {
    let mut flags = parent_flags.with(name_flags(name));
    if !flags.is_git_internal() && !flags.is_ignored() && ignore.is_ignored(abs_path, is_dir) {
        flags = flags.with(HiddenFlags::IGNORED);
    }
    flags
}

#[derive(Default)]
struct DirectTracker {
    in_ignored: bool,
    top: Vec<DirectFile>,
    remainder: Option<Remainder>,
}

impl DirectTracker {
    fn push(&mut self, file: DirectFile) {
        if self.top.len() == MAX_DIRECT_FILES
            && let Some(smallest) = self.top.last()
            && file_order(&file, smallest).is_ge()
        {
            self.fold_remainder(&file);
            return;
        }
        self.top.push(file);
        self.top.sort_by(file_order);
        if self.top.len() > MAX_DIRECT_FILES
            && let Some(evicted) = self.top.pop()
        {
            self.fold_remainder(&evicted);
        }
    }

    fn fold_remainder(&mut self, file: &DirectFile) {
        let remainder = self.remainder.get_or_insert_default();
        let bucket = file.flags.bucket();
        remainder.count += 1;
        remainder.buckets.add(bucket, file.size);
        remainder.kinds.add(file.kind_slot, bucket, file.size);
        if file.flags.is_ignored() && !self.in_ignored {
            remainder.ignored.push(Arc::clone(&file.name));
        }
        let ext = ext_of(&file.name);
        if let Some(stat) = remainder.extensions.get_mut(&ext) {
            stat.size.add_assign(file.size);
            stat.buckets.add(bucket, file.size);
            stat.files += 1;
            stat.bucket_files[bucket.index()] += 1;
        } else {
            let mut buckets = StorageBuckets::default();
            buckets.add(bucket, file.size);
            let mut bucket_files = [0_u64; 4];
            bucket_files[bucket.index()] = 1;
            remainder.extensions.insert(
                Arc::clone(&ext),
                ExtensionStat {
                    ext,
                    size: file.size,
                    buckets,
                    files: 1,
                    bucket_files,
                },
            );
        }
    }
}

fn file_order(a: &DirectFile, b: &DirectFile) -> std::cmp::Ordering {
    b.size
        .allocated
        .max(b.size.logical)
        .cmp(&a.size.allocated.max(a.size.logical))
        .then_with(|| b.size.allocated.cmp(&a.size.allocated))
        .then_with(|| b.size.logical.cmp(&a.size.logical))
        .then_with(|| compare_names(&a.name, &b.name))
}

fn commit_dir_result<F>(
    shared: &SharedScan<'_, F>,
    dir_id: usize,
    result: Result<ScannedDir, std::io::Error>,
    totals: &mut WorkerStats,
    dirs_since_flush: &mut u32,
) {
    let mut new_work = Vec::new();
    {
        let mut state = shared.state.lock().unwrap_or_else(PoisonError::into_inner);
        match result {
            Ok(scanned) => {
                let mut child_ids = Vec::with_capacity(scanned.subdirs.len());
                new_work.reserve(scanned.subdirs.len());
                for sub in scanned.subdirs {
                    let child_id = state.dirs.len();
                    let dir = DirData::new(sub.name, sub.native_name, sub.rel_path, sub.flags);
                    state.dirs.push(dir);
                    child_ids.push(child_id);
                    new_work.push(WorkItem {
                        dir_id: child_id,
                        abs_path: sub.abs_path,
                        rel_os: sub.rel_os,
                        ignore: sub.ignore,
                    });
                }
                let dir = &mut state.dirs[dir_id];
                dir.own_buckets = scanned.own_buckets;
                dir.own_files = scanned.own_files;
                dir.top_direct = scanned.top_direct;
                dir.remainder = scanned.remainder;
                dir.child_dirs = child_ids;
            }
            Err(err) if dir_id == ROOT_KEY => {
                *shared
                    .root_error
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner) = Some(err);
                shared.cancel.store(true, Ordering::Relaxed);
            }
            Err(_) => {
                state.dirs[dir_id].unreadable = true;
                state.unreadable_count += 1;
            }
        }
        *dirs_since_flush += 1;
        if *dirs_since_flush >= 32
            || totals.items >= 512
            || totals.last_flush.elapsed() >= FLUSH_INTERVAL
        {
            totals.flush_into(&mut state, &shared.counters, shared.progress);
            *dirs_since_flush = 0;
        }
    }

    if !new_work.is_empty() {
        let mut queue = shared.queue.lock().unwrap_or_else(PoisonError::into_inner);
        for item in new_work {
            queue.items.push_back(item);
        }
        shared.wake.notify_all();
    }
}

fn maybe_emit_snapshot<F: FnMut(StorageReport, StorageProgress) + Send>(
    shared: &SharedScan<'_, F>,
) {
    let Ok(mut gate) = shared.snapshot.try_lock() else {
        return;
    };
    if shared.cancel.load(Ordering::Relaxed) || Instant::now() < gate.next_due {
        return;
    }
    let progress = shared.counters.snapshot();
    if progress.items_seen == 0 {
        gate.next_due = Instant::now() + FIRST_SNAPSHOT_DELAY;
        return;
    }
    let start = Instant::now();
    let cloned = shared
        .state
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    if let Ok(report) = build_report(&shared.root, cloned) {
        (gate.callback)(report, progress);
    }
    let elapsed = start.elapsed();
    let interval = (elapsed * 8).clamp(MIN_SNAPSHOT_INTERVAL, MAX_SNAPSHOT_INTERVAL);
    gate.next_due = Instant::now() + interval;
}

fn build_report(root: &Path, mut state: ScanState) -> Result<StorageReport, ScanError> {
    let order = bfs_order(&state.dirs);
    let rolled = rollup_totals(&state.dirs, &order);
    let Emitted {
        nodes,
        native_names,
        child_ids,
        groups,
    } = emit_nodes(&mut state.dirs, &order, &rolled)?;
    Ok(StorageReport {
        root: root.to_path_buf(),
        nodes,
        native_names,
        child_ids,
        groups,
        extensions: state.ext_map.into_values().collect(),
        top_allocated: finish_top(state.top_alloc),
        top_logical: finish_top(state.top_logic),
        top_allocated_by_kind: state.top_alloc_kind.map(finish_top),
        top_logical_by_kind: state.top_logic_kind.map(finish_top),
        top_allocated_by_bucket: state.top_alloc_bucket.map(finish_top),
        top_logical_by_bucket: state.top_logic_bucket.map(finish_top),
        unreadable_count: state.unreadable_count,
    })
}

fn bfs_order(dirs: &[DirData]) -> Vec<usize> {
    let mut order = Vec::with_capacity(dirs.len());
    order.push(ROOT_KEY);
    let mut cursor = 0;
    while cursor < order.len() {
        let key = order[cursor];
        cursor += 1;
        order.extend_from_slice(&dirs[key].child_dirs);
    }
    order
}

struct RolledTotals {
    buckets: Vec<StorageBuckets>,
    files: Vec<u64>,
    folders: Vec<u64>,
}

fn rollup_totals(dirs: &[DirData], order: &[usize]) -> RolledTotals {
    let dir_count = dirs.len();
    let mut buckets = vec![StorageBuckets::default(); dir_count];
    let mut files = vec![0_u64; dir_count];
    let mut folders = vec![0_u64; dir_count];
    for &key in order.iter().rev() {
        let dir = &dirs[key];
        let mut b = dir.own_buckets;
        let mut f = dir.own_files;
        let mut sub_folders = 0_u64;
        for &child_key in &dir.child_dirs {
            b.add_assign(buckets[child_key]);
            f += files[child_key];
            sub_folders += 1 + folders[child_key];
        }
        buckets[key] = b;
        files[key] = f;
        folders[key] = sub_folders;
    }
    RolledTotals {
        buckets,
        files,
        folders,
    }
}

#[derive(Default)]
struct Emitted {
    nodes: Vec<StorageNode>,
    native_names: Vec<(StorageId, Box<OsStr>)>,
    child_ids: Vec<StorageId>,
    groups: Vec<(StorageId, Box<GroupData>)>,
}

fn emit_nodes(
    dirs: &mut [DirData],
    order: &[usize],
    rolled: &RolledTotals,
) -> Result<Emitted, ScanError> {
    let mut out = Emitted::default();
    let mut dir_to_node = vec![StorageId::ROOT; dirs.len()];
    dir_to_node[ROOT_KEY] = out.push(dir_node(dirs, ROOT_KEY, None, rolled))?;
    for &key in order {
        let parent = dir_to_node[key];
        let start = out.child_ids.len();
        for &child_key in &dirs[key].child_dirs {
            let node = dir_node(dirs, child_key, Some(parent), rolled);
            dir_to_node[child_key] = out.push(node)?;
            out.child_ids.push(dir_to_node[child_key]);
        }
        emit_direct_files(&mut out, parent, &mut dirs[key])?;
        out.nodes[parent.index()].children = start..out.child_ids.len();
    }
    Ok(out)
}

fn dir_node(
    dirs: &[DirData],
    key: usize,
    parent: Option<StorageId>,
    rolled: &RolledTotals,
) -> NewNode {
    let dir = &dirs[key];
    NewNode {
        parent,
        name: Arc::clone(&dir.name),
        native_name: dir.native_name.clone(),
        rel_path: Arc::clone(&dir.rel_path),
        kind: dir_kind(dir.unreadable),
        buckets: rolled.buckets[key],
        files: rolled.files[key],
        folders: rolled.folders[key],
        flags: dir.flags,
        slot: None,
    }
}

/// The files directly in one folder: the largest on their own, then the rest
/// as a group.
fn emit_direct_files(
    out: &mut Emitted,
    parent: StorageId,
    dir: &mut DirData,
) -> Result<(), ScanError> {
    let mut direct = std::mem::take(&mut dir.top_direct);
    direct.sort_by(file_order);
    for file in direct {
        let mut buckets = StorageBuckets::default();
        buckets.add(file.flags.bucket(), file.size);
        let node = NewNode {
            parent: Some(parent),
            rel_path: join_rel(&dir.rel_path, &file.name),
            name: file.name,
            native_name: file.native_name,
            kind: StorageKind::File,
            buckets,
            files: 1,
            folders: 0,
            flags: file.flags,
            slot: file.kind_slot,
        };
        let id = out.push(node)?;
        out.child_ids.push(id);
    }
    if let Some(mut rest) = dir.remainder.take() {
        rest.ignored.sort_unstable();
        let name = match rest.count {
            1 => Arc::from("[1 File]"),
            count => Arc::from(format!("[{count} Files]")),
        };
        let node = NewNode {
            parent: Some(parent),
            name,
            native_name: None,
            rel_path: Arc::from(""),
            kind: StorageKind::FileGroup,
            buckets: rest.buckets,
            files: rest.count,
            folders: 0,
            flags: group_flags(rest.buckets),
            slot: None,
        };
        let id = out.push(node)?;
        out.child_ids.push(id);
        out.groups.push((
            id,
            Box::new(GroupData {
                kinds: *rest.kinds,
                extensions: rest.extensions.into_values().collect(),
                ignored: rest.ignored,
            }),
        ));
    }
    Ok(())
}

/// How a group is marked: as its files are where they are all alike, and as
/// nothing in particular where they are not.
fn group_flags(buckets: StorageBuckets) -> HiddenFlags {
    let total = buckets.total();
    if total == SizePair::default() {
        HiddenFlags::NONE
    } else if buckets.git == total {
        HiddenFlags::GIT_INTERNAL
    } else if buckets.ignored == total {
        HiddenFlags::IGNORED
    } else if buckets.dotfile == total {
        HiddenFlags::DOTFILE
    } else {
        HiddenFlags::NONE
    }
}

fn dir_kind(unreadable: bool) -> StorageKind {
    if unreadable {
        StorageKind::Unreadable
    } else {
        StorageKind::Dir
    }
}

fn join_rel(parent_rel: &str, name: &str) -> Arc<str> {
    if parent_rel.is_empty() {
        Arc::from(name)
    } else {
        Arc::from(format!("{parent_rel}/{name}"))
    }
}

/// A [`StorageNode`] before it has an id, children or a total.
struct NewNode {
    parent: Option<StorageId>,
    name: Arc<str>,
    native_name: Option<Box<OsStr>>,
    rel_path: Arc<str>,
    kind: StorageKind,
    buckets: StorageBuckets,
    files: u64,
    folders: u64,
    flags: HiddenFlags,
    slot: Option<u8>,
}

impl Emitted {
    fn push(&mut self, node: NewNode) -> Result<StorageId, ScanError> {
        let raw = u32::try_from(self.nodes.len()).map_err(|_| TreeError::TooLarge)?;
        let id = StorageId::new(raw);
        self.native_names
            .extend(node.native_name.map(|name| (id, name)));
        self.nodes.push(StorageNode {
            id,
            parent: node.parent,
            name: node.name,
            rel_path: node.rel_path,
            kind: node.kind,
            size: node.buckets.total(),
            buckets: node.buckets,
            files: node.files,
            folders: node.folders,
            flags: node.flags,
            slot: node.slot,
            children: 0..0,
        });
        Ok(id)
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::atomic::AtomicBool;

    use super::{
        DirectFile, DirectTracker, HiddenBucket, HiddenFlags, MAX_DIRECT_FILES, SizeMetric,
        SizePair, StorageFilter, StorageId, StorageKind, StorageReport, bulk, scan_storage,
        scan_storage_progressive,
    };
    use crate::{Kind, KindFilter, Query, ScanError};

    impl StorageReport {
        fn find_rel(&self, rel: &str) -> Option<StorageId> {
            self.node_for_abs(&self.root.join(rel))
        }
    }

    #[test]
    fn scans_hidden_ignored_and_git_into_exact_buckets() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join(".git")).unwrap();
        fs::write(dir.path().join(".git/pack"), vec![1_u8; 300]).unwrap();
        fs::write(dir.path().join(".gitignore"), "build/\n").unwrap();
        fs::create_dir_all(dir.path().join("build")).unwrap();
        fs::write(dir.path().join("build/out.bin"), vec![2_u8; 500]).unwrap();
        fs::write(dir.path().join(".env"), vec![3_u8; 100]).unwrap();
        fs::create_dir_all(dir.path().join("src")).unwrap();
        fs::write(dir.path().join("src/main.rs"), vec![4_u8; 200]).unwrap();

        let report = scan_storage(dir.path(), &AtomicBool::new(false), None).unwrap();
        let root = report.node(StorageId::ROOT);
        assert_eq!(root.files, 5);
        assert_eq!(root.folders, 3);
        assert_eq!(root.buckets.git.logical, 300);
        assert_eq!(root.buckets.ignored.logical, 500);
        assert_eq!(root.buckets.dotfile.logical, 100 + 7);
        assert_eq!(root.buckets.visible.logical, 200);
        assert_eq!(root.buckets.total(), root.size);
        assert_eq!(root.buckets.hidden().logical, 907);

        let build = report.find_rel("build").unwrap();
        assert_eq!(report.node(build).flags.bucket(), HiddenBucket::Ignored);
        assert_eq!(report.node(build).flags.label(), Some("Ignored"));
        let git = report.find_rel(".git").unwrap();
        assert_eq!(report.node(git).flags.label(), Some(".git"));
        let env = report.find_rel(".env").unwrap();
        assert_eq!(report.node(env).flags.label(), Some("Hidden"));
        assert_eq!(
            report.node(report.find_rel("src").unwrap()).flags,
            HiddenFlags::NONE
        );

        let abs_src = report.abs_path(report.find_rel("src").unwrap());
        assert_eq!(report.node_for_abs(&abs_src), report.find_rel("src"));
        assert_eq!(
            report
                .ancestors(report.find_rel("src/main.rs").unwrap())
                .len(),
            3
        );

        let bin = report.extensions.iter().find(|e| &*e.ext == "bin");
        let bin = bin.unwrap();
        assert_eq!(bin.buckets.hidden().logical, 500);
        assert_eq!(bin.buckets.ignored.logical, 500);

        let top = report.top_files(SizeMetric::Logical);
        assert_eq!(top[0].name.as_ref(), "out.bin");
        assert_eq!(top[0].size.logical, 500);
        assert!(top[0].flags.is_ignored());
    }

    #[test]
    fn a_file_its_folder_folds_away_keeps_its_bucket() {
        let dir = tempfile::tempdir().unwrap();
        let root = crate::canonical(dir.path()).unwrap();
        let small = ["a.txt", "b.log", ".c", ".d.log"];
        fs::write(root.join(".gitignore"), "*.log\n").unwrap();
        for ix in 0..MAX_DIRECT_FILES {
            fs::write(root.join(format!("large_{ix}.bin")), [0; 256]).unwrap();
        }
        for name in small {
            fs::write(root.join(name), "x").unwrap();
        }
        let report = scan_storage(&root, &AtomicBool::new(false), None).unwrap();
        let buckets = small.map(|name| {
            let path = root.join(name);
            assert_eq!(report.node_for_abs(&path), None, "{name} has its own node");
            report.file_bucket(&path)
        });
        let expected = [
            HiddenBucket::Visible,
            HiddenBucket::Ignored,
            HiddenBucket::Dotfile,
            HiddenBucket::Ignored,
        ];
        assert_eq!(buckets, expected.map(Some));
        let large = report.file_bucket(&root.join("large_0.bin"));
        assert_eq!(large, Some(HiddenBucket::Visible));
        assert_eq!(report.file_bucket(&root.join("none/a.txt")), None);
    }

    #[test]
    fn nested_ignore_overrides_parent_gitignore() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join(".gitignore"), "*.log\n").unwrap();
        fs::create_dir_all(dir.path().join("sub")).unwrap();
        fs::write(dir.path().join("sub/.ignore"), "!keep.log\n").unwrap();
        fs::write(dir.path().join("sub/drop.log"), vec![1_u8; 40]).unwrap();
        fs::write(dir.path().join("sub/keep.log"), vec![2_u8; 60]).unwrap();

        let report = scan_storage(dir.path(), &AtomicBool::new(false), None).unwrap();
        let drop_id = report.find_rel("sub/drop.log").unwrap();
        let keep_id = report.find_rel("sub/keep.log").unwrap();
        assert!(report.node(drop_id).flags.is_ignored());
        assert!(!report.node(keep_id).flags.is_ignored());
        assert_eq!(report.node(keep_id).flags.bucket(), HiddenBucket::Visible);
    }

    #[test]
    fn nested_repo_and_linked_worktree_ignore_matches_tree_scan() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join(".git/info")).unwrap();
        fs::write(root.join(".gitignore"), "*.outer\n").unwrap();
        fs::write(root.join("dropped.outer"), b"outer").unwrap();
        fs::write(root.join("kept.txt"), b"root").unwrap();

        fs::create_dir_all(root.join("nested/.git/info")).unwrap();
        fs::write(root.join("nested/.git/info/exclude"), "secret.bin\n").unwrap();
        fs::write(root.join("nested/secret.bin"), b"ignored-in-nested").unwrap();
        fs::write(root.join("nested/keep.txt"), b"nested-visible").unwrap();

        let shared_git = root.join("worktree-git");
        fs::create_dir_all(shared_git.join("common/info")).unwrap();
        fs::write(shared_git.join("common/info/exclude"), "wt_skip.dat\n").unwrap();
        fs::create_dir_all(shared_git.join("wt")).unwrap();
        fs::write(shared_git.join("wt/commondir"), "../common\n").unwrap();
        fs::create_dir_all(root.join("linked")).unwrap();
        fs::write(
            root.join("linked/.git"),
            format!("gitdir: {}\n", shared_git.join("wt").display()),
        )
        .unwrap();
        fs::write(root.join("linked/wt_skip.dat"), b"ignored-by-commondir").unwrap();
        fs::write(root.join("linked/ok.txt"), b"visible-in-wt").unwrap();

        let cancel = AtomicBool::new(false);
        let report = scan_storage(root, &cancel, None).unwrap();
        let tree = crate::scan(root, crate::ScanOptions::default(), &cancel).unwrap();

        for rel in [
            "dropped.outer",
            "kept.txt",
            "nested/secret.bin",
            "nested/keep.txt",
            "linked/wt_skip.dat",
            "linked/ok.txt",
        ] {
            let storage_ignored = report
                .node(report.find_rel(rel).unwrap())
                .flags
                .is_ignored();
            let scan_ignored = tree.find(rel).is_none();
            assert_eq!(storage_ignored, scan_ignored, "ignore mismatch on {rel}");
        }
    }

    #[test]
    fn visible_top_files_survive_when_ignored_files_dominate_global_top_hundred() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join(".gitignore"), "target/\n").unwrap();
        fs::create_dir_all(dir.path().join("target")).unwrap();
        for i in 0..120 {
            fs::write(
                dir.path().join(format!("target/big_{i:03}.bin")),
                vec![1_u8; 4096],
            )
            .unwrap();
        }
        fs::write(dir.path().join("visible_code.rs"), vec![2_u8; 256]).unwrap();

        let report = scan_storage(dir.path(), &AtomicBool::new(false), None).unwrap();
        let visible_filter = StorageFilter {
            bucket: Some(HiddenBucket::Visible),
            ..StorageFilter::default()
        };
        let top_visible = report.top_files_filtered(SizeMetric::Logical, &visible_filter);
        assert!(
            top_visible
                .iter()
                .any(|f| f.name.as_ref() == "visible_code.rs"),
            "visible chip must keep top visible files even when >100 larger ignored files exist"
        );
    }

    #[test]
    fn a_chip_or_a_kind_that_every_file_passes_leaves_top_files_as_they_are() {
        let dir = tempfile::tempdir().unwrap();
        for i in 0..120 {
            fs::write(dir.path().join(format!("{i:03}.txt")), vec![b'x'; i + 1]).unwrap();
        }
        let report = scan_storage(dir.path(), &AtomicBool::new(false), None).unwrap();
        let count = |filter| {
            report
                .top_files_filtered(SizeMetric::Logical, &filter)
                .len()
        };
        let visible = StorageFilter {
            bucket: Some(HiddenBucket::Visible),
            ..StorageFilter::default()
        };
        let text = StorageFilter {
            kind: KindFilter::Text,
            ..StorageFilter::default()
        };
        assert_eq!(
            [StorageFilter::default(), visible, text].map(count),
            [100; 3]
        );
    }

    #[test]
    fn groups_direct_files_past_the_limit() {
        let dir = tempfile::tempdir().unwrap();
        let total = MAX_DIRECT_FILES + 5;
        for i in 0..total {
            fs::write(dir.path().join(format!("f{i:02}.txt")), vec![b'x'; i + 1]).unwrap();
        }
        let report = scan_storage(dir.path(), &AtomicBool::new(false), None).unwrap();
        let children = report.children_sorted(StorageId::ROOT, SizeMetric::Logical);
        assert_eq!(children.len(), MAX_DIRECT_FILES + 1);
        let group = children
            .iter()
            .map(|&id| report.node(id))
            .find(|n| n.kind == StorageKind::FileGroup)
            .unwrap();
        assert_eq!(group.name.as_ref(), "[5 Files]");
        assert_eq!(group.files, 5);
        assert_eq!(group.size.logical, 1 + 2 + 3 + 4 + 5);
        assert_eq!(
            report.group_buckets(group, KindFilter::Text).total(),
            group.size
        );
    }

    #[test]
    fn sparse_files_are_not_evicted_from_direct_tracker() {
        let mut tracker = DirectTracker::default();
        for i in 0..MAX_DIRECT_FILES {
            tracker.push(DirectFile {
                name: std::sync::Arc::from(format!("small_{i:02}.txt")),
                native_name: None,
                size: SizePair {
                    logical: 100,
                    allocated: 4096,
                },
                flags: HiddenFlags::NONE,
                kind_slot: Some(3),
            });
        }
        tracker.push(DirectFile {
            name: std::sync::Arc::from("huge_sparse.img"),
            native_name: None,
            size: SizePair {
                logical: 10_000_000,
                allocated: 0,
            },
            flags: HiddenFlags::NONE,
            kind_slot: None,
        });
        assert_eq!(tracker.top[0].name.as_ref(), "huge_sparse.img");
        assert_eq!(tracker.remainder.unwrap().count, 1);
    }

    #[cfg(unix)]
    #[test]
    fn hardlinks_count_allocated_space_once_and_logical_per_link() {
        let dir = tempfile::tempdir().unwrap();
        let original = dir.path().join("original.bin");
        let link = dir.path().join("hardlink.bin");
        fs::write(&original, vec![7_u8; 32 * 1024]).unwrap();
        fs::hard_link(&original, &link).unwrap();

        let single_alloc = super::allocated_bytes(&fs::symlink_metadata(&original).unwrap());
        assert!(single_alloc > 0);

        let report = scan_storage(dir.path(), &AtomicBool::new(false), None).unwrap();
        let root = report.node(StorageId::ROOT);
        assert_eq!(root.files, 2);
        assert_eq!(root.size.logical, 64 * 1024);
        assert_eq!(root.size.allocated, single_alloc);
    }

    fn make_mixed_fixture() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join(".gitignore"), "target/\n").unwrap();
        fs::create_dir_all(dir.path().join("media")).unwrap();
        fs::create_dir_all(dir.path().join("src")).unwrap();
        fs::create_dir_all(dir.path().join("target")).unwrap();
        fs::write(dir.path().join("media/photo.png"), vec![1_u8; 1200]).unwrap();
        fs::write(dir.path().join("media/song.wav"), vec![2_u8; 2400]).unwrap();
        fs::write(dir.path().join("media/clip.mp4"), vec![3_u8; 3600]).unwrap();
        fs::write(dir.path().join("src/main.rs"), vec![4_u8; 800]).unwrap();
        fs::write(dir.path().join("target/build.bin"), vec![5_u8; 9000]).unwrap();
        dir
    }

    #[test]
    fn tracks_per_kind_totals_and_top_files() {
        let dir = make_mixed_fixture();
        let report = scan_storage(dir.path(), &AtomicBool::new(false), None).unwrap();
        let size_of = |kind| {
            let filter = StorageFilter {
                kind,
                ..StorageFilter::default()
            };
            let slice = report.slice(&filter);
            slice.size(&report, StorageId::ROOT).logical
        };
        assert_eq!(size_of(KindFilter::Images), 1200);
        assert_eq!(size_of(KindFilter::Audio), 2400);
        assert_eq!(size_of(KindFilter::Video), 3600);
        assert_eq!(size_of(KindFilter::Text), 800 + 8); // main.rs + .gitignore

        assert_eq!(
            report.top_files_for(SizeMetric::Logical, KindFilter::Images)[0]
                .name
                .as_ref(),
            "photo.png"
        );
        assert_eq!(
            report.top_files_for(SizeMetric::Logical, KindFilter::Audio)[0]
                .name
                .as_ref(),
            "song.wav"
        );
        assert_eq!(
            report.top_files_for(SizeMetric::Logical, KindFilter::Video)[0]
                .name
                .as_ref(),
            "clip.mp4"
        );
    }

    #[test]
    fn slices_report_by_kind_query_and_bucket_without_rescan() {
        let dir = make_mixed_fixture();
        let report = scan_storage(dir.path(), &AtomicBool::new(false), None).unwrap();

        // Kind slice isolates Images cleanly.
        let img_filter = StorageFilter {
            kind: KindFilter::Images,
            ..StorageFilter::default()
        };
        let img_slice = report.slice(&img_filter);
        assert_eq!(img_slice.size(&report, StorageId::ROOT).logical, 1200);
        let img_children = img_slice.children_sorted(&report, StorageId::ROOT, SizeMetric::Logical);
        assert_eq!(img_children.len(), 1);
        assert_eq!(report.node(img_children[0]).name.as_ref(), "media");
        assert_eq!(
            img_slice.buckets(&report, StorageId::ROOT).visible.logical,
            1200
        );

        // Exclude query drops `target` and recalculates root total.
        let excl_filter = StorageFilter {
            query: Query::parse("-target"),
            ..StorageFilter::default()
        };
        let excl_slice = report.slice(&excl_filter);
        assert_eq!(
            excl_slice.size(&report, StorageId::ROOT).logical,
            1200 + 2400 + 3600 + 800 + 8
        );
        assert!(
            excl_slice
                .children_sorted(&report, StorageId::ROOT, SizeMetric::Logical)
                .iter()
                .all(|&id| report.node(id).name.as_ref() != "target")
        );

        // Include query matches nested paths and filters extensions + top files.
        let q_filter = StorageFilter {
            query: Query::parse(".rs"),
            ..StorageFilter::default()
        };
        let exts = report.extensions_filtered(SizeMetric::Logical, &q_filter);
        assert_eq!(exts.len(), 1);
        assert_eq!(exts[0].0.ext.as_ref(), "rs");
        let tops = report.top_files_filtered(SizeMetric::Logical, &q_filter);
        assert_eq!(tops.len(), 1);
        assert_eq!(tops[0].name.as_ref(), "main.rs");

        // Bucket filter isolates ignored space.
        let ign_filter = StorageFilter {
            bucket: Some(HiddenBucket::Ignored),
            ..StorageFilter::default()
        };
        let ign_slice = report.slice(&ign_filter);
        assert_eq!(ign_slice.size(&report, StorageId::ROOT).logical, 9000);
        let ign_exts = report.extensions_filtered(SizeMetric::Logical, &ign_filter);
        assert_eq!(ign_exts.len(), 1);
        assert_eq!(ign_exts[0].0.ext.as_ref(), "bin");
        assert_eq!(ign_exts[0].1.logical, 9000);

        // Combined bucket + kind filter handles homogeneous hidden dirs, leaf files, and mixed dirs.
        let combo = StorageFilter {
            bucket: Some(HiddenBucket::Visible),
            kind: KindFilter::Images,
            query: Query::parse("media -clip"),
        };
        let combo_slice = report.slice(&combo);
        assert!(combo_slice.is_filtered());
        assert_eq!(combo_slice.size(&report, StorageId::ROOT).logical, 1200);
        assert_eq!(
            combo_slice
                .buckets(&report, StorageId::ROOT)
                .visible
                .logical,
            1200
        );
        let combo_top = report.top_files_filtered(SizeMetric::Logical, &combo);
        assert_eq!(combo_top.len(), 1);
        assert_eq!(combo_top[0].name.as_ref(), "photo.png");

        // Ignored + Text combination exercises hidden-dir propagation branch.
        let ign_text = StorageFilter {
            bucket: Some(HiddenBucket::Ignored),
            kind: KindFilter::Text,
            query: Query::default(),
        };
        let ign_text_slice = report.slice(&ign_text);
        let target_id = report.find_rel("target").unwrap();
        assert_eq!(ign_text_slice.size(&report, target_id).logical, 0);
        assert!(!ign_text_slice.is_visible(&report, target_id));
    }

    /// Files of every sort in every bucket, more of them in one folder than
    /// it shows on their own: name, size, bucket, kind.
    fn every_sort() -> Vec<(String, usize, HiddenBucket, KindFilter)> {
        use HiddenBucket::{Dotfile, Ignored, Visible};
        use KindFilter::{Audio, Images, Text};
        let mut files = vec![
            (".gitignore".to_owned(), 13, Dotfile, Text),
            ("target/shot.png".to_owned(), 5_000, Ignored, Images),
            ("target/log.txt".to_owned(), 300, Ignored, Text),
            ("src/main.rs".to_owned(), 900, Visible, Text),
            ("src/logo.png".to_owned(), 70, Visible, Images),
            (".notes/plan.md".to_owned(), 40, Dotfile, Text),
            // Ignored, though the folder it is in is only hidden.
            (".notes/target/old.md".to_owned(), 600, Ignored, Text),
        ];
        // The largest are shown; what is left mixes kinds and buckets.
        let shown = (0..MAX_DIRECT_FILES).map(|n| format!("many/big_{n:02}.wav"));
        files.extend(shown.map(|name| (name, 2_000, Visible, Audio)));
        files.extend([
            ("many/a.rs".to_owned(), 11, Visible, Text),
            ("many/b.png".to_owned(), 13, Visible, Images),
            ("many/.c.rs".to_owned(), 17, Dotfile, Text),
        ]);
        files
    }

    fn write_every_sort() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        for (name, size, ..) in every_sort() {
            let path = dir.path().join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, vec![b'x'; size]).unwrap();
        }
        fs::write(dir.path().join(".gitignore"), "target/\n#####").unwrap();
        dir
    }

    #[test]
    fn a_kind_and_a_bucket_together_count_the_files_that_are_both() {
        let dir = write_every_sort();
        let report = scan_storage(dir.path(), &AtomicBool::new(false), None).unwrap();
        let files = every_sort();
        let buckets = [
            HiddenBucket::Visible,
            HiddenBucket::Ignored,
            HiddenBucket::Git,
            HiddenBucket::Dotfile,
        ];
        let kinds = [
            KindFilter::All,
            KindFilter::Images,
            KindFilter::Audio,
            KindFilter::Video,
            KindFilter::Text,
        ];
        for kind in kinds {
            for bucket in buckets.map(Some).into_iter().chain([None]) {
                let filter = StorageFilter {
                    bucket,
                    kind,
                    ..StorageFilter::default()
                };
                let sum_in = |wanted: Option<HiddenBucket>| {
                    let both = files.iter().filter(|(.., b, k)| {
                        wanted.is_none_or(|wanted| wanted == *b)
                            && (kind == KindFilter::All || kind == *k)
                    });
                    both.map(|(_, size, ..)| *size as u64).sum::<u64>()
                };
                let slice = report.slice(&filter);
                let root = StorageId::ROOT;
                assert_eq!(
                    slice.size(&report, root).logical,
                    sum_in(bucket),
                    "{kind:?} in {bucket:?}"
                );
                // The buckets' own totals leave the chosen one aside.
                let partition = slice.buckets(&report, root);
                for bucket in buckets {
                    assert_eq!(
                        partition.get(bucket).logical,
                        sum_in(Some(bucket)),
                        "{kind:?}, {bucket:?} alone"
                    );
                }
                // A folder is what it shows.
                let shown = slice.children_sorted(&report, root, SizeMetric::Logical);
                let shown = shown.iter().map(|&id| slice.size(&report, id).logical);
                assert_eq!(shown.sum::<u64>(), sum_in(bucket));
            }
        }
    }

    #[test]
    fn a_group_is_marked_hidden_only_when_all_of_it_is() {
        let dir = write_every_sort();
        let report = scan_storage(dir.path(), &AtomicBool::new(false), None).unwrap();
        let group = |report: &StorageReport| {
            let mut groups = report.nodes.iter();
            let group = groups.find(|node| node.kind == StorageKind::FileGroup);
            group.unwrap().flags
        };
        assert_eq!(group(&report), HiddenFlags::NONE);
        for name in ["many/a.rs", "many/b.png"] {
            fs::remove_file(dir.path().join(name)).unwrap();
        }
        let report = scan_storage(dir.path(), &AtomicBool::new(false), None).unwrap();
        assert_eq!(group(&report), HiddenFlags::DOTFILE);
    }

    #[test]
    fn a_query_shows_the_files_it_shows_in_the_tree() {
        let parent = tempfile::tempdir().unwrap();
        let root = crate::canonical(parent.path()).unwrap().join("Photos");
        for name in [
            "src/main.rs",
            "src/raw/main.png",
            "old/main.rs",
            "notes.txt",
        ] {
            fs::create_dir_all(root.join(name).parent().unwrap()).unwrap();
            fs::write(root.join(name), name).unwrap();
        }
        let options = crate::ScanOptions::default();
        let tree = crate::scan(&root, options, &AtomicBool::new(false)).unwrap();
        // The app's tree holds its folders side by side: their names count.
        let tree = crate::Tree::join(&[(&tree, crate::NodeId::ROOT)]).unwrap();
        let report = scan_storage(&root, &AtomicBool::new(false), None).unwrap();
        for text in [
            "",
            "main",
            "src main",
            "main src raw",
            "photos",
            "photos .rs",
            "-photos",
            "-raw",
            "main -src",
            "raw -main",
            "nothing",
        ] {
            let filter = StorageFilter {
                query: Query::parse(text),
                ..StorageFilter::default()
            };
            let shown = crate::filter(&tree, &filter.query, KindFilter::All);
            let slice = report.slice(&filter);
            let tops = report.top_files_filtered(SizeMetric::Logical, &filter);
            for id in tree.ids().filter(|&id| tree.is_file(id)) {
                let node = report.node_for_abs(&tree.abs_path(id)).unwrap();
                let expected = shown.is_visible(id);
                assert_eq!(slice.is_visible(&report, node), expected, "{text:?}");
                let rel = &report.node(node).rel_path;
                let listed = tops.iter().any(|top| top.rel_path == *rel);
                assert_eq!(listed, expected, "{rel} in Top Files for {text:?}");
            }
        }
    }

    #[test]
    fn bulk_and_portable_listings_agree_on_regular_files_dirs_and_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("sub")).unwrap();
        fs::write(dir.path().join("a.txt"), vec![1_u8; 5000]).unwrap();
        fs::write(dir.path().join("empty.txt"), b"").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink("a.txt", dir.path().join("link.txt")).unwrap();

        let cancel = AtomicBool::new(false);
        let portable = bulk::read_dir_portable(dir.path(), &cancel).unwrap();
        #[cfg(target_os = "macos")]
        let mut buf = Vec::new();
        let active = bulk::read_dir_listing(
            dir.path(),
            &cancel,
            #[cfg(target_os = "macos")]
            &mut buf,
        )
        .unwrap();
        assert_eq!(portable.entries.len(), active.entries.len());

        for entry in &active.entries {
            let p = dir.path().join(&entry.file_name);
            let port_entry = portable
                .entries
                .iter()
                .find(|e| e.name == entry.name)
                .expect("matching entry");
            assert_eq!(entry.kind, port_entry.kind);
            let listing_has_sizes = cfg!(any(target_os = "macos", windows));
            assert_eq!(
                entry.measured.is_some(),
                listing_has_sizes && entry.kind != Kind::Dir,
                "{}",
                entry.name
            );
            if let Some(measured) = entry.measured {
                let port_measured = bulk::measure_file_portable(&p);
                assert_eq!(measured.size.logical, port_measured.size.logical);
                assert_eq!(measured.size.allocated, port_measured.size.allocated);
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn names_that_read_alike_keep_their_own_paths() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt as _;
        use std::path::Path;

        use super::{DirData, ScanState, build_report};
        let file = |native: &[u8]| {
            let native = OsStr::from_bytes(native);
            DirectFile {
                name: std::sync::Arc::from(native.to_string_lossy()),
                native_name: native.to_str().is_none().then(|| Box::from(native)),
                size: SizePair::default(),
                flags: HiddenFlags::NONE,
                kind_slot: Some(3),
            }
        };
        let names: [&[u8]; 3] = [
            b"bad-\xff.txt",
            "bad-\u{fffd}.txt".as_bytes(),
            b"bad-\xfe.txt",
        ];
        let mut root = DirData::root("root".into());
        root.child_dirs = vec![1];
        let native = OsStr::from_bytes(b"dir-\xff");
        let mut folder = DirData::new(
            native.to_string_lossy().into(),
            Some(Box::from(native)),
            native.to_string_lossy().into(),
            HiddenFlags::NONE,
        );
        folder.top_direct = names.map(file).into();
        let state = ScanState {
            dirs: vec![root, folder],
            ..ScanState::default()
        };
        let top = Path::new("/top");
        let report = build_report(top, state).unwrap();
        for name in names {
            let path = top.join(native).join(OsStr::from_bytes(name));
            let node = report.node_for_abs(&path).unwrap();
            assert_eq!(report.abs_path(node), path);
        }
        assert_eq!(report.node_for_abs(&top.join("dir-\u{fffd}")), None);
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn storage_reads_back_files_whose_names_are_not_utf8() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt as _;
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join(OsStr::from_bytes(b"dir-\xff"));
        fs::create_dir(&folder).unwrap();
        for name in [b"bad-\xff.txt".as_slice(), "bad-\u{fffd}.txt".as_bytes()] {
            fs::write(folder.join(OsStr::from_bytes(name)), name).unwrap();
        }
        let report = scan_storage(dir.path(), &AtomicBool::new(false), None).unwrap();
        let files = report.nodes.iter();
        let nodes = files
            .filter(|node| node.kind == StorageKind::File)
            .map(|node| report.abs_path(node.id));
        let tops = report.top_files(SizeMetric::Logical).iter();
        for path in nodes.chain(tops.map(|top| report.top_file_path(top))) {
            let own_name = path.file_name().unwrap().as_encoded_bytes();
            assert_eq!(fs::read(&path).unwrap(), own_name);
        }
    }

    #[test]
    fn a_listing_that_breaks_off_is_an_error_and_not_a_shorter_folder() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["a", "b", "c"] {
            fs::write(dir.path().join(name), name).unwrap();
        }
        let cancel = AtomicBool::new(false);
        let whole = fs::read_dir(dir.path()).unwrap();
        assert_eq!(
            bulk::collect_listing(whole, &cancel).unwrap().entries.len(),
            3
        );
        let broken = fs::read_dir(dir.path()).unwrap().take(2);
        let broken = broken.chain([Err(std::io::Error::other("the share went away"))]);
        assert!(bulk::collect_listing(broken, &cancel).is_err());
    }

    #[test]
    fn handles_single_file_and_cancellation() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("only.png");
        fs::write(&file, vec![9_u8; 42]).unwrap();
        let report = scan_storage(&file, &AtomicBool::new(false), None).unwrap();
        assert_eq!(report.node_count(), 1);
        assert_eq!(report.node(StorageId::ROOT).size.logical, 42);
        let images = StorageFilter {
            kind: KindFilter::Images,
            ..StorageFilter::default()
        };
        let slice = report.slice(&images);
        assert_eq!(slice.size(&report, StorageId::ROOT).logical, 42);
        assert_eq!(report.top_files(SizeMetric::Allocated).len(), 1);
        assert_eq!(
            report
                .top_files_for(SizeMetric::Logical, KindFilter::Images)
                .len(),
            1
        );

        let err = scan_storage(dir.path(), &AtomicBool::new(true), None).unwrap_err();
        assert!(matches!(err, ScanError::Cancelled), "{err:?}");

        let err = scan_storage_progressive(dir.path(), &AtomicBool::new(true), None, |_, _| {})
            .unwrap_err();
        assert!(matches!(err, ScanError::Cancelled), "{err:?}");
    }

    #[test]
    fn ignore_layer_reuses_parent_without_disk_probes_when_listing_has_no_ignore_files() {
        let dir = tempfile::tempdir().unwrap();
        let root = crate::canonical(dir.path()).unwrap();
        let parent = super::IgnoreLayer::for_root(&root);
        let plain = [bulk::DirEntryMeta {
            file_name: std::ffi::OsString::from("notes.txt"),
            name: "notes.txt".into(),
            kind: Kind::File,
            measured: None,
        }];
        let child = parent.for_dir(&root.join("missing_subdir"), &plain);
        assert!(std::sync::Arc::ptr_eq(&parent, &child));
    }

    #[test]
    fn storage_ignore_rules_match_scan_across_gitignore_ignore_and_git_exclude() {
        let dir = tempfile::tempdir().unwrap();
        let repo = crate::canonical(dir.path()).unwrap();
        fs::create_dir_all(repo.join(".git/info")).unwrap();
        fs::create_dir_all(repo.join("sub/deep")).unwrap();
        fs::create_dir_all(repo.join("build")).unwrap();
        fs::write(repo.join(".git/info/exclude"), "*.exc\n").unwrap();
        fs::write(repo.join(".gitignore"), "*.log\nbuild/\n!keep.log\n").unwrap();
        fs::write(repo.join("sub/.ignore"), "secret.txt\n").unwrap();
        fs::write(repo.join("sub/.gitignore"), "*.tmp\n").unwrap();

        for rel in [
            "a.txt",
            "drop.log",
            "keep.log",
            "excluded.exc",
            "build/out.bin",
            "sub/ok.txt",
            "sub/secret.txt",
            "sub/scratch.tmp",
            "sub/deep/nested.log",
            "sub/deep/keep.log",
        ] {
            fs::write(repo.join(rel), b"data").unwrap();
        }

        let scan_tree = crate::scan(
            &repo,
            crate::ScanOptions::default(),
            &AtomicBool::new(false),
        )
        .unwrap();
        let report = scan_storage(&repo, &AtomicBool::new(false), None).unwrap();

        for rel in [
            "a.txt",
            "drop.log",
            "keep.log",
            "excluded.exc",
            "build/out.bin",
            "sub/ok.txt",
            "sub/secret.txt",
            "sub/scratch.tmp",
            "sub/deep/nested.log",
            "sub/deep/keep.log",
        ] {
            let abs = repo.join(rel);
            let node = report.node_for_abs(&abs).unwrap();
            let storage_ignored = report.node(node).flags.is_ignored();
            let scan_listed = scan_tree.find_abs(&abs).is_some();
            assert_eq!(
                !storage_ignored, scan_listed,
                "ignore mismatch for {rel}: storage_ignored={storage_ignored}, scan_listed={scan_listed}"
            );
        }
    }

    #[test]
    fn storage_respects_parent_repo_gitignore_and_worktree_git_file() {
        let dir = tempfile::tempdir().unwrap();
        let repo = crate::canonical(dir.path()).unwrap();
        let git_real = repo.join("real_git");
        fs::create_dir_all(git_real.join("info")).unwrap();
        fs::write(git_real.join("info/exclude"), "*.wt\n").unwrap();

        let worktree = repo.join("wt");
        let sub = worktree.join("pkg");
        fs::create_dir_all(&sub).unwrap();
        fs::write(
            worktree.join(".git"),
            format!("gitdir: {}\n", git_real.display()),
        )
        .unwrap();
        fs::write(worktree.join(".gitignore"), "*.gen\n").unwrap();
        fs::write(sub.join("a.gen"), b"123").unwrap();
        fs::write(sub.join("b.wt"), b"123").unwrap();
        fs::write(sub.join("c.rs"), b"123").unwrap();

        let report = scan_storage(&sub, &AtomicBool::new(false), None).unwrap();
        assert!(
            report
                .node(report.node_for_abs(&sub.join("a.gen")).unwrap())
                .flags
                .is_ignored()
        );
        assert!(
            report
                .node(report.node_for_abs(&sub.join("b.wt")).unwrap())
                .flags
                .is_ignored()
        );
        assert!(
            !report
                .node(report.node_for_abs(&sub.join("c.rs")).unwrap())
                .flags
                .is_ignored()
        );
    }

    #[test]
    fn single_file_report_top_file_path_does_not_double_name() {
        let dir = tempfile::tempdir().unwrap();
        let file = crate::canonical(dir.path()).unwrap().join("solo.png");
        fs::write(&file, b"12345678").unwrap();
        let report = scan_storage(&file, &AtomicBool::new(false), None).unwrap();
        let tops = report.top_files(SizeMetric::Logical);
        assert_eq!(tops.len(), 1);
        assert_eq!(report.top_file_path(&tops[0]), file);
    }

    #[cfg(unix)]
    #[test]
    fn storage_ignore_layer_does_not_follow_symlink_ignore_files() {
        let dir = tempfile::tempdir().unwrap();
        let root = crate::canonical(dir.path()).unwrap();
        let outside = tempfile::tempdir().unwrap();
        let outside_ignore = outside.path().join("secret.ignore");
        fs::write(&outside_ignore, "kept.txt\n").unwrap();
        fs::create_dir(root.join(".git")).unwrap();
        std::os::unix::fs::symlink(&outside_ignore, root.join(".gitignore")).unwrap();
        fs::write(root.join("kept.txt"), b"hello").unwrap();

        let report = scan_storage(&root, &AtomicBool::new(false), None).unwrap();
        let node = report.node_for_abs(&root.join("kept.txt")).unwrap();
        assert!(!report.node(node).flags.is_ignored());
    }

    #[test]
    fn storage_slice_hides_empty_folders_under_exclude_only_query() {
        let dir = tempfile::tempdir().unwrap();
        let root = crate::canonical(dir.path()).unwrap();
        fs::create_dir(root.join("empty")).unwrap();
        fs::create_dir(root.join("only_excluded")).unwrap();
        fs::write(root.join("only_excluded/drop.txt"), b"123").unwrap();
        fs::write(root.join("keep.txt"), b"456").unwrap();

        let report = scan_storage(&root, &AtomicBool::new(false), None).unwrap();
        let filter = StorageFilter {
            query: Query::parse("-drop"),
            ..StorageFilter::default()
        };
        let slice = report.slice(&filter);
        assert!(!slice.is_visible(&report, report.find_rel("empty").unwrap()));
        assert!(!slice.is_visible(&report, report.find_rel("only_excluded").unwrap()));
        assert!(slice.is_visible(&report, report.find_rel("keep.txt").unwrap()));
    }

    #[test]
    fn should_insert_top_accepts_zero_allocated_sparse_files_with_nonzero_logical() {
        use std::collections::BinaryHeap;
        use std::sync::Arc;
        let mut heap = BinaryHeap::new();
        for ix in 0..super::MAX_TOP_FILES {
            let name = format!("f{ix:03}.bin");
            let mut joined = None;
            assert!(super::should_insert_top(
                &heap,
                super::MAX_TOP_FILES,
                0,
                10,
                "",
                &name,
                &mut joined
            ));
            super::insert_top(
                &mut heap,
                super::MAX_TOP_FILES,
                0,
                10,
                super::TopFile {
                    rel_path: Arc::from(name.as_str()),
                    name: Arc::from(name.as_str()),
                    ext: Arc::from("bin"),
                    size: SizePair {
                        allocated: 0,
                        logical: 10,
                    },
                    flags: HiddenFlags::NONE,
                    native_rel_path: None,
                },
            );
        }
        let mut joined = None;
        assert!(super::should_insert_top(
            &heap,
            super::MAX_TOP_FILES,
            0,
            10_000,
            "",
            "sparse.bin",
            &mut joined
        ));
    }

    #[test]
    fn without_paths_prunes_files_subtrees_extensions_and_top_files_accurately() {
        let dir = tempfile::tempdir().unwrap();
        let root = crate::canonical(dir.path()).unwrap();
        fs::create_dir_all(root.join("big/inner")).unwrap();
        fs::write(root.join("keep.txt"), vec![b'k'; 128]).unwrap();
        fs::write(root.join("big/drop.png"), vec![b'p'; 2048]).unwrap();
        fs::write(root.join("big/inner/deep.bin"), vec![b'd'; 4096]).unwrap();

        let report = scan_storage(&root, &AtomicBool::new(false), None).unwrap();
        assert_eq!(report.node(StorageId::ROOT).files, 3);
        assert_eq!(report.node(StorageId::ROOT).folders, 2);

        assert!(report.without_paths(&[]).is_none());
        assert!(report.without_paths(std::slice::from_ref(&root)).is_none());
        assert!(report.without_paths(&[root.join("missing.txt")]).is_none());

        let pruned = report.without_paths(&[root.join("big")]).unwrap();
        assert_eq!(pruned.node(StorageId::ROOT).files, 1);
        assert_eq!(pruned.node(StorageId::ROOT).folders, 0);
        assert_eq!(pruned.node(StorageId::ROOT).size.logical, 128);
        assert!(pruned.node_for_abs(&root.join("big")).is_none());
        assert!(pruned.node_for_abs(&root.join("keep.txt")).is_some());
        assert_eq!(pruned.top_files(SizeMetric::Logical).len(), 1);
        assert_eq!(
            pruned.top_files(SizeMetric::Logical)[0].name.as_ref(),
            "keep.txt"
        );

        let exts = pruned.extensions_filtered(SizeMetric::Logical, &StorageFilter::default());
        assert_eq!(exts.len(), 1);
        assert_eq!(exts[0].0.ext.as_ref(), "txt");
        assert_eq!(exts[0].0.files, 1);

        let slice = pruned.slice(&StorageFilter::default());
        assert_eq!(
            slice
                .children_sorted(&pruned, StorageId::ROOT, SizeMetric::Logical)
                .len(),
            1
        );
    }

    #[test]
    fn without_paths_adjusts_file_group_when_folded_top_file_is_removed() {
        let dir = tempfile::tempdir().unwrap();
        let root = crate::canonical(dir.path()).unwrap();
        let total_files = MAX_DIRECT_FILES + 5;
        for ix in 0..total_files {
            fs::write(root.join(format!("f{ix:03}.txt")), vec![b'a'; 64 + ix]).unwrap();
        }
        let report = scan_storage(&root, &AtomicBool::new(false), None).unwrap();
        assert_eq!(report.node(StorageId::ROOT).files, total_files as u64);

        let folded = report
            .top_files(SizeMetric::Logical)
            .iter()
            .map(|tf| report.top_file_path(tf))
            .find(|p| report.node_for_abs(p).is_none())
            .expect("smallest files are folded into FileGroup");
        let pruned = report.without_paths(std::slice::from_ref(&folded)).unwrap();
        assert_eq!(pruned.node(StorageId::ROOT).files, (total_files - 1) as u64);
        assert!(
            pruned
                .top_files(SizeMetric::Logical)
                .iter()
                .all(|tf| pruned.top_file_path(tf) != folded)
        );
    }

    #[test]
    fn without_paths_subtracts_all_folded_file_group_extensions_when_deleting_large_directory() {
        let dir = tempfile::tempdir().unwrap();
        let root = crate::canonical(dir.path()).unwrap();
        let bulk = root.join("bulk");
        fs::create_dir(&bulk).unwrap();
        fs::write(root.join("keep.txt"), vec![b'k'; 64]).unwrap();
        let bulk_files = MAX_DIRECT_FILES + 120;
        for i in 0..bulk_files {
            fs::write(
                bulk.join(format!("item_{i:03}.log")),
                vec![b'l'; 10 + (i % 5)],
            )
            .unwrap();
        }
        let report = scan_storage(&root, &AtomicBool::new(false), None).unwrap();
        let log_before = report
            .extensions
            .iter()
            .find(|s| s.ext.as_ref() == "log")
            .unwrap();
        assert_eq!(log_before.files, bulk_files as u64);

        let pruned = report.without_paths(std::slice::from_ref(&bulk)).unwrap();
        assert_eq!(pruned.node(StorageId::ROOT).files, 1);
        assert!(pruned.extensions.iter().all(|s| s.ext.as_ref() != "log"));
        let txt = pruned
            .extensions
            .iter()
            .find(|s| s.ext.as_ref() == "txt")
            .unwrap();
        assert_eq!(txt.files, 1);
        assert_eq!(txt.size.logical, 64);
    }
}

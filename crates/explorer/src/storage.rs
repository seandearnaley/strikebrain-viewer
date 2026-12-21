//! Disk usage analysis: full recursive scan including `.gitignore`d folders,
//! dotfiles, and `.git`, tracking both logical file sizes and allocated space
//! on disk, with hidden-space partitioning, extension totals, top files, and
//! live progressive snapshots for large folders.

use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap, VecDeque};
use std::ffi::OsString;
use std::fs;
use std::ops::Range;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};

use ignore::gitignore::{Gitignore, GitignoreBuilder};

use crate::scan::{entry_kind, resolve_root};
use crate::tree::{extension_of, push_lowercase};
use crate::{Kind, ScanError, TreeError, compare_names};

/// Maximum number of individual direct files kept under one folder node; any
/// remaining smaller direct files fold into a synthetic `[N Files]` node.
const MAX_DIRECT_FILES: usize = 16;

/// Maximum number of largest files kept per metric across the whole report.
const MAX_TOP_FILES: usize = 100;

/// Maximum number of unreadable directory paths kept for display.
const MAX_UNREADABLE_PATHS: usize = 32;

/// Maximum worker threads for storage scanning. Matches `scan/sizes.rs`: on
/// macOS, more than 5 threads doing `lstat` contend on vnode recycling.
const MAX_STORAGE_THREADS: usize = 5;

/// Queue length above which workers switch from breadth-first (discovering
/// top-level folders promptly) to depth-first (completing subtrees and keeping
/// the queue bounded).
const BFS_QUEUE_LIMIT: usize = 256;

/// Wait before emitting the very first partial snapshot so fast folders finish
/// cleanly in one shot without an intermediate redraw.
const FIRST_SNAPSHOT_DELAY: Duration = Duration::from_millis(120);

/// Floor and ceiling for spacing progressive snapshots. Actual delay adapts to
/// `last_build * 8` so snapshot assembly stays under ~12% of one core.
const MIN_SNAPSHOT_INTERVAL: Duration = Duration::from_millis(250);
const MAX_SNAPSHOT_INTERVAL: Duration = Duration::from_millis(1500);

/// Folder key for the scanned root directory.
const ROOT_KEY: usize = 0;

/// Which byte measurement to display and rank by.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum SizeMetric {
    /// Bytes allocated on disk (POSIX `st_blocks * 512`, or cluster-rounded on non-Unix).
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
}

/// Live counters emitted alongside progressive storage snapshots.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StorageProgress {
    /// Total entries visited so far (files + folders).
    pub items_seen: u64,
    /// Files measured so far.
    pub files_seen: u64,
    /// Folders discovered so far.
    pub folders_seen: u64,
    /// Running logical and allocated byte totals measured so far.
    pub size: SizePair,
    /// Whether the walk has ended and final report assembly is running.
    pub finalizing: bool,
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

    /// Whether the entry carries any hidden flag.
    #[must_use]
    pub const fn is_hidden(self) -> bool {
        self.0 != 0
    }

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

    const fn add(&mut self, bucket: HiddenBucket, size: SizePair) {
        match bucket {
            HiddenBucket::Visible => self.visible.add_assign(size),
            HiddenBucket::Ignored => self.ignored.add_assign(size),
            HiddenBucket::Git => self.git.add_assign(size),
            HiddenBucket::Dotfile => self.dotfile.add_assign(size),
        }
    }

    const fn add_assign(&mut self, other: Self) {
        self.visible.add_assign(other.visible);
        self.ignored.add_assign(other.ignored);
        self.git.add_assign(other.git);
        self.dotfile.add_assign(other.dotfile);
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
    pub name: Box<str>,
    /// Path relative to [`StorageReport::root`] with `/` separators. Empty for root and file groups.
    pub rel_path: Box<str>,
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
    children: Range<usize>,
}

/// Aggregated space usage for one lowercase file extension (`""` means no extension).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExtensionStat {
    /// Lowercase extension without leading dot, or `""` for extensionless files.
    pub ext: Box<str>,
    /// Total bytes across all files with this extension.
    pub size: SizePair,
    /// Subset of `size` belonging to hidden/ignored/`.git` files.
    pub hidden: SizePair,
    /// Number of files with this extension.
    pub files: u64,
}

/// One of the largest files discovered in a storage scan.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TopFile {
    /// Path relative to [`StorageReport::root`] with `/` separators.
    pub rel_path: Box<str>,
    /// File name.
    pub name: Box<str>,
    /// Lowercase extension without leading dot.
    pub ext: Box<str>,
    /// Logical and allocated bytes.
    pub size: SizePair,
    /// Hidden classification of this file.
    pub flags: HiddenFlags,
}

/// Complete or partial disk usage snapshot of one root directory (or single file).
#[derive(Clone, Debug)]
pub struct StorageReport {
    root: PathBuf,
    nodes: Vec<StorageNode>,
    child_ids: Vec<StorageId>,
    extensions: Vec<ExtensionStat>,
    top_allocated: Vec<TopFile>,
    top_logical: Vec<TopFile>,
    unreadable: Vec<PathBuf>,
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

    /// Resolves a relative `/`-separated path to its node id.
    #[must_use]
    pub fn find_rel(&self, rel: &str) -> Option<StorageId> {
        if rel.is_empty() {
            return Some(StorageId::ROOT);
        }
        let mut node = StorageId::ROOT;
        for part in rel.split('/').filter(|p| !p.is_empty()) {
            node = self
                .children(node)
                .iter()
                .copied()
                .find(|&child| self.nodes[child.index()].name.as_ref() == part)?;
        }
        Some(node)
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
            let name = name.to_str()?;
            node = self
                .children(node)
                .iter()
                .copied()
                .find(|&child| self.nodes[child.index()].name.as_ref() == name)?;
        }
        Some(node)
    }

    /// Returns the absolute path of `id` on disk. For [`StorageKind::FileGroup`],
    /// returns the parent folder's path.
    #[must_use]
    pub fn abs_path(&self, id: StorageId) -> PathBuf {
        let node = &self.nodes[id.index()];
        let target = if node.kind == StorageKind::FileGroup {
            node.parent.map_or(node, |p| &self.nodes[p.index()])
        } else {
            node
        };
        if target.rel_path.is_empty() {
            return self.root.clone();
        }
        let mut path = self.root.clone();
        for part in target.rel_path.split('/').filter(|p| !p.is_empty()) {
            path.push(part);
        }
        path
    }

    /// Extension totals sorted largest-first by `metric`.
    #[must_use]
    pub fn extensions_sorted(&self, metric: SizeMetric) -> Vec<&ExtensionStat> {
        let mut list: Vec<&ExtensionStat> = self.extensions.iter().collect();
        list.sort_by(|a, b| {
            b.size
                .get(metric)
                .cmp(&a.size.get(metric))
                .then_with(|| b.files.cmp(&a.files))
                .then_with(|| compare_names(&a.ext, &b.ext))
        });
        list
    }

    /// Largest files across the scanned root ranked by `metric`.
    #[must_use]
    pub fn top_files(&self, metric: SizeMetric) -> &[TopFile] {
        match metric {
            SizeMetric::Allocated => &self.top_allocated,
            SizeMetric::Logical => &self.top_logical,
        }
    }

    /// Paths of unreadable folders discovered (capped at 32 paths).
    #[must_use]
    pub fn unreadable(&self) -> &[PathBuf] {
        &self.unreadable
    }

    /// Total count of unreadable folders discovered.
    #[must_use]
    pub const fn unreadable_count(&self) -> u64 {
        self.unreadable_count
    }
}

/// Formats a byte count using binary units (`B`, `KB`, `MB`, `GB`, `TB`) with
/// one decimal place for KB and above, rounding half up.
///
/// ```
/// # use explorer::format_storage_size;
/// assert_eq!(format_storage_size(512), "512 B");
/// assert_eq!(format_storage_size(1536), "1.5 KB");
/// assert_eq!(format_storage_size(2 * 1024 * 1024 * 1024 * 1024), "2.0 TB");
/// ```
#[must_use]
pub fn format_storage_size(bytes: u64) -> String {
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let tenths = |scale: u128| (u128::from(bytes) * 10 + scale / 2) / scale;
    let mut scale: u128 = 1024;
    for unit in ["KB", "MB", "GB"] {
        let t = tenths(scale);
        if t < 10_240 {
            return format!("{}.{} {unit}", t / 10, t % 10);
        }
        scale *= 1024;
    }
    let t = tenths(scale);
    format!("{}.{} TB", t / 10, t % 10)
}

/// Scans `root` for full disk usage, including `.gitignore`d files, dotfiles,
/// and `.git`, without following symlinks.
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

    let root_name = root
        .file_name()
        .unwrap_or(root.as_os_str())
        .to_string_lossy()
        .into_owned()
        .into_boxed_str();
    let initial_ignore = initial_ignore(&root);
    let threads =
        std::thread::available_parallelism().map_or(1, |n| n.get().min(MAX_STORAGE_THREADS));

    let shared = SharedScan {
        root: root.clone(),
        cancel,
        progress,
        counters: Counters::default(),
        queue: Mutex::new(WorkQueue {
            items: VecDeque::from([WorkItem {
                dir_id: ROOT_KEY,
                abs_path: root.clone(),
                ignore: initial_ignore,
            }]),
            active: 0,
        }),
        wake: Condvar::new(),
        state: Mutex::new(ScanState {
            dirs: vec![DirData::root(root_name)],
            ext_map: HashMap::new(),
            top_alloc: BinaryHeap::new(),
            top_logic: BinaryHeap::new(),
            unreadable: Vec::new(),
            unreadable_count: 0,
        }),
        root_error: Mutex::new(None),
        snapshot: Mutex::new(SnapshotGate {
            next_due: Instant::now() + FIRST_SNAPSHOT_DELAY,
            emitted_any: false,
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

    shared.counters.finalizing.store(true, Ordering::Relaxed);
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
    let name = root
        .file_name()
        .unwrap_or(root.as_os_str())
        .to_string_lossy()
        .into_owned();
    let flags = name_flags(&name);
    let mut buckets = StorageBuckets::default();
    buckets.add(flags.bucket(), size);
    let ext = ext_of(&name);
    let top = TopFile {
        rel_path: name.clone().into_boxed_str(),
        name: name.clone().into_boxed_str(),
        ext: ext.clone(),
        size,
        flags,
    };
    Ok(StorageReport {
        root,
        nodes: vec![StorageNode {
            id: StorageId::ROOT,
            parent: None,
            name: name.into_boxed_str(),
            rel_path: Box::from(""),
            kind: StorageKind::File,
            size,
            buckets,
            files: 1,
            folders: 0,
            flags,
            children: 0..0,
        }],
        child_ids: Vec::new(),
        extensions: vec![ExtensionStat {
            ext,
            size,
            hidden: if flags.is_hidden() {
                size
            } else {
                SizePair::default()
            },
            files: 1,
        }],
        top_allocated: vec![top.clone()],
        top_logical: vec![top],
        unreadable: Vec::new(),
        unreadable_count: 0,
    })
}

fn allocated_bytes(meta: &fs::Metadata) -> u64 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        meta.blocks().saturating_mul(512)
    }
    #[cfg(not(unix))]
    {
        const BLOCK: u64 = 4096;
        let len = meta.len();
        if len == 0 {
            0
        } else {
            len.div_ceil(BLOCK).saturating_mul(BLOCK)
        }
    }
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

fn ext_of(name: &str) -> Box<str> {
    let mut lower = String::new();
    push_lowercase(&mut lower, name);
    extension_of(&lower).to_owned().into_boxed_str()
}

/// Immutable linked chain of directory `Gitignore` matchers. Cloning bumps a
/// single `Arc` refcount instead of copying compiled glob sets per folder.
struct IgnoreNode {
    matcher: Gitignore,
    parent: Option<Arc<Self>>,
}

impl IgnoreNode {
    fn is_ignored(&self, path: &Path, is_dir: bool) -> bool {
        let mut cursor = Some(self);
        while let Some(node) = cursor {
            match node.matcher.matched(path, is_dir) {
                ignore::Match::Ignore(_) => return true,
                ignore::Match::Whitelist(_) => return false,
                ignore::Match::None => cursor = node.parent.as_deref(),
            }
        }
        false
    }
}

fn initial_ignore(root: &Path) -> Option<Arc<IgnoreNode>> {
    let mut chain = None;
    let (global, _) = Gitignore::global();
    if !global.is_empty() {
        chain = Some(Arc::new(IgnoreNode {
            matcher: global,
            parent: chain,
        }));
    }
    let Some(git_root) = root.ancestors().find(|dir| dir.join(".git").exists()) else {
        return chain;
    };
    let mut ancestors: Vec<&Path> = root.ancestors().skip(1).collect();
    ancestors.reverse();
    let mut in_repo = false;
    for dir in ancestors {
        if dir == git_root {
            in_repo = true;
        }
        let has_git_dir = in_repo && dir.join(".git").is_dir();
        let has_gitignore = in_repo && dir.join(".gitignore").is_file();
        let has_ignore = dir.join(".ignore").is_file();
        if has_git_dir || has_gitignore || has_ignore {
            chain = push_dir_ignore(chain, dir, has_git_dir, has_gitignore, has_ignore);
        }
    }
    chain
}

fn push_dir_ignore(
    parent: Option<Arc<IgnoreNode>>,
    dir: &Path,
    has_git_dir: bool,
    has_gitignore: bool,
    has_ignore: bool,
) -> Option<Arc<IgnoreNode>> {
    let mut builder = GitignoreBuilder::new(dir);
    let mut added = false;
    // Precedence: .ignore overrides .gitignore, which overrides .git/info/exclude.
    // `Gitignore::matched` iterates matching globs in reverse order, so last wins.
    if has_git_dir {
        let exclude = dir.join(".git/info/exclude");
        if exclude.is_file() {
            let _ = builder.add(exclude);
            added = true;
        }
    }
    if has_gitignore {
        let _ = builder.add(dir.join(".gitignore"));
        added = true;
    }
    if has_ignore {
        let _ = builder.add(dir.join(".ignore"));
        added = true;
    }
    if !added {
        return parent;
    }
    let Ok(matcher) = builder.build() else {
        return parent;
    };
    if matcher.is_empty() {
        return parent;
    }
    Some(Arc::new(IgnoreNode { matcher, parent }))
}

#[derive(Default)]
struct Counters {
    items: AtomicU64,
    files: AtomicU64,
    folders: AtomicU64,
    allocated: AtomicU64,
    logical: AtomicU64,
    finalizing: AtomicBool,
}

impl Counters {
    fn snapshot(&self) -> StorageProgress {
        StorageProgress {
            items_seen: self.items.load(Ordering::Relaxed),
            files_seen: self.files.load(Ordering::Relaxed),
            folders_seen: self.folders.load(Ordering::Relaxed),
            size: SizePair {
                logical: self.logical.load(Ordering::Relaxed),
                allocated: self.allocated.load(Ordering::Relaxed),
            },
            finalizing: self.finalizing.load(Ordering::Relaxed),
        }
    }
}

struct WorkItem {
    dir_id: usize,
    abs_path: PathBuf,
    ignore: Option<Arc<IgnoreNode>>,
}

struct WorkQueue {
    items: VecDeque<WorkItem>,
    active: usize,
}

struct SnapshotGate<F> {
    next_due: Instant,
    emitted_any: bool,
    callback: F,
}

struct SharedScan<'a, F> {
    root: PathBuf,
    cancel: &'a AtomicBool,
    progress: Option<&'a AtomicU64>,
    counters: Counters,
    queue: Mutex<WorkQueue>,
    wake: Condvar,
    state: Mutex<ScanState>,
    root_error: Mutex<Option<std::io::Error>>,
    snapshot: Mutex<SnapshotGate<F>>,
}

#[derive(Clone)]
struct DirData {
    name: Box<str>,
    rel_path: Box<str>,
    flags: HiddenFlags,
    unreadable: bool,
    own_buckets: StorageBuckets,
    own_files: u64,
    child_dirs: Vec<usize>,
    top_direct: Vec<DirectFile>,
    remainder_buckets: StorageBuckets,
    remainder_count: u64,
}

impl DirData {
    fn root(name: Box<str>) -> Self {
        Self {
            name,
            rel_path: Box::from(""),
            flags: HiddenFlags::NONE,
            unreadable: false,
            own_buckets: StorageBuckets::default(),
            own_files: 0,
            child_dirs: Vec::new(),
            top_direct: Vec::new(),
            remainder_buckets: StorageBuckets::default(),
            remainder_count: 0,
        }
    }

    fn child(name: Box<str>, rel_path: Box<str>, flags: HiddenFlags) -> Self {
        Self {
            name,
            rel_path,
            flags,
            unreadable: false,
            own_buckets: StorageBuckets::default(),
            own_files: 0,
            child_dirs: Vec::new(),
            top_direct: Vec::new(),
            remainder_buckets: StorageBuckets::default(),
            remainder_count: 0,
        }
    }
}

#[derive(Clone, Debug)]
struct DirectFile {
    name: Box<str>,
    size: SizePair,
    flags: HiddenFlags,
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

#[derive(Clone)]
struct ScanState {
    dirs: Vec<DirData>,
    ext_map: HashMap<Box<str>, ExtensionStat>,
    top_alloc: BinaryHeap<Reverse<RankedFile>>,
    top_logic: BinaryHeap<Reverse<RankedFile>>,
    unreadable: Vec<PathBuf>,
    unreadable_count: u64,
}

#[derive(Default)]
struct WorkerStats {
    ext_map: HashMap<Box<str>, ExtensionStat>,
    top_alloc: BinaryHeap<Reverse<RankedFile>>,
    top_logic: BinaryHeap<Reverse<RankedFile>>,
    lower_buf: String,
    items: u64,
    files: u64,
    folders: u64,
    size: SizePair,
}

impl WorkerStats {
    fn is_empty(&self) -> bool {
        self.items == 0
            && self.ext_map.is_empty()
            && self.top_alloc.is_empty()
            && self.top_logic.is_empty()
    }

    fn record_file(&mut self, parent_rel: &str, name: &str, size: SizePair, flags: HiddenFlags) {
        self.lower_buf.clear();
        push_lowercase(&mut self.lower_buf, name);
        let ext = extension_of(&self.lower_buf);
        if let Some(stat) = self.ext_map.get_mut(ext) {
            stat.size.add_assign(size);
            if flags.is_hidden() {
                stat.hidden.add_assign(size);
            }
            stat.files += 1;
        } else {
            let owned: Box<str> = ext.to_owned().into_boxed_str();
            self.ext_map.insert(
                owned.clone(),
                ExtensionStat {
                    ext: owned,
                    size,
                    hidden: if flags.is_hidden() {
                        size
                    } else {
                        SizePair::default()
                    },
                    files: 1,
                },
            );
        }

        let want_alloc = should_insert_top(&self.top_alloc, size.allocated, size.logical);
        let want_logic = should_insert_top(&self.top_logic, size.logical, size.allocated);
        if want_alloc || want_logic {
            let top = TopFile {
                rel_path: join_rel(parent_rel, name),
                name: name.to_owned().into_boxed_str(),
                ext: ext.to_owned().into_boxed_str(),
                size,
                flags,
            };
            if want_alloc {
                insert_top(
                    &mut self.top_alloc,
                    size.allocated,
                    size.logical,
                    top.clone(),
                );
            }
            if want_logic {
                insert_top(&mut self.top_logic, size.logical, size.allocated, top);
            }
        }
        self.files += 1;
        self.items += 1;
        self.size.add_assign(size);
    }

    fn flush_into(
        &mut self,
        state: &mut ScanState,
        counters: &Counters,
        progress: Option<&AtomicU64>,
    ) {
        if self.items > 0 {
            counters.items.fetch_add(self.items, Ordering::Relaxed);
            counters.files.fetch_add(self.files, Ordering::Relaxed);
            counters.folders.fetch_add(self.folders, Ordering::Relaxed);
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
            self.files = 0;
            self.folders = 0;
            self.size = SizePair::default();
        }
        merge_ext_map(&mut state.ext_map, &mut self.ext_map);
        merge_top_heap(&mut state.top_alloc, &mut self.top_alloc);
        merge_top_heap(&mut state.top_logic, &mut self.top_logic);
    }
}

fn should_insert_top(heap: &BinaryHeap<Reverse<RankedFile>>, score: u64, other: u64) -> bool {
    if heap.len() < MAX_TOP_FILES {
        return true;
    }
    if score == 0 {
        return false;
    }
    heap.peek()
        .is_some_and(|smallest| (score, other) >= (smallest.0.score, smallest.0.other))
}

fn insert_top(heap: &mut BinaryHeap<Reverse<RankedFile>>, score: u64, other: u64, file: TopFile) {
    heap.push(Reverse(RankedFile { score, other, file }));
    if heap.len() > MAX_TOP_FILES {
        heap.pop();
    }
}

fn merge_ext_map(
    dst: &mut HashMap<Box<str>, ExtensionStat>,
    src: &mut HashMap<Box<str>, ExtensionStat>,
) {
    for (ext, part) in src.drain() {
        if let Some(existing) = dst.get_mut(&ext) {
            existing.size.add_assign(part.size);
            existing.hidden.add_assign(part.hidden);
            existing.files += part.files;
        } else {
            dst.insert(ext, part);
        }
    }
}

fn merge_top_heap(
    dst: &mut BinaryHeap<Reverse<RankedFile>>,
    src: &mut BinaryHeap<Reverse<RankedFile>>,
) {
    for item in src.drain() {
        if dst.len() < MAX_TOP_FILES {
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
            (dir.rel_path.clone(), dir.flags)
        };

        let result = scan_dir(
            &item.abs_path,
            &parent_rel,
            parent_flags,
            item.ignore,
            shared.cancel,
            &mut totals,
        );

        commit_dir_result(
            shared,
            item.dir_id,
            &item.abs_path,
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
    remainder_buckets: StorageBuckets,
    remainder_count: u64,
    subdirs: Vec<PendingSubdir>,
}

struct PendingSubdir {
    name: Box<str>,
    rel_path: Box<str>,
    abs_path: PathBuf,
    flags: HiddenFlags,
    ignore: Option<Arc<IgnoreNode>>,
}

struct RawEntry {
    file_name: OsString,
    name: String,
    kind: Kind,
}

struct DirListing {
    entries: Vec<RawEntry>,
    has_git_dir: bool,
    has_gitignore: bool,
    has_ignore: bool,
}

fn read_dir_entries(dir_path: &Path, cancel: &AtomicBool) -> Result<DirListing, std::io::Error> {
    let read_dir = fs::read_dir(dir_path)?;
    let mut entries = Vec::new();
    let mut has_git_dir = false;
    let mut has_gitignore = false;
    let mut has_ignore = false;

    for (ix, entry) in read_dir.enumerate() {
        if ix.is_multiple_of(256) && cancel.load(Ordering::Relaxed) {
            break;
        }
        let Ok(entry) = entry else {
            continue;
        };
        let Some(kind) = entry.file_type().ok().and_then(entry_kind) else {
            continue;
        };
        let file_name = entry.file_name();
        let name = file_name.to_string_lossy().into_owned();
        if kind == Kind::Dir && name == ".git" {
            has_git_dir = true;
        } else if kind != Kind::Dir {
            if name == ".gitignore" {
                has_gitignore = true;
            } else if name == ".ignore" {
                has_ignore = true;
            }
        }
        entries.push(RawEntry {
            file_name,
            name,
            kind,
        });
    }

    Ok(DirListing {
        entries,
        has_git_dir,
        has_gitignore,
        has_ignore,
    })
}

fn scan_dir(
    dir_path: &Path,
    parent_rel: &str,
    parent_flags: HiddenFlags,
    parent_ignore: Option<Arc<IgnoreNode>>,
    cancel: &AtomicBool,
    totals: &mut WorkerStats,
) -> Result<ScannedDir, std::io::Error> {
    let listing = read_dir_entries(dir_path, cancel)?;
    let dir_ignore = if !parent_flags.is_git_internal() && !parent_flags.is_ignored() {
        if listing.has_git_dir || listing.has_gitignore || listing.has_ignore {
            push_dir_ignore(
                parent_ignore,
                dir_path,
                listing.has_git_dir,
                listing.has_gitignore,
                listing.has_ignore,
            )
        } else {
            parent_ignore
        }
    } else {
        None
    };

    let mut path_buf = dir_path.to_path_buf();
    let mut own_buckets = StorageBuckets::default();
    let mut own_files = 0_u64;
    let mut direct_files = DirectTracker::default();
    let mut subdirs = Vec::new();

    for (ix, entry) in listing.entries.into_iter().enumerate() {
        if ix.is_multiple_of(256) && cancel.load(Ordering::Relaxed) {
            break;
        }
        path_buf.push(&entry.file_name);
        let is_dir = entry.kind == Kind::Dir;
        let flags = classify_entry(
            parent_flags,
            &entry.name,
            &path_buf,
            is_dir,
            dir_ignore.as_deref(),
        );
        if is_dir {
            let child_ignore = if flags.is_git_internal() || flags.is_ignored() {
                None
            } else {
                dir_ignore.clone()
            };
            subdirs.push(PendingSubdir {
                rel_path: join_rel(parent_rel, &entry.name),
                abs_path: path_buf.clone(),
                name: entry.name.into_boxed_str(),
                flags,
                ignore: child_ignore,
            });
            totals.folders += 1;
            totals.items += 1;
        } else {
            let size = fs::symlink_metadata(&path_buf).map_or_else(
                |_| SizePair::default(),
                |meta| SizePair {
                    logical: meta.len(),
                    allocated: allocated_bytes(&meta),
                },
            );
            own_buckets.add(flags.bucket(), size);
            own_files += 1;
            totals.record_file(parent_rel, &entry.name, size, flags);
            direct_files.push(DirectFile {
                name: entry.name.into_boxed_str(),
                size,
                flags,
            });
        }
        path_buf.pop();
    }

    Ok(ScannedDir {
        own_buckets,
        own_files,
        top_direct: direct_files.top,
        remainder_buckets: direct_files.remainder_buckets,
        remainder_count: direct_files.remainder_count,
        subdirs,
    })
}

fn classify_entry(
    parent_flags: HiddenFlags,
    name: &str,
    abs_path: &Path,
    is_dir: bool,
    ignore: Option<&IgnoreNode>,
) -> HiddenFlags {
    let mut flags = parent_flags.with(name_flags(name));
    if !flags.is_git_internal()
        && !flags.is_ignored()
        && let Some(matcher) = ignore
        && matcher.is_ignored(abs_path, is_dir)
    {
        flags = flags.with(HiddenFlags::IGNORED);
    }
    flags
}

#[derive(Default)]
struct DirectTracker {
    top: Vec<DirectFile>,
    remainder_buckets: StorageBuckets,
    remainder_count: u64,
}

impl DirectTracker {
    fn push(&mut self, file: DirectFile) {
        if self.top.len() == MAX_DIRECT_FILES
            && let Some(smallest) = self.top.last()
            && file_order(&file, smallest).is_ge()
        {
            self.remainder_buckets.add(file.flags.bucket(), file.size);
            self.remainder_count += 1;
            return;
        }
        self.top.push(file);
        self.top.sort_by(file_order);
        if self.top.len() > MAX_DIRECT_FILES
            && let Some(evicted) = self.top.pop()
        {
            self.remainder_buckets
                .add(evicted.flags.bucket(), evicted.size);
            self.remainder_count += 1;
        }
    }
}

fn file_order(a: &DirectFile, b: &DirectFile) -> std::cmp::Ordering {
    b.size
        .allocated
        .cmp(&a.size.allocated)
        .then_with(|| b.size.logical.cmp(&a.size.logical))
        .then_with(|| compare_names(&a.name, &b.name))
}

fn commit_dir_result<F>(
    shared: &SharedScan<'_, F>,
    dir_id: usize,
    dir_path: &Path,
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
                    state
                        .dirs
                        .push(DirData::child(sub.name, sub.rel_path, sub.flags));
                    child_ids.push(child_id);
                    new_work.push(WorkItem {
                        dir_id: child_id,
                        abs_path: sub.abs_path,
                        ignore: sub.ignore,
                    });
                }
                let dir = &mut state.dirs[dir_id];
                dir.own_buckets = scanned.own_buckets;
                dir.own_files = scanned.own_files;
                dir.top_direct = scanned.top_direct;
                dir.remainder_buckets = scanned.remainder_buckets;
                dir.remainder_count = scanned.remainder_count;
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
                if state.unreadable.len() < MAX_UNREADABLE_PATHS {
                    state.unreadable.push(dir_path.to_path_buf());
                }
            }
        }
        *dirs_since_flush += 1;
        if *dirs_since_flush >= 32 || totals.items >= 512 {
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
        gate.emitted_any = true;
    }
    let elapsed = start.elapsed();
    let interval = (elapsed * 8).clamp(MIN_SNAPSHOT_INTERVAL, MAX_SNAPSHOT_INTERVAL);
    gate.next_due = Instant::now() + interval;
}

fn build_report(root: &Path, mut state: ScanState) -> Result<StorageReport, ScanError> {
    let order = bfs_order(&state.dirs);
    let (dir_buckets, dir_files, dir_folders) = rollup_totals(&state.dirs, &order);
    let (nodes, child_ids) = emit_nodes(
        &mut state.dirs,
        &order,
        &dir_buckets,
        &dir_files,
        &dir_folders,
    )?;
    state.unreadable.sort();
    Ok(StorageReport {
        root: root.to_path_buf(),
        nodes,
        child_ids,
        extensions: state.ext_map.into_values().collect(),
        top_allocated: finish_top(state.top_alloc),
        top_logical: finish_top(state.top_logic),
        unreadable: state.unreadable,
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

fn rollup_totals(dirs: &[DirData], order: &[usize]) -> (Vec<StorageBuckets>, Vec<u64>, Vec<u64>) {
    let dir_count = dirs.len();
    let mut dir_buckets = vec![StorageBuckets::default(); dir_count];
    let mut dir_files = vec![0_u64; dir_count];
    let mut dir_folders = vec![0_u64; dir_count];
    for &key in order.iter().rev() {
        let dir = &dirs[key];
        let mut buckets = dir.own_buckets;
        let mut files = dir.own_files;
        let mut sub_folders = 0_u64;
        for &child_key in &dir.child_dirs {
            buckets.add_assign(dir_buckets[child_key]);
            files += dir_files[child_key];
            sub_folders += 1 + dir_folders[child_key];
        }
        dir_buckets[key] = buckets;
        dir_files[key] = files;
        dir_folders[key] = sub_folders;
    }
    (dir_buckets, dir_files, dir_folders)
}

fn emit_nodes(
    dirs: &mut [DirData],
    order: &[usize],
    dir_buckets: &[StorageBuckets],
    dir_files: &[u64],
    dir_folders: &[u64],
) -> Result<(Vec<StorageNode>, Vec<StorageId>), ScanError> {
    let dir_count = dirs.len();
    let mut nodes: Vec<StorageNode> = Vec::with_capacity(dir_count);
    let mut child_ids: Vec<StorageId> = Vec::new();
    let mut dir_to_node = vec![StorageId::ROOT; dir_count];

    let root_kind = dir_kind(dirs[ROOT_KEY].unreadable);
    dir_to_node[ROOT_KEY] = push_node(
        &mut nodes,
        None,
        dirs[ROOT_KEY].name.clone(),
        dirs[ROOT_KEY].rel_path.clone(),
        root_kind,
        dir_buckets[ROOT_KEY],
        dir_files[ROOT_KEY],
        dir_folders[ROOT_KEY],
        dirs[ROOT_KEY].flags,
    )?;

    for &key in order {
        let parent_id = dir_to_node[key];
        let start = child_ids.len();
        for i in 0..dirs[key].child_dirs.len() {
            let child_key = dirs[key].child_dirs[i];
            let child_node_id = push_node(
                &mut nodes,
                Some(parent_id),
                dirs[child_key].name.clone(),
                dirs[child_key].rel_path.clone(),
                dir_kind(dirs[child_key].unreadable),
                dir_buckets[child_key],
                dir_files[child_key],
                dir_folders[child_key],
                dirs[child_key].flags,
            )?;
            dir_to_node[child_key] = child_node_id;
            child_ids.push(child_node_id);
        }
        let parent_rel = dirs[key].rel_path.clone();
        let top_direct = std::mem::take(&mut dirs[key].top_direct);
        let remainder_buckets = dirs[key].remainder_buckets;
        let remainder_count = dirs[key].remainder_count;
        emit_direct_files(
            &mut nodes,
            &mut child_ids,
            parent_id,
            &parent_rel,
            top_direct,
            remainder_buckets,
            remainder_count,
        )?;
        nodes[parent_id.index()].children = start..child_ids.len();
    }
    Ok((nodes, child_ids))
}

fn emit_direct_files(
    nodes: &mut Vec<StorageNode>,
    child_ids: &mut Vec<StorageId>,
    parent_id: StorageId,
    parent_rel: &str,
    mut direct: Vec<DirectFile>,
    remainder_buckets: StorageBuckets,
    remainder_count: u64,
) -> Result<(), ScanError> {
    direct.sort_by(|a, b| {
        b.size
            .allocated
            .cmp(&a.size.allocated)
            .then_with(|| b.size.logical.cmp(&a.size.logical))
            .then_with(|| compare_names(&a.name, &b.name))
    });
    for f in direct {
        let rel = join_rel(parent_rel, &f.name);
        let mut buckets = StorageBuckets::default();
        buckets.add(f.flags.bucket(), f.size);
        child_ids.push(push_node(
            nodes,
            Some(parent_id),
            f.name,
            rel,
            StorageKind::File,
            buckets,
            1,
            0,
            f.flags,
        )?);
    }
    if remainder_count > 0 {
        let group_name = if remainder_count == 1 {
            Box::from("[1 File]")
        } else {
            format!("[{remainder_count} Files]").into_boxed_str()
        };
        let group_flags = if remainder_buckets.git.allocated > 0
            || remainder_buckets.git.logical > 0
        {
            HiddenFlags::GIT_INTERNAL
        } else if remainder_buckets.ignored.allocated > 0 || remainder_buckets.ignored.logical > 0 {
            HiddenFlags::IGNORED
        } else if remainder_buckets.dotfile.allocated > 0 || remainder_buckets.dotfile.logical > 0 {
            HiddenFlags::DOTFILE
        } else {
            HiddenFlags::NONE
        };
        child_ids.push(push_node(
            nodes,
            Some(parent_id),
            group_name,
            Box::from(""),
            StorageKind::FileGroup,
            remainder_buckets,
            remainder_count,
            0,
            group_flags,
        )?);
    }
    Ok(())
}

fn dir_kind(unreadable: bool) -> StorageKind {
    if unreadable {
        StorageKind::Unreadable
    } else {
        StorageKind::Dir
    }
}

fn join_rel(parent_rel: &str, name: &str) -> Box<str> {
    if parent_rel.is_empty() {
        name.to_owned().into_boxed_str()
    } else {
        format!("{parent_rel}/{name}").into_boxed_str()
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "node constructor maps directly to StorageNode fields"
)]
fn push_node(
    nodes: &mut Vec<StorageNode>,
    parent: Option<StorageId>,
    name: Box<str>,
    rel_path: Box<str>,
    kind: StorageKind,
    buckets: StorageBuckets,
    files: u64,
    folders: u64,
    flags: HiddenFlags,
) -> Result<StorageId, ScanError> {
    let raw = u32::try_from(nodes.len()).map_err(|_| TreeError::TooLarge)?;
    let id = StorageId::new(raw);
    nodes.push(StorageNode {
        id,
        parent,
        name,
        rel_path,
        kind,
        size: buckets.total(),
        buckets,
        files,
        folders,
        flags,
        children: 0..0,
    });
    Ok(id)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::atomic::AtomicBool;

    use super::{
        HiddenBucket, HiddenFlags, MAX_DIRECT_FILES, SizeMetric, StorageKind, format_storage_size,
        scan_storage, scan_storage_progressive,
    };
    use crate::ScanError;

    #[test]
    fn formats_storage_sizes_through_terabytes() {
        for (bytes, text) in [
            (0, "0 B"),
            (512, "512 B"),
            (1023, "1023 B"),
            (1024, "1.0 KB"),
            (1536, "1.5 KB"),
            (1024 * 1024 - 1, "1.0 MB"),
            (1024 * 1024 * 1024, "1.0 GB"),
            (1024_u64 * 1024 * 1024 * 1024 - 1, "1.0 TB"),
            (2_u64 * 1024 * 1024 * 1024 * 1024, "2.0 TB"),
        ] {
            assert_eq!(format_storage_size(bytes), text, "{bytes}");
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
        let root = report.node(super::StorageId::ROOT);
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

        let exts = report.extensions_sorted(SizeMetric::Logical);
        assert_eq!(exts[0].ext.as_ref(), "bin");
        assert_eq!(exts[0].hidden.logical, 500);

        let top = report.top_files(SizeMetric::Logical);
        assert_eq!(top[0].name.as_ref(), "out.bin");
        assert_eq!(top[0].size.logical, 500);
        assert!(top[0].flags.is_ignored());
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
    fn groups_direct_files_past_the_limit() {
        let dir = tempfile::tempdir().unwrap();
        let total = MAX_DIRECT_FILES + 5;
        for i in 0..total {
            fs::write(dir.path().join(format!("f{i:02}.txt")), vec![b'x'; i + 1]).unwrap();
        }
        let report = scan_storage(dir.path(), &AtomicBool::new(false), None).unwrap();
        let children = report.children_sorted(super::StorageId::ROOT, SizeMetric::Logical);
        assert_eq!(children.len(), MAX_DIRECT_FILES + 1);
        let group = children
            .iter()
            .map(|&id| report.node(id))
            .find(|n| n.kind == StorageKind::FileGroup)
            .unwrap();
        assert_eq!(group.name.as_ref(), "[5 Files]");
        assert_eq!(group.files, 5);
        assert_eq!(group.size.logical, 1 + 2 + 3 + 4 + 5);
    }

    #[test]
    fn handles_single_file_and_cancellation() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("only.dat");
        fs::write(&file, vec![9_u8; 42]).unwrap();
        let report = scan_storage(&file, &AtomicBool::new(false), None).unwrap();
        assert_eq!(report.node_count(), 1);
        assert_eq!(report.node(super::StorageId::ROOT).size.logical, 42);
        assert_eq!(report.top_files(SizeMetric::Allocated).len(), 1);

        let err = scan_storage(dir.path(), &AtomicBool::new(true), None).unwrap_err();
        assert!(matches!(err, ScanError::Cancelled), "{err:?}");

        let err = scan_storage_progressive(dir.path(), &AtomicBool::new(true), None, |_, _| {})
            .unwrap_err();
        assert!(matches!(err, ScanError::Cancelled), "{err:?}");
    }
}

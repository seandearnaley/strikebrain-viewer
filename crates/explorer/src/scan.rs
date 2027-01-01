//! Building a [`Tree`] from disk in two steps: [`scan`] lists names and
//! kinds on several threads, then [`read_sizes`] measures every file.
//!
//! The split exists for speed. Listing reads each folder once; a size needs
//! one `lstat` per file, and on macOS those calls contend in the kernel. On
//! the 1.7 million entries of the reference checkout the listing takes about
//! 2 s and the sizes about 5 s more, so the tree reaches the screen first
//! and the Size column fills in after.
//!
//! Each thread takes a folder from a shared queue, reads it once, adds the
//! rules its own ignore files hold, and records what those let through in
//! its own [`Batch`]: a name, a kind and the key of the parent folder. When
//! the queue is empty the batches are joined into a [`RawTree`], which sorts
//! itself into canonical order.

use std::ffi::OsStr;
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};

use crate::tree::{NO_PARENT, RawTree};
use crate::{Kind, Tree, TreeError};

mod changes;
mod outline;
pub(crate) mod rules;
mod sizes;
#[cfg(target_os = "macos")]
pub(crate) mod smb;

pub use changes::changes_matter;
pub use outline::DirectoryOutline;
use rules::IgnoreLayer;
pub use sizes::read_sizes;

/// Names skipped in every scan, whatever the ignore rules say.
const ALWAYS_SKIPPED: [&str; 2] = [".git", ".DS_Store"];

/// The most walker threads worth starting. On macOS, listing contends in
/// the kernel: on a 16-core M4 Max, listing 1.7 million entries took 2.0 s
/// on 5 or 6 threads, 2.5 s on 8 and 3.4 s on 10. (With a stat per file, as
/// before sizes moved to [`read_sizes`], 12 threads took 11.6 s.)
const MAX_WALK_THREADS: usize = 6;

const ROOT_KEY: usize = 0;

/// How to scan.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ScanOptions {
    /// List the entries that `.gitignore`, `.ignore`, `.git/info/exclude`
    /// and the global git excludes would hide. `.git` and `.DS_Store` stay
    /// skipped.
    pub show_ignored: bool,
}

/// How a scan uses the local directory listing cache on supported volumes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CacheMode {
    /// Validate every directory and reread any whose stamp changed.
    Validate,
    /// Reread all listings, including on servers with coarse timestamps.
    Rebuild,
}

/// Why a scan produced no tree.
#[derive(Debug)]
pub enum ScanError {
    /// The root is missing, is neither a folder nor a regular file, or
    /// cannot be read. Holds the operating system's error.
    Root(io::Error),
    /// The cancel flag was set before the scan finished.
    Cancelled,
    /// The folder holds more than a [`Tree`] can index.
    Tree(TreeError),
}

impl fmt::Display for ScanError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Root(err) => err.fmt(f),
            Self::Cancelled => f.write_str("the scan was cancelled"),
            Self::Tree(err) => err.fmt(f),
        }
    }
}

impl std::error::Error for ScanError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Root(err) => Some(err),
            Self::Cancelled => None,
            Self::Tree(err) => Some(err),
        }
    }
}

impl From<TreeError> for ScanError {
    fn from(err: TreeError) -> Self {
        Self::Tree(err)
    }
}

/// Scans the folder at `root` into a tree of names and kinds, walking on up
/// to six threads. Call it off the UI thread. The tree has no sizes; run
/// [`read_sizes`] on it next. A file is a tree of one node, with its size,
/// which [`read_sizes`] leaves as it is.
///
/// The rules: `.gitignore`, `.ignore`, `.git/info/exclude` and the global
/// git excludes apply unless [`ScanOptions::show_ignored`] is set, inside a
/// git repository or not. Which ignore files count depends on where `root`
/// is:
///
/// - Inside a git work tree (`root` or a folder above it holds `.git`):
///   git's rule. Every `.gitignore` from the repository root down applies,
///   with that repository's `.git/info/exclude`; `.gitignore` files above
///   the repository root do not. `.ignore` files apply from every folder
///   above `root`, as in ripgrep.
/// - Outside a repository: only ignore files at or below `root`.
///
/// An ignore file that is not a regular file, or is over 1 MiB, has no rules.
///
/// Dotfiles are listed; `.git` and `.DS_Store` are always skipped; symlinks
/// are leaves and never followed; FIFOs, sockets and devices are left out,
/// since reading one can block forever; a folder that cannot be read becomes
/// a [`Kind::Unreadable`] leaf. Entries the system cannot describe at all
/// are left out. There are no caps.
///
/// `root` is made absolute and canonical first, so [`Tree::root_path`] is
/// the real folder and the root node is named after it: `.` scans the
/// current folder under its own name, and a root that is a symlink is its
/// target.
///
/// Setting `cancel` stops the walk at the next entry each thread reads,
/// so a superseded scan ends early.
///
/// # Errors
///
/// [`ScanError::Root`] if the root is missing, neither a folder nor a
/// regular file, or unreadable;
/// [`ScanError::Cancelled`] if `cancel` was set; [`ScanError::Tree`] past
/// the tree's id limits.
pub fn scan(root: &Path, options: ScanOptions, cancel: &AtomicBool) -> Result<Tree, ScanError> {
    scan_observed(root, options, cancel, None)
}

fn scan_observed(
    root: &Path,
    options: ScanOptions,
    cancel: &AtomicBool,
    progress: Option<&AtomicUsize>,
) -> Result<Tree, ScanError> {
    let (root, file) = resolve_root(root)?;
    if let Some(size) = file {
        return Ok(Tree::file(&root, size));
    }
    let top = Folder {
        key: ROOT_KEY,
        path: root.clone(),
        rules: (!options.show_ignored).then(|| IgnoreLayer::for_root(&root, true)),
    };
    let threads = walk_threads();
    let shared = Shared {
        cancel,
        progress,
        next_key: AtomicUsize::new(ROOT_KEY + 1),
        queue: Mutex::default(),
        wake: Condvar::new(),
    };
    let (mut first, mut found) = (Batch::default(), Vec::new());
    shared
        .list(top, &mut first, &mut found)
        .map_err(ScanError::Root)?;
    *shared.lock() = Queue {
        folders: found,
        active: threads,
    };
    let mut batches = vec![first];
    std::thread::scope(|scope| {
        let workers: Vec<_> = (0..threads)
            .map(|_| scope.spawn(|| shared.work()))
            .collect();
        for worker in workers {
            batches.push(worker.join().expect("a scan thread does not panic"));
        }
    });
    if cancel.load(Ordering::Relaxed) {
        return Err(ScanError::Cancelled);
    }
    let folders = shared.next_key.into_inner();
    let tree = assemble(&root, folders, &batches)?;
    if cancel.load(Ordering::Relaxed) {
        return Err(ScanError::Cancelled);
    }
    Ok(tree)
}

/// Scans as [`scan`] does. If supplied, `progress` accumulates the number
/// of entries recorded below the root. Workers add in batches so a UI can
/// sample the count without synchronizing on every file. On macOS SMB mounts
/// a configured local cache can reuse directory listings. Progress on those
/// mounts counts names inspected before the current ignore rules are applied.
///
/// # Errors
///
/// The same errors as [`scan`].
pub fn scan_with_cache(
    root: &Path,
    options: ScanOptions,
    cancel: &AtomicBool,
    progress: Option<&AtomicUsize>,
    cache: Option<(&Path, CacheMode)>,
) -> Result<Tree, ScanError> {
    #[cfg(target_os = "macos")]
    if let Some((cache, mode)) = cache
        && smb::is_smb(root)?
    {
        return smb::scan(root, options, cancel, progress, cache, mode);
    }
    #[cfg(not(target_os = "macos"))]
    let _ = cache;
    scan_observed(root, options, cancel, progress)
}

/// Removes any cached SMB directory listing stored for `root` inside `cache`.
pub fn remove_smb_cache(cache: &Path, root: &Path) {
    #[cfg(target_os = "macos")]
    smb::remove_cache(cache, root);
    #[cfg(not(target_os = "macos"))]
    let _ = (cache, root);
}

/// What to scan: `root` made absolute and canonical, so the tree's root is
/// named after the real folder or file (not `.` or `..`) and a root that is
/// a symlink is its target; with its size when it is a regular file.
pub(crate) fn resolve_root(root: &Path) -> Result<(PathBuf, Option<u64>), ScanError> {
    let followed = fs::metadata(root).map_err(ScanError::Root)?;
    let file = if followed.is_dir() {
        None
    } else if followed.is_file() {
        Some(followed.len())
    } else {
        let message = format!("{} is not a folder or a file", root.display());
        return Err(ScanError::Root(io::Error::new(
            io::ErrorKind::NotADirectory,
            message,
        )));
    };
    Ok((canonical(root).map_err(ScanError::Root)?, file))
}

/// `path` made absolute and canonical, as a scan names its root: links
/// resolved, `.` and `..` gone. Folders are told apart by this path, so
/// every path compared with a tree's goes through it.
///
/// On Windows the system's answer starts with `\\?\`, which people do not
/// type and few programs take; it is dropped wherever the path means the
/// same without it. A path that needs it keeps it: a reserved name such as
/// `con`, a name ending in a dot, or more than 260 characters.
///
/// # Errors
///
/// The operating system's, when `path` does not exist or cannot be read.
#[cfg_attr(
    not(windows),
    expect(
        clippy::disallowed_methods,
        reason = "the one place that canonicalizes; elsewhere call this"
    )
)]
pub fn canonical(path: &Path) -> io::Result<PathBuf> {
    #[cfg(windows)]
    {
        dunce::canonicalize(path)
    }
    #[cfg(not(windows))]
    {
        fs::canonicalize(path)
    }
}

pub(crate) fn walk_threads() -> usize {
    std::thread::available_parallelism().map_or(1, |n| n.get().min(MAX_WALK_THREADS))
}

struct Folder {
    key: usize,
    path: PathBuf,
    /// The rules in force above it; none when ignored entries are shown.
    rules: Option<Arc<IgnoreLayer>>,
}

#[derive(Default)]
struct Queue {
    folders: Vec<Folder>,
    /// Threads that may still add folders.
    active: usize,
}

struct Shared<'a> {
    cancel: &'a AtomicBool,
    progress: Option<&'a AtomicUsize>,
    next_key: AtomicUsize,
    queue: Mutex<Queue>,
    wake: Condvar,
}

impl Shared<'_> {
    fn lock(&self) -> std::sync::MutexGuard<'_, Queue> {
        self.queue.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn work(&self) -> Batch {
        let (mut batch, mut found) = (Batch::default(), Vec::new());
        while let Some(folder) = self.next_folder(&mut found) {
            let key = folder.key;
            if self.list(folder, &mut batch, &mut found).is_err() {
                batch.unreadable.push(key);
            }
        }
        batch
    }

    /// Queues the folders `found` in the last one and takes the next. `None`
    /// once every thread has run out of folders, or on a cancel.
    fn next_folder(&self, found: &mut Vec<Folder>) -> Option<Folder> {
        let mut queue = self.lock();
        queue.folders.append(found);
        queue.active -= 1;
        loop {
            if self.cancel.load(Ordering::Relaxed) {
                break;
            }
            if let Some(folder) = queue.folders.pop() {
                queue.active += 1;
                if !queue.folders.is_empty() {
                    self.wake.notify_one();
                }
                return Some(folder);
            }
            if queue.active == 0 {
                break;
            }
            queue = self
                .wake
                .wait(queue)
                .unwrap_or_else(PoisonError::into_inner);
        }
        self.wake.notify_all();
        None
    }

    /// Reads `folder` once: what its rules let through goes to `batch`, and
    /// the folders among that to `found`.
    fn list(&self, folder: Folder, batch: &mut Batch, found: &mut Vec<Folder>) -> io::Result<()> {
        let mut path = folder.path;
        let mut entries = Vec::new();
        for entry in fs::read_dir(&path)? {
            if self.cancel.load(Ordering::Relaxed) {
                return Ok(());
            }
            let Ok(entry) = entry else { continue };
            let name = entry.file_name();
            // The type comes from the folder listing; nothing here stats the file.
            entries.push((name, entry.file_type().ok().and_then(entry_kind)));
        }
        let names = entries.iter().map(|(name, _)| name.as_os_str());
        let rules = folder.rules.map(|rules| rules.for_dir(&path, names));
        let before = batch.len();
        for (name, kind) in &entries {
            if self.cancel.load(Ordering::Relaxed) {
                return Ok(());
            }
            let Some(kind) = *kind else { continue };
            if ALWAYS_SKIPPED.iter().any(|&skip| name == skip) {
                continue;
            }
            path.push(name);
            let is_dir = kind == Kind::Dir;
            if !rules
                .as_ref()
                .is_some_and(|rules| rules.is_ignored(&path, is_dir))
            {
                let index = batch.push(folder.key, name, kind);
                if is_dir {
                    let key = self.next_key.fetch_add(1, Ordering::Relaxed);
                    batch.folders.push((index, key));
                    found.push(Folder {
                        key,
                        path: path.clone(),
                        rules: rules.clone(),
                    });
                }
            }
            path.pop();
        }
        if let Some(report) = self.progress {
            report.fetch_add(batch.len() - before, Ordering::Relaxed);
        }
        Ok(())
    }
}

/// What one walker thread recorded, one entry per listed path below the
/// root. Names share one buffer.
#[derive(Debug, Default)]
struct Batch {
    names: String,
    name_ends: Vec<usize>,
    native_names: Vec<(usize, Box<OsStr>)>,
    parent_key: Vec<usize>,
    kind: Vec<Kind>,
    /// `(entry, key)` for each folder entry.
    folders: Vec<(usize, usize)>,
    unreadable: Vec<usize>,
}

impl Batch {
    fn len(&self) -> usize {
        self.kind.len()
    }

    fn push(&mut self, parent_key: usize, name: &OsStr, kind: Kind) -> usize {
        let index = self.len();
        if let Some(utf8) = name.to_str() {
            self.names.push_str(utf8);
        } else {
            self.names.push_str(&name.to_string_lossy());
            self.native_names.push((index, Box::from(name)));
        }
        self.name_ends.push(self.names.len());
        self.parent_key.push(parent_key);
        self.kind.push(kind);
        index
    }

    fn name(&self, entry: usize) -> &str {
        let start = entry.checked_sub(1).map_or(0, |prev| self.name_ends[prev]);
        self.names
            .get(start..self.name_ends[entry])
            .expect("ends are recorded after whole names, so they lie on char boundaries")
    }
}

/// Kinds the explorer can display without opening a special file.
pub(crate) fn entry_kind(file_type: fs::FileType) -> Option<Kind> {
    if file_type.is_symlink() {
        Some(Kind::Symlink)
    } else if file_type.is_dir() {
        Some(Kind::Dir)
    } else if is_special(file_type) {
        None
    } else {
        Some(Kind::File)
    }
}

/// Whether the entry is a FIFO, a socket or a device: none is a file to
/// show, and opening a FIFO blocks until something writes to it.
#[cfg(unix)]
fn is_special(file_type: fs::FileType) -> bool {
    use std::os::unix::fs::FileTypeExt;
    file_type.is_fifo()
        || file_type.is_socket()
        || file_type.is_block_device()
        || file_type.is_char_device()
}

/// Elsewhere every entry that is neither a folder nor a link is a file.
#[cfg(not(unix))]
fn is_special(_: fs::FileType) -> bool {
    false
}

/// Joins the batches into a tree. `folders` counts the root.
fn assemble(root: &Path, folders: usize, batches: &[Batch]) -> Result<Tree, ScanError> {
    // Raw index 0 is the root; each batch's entries follow in order.
    let mut folder_raw = vec![NO_PARENT; folders];
    folder_raw[ROOT_KEY] = 0;
    let mut next = 1;
    for batch in batches {
        for &(entry, key) in &batch.folders {
            folder_raw[key] = u32::try_from(next + entry).map_err(|_| TreeError::TooLarge)?;
        }
        next += batch.len();
    }

    let root_name = root
        .file_name()
        .unwrap_or(root.as_os_str())
        .to_string_lossy();
    let mut raw = RawTree::new(&root_name, false)?;
    for batch in batches {
        let mut native_ix = 0;
        for entry in 0..batch.len() {
            let parent = folder_raw[batch.parent_key[entry]];
            if let Some((idx, os)) = batch.native_names.get(native_ix)
                && *idx == entry
            {
                raw.push_os(parent, os, batch.kind[entry])?;
                native_ix += 1;
            } else {
                raw.push(parent, batch.name(entry), batch.kind[entry])?;
            }
        }
    }
    for &key in batches.iter().flat_map(|batch| &batch.unreadable) {
        raw.set_kind(folder_raw[key], Kind::Unreadable);
    }
    Ok(raw.build(root.to_path_buf())?)
}

#[cfg(test)]
mod tests;

//! Scanning the folders, off the UI thread, each on its own.
//!
//! A folder's first scan puts its tree on screen as soon as its names are
//! read; sizes follow. A rescan (Refresh, Show ignored, a change on disk)
//! keeps the tree on screen, reads the sizes too when the tree on screen
//! has them, then swaps that folder's part of the tree, carrying checks,
//! open folders and the stage across by path. A folder that cannot be read
//! shows as one unreadable row with the system's message, keeping the view
//! it had until a scan can read it again.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use explorer::{
    CacheMode, Explorer, HeldNode, IdMap, Kind, NodeId, SavedFolder, ScanError, ScanOptions,
    SortKey, Tree, TreeError, read_sizes,
};
use gpui_kit::{AppContext as _, AsyncApp, Context, SharedString, WeakEntity};

use super::AppState;
use super::folders::{AskedInside, NextChange, ResolvedKind, Reveal, ScanActivity, ScanPhase};
use super::history::Record;

/// A scan that takes longer than this shows the progress bar.
pub(super) const SLOW_SCAN: Duration = Duration::from_millis(200);

impl AppState {
    /// A slow operation's actual phase, folder and discovery count.
    pub(crate) fn folder_activity(&self) -> Option<SharedString> {
        if let Some(delete_label) = self.active_delete_activity_for(None) {
            return Some(delete_label);
        }
        let Some((folder, activity)) = self
            .folders
            .iter()
            .filter_map(|folder| Some((folder, folder.activity.as_ref()?)))
            .filter(|(_, activity)| activity.slow)
            .min_by_key(|(folder, activity)| (folder.shown, activity.phase != ScanPhase::Listing))
        else {
            return self.folders.iter().find_map(|f| f.size_error.clone());
        };
        let name = folder
            .path
            .file_name()
            .unwrap_or(folder.path.as_os_str())
            .to_string_lossy();
        let label = if matches!(activity.phase, ScanPhase::Sizes { on_screen: true })
            && self.explorer.as_ref().is_some_and(|e| {
                e.tree()
                    .folder_at(&folder.path)
                    .is_some_and(|id| e.tree().display_size(id).is_some())
            }) {
            format!("Verifying saved sizes · {name}")
        } else if matches!(activity.phase, ScanPhase::Sizes { .. }) {
            format!("Updating file sizes · {name}")
        } else if let Some(err) = &folder.error
            && !folder.shown
        {
            format!("Reading {name} · {err}")
        } else if folder.shown {
            format!("Checking for changes · {name}")
        } else if activity.found > 0 {
            format!(
                "Reading {name} · {} entries",
                crate::explorer_panel::grouped(activity.found)
            )
        } else {
            format!("Reading {name}")
        };
        Some(label.into())
    }

    /// Whether scans list the files the ignore rules leave out.
    #[must_use]
    pub fn shows_ignored(&self) -> bool {
        self.show_ignored
    }

    /// Rescans every folder with the current rules, keeping the trees on
    /// screen until the new ones are ready. Does nothing for a tree with no
    /// folder. A folder not followed on disk because its watcher could not
    /// start is followed again.
    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        if self.has_pending_opens() {
            self.pending_opens.cache_mode = Some(CacheMode::Rebuild);
        }
        self.rescan_all(CacheMode::Rebuild, cx);
    }

    pub(crate) fn refresh_with_rev(&mut self, cx: &mut Context<Self>) -> u64 {
        if self.has_pending_opens() {
            self.pending_opens.cache_mode = Some(CacheMode::Rebuild);
        }
        self.mutation_rev += 1;
        let rev = self.mutation_rev;
        let keys: Vec<u64> = self.folders.iter().map(|folder| folder.key).collect();
        for key in keys {
            if self
                .folder(key)
                .is_some_and(|folder| folder.watch_error.is_some())
            {
                self.follow(key, cx);
            }
            self.start_scan_for_mutation(key, CacheMode::Rebuild, Some(rev), cx);
        }
        rev
    }

    pub(super) fn rescan_all(&mut self, mode: CacheMode, cx: &mut Context<Self>) {
        let keys: Vec<u64> = self.folders.iter().map(|folder| folder.key).collect();
        for key in keys {
            self.scan_folder(key, mode, cx);
        }
    }

    /// Rescans one folder, following it again if its watcher failed.
    pub(super) fn refresh_folder(&mut self, key: u64, cx: &mut Context<Self>) {
        self.scan_folder(key, CacheMode::Validate, cx);
    }

    fn scan_folder(&mut self, key: u64, mode: CacheMode, cx: &mut Context<Self>) {
        if self
            .folder(key)
            .is_some_and(|folder| folder.watch_error.is_some())
        {
            self.follow(key, cx);
        }
        self.start_scan(key, mode, cx);
    }

    /// Shows or hides the files the ignore rules leave out, by rescanning
    /// every folder. Does nothing for a tree with no folder.
    pub fn toggle_show_ignored(&mut self, cx: &mut Context<Self>) {
        if self.folders.is_empty() && !self.has_pending_opens() {
            return;
        }
        self.show_ignored = !self.show_ignored;
        self.rescan_all(CacheMode::Validate, cx);
        cx.notify();
    }

    /// A rescan keeps the size column populated when a sized tree is already
    /// on screen. An unreadable placeholder's zero is not a measured size.
    fn folder_has_sizes(&self, key: u64) -> bool {
        let Some(top) = self
            .folder(key)
            .and_then(|folder| self.folder_node(&folder.path))
        else {
            return false;
        };
        self.explorer.as_ref().is_some_and(|explorer| {
            let tree = explorer.tree();
            tree.node(top)
                .is_some_and(|top| tree.kind(top) == Kind::Dir && tree.size(top).is_some())
        })
    }

    /// Scans the folder `key` on the background executor and puts its tree
    /// on screen, superseding its running scan.
    pub(super) fn start_scan(&mut self, key: u64, mode: CacheMode, cx: &mut Context<Self>) {
        self.start_scan_for_mutation(key, mode, None, cx);
    }

    pub(super) fn start_scan_for_mutation(
        &mut self,
        key: u64,
        mode: CacheMode,
        mutation_rev: Option<u64>,
        cx: &mut Context<Self>,
    ) {
        let cache = self.scan_cache.clone();
        let options = ScanOptions {
            show_ignored: self.show_ignored,
        };
        self.scans += 1;
        let generation = self.scans;
        let sizes_first = self.folder_has_sizes(key);
        let Some(folder) = self.folder_mut(key) else {
            return;
        };
        folder.rescan_pending = false;
        folder.size_error = None;
        folder.scan_mutation_rev = mutation_rev;
        let entries = Arc::new(AtomicUsize::new(0));
        let reported = Arc::clone(&entries);
        folder.cancel.store(true, Ordering::Relaxed);
        let cancel = Arc::new(AtomicBool::new(false));
        folder.cancel = Arc::clone(&cancel);
        folder.generation = generation;
        folder.activity = Some(ScanActivity {
            phase: ScanPhase::Listing,
            slow: false,
            found: 0,
        });
        folder.browse = None;
        let root = folder.path.clone();
        let needs_resolve = folder.pending_resolve.is_some();

        // Each task ends early with an error only when the state is gone.
        folder.slow_task = Some(Self::spawn_slow_monitor(key, generation, reported, cx));
        folder.scan_task = Some(cx.spawn(async move |this, cx| {
            let Some(scan_root) =
                resolve_scan_root(&this, key, generation, root, needs_resolve, cx).await?
            else {
                return Ok(());
            };
            let worker_cancel = Arc::clone(&cancel);
            let scanned = cx
                .background_spawn(async move {
                    explorer::scan_with_cache(
                        &scan_root,
                        options,
                        &worker_cancel,
                        Some(&entries),
                        cache.as_deref().map(|dir| (dir, mode)),
                    )
                })
                .await
                .map(Arc::new);
            if sizes_first && let Ok(tree) = &scanned {
                // A cancelled read means a newer scan has replaced this one.
                this.update(cx, |this, cx| {
                    this.measuring_before_display(key, generation, cx);
                })?;
                let (sized, sizes_cancel) = (Arc::clone(tree), Arc::clone(&cancel));
                if let Err(err) = cx
                    .background_spawn(async move { read_sizes(&sized, &sizes_cancel) })
                    .await
                {
                    return this.update(cx, |this, cx| {
                        this.finish_scan(key, generation, scanned, cx);
                        this.size_failed(key, generation, &err, cx);
                    });
                }
            }
            let shown = this.update(cx, |this, cx| {
                this.finish_scan(key, generation, scanned, cx)
            })?;
            let Some(tree) = shown else {
                return Ok(());
            };
            // A cancelled read leaves the folder's Size cells blank; a newer
            // scan has replaced this tree by then.
            let sized = cx
                .background_spawn(async move { read_sizes(&tree, &cancel) })
                .await;
            this.update(cx, |this, cx| match sized {
                Ok(()) => this.finish_sizes(key, generation, cx),
                Err(err) => this.size_failed(key, generation, &err, cx),
            })?;
            Ok(())
        }));
        cx.notify();
    }

    fn spawn_slow_monitor(
        key: u64,
        generation: u64,
        reported: Arc<AtomicUsize>,
        cx: &mut Context<Self>,
    ) -> gpui_kit::Task<gpui_kit::Result<()>> {
        let timer = cx.background_executor().timer(SLOW_SCAN);
        cx.spawn(async move |this, cx| {
            timer.await;
            this.update(cx, |this, cx| this.mark_slow(key, generation, cx))?;
            // Sample the workers at the progress indicator's cadence. Walkers
            // never wake the UI or contend with drawing on a per-entry basis.
            loop {
                let active = this.update(cx, |this, cx| {
                    let Some(activity) = this
                        .folder_mut(key)
                        .filter(|f| f.generation == generation)
                        .and_then(|f| f.activity.as_mut())
                        .filter(|a| a.phase == ScanPhase::Listing)
                    else {
                        return false;
                    };
                    let found = reported.load(Ordering::Relaxed);
                    if found != activity.found {
                        activity.found = found;
                        cx.notify();
                    }
                    true
                })?;
                if !active {
                    return Ok(());
                }
                cx.background_executor().timer(SLOW_SCAN).await;
            }
        })
    }

    fn measuring_before_display(&mut self, key: u64, generation: u64, cx: &mut Context<Self>) {
        if let Some(folder) = self
            .folder_mut(key)
            .filter(|folder| folder.generation == generation)
        {
            if let Some(activity) = &mut folder.activity {
                activity.phase = ScanPhase::Sizes { on_screen: false };
            }
            cx.notify();
        }
    }

    pub(super) fn mark_slow(&mut self, key: u64, generation: u64, cx: &mut Context<Self>) {
        let Some(folder) = self
            .folder_mut(key)
            .filter(|folder| folder.generation == generation)
        else {
            return;
        };
        let Some(activity) = &mut folder.activity else {
            return;
        };
        activity.slow = true;
        if activity.phase == ScanPhase::Listing {
            self.start_browsing(key, generation, cx);
        }
        cx.notify();
    }

    /// Puts a finished scan of the folder `key` on screen, if it is still
    /// that folder's latest. Returns the tree when its sizes are still to be
    /// read.
    pub(super) fn finish_scan(
        &mut self,
        key: u64,
        generation: u64,
        scanned: Result<Arc<Tree>, ScanError>,
        cx: &mut Context<Self>,
    ) -> Option<Arc<Tree>> {
        let folder = self
            .folder_mut(key)
            .filter(|folder| folder.generation == generation)?;
        let activity = folder.activity.take();
        folder.browse = None;
        let old = folder.path.clone();
        let (tree, error) = match scanned {
            Ok(tree) => (tree, None),
            Err(ScanError::Cancelled) => return None,
            Err(err) => (
                Arc::new(Tree::unreadable(&old)),
                Some(os_message(&err.to_string()).to_owned()),
            ),
        };
        let path = tree.root_path().to_path_buf();
        // A first scan of a folder a tree on screen lists already: its files
        // are there.
        let unseen = !folder.shown;
        let first = unseen && self.folder_node(&old).is_none();
        if first && self.listed(&path).is_some() {
            let asked = self.take_folder(key, cx);
            self.settle_asked_inside(asked, cx);
            self.landed(cx);
            self.settle_asked_files(cx);
            return None;
        }
        if error.is_none() {
            self.absorb_listed_folders(key, first, &tree, cx);
        }
        let before = self.before();
        let joined = self.install_folder(key, &old, &tree, error.is_some());
        let map = match joined {
            Ok(joined) => joined,
            Err(err) => {
                // Past the tree's limits: the folder stays as it was.
                if let Some(folder) = self.folder_mut(key) {
                    folder.error = Some(err.to_string().into());
                }
                cx.notify();
                return None;
            }
        };
        let folder = self.folder_mut(key)?;
        if error.is_none() && !tree.has_sizes() {
            folder.activity = activity.map(|a| ScanActivity {
                phase: ScanPhase::Sizes { on_screen: true },
                ..a
            });
        } else {
            folder.slow_task = None;
        }
        folder.shown = true;
        folder.pending_resolve = None;
        folder.path.clone_from(&path);
        let readable = error.is_none();
        let listed_mutation = folder.scan_mutation_rev.take();
        let became_folder = readable && folder.file && tree.kind(NodeId::ROOT) == Kind::Dir;
        folder.file &= !became_folder;
        let is_file = folder.file;
        folder.error = error.map(Into::into);
        if became_folder {
            self.follow(key, cx);
        }
        self.finish_scan_library(&tree, generation, readable, is_file, listed_mutation, cx);
        if readable {
            self.restore_waiting(key, &path);
        }
        self.selection_changed();
        self.settle_pending_focus_path(&path, cx);
        let settling = self.restore.is_some() || self.restore_top.is_some();
        let row = self.folder(key)?;
        let (due, file) = (row.reveal == Reveal::Due, row.file);
        match self.folder_node(&path) {
            // Added while the app runs: its row is the focus row, on screen.
            // Checks saved for it can put a file on a blank stage, a change
            // the person did not make.
            Some(top) if first && !settling && (due || file) => {
                self.reveal(top, cx);
                self.record(Record::Replace);
            }
            landed => {
                self.landed_keeping(before, &map, cx);
                // Added while the app runs, and hidden by the filter in what
                // was listed so far: the whole tree has a match, or shows
                // that the filter hides it.
                if let Some(top) = landed.filter(|_| due) {
                    self.reveal(top, cx);
                }
            }
        }
        if let Some(folder) = self.folder_mut(key).filter(|_| due) {
            folder.reveal = Reveal::Done;
        }
        let asked = self
            .folder_mut(key)
            .map_or_else(Vec::new, |folder| std::mem::take(&mut folder.asked_inside));
        self.settle_asked_inside(asked, cx);
        self.settle_asked_files(cx);
        self.settle_link(cx);
        self.prune_missing_compare_items(cx);
        self.on_follow_scan_settled(&path, readable, cx);
        self.scan_settled(key, cx);
        (readable && !tree.has_sizes()).then_some(tree)
    }

    fn finish_scan_library(
        &mut self,
        tree: &Tree,
        generation: u64,
        readable: bool,
        is_file: bool,
        listed_mutation: Option<u64>,
        cx: &mut Context<Self>,
    ) {
        let path = tree.root_path();
        self.reconcile_deleted_after_scan(path, generation, readable);
        if !is_file {
            if let Some(rev) = listed_mutation {
                self.last_listed_mutation.insert(path.to_owned(), rev);
            } else {
                self.last_listed_mutation.remove(path);
            }
            super::LibraryChange::listed(tree, readable, cx);
        }
    }

    pub(super) fn install_folder(
        &mut self,
        key: u64,
        old: &Path,
        tree: &Tree,
        unreadable: bool,
    ) -> Result<IdMap, TreeError> {
        let (map, current) = self.join(key, old, tree, unreadable)?;
        self.carry(&map, current);
        Ok(map)
    }

    /// Joins `tree`, the folder `key` last seen at `old`, into the tree on
    /// screen: in place of its tree there, or as a new top-level folder in
    /// its place among the folders. A folder that could no longer be read
    /// keeps the view it had, to restore when it can be again.
    fn join(
        &mut self,
        key: u64,
        old: &Path,
        tree: &Tree,
        unreadable: bool,
    ) -> Result<(IdMap, Option<HeldNode>), TreeError> {
        let at = self
            .folders
            .iter()
            .position(|folder| folder.key == key)
            .unwrap_or(self.folders.len());
        let next = self.folders[at..]
            .iter()
            .skip(1)
            .filter(|folder| folder.pending_resolve.is_none())
            .find_map(|folder| self.folder_node(&folder.path));
        let fresh = self.explorer.is_none().then(|| self.new_explorer());
        let (current, folders) = (self.current, &mut self.folders);
        let explorer = self
            .explorer
            .get_or_insert_with(|| fresh.unwrap_or_else(Explorer::empty));
        let on_screen = Arc::clone(explorer.tree());
        let Some(top) = on_screen.folder_at(old) else {
            // Before the next folder on screen, by its place in the tree:
            // one this scan takes in has left the list, not the tree yet.
            let index = {
                let mut tops = on_screen.folders();
                let last = tops.len();
                let next = next.and_then(|next| on_screen.node(next));
                next.and_then(|next| tops.position(|top| top == next))
                    .unwrap_or(last)
            };
            return explorer.add_folder(tree, index, current);
        };
        if unreadable
            && on_screen.kind(top) == Kind::Dir
            && let Some(folder) = folders.get_mut(at)
            && folder.waiting.is_none()
        {
            folder.waiting = Some(explorer.snapshot().folder(top));
        }
        explorer.replace_folder(top, tree, current)
    }

    /// Absorbs open folders and standalone files now listed by `tree`.
    /// Placeholders whose background path resolution is still running are left
    /// alone so their batch slot and reveal/file intent settle once resolution
    /// finishes.
    fn absorb_listed_folders(
        &mut self,
        key: u64,
        first: bool,
        tree: &Tree,
        cx: &mut Context<Self>,
    ) {
        let taken: Vec<u64> = self
            .folders
            .iter()
            .filter(|other| {
                other.key != key
                    && other.pending_resolve.is_none()
                    && tree.find_abs(&other.path).is_some()
            })
            .map(|other| other.key)
            .collect();
        for each in taken {
            let preserve = self
                .folder(each)
                .filter(|other| first && other.key > key && !other.file)
                .map(|other| AskedInside {
                    path: other.path.clone(),
                    saved: other.waiting.clone(),
                    place: other.place,
                    reveal: other.reveal,
                });
            let asked = self.take_folder(each, cx);
            if let Some(folder) = self.folder_mut(key) {
                if let Some(entry) = preserve {
                    folder.asked_inside.push(entry);
                }
                folder.asked_inside.extend(asked);
            }
        }
    }

    /// Takes the folder `key` out of the list, stopping its scan and its
    /// watcher, and gives back what was asked for inside it meanwhile.
    fn take_folder(&mut self, key: u64, cx: &mut Context<Self>) -> Vec<AskedInside> {
        let Some(at) = self.folders.iter().position(|folder| folder.key == key) else {
            return Vec::new();
        };
        let mut removed = self.folders.remove(at);
        if let Some(pending) = removed.pending_resolve.take() {
            self.record_batch_resolution(pending.batch, None, None, cx);
        }
        if removed.shown && !removed.file {
            self.last_listed_mutation.remove(&removed.path);
            self.drop_completed_deletes_for_root(&removed.path);
            cx.emit(super::LibraryChange::Removed(removed.path.clone()));
        }
        if !removed.file {
            self.forget_listing(removed.path.clone(), cx);
            self.stop_following_if_removed(&removed.path);
        }
        std::mem::take(&mut removed.asked_inside)
    }

    #[cfg(test)]
    pub(crate) fn refresh_and_land(&mut self, cx: &mut Context<Self>) {
        self.refresh(cx);
        let refreshed = |f: &super::folders::Folder| (f.key, f.generation, f.path.clone());
        let folders: Vec<_> = self.folders.iter().map(refreshed).collect();
        for (key, generation, path) in folders {
            let tree = explorer::scan(&path, ScanOptions::default(), &AtomicBool::new(false));
            self.finish_scan(key, generation, tree.map(Arc::new), cx);
        }
        for folder in &mut self.folders {
            folder.scan_task = None;
        }
    }

    fn restore_waiting(&mut self, key: u64, path: &Path) {
        let waiting = self.folder_mut(key).and_then(|f| f.waiting.take());
        if let (Some(saved), Some(explorer)) = (waiting, self.explorer.as_mut()) {
            explorer.restore_folder(&SavedFolder {
                path: path.to_path_buf(),
                ..saved
            });
        }
    }

    /// The sizes of the folder `key` on screen are in. Under a Size sort
    /// they reorder the rows, which keeps the focus row on screen as any
    /// command that rebuilds the rows does.
    pub(super) fn finish_sizes(&mut self, key: u64, generation: u64, cx: &mut Context<Self>) {
        let Some(folder) = self
            .folder_mut(key)
            .filter(|folder| folder.generation == generation)
        else {
            return;
        };
        folder.activity = None;
        folder.slow_task = None;
        folder.next_change = NextChange::Rescans;
        let Some(explorer) = &mut self.explorer else {
            return;
        };
        explorer.sizes_loaded();
        let sorted_by_size = explorer.sort().key == SortKey::Size;
        if sorted_by_size {
            // The sizes reorder the gallery too.
            self.gallery_changes += 1;
        }
        if self.restore_top.is_some() {
            self.landed(cx);
        } else if sorted_by_size {
            self.rows_replaced(cx);
        } else {
            cx.notify();
        }
        self.scan_settled(key, cx);
    }

    /// A scan of the folder `key` landed or failed: if its folder changed
    /// on disk meanwhile, rescan it once.
    fn scan_settled(&mut self, key: u64, cx: &mut Context<Self>) {
        let pending = self
            .folder_mut(key)
            .is_some_and(|folder| std::mem::take(&mut folder.rescan_pending));
        if pending {
            self.folder_changed(key, cx);
        }
    }

    fn size_failed(&mut self, key: u64, generation: u64, err: &ScanError, cx: &mut Context<Self>) {
        let Some(folder) = self.folder_mut(key).filter(|f| f.generation == generation) else {
            return;
        };
        folder.activity = None;
        folder.slow_task = None;
        folder.next_change = NextChange::Rescans;
        if !matches!(err, ScanError::Cancelled) {
            folder.size_error = Some(
                format!(
                    "Couldn't verify sizes · {} · {}",
                    folder.path.display(),
                    os_message(&err.to_string())
                )
                .into(),
            );
        }
        cx.notify();
        self.scan_settled(key, cx);
    }

    /// Puts a tree built in memory on screen, as it is, with the filter
    /// asked for.
    pub(super) fn show_tree(&mut self, tree: Arc<Tree>) {
        let mut explorer = Explorer::new(tree);
        explorer.set_sort(self.sort);
        if self.filter_asked() {
            // Synchronous: this runs once.
            explorer.set_filter(&self.query, self.kind);
        }
        self.focus = explorer.rows().first().map(|&id| explorer.tree().hold(id));
        self.focus_row = 0;
        self.explorer = Some(explorer);
        self.current = None;
        self.selected = 0;
    }
}

/// Resolves `root` off the UI thread (including macOS Finder aliases without UI
/// or mounting, `STR-60`) and reconciles newly added folders before scanning.
/// Returns `Ok(None)` if the scan was cancelled, deduplicated, or reported a
/// broken alias error.
async fn resolve_scan_root(
    this: &WeakEntity<AppState>,
    key: u64,
    generation: u64,
    root: PathBuf,
    needs_resolve: bool,
    cx: &mut AsyncApp,
) -> gpui_kit::Result<Option<PathBuf>> {
    let mut alias_error: Option<String> = None;
    let scan_root = if needs_resolve {
        let resolved_open = cx
            .background_spawn(async move {
                match crate::persist::resolve_open_path(&root) {
                    crate::persist::ResolvedOpen::Path(resolved) => {
                        let is_file = resolved.is_file();
                        Ok((resolved, is_file))
                    }
                    crate::persist::ResolvedOpen::BrokenAlias { path, error } => Err((path, error)),
                }
            })
            .await;
        let (resolved, kind) = match resolved_open {
            Ok((resolved, true)) => (resolved, ResolvedKind::File),
            Ok((resolved, false)) => (resolved, ResolvedKind::Folder),
            Err((path, error)) => {
                alias_error = Some(error);
                (path, ResolvedKind::BrokenAlias)
            }
        };
        let proceed = this.update(cx, |this, cx| {
            this.reconcile_resolved_path(key, generation, resolved, kind, cx)
        })?;
        let Some(resolved) = proceed else {
            return Ok(None);
        };
        resolved
    } else {
        let resolved_open = cx
            .background_spawn(async move { crate::persist::resolve_open_path(&root) })
            .await;
        match resolved_open {
            crate::persist::ResolvedOpen::Path(resolved) => resolved,
            crate::persist::ResolvedOpen::BrokenAlias { path, error } => {
                alias_error = Some(error);
                path
            }
        }
    };
    if let Some(error) = alias_error {
        let err = ScanError::Root(std::io::Error::other(error));
        this.update(cx, |this, cx| {
            this.finish_scan(key, generation, Err(err), cx);
        })?;
        return Ok(None);
    }
    Ok(Some(scan_root))
}

/// The operating system's message alone: Rust's `io::Error` ends it with
/// " (os error N)", which the interface does not show.
pub(super) fn os_message(text: &str) -> &str {
    text.rsplit_once(" (os error ")
        .filter(|(_, code)| {
            code.strip_suffix(')')
                .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        })
        .map_or(text, |(message, _)| message)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;

    use explorer::{ScanOptions, scan};
    use gpui_kit::{AppContext as _, TestAppContext};

    use super::os_message;
    use crate::state::{AppState, Launch, StateEvent};

    #[gpui_kit::test]
    fn a_folder_is_read_not_indexed_while_it_is_listed(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let photos = dir.path().join("photos");
        std::fs::create_dir(&photos).unwrap();
        let state = cx.new(|cx| AppState::new(Launch::Folders(vec![photos]), cx));
        state.update(cx, |state, _| {
            let activity = state.folders[0].activity.as_mut().unwrap();
            activity.slow = true;
            activity.found = 12_000;
            let label = state.folder_activity();
            assert_eq!(label.as_deref(), Some("Reading photos · 12,000 entries"));
        });
    }

    #[gpui_kit::test]
    fn folders_keep_the_order_they_were_added_in_whichever_scan_lands_first(
        cx: &mut TestAppContext,
    ) {
        let (a, b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        std::fs::write(a.path().join("a.txt"), "a").unwrap();
        std::fs::write(b.path().join("b.txt"), "b").unwrap();
        let launch = Launch::Folders(vec![a.path().to_owned(), b.path().to_owned()]);
        let state = cx.new(|cx| AppState::new(launch, cx));
        let tops: std::rc::Rc<std::cell::RefCell<Vec<usize>>> = std::rc::Rc::default();
        let seen = std::rc::Rc::clone(&tops);
        let _events = cx.update(|cx| {
            cx.subscribe(&state, move |_, event: &StateEvent, _| {
                if let StateEvent::TopRow(row) = event {
                    seen.borrow_mut().push(*row);
                }
            })
        });
        state.update(cx, |state, cx| {
            // The scans the launch started never land; these do, the
            // second folder's first.
            for folder in &mut state.folders {
                folder.scan_task = None;
            }
            for (key, dir) in [(1, &b), (0, &a)] {
                let tree = scan(dir.path(), ScanOptions::default(), &AtomicBool::new(false));
                let generation = state.folder(key).unwrap().generation;
                state.finish_scan(key, generation, tree.map(Arc::new), cx);
            }
            let tree = state.explorer().unwrap().tree();
            let names: Vec<&str> = tree.folders().map(|top| tree.name(top)).collect();
            let name = |dir: &tempfile::TempDir| {
                dir.path()
                    .file_name()
                    .unwrap()
                    .to_string_lossy()
                    .into_owned()
            };
            assert_eq!(names, [name(&a), name(&b)]);
            // The launch settles at the top, on the first folder's row,
            // though the second landed first and took focus then.
            let first = tree.folders().next().unwrap();
            assert_eq!(state.focus(), Some(tree.hold(first)));
        });
        cx.run_until_parked();
        assert_eq!(tops.borrow().last(), Some(&0));
    }

    #[gpui_kit::test]
    fn only_top_level_directory_listings_drive_library_indexing(cx: &mut TestAppContext) {
        use crate::state::LibraryChange::{self, Listed, Removed, Unavailable};
        let tmp = tempfile::tempdir().unwrap();
        let base = explorer::canonical(tmp.path()).unwrap();
        let root = base.join("art");
        let child = root.join("paintings");
        let file = base.join("standalone.txt");
        std::fs::create_dir_all(&child).unwrap();
        std::fs::write(&file, "text").unwrap();
        let state = cx.new(|cx| AppState::new(Launch::Empty, cx));
        let events = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let seen = events.clone();
        let _subscription = cx.update(|cx| {
            cx.subscribe(&state, move |_, event: &LibraryChange, _| {
                seen.borrow_mut().push(event.clone());
            })
        });
        state.update(cx, |s, cx| {
            s.open_paths(vec![root.clone(), file], vec![], cx);
        });
        cx.run_until_parked();
        assert_eq!(*events.borrow(), [Listed(root.clone())]);
        state.update(cx, |s, cx| s.open_paths(vec![child], vec![], cx));
        cx.run_until_parked();
        assert_eq!(events.borrow().len(), 1);
        std::fs::rename(&root, base.join("offline")).unwrap();
        state.update(cx, AppState::refresh);
        cx.run_until_parked();
        assert_eq!(events.borrow().last(), Some(&Unavailable(root.clone())));
        std::fs::rename(base.join("offline"), &root).unwrap();
        state.update(cx, AppState::refresh);
        cx.run_until_parked();
        assert_eq!(events.borrow().last(), Some(&Listed(root.clone())));
        state.update(cx, |s, cx| {
            let top = s.folder_node(&root).unwrap();
            s.remove_folder(top, cx);
        });
        cx.run_until_parked();
        assert_eq!(events.borrow().last(), Some(&Removed(root)));
    }

    #[test]
    fn the_os_message_loses_only_the_error_code() {
        assert_eq!(
            os_message("No such file or directory (os error 2)"),
            "No such file or directory"
        );
        assert_eq!(
            os_message("Permission denied (os error 13)"),
            "Permission denied"
        );
        // Anything else is shown as it is.
        assert_eq!(
            os_message("the folder holds too many entries"),
            "the folder holds too many entries"
        );
        assert_eq!(os_message("odd (os error x)"), "odd (os error x)");
        assert_eq!(os_message("odd (os error )"), "odd (os error )");
    }
}

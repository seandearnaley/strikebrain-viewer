//! The folders asked for: adding them, removing one, and what the window
//! shows of them.
//!
//! The folders keep the order they were added in. Each is known by its
//! canonical path, which is also where its tree on screen says it is. A
//! file is never in the tree twice, and that is the whole rule: a folder
//! already open, or one an open folder's tree lists, is not added again;
//! its row opens and becomes the focus row instead, unless a launch asked
//! for it. A folder inside an open folder that its tree does not list (its
//! ignore rules hide it, or it could not be read) is a folder of its own. One inside a folder
//! whose first scan runs waits for that scan to decide. A folder whose scan
//! lists open folders takes them in when it lands (see `state/scan.rs`).
//!
//! A file asked for shows where a tree lists it. One that no tree lists,
//! and that no folder being read may list, is a top-level entry of its own,
//! its folder neither read nor watched. Files asked for together are
//! checked, so they show as the gallery.

mod places;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use explorer::{CacheMode, Explorer, HeldNode, NodeId, SavedFolder};
use gpui_kit::{
    AppContext as _, Context, PathPromptOptions, Result, SharedString, Task, TaskExt as _,
};

use super::history::Record;
use super::restore::Pending;
use super::{AppState, ScanStatus, StateEvent};
use crate::menus::APP_NAME;
use crate::persist::{Saved, SavedView, StateStore, plan_launch_resolved};
use places::Place;
pub(super) use places::Places;

/// Work underway for this generation. Sizes can be read before a
/// replacement is shown or after the first listing is on screen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ScanPhase {
    Listing,
    Sizes { on_screen: bool },
}

/// Progress for an active scan, sampled independently of the UI frame rate.
#[derive(Debug)]
pub(super) struct ScanActivity {
    pub(super) phase: ScanPhase,
    pub(super) slow: bool,
    pub(super) found: usize,
}

/// Whether a folder has yet to become the focus row. A launch's never does:
/// the launch settles where the focus goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Reveal {
    Never,
    Due,
    Done,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum NextChange {
    Rescans,
    WaitsForSizes,
}

/// One folder asked for, or a file opened on its own: where it is, its
/// latest scan, its watcher, and the saved view waiting for it.
pub(super) struct Folder {
    /// Tells this folder's tasks it apart as others come and go.
    pub(super) key: u64,
    /// Where the folder is: canonical, or absolute when it cannot be
    /// resolved. Its tree on screen is at this path.
    pub(super) path: PathBuf,
    /// Whether its tree is on screen: its first scan landed, read or not.
    pub(super) shown: bool,
    /// Why it could not be read at its last scan: the operating system's
    /// message. It shows as one unreadable row.
    pub(super) error: Option<SharedString>,
    pub(super) size_error: Option<SharedString>,
    /// Its part of a saved view, waiting for a scan that can read it: from
    /// the saved state, or kept from when it could last be read.
    pub(super) waiting: Option<SavedFolder>,
    /// The latest scan's number; a result from an older one is dropped.
    pub(super) generation: u64,
    pub(super) scan_mutation_rev: Option<u64>,
    pub(super) activity: Option<ScanActivity>,
    /// The on-demand directory reader during a slow initial scan.
    pub(super) browse: Option<super::browse::Browse>,
    /// Stops the latest scan's worker threads.
    pub(super) cancel: Arc<AtomicBool>,
    /// The latest scan, kept until replaced: it reads sizes after the tree
    /// is on screen.
    pub(super) scan_task: Option<Task<Result<()>>>,
    /// Marks the latest scan slow.
    pub(super) slow_task: Option<Task<Result<()>>>,
    /// Follows the folder: its watcher and the task batching its events.
    pub(super) watch_task: Option<Task<Result<()>>>,
    /// Why the folder is not followed, when its watcher failed to start.
    pub(super) watch_error: Option<SharedString>,
    /// Something changed on disk while a scan was running: rescan once it
    /// lands.
    pub(super) rescan_pending: bool,
    pub(super) next_change: NextChange,
    /// Folders asked for inside this one while its first scan ran, with
    /// their saved views: shown in its tree when it lands if it lists
    /// them, else added as folders of their own.
    pub(super) asked_inside: Vec<AskedInside>,
    /// A file opened on its own: its tree is the file alone, it is not
    /// followed on disk (Refresh reads it again), and it is never saved.
    pub(super) file: bool,
    /// Metadata for a newly added path whose canonical path and file/folder
    /// kind are being resolved inside its first background scan.
    pub(super) pending_resolve: Option<PendingResolve>,
    /// Asked for while the app runs, and its row not shown yet: it becomes
    /// the focus row, on screen, as soon as the tree has it.
    pub(super) reveal: Reveal,
    pub(super) place: Place,
}

pub(super) struct AskedInside {
    pub(super) path: PathBuf,
    pub(super) saved: Option<SavedFolder>,
    pub(super) place: Place,
    pub(super) reveal: Reveal,
}

/// Resolution metadata carried by a folder until its first background scan
/// returns its canonical path and file/folder classification.
pub(super) struct PendingResolve {
    pub(super) raw_path: PathBuf,
    pub(super) announce: bool,
    /// The call that asked for it, and its place there.
    pub(super) batch: (u64, usize),
}

/// Collects files and reveals resolved from a single `open_paths` call so
/// multi-path opens preserve exact input order even when background tasks finish
/// out of order.
pub(super) struct PendingFileBatch {
    remaining: usize,
    slots: Vec<Option<AskedFile>>,
    /// Rows to reveal, by path: the tree can be replaced, and its ids with
    /// it, before the last of the call resolves.
    reveals: Vec<Option<PathBuf>>,
}

/// The files one call asked for, in the order asked. They show together,
/// once a tree lists each one that is not forgotten.
#[derive(Debug)]
pub(super) struct AskedFiles {
    files: Vec<AskedFile>,
    /// Asked for with others: checked, so they show as the gallery.
    check: bool,
}

#[derive(Clone, Debug)]
pub(super) struct AskedFile {
    path: PathBuf,
    place: Place,
}

struct StandingIndex {
    any_pending_resolve: bool,
    /// Each row's path, and whether it is being read.
    rows: HashMap<PathBuf, bool>,
    unshown_dirs: Vec<PathBuf>,
}

/// Where a file asked for stands.
#[derive(Clone, Copy, Debug)]
enum Standing {
    /// A tree on screen lists it.
    Listed,
    /// A folder being read may list it, or its own row is being read again.
    Waits,
    /// No tree lists it or may: it is to be a row of its own.
    Unlisted,
    /// Gone from disk, or a row of its own already that could not be read,
    /// which is not read again.
    Forgotten,
}

impl std::fmt::Debug for Folder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Folder")
            .field("path", &self.path)
            .field("shown", &self.shown)
            .field("activity", &self.activity)
            .field("error", &self.error)
            .finish_non_exhaustive()
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

impl Folder {
    fn new(key: u64, path: PathBuf, waiting: Option<SavedFolder>, place: Place) -> Self {
        Self {
            key,
            path,
            shown: false,
            error: None,
            size_error: None,
            waiting,
            generation: 0,
            scan_mutation_rev: None,
            activity: None,
            browse: None,
            cancel: Arc::new(AtomicBool::new(false)),
            scan_task: None,
            slow_task: None,
            watch_task: None,
            watch_error: None,
            rescan_pending: false,
            next_change: NextChange::Rescans,
            asked_inside: Vec::new(),
            place,
            file: false,
            pending_resolve: None,
            reveal: Reveal::Never,
        }
    }

    /// A replacement tree has not landed yet. Changes on disk during the
    /// later size measurement can start a new scan immediately.
    pub(super) fn awaits_tree(&self) -> bool {
        self.activity
            .as_ref()
            .is_some_and(|a| a.phase != (ScanPhase::Sizes { on_screen: true }))
    }

    /// Where its latest scan stands.
    pub(super) fn status(&self) -> ScanStatus {
        self.activity
            .as_ref()
            .map_or(ScanStatus::Idle, |activity| ScanStatus::Scanning {
                slow: activity.slow,
            })
    }

    /// Whether `path` is inside this folder, or is it.
    pub(super) fn holds(&self, path: &Path) -> bool {
        path.starts_with(&self.path)
    }
}

/// Off-UI-thread launch planning and multi-path resolution state.
#[derive(Default)]
pub(super) struct PendingOpens {
    launch_task: Option<Task<()>>,
    pub(super) launch_waiting: Vec<SavedFolder>,
    /// The saved view of a launch whose paths still resolve: what a save
    /// writes meanwhile.
    pub(super) launch_view: Option<SavedView>,
    pub(super) pending_waiting: Vec<SavedFolder>,
    next_batch: u64,
    batches: HashMap<u64, PendingFileBatch>,
    pub(super) cache_mode: Option<CacheMode>,
    /// The filter, the sort and the rest that applied before the launch was
    /// planned: one that differs since is the person's choice.
    chosen_before: SavedView,
}

impl PendingOpens {
    pub(super) fn is_busy(&self) -> bool {
        self.launch_task.is_some()
    }

    fn take_waiting(&mut self, path: &Path) -> Option<SavedFolder> {
        [&mut self.pending_waiting, &mut self.launch_waiting]
            .into_iter()
            .find_map(|waiting| {
                let at = waiting.iter().position(|view| view.path == path)?;
                Some(waiting.remove(at))
            })
    }

    pub(super) fn waiting_folders(&self) -> impl Iterator<Item = &SavedFolder> {
        self.launch_waiting
            .iter()
            .chain(self.pending_waiting.iter())
    }
}

/// A local document link awaiting the tree that contains its target.
#[derive(Debug)]
pub(super) struct PendingLink {
    path: PathBuf,
    file: bool,
    fragment: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ResolvedKind {
    Folder,
    File,
    BrokenAlias,
}

impl AppState {
    pub(crate) fn for_quick_file(tree: &explorer::Tree, cx: &mut Context<Self>) -> Self {
        let path = tree.root_path().to_path_buf();
        let mut state =
            Self::with_options(super::Launch::Empty, super::StateOptions::default(), cx);
        let place = state.places.add_last();
        let key = state.next_key;
        state.next_key += 1;
        let mut folder = Folder::new(key, path, None, place);
        folder.file = true;
        folder.shown = true;
        state.folders.push(folder);
        let mut explorer = Explorer::empty();
        let _added = explorer
            .add_folder(tree, 0, None)
            .expect("a single-file tree fits in an empty explorer");
        let top = explorer
            .tree()
            .folders()
            .next()
            .map(|id| explorer.tree().hold(id));
        state.explorer = Some(explorer);
        state.focus = top;
        state.current = top;
        state.view = super::StageView::File;
        state
    }

    /// Shows the system folder picker and adds the folders chosen.
    pub fn prompt_for_folders(cx: &mut Context<Self>) {
        let chosen = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: true,
            prompt: None,
        });
        cx.spawn(async move |this, cx| {
            // A cancelled picker or a dropped channel adds nothing; a
            // picker that failed to open is logged.
            let Ok(paths) = chosen.await else {
                return Ok(());
            };
            let Some(folders) = paths? else {
                return Ok(());
            };
            this.update(cx, |this, cx| this.open_paths(folders, Vec::new(), cx))
        })
        .detach_and_log_err(cx);
    }

    /// Whether a launch still resolves its paths.
    pub(super) fn has_pending_opens(&self) -> bool {
        self.pending_opens.is_busy()
    }

    /// Resolves launch CLI paths and saved folders off the UI thread so slow
    /// or sleeping volumes never block window creation.
    pub(crate) fn start_deferred_launch(
        &mut self,
        paths: Vec<PathBuf>,
        saved: Option<Saved>,
        store: Option<StateStore>,
        cx: &mut Context<Self>,
    ) {
        let had_cli = !paths.is_empty();
        let pre_applied = if !had_cli
            && let Some(saved_ref) = saved.as_ref()
            && !saved_ref.view.folders.is_empty()
        {
            self.pending_opens.launch_waiting = self.take_view(saved_ref.view.clone());
            cx.emit(StateEvent::FilterSynced);
            true
        } else {
            false
        };
        if !had_cli && !pre_applied {
            return;
        }
        self.welcome_tips = crate::WelcomeTips::Hidden;
        if had_cli && let Some(saved) = saved.as_ref() {
            // Until the plan is made nothing of the saved view shows, and
            // a save would write an empty one over it.
            self.pending_opens
                .launch_waiting
                .clone_from(&saved.view.folders);
            self.pending_opens.launch_view = Some(saved.view.clone());
        }
        self.pending_opens.chosen_before = self.chosen();
        let plan_task = cx.background_spawn(async move {
            let (plan, resolved) = plan_launch_resolved(paths, saved);
            if had_cli && let Some(store) = store {
                let opened: Vec<PathBuf> = resolved
                    .iter()
                    .filter(|(_, is_file)| !is_file)
                    .map(|(path, _)| path.clone())
                    .collect();
                if !opened.is_empty() {
                    store.scope_baseline_folders(&opened);
                }
            }
            (plan, resolved)
        });
        self.pending_opens.launch_task = Some(cx.spawn(async move |this, cx| {
            let (plan, resolved) = plan_task.await;
            let _alive = this.update(cx, |this, cx| {
                this.finish_launch_plan(plan.view, resolved, pre_applied, cx);
            });
        }));
    }

    /// Opens what a launch planned: `resolved`, with the saved `view` when
    /// one of them was saved. `pre_applied` says the saved view's filter and
    /// rules apply already.
    fn finish_launch_plan(
        &mut self,
        view: Option<SavedView>,
        resolved: Vec<(PathBuf, bool)>,
        pre_applied: bool,
        cx: &mut Context<Self>,
    ) {
        self.pending_opens.launch_task = None;
        self.pending_opens.launch_waiting.clear();
        self.pending_opens.launch_view = None;
        let before = std::mem::take(&mut self.pending_opens.chosen_before);
        let waiting = match view {
            Some(view) if pre_applied => view.folders,
            Some(view) => self.take_view_keeping_choices(&before, &view, cx),
            None => {
                if pre_applied {
                    let none_saved = SavedView {
                        folder_layout: before.folder_layout,
                        tile_size: before.tile_size,
                        tile_crop: before.tile_crop,
                        ..SavedView::default()
                    };
                    self.take_view_keeping_choices(&before, &none_saved, cx);
                    // Something opened meanwhile waited for the saved view
                    // that is gone.
                    self.restore = None;
                    self.landed(cx);
                    self.settle_asked_files(cx);
                }
                Vec::new()
            }
        };
        if resolved.is_empty() {
            cx.notify();
        } else {
            self.restore.get_or_insert_with(Pending::default);
            self.open_resolved(resolved, waiting, cx);
        }
    }

    /// Opens launch folders without announcing `FolderAdded` (preserving hidden explorer state).
    pub(super) fn open_launch_paths(
        &mut self,
        paths: Vec<PathBuf>,
        waiting: Vec<SavedFolder>,
        cx: &mut Context<Self>,
    ) {
        let asked = self.places_for(paths, None);
        self.open_asked(asked, waiting, false, Reveal::Never, cx);
    }

    /// Opens each of `paths`: from the picker, the command line, "Open
    /// With" or the Dock. A folder is added as a top-level folder, after
    /// those open, and scanned. One already open, or one an open folder's
    /// tree lists, is not added: its row opens and becomes the focus row.
    /// One inside a folder whose first scan runs waits for that scan. Each
    /// folder asked for emits `StateEvent::FolderAdded`, and the window
    /// shows the explorer; a launch's folders emit before the window
    /// listens. A file shows where a tree lists it, or as a top-level row
    /// of its own, emitting nothing, on the stage with its row the focus
    /// row. Several files in one call are checked as well, so they show as
    /// the gallery, with the files checked before. `waiting` holds saved
    /// views, each applied when its folder's first scan lands.
    pub fn open_paths(
        &mut self,
        paths: Vec<PathBuf>,
        waiting: Vec<SavedFolder>,
        cx: &mut Context<Self>,
    ) {
        let asked = self.places_for(paths, None);
        self.open_asked(asked, waiting, true, Reveal::Due, cx);
    }

    /// Opens `paths`, inserting any newly added top-level folders before
    /// top-level slot `insert_at` when dropped onto the explorer tree (`STR-53`).
    pub fn open_paths_at(
        &mut self,
        paths: Vec<PathBuf>,
        insert_at: Option<usize>,
        cx: &mut Context<Self>,
    ) {
        let asked = self.places_for(paths, insert_at);
        self.open_asked(asked, Vec::new(), true, Reveal::Due, cx);
    }

    fn places_for(&mut self, paths: Vec<PathBuf>, slot: Option<usize>) -> Vec<(PathBuf, Place)> {
        let next = slot.and_then(|slot| {
            let tree = self.explorer.as_ref()?.tree();
            self.place_of_row(&tree.abs_path(tree.folders().nth(slot)?))
        });
        let place = |path| match next {
            Some(next) => (path, self.places.add_before(next)),
            None => (path, self.places.add_last()),
        };
        paths.into_iter().map(place).collect()
    }

    fn place_of_row(&self, path: &Path) -> Option<Place> {
        let mut rows = self.folders.iter().filter(|f| f.pending_resolve.is_none());
        rows.find(|row| row.path == path).map(|row| row.place)
    }

    fn add_row(&mut self, folder: Folder) {
        let position = |folder: &Folder| self.places.position(folder.place);
        let at = position(&folder);
        let index = self.folders.partition_point(|row| position(row) < at);
        self.folders.insert(index, folder);
    }

    /// Queues `asked` for off-UI-thread canonicalization and file/folder classification
    /// inside each folder's background scan, emitting `StateEvent::FolderAdded` only
    /// with `announce`. Performs zero synchronous filesystem `stat`/`canonicalize`
    /// calls on the UI thread.
    fn open_asked(
        &mut self,
        asked: Vec<(PathBuf, Place)>,
        waiting: Vec<SavedFolder>,
        announce: bool,
        reveal: Reveal,
        cx: &mut Context<Self>,
    ) {
        if asked.is_empty() {
            return;
        }
        self.welcome_tips = crate::WelcomeTips::Hidden;
        let mode = self
            .pending_opens
            .cache_mode
            .take()
            .unwrap_or(CacheMode::Validate);
        self.pending_opens.pending_waiting.extend(waiting);
        let batch_id = self.pending_opens.next_batch;
        self.pending_opens.next_batch += 1;
        let total = asked.len();
        let mut remaining = total;
        let slots = vec![None; total];
        let reveals = vec![None; total];
        self.pending_opens.batches.insert(
            batch_id,
            PendingFileBatch {
                remaining,
                slots,
                reveals,
            },
        );

        for (index, (raw_path, place)) in asked.into_iter().enumerate() {
            // Fast path with zero fs I/O: exact match against an already-open folder.
            // Unreadable rows (`error.is_some()`) bypass this fast path so a file that
            // was missing on its first open is re-checked and re-read when asked again.
            if let Some(existing) = self.folders.iter().find(|folder| {
                !folder.file
                    && folder.error.is_none()
                    && (folder.path == raw_path
                        || folder
                            .pending_resolve
                            .as_ref()
                            .is_some_and(|p| p.raw_path == raw_path))
            }) {
                let existing_path = existing.path.clone();
                if announce {
                    cx.emit(StateEvent::FolderAdded);
                }
                if reveal != Reveal::Never {
                    self.reveal_open_folder(&existing_path, cx);
                }
                remaining -= 1;
                if let Some(batch) = self.pending_opens.batches.get_mut(&batch_id) {
                    batch.remaining = remaining;
                }
                continue;
            }
            let key = self.next_key;
            self.next_key += 1;
            let saved = self.pending_opens.take_waiting(&raw_path);
            let mut folder = Folder::new(key, raw_path.clone(), saved, place);
            folder.reveal = reveal;
            folder.pending_resolve = Some(PendingResolve {
                raw_path,
                announce,
                batch: (batch_id, index),
            });
            self.add_row(folder);
            self.start_scan(key, mode, cx);
        }
        if remaining == 0 {
            self.pending_opens.batches.remove(&batch_id);
        }
        cx.notify();
    }

    /// One path of a call resolved: to a file to show, to a row to reveal,
    /// or to a folder of its own. After the last, the call's rows are
    /// revealed and its files wait to show together.
    pub(super) fn record_batch_resolution(
        &mut self,
        (batch_id, slot): (u64, usize),
        file: Option<AskedFile>,
        reveal: Option<PathBuf>,
        cx: &mut Context<Self>,
    ) {
        let done = if let Some(entry) = self.pending_opens.batches.get_mut(&batch_id) {
            if file.is_some()
                && let Some(cell) = entry.slots.get_mut(slot)
            {
                *cell = file;
            }
            if reveal.is_some()
                && let Some(cell) = entry.reveals.get_mut(slot)
            {
                *cell = reveal;
            }
            entry.remaining = entry.remaining.saturating_sub(1);
            entry.remaining == 0
        } else {
            false
        };
        if done && let Some(finished) = self.pending_opens.batches.remove(&batch_id) {
            for path in finished.reveals.into_iter().flatten() {
                if let Some(id) = self.listed(&path).or_else(|| self.folder_node(&path)) {
                    self.reveal(id, cx);
                }
            }
            self.ask_for(finished.slots.into_iter().flatten().collect());
        }
    }

    fn ask_for(&mut self, files: Vec<AskedFile>) {
        if !files.is_empty() {
            let check = files.len() > 1;
            self.asked_files.push(AskedFiles { files, check });
        }
    }

    /// Takes out the placeholder at `pos`, whose path turned out to need no
    /// row there. Gives back what was asked for inside it meanwhile, for
    /// [`AppState::finish_removed_resolve`].
    fn remove_placeholder(&mut self, pos: usize) -> Vec<AskedInside> {
        let mut removed = self.folders.remove(pos);
        self.scans = self.scans.saturating_sub(1);
        std::mem::take(&mut removed.asked_inside)
    }

    fn finish_removed_resolve(&mut self, asked_inside: Vec<AskedInside>, cx: &mut Context<Self>) {
        self.settle_asked_inside(asked_inside, cx);
        if self.restore.is_some() && self.pending_opens.batches.is_empty() {
            self.landed(cx);
        }
        self.settle_asked_files(cx);
        cx.notify();
    }

    /// Reconciles a newly added path right after its canonical path and file/folder
    /// kind resolve off the UI thread, BEFORE `explorer::scan_with_cache` runs.
    /// Returns `Some(resolved)` when this folder should proceed to scan on disk,
    /// or `None` when it was deduplicated or redirected to an existing folder.
    pub(super) fn reconcile_resolved_path(
        &mut self,
        key: u64,
        generation: u64,
        resolved: PathBuf,
        kind: ResolvedKind,
        cx: &mut Context<Self>,
    ) -> Option<PathBuf> {
        let pos = self.folders.iter().position(|f| f.key == key)?;
        if self.folders[pos].generation != generation {
            return None;
        }
        let Some(pending) = self.folders[pos].pending_resolve.take() else {
            return Some(self.folders[pos].path.clone());
        };
        if kind == ResolvedKind::File {
            return self.reconcile_resolved_file(pos, &pending, resolved, cx);
        }
        if kind == ResolvedKind::BrokenAlias {
            self.record_batch_resolution(pending.batch, None, None, cx);
            let already_open = self
                .folders
                .iter()
                .any(|f| f.key != key && f.path == resolved);
            if already_open {
                let asked = self.remove_placeholder(pos);
                self.finish_removed_resolve(asked, cx);
                return None;
            }
            let folder = &mut self.folders[pos];
            folder.file = true;
            folder.path.clone_from(&resolved);
            return Some(resolved);
        }

        if pending.announce {
            cx.emit(StateEvent::FolderAdded);
        }
        if self.folders[pos].waiting.is_none() {
            self.folders[pos].waiting = self.pending_opens.take_waiting(&resolved);
        }
        let already_open = self
            .folders
            .iter()
            .any(|f| f.key != key && f.path == resolved);
        if self
            .listed(&resolved)
            .or_else(|| self.folder_node(&resolved))
            .is_some()
        {
            let row = (self.folders[pos].reveal != Reveal::Never).then_some(resolved);
            let asked = self.remove_placeholder(pos);
            self.record_batch_resolution(pending.batch, None, row, cx);
            self.finish_removed_resolve(asked, cx);
            return None;
        }
        self.record_batch_resolution(pending.batch, None, None, cx);
        if already_open {
            if self.folders[pos].reveal != Reveal::Never {
                self.reveal_open_folder(&resolved, cx);
            }
            let asked = self.remove_placeholder(pos);
            self.finish_removed_resolve(asked, cx);
            return None;
        }
        if let Some(outer_pos) = self.folders.iter().position(|f| {
            f.key != key
                && !f.shown
                && (f.holds(&resolved)
                    || (f.pending_resolve.is_some() && f.holds(&pending.raw_path)))
        }) {
            let inside = AskedInside {
                path: resolved,
                saved: self.folders[pos].waiting.take(),
                place: self.folders[pos].place,
                reveal: self.folders[pos].reveal,
            };
            self.folders[outer_pos].asked_inside.push(inside);
            let asked = self.remove_placeholder(pos);
            self.finish_removed_resolve(asked, cx);
            return None;
        }

        self.folders[pos].path.clone_from(&resolved);
        self.follow(key, cx);
        // A folder slow to resolve is browsed from here on: until now its
        // path could name a link, or a folder open already.
        if self.folders[pos]
            .activity
            .as_ref()
            .is_some_and(|activity| activity.slow)
        {
            self.start_browsing(key, generation, cx);
        }
        Some(resolved)
    }

    /// [`AppState::reconcile_resolved_path`] for the placeholder at `pos`,
    /// which turned out to be a file.
    fn reconcile_resolved_file(
        &mut self,
        pos: usize,
        pending: &PendingResolve,
        resolved: PathBuf,
        cx: &mut Context<Self>,
    ) -> Option<PathBuf> {
        let key = self.folders[pos].key;
        let file = AskedFile {
            path: resolved.clone(),
            place: self.folders[pos].place,
        };
        self.record_batch_resolution(pending.batch, Some(file), None, cx);
        if let Some(existing_key) = self
            .folders
            .iter()
            .find(|f| f.key != key && f.shown && f.path == resolved)
            .map(|f| f.key)
        {
            let asked = self.remove_placeholder(pos);
            if let Some(existing) = self.folder_mut(existing_key) {
                existing.file = true;
            }
            self.refresh_folder(existing_key, cx);
            self.finish_removed_resolve(asked, cx);
            return None;
        }
        let waits = self.listed(&resolved).is_some()
            || self.folders.iter().any(|f| {
                f.key != key
                    && !f.shown
                    && (f.holds(&resolved)
                        || (f.pending_resolve.is_some()
                            && (f.key < key || f.holds(&pending.raw_path))))
            });
        if waits {
            let asked = self.remove_placeholder(pos);
            self.finish_removed_resolve(asked, cx);
            return None;
        }
        let folder = &mut self.folders[pos];
        folder.file = true;
        folder.path.clone_from(&resolved);
        Some(resolved)
    }

    fn open_resolved(
        &mut self,
        resolved: Vec<(PathBuf, bool)>,
        mut waiting: Vec<SavedFolder>,
        cx: &mut Context<Self>,
    ) {
        if !resolved.is_empty() {
            self.welcome_tips = crate::WelcomeTips::Hidden;
        }
        let mode = self
            .pending_opens
            .cache_mode
            .take()
            .unwrap_or(CacheMode::Validate);
        let mut files = Vec::new();
        for (path, is_file) in resolved {
            let place = self.places.add_last();
            // A file shows on the stage; a folder, as its row.
            if is_file {
                self.open_file(path.clone(), place, cx);
                files.push(AskedFile { path, place });
                continue;
            }
            let saved = waiting
                .iter()
                .position(|view| view.path == path)
                .map(|at| waiting.swap_remove(at));
            let open = self.folders.iter().any(|folder| folder.path == path);
            if open || self.listed(&path).is_some() {
                continue;
            }
            if let Some(outer) = self
                .folders
                .iter_mut()
                .find(|folder| !folder.shown && folder.holds(&path))
            {
                outer.asked_inside.push(AskedInside {
                    path,
                    saved,
                    place,
                    reveal: Reveal::Never,
                });
                continue;
            }
            let key = self.next_key;
            self.next_key += 1;
            self.add_row(Folder::new(key, path, saved, place));
            self.follow(key, cx);
            self.start_scan(key, mode, cx);
        }
        self.ask_for(files);
        if !self.folders.iter().any(Folder::awaits_tree) {
            self.landed(cx);
        }
        self.settle_asked_files(cx);
        cx.notify();
    }

    /// Follows a local link using the same file and folder scans as Open.
    /// Only the latest pending destination can take the stage.
    pub(crate) fn follow_document(
        &mut self,
        path: PathBuf,
        file: bool,
        fragment: Option<String>,
        cx: &mut Context<Self>,
    ) {
        self.forget_pending_jump();
        self.pending_link = Some(PendingLink {
            path: path.clone(),
            file,
            fragment,
        });
        if self.land_link(cx) {
            return;
        }
        if file {
            let place = self.places.add_last();
            self.open_file(path, place, cx);
        } else {
            self.open_paths(vec![path], Vec::new(), cx);
        }
    }

    fn land_link(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(link) = &self.pending_link else {
            return false;
        };
        let Some(node) = self.node_on_disk(&link.path) else {
            return false;
        };
        let fragment = self.pending_link.take().and_then(|link| link.fragment);
        self.clear_follow();
        self.use_browsed_row(node);
        self.reveal(node, cx);
        self.open_entry(node, cx);
        self.fragment = fragment;
        self.record(Record::Add);
        cx.notify();
        true
    }

    pub(super) fn settle_link(&mut self, cx: &mut Context<Self>) {
        if !self.land_link(cx)
            && let Some(link) = &self.pending_link
            && link.file
        {
            let (path, place) = (link.path.clone(), self.places.add_last());
            self.open_file(path, place, cx);
        }
    }

    pub(crate) fn fragment(&self) -> Option<&str> {
        self.fragment.as_deref()
    }

    /// A file asked for that no tree lists, and that no folder being read
    /// may list: a top-level row of its own. One that is a row of its own
    /// already is read again, since it is not followed on disk: it may have
    /// changed, or come back. A folder that lists it is followed, and is
    /// not read again.
    fn open_file(&mut self, path: PathBuf, place: Place, cx: &mut Context<Self>) {
        if let Some(key) = self
            .folders
            .iter()
            .find(|folder| folder.shown && folder.path == path)
            .map(|folder| folder.key)
        {
            return self.refresh_folder(key, cx);
        }
        let waits = self.listed(&path).is_some()
            || self
                .folders
                .iter()
                .any(|folder| !folder.shown && folder.holds(&path));
        if waits {
            return;
        }
        let key = self.next_key;
        self.next_key += 1;
        let mut entry = Folder::new(key, path, None, place);
        entry.file = true;
        self.add_row(entry);
        self.follow(key, cx);
        self.start_scan(key, CacheMode::Validate, cx);
    }

    /// Shows the files each call asked for once a tree lists every one of
    /// them that is not forgotten, in the order asked, each row the focus
    /// row in turn, so the last asked for ends it: in the file view, or
    /// checked into the gallery when they were several. A file whose folder
    /// is still to land waits, as does one whose own row is being read
    /// again, and with it the rest of its call; every file waits while a
    /// launch settles, so the saved view does not replace it. One that no
    /// tree lists once its folder landed becomes a row of its own if it is
    /// a file on disk, and is forgotten otherwise. The files shown are one
    /// step in the history, what the stage shows once they all are: it
    /// never shows them one by one.
    pub(super) fn settle_asked_files(&mut self, cx: &mut Context<Self>) {
        if self.asked_files.is_empty() || self.restore.is_some() {
            return;
        }
        let mut shown = false;
        let waiting = std::mem::take(&mut self.asked_files);
        let mut rows = self.standing_index();
        for asked in &waiting {
            let mut ready = true;
            let mut files = Vec::with_capacity(asked.files.len());
            for file in &asked.files {
                let path = &file.path;
                match self.standing(path, &rows) {
                    Standing::Listed => {}
                    Standing::Waits => ready = false,
                    Standing::Unlisted => {
                        let files = waiting.iter().flat_map(|asked| &asked.files);
                        let same = files.filter(|other| other.path == *path);
                        let first = self.places.first_of(same.map(|other| other.place));
                        self.open_file(path.clone(), first.unwrap_or(file.place), cx);
                        rows = self.standing_index();
                        ready = false;
                    }
                    Standing::Forgotten => continue,
                }
                files.push(file.clone());
            }
            if !ready {
                let check = asked.check;
                self.asked_files.push(AskedFiles { files, check });
                continue;
            }
            for AskedFile { path, .. } in &files {
                let Some(node) = self.listed(path) else {
                    continue;
                };
                self.clear_follow();
                if asked.check {
                    self.check_and_show(node, cx);
                } else {
                    self.show_file(node, cx);
                }
                self.reveal(node, cx);
                shown = true;
            }
        }
        if shown {
            self.record(Record::Add);
        }
    }

    fn standing_index(&self) -> StandingIndex {
        let mut rows = HashMap::with_capacity(self.folders.len());
        for folder in &self.folders {
            *rows.entry(folder.path.clone()).or_default() |= !folder.shown || folder.awaits_tree();
        }
        let unshown = self.folders.iter().filter(|f| !f.shown && !f.file);
        StandingIndex {
            any_pending_resolve: self.folders.iter().any(|f| f.pending_resolve.is_some()),
            rows,
            unshown_dirs: unshown.map(|f| f.path.clone()).collect(),
        }
    }

    /// Where the file asked for at `path` stands.
    fn standing(&self, path: &Path, index: &StandingIndex) -> Standing {
        if self.listed(path).is_some() {
            return Standing::Listed;
        }
        let row = index.rows.get(path);
        if index.any_pending_resolve
            || row == Some(&true)
            || index.unshown_dirs.iter().any(|dir| path.starts_with(dir))
        {
            Standing::Waits
        } else if row.is_none() {
            Standing::Unlisted
        } else {
            Standing::Forgotten
        }
    }

    /// Whether the files of a call show at the next settle: a tree lists
    /// each one that is not forgotten, and one at least.
    pub(super) fn asked_files_show_next(&self) -> bool {
        if self.asked_files.is_empty() {
            return false;
        }
        let rows = self.standing_index();
        let shows = |asked: &AskedFiles| {
            let mut listed = false;
            for file in &asked.files {
                match self.standing(&file.path, &rows) {
                    Standing::Listed => listed = true,
                    Standing::Forgotten => {}
                    Standing::Waits | Standing::Unlisted => return false,
                }
            }
            listed
        };
        self.asked_files.iter().any(shows)
    }

    /// The node at `path` in the tree on screen, if a folder there lists
    /// it: that folder itself, or a node its scan found. A folder that
    /// could not be read lists nothing.
    pub(super) fn listed(&self, path: &Path) -> Option<HeldNode> {
        let tree = self.explorer.as_ref()?.tree();
        let id = tree.find_abs(path)?;
        let folder = tree.abs_path(tree.folder_of(id)?);
        let mut unreadable = self.folders.iter().filter(|f| f.error.is_some());
        (!unreadable.any(|f| f.path == folder)).then(|| tree.hold(id))
    }

    fn reveal_open_folder(&mut self, path: &Path, cx: &mut Context<Self>) {
        let row = self.listed(path).or_else(|| self.folder_node(path));
        if let Some(row) = row {
            self.reveal(row, cx);
        } else if let Some(folder) = self.folders.iter_mut().find(|f| !f.file && f.path == *path) {
            folder.reveal = Reveal::Due;
        }
    }

    /// Opens the folders above `node` and makes it the focus row. If an active
    /// filter hides `node`, clears the filter first so the requested folder or
    /// file is always shown (`STR-57`).
    pub(super) fn reveal(&mut self, node: HeldNode, cx: &mut Context<Self>) {
        let Some(tree) = self.explorer.as_ref().map(|e| Arc::clone(e.tree())) else {
            return;
        };
        let Some(id) = tree.node(node) else {
            return;
        };
        let row = if let Some(row) = self.explorer.as_mut().and_then(|e| e.reveal(id)) {
            Some(row)
        } else if self.filter_asked()
            || self
                .explorer
                .as_ref()
                .is_some_and(Explorer::is_filter_active)
        {
            self.clear_filter_now(cx);
            self.explorer.as_mut().and_then(|e| e.reveal(id))
        } else {
            None
        };
        if let Some(row) = row {
            self.set_focus(node, row);
            self.rows_replaced(cx);
        }
    }

    /// Reorders top-level folder `top` before slot `to_slot` (`0..=folders.len()`),
    /// preserving checks, open folders, selection, and saving the new order (`STR-53`).
    pub fn move_folder(&mut self, top: HeldNode, to_slot: usize, cx: &mut Context<Self>) -> bool {
        if !self.is_folder_row(top) {
            return false;
        }
        let (current, before) = (self.current, self.before());
        let Some(explorer) = self.explorer.as_mut() else {
            return false;
        };
        let tree = Arc::clone(explorer.tree());
        let Some((map, next_current)) = tree
            .node(top)
            .and_then(|top| explorer.move_folder(top, to_slot, current))
        else {
            return false;
        };
        let tree = explorer.tree();
        let tops: Vec<PathBuf> = tree.folders().map(|top| tree.abs_path(top)).collect();
        let rows: Vec<Place> = tops
            .iter()
            .filter_map(|top| self.place_of_row(top))
            .collect();
        self.places.reorder(&rows);
        let places = &self.places;
        self.folders
            .sort_by_cached_key(|folder| places.position(folder.place));
        self.carry(&map, next_current);
        self.selection_changed();
        self.landed_keeping(before, &map, cx);
        true
    }

    /// After the folder at `path` landed: each folder asked for inside it
    /// meanwhile shows in its tree if the tree lists it, or is added as a
    /// folder of its own.
    pub(super) fn settle_asked_inside(&mut self, asked: Vec<AskedInside>, cx: &mut Context<Self>) {
        for inside in asked {
            // Announced when it was asked for, unless the launch asked.
            let saved = inside.saved.into_iter().collect();
            let asked = vec![(inside.path, inside.place)];
            self.open_asked(asked, saved, false, inside.reveal, cx);
        }
    }

    /// Removes the top-level folder `top` with its checks, or the file
    /// opened on its own there, and stops its scan and its watcher: its
    /// row's remove button, and ⌘⌫. Removing the last shows the empty
    /// state. Does nothing for a row that is not a top-level row.
    pub fn remove_folder(&mut self, top: HeldNode, cx: &mut Context<Self>) {
        if !self.is_folder_row(top) {
            return;
        }
        let (row, current, before) = (self.focus_index(), self.current, self.before());
        let Some(explorer) = self.explorer.as_mut() else {
            return;
        };
        let tree = Arc::clone(explorer.tree());
        let Some(top) = tree.node(top) else {
            return;
        };
        let path = tree.abs_path(top);
        let (map, current) = explorer.remove_folder(top, current);
        // Focus on the removed folder moves to the row now in its place.
        let rows = explorer.rows();
        let in_place = row
            .map(|row| row.min(rows.len().saturating_sub(1)))
            .and_then(|at| Some((explorer.tree().hold(*rows.get(at)?), at)));
        let none_left = explorer.tree().folders().len() == 0;
        if self
            .folders
            .iter()
            .any(|folder| folder.path == path && !folder.file)
        {
            cx.emit(super::LibraryChange::Removed(path.clone()));
            self.forget_listing(path.clone(), cx);
        }
        let mut removed_batches = Vec::new();
        let mut asked_inside = Vec::new();
        self.folders.retain_mut(|folder| {
            if folder.path == path {
                asked_inside.append(&mut folder.asked_inside);
                if let Some(pending) = folder.pending_resolve.take() {
                    removed_batches.push(pending.batch);
                }
                false
            } else {
                true
            }
        });
        for batch in removed_batches {
            self.record_batch_resolution(batch, None, None, cx);
        }
        self.stop_following_if_removed(&path);
        if self
            .pending_link
            .as_ref()
            .is_some_and(|link| link.path.starts_with(&path))
        {
            self.pending_link = None;
        }
        for asked in &mut self.asked_files {
            asked.files.retain(|file| !file.path.starts_with(&path));
        }
        self.carry(&map, current);
        if self.focus.is_none()
            && let Some((node, at)) = in_place
        {
            self.set_focus(node, at);
        }
        if none_left {
            self.clear_compare_silently();
            self.explorer = None;
            self.focus = None;
        } else if !self.compare_items.is_empty() {
            let before = self.compare_items.len();
            self.compare_items.retain(|item| !item.starts_with(&path));
            if self.compare_items.len() != before {
                self.compare_total = self.compare_total.min(self.compare_items.len());
                if self.compare_items.len() < 2 {
                    self.clear_compare_silently();
                }
            }
        }
        if self.folders.is_empty() {
            self.restore = None;
            self.restore_top = None;
        }
        self.selection_changed();
        self.landed_keeping(before, &map, cx);
        self.settle_asked_inside(asked_inside, cx);
        // Files asked for together with one the row held may wait no more.
        self.settle_asked_files(cx);
    }

    pub(super) fn forget_listing(&self, folder: PathBuf, cx: &mut Context<Self>) {
        if let Some(cache) = self.scan_cache.clone() {
            cx.background_spawn(async move { explorer::remove_smb_cache(&cache, &folder) })
                .detach();
        }
    }

    /// ⌘⌫ on the focus row: removes it if it is a top-level row.
    pub fn remove_focus_folder(&mut self, cx: &mut Context<Self>) {
        if let Some(focus) = self.focus {
            self.remove_folder(focus, cx);
        }
    }

    /// Whether `node` is a top-level row, which can be removed: a folder's,
    /// or a file's opened on its own.
    #[must_use]
    pub fn is_folder_row(&self, node: HeldNode) -> bool {
        self.explorer.as_ref().is_some_and(|explorer| {
            let tree = explorer.tree();
            let id = tree.node(node);
            tree.is_joined() && id.and_then(|id| tree.parent(id)) == Some(NodeId::ROOT)
        })
    }

    /// The tree's accessible name: the folder's name with one folder open,
    /// or the file's with one file opened on its own; the application's
    /// name otherwise.
    #[must_use]
    pub fn title(&self) -> SharedString {
        let [folder] = self.folders.as_slice() else {
            return APP_NAME.into();
        };
        let name = folder.path.file_name().unwrap_or(folder.path.as_os_str());
        name.to_string_lossy().into_owned().into()
    }

    /// A top-level row's tooltip, a folder's or a file's opened on its own:
    /// its full path, which tells two of one name apart, and the operating
    /// system's message when it could not be read. `None` for any other
    /// row.
    #[must_use]
    pub fn folder_tooltip(&self, node: HeldNode) -> Option<SharedString> {
        if !self.is_folder_row(node) {
            return None;
        }
        let tree = self.explorer.as_ref()?.tree();
        let path = tree.abs_path(tree.node(node)?);
        let error = self
            .folders
            .iter()
            .find(|folder| folder.path == path)
            .and_then(|folder| folder.error.clone());
        let path = path.display();
        Some(match error {
            Some(error) => format!("{path}\n{error}").into(),
            None => path.to_string().into(),
        })
    }

    /// The folder with `key`, if it is still asked for.
    pub(super) fn folder(&self, key: u64) -> Option<&Folder> {
        self.folders.iter().find(|folder| folder.key == key)
    }

    /// The folder with `key`, to change, if it is still asked for.
    pub(super) fn folder_mut(&mut self, key: u64) -> Option<&mut Folder> {
        self.folders.iter_mut().find(|folder| folder.key == key)
    }

    /// The top-level node of the folder at `path` in the tree on screen.
    pub(super) fn folder_node(&self, path: &Path) -> Option<HeldNode> {
        let tree = self.explorer.as_ref()?.tree();
        Some(tree.hold(tree.folder_at(path)?))
    }
}

#[cfg(test)]
mod orders;

#[cfg(test)]
mod tests {
    use explorer::{Direction, ScanError, Sort, SortKey};
    use gpui_kit::{AppContext as _, TestAppContext};

    use crate::persist::SavedView;
    use crate::state::{AppState, Launch};

    #[gpui_kit::test]
    fn a_file_row_that_could_not_be_read_is_not_read_again_on_its_own(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.txt");
        std::fs::write(&file, "a").unwrap();
        let state = cx.new(|cx| AppState::new(Launch::Empty, cx));
        state.update(cx, |state, cx| {
            state.open_paths(vec![file.clone()], Vec::new(), cx);
            // Its scan never lands; this one fails, though the file is there.
            state.folders[0].scan_task = None;
            let generation = state.folders[0].generation;
            let error = ScanError::Root(std::io::Error::other("cannot be read"));
            state.finish_scan(0, generation, Err(error), cx);
        });
        cx.run_until_parked();
        // An unreadable row, and the file asked for is forgotten: asking
        // for it once more would read it again, and again if it failed.
        state.read_with(cx, |state, _| {
            assert_eq!(state.scans(), 1);
            assert!(state.folders[0].error.is_some());
            assert_eq!(state.current(), None);
        });
    }

    #[gpui_kit::test]
    fn batch_settles_files_even_when_outer_folder_scan_finishes_before_inner_file_resolves(
        cx: &mut TestAppContext,
    ) {
        let outer = tempfile::tempdir().unwrap();
        let other_dir = tempfile::tempdir().unwrap();
        let inner_file = outer.path().join("inner.txt");
        let other_file = other_dir.path().join("other.txt");
        std::fs::write(&inner_file, "inner").unwrap();
        std::fs::write(&other_file, "other").unwrap();
        let outer_canon = explorer::canonical(outer.path()).unwrap();
        let inner_canon = explorer::canonical(&inner_file).unwrap();
        let other_canon = explorer::canonical(&other_file).unwrap();

        let state = cx.new(|cx| AppState::new(Launch::Empty, cx));
        state.update(cx, |state, cx| {
            state.open_paths(
                vec![
                    outer_canon.clone(),
                    inner_canon.clone(),
                    other_canon.clone(),
                ],
                Vec::new(),
                cx,
            );
            // Force the outer folder's scan to finish BEFORE the inner file's
            // background resolve completes (exact race on canonical-path platforms).
            let gen0 = state.folders[0].generation;
            state.folders[0].scan_task = None;
            let pending0 = state.folders[0].pending_resolve.take().unwrap();
            state.record_batch_resolution(pending0.batch, None, None, cx);
            let scanned = explorer::scan(
                &outer_canon,
                explorer::ScanOptions::default(),
                &std::sync::atomic::AtomicBool::new(false),
            )
            .unwrap();
            state.finish_scan(0, gen0, Ok(std::sync::Arc::new(scanned)), cx);
        });
        cx.run_until_parked();

        state.read_with(cx, |state, _| {
            assert!(
                state.pending_opens.batches.is_empty(),
                "batch must settle cleanly without wedging"
            );
            assert_eq!(
                state.selected_count(),
                2,
                "both inner.txt and other.txt from the batch must be checked"
            );
            let other_id = state.listed(&other_canon).expect("other.txt listed");
            assert_eq!(state.current(), Some(other_id));
        });
    }

    /// The top-level rows' names, in the tree's order.
    fn tops(state: &AppState) -> Vec<String> {
        let tree = state.explorer().unwrap().tree();
        tree.folders()
            .map(|top| tree.name(top).to_owned())
            .collect()
    }

    /// Temporary files, canonical, in the order named.
    fn loose_files(dir: &std::path::Path, names: &[&str]) -> Vec<std::path::PathBuf> {
        let dir = explorer::canonical(dir).unwrap();
        names
            .iter()
            .map(|name| {
                let path = dir.join(name);
                std::fs::write(&path, name).unwrap();
                path
            })
            .collect()
    }

    #[gpui_kit::test]
    fn files_opened_together_keep_their_order_and_place_however_they_resolve(
        cx: &mut TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let files = loose_files(dir.path(), &["old.txt", "a.txt", "b.txt", "c.txt"]);
        // Every order the three can resolve in, dropped above an open row.
        for order in [
            [0, 1, 2],
            [0, 2, 1],
            [1, 0, 2],
            [1, 2, 0],
            [2, 0, 1],
            [2, 1, 0],
        ] {
            let state = cx.new(|cx| AppState::new(Launch::Empty, cx));
            state.update(cx, |state, cx| {
                state.open_paths(vec![files[0].clone()], Vec::new(), cx);
            });
            cx.run_until_parked();
            state.update(cx, |state, cx| {
                state.open_paths_at(files[1..].to_vec(), Some(0), cx);
                let asked: Vec<(u64, u64)> = state
                    .folders
                    .iter()
                    .filter(|folder| folder.pending_resolve.is_some())
                    .map(|folder| (folder.key, folder.generation))
                    .collect();
                assert_eq!(asked.len(), 3);
                for ix in order {
                    let (key, generation) = asked[ix];
                    let path = files[ix + 1].clone();
                    if let Some(folder) = state.folder_mut(key) {
                        folder.scan_task = None;
                    }
                    if state
                        .reconcile_resolved_path(
                            key,
                            generation,
                            path.clone(),
                            super::ResolvedKind::File,
                            cx,
                        )
                        .is_some()
                    {
                        let tree = explorer::scan(
                            &path,
                            explorer::ScanOptions::default(),
                            &std::sync::atomic::AtomicBool::new(false),
                        );
                        state.finish_scan(key, generation, tree.map(std::sync::Arc::new), cx);
                    }
                }
            });
            cx.run_until_parked();
            state.read_with(cx, |state, _| {
                assert_eq!(
                    tops(state),
                    ["a.txt", "b.txt", "c.txt", "old.txt"],
                    "{order:?}"
                );
                assert_eq!(state.selected_count(), 3);
            });
        }
    }

    #[gpui_kit::test]
    fn a_row_asked_for_is_revealed_by_path_after_the_tree_changed(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let root = explorer::canonical(dir.path()).unwrap();
        for name in ["a", "b", "c", "wanted"] {
            std::fs::create_dir(root.join(name)).unwrap();
        }
        let state = cx.new(|cx| AppState::new(Launch::Folders(vec![root.clone()]), cx));
        cx.run_until_parked();
        let wanted = root.join("wanted");
        let elsewhere = tempfile::tempdir().unwrap();
        let slow = explorer::canonical(elsewhere.path()).unwrap();
        let (listed, generation) = state.update(cx, |state, cx| {
            // `wanted` resolves at once; the other of the same drop is slow.
            state.open_paths(vec![wanted.clone(), slow.clone()], Vec::new(), cx);
            for folder in &mut state.folders[1..] {
                folder.scan_task = None;
            }
            (state.folders[1].key, state.folders[1].generation)
        });
        state.update(cx, |state, cx| {
            let gone = state.reconcile_resolved_path(
                listed,
                generation,
                wanted.clone(),
                super::ResolvedKind::Folder,
                cx,
            );
            assert_eq!(gone, None);
            // Meanwhile the tree shrinks under it.
            for name in ["a", "b", "c"] {
                std::fs::remove_dir(root.join(name)).unwrap();
            }
            state.refresh_folder(state.folders[0].key, cx);
        });
        cx.run_until_parked();
        state.update(cx, |state, cx| {
            let (key, generation) = (state.folders[1].key, state.folders[1].generation);
            state.reconcile_resolved_path(
                key,
                generation,
                slow.clone(),
                super::ResolvedKind::Folder,
                cx,
            );
            let focus = state.focus().expect("the row asked for has focus");
            assert_eq!(state.listed(&wanted), Some(focus));
        });
    }

    #[gpui_kit::test]
    fn a_folder_dropped_at_a_line_stays_there_when_it_takes_in_an_open_one(
        cx: &mut TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let base = explorer::canonical(dir.path()).unwrap();
        for name in ["other", "outer/inner"] {
            std::fs::create_dir_all(base.join(name)).unwrap();
        }
        let open = vec![base.join("other"), base.join("outer/inner")];
        let state = cx.new(|cx| AppState::new(Launch::Folders(open), cx));
        cx.run_until_parked();
        state.update(cx, |state, cx| {
            assert_eq!(tops(state), ["other", "inner"]);
            state.open_paths_at(vec![base.join("outer")], Some(0), cx);
        });
        cx.run_until_parked();
        state.read_with(cx, |state, _| {
            assert_eq!(tops(state), ["outer", "other"]);
            let saved: Vec<_> = state.folders.iter().map(|f| f.path.clone()).collect();
            assert_eq!(saved, [base.join("outer"), base.join("other")]);
        });
    }

    #[gpui_kit::test]
    fn a_launch_with_no_saved_folder_left_shows_a_file_opened_meanwhile(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let file = loose_files(dir.path(), &["loose.txt"]).remove(0);
        let state = cx.new(|cx| AppState::new(Launch::Empty, cx));
        state.update(cx, |state, cx| {
            let view = SavedView {
                folders: vec![explorer::SavedFolder {
                    path: dir.path().join("gone"),
                    ..explorer::SavedFolder::default()
                }],
                query: "nothing matches this".to_owned(),
                ..SavedView::default()
            };
            let saved = crate::Saved {
                view,
                ..crate::Saved::default()
            };
            state.start_deferred_launch(Vec::new(), Some(saved), None, cx);
            // The volume the saved folder was on is slow to say it is gone.
            state.pending_opens.launch_task = Some(gpui_kit::Task::ready(()));
            state.open_paths(vec![file.clone()], Vec::new(), cx);
        });
        cx.run_until_parked();
        state.update(cx, |state, cx| {
            assert!(state.listed(&file).is_some(), "the file landed first");
            assert_eq!(state.current(), None, "and waits for the saved view");
            state.finish_launch_plan(None, Vec::new(), true, cx);
        });
        cx.run_until_parked();
        state.read_with(cx, |state, _| {
            let id = state.listed(&file).expect("the file has a row");
            assert_eq!(state.current(), Some(id), "it is on the stage");
            assert_eq!(state.query(), "");
            let explorer = state.explorer().unwrap();
            let id = explorer.tree().node(id).unwrap();
            assert!(explorer.row_of(id).is_some());
        });
    }

    /// A state whose launch on `named`, or with none on the folders `view`
    /// saved, is slow to resolve.
    fn launching(
        cx: &mut TestAppContext,
        named: Vec<std::path::PathBuf>,
        view: SavedView,
    ) -> gpui_kit::Entity<AppState> {
        let saved = crate::Saved {
            view,
            ..crate::Saved::default()
        };
        let state = cx.new(|cx| AppState::new(Launch::Empty, cx));
        state.update(cx, |state, cx| {
            state.start_deferred_launch(named, Some(saved), None, cx);
            state.pending_opens.launch_task = Some(gpui_kit::Task::ready(()));
        });
        state
    }

    fn view_of(folder: &std::path::Path) -> SavedView {
        SavedView {
            folders: vec![explorer::SavedFolder {
                path: folder.to_owned(),
                open: vec![String::new()],
                ..explorer::SavedFolder::default()
            }],
            show_ignored: true,
            query: "saved".to_owned(),
            sort: Sort {
                key: SortKey::Type,
                direction: Direction::Descending,
            },
            ..SavedView::default()
        }
    }

    #[gpui_kit::test]
    fn what_was_chosen_while_a_launch_resolves_stays_and_the_rest_follows_the_plan(
        cx: &mut TestAppContext,
    ) {
        let by_size = Sort {
            key: SortKey::Size,
            direction: Direction::Ascending,
        };
        let dir = tempfile::tempdir().unwrap();
        let base = explorer::canonical(dir.path()).unwrap();
        let (named, dropped) = (base.join("named"), base.join("dropped"));
        for folder in [&named, &dropped] {
            std::fs::create_dir(folder).unwrap();
            loose_files(folder, &["loose.txt", "saved.txt"]);
        }
        let view = view_of(&named);
        for gone in [true, false] {
            for (filters, sorts) in [(true, false), (false, true), (true, true)] {
                let paths = if gone { vec![] } else { vec![named.clone()] };
                let state = launching(cx, paths, view.clone());
                state.update(cx, |state, cx| {
                    state.open_paths(vec![dropped.clone()], Vec::new(), cx);
                });
                cx.run_until_parked();
                state.update(cx, |state, cx| {
                    if filters {
                        state.set_query("loose", cx);
                    }
                    if sorts {
                        state.set_sort(by_size, cx);
                    }
                    if gone {
                        state.finish_launch_plan(None, Vec::new(), true, cx);
                    } else {
                        let resolved = vec![(named.clone(), false)];
                        state.finish_launch_plan(Some(view.clone()), resolved, false, cx);
                    }
                });
                cx.run_until_parked();
                let planned = if gone {
                    SavedView::default()
                } else {
                    view.clone()
                };
                let query = if filters { "loose" } else { &planned.query };
                let sort = if sorts { by_size } else { planned.sort };
                state.read_with(cx, |state, _| {
                    let case = format!("gone: {gone}, filters: {filters}, sorts: {sorts}");
                    assert_eq!((state.query(), state.sort()), (query, sort), "{case}");
                    assert_eq!(state.shows_ignored(), planned.show_ignored, "{case}");
                    let explorer = state.explorer().unwrap();
                    assert_eq!(explorer.sort(), sort, "{case}");
                    let row = |name: &str| {
                        let id = explorer.tree().find_abs(&dropped.join(name)).unwrap();
                        explorer.row_of(id).is_some()
                    };
                    let shows = [row("loose.txt"), row("saved.txt")];
                    let passes = ["loose.txt", "saved.txt"].map(|name| name.contains(query));
                    assert_eq!(shows, passes, "{case}");
                });
            }
        }
    }

    #[gpui_kit::test]
    fn a_folder_dropped_while_a_launch_resolves_is_listed_by_the_rules_the_plan_brings(
        cx: &mut TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let base = explorer::canonical(dir.path()).unwrap();
        let (named, dropped) = (base.join("named"), base.join("dropped"));
        std::fs::create_dir(&named).unwrap();
        std::fs::create_dir(&dropped).unwrap();
        loose_files(&dropped, &["ignored.txt"]);
        std::fs::write(dropped.join(".gitignore"), "ignored.txt\n").unwrap();
        let view = SavedView {
            query: String::new(),
            ..view_of(&named)
        };
        let state = launching(cx, vec![named.clone()], view.clone());
        state.update(cx, |state, cx| {
            state.open_paths(vec![dropped.clone()], Vec::new(), cx);
        });
        cx.run_until_parked();
        let ignored = dropped.join("ignored.txt");
        state.update(cx, |state, cx| {
            assert!(state.listed(&ignored).is_none());
            state.finish_launch_plan(Some(view), vec![(named, false)], false, cx);
        });
        cx.run_until_parked();
        state.read_with(cx, |state, _| {
            assert!(state.shows_ignored());
            assert!(state.listed(&ignored).is_some());
        });
    }

    #[gpui_kit::test]
    fn a_launch_on_a_folder_opened_meanwhile_settles(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let named = explorer::canonical(dir.path()).unwrap();
        loose_files(&named, &["a.txt", "saved.txt"]);
        let mut view = SavedView {
            current: Some(named.join("saved.txt")),
            show_ignored: false,
            ..view_of(&named)
        };
        view.folders[0].selection.files = vec!["saved.txt".to_owned()];
        let state = launching(cx, vec![named.clone()], view.clone());
        state.update(cx, |state, cx| {
            state.open_paths(vec![named.clone()], Vec::new(), cx);
        });
        cx.run_until_parked();
        state.update(cx, |state, cx| {
            state.finish_launch_plan(Some(view), vec![(named.clone(), false)], false, cx);
        });
        cx.run_until_parked();
        state.read_with(cx, |state, _| {
            assert!(state.restore.is_none(), "it waits for nothing more");
            assert_eq!(state.current(), state.listed(&named.join("saved.txt")));
            assert_eq!(state.selected_paths(), [named.join("saved.txt")]);
        });
    }

    /// Linux names a file with any bytes; macOS and Windows refuse these.
    #[cfg(target_os = "linux")]
    #[gpui_kit::test]
    fn a_file_whose_name_is_not_utf_8_is_in_the_tree_once(cx: &mut TestAppContext) {
        use std::os::unix::ffi::OsStrExt as _;

        let dir = tempfile::tempdir().unwrap();
        let root = explorer::canonical(dir.path()).unwrap();
        let odd = root.join(std::ffi::OsStr::from_bytes(b"odd-\xff.txt"));
        std::fs::write(&odd, "odd").unwrap();
        let state = cx.new(|cx| AppState::new(Launch::Folders(vec![root.clone()]), cx));
        cx.run_until_parked();
        state.update(cx, |state, cx| {
            state.open_paths(vec![odd.clone()], Vec::new(), cx);
        });
        cx.run_until_parked();
        state.read_with(cx, |state, _| {
            assert_eq!(state.folders.len(), 1, "it has no row of its own");
            assert!(state.listed(&odd).is_some());
            assert_eq!(state.current(), state.listed(&odd));
        });
    }

    #[cfg(target_os = "macos")]
    #[gpui_kit::test]
    fn a_folder_taken_in_by_another_leaves_no_listing_behind(cx: &mut TestAppContext) {
        use sha2::Digest as _;

        let dir = tempfile::tempdir().unwrap();
        let outer = explorer::canonical(dir.path()).unwrap();
        let inner = outer.join("inner");
        std::fs::create_dir(&inner).unwrap();
        let cache = tempfile::tempdir().unwrap();
        let listing = |folder: &std::path::Path| {
            let name = sha2::Sha256::digest(folder.as_os_str().as_encoded_bytes());
            cache.path().join(format!("{}.json", hex::encode(name)))
        };
        std::fs::write(listing(&inner), "{}").unwrap();
        std::fs::write(listing(&outer), "{}").unwrap();
        let options = crate::state::StateOptions {
            scan_cache: Some(cache.path().to_owned()),
            ..Default::default()
        };
        let launch = Launch::Folders(vec![inner.clone()]);
        let state = cx.new(|cx| AppState::with_options(launch, options, cx));
        cx.run_until_parked();
        assert!(listing(&inner).exists(), "it is open");
        state.update(cx, |state, cx| {
            state.open_paths(vec![outer.clone()], Vec::new(), cx);
        });
        cx.run_until_parked();
        assert_eq!(state.read_with(cx, |state, _| tops(state).len()), 1);
        assert!(!listing(&inner).exists());
        assert!(listing(&outer).exists());
    }

    #[gpui_kit::test]
    fn a_folder_waiting_inside_another_is_saved_before_the_outer_one_lands(
        cx: &mut TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let outer = explorer::canonical(dir.path()).unwrap();
        let inner = outer.join("inner");
        std::fs::create_dir(&inner).unwrap();
        let state = cx.new(|cx| AppState::new(Launch::Empty, cx));
        state.update(cx, |state, cx| {
            let saved = explorer::SavedFolder {
                path: inner.clone(),
                open: vec![String::new(), "deep".to_owned()],
                ..explorer::SavedFolder::default()
            };
            state.open_resolved(
                vec![(outer.clone(), false), (inner.clone(), false)],
                vec![saved],
                cx,
            );
            let folders = state.take_snapshot().named().folders;
            let paths: Vec<_> = folders.iter().map(|folder| folder.path.clone()).collect();
            assert_eq!(paths, [outer.clone(), inner.clone()]);
            assert_eq!(folders[1].open, ["", "deep"]);
        });
    }

    #[gpui_kit::test]
    fn canonical_unreadable_file_row_re_reads_when_asked_again(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let file = explorer::canonical(dir.path()).unwrap().join("c.txt");
        std::fs::write(&file, "c").unwrap();
        let state = cx.new(|cx| AppState::new(Launch::Empty, cx));
        state.update(cx, |state, cx| {
            state.open_paths(vec![file.clone()], Vec::new(), cx);
        });
        std::fs::remove_file(&file).unwrap();
        cx.run_until_parked();
        let scans = state.read_with(cx, |state, _| state.scans());

        std::fs::write(&file, "c").unwrap();
        state.update(cx, |state, cx| {
            state.open_paths(vec![file.clone()], Vec::new(), cx);
        });
        cx.run_until_parked();

        state.read_with(cx, |state, _| {
            assert_eq!(state.scans(), scans + 1);
            assert!(state.folders[0].file);
            assert!(state.folders[0].error.is_none());
            let id = state.listed(&file).expect("c.txt listed");
            assert_eq!(state.current(), Some(id));
        });
    }

    #[gpui_kit::test]
    fn an_alias_that_works_again_opens_as_the_folder_it_names(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "a").unwrap();
        let root = explorer::canonical(dir.path()).unwrap();
        let state = cx.new(|cx| AppState::new(Launch::Folders(vec![root.clone()]), cx));
        state.update(cx, |state, cx| {
            state.folders[0].scan_task = None;
            let generation = state.folders[0].generation;
            let kind = super::ResolvedKind::BrokenAlias;
            state.reconcile_resolved_path(0, generation, root.clone(), kind, cx);
            let gone = std::io::Error::other("The original item cannot be found");
            state.finish_scan(0, generation, Err(ScanError::Root(gone)), cx);
            assert!(state.folders[0].file);
            state.refresh(cx);
        });
        cx.run_until_parked();
        state.update(cx, |state, _| {
            assert!(!state.folders[0].file);
            let saved = state.take_snapshot().named();
            assert_eq!(saved.folders.len(), 1);
        });
    }
}

//! TreeSize-inspired storage analysis view inside the folder stage:
//! full disk-true scanning (including `.gitignore`d dirs, dotfiles, and `.git`),
//! logical vs allocated sizing, hidden-space partitioning with interactive
//! bucket filters, live sidebar search/kind slicing, volume free/used bar,
//! Treemap / Pie / Bar / By Topic charts, virtualized Breakdown, sortable
//! Extensions and Top Files, Duplicates, and Compare.

mod charts;
mod compare;
mod duplicates;
mod tables;
mod topics;
mod treemap;
mod volume;

use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use explorer::{
    HiddenBucket, KindFilter, Query, SizeMetric, StorageFilter, StorageId, StorageKind,
    StorageProgress, StorageReport, StorageSlice, format_size, scan_storage_progressive,
};
use futures::StreamExt as _;
use futures::channel::mpsc;
use gpui_kit::assets::IconName as Icons;
use gpui_kit::component::button::{Button, ButtonGroup, ButtonVariants as _};
use gpui_kit::component::empty::{
    Empty, EmptyContent, EmptyHeader, EmptyMedia, EmptyMediaVariant, EmptyTitle,
};
use gpui_kit::component::menu::{ContextMenuExt as _, DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::progress::Progress;
use gpui_kit::component::status_bar::StatusBar;
use gpui_kit::component::tab::{Tab, TabBar};
use gpui_kit::component::{
    ActiveTheme as _, Icon, IconName, ResizableState, Selectable as _, Sizable as _, h_flex,
    h_resizable, resizable_panel, v_flex,
};
use gpui_kit::{
    Anchor, AnyElement, App, AppContext as _, Context, Entity, FocusHandle, IntoElement,
    ParentElement as _, Pixels, Render, Role, ScrollStrategy, SharedString,
    StatefulInteractiveElement as _, Styled as _, Subscription, Task, TestSupportExt as _,
    UniformListScrollHandle, Window, container_query, div, prelude::*, px,
};

use self::charts::share_pct;
use self::tables::{ExtRow, ExtSort, TopSort};
use self::volume::VolumeInfo;
use crate::explorer_panel::{counted, grouped};
use crate::search::graph::load_scope_centroids;
use crate::search::slab::CentroidItem;
use crate::stage::{Load, folder};
use crate::state::{AppState, FolderLayout, LibraryChange, Motion};
use crate::theme::{StoragePalette, TABULAR_FIGURES};

/// Maximum completed root reports cached for instant back-and-forth folder switching.
const REPORT_CACHE_CAP: usize = 4;

const CACHED_NODES_CAP: usize = 500_000;

/// Progress tick while waiting for the first progressive snapshot on slow folders.
const INITIAL_PROGRESS_TICK: Duration = Duration::from_millis(120);

/// Messages pushed from the background scan worker over an unbounded channel.
enum ScanMessage {
    Volume(Option<VolumeInfo>),
    Snapshot(Box<StorageReport>, StorageProgress),
}

/// Active background scan phase for the current root.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum ScanPhase {
    #[default]
    Idle,
    Initial,
    Refreshing,
}

impl ScanPhase {
    const fn is_scanning(self) -> bool {
        !matches!(self, Self::Idle)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum ChartMode {
    #[default]
    Treemap,
    Pie,
    Bar,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum TreemapGrouping {
    #[default]
    ByFolder,
    ByTopic,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum StorageTab {
    #[default]
    Charts,
    Extensions,
    TopFiles,
    Duplicates,
    Compare,
}

/// The indexed files a tab works on: those of the folder in view that the
/// sidebar's filter lets through.
#[derive(Clone, Debug, PartialEq, Eq)]
struct IndexedFiles {
    root: PathBuf,
    scope: PathBuf,
    bucket: Option<HiddenBucket>,
    kind: KindFilter,
    query: String,
    profile: crate::ModelProfile,
    /// How often the index has changed.
    index_rev: u64,
    sorted_by: Option<u64>,
}

impl IndexedFiles {
    /// Whether these are the files of `other`, as the index now has them.
    fn is_newer(&self, other: &Self) -> bool {
        let (index_rev, sorted_by) = (self.index_rev, self.sorted_by);
        *self
            == Self {
                index_rev,
                sorted_by,
                ..other.clone()
            }
    }

    /// Reads their vectors. Slow for a large folder.
    fn load(
        &self,
        store: Option<&Path>,
        report: Option<&StorageReport>,
    ) -> Result<Vec<CentroidItem>, NoFiles> {
        let store = store.ok_or(NoFiles::NotIndexed)?;
        let roots = std::slice::from_ref(&self.root);
        let mut files = load_scope_centroids(store, self.profile, roots, &self.scope)
            .map_err(|_| NoFiles::Unreadable)?;
        if files.is_empty() {
            return Err(NoFiles::NotIndexed);
        }
        let query = Query::parse(&self.query);
        files.retain(|item| {
            item.kind.matches_filter(self.kind)
                && folder::names_pass(&query, roots, &item.path)
                && self
                    .bucket
                    .is_none_or(|wanted| bucket_of_path(report, &self.root, &item.path) == wanted)
        });
        if files.is_empty() {
            return Err(NoFiles::NoneMatch);
        }
        Ok(files)
    }
}

/// Whether the indexed file at `path` is still there.
fn is_left(path: &Path, deleted: &[PathBuf]) -> bool {
    !deleted.iter().any(|gone| path.starts_with(gone)) && std::fs::symlink_metadata(path).is_ok()
}

fn bucket_of_path(report: Option<&StorageReport>, root: &Path, path: &Path) -> HiddenBucket {
    if let Some(report) = report {
        if let Some(bucket) = report.file_bucket(path) {
            return bucket;
        }
        for ancestor in path.ancestors().skip(1) {
            if let Some(id) = report.node_for_abs(ancestor) {
                let parent_bucket = report.node(id).flags.bucket();
                if parent_bucket != HiddenBucket::Visible {
                    return parent_bucket;
                }
                break;
            }
        }
    }
    let rel = path.strip_prefix(root).unwrap_or(path);
    let mut dotfile = false;
    for component in rel.components() {
        let Some(name) = component.as_os_str().to_str() else {
            continue;
        };
        if name == ".git" {
            return HiddenBucket::Git;
        }
        if name.starts_with('.') && name != "." && name != ".." {
            dotfile = true;
        }
    }
    if dotfile {
        HiddenBucket::Dotfile
    } else {
        HiddenBucket::Visible
    }
}

/// Why a tab that reads the index has no files to work on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NoFiles {
    Unreadable,
    NotIndexed,
    NoneMatch,
}

struct CachedReport {
    root: PathBuf,
    report: Arc<StorageReport>,
    volume: Option<VolumeInfo>,
}

struct Arrived {
    report: Arc<StorageReport>,
    complete: bool,
}

struct Shown {
    report: Arc<StorageReport>,
    slice: Arc<StorageSlice>,
    filter: StorageFilter,
    complete: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Row {
    Node(StorageId),
    Extension(Arc<str>),
    File(PathBuf),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum FollowIndicator {
    #[default]
    Off,
    Active,
}

pub(crate) struct StorageView {
    state: Entity<AppState>,
    stage_focus: FocusHandle,
    scan_root: Option<PathBuf>,
    /// The folder changed since its scan began: scan it again when next
    /// shown, or when the scan under way ends.
    stale: bool,
    /// Last folder path synced from the sidebar explorer so unrelated `AppState`
    /// notifications (Expand All, Sort, Check, Filter) never reset drill-down.
    last_explorer_target: Option<PathBuf>,
    follow_indicator: FollowIndicator,
    target_path: Option<PathBuf>,
    shown: Option<Shown>,
    times_shown: u64,
    base_report: Option<(Arc<StorageReport>, bool)>,
    applied_deleted: Vec<PathBuf>,
    pending_verified_deletes: Vec<PathBuf>,
    last_deleted_rev: u64,
    last_delete_activity: Option<SharedString>,
    covered_mutation_rev: Option<u64>,
    arrived: Option<Arrived>,
    slicing: Option<Task<()>>,
    volume: Option<VolumeInfo>,
    cache: Vec<CachedReport>,
    selected: StorageId,
    hovered: Option<StorageId>,
    hovered_row: Option<usize>,
    focused_index: Option<usize>,
    keyboard_ring: bool,
    bucket_filter: Option<HiddenBucket>,
    last_filter: StorageFilter,
    tab: StorageTab,
    chart_mode: ChartMode,
    treemap_grouping: TreemapGrouping,
    metric: SizeMetric,
    show_free_space: bool,
    ext_sort: ExtSort,
    top_sort: TopSort,
    split: Entity<ResizableState>,
    breakdown_scroll: UniformListScrollHandle,
    ext_scroll: UniformListScrollHandle,
    top_files_scroll: UniformListScrollHandle,
    scan_phase: ScanPhase,
    root_label: SharedString,
    error: Option<SharedString>,
    progress: Arc<AtomicU64>,
    live_progress: StorageProgress,
    cancel: Arc<AtomicBool>,
    scan_id: u64,
    scan_task: Option<Task<()>>,
    stream_task: Option<Task<()>>,
    progress_task: Option<Task<()>>,
    search_store: Option<PathBuf>,
    search_profile: crate::ModelProfile,
    index_rev: u64,
    /// How often the files of the folder in view may have changed on disk.
    disk_rev: u64,
    duplicates: duplicates::DuplicatesState,
    topics: topics::TopicsState,
    compare: compare::CompareState,
    _subscriptions: [Subscription; 2],
}

impl std::fmt::Debug for StorageView {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StorageView")
            .field("scan_root", &self.scan_root)
            .field("selected", &self.selected)
            .field("tab", &self.tab)
            .field("chart_mode", &self.chart_mode)
            .field("metric", &self.metric)
            .field("scan_phase", &self.scan_phase)
            .finish_non_exhaustive()
    }
}

impl Drop for StorageView {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

impl StorageView {
    pub(crate) fn new(
        state: Entity<AppState>,
        stage_focus: FocusHandle,
        search_store: Option<PathBuf>,
        search_profile: crate::ModelProfile,
        disk_cache: Option<Arc<super::gallery::disk_cache::DiskCache>>,
        cx: &mut Context<Self>,
    ) -> Self {
        let observe = cx.observe(&state, |this, _, cx| this.sync(cx));
        let library = cx.subscribe(&state, |this, _, event: &LibraryChange, cx| {
            this.handle_library_change(event, cx);
        });
        cx.on_release(|this, cx| {
            for image in this.duplicates.drain_thumbs() {
                cx.drop_image(image, None);
            }
        })
        .detach();
        let split = cx.new(|_| ResizableState::default());
        let svg = cx.svg_renderer();
        let mut this = Self {
            state,
            stage_focus,
            scan_root: None,
            stale: false,
            last_explorer_target: None,
            follow_indicator: FollowIndicator::Off,
            target_path: None,
            shown: None,
            times_shown: 0,
            base_report: None,
            applied_deleted: Vec::new(),
            pending_verified_deletes: Vec::new(),
            last_deleted_rev: 0,
            last_delete_activity: None,
            covered_mutation_rev: None,
            arrived: None,
            slicing: None,
            volume: None,
            cache: Vec::new(),
            selected: StorageId::ROOT,
            hovered: None,
            hovered_row: None,
            focused_index: None,
            keyboard_ring: false,
            bucket_filter: None,
            last_filter: StorageFilter::default(),
            tab: StorageTab::default(),
            chart_mode: ChartMode::default(),
            treemap_grouping: TreemapGrouping::default(),
            metric: SizeMetric::Allocated,
            show_free_space: false,
            ext_sort: ExtSort::default(),
            top_sort: TopSort::default(),
            split,
            breakdown_scroll: UniformListScrollHandle::new(),
            ext_scroll: UniformListScrollHandle::new(),
            top_files_scroll: UniformListScrollHandle::new(),
            scan_phase: ScanPhase::Idle,
            root_label: SharedString::default(),
            error: None,
            progress: Arc::new(AtomicU64::new(0)),
            live_progress: StorageProgress::default(),
            cancel: Arc::new(AtomicBool::new(false)),
            scan_id: 0,
            scan_task: None,
            stream_task: None,
            progress_task: None,
            search_store,
            search_profile,
            index_rev: 0,
            disk_rev: 0,
            duplicates: duplicates::DuplicatesState::new(disk_cache, svg),
            topics: topics::TopicsState::new(),
            compare: compare::CompareState::default(),
            _subscriptions: [observe, library],
        };
        this.sync(cx);
        this
    }

    pub(crate) fn handle_index_event(
        &mut self,
        event: &crate::explorer_panel::IndexEvent,
        cx: &mut Context<Self>,
    ) {
        match event {
            crate::explorer_panel::IndexEvent::ModelState { settings, .. } => {
                if self.search_profile != settings.profile {
                    self.search_profile = settings.profile;
                    cx.notify();
                }
            }
            crate::explorer_panel::IndexEvent::IndexMoved
            | crate::explorer_panel::IndexEvent::Reconciled(
                crate::search::library::ReconcileDelta::ReloadAll,
            ) => {
                self.index_rev += 1;
                if self.reads_index() {
                    cx.notify();
                }
            }
            crate::explorer_panel::IndexEvent::Committed(_)
            | crate::explorer_panel::IndexEvent::Reconciled(
                crate::search::library::ReconcileDelta::Pruned(_),
            )
            | crate::explorer_panel::IndexEvent::StopSearch(_) => {}
        }
    }

    /// Cancels any unfinished background scan when leaving Storage view, while
    /// retaining completed reports in the LRU cache for instant return.
    pub(crate) fn on_hidden(&mut self, cx: &mut Context<Self>) {
        self.duplicates.stop_search();
        self.duplicates.stop_thumbs_except(&[]);
        self.topics.stop_search();
        self.compare.stop_search();
        if self.scan_phase.is_scanning() {
            self.stop_scan();
            // What it had found so far is not the folder's: coming back scans
            // again, and goes to the folder that was in view, if any was.
            self.stale = true;
            if self.shown.is_none() && self.arrived.is_none() {
                self.scan_root = None;
                self.last_explorer_target = None;
            }
            cx.notify();
        }
    }

    fn stop_scan(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
        self.scan_id += 1;
        self.scan_phase = ScanPhase::Idle;
        self.scan_task = None;
        self.stream_task = None;
        self.progress_task = None;
    }

    /// Synchronizes with `AppState`: starts (or restores from cache) a storage
    /// scan when switching to a different top-level folder, updates drill-down
    /// only when the explorer itself moved to a different folder, and refreshes
    /// live filter slices whenever sidebar query/kind changes.
    pub(crate) fn sync(&mut self, cx: &mut Context<Self>) {
        let (target, next_filter, following, deleted_rev, delete_activity) = {
            let state = self.state.read(cx);
            if state.stage_view() != crate::StageView::Folder
                || state.folder_layout() != FolderLayout::Storage
            {
                return;
            }
            let filter = StorageFilter {
                bucket: self.bucket_filter,
                kind: state.kind(),
                query: Query::parse(state.query()),
            };
            let target = state.current_node().and_then(|(e, id)| {
                let tree = e.tree();
                if !tree.kind(id).is_folder() {
                    return None;
                }
                let folder_abs = tree.abs_path(id);
                if !folder_abs.is_absolute() {
                    return None;
                }
                let root_abs = tree
                    .folder_of(id)
                    .map_or_else(|| folder_abs.clone(), |top| tree.abs_path(top));
                Some((root_abs, folder_abs))
            });
            let indicator = if state.is_following_folder() {
                FollowIndicator::Active
            } else {
                FollowIndicator::Off
            };
            let active_root = target
                .as_ref()
                .map(|(root_abs, _)| root_abs.as_path())
                .or(self.scan_root.as_deref());
            let delete_activity = state.active_delete_activity_for(active_root);
            (
                target,
                filter,
                indicator,
                state.deleted_rev(),
                delete_activity,
            )
        };

        if following != self.follow_indicator {
            self.follow_indicator = following;
            cx.notify();
        }
        if delete_activity != self.last_delete_activity {
            self.last_delete_activity = delete_activity;
            cx.notify();
        }

        if next_filter != self.last_filter {
            self.last_filter = next_filter;
            self.filter_changed(cx);
        }

        let Some((root_abs, folder_abs)) = target else {
            return;
        };

        if self.scan_root.as_deref() == Some(root_abs.as_path()) {
            if deleted_rev != self.last_deleted_rev {
                self.apply_optimistic_deletions(deleted_rev, cx);
            }
            let explorer_moved = self.last_explorer_target.as_deref() != Some(folder_abs.as_path());
            if explorer_moved {
                self.last_explorer_target = Some(folder_abs.clone());
                self.target_path = Some(folder_abs.clone());
            }
            if self.stale && !self.scan_phase.is_scanning() {
                // It changed while Storage was hidden.
                self.rescan(cx);
            } else if explorer_moved
                && let Some(node_id) = self.report().and_then(|r| r.node_for_abs(&folder_abs))
                && self.selected != node_id
            {
                self.selected = node_id;
                self.hovered = None;
                self.focused_index = None;
                cx.notify();
            }
            return;
        }

        self.last_explorer_target = Some(folder_abs.clone());
        if let Some(cached) = self.take_cached(&root_abs) {
            return self.show_cached(cached, folder_abs, cx);
        }
        self.start_scan(root_abs, Some(folder_abs), cx);
    }

    fn active_deleted_for_root(&self, state: &AppState) -> Vec<PathBuf> {
        let Some(root) = self.scan_root.as_deref() else {
            return Vec::new();
        };
        let mut out: Vec<PathBuf> = state
            .deleted_paths()
            .into_iter()
            .filter(|p| p == root || p.starts_with(root))
            .collect();
        for path in &self.pending_verified_deletes {
            if path == root || path.starts_with(root) {
                out.push(path.clone());
            }
        }
        out.sort();
        out.dedup();
        out
    }

    fn apply_deleted_to_report(
        report: Arc<StorageReport>,
        deleted: &[PathBuf],
    ) -> Arc<StorageReport> {
        if deleted.is_empty() {
            report
        } else {
            report
                .without_paths(deleted)
                .map(Arc::new)
                .unwrap_or(report)
        }
    }

    fn apply_optimistic_deletions(&mut self, deleted_rev: u64, cx: &mut Context<Self>) {
        let deleted = self.active_deleted_for_root(self.state.read(cx));
        self.last_deleted_rev = deleted_rev;
        if deleted == self.applied_deleted {
            return;
        }
        self.applied_deleted.clone_from(&deleted);
        if let Some((base, complete)) = self.base_report.clone() {
            let effective = Self::apply_deleted_to_report(base, &deleted);
            self.report_arrived(effective, complete, cx);
        }
        let on_groups = self.tab == StorageTab::Duplicates;
        let focused = self.focused_index.as_mut().filter(|_| on_groups);
        if self.duplicates.prune_paths(&deleted, focused) {
            self.duplicates.invalidate();
        }
        if on_groups && self.duplicates.groups.is_empty() {
            self.focused_index = None;
        }
        cx.notify();
    }

    fn report_from_source(
        &mut self,
        report: Arc<StorageReport>,
        complete: bool,
        cx: &mut Context<Self>,
    ) {
        let dropped = self.base_report.replace((Arc::clone(&report), complete));
        drop_in_background(dropped, cx);
        let (deleted, deleted_rev) = {
            let state = self.state.read(cx);
            (self.active_deleted_for_root(state), state.deleted_rev())
        };
        self.applied_deleted.clone_from(&deleted);
        self.last_deleted_rev = deleted_rev;
        let effective = Self::apply_deleted_to_report(report, &deleted);
        self.report_arrived(effective, complete, cx);
    }

    /// Shows a report kept from before, at the folder `folder_abs`.
    fn show_cached(&mut self, cached: CachedReport, folder_abs: PathBuf, cx: &mut Context<Self>) {
        self.stop_scan();
        self.forget_report(cx);
        self.error = None;
        self.root_label = file_name(&cached.root);
        self.scan_root = Some(cached.root);
        self.covered_mutation_rev = None;
        // A folder that changed has no report in the cache.
        self.stale = false;
        self.volume = cached.volume;
        self.target_path = Some(folder_abs);
        self.store_cached(Arc::clone(&cached.report), cx);
        self.report_from_source(cached.report, true, cx);
        cx.notify();
    }

    fn forget_report(&mut self, cx: &App) {
        self.slicing = None;
        drop_in_background(
            (
                self.shown.take(),
                self.arrived.take(),
                self.base_report.take(),
            ),
            cx,
        );
        self.applied_deleted.clear();
        self.pending_verified_deletes.clear();
        self.topics.forget_tiles();
        self.progress = Arc::default();
        self.live_progress = StorageProgress::default();
        self.volume = None;
        self.selected = StorageId::ROOT;
        self.hovered = None;
        self.hovered_row = None;
        self.focused_index = None;
    }

    pub(crate) fn rescan_for_mutation(
        &mut self,
        affected: &[PathBuf],
        mutation_rev: u64,
        deleted: &[PathBuf],
        cx: &mut Context<Self>,
    ) {
        if affected.is_empty() {
            return;
        }
        let mut evicted = Vec::new();
        let mut ix = 0;
        while ix < self.cache.len() {
            if root_affected(&self.cache[ix].root, affected) {
                evicted.push(self.cache.remove(ix));
            } else {
                ix += 1;
            }
        }
        drop_in_background(evicted, cx);
        self.compare_folder_changed(|root| root_affected(root, affected), cx);

        let in_view = self
            .scan_root
            .as_deref()
            .is_some_and(|root| root_affected(root, affected));
        if !in_view {
            return;
        }
        if !deleted.is_empty()
            && let Some(root) = self.scan_root.as_deref()
        {
            for path in deleted {
                if path == root || path.starts_with(root) {
                    self.pending_verified_deletes.push(path.clone());
                }
            }
            self.pending_verified_deletes.sort();
            self.pending_verified_deletes.dedup();
        }
        self.disk_rev += 1;
        let visible_storage = {
            let s = self.state.read(cx);
            s.stage_view() == crate::StageView::Folder && s.folder_layout() == FolderLayout::Storage
        };
        if visible_storage {
            self.covered_mutation_rev = Some(mutation_rev);
            self.rescan(cx);
        } else {
            self.stale = true;
        }
    }

    pub(crate) fn clear_verified_deletes(&mut self, restored: &[PathBuf], cx: &mut Context<Self>) {
        if restored.is_empty() || self.pending_verified_deletes.is_empty() {
            return;
        }
        let before = self.pending_verified_deletes.len();
        self.pending_verified_deletes
            .retain(|p| !restored.iter().any(|r| p == r || p.starts_with(r)));
        if self.pending_verified_deletes.len() != before {
            let deleted_rev = self.state.read(cx).deleted_rev();
            self.apply_optimistic_deletions(deleted_rev, cx);
        }
    }

    pub(crate) fn rescan_all_for_mutation(&mut self, mutation_rev: u64, cx: &mut Context<Self>) {
        let evicted = std::mem::take(&mut self.cache);
        drop_in_background(evicted, cx);
        self.compare_folder_changed(|_| true, cx);
        if self.scan_root.is_none() {
            return;
        }
        self.disk_rev += 1;
        let visible_storage = {
            let s = self.state.read(cx);
            s.stage_view() == crate::StageView::Folder && s.folder_layout() == FolderLayout::Storage
        };
        if visible_storage {
            self.covered_mutation_rev = Some(mutation_rev);
            self.rescan(cx);
        } else {
            self.stale = true;
        }
    }

    fn handle_library_change(&mut self, event: &LibraryChange, cx: &mut Context<Self>) {
        match event {
            LibraryChange::Removed(path) | LibraryChange::Unavailable(path) => {
                self.forget_cached(path, cx);
                if self.scan_root.as_deref() == Some(path.as_path()) {
                    self.stop_scan();
                    self.forget_report(cx);
                    self.scan_root = None;
                    self.covered_mutation_rev = None;
                    self.stale = false;
                    self.last_explorer_target = None;
                    cx.notify();
                }
            }
            LibraryChange::Listed(path) => {
                let (in_view, already_covered, visible_storage) = {
                    let s = self.state.read(cx);
                    let in_view = self.scan_root.as_ref() == Some(path);
                    let listed_rev = s.last_listed_mutation_rev(path);
                    let already_covered = in_view
                        && listed_rev.is_some_and(|rev| {
                            self.covered_mutation_rev
                                .is_some_and(|covered| rev <= covered)
                        });
                    let visible = s.stage_view() == crate::StageView::Folder
                        && s.folder_layout() == FolderLayout::Storage;
                    (in_view, already_covered, visible)
                };
                if already_covered {
                    return;
                }
                self.forget_cached(path, cx);
                if !in_view {
                    return self.compare_folder_changed(|root| root == path, cx);
                }
                self.disk_rev += 1;
                if visible_storage && !self.scan_phase.is_scanning() {
                    self.rescan(cx);
                } else {
                    self.stale = true;
                }
            }
        }
    }

    /// Rescans the active root folder, preserving the drilled-in subfolder if present.
    pub(crate) fn rescan(&mut self, cx: &mut Context<Self>) {
        let Some(root) = self.scan_root.clone() else {
            return;
        };
        self.forget_cached(&root, cx);
        let in_view = self.report().map(|r| r.abs_path(self.selected));
        let target = self.target_path.take().or(in_view);
        self.start_scan(root, target, cx);
    }

    fn cached_report(&self, root: &Path) -> Option<Arc<StorageReport>> {
        self.cache
            .iter()
            .find(|entry| entry.root == root)
            .map(|entry| Arc::clone(&entry.report))
    }

    fn take_cached(&mut self, root: &Path) -> Option<CachedReport> {
        let pos = self.cache.iter().position(|e| e.root == root)?;
        Some(self.cache.remove(pos))
    }

    fn forget_cached(&mut self, root: &Path, cx: &App) {
        if let Some(cached) = self.take_cached(root) {
            drop_in_background(cached, cx);
        }
    }

    fn store_cached(&mut self, report: Arc<StorageReport>, cx: &App) {
        if let Some(root) = self.scan_root.clone() {
            let volume = self.volume;
            let cached = CachedReport {
                root,
                report,
                volume,
            };
            self.cache_report(cached, cx);
        }
    }

    fn cache_report(&mut self, cached: CachedReport, cx: &App) {
        self.forget_cached(&cached.root, cx);
        self.cache.push(cached);
        let sizes: Vec<usize> = self.cache.iter().map(|e| e.report.node_count()).collect();
        let evicted: Vec<_> = self.cache.drain(..oldest_to_evict(&sizes)).collect();
        drop_in_background(evicted, cx);
    }

    fn start_scan(&mut self, root: PathBuf, target_path: Option<PathBuf>, cx: &mut Context<Self>) {
        self.cancel.store(true, Ordering::Relaxed);
        let same_root = self.scan_root.as_deref() == Some(root.as_path());
        if !same_root {
            // Never display the previous folder's charts under a new folder title.
            self.forget_report(cx);
            self.covered_mutation_rev = None;
        }
        let cancel = Arc::new(AtomicBool::new(false));
        let progress = Arc::new(AtomicU64::new(0));
        let (tx, rx) = mpsc::unbounded::<ScanMessage>();
        self.cancel = Arc::clone(&cancel);
        self.progress = Arc::clone(&progress);
        self.live_progress = StorageProgress::default();
        self.scan_id += 1;
        let scan_id = self.scan_id;
        self.stale = false;
        self.root_label = file_name(&root);
        self.scan_root = Some(root.clone());
        self.target_path = target_path;
        self.scan_phase = if self.holds_complete_report() {
            ScanPhase::Refreshing
        } else {
            ScanPhase::Initial
        };
        self.error = None;

        let worker_cancel = Arc::clone(&cancel);
        let worker_progress = Arc::clone(&progress);
        self.scan_task = Some(cx.spawn(async move |this, cx| {
            let outcome = cx
                .background_spawn(async move {
                    let volume = VolumeInfo::query(&root);
                    let _sent = tx.unbounded_send(ScanMessage::Volume(volume));
                    let report = scan_storage_progressive(
                        &root,
                        &worker_cancel,
                        Some(&worker_progress),
                        |snapshot, stats| {
                            let _sent =
                                tx.unbounded_send(ScanMessage::Snapshot(Box::new(snapshot), stats));
                        },
                    );
                    (volume, report)
                })
                .await;
            let _alive = this.update(cx, |this, cx| {
                this.finish_scan(scan_id, outcome.0, outcome.1, cx);
            });
        }));

        self.stream_task = Some(Self::spawn_stream_task(scan_id, rx, cx));
        self.progress_task = Some(Self::spawn_progress_task(scan_id, progress, cx));
        cx.notify();
    }

    fn finish_scan(
        &mut self,
        scan_id: u64,
        volume: Option<VolumeInfo>,
        report: Result<StorageReport, explorer::ScanError>,
        cx: &mut Context<Self>,
    ) {
        if self.scan_id != scan_id {
            return;
        }
        self.scan_phase = ScanPhase::Idle;
        self.stream_task = None;
        self.progress_task = None;
        self.volume = volume;
        match report {
            Ok(report) => {
                self.pending_verified_deletes.clear();
                let report = Arc::new(report);
                self.report_from_source(Arc::clone(&report), true, cx);
                self.error = None;
                if self.stale {
                    self.rescan(cx);
                } else {
                    self.store_cached(report, cx);
                }
            }
            Err(explorer::ScanError::Cancelled) => {}
            Err(err) => {
                self.error = Some(err.to_string().into());
            }
        }
        cx.notify();
    }

    fn snapshot_arrived(
        &mut self,
        snapshot: StorageReport,
        stats: StorageProgress,
        cx: &mut Context<Self>,
    ) {
        self.live_progress = stats;
        // Once live snapshots flow, stop the initial counter ticker.
        self.progress_task = None;
        if self.scan_phase == ScanPhase::Refreshing {
            drop_in_background(snapshot, cx);
        } else {
            self.report_from_source(Arc::new(snapshot), false, cx);
        }
    }

    fn report_arrived(
        &mut self,
        report: Arc<StorageReport>,
        complete: bool,
        cx: &mut Context<Self>,
    ) {
        let skipped = self.arrived.replace(Arrived { report, complete });
        drop_in_background(skipped, cx);
        self.reslice(cx);
    }

    fn report(&self) -> Option<&Arc<StorageReport>> {
        self.shown.as_ref().map(|shown| &shown.report)
    }

    fn waits_to_sort(&self) -> bool {
        let whole = self.shown.as_ref().is_some_and(|shown| shown.complete);
        self.bucket_filter.is_some() && !whole
    }

    fn holds_complete_report(&self) -> bool {
        match (&self.arrived, &self.shown) {
            (Some(arrived), _) => arrived.complete,
            (None, Some(shown)) => shown.complete,
            (None, None) => false,
        }
    }

    /// Works out what the filter leaves of the newest report, then shows the
    /// two together. One at a time: what changes meanwhile is next.
    fn reslice(&mut self, cx: &mut Context<Self>) {
        let (report, complete) = match (&self.arrived, &self.shown) {
            (Some(arrived), _) => (Arc::clone(&arrived.report), arrived.complete),
            (None, Some(shown)) => (Arc::clone(&shown.report), shown.complete),
            (None, None) => return,
        };
        let filter = self.active_filter();
        let reads_every_node = filter.kind != KindFilter::All || !filter.query.is_empty();
        if reads_every_node && self.slicing.is_some() {
            return;
        }
        let slice = move || Shown {
            slice: Arc::new(report.slice(&filter)),
            report,
            filter,
            complete,
        };
        if !reads_every_node {
            self.slicing = None;
            return self.show(slice(), cx);
        }
        self.slicing = Some(cx.spawn(async move |this, cx| {
            let sliced = cx.background_spawn(async move { slice() }).await;
            let _alive = this.update(cx, |this, cx| {
                this.slicing = None;
                this.sliced(sliced, cx);
            });
        }));
    }

    fn sliced(&mut self, sliced: Shown, cx: &mut Context<Self>) {
        if sliced.filter != self.active_filter() {
            drop_in_background(sliced, cx);
            return self.reslice(cx);
        }
        self.show(sliced, cx);
        if self.arrived.is_some() {
            self.reslice(cx);
        }
    }

    /// Shows `next`, with what was selected, pointed at and focused found in
    /// it by path: every report numbers its nodes afresh.
    fn show(&mut self, next: Shown, cx: &mut Context<Self>) {
        let is_next = |report: &Arc<StorageReport>| Arc::ptr_eq(report, &next.report);
        if self.arrived.as_ref().is_some_and(|a| is_next(&a.report)) {
            self.arrived = None;
        }
        let mut focused = self.focused_row();
        if !self.report().is_some_and(is_next) {
            let was = self.report();
            let find = |id| same_node(was?, id, &next.report);
            let hovered = self.hovered.and_then(find);
            if let Some(Row::Node(id)) = focused {
                focused = find(id).map(Row::Node);
            }
            let in_view = was.map(|was| was.abs_path(self.selected));
            let mut wanted = self.target_path.iter().chain(&in_view);
            self.selected = wanted
                .find_map(|path| {
                    path.ancestors()
                        .find_map(|ancestor| next.report.node_for_abs(ancestor))
                })
                .unwrap_or(StorageId::ROOT);
            self.hovered = hovered;
            if next.complete {
                self.target_path = None;
            }
        }
        drop_in_background(self.shown.replace(next), cx);
        self.times_shown += 1;
        self.focus_row(focused.as_ref());
        cx.notify();
    }

    /// Push-driven snapshot receiver: wakes immediately when a volume reading or
    /// progressive snapshot arrives and coalesces any queued snapshots to the latest.
    fn spawn_stream_task(
        scan_id: u64,
        mut rx: mpsc::UnboundedReceiver<ScanMessage>,
        cx: &mut Context<Self>,
    ) -> Task<()> {
        cx.spawn(async move |this, cx| {
            while let Some(first) = rx.next().await {
                let mut latest_vol: Option<Option<VolumeInfo>> = None;
                let mut latest_snap: Option<(Box<StorageReport>, StorageProgress)> = None;
                let mut skipped = Vec::new();
                let mut absorb = |msg: ScanMessage| match msg {
                    ScanMessage::Volume(vol) => latest_vol = Some(vol),
                    ScanMessage::Snapshot(report, stats) => {
                        skipped.extend(latest_snap.replace((report, stats)));
                    }
                };
                absorb(first);
                while let Ok(next) = rx.try_recv() {
                    absorb(next);
                }
                let alive = this.update(cx, |this, cx| {
                    drop_in_background(skipped, cx);
                    if this.scan_id != scan_id || !this.scan_phase.is_scanning() {
                        return false;
                    }
                    let mut changed = false;
                    if let Some(vol) = latest_vol
                        && this.volume.is_none()
                        && vol.is_some()
                    {
                        this.volume = vol;
                        changed = true;
                    }
                    if let Some((snapshot, stats)) = latest_snap {
                        this.snapshot_arrived(*snapshot, stats, cx);
                        changed = true;
                    }
                    if changed {
                        cx.notify();
                    }
                    true
                });
                if !matches!(alive, Ok(true)) {
                    break;
                }
            }
        })
    }

    /// Lightweight counter refresh solely while waiting for the very first snapshot.
    fn spawn_progress_task(
        scan_id: u64,
        progress: Arc<AtomicU64>,
        cx: &mut Context<Self>,
    ) -> Task<()> {
        cx.spawn(async move |this, cx| {
            let mut last = 0_u64;
            loop {
                cx.background_executor().timer(INITIAL_PROGRESS_TICK).await;
                let alive = this.update(cx, |this, cx| {
                    if this.scan_id != scan_id
                        || !this.scan_phase.is_scanning()
                        || this.shown.is_some()
                    {
                        return false;
                    }
                    let seen = progress.load(Ordering::Relaxed);
                    if seen != last {
                        last = seen;
                        this.live_progress.items_seen = seen;
                        cx.notify();
                    }
                    true
                });
                if !matches!(alive, Ok(true)) {
                    break;
                }
            }
        })
    }

    fn indexed_files(&self, cx: &App) -> Option<IndexedFiles> {
        let root = self.scan_root.as_ref()?;
        let in_view = self.report().map(|r| r.abs_path(self.selected));
        let scope = in_view.unwrap_or_else(|| root.clone());
        Some(self.indexed_files_in(root, scope, cx))
    }

    fn indexed_files_in(&self, root: &Path, scope: PathBuf, cx: &App) -> IndexedFiles {
        let state = self.state.read(cx);
        IndexedFiles {
            root: root.to_owned(),
            scope,
            bucket: self.bucket_filter,
            kind: state.kind(),
            query: state.query().to_owned(),
            profile: self.search_profile,
            index_rev: self.index_rev,
            sorted_by: self.bucket_filter.map(|_| self.times_shown),
        }
    }

    fn search_index<T: Send + 'static>(
        &self,
        find: impl FnOnce(Option<&Path>, &AtomicBool) -> T + Send + 'static,
        found: impl FnOnce(&mut Self, T, &mut Context<Self>) + 'static,
        cx: &Context<Self>,
    ) -> Load {
        let store = self.search_store.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = Arc::clone(&stop);
        let task = cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move { find(store.as_deref(), &stopped) })
                .await;
            this.update(cx, |this, cx| {
                found(this, result, cx);
                cx.notify();
            })
        });
        Load { _task: task, stop }
    }

    fn load_tab(&mut self, cx: &mut Context<Self>) {
        match self.tab {
            StorageTab::Duplicates => self.ensure_duplicates_loaded(cx),
            StorageTab::Compare if self.other_roots(cx).is_empty() => {
                self.tab = StorageTab::Charts;
            }
            StorageTab::Compare => self.ensure_compare_loaded(cx),
            StorageTab::Charts | StorageTab::Extensions | StorageTab::TopFiles => {}
        }
    }

    fn active_filter(&self) -> StorageFilter {
        StorageFilter {
            bucket: self.bucket_filter,
            ..self.last_filter.clone()
        }
    }

    fn toggle_bucket_filter(&mut self, bucket: HiddenBucket, cx: &mut Context<Self>) {
        self.bucket_filter = if self.bucket_filter == Some(bucket) {
            None
        } else {
            Some(bucket)
        };
        self.last_filter.bucket = self.bucket_filter;
        self.filter_changed(cx);
    }

    fn filter_changed(&mut self, cx: &mut Context<Self>) {
        self.focused_index = None;
        self.hovered_row = None;
        self.hovered = None;
        self.reslice(cx);
        cx.notify();
    }

    fn set_metric(&mut self, metric: SizeMetric, cx: &mut Context<Self>) {
        let focused = self.focused_row();
        self.metric = metric;
        self.focus_row(focused.as_ref());
        cx.notify();
    }

    fn clear_all_filters(&mut self, cx: &mut Context<Self>) {
        self.bucket_filter = None;
        self.last_filter = StorageFilter::default();
        self.filter_changed(cx);
        self.state.update(cx, AppState::clear_filter);
    }

    fn filter_by_extension(&mut self, ext: &str, cx: &mut Context<Self>) {
        if ext.is_empty() {
            return;
        }
        let query = format!(".{ext}");
        self.state
            .update(cx, |s, cx| s.set_query_external(&query, cx));
    }

    // Keyboard navigation & focus

    /// Tab or shift-Tab brought keyboard focus to Storage: show the focus ring.
    pub(crate) fn key_pressed(&mut self, cx: &mut Context<Self>) {
        self.keyboard_ring = true;
        if self.focused_index.is_none() {
            self.focused_index = Some(0);
            self.sync_hover_to_focus();
        }
        cx.notify();
    }

    /// Whether the folder's breakdown is on screen, for the keys to act on:
    /// By Topic draws topics in its place.
    fn shows_breakdown(&self) -> bool {
        self.tab == StorageTab::Charts
            && !(self.chart_mode == ChartMode::Treemap
                && self.treemap_grouping == TreemapGrouping::ByTopic)
    }

    fn reads_index(&self) -> bool {
        match self.tab {
            StorageTab::Duplicates | StorageTab::Compare => true,
            StorageTab::Charts => !self.shows_breakdown(),
            StorageTab::Extensions | StorageTab::TopFiles => false,
        }
    }

    fn rows(&self) -> Vec<Row> {
        let Some(shown) = &self.shown else {
            return Vec::new();
        };
        let (report, filter) = (&*shown.report, &shown.filter);
        match self.tab {
            StorageTab::Charts if self.shows_breakdown() => shown
                .slice
                .children_sorted(report, self.selected, self.metric)
                .into_iter()
                .map(Row::Node)
                .collect(),
            StorageTab::Extensions => {
                tables::sorted_extensions(report, filter, self.metric, self.ext_sort)
                    .into_iter()
                    .map(|row| Row::Extension(row.ext))
                    .collect()
            }
            StorageTab::TopFiles => {
                tables::sorted_top_files(report, filter, self.metric, self.top_sort)
                    .iter()
                    .map(|file| Row::File(report.top_file_path(file)))
                    .collect()
            }
            StorageTab::Duplicates => {
                let groups = self.duplicates.groups.iter();
                groups
                    .map(|group| Row::File(group.keeper.path.clone()))
                    .collect()
            }
            StorageTab::Charts | StorageTab::Compare => Vec::new(),
        }
    }

    fn focused_row(&self) -> Option<Row> {
        let ix = self.focused_index?;
        self.rows().into_iter().nth(ix)
    }

    fn focus_row(&mut self, row: Option<&Row>) {
        self.focused_index = row.and_then(|row| self.rows().iter().position(|r| r == row));
    }

    /// Path acted on by `Reveal` (`⌘⇧R`) and `Copy Path` (`⌘⌥C`) while Storage holds focus.
    pub(crate) fn current_dir(&self) -> Option<PathBuf> {
        let report = self.report()?;
        Some(report.abs_path(self.selected))
    }

    pub(crate) fn pointed_path(&self) -> Option<PathBuf> {
        let report = self.report()?;
        if self.tab == StorageTab::Duplicates {
            let group = self.duplicates.groups.get(self.duplicates.selected_group);
            return group.map(|group| group.keeper.path.clone());
        }
        Some(match self.focused_row() {
            Some(Row::Node(id)) => report.abs_path(id),
            Some(Row::File(path)) => path,
            Some(Row::Extension(_)) | None => report.abs_path(self.selected),
        })
    }

    pub(crate) fn move_focus(&mut self, motion: Motion, cx: &mut Context<Self>) {
        if self.shown.is_none() {
            return;
        }
        let rows = self.rows();
        let len = rows.len();
        if len == 0 {
            self.focused_index = None;
            return;
        }
        let next = match (motion, self.focused_index) {
            (Motion::First, _) | (Motion::Down(_), None) => 0,
            (Motion::Last, _) | (Motion::Up(_), None) => len - 1,
            (Motion::Up(n), Some(cur)) => cur.saturating_sub(n),
            (Motion::Down(n), Some(cur)) => cur.saturating_add(n).min(len - 1),
        };
        self.focused_index = Some(next);
        self.keyboard_ring = true;
        match self.tab {
            StorageTab::Charts => {
                self.breakdown_scroll
                    .scroll_to_item(next, ScrollStrategy::Nearest);
                if self.shows_breakdown() {
                    self.hovered = match rows.get(next) {
                        Some(Row::Node(id)) => Some(*id),
                        _ => None,
                    };
                }
            }
            StorageTab::Extensions => {
                self.ext_scroll
                    .scroll_to_item(next, ScrollStrategy::Nearest);
            }
            StorageTab::TopFiles => {
                self.top_files_scroll
                    .scroll_to_item(next, ScrollStrategy::Nearest);
            }
            StorageTab::Duplicates => {
                self.duplicates.selected_group = next;
                self.duplicates.selected_candidate = 1;
                self.duplicates
                    .scroll
                    .scroll_to_item(next, ScrollStrategy::Nearest);
            }
            StorageTab::Compare => {}
        }
        cx.notify();
    }

    pub(crate) fn open_focused(&mut self, cx: &mut Context<Self>) {
        match self.focused_row() {
            Some(Row::Node(id)) => {
                let Some(report) = self.report() else {
                    return;
                };
                let (kind, abs) = (report.node(id).kind, report.abs_path(id));
                self.select_node(kind, &abs, cx);
            }
            Some(Row::Extension(ext)) => self.filter_by_extension(&ext, cx),
            Some(Row::File(path)) => self.open_file(&path, cx),
            None => {}
        }
    }

    pub(crate) fn go_parent(&mut self, cx: &mut Context<Self>) {
        let Some(report) = self.report() else {
            return;
        };
        if let Some(parent_id) = report.node(self.selected).parent {
            let abs = report.abs_path(parent_id);
            self.select_node(StorageKind::Dir, &abs, cx);
        }
    }

    pub(crate) fn set_tab_from_arg(
        &mut self,
        tab: crate::commands::params::StorageTabArg,
        cx: &mut Context<Self>,
    ) {
        use crate::commands::params::StorageTabArg;
        let tab = match tab {
            StorageTabArg::Charts => StorageTab::Charts,
            StorageTabArg::Extensions => StorageTab::Extensions,
            StorageTabArg::TopFiles => StorageTab::TopFiles,
            StorageTabArg::Duplicates => StorageTab::Duplicates,
            StorageTabArg::Compare => StorageTab::Compare,
        };
        self.show_tab(tab, cx);
    }

    fn show_tab(&mut self, tab: StorageTab, cx: &mut Context<Self>) {
        if tab != StorageTab::Duplicates {
            self.duplicates.stop_thumbs_except(&[]);
        }
        self.tab = tab;
        self.focused_index = None;
        self.hovered_row = None;
        cx.notify();
    }

    pub(crate) fn set_chart_from_arg(
        &mut self,
        chart: crate::commands::params::StorageChartArg,
        cx: &mut Context<Self>,
    ) {
        use crate::commands::params::StorageChartArg;
        self.chart_mode = match chart {
            StorageChartArg::Treemap => ChartMode::Treemap,
            StorageChartArg::Pie => ChartMode::Pie,
            StorageChartArg::Bar => ChartMode::Bar,
        };
        self.show_tab(StorageTab::Charts, cx);
    }

    fn sync_hover_to_focus(&mut self) {
        if !self.shows_breakdown() {
            return;
        }
        self.hovered = match self.focused_row() {
            Some(Row::Node(id)) => Some(id),
            _ => None,
        };
    }

    /// Goes into the folder at `abs`, or opens the file. By path: what was
    /// clicked may have been drawn from an earlier report of the same scan.
    fn select_node(&mut self, kind: StorageKind, abs: &Path, cx: &mut Context<Self>) {
        match kind {
            StorageKind::Dir => {
                let found = self.report().and_then(|r| r.node_for_abs(abs));
                let Some(id) = found else {
                    return;
                };
                self.selected = id;
                self.hovered = None;
                self.focused_index = None;
                self.target_path = Some(abs.to_owned());
                self.breakdown_scroll.scroll_to_item(0, ScrollStrategy::Top);
                cx.notify();
            }
            StorageKind::File => self.open_file(abs, cx),
            StorageKind::FileGroup | StorageKind::Unreadable => {}
        }
    }

    fn jump_breakdown_tail(&mut self, index: usize, cx: &mut Context<Self>) {
        self.focused_index = Some(index);
        self.keyboard_ring = true;
        self.breakdown_scroll
            .scroll_to_item(index, ScrollStrategy::Top);
        self.sync_hover_to_focus();
        cx.notify();
    }

    fn open_file(&mut self, abs: &Path, cx: &mut Context<Self>) {
        self.state.update(cx, |state, cx| {
            state.open_search_hit(abs, None, None, None, false, cx);
        });
    }

    /// The pointer came over the node, or left it. An id from an earlier
    /// report, as a tile not yet redrawn gives, may be past this one's.
    fn set_hover(&mut self, id: StorageId, entered: bool, cx: &mut Context<Self>) {
        let known = |report: &Arc<StorageReport>| id.index() < report.node_count();
        let entered = entered && self.report().is_some_and(known);
        if point(&mut self.hovered, id, entered) {
            cx.notify();
        }
    }

    fn set_row_hover(&mut self, ix: usize, entered: bool, cx: &mut Context<Self>) {
        if point(&mut self.hovered_row, ix, entered) {
            cx.notify();
        }
    }

    fn is_waiting_for_a_report(&self) -> bool {
        self.shown.is_none() && (self.scan_phase.is_scanning() || self.slicing.is_some())
    }

    fn toolbar_count(&self) -> String {
        let seen = self
            .live_progress
            .items_seen
            .max(self.progress.load(Ordering::Relaxed));
        if self.is_waiting_for_a_report() {
            return scanning_label(seen, self.live_progress.size.get(self.metric));
        }
        if let Some(report) = self.report() {
            let node = report.node(self.selected);
            let held = format!(
                "{} · {}",
                counted(node.files, "file"),
                counted(node.folders, "folder")
            );
            if let Some(delete_activity) = &self.last_delete_activity {
                return format!("{held} · {delete_activity}");
            }
            if self.scan_phase.is_scanning() {
                let verb = if self.scan_phase == ScanPhase::Refreshing {
                    if seen > 0 {
                        format!(
                            "Refreshing {} items…",
                            grouped(usize::try_from(seen).unwrap_or(usize::MAX))
                        )
                    } else {
                        "Refreshing…".to_owned()
                    }
                } else {
                    scanning_label(seen, self.live_progress.size.get(self.metric))
                };
                return format!("{held} · {verb}");
            }
            return held;
        }
        "Storage".into()
    }

    // Rendering

    fn render_controls(
        &self,
        report: &Arc<StorageReport>,
        slice: &StorageSlice,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let theme = cx.theme();
        let metric = self.metric;
        let filter = self.active_filter();
        let breadcrumbs = self.render_breadcrumbs(report, cx);
        let filter_pill =
            (!filter.is_empty()).then(|| self.render_filter_pill(&filter, report, slice, cx));

        let metric_toggle = ButtonGroup::new("storage-metric")
            .xsmall()
            .compact()
            .child(
                Button::new("metric-allocated")
                    .label("Allocated")
                    .selected(metric == SizeMetric::Allocated)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.set_metric(SizeMetric::Allocated, cx);
                    })),
            )
            .child(
                Button::new("metric-logical")
                    .label("Logical")
                    .selected(metric == SizeMetric::Logical)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.set_metric(SizeMetric::Logical, cx);
                    })),
            );

        let refresh_btn = Button::new("storage-refresh")
            .ghost()
            .xsmall()
            .icon(Icon::new(IconName::RefreshCw).size_3p5())
            .tooltip("Rescan Storage")
            .accessibility_label("Rescan Storage")
            .on_click(cx.listener(|this, _, _, cx| this.rescan(cx)));

        h_flex()
            .flex_shrink_0()
            .h_9()
            .w_full()
            .px_3()
            .gap_2()
            .items_center()
            .border_b_1()
            .border_color(theme.border.opacity(0.6))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .overflow_hidden()
                    .child(breadcrumbs),
            )
            .children(filter_pill)
            .child(metric_toggle)
            .child(refresh_btn)
    }

    fn render_filter_pill(
        &self,
        filter: &StorageFilter,
        report: &StorageReport,
        slice: &StorageSlice,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let theme = cx.theme();
        let mut parts: Vec<String> = Vec::new();
        if let Some(bucket) = filter.bucket {
            parts.push(match bucket {
                HiddenBucket::Visible => "Visible".into(),
                HiddenBucket::Ignored => "Ignored".into(),
                HiddenBucket::Git => ".git".into(),
                HiddenBucket::Dotfile => "Dotfiles".into(),
            });
        }
        if filter.kind != KindFilter::All {
            parts.push(match filter.kind {
                KindFilter::All => String::new(),
                KindFilter::Images => "Images".into(),
                KindFilter::Audio => "Audio".into(),
                KindFilter::Video => "Video".into(),
                KindFilter::Text => "Text".into(),
            });
        }
        let raw_query = self.state.read(cx).query().trim();
        if !raw_query.is_empty() {
            parts.push(format!("\"{raw_query}\""));
        }
        if self
            .shown
            .as_ref()
            .is_some_and(|shown| shown.filter == *filter)
        {
            let matched_bytes = slice.size(report, self.selected).get(self.metric);
            parts.push(format_size(matched_bytes));
        }
        let summary = parts.join(" · ");

        h_flex()
            .id("storage-active-filter")
            .test_support()
            .role(Role::Status)
            .aria_label(summary.clone())
            .flex_shrink_0()
            .h_6()
            .pl_2()
            .pr_0p5()
            .gap_1()
            .items_center()
            .rounded_sm()
            .border_1()
            .border_color(theme.border)
            .bg(theme.muted)
            .text_xs()
            .child(
                div()
                    .font_features(TABULAR_FIGURES.clone())
                    .text_color(theme.foreground)
                    .child(summary),
            )
            .child(
                Button::new("storage-clear-filter")
                    .ghost()
                    .xsmall()
                    .compact()
                    .icon(Icon::new(Icons::Close).size_3())
                    .tooltip("Clear filter")
                    .accessibility_label("Clear filter")
                    .on_click(cx.listener(|this, _, _, cx| this.clear_all_filters(cx))),
            )
    }

    fn render_breadcrumbs(
        &self,
        report: &Arc<StorageReport>,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let ancestors = report.ancestors(self.selected);
        let parent_id = report.node(self.selected).parent;
        let report_clone = Arc::clone(report);
        let state_entity = self.state.clone();
        let entity = cx.weak_entity();

        div()
            .size_full()
            .min_w_0()
            .child(container_query(move |size, _, cx| {
                render_breadcrumbs_row(
                    &report_clone,
                    &ancestors,
                    parent_id,
                    size.width.as_f32(),
                    &state_entity,
                    &entity,
                    cx,
                )
            }))
    }

    fn render_summary(
        &self,
        report: &StorageReport,
        slice: &StorageSlice,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let theme = cx.theme();
        let palette = StoragePalette::of(cx);
        let size = slice.size(report, self.selected);
        let buckets = slice.buckets(report, self.selected);
        let bucket_total = buckets.total().get(self.metric);
        let root_allocated = report.node(StorageId::ROOT).size.allocated;
        let hidden = buckets.hidden().get(self.metric);

        let metrics = h_flex()
            .w_full()
            .gap_4()
            .flex_wrap()
            .items_center()
            .child(stat_chip(
                "Allocated",
                format_size(size.allocated),
                self.metric == SizeMetric::Allocated,
                theme.foreground,
                theme.muted_foreground,
            ))
            .child(stat_chip(
                "Logical",
                format_size(size.logical),
                self.metric == SizeMetric::Logical,
                theme.foreground,
                theme.muted_foreground,
            ))
            .child(stat_chip(
                "Hidden",
                format!(
                    "{} ({})",
                    format_size(hidden),
                    fmt_pct(hidden, bucket_total)
                ),
                false,
                if hidden > 0 {
                    palette.ignored_text
                } else {
                    theme.muted_foreground
                },
                theme.muted_foreground,
            ))
            .when(report.unreadable_count() > 0, |row| {
                row.child(stat_chip(
                    "Unreadable",
                    grouped(usize::try_from(report.unreadable_count()).unwrap_or(usize::MAX)),
                    false,
                    theme.warning,
                    theme.muted_foreground,
                ))
            });

        let folder_bar = self.render_folder_bar(buckets, self.metric, bucket_total, &palette, cx);
        let volume_strip = self
            .volume
            .map(|vol| render_volume_strip(vol, root_allocated, &palette, cx));

        v_flex()
            .flex_shrink_0()
            .w_full()
            .px_3()
            .py_2()
            .gap_2()
            .border_b_1()
            .border_color(theme.border.opacity(0.6))
            .bg(theme
                .sidebar
                .opacity(if theme.is_dark() { 0.35 } else { 0.45 }))
            .child(metrics)
            .child(folder_bar)
            .children(volume_strip)
    }

    fn render_folder_bar(
        &self,
        buckets: explorer::StorageBuckets,
        metric: SizeMetric,
        total: u64,
        palette: &StoragePalette,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let visible = buckets.visible.get(metric);
        let ignored = buckets.ignored.get(metric);
        let git = buckets.git.get(metric);
        let dotfile = buckets.dotfile.get(metric);
        let active_bucket = self.bucket_filter;

        let seg_alpha = |bucket: HiddenBucket| {
            if active_bucket.is_none_or(|b| b == bucket) {
                1.0
            } else {
                0.22
            }
        };

        v_flex()
            .w_full()
            .gap_1()
            .child(
                h_flex()
                    .w_full()
                    .h_2()
                    .rounded_sm()
                    .overflow_hidden()
                    .bg(cx.theme().muted)
                    .children([
                        segment(
                            visible,
                            total,
                            palette.visible.opacity(seg_alpha(HiddenBucket::Visible)),
                        ),
                        segment(
                            ignored,
                            total,
                            palette.ignored.opacity(seg_alpha(HiddenBucket::Ignored)),
                        ),
                        segment(
                            git,
                            total,
                            palette.git.opacity(seg_alpha(HiddenBucket::Git)),
                        ),
                        segment(
                            dotfile,
                            total,
                            palette.dotfile.opacity(seg_alpha(HiddenBucket::Dotfile)),
                        ),
                    ]),
            )
            .child(
                h_flex()
                    .w_full()
                    .gap_2()
                    .flex_wrap()
                    .items_center()
                    .text_xs()
                    .child(self.bucket_toggle_chip(
                        "storage-bucket-visible",
                        "Visible",
                        visible,
                        total,
                        HiddenBucket::Visible,
                        palette,
                        cx,
                    ))
                    .child(self.bucket_toggle_chip(
                        "storage-bucket-ignored",
                        "Ignored",
                        ignored,
                        total,
                        HiddenBucket::Ignored,
                        palette,
                        cx,
                    ))
                    .child(self.bucket_toggle_chip(
                        "storage-bucket-git",
                        ".git",
                        git,
                        total,
                        HiddenBucket::Git,
                        palette,
                        cx,
                    ))
                    .child(self.bucket_toggle_chip(
                        "storage-bucket-dotfile",
                        "Dotfiles",
                        dotfile,
                        total,
                        HiddenBucket::Dotfile,
                        palette,
                        cx,
                    )),
            )
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "renders one interactive visibility-bucket filter chip"
    )]
    fn bucket_toggle_chip(
        &self,
        id: &'static str,
        label: &'static str,
        bytes: u64,
        total: u64,
        bucket: HiddenBucket,
        palette: &StoragePalette,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let theme = cx.theme();
        let color = palette.bucket_color(bucket);
        let selected = self.bucket_filter == Some(bucket);
        let dimmed = self.bucket_filter.is_some() && !selected;
        h_flex()
            .id(id)
            .test_support()
            .role(Role::Button)
            .aria_label(format!("Filter {label}"))
            .px_1p5()
            .py(px(1.))
            .gap_1()
            .items_center()
            .rounded_sm()
            .border_1()
            .border_color(if selected {
                color.opacity(0.65)
            } else {
                gpui_kit::transparent_black()
            })
            .when(selected, |chip| {
                chip.bg(color.opacity(if theme.is_dark() { 0.18 } else { 0.10 }))
            })
            .when(dimmed, |chip| chip.opacity(0.55))
            .cursor_pointer()
            .hover(|s| s.bg(theme.muted))
            .on_click(cx.listener(move |this, _, _, cx| this.toggle_bucket_filter(bucket, cx)))
            .child(div().size_2().rounded_xs().bg(color))
            .child(div().text_color(theme.muted_foreground).child(label))
            .child(
                div()
                    .font_features(TABULAR_FIGURES.clone())
                    .text_color(theme.foreground)
                    .child(format!(
                        "{} ({})",
                        format_size(bytes),
                        fmt_pct(bytes, total)
                    )),
            )
    }

    fn render_tabs(&self, cx: &Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let can_compare = !self.other_roots(cx).is_empty();
        let tab_ix = match self.tab {
            StorageTab::Extensions => 1,
            StorageTab::TopFiles => 2,
            StorageTab::Duplicates => 3,
            StorageTab::Compare => 4,
            StorageTab::Charts => 0,
        };
        let mut bar = TabBar::new("storage-tabs")
            .segmented()
            .xsmall()
            .selected_index(tab_ix)
            .on_click(cx.listener(|this, ix: &usize, _, cx| {
                let tab = match *ix {
                    1 => StorageTab::Extensions,
                    2 => StorageTab::TopFiles,
                    3 => StorageTab::Duplicates,
                    4 => StorageTab::Compare,
                    _ => StorageTab::Charts,
                };
                this.show_tab(tab, cx);
            }))
            .child(Tab::new().label("Charts"))
            .child(Tab::new().label("Extensions"))
            .child(Tab::new().label("Top Files"))
            .child(Tab::new().label("Duplicates"));
        if can_compare {
            bar = bar.child(Tab::new().label("Compare"));
        }
        let tabs = div().id("storage-tabs-wrap").test_support().child(bar);

        let chart_controls =
            (self.tab == StorageTab::Charts).then(|| self.render_chart_controls(cx));
        let dup_controls =
            (self.tab == StorageTab::Duplicates).then(|| self.render_duplicates_controls(cx));
        let compare_controls =
            (self.tab == StorageTab::Compare).then(|| self.render_compare_controls(cx));

        h_flex()
            .flex_shrink_0()
            .h_9()
            .w_full()
            .px_3()
            .gap_2()
            .items_center()
            .justify_between()
            .border_b_1()
            .border_color(theme.border.opacity(0.6))
            .child(tabs)
            .children(chart_controls)
            .children(dup_controls)
            .children(compare_controls)
    }

    fn render_chart_controls(&self, cx: &Context<Self>) -> impl IntoElement + use<> {
        h_flex()
            .gap_1p5()
            .items_center()
            .when(self.chart_mode == ChartMode::Treemap, |row| {
                row.child(
                    ButtonGroup::new("storage-treemap-grouping")
                        .xsmall()
                        .compact()
                        .children(
                            [
                                ("treemap-by-folder", "By Folder", TreemapGrouping::ByFolder),
                                ("treemap-by-topic", "By Topic", TreemapGrouping::ByTopic),
                            ]
                            .map(|(id, label, mode)| {
                                Button::new(id)
                                    .label(label)
                                    .selected(self.treemap_grouping == mode)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        if this.treemap_grouping != mode {
                                            this.treemap_grouping = mode;
                                            this.focused_index = None;
                                            cx.notify();
                                        }
                                    }))
                            }),
                        ),
                )
            })
            .when(
                self.chart_mode == ChartMode::Pie && self.volume.is_some(),
                |row| {
                    row.child(
                        Button::new("storage-free-space")
                            .outline()
                            .xsmall()
                            .compact()
                            .label("Free space")
                            .selected(self.show_free_space)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.show_free_space = !this.show_free_space;
                                cx.notify();
                            })),
                    )
                },
            )
            .child(
                ButtonGroup::new("storage-chart-mode")
                    .xsmall()
                    .compact()
                    .children(
                        [
                            (
                                "chart-treemap",
                                "Treemap",
                                Icons::LayoutDashboard,
                                ChartMode::Treemap,
                            ),
                            ("chart-pie", "Pie", Icons::ChartPie, ChartMode::Pie),
                            (
                                "chart-bar",
                                "Bar",
                                Icons::ChartBarDecreasing,
                                ChartMode::Bar,
                            ),
                        ]
                        .map(|(id, label, icon, mode)| {
                            Button::new(id)
                                .icon(icon)
                                .tooltip(label)
                                .accessibility_label(label)
                                .selected(self.chart_mode == mode)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.chart_mode = mode;
                                    cx.notify();
                                }))
                        }),
                    ),
            )
    }

    fn render_body(
        &mut self,
        report: &Arc<StorageReport>,
        slice: &Arc<StorageSlice>,
        filter: &StorageFilter,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let show_ring = self.keyboard_ring && self.stage_focus.is_focused(window);
        let on_clear_filter: charts::ClearFilterFn = {
            let entity = cx.weak_entity();
            Rc::new(move |cx: &mut App| {
                let _alive = entity.update(cx, Self::clear_all_filters);
            })
        };
        match self.tab {
            StorageTab::Charts => {
                self.render_charts_tab(report, slice, show_ring, on_clear_filter, cx)
            }
            StorageTab::Extensions => {
                self.render_extensions_tab(report, filter, show_ring, on_clear_filter, cx)
            }
            StorageTab::TopFiles => {
                self.render_top_files_tab(report, slice, filter, show_ring, on_clear_filter, cx)
            }
            StorageTab::Duplicates => self.render_duplicates_tab(on_clear_filter, window, cx),
            StorageTab::Compare => self.render_compare_tab(on_clear_filter, cx),
        }
    }

    fn render_charts_tab(
        &mut self,
        report: &Arc<StorageReport>,
        slice: &Arc<StorageSlice>,
        show_ring: bool,
        on_clear_filter: charts::ClearFilterFn,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if !self.shows_breakdown() {
            return self.render_topic_treemap_split(report, slice, on_clear_filter, cx);
        }
        let on_select: charts::SelectFn = {
            let entity = cx.weak_entity();
            Rc::new(move |kind, abs: &Path, cx: &mut App| {
                let _alive = entity.update(cx, |this, cx| this.select_node(kind, abs, cx));
            })
        };
        let on_hover: charts::HoverFn = {
            let entity = cx.weak_entity();
            Rc::new(move |id, entered, cx: &mut App| {
                let _alive = entity.update(cx, |this, cx| this.set_hover(id, entered, cx));
            })
        };
        let on_jump_tail: charts::JumpTailFn = {
            let entity = cx.weak_entity();
            Rc::new(move |ix: usize, cx: &mut App| {
                let _alive = entity.update(cx, |this, cx| this.jump_breakdown_tail(ix, cx));
            })
        };
        let children: Arc<[StorageId]> = slice
            .children_sorted(report, self.selected, self.metric)
            .into();
        let viz = match self.chart_mode {
            ChartMode::Treemap => div().size_full().p_2().flex().child(charts::render_treemap(
                self.state.clone(),
                Arc::clone(report),
                Arc::clone(slice),
                Arc::clone(&children),
                self.selected,
                self.metric,
                self.hovered,
                Rc::clone(&on_select),
                Rc::clone(&on_hover),
                on_jump_tail,
                Some(on_clear_filter),
                cx,
            )),
            ChartMode::Pie => div().size_full().p_2().flex().child(charts::render_pie(
                report,
                slice,
                self.selected,
                self.metric,
                self.volume,
                self.show_free_space,
                Some(on_clear_filter),
                cx,
            )),
            ChartMode::Bar => div().size_full().p_2().flex().child(charts::render_bar(
                report,
                slice,
                self.selected,
                self.metric,
                Some(on_clear_filter),
                cx,
            )),
        };
        let breakdown = charts::render_breakdown_list(
            self.state.clone(),
            Arc::clone(report),
            Arc::clone(slice),
            children,
            self.selected,
            self.metric,
            self.hovered,
            self.focused_index,
            show_ring,
            &self.breakdown_scroll,
            on_select,
            on_hover,
            cx,
        );
        let split_body = h_resizable("storage-split")
            .with_state(&self.split)
            .child(
                resizable_panel()
                    .size_range(px(240.)..Pixels::MAX)
                    .child(viz),
            )
            .child(
                resizable_panel()
                    .size(px(320.))
                    .size_range(px(220.)..px(560.))
                    .fixed()
                    .child(breakdown),
            );
        let status = self.render_charts_status_bar(report, slice, cx);
        v_flex()
            .size_full()
            .child(div().flex_1().min_h_0().w_full().child(split_body))
            .child(status)
            .into_any_element()
    }

    fn render_extensions_tab(
        &self,
        report: &StorageReport,
        filter: &StorageFilter,
        show_ring: bool,
        on_clear_filter: charts::ClearFilterFn,
        cx: &Context<Self>,
    ) -> AnyElement {
        let filtered = !filter.is_empty();
        let rows: Arc<[ExtRow]> =
            tables::sorted_extensions(report, filter, self.metric, self.ext_sort).into();
        let total: u64 = if filtered {
            rows.iter().map(|r| r.size.get(self.metric)).sum()
        } else {
            report.node(StorageId::ROOT).size.get(self.metric)
        };
        let on_sort: tables::ExtSortFn = {
            let entity = cx.weak_entity();
            Rc::new(move |key, cx: &mut App| {
                let _alive = entity.update(cx, |this, cx| {
                    this.ext_sort.toggle(key);
                    this.focused_index = None;
                    cx.notify();
                });
            })
        };
        let on_filter_ext: tables::FilterExtFn = {
            let entity = cx.weak_entity();
            Rc::new(move |ext: String, cx: &mut App| {
                let _alive = entity.update(cx, |this, cx| this.filter_by_extension(&ext, cx));
            })
        };
        let on_row_hover: tables::RowHoverFn = {
            let entity = cx.weak_entity();
            Rc::new(move |ix, entered, cx: &mut App| {
                let _alive = entity.update(cx, |this, cx| this.set_row_hover(ix, entered, cx));
            })
        };
        let status = self.render_extensions_status_bar(&rows, total, cx);
        let table = tables::render_extensions(
            self.state.clone(),
            rows,
            total,
            self.metric,
            self.ext_sort,
            filtered,
            self.focused_index,
            show_ring,
            &self.ext_scroll,
            on_sort,
            on_filter_ext,
            on_row_hover,
            Some(on_clear_filter),
            cx,
        );
        v_flex()
            .size_full()
            .child(div().flex_1().min_h_0().w_full().child(table))
            .child(status)
            .into_any_element()
    }

    fn render_top_files_tab(
        &self,
        report: &Arc<StorageReport>,
        slice: &StorageSlice,
        filter: &StorageFilter,
        show_ring: bool,
        on_clear_filter: charts::ClearFilterFn,
        cx: &Context<Self>,
    ) -> AnyElement {
        let filtered = !filter.is_empty();
        let rows: Arc<[explorer::TopFile]> =
            tables::sorted_top_files(report, filter, self.metric, self.top_sort).into();
        let total = slice.size(report, StorageId::ROOT).get(self.metric);
        let on_sort: tables::TopSortFn = {
            let entity = cx.weak_entity();
            Rc::new(move |key, cx: &mut App| {
                let _alive = entity.update(cx, |this, cx| {
                    this.top_sort.toggle(key, this.metric);
                    this.focused_index = None;
                    cx.notify();
                });
            })
        };
        let on_open_file: tables::OpenFileFn = {
            let entity = cx.weak_entity();
            Rc::new(move |abs: PathBuf, cx: &mut App| {
                let _alive = entity.update(cx, |this, cx| this.open_file(&abs, cx));
            })
        };
        let on_row_hover: tables::RowHoverFn = {
            let entity = cx.weak_entity();
            Rc::new(move |ix, entered, cx: &mut App| {
                let _alive = entity.update(cx, |this, cx| this.set_row_hover(ix, entered, cx));
            })
        };
        let status = self.render_top_files_status_bar(&rows, total, cx);
        let table = tables::render_top_files(
            self.state.clone(),
            Arc::clone(report),
            rows,
            total,
            self.metric,
            self.top_sort,
            filtered,
            self.focused_index,
            show_ring,
            &self.top_files_scroll,
            on_sort,
            on_open_file,
            on_row_hover,
            Some(on_clear_filter),
            cx,
        );
        v_flex()
            .size_full()
            .child(div().flex_1().min_h_0().w_full().child(table))
            .child(status)
            .into_any_element()
    }

    fn render_charts_status_bar(
        &self,
        report: &StorageReport,
        slice: &StorageSlice,
        cx: &Context<Self>,
    ) -> impl IntoElement + use<> {
        let theme = cx.theme();
        let palette = StoragePalette::of(cx);
        let id = self.hovered.unwrap_or(self.selected);
        let node = report.node(id);
        let bytes = slice.size(report, id).get(self.metric);
        let parent_total = node
            .parent
            .map_or(bytes, |p| slice.size(report, p).get(self.metric));
        let label = if node.rel_path.is_empty() {
            node.name.to_string()
        } else {
            node.rel_path.to_string()
        };
        let badge = node.flags.label();

        storage_status_bar(
            h_flex()
                .flex_1()
                .min_w_0()
                .gap_2()
                .items_center()
                .child(div().min_w_0().truncate().child(label))
                .when_some(badge, |row, text| {
                    row.child(charts::hidden_tag(text, node.flags.bucket(), &palette, cx))
                }),
            h_flex()
                .flex_shrink_0()
                .gap_2()
                .items_center()
                .font_features(TABULAR_FIGURES.clone())
                .child(div().text_color(theme.foreground).child(format_size(bytes)))
                .child(div().child(fmt_pct(bytes, parent_total))),
            cx,
        )
    }

    fn render_extensions_status_bar(
        &self,
        rows: &[ExtRow],
        total: u64,
        cx: &Context<Self>,
    ) -> impl IntoElement + use<> {
        let theme = cx.theme();
        let active = self
            .hovered_row
            .or(self.focused_index)
            .and_then(|ix| rows.get(ix));
        let (left_text, size_text, pct_text) = if let Some(row) = active {
            let ext = if row.ext.is_empty() {
                "(no ext)".to_owned()
            } else {
                format!(".{}", row.ext)
            };
            let bytes = row.size.get(self.metric);
            (
                format!("{ext} · {}", counted(row.files, "file")),
                format_size(bytes),
                format!("{:.1}%", share_pct(bytes, total)),
            )
        } else {
            let count = counted(rows.len() as u64, "extension");
            let label = if self.selected == StorageId::ROOT {
                count
            } else {
                format!("{} · {count}", self.root_label)
            };
            (label, format_size(total), String::new())
        };

        storage_status_bar(
            div().min_w_0().truncate().child(left_text),
            h_flex()
                .flex_shrink_0()
                .gap_2()
                .items_center()
                .font_features(TABULAR_FIGURES.clone())
                .child(div().text_color(theme.foreground).child(size_text))
                .when(!pct_text.is_empty(), |row| row.child(div().child(pct_text))),
            cx,
        )
    }

    fn render_top_files_status_bar(
        &self,
        rows: &[explorer::TopFile],
        total: u64,
        cx: &Context<Self>,
    ) -> impl IntoElement + use<> {
        let theme = cx.theme();
        let palette = StoragePalette::of(cx);
        let active = self
            .hovered_row
            .or(self.focused_index)
            .and_then(|ix| rows.get(ix));
        if let Some(file) = active {
            let bytes = file.size.get(self.metric);
            storage_status_bar(
                h_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_2()
                    .items_center()
                    .child(div().min_w_0().truncate().child(file.rel_path.to_string()))
                    .when_some(file.flags.label(), |row, text| {
                        row.child(charts::hidden_tag(text, file.flags.bucket(), &palette, cx))
                    }),
                h_flex()
                    .flex_shrink_0()
                    .gap_2()
                    .items_center()
                    .font_features(TABULAR_FIGURES.clone())
                    .child(div().text_color(theme.foreground).child(format_size(bytes)))
                    .child(div().child(format!("{:.1}%", share_pct(bytes, total)))),
                cx,
            )
        } else {
            let shown_bytes: u64 = rows
                .iter()
                .fold(0_u64, |acc, f| acc.saturating_add(f.size.get(self.metric)));
            let count = if rows.len() == 1 {
                "1 file".to_owned()
            } else {
                format!("Top {} files", grouped(rows.len()))
            };
            let label = if self.selected == StorageId::ROOT {
                count
            } else {
                format!("{} · {count}", self.root_label)
            };
            storage_status_bar(
                div().min_w_0().truncate().child(label),
                h_flex()
                    .flex_shrink_0()
                    .gap_2()
                    .items_center()
                    .font_features(TABULAR_FIGURES.clone())
                    .child(
                        div()
                            .text_color(theme.foreground)
                            .child(format_size(shown_bytes)),
                    )
                    .child(div().child(format!("{:.1}%", share_pct(shown_bytes, total)))),
                cx,
            )
        }
    }

    fn render_toolbar(&self, root_stale: bool, cx: &Context<Self>) -> impl IntoElement + use<> {
        let state = self.state.read(cx);
        let total = state
            .current_node()
            .map_or(0, |(e, id)| e.visible_child_count(id));
        let filtered = !self.active_filter().is_empty()
            || state
                .explorer()
                .is_some_and(explorer::Explorer::is_filter_active);
        let count_override = if root_stale {
            "Scanning…".into()
        } else {
            self.toolbar_count()
        };
        let toolbar = folder::Toolbar {
            sort: state.sort(),
            crop: state.tile_crop(),
            count: total,
            count_override: Some(count_override),
            folder: Some(folder::FolderToolbar {
                layout: FolderLayout::Storage,
                total,
                filtered,
                follow: state
                    .can_follow_folder()
                    .then(|| state.is_following_folder()),
            }),
            state: self.state.clone(),
            density: None,
            grouping: None,
        };
        folder::toolbar(toolbar, cx)
    }
    fn render_scanning(label: SharedString, count: String, cx: &App) -> AnyElement {
        let theme = cx.theme();
        v_flex()
            .id("storage-scanning")
            .test_support()
            .flex_1()
            .size_full()
            .items_center()
            .justify_center()
            .gap_3()
            .when(!label.is_empty(), |col| {
                col.child(div().text_sm().text_color(theme.foreground).child(label))
            })
            .child(
                div().w_48().child(
                    Progress::new("storage-scan-progress")
                        .loading(true)
                        .xsmall(),
                ),
            )
            .child(
                div()
                    .text_xs()
                    .font_features(TABULAR_FIGURES.clone())
                    .text_color(theme.muted_foreground)
                    .child(count),
            )
            .into_any_element()
    }

    fn render_empty_or_scanning(&self, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        if let Some(err) = self.error.clone() {
            Empty::new()
                .flex_1()
                .size_full()
                .header(
                    EmptyHeader::new()
                        .media(
                            EmptyMedia::new()
                                .with_variant(EmptyMediaVariant::Icon)
                                .child(Icon::new(Icons::TriangleAlert).text_color(theme.danger)),
                        )
                        .title(EmptyTitle::new().text_color(theme.danger).child(err)),
                )
                .content(
                    EmptyContent::new().child(
                        Button::new("storage-retry")
                            .outline()
                            .small()
                            .label("Retry")
                            .on_click(cx.listener(|this, _, _, cx| this.rescan(cx))),
                    ),
                )
                .into_any_element()
        } else if self.is_waiting_for_a_report() {
            Self::render_scanning(self.root_label.clone(), self.toolbar_count(), cx)
        } else {
            Empty::new()
                .flex_1()
                .size_full()
                .header(
                    EmptyHeader::new()
                        .media(
                            EmptyMedia::new()
                                .with_variant(EmptyMediaVariant::Icon)
                                .child(
                                    Icon::new(Icons::HardDrive).text_color(theme.muted_foreground),
                                ),
                        )
                        .title(EmptyTitle::new().child("Open a folder on disk")),
                )
                .into_any_element()
        }
    }
}

impl Render for StorageView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let bg = cx.theme().background;
        let active_root = current_storage_root(self.state.read(cx));
        let root_stale =
            active_root.is_some() && active_root.as_deref() != self.scan_root.as_deref();
        let toolbar = self.render_toolbar(root_stale, cx);
        let content: AnyElement = if let Some(pending_root) = active_root.filter(|_| root_stale) {
            // Pure read-only guard: never flash the previous folder's charts on the
            // frame between an explorer click and the observer flush.
            Self::render_scanning(file_name(&pending_root), "Scanning…".into(), cx)
        } else if self.error.is_none()
            && let Some(shown) = &self.shown
        {
            let (report, slice) = (Arc::clone(&shown.report), Arc::clone(&shown.slice));
            let filter = shown.filter.clone();
            self.load_tab(cx);
            v_flex()
                .flex_1()
                .min_h_0()
                .w_full()
                .when(
                    self.scan_phase.is_scanning() || self.last_delete_activity.is_some(),
                    |col| {
                        col.child(
                            Progress::new("storage-rescan-progress")
                                .loading(true)
                                .xsmall(),
                        )
                    },
                )
                .child(self.render_controls(&report, &slice, cx))
                .child(self.render_summary(&report, &slice, cx))
                .child(self.render_tabs(cx))
                .child(
                    div()
                        .flex_1()
                        .min_h_0()
                        .w_full()
                        .child(self.render_body(&report, &slice, &filter, window, cx)),
                )
                .into_any_element()
        } else {
            self.render_empty_or_scanning(cx)
        };

        v_flex()
            .id("folder-storage")
            .test_support()
            .role(Role::Region)
            .aria_label("Storage usage")
            .size_full()
            .bg(bg)
            .on_mouse_down(
                gpui_kit::MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    if this.keyboard_ring {
                        this.keyboard_ring = false;
                        cx.notify();
                    }
                }),
            )
            .child(toolbar)
            .child(content)
    }
}

fn render_breadcrumbs_row(
    report: &StorageReport,
    ancestors: &[StorageId],
    parent_id: Option<StorageId>,
    available_px: f32,
    state: &Entity<AppState>,
    entity: &gpui_kit::WeakEntity<StorageView>,
    cx: &App,
) -> impl IntoElement + use<> {
    let theme = cx.theme();
    let names: Vec<&str> = ancestors
        .iter()
        .map(|&id| report.node(id).name.as_ref())
        .collect();
    let collapse = should_collapse_crumbs(&names, available_px);
    let mut items: Vec<AnyElement> = Vec::new();
    if let Some(pid) = parent_id {
        let abs = report.abs_path(pid);
        let nav = entity.clone();
        items.push(
            Button::new("storage-up")
                .ghost()
                .xsmall()
                .compact()
                .icon(Icon::new(Icons::FolderUp).size_3p5())
                .tooltip("Parent folder")
                .accessibility_label("Parent folder")
                .on_click(move |_, _, cx| {
                    let _alive = nav.update(cx, |this, cx| {
                        this.select_node(StorageKind::Dir, &abs, cx);
                    });
                })
                .into_any_element(),
        );
    }

    let push_sep = |out: &mut Vec<AnyElement>| {
        out.push(
            Icon::new(Icons::ChevronRight)
                .size_3()
                .flex_shrink_0()
                .text_color(theme.muted_foreground)
                .into_any_element(),
        );
    };

    if collapse && ancestors.len() >= 4 {
        let len = ancestors.len();
        items.push(render_crumb_item(
            report,
            ancestors[0],
            false,
            state,
            entity,
            cx,
        ));
        push_sep(&mut items);
        items.push(render_crumb_overflow(
            report,
            &ancestors[1..len - 2],
            entity,
        ));
        push_sep(&mut items);
        items.push(render_crumb_item(
            report,
            ancestors[len - 2],
            false,
            state,
            entity,
            cx,
        ));
        push_sep(&mut items);
        items.push(render_crumb_item(
            report,
            ancestors[len - 1],
            true,
            state,
            entity,
            cx,
        ));
    } else {
        let last = ancestors.len().saturating_sub(1);
        for (ix, &id) in ancestors.iter().enumerate() {
            if ix > 0 {
                push_sep(&mut items);
            }
            items.push(render_crumb_item(report, id, ix == last, state, entity, cx));
        }
    }
    h_flex()
        .size_full()
        .min_w_0()
        .items_center()
        .gap_1()
        .children(items)
}

fn render_crumb_item(
    report: &StorageReport,
    id: StorageId,
    is_last: bool,
    state: &Entity<AppState>,
    entity: &gpui_kit::WeakEntity<StorageView>,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    let name = report.node(id).name.to_string();
    let abs = report.abs_path(id);
    let menu_abs = abs.clone();
    let menu_state = state.clone();
    if is_last {
        div()
            .id(("storage-crumb-current", id.index()))
            .test_support()
            .min_w_0()
            .truncate()
            .text_xs()
            .text_color(theme.foreground)
            .child(name)
            .context_menu(move |menu, _, cx| {
                crate::context_menu::build_storage_menu(
                    menu,
                    &menu_state,
                    StorageKind::Dir,
                    menu_abs.clone(),
                    None,
                    cx,
                )
            })
            .into_any_element()
    } else {
        let nav = entity.clone();
        div()
            .id(("storage-crumb", id.index()))
            .test_support()
            .min_w_0()
            .max_w(px(140.))
            .truncate()
            .text_xs()
            .text_color(theme.muted_foreground)
            .cursor_pointer()
            .hover(|s| s.text_color(theme.foreground))
            .on_click(move |_, _, cx| {
                let _alive = nav.update(cx, |this, cx| {
                    this.select_node(StorageKind::Dir, &abs, cx);
                });
            })
            .child(name)
            .context_menu(move |menu, _, cx| {
                crate::context_menu::build_storage_menu(
                    menu,
                    &menu_state,
                    StorageKind::Dir,
                    menu_abs.clone(),
                    None,
                    cx,
                )
            })
            .into_any_element()
    }
}

fn render_crumb_overflow(
    report: &StorageReport,
    middle: &[StorageId],
    entity: &gpui_kit::WeakEntity<StorageView>,
) -> AnyElement {
    let entries: Vec<(String, PathBuf)> = middle
        .iter()
        .map(|&id| (report.node(id).name.to_string(), report.abs_path(id)))
        .collect();
    let nav_entity = entity.clone();
    Button::new("storage-crumb-overflow")
        .ghost()
        .xsmall()
        .compact()
        .icon(Icons::Ellipsis)
        .tooltip("Parent folders")
        .accessibility_label("Parent folders")
        .dropdown_menu_with_anchor(Anchor::TopLeft, move |mut menu, _, _| {
            for (name, abs) in &entries {
                let abs = abs.clone();
                let nav = nav_entity.clone();
                menu = menu.item(
                    PopupMenuItem::new(name.clone())
                        .icon(Icons::Folder)
                        .on_click(move |_, _, cx| {
                            let _alive = nav.update(cx, |this, cx| {
                                this.select_node(StorageKind::Dir, &abs, cx);
                            });
                        }),
                );
            }
            menu
        })
        .into_any_element()
}

fn storage_status_bar(left_flex: impl IntoElement, right: impl IntoElement, cx: &App) -> StatusBar {
    let theme = cx.theme();
    StatusBar::new()
        .flex_shrink_0()
        .h_6()
        .px_3()
        .py_0()
        .border_color(theme.border.opacity(0.6))
        .bg(theme.background)
        .child(left_flex)
        .right(right)
}

fn stat_chip(
    label: &'static str,
    value: String,
    active: bool,
    value_color: gpui_kit::Hsla,
    muted: gpui_kit::Hsla,
) -> impl IntoElement + use<> {
    h_flex()
        .gap_1p5()
        .items_baseline()
        .child(div().text_xs().text_color(muted).child(label))
        .child(
            div()
                .text_xs()
                .font_features(TABULAR_FIGURES.clone())
                .text_color(if active {
                    value_color
                } else {
                    value_color.opacity(0.85)
                })
                .child(value),
        )
}

fn volume_free_colors(
    free_pct: f32,
    palette: &StoragePalette,
    theme: &gpui_kit::component::Theme,
) -> (gpui_kit::Hsla, gpui_kit::Hsla) {
    if free_pct < 5.0 {
        (theme.danger, theme.danger.opacity(0.75))
    } else if free_pct < 15.0 {
        (theme.warning, theme.warning.opacity(0.70))
    } else {
        (palette.free_text, palette.free.opacity(0.55))
    }
}

fn render_volume_strip(
    vol: VolumeInfo,
    root_allocated: u64,
    palette: &StoragePalette,
    cx: &App,
) -> impl IntoElement + use<> {
    let theme = cx.theme();
    let folder_on_vol = root_allocated.min(vol.used());
    let other_used = vol.other_used(folder_on_vol);
    let free = vol.available;
    let free_pct = vol.free_percent();
    let (free_text_color, free_bar_color) = volume_free_colors(free_pct, palette, theme);
    v_flex()
        .id("storage-volume")
        .test_support()
        .w_full()
        .gap_1()
        .pt_1()
        .border_t_1()
        .border_color(theme.border.opacity(0.45))
        .child(
            h_flex()
                .w_full()
                .gap_2()
                .items_center()
                .text_xs()
                .child(
                    Icon::new(Icons::HardDrive)
                        .size_3p5()
                        .text_color(theme.muted_foreground),
                )
                .child(
                    div()
                        .text_color(theme.foreground)
                        .font_features(TABULAR_FIGURES.clone())
                        .child(format!(
                            "{} / {}",
                            format_size(vol.used()),
                            format_size(vol.total)
                        )),
                )
                .child(div().flex_1())
                .child(
                    div()
                        .text_color(free_text_color)
                        .font_features(TABULAR_FIGURES.clone())
                        .child(format!("{} free ({free_pct:.0}%)", format_size(free))),
                ),
        )
        .child(
            h_flex()
                .w_full()
                .h_1p5()
                .rounded_sm()
                .overflow_hidden()
                .bg(theme.muted)
                .children([
                    segment(folder_on_vol, vol.total, palette.visible),
                    segment(other_used, vol.total, palette.other_volume),
                    segment(free, vol.total, free_bar_color),
                ]),
        )
}

fn segment(part: u64, total: u64, color: gpui_kit::Hsla) -> impl IntoElement + use<> {
    #[expect(
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        reason = "segment widths convert u64 byte ratios to flex percentages"
    )]
    let ratio = if total == 0 {
        0.0
    } else {
        (part as f64 / total as f64).clamp(0.0, 1.0) as f32
    };
    div()
        .h_full()
        .w(gpui_kit::relative(ratio))
        .when(part > 0, |bar| bar.min_w(px(2.)))
        .bg(color)
}

#[expect(
    clippy::cast_precision_loss,
    reason = "segment counts and character counts are small UI dimensions"
)]
fn should_collapse_crumbs(names: &[&str], available_px: f32) -> bool {
    if names.len() <= 3 {
        return false;
    }
    if names.len() >= 5 {
        return true;
    }
    let estimated: f32 = names
        .iter()
        .map(|n| n.chars().count() as f32 * 7.2)
        .sum::<f32>()
        + (names.len() - 1) as f32 * 20.0
        + 28.0;
    estimated > available_px
}

fn current_storage_root(state: &AppState) -> Option<PathBuf> {
    if state.stage_view() != crate::StageView::Folder
        || state.folder_layout() != FolderLayout::Storage
    {
        return None;
    }
    let (explorer, id) = state.current_node()?;
    let tree = explorer.tree();
    if !tree.kind(id).is_folder() {
        return None;
    }
    let folder_abs = tree.abs_path(id);
    if !folder_abs.is_absolute() {
        return None;
    }
    Some(
        tree.folder_of(id)
            .map_or(folder_abs, |top| tree.abs_path(top)),
    )
}

fn file_name(path: &Path) -> SharedString {
    path.file_name()
        .unwrap_or(path.as_os_str())
        .to_string_lossy()
        .into_owned()
        .into()
}

fn root_affected(root: &Path, affected: &[PathBuf]) -> bool {
    affected.iter().any(|p| {
        p == root
            || p.starts_with(root)
            || p.parent().is_some_and(|parent| parent.starts_with(root))
    })
}

fn drop_in_background(value: impl Send + 'static, cx: &App) {
    cx.background_spawn(async move { drop(value) }).detach();
}

fn oldest_to_evict(nodes_oldest_first: &[usize]) -> usize {
    let mut nodes = 0;
    let kept = nodes_oldest_first
        .iter()
        .rev()
        .take(REPORT_CACHE_CAP)
        .take_while(|&&count| {
            nodes += count;
            nodes <= CACHED_NODES_CAP
        })
        .count();
    let newest_is_on_screen = 1;
    nodes_oldest_first
        .len()
        .saturating_sub(kept.max(newest_is_on_screen))
}

fn render_no_files(
    why: NoFiles,
    not_indexed: &'static str,
    on_clear_filter: charts::ClearFilterFn,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    let (id, icon, title) = match why {
        NoFiles::NoneMatch => return charts::empty_chart(true, Some(on_clear_filter), cx),
        NoFiles::NotIndexed => (
            "storage-not-indexed",
            Icon::new(Icons::Sparkles).text_color(theme.muted_foreground),
            not_indexed,
        ),
        NoFiles::Unreadable => (
            "storage-index-unreadable",
            Icon::new(Icons::TriangleAlert).text_color(theme.warning),
            "Couldn't read search index",
        ),
    };
    let header = EmptyHeader::new()
        .media(
            EmptyMedia::new()
                .with_variant(EmptyMediaVariant::Icon)
                .child(icon.size_4()),
        )
        .title(EmptyTitle::new().child(title));
    let settings = Button::new("storage-index-settings")
        .outline()
        .small()
        .label("Index Settings…")
        .on_click(|_, window, cx| {
            window.dispatch_action(Box::new(crate::keys::ManageContentSearch), cx);
        });
    div()
        .id(id)
        .test_support()
        .size_full()
        .flex()
        .child(
            Empty::new()
                .header(header)
                .content(EmptyContent::new().child(settings)),
        )
        .into_any_element()
}

#[expect(
    clippy::cast_precision_loss,
    reason = "display percentage formatting over byte counts"
)]
fn fmt_pct(part: u64, total: u64) -> String {
    if total == 0 {
        "0.0%".into()
    } else {
        format!("{:.1}%", (part as f64 / total as f64) * 100.0)
    }
}

fn scanning_label(seen: u64, bytes: u64) -> String {
    if seen == 0 {
        "Scanning…".into()
    } else if bytes > 0 {
        format!(
            "Scanning {} items ({})…",
            grouped(usize::try_from(seen).unwrap_or(usize::MAX)),
            format_size(bytes),
        )
    } else {
        format!(
            "Scanning {} items…",
            grouped(usize::try_from(seen).unwrap_or(usize::MAX))
        )
    }
}

/// The pointer came over `item`, or left it. Moving from one item to the next
/// can tell of the next first, so only the one held is let go. Returns
/// whether that changed anything.
fn point<T: Copy + PartialEq>(held: &mut Option<T>, item: T, entered: bool) -> bool {
    let next = match *held {
        _ if entered => Some(item),
        Some(was) if was == item => None,
        other => other,
    };
    let changed = *held != next;
    *held = next;
    changed
}

/// The node of `to` that `id` is in `from`: the one of its path, or for a
/// group of files, which has none, the one of its folder.
fn same_node(from: &StorageReport, id: StorageId, to: &StorageReport) -> Option<StorageId> {
    let found = to.node_for_abs(&from.abs_path(id))?;
    if from.node(id).kind != StorageKind::FileGroup {
        return Some(found);
    }
    let mut children = to.children(found).iter().copied();
    children.find(|&child| to.node(child).kind == StorageKind::FileGroup)
}

#[cfg(test)]
mod tests {
    use futures::FutureExt as _;
    use gpui_kit::test::TestWindowExt as _;
    use gpui_kit::{AnyWindowHandle, ElementId, TestAppContext};

    use super::*;
    use crate::AppView;
    use crate::commands::params::{StorageChartArg, StorageTabArg};
    use crate::explorer_panel::IndexEvent;
    use crate::testing::{Indexed, along, click_row, node_at};

    pub(super) struct Dashboard {
        pub(super) files: Indexed,
        pub(super) handle: AnyWindowHandle,
        pub(super) view: Entity<AppView>,
        pub(super) storage: Entity<StorageView>,
    }

    impl Dashboard {
        pub(super) fn open(cx: &mut TestAppContext, files: &[(&str, Vec<f32>)]) -> Self {
            Self::open_on(cx, Indexed::new(files))
        }

        pub(super) fn open_on(cx: &mut TestAppContext, files: Indexed) -> Self {
            let (handle, view) = files.open(cx, FolderLayout::Storage);
            let storage =
                cx.read_entity(&view, |v, cx| v.stage_entity().read(cx).storage().clone());
            Self {
                files,
                handle,
                view,
                storage,
            }
        }

        pub(super) fn state<R>(
            &self,
            cx: &mut TestAppContext,
            act: impl FnOnce(&mut AppState, &mut Context<AppState>) -> R,
        ) -> R {
            let state = cx.read_entity(&self.view, |view, _| view.state().clone());
            state.update(cx, act)
        }

        pub(super) fn open_beside(&self, cx: &mut TestAppContext, folder: &Path) {
            self.state(cx, |state, cx| {
                state.open_paths(vec![folder.to_owned()], Vec::new(), cx);
            });
            cx.run_until_parked();
            self.pick(cx, &self.files.root);
        }

        pub(super) fn pick(&self, cx: &mut TestAppContext, folder: &Path) {
            click_row(cx, self.handle, &self.view, folder);
            cx.run_until_parked();
        }

        pub(super) fn draw(&self, cx: &mut TestAppContext) {
            cx.update_window(self.handle, |_, window, cx| window.render_frame(cx))
                .unwrap();
        }

        pub(super) fn settle(&self, cx: &mut TestAppContext) {
            self.draw(cx);
            cx.run_until_parked();
            self.draw(cx);
        }

        pub(super) fn click_tab(&self, cx: &mut TestAppContext, tab: usize) {
            cx.update_window(self.handle, |_, window, cx| {
                window.render_frame(cx);
                window
                    .within("storage-tabs-wrap")
                    .click(ElementId::from(tab), cx);
            })
            .unwrap();
            cx.run_until_parked();
            self.settle(cx);
        }

        pub(super) fn click(&self, cx: &mut TestAppContext, id: &'static str) {
            cx.update_window(self.handle, |_, window, cx| {
                window.render_frame(cx);
                window.click(id, cx);
            })
            .unwrap();
            cx.run_until_parked();
        }

        pub(super) fn shows(&self, cx: &mut TestAppContext, id: impl Into<ElementId>) -> bool {
            let id = id.into();
            cx.update_window(self.handle, |_, window, cx| {
                window.render_frame(cx);
                window.try_find(id).is_some()
            })
            .unwrap()
        }

        pub(super) fn is_ticked(&self, cx: &mut TestAppContext, name: &str) -> bool {
            let node = node_at(cx, &self.view, &self.files.root.join(name));
            self.state(cx, |state, _| {
                let explorer = state.explorer().unwrap();
                explorer.is_selected(explorer.tree().node(node).unwrap())
            })
        }

        pub(super) fn report(&self, cx: &mut TestAppContext) -> Arc<StorageReport> {
            self.update(cx, |storage, _| Arc::clone(storage.report().unwrap()))
        }

        pub(super) fn damage_index(&self) {
            let profile = crate::ModelProfile::BalancedQ8;
            let index =
                crate::search::index_path(self.files.store.path(), profile, &self.files.root);
            std::fs::write(index, "not a database, of any length").unwrap();
        }

        pub(super) fn update<R>(
            &self,
            cx: &mut TestAppContext,
            act: impl FnOnce(&mut StorageView, &mut Context<StorageView>) -> R,
        ) -> R {
            self.storage.update(cx, act)
        }

        fn drill_into(&self, cx: &mut TestAppContext, folder: &str) {
            let abs = self.files.root.join(folder);
            self.update(cx, |storage, cx| {
                storage.select_node(StorageKind::Dir, &abs, cx);
            });
            assert_eq!(self.folder(cx), folder);
        }

        fn set_layout(&self, cx: &mut TestAppContext, layout: FolderLayout) {
            self.view.update(cx, |view, cx| {
                let state = view.state().clone();
                state.update(cx, |state, cx| state.set_folder_layout(layout, cx));
            });
            cx.run_until_parked();
        }

        /// The name of the folder in view.
        fn folder(&self, cx: &mut TestAppContext) -> String {
            cx.read_entity(&self.storage, |storage, _| {
                let report = storage.report().unwrap();
                report.node(storage.selected).rel_path.to_string()
            })
        }
    }

    pub(super) fn text_files() -> [(&'static str, Vec<f32>); 3] {
        [
            ("notes/a.txt", along(0, 1, 1.0)),
            ("notes/b.txt", along(0, 1, 0.99)),
            ("songs/c.txt", along(2, 3, 1.0)),
        ]
    }

    #[gpui_kit::test]
    fn a_tab_asked_for_by_command_opens_as_a_click_opens_it(cx: &mut TestAppContext) {
        type Show = fn(&mut StorageView, &mut Context<StorageView>);
        let commands: [(Show, StorageTab); 2] = [
            (
                |storage, cx| storage.set_chart_from_arg(StorageChartArg::Treemap, cx),
                StorageTab::Charts,
            ),
            (
                |storage, cx| storage.set_tab_from_arg(StorageTabArg::TopFiles, cx),
                StorageTab::TopFiles,
            ),
        ];
        let dashboard = Dashboard::open(cx, &text_files());
        for (show, expected) in commands {
            dashboard.click_tab(cx, 1);
            let mut drawn_again = cx.notifications(&dashboard.storage);
            dashboard.update(cx, |storage, cx| {
                assert_eq!(storage.tab, StorageTab::Extensions);
                storage.focused_index = Some(0);
                storage.hovered_row = Some(0);
                show(storage, cx);
                assert_eq!(storage.tab, expected);
                assert_eq!((storage.focused_index, storage.hovered_row), (None, None));
            });
            assert!(drawn_again.next().now_or_never().is_some(), "{expected:?}");
        }
    }

    #[gpui_kit::test]
    fn one_file_and_one_folder_are_counted_in_the_singular(cx: &mut TestAppContext) {
        let dashboard = Dashboard::open(cx, &[("notes/a.txt", along(0, 1, 1.0))]);
        let count = |cx: &mut TestAppContext| {
            dashboard.settle(cx);
            dashboard.update(cx, |storage, _| storage.toolbar_count())
        };
        assert_eq!(count(cx), "1 file · 1 folder");
        std::fs::write(dashboard.files.root.join("notes/b.txt"), "b").unwrap();
        dashboard.update(cx, |storage, cx| storage.rescan_all_for_mutation(1, cx));
        cx.run_until_parked();
        assert_eq!(count(cx), "2 files · 1 folder");
    }

    #[gpui_kit::test]
    fn leaving_mid_scan_scans_again_on_the_way_back(cx: &mut TestAppContext) {
        let dashboard = Dashboard::open(cx, &text_files());
        dashboard.drill_into(cx, "notes");
        dashboard.update(cx, |storage, cx| {
            storage.rescan(cx);
            storage.on_hidden(cx);
            assert!(!storage.scan_phase.is_scanning());
            storage.sync(cx);
            assert!(storage.scan_phase.is_scanning());
        });
        cx.run_until_parked();
        assert_eq!(dashboard.folder(cx), "notes");
        dashboard.update(cx, |storage, _| {
            assert!(!storage.scan_phase.is_scanning());
            assert_eq!(storage.report().unwrap().node(StorageId::ROOT).files, 3);
        });
    }

    #[gpui_kit::test]
    fn a_change_while_storage_is_hidden_or_scanning_is_scanned_for(cx: &mut TestAppContext) {
        let dashboard = Dashboard::open(cx, &text_files());
        let files = |cx: &mut TestAppContext| {
            dashboard.update(cx, |storage, _| {
                storage.report().unwrap().node(StorageId::ROOT).files
            })
        };
        let changed = LibraryChange::Listed(dashboard.files.root.clone());
        dashboard.drill_into(cx, "notes");
        dashboard.set_layout(cx, FolderLayout::List);
        std::fs::write(dashboard.files.root.join("new.txt"), "new").unwrap();
        dashboard.update(cx, |storage, cx| {
            storage.handle_library_change(&changed, cx);
        });
        cx.run_until_parked();
        assert_eq!(files(cx), 3, "not while it is hidden");
        dashboard.set_layout(cx, FolderLayout::Storage);
        assert_eq!(files(cx), 4);
        assert_eq!(dashboard.folder(cx), "notes", "where it was");

        // The scan under way may have passed the folder already.
        let scans = dashboard.update(cx, |storage, cx| {
            storage.rescan(cx);
            let scans = storage.scan_id;
            storage.handle_library_change(&changed, cx);
            assert_eq!(storage.scan_id, scans, "one at a time");
            scans
        });
        cx.run_until_parked();
        dashboard.update(cx, |storage, _| {
            assert_eq!((storage.scan_id, storage.stale), (scans + 1, false));
        });
    }

    #[gpui_kit::test]
    fn a_change_to_one_folder_says_nothing_of_the_next_ones_report(cx: &mut TestAppContext) {
        let dashboard = Dashboard::open(cx, &text_files());
        let (first, second) = (dashboard.files.root.clone(), tempfile::tempdir().unwrap());
        let second = explorer::canonical(second.path()).unwrap();
        std::fs::create_dir(second.join("inside")).unwrap();
        std::fs::write(second.join("inside/x.txt"), "x").unwrap();
        dashboard.view.update(cx, |view, cx| {
            let state = view.state().clone();
            state.update(cx, |state, cx| {
                state.open_paths(vec![second.clone()], Vec::new(), cx);
            });
        });
        cx.run_until_parked();
        for root in [&second, &first] {
            click_row(cx, dashboard.handle, &dashboard.view, root);
            cx.run_until_parked();
        }
        // The first folder changes while hidden; the second has a report.
        dashboard.set_layout(cx, FolderLayout::List);
        let scans = dashboard.update(cx, |storage, cx| {
            storage.handle_library_change(&LibraryChange::Listed(first.clone()), cx);
            storage.scan_id
        });
        click_row(cx, dashboard.handle, &dashboard.view, &second);
        dashboard.set_layout(cx, FolderLayout::Storage);
        dashboard.update(cx, |storage, _| {
            assert_eq!(storage.scan_root, Some(second));
            assert_eq!(storage.scan_id, scans + 1, "shown, not scanned again");
        });
    }

    #[gpui_kit::test]
    fn what_was_drawn_from_an_earlier_report_finds_its_folder_by_path(cx: &mut TestAppContext) {
        let dashboard = Dashboard::open(cx, &text_files());
        let songs = dashboard.files.root.join("songs");
        // Every folder's number moves on.
        dashboard.files.add(&[("archive/d.txt", along(2, 4, 1.0))]);
        dashboard.update(cx, |storage, cx| {
            let past_the_end = StorageId::new(9_999);
            storage.set_hover(past_the_end, true, cx);
            assert_eq!(storage.hovered, None);
            storage.rescan(cx);
        });
        cx.run_until_parked();
        dashboard.update(cx, |storage, cx| {
            storage.select_node(StorageKind::Dir, &songs, cx);
        });
        assert_eq!(dashboard.folder(cx), "songs");
        dashboard.update(cx, |storage, cx| {
            storage.select_node(StorageKind::Dir, &songs.join("gone"), cx);
        });
        assert_eq!(dashboard.folder(cx), "songs", "no such folder now");
    }

    #[gpui_kit::test]
    fn a_group_pointed_at_stays_pointed_at_through_a_scan(cx: &mut TestAppContext) {
        let names: Vec<String> = (0..20).map(|n| format!("many/{n:02}.txt")).collect();
        let files: Vec<_> = names
            .iter()
            .map(|name| (name.as_str(), along(0, 1, 1.0)))
            .collect();
        let dashboard = Dashboard::open(cx, &files);
        let hovered = |storage: &StorageView| {
            let report = storage.report().unwrap();
            storage.hovered.map(|id| report.node(id).kind)
        };
        dashboard.update(cx, |storage, cx| {
            let report = Arc::clone(storage.report().unwrap());
            let mut ids = (0..20).map(StorageId::new);
            let group = ids.find(|&id| report.node(id).kind == StorageKind::FileGroup);
            storage.set_hover(group.unwrap(), true, cx);
            storage.report_arrived(Arc::new(StorageReport::clone(&report)), true, cx);
            assert_eq!(hovered(storage), Some(StorageKind::FileGroup));
        });
    }

    #[test]
    fn leaving_one_item_after_entering_the_next_keeps_the_next() {
        let mut held = None;
        assert!(point(&mut held, 1, true));
        assert!(point(&mut held, 2, true));
        assert!(!point(&mut held, 1, false));
        assert_eq!(held, Some(2));
        assert!(point(&mut held, 2, false));
        assert_eq!(held, None);
    }

    #[gpui_kit::test]
    fn duplicates_hold_only_the_groups_of_the_folder_in_view(cx: &mut TestAppContext) {
        let dashboard = Dashboard::open(cx, &text_files());
        let groups = |cx: &mut TestAppContext| {
            dashboard.update(cx, |storage, _| storage.duplicates.groups.len())
        };
        dashboard.click_tab(cx, 3);
        assert_eq!(groups(cx), 1);
        // Files of the same folder, indexed again: the group stays meanwhile.
        dashboard.update(cx, |storage, cx| {
            storage.handle_index_event(&IndexEvent::IndexMoved, cx);
        });
        assert_eq!(groups(cx), 1);
        click_row(
            cx,
            dashboard.handle,
            &dashboard.view,
            &dashboard.files.root.join("songs"),
        );
        assert_eq!(groups(cx), 0, "before the new ones are found");
        cx.run_until_parked();
        assert_eq!(groups(cx), 0);
    }

    #[gpui_kit::test]
    fn the_index_is_filtered_by_folder_names_too(cx: &mut TestAppContext) {
        let dashboard = Dashboard::open(cx, &text_files());
        let mut found = |text: &str| {
            dashboard.view.update(cx, |view, cx| {
                let state = view.state().clone();
                state.update(cx, |state, cx| state.set_query(text, cx));
            });
            let files = dashboard.update(cx, |storage, cx| storage.indexed_files(cx));
            let store = dashboard.files.store.path();
            files
                .unwrap()
                .load(Some(store), None)
                .map_or(0, |found| found.len())
        };
        assert_eq!([found(""), found("notes"), found("notes b.txt")], [3, 2, 1]);
        assert_eq!([found("-notes"), found("a.txt songs")], [1, 0]);
    }

    #[gpui_kit::test]
    fn the_topics_are_found_once_for_each_change(cx: &mut TestAppContext) {
        let dashboard = Dashboard::open(cx, &text_files());
        let draw = |cx: &mut TestAppContext| {
            cx.update_window(dashboard.handle, |_, window, cx| {
                gpui_kit::test::TestWindowExt::render_frame(window, cx);
            })
            .unwrap();
            cx.run_until_parked();
        };
        let tiles = |cx: &mut TestAppContext| {
            dashboard.update(cx, |storage, _| Arc::clone(storage.topics.tiles_drawn()))
        };
        dashboard.update(cx, |storage, cx| {
            storage.treemap_grouping = TreemapGrouping::ByTopic;
            cx.notify();
        });
        draw(cx);
        draw(cx);
        let before = tiles(cx);
        assert!(before.iter().any(|tile| !tile.is_unindexed));
        dashboard.update(cx, |storage, cx| {
            storage.topics.hovered_topic = Some(0);
            cx.notify();
        });
        draw(cx);
        assert!(Arc::ptr_eq(&before, &tiles(cx)), "the pointer moved");
        dashboard.update(cx, |storage, cx| {
            storage.metric = SizeMetric::Logical;
            cx.notify();
        });
        draw(cx);
        assert!(!Arc::ptr_eq(&before, &tiles(cx)));
    }

    #[gpui_kit::test]
    fn new_topics_are_found_after_the_frame_that_asks_for_them(cx: &mut TestAppContext) {
        let dashboard = Dashboard::open(cx, &text_files());
        let tiles = |cx: &mut TestAppContext| {
            dashboard.update(cx, |storage, _| Arc::clone(storage.topics.tiles_drawn()))
        };
        dashboard.click(cx, "treemap-by-topic");
        let before = tiles(cx);
        dashboard.update(cx, |storage, cx| {
            storage.set_metric(SizeMetric::Logical, cx);
        });
        dashboard.draw(cx);
        assert!(Arc::ptr_eq(&before, &tiles(cx)), "the last ones stay up");
        cx.run_until_parked();
        assert!(!Arc::ptr_eq(&before, &tiles(cx)));
    }

    #[gpui_kit::test]
    fn a_folder_with_no_index_is_not_said_to_hold_no_duplicates(cx: &mut TestAppContext) {
        let files = Indexed::new(&[]);
        std::fs::write(files.root.join("a.txt"), "a").unwrap();
        let dashboard = Dashboard::open_on(cx, files);
        dashboard.click_tab(cx, 3);
        assert!(!dashboard.shows(cx, "duplicates-empty"));
        assert!(dashboard.shows(cx, "storage-not-indexed"));
        dashboard.click_tab(cx, 0);
        dashboard.click(cx, "treemap-by-topic");
        dashboard.settle(cx);
        assert!(dashboard.shows(cx, "storage-not-indexed"));
    }

    #[gpui_kit::test]
    fn an_index_that_cannot_be_read_says_so_in_every_tab_that_reads_it(cx: &mut TestAppContext) {
        let dashboard = Dashboard::open(cx, &text_files());
        let second = tempfile::tempdir().unwrap();
        dashboard.open_beside(cx, second.path());
        dashboard.damage_index();
        for tab in [3, 4] {
            dashboard.click_tab(cx, tab);
            assert!(dashboard.shows(cx, "storage-index-unreadable"), "tab {tab}");
        }
        dashboard.click_tab(cx, 0);
        dashboard.click(cx, "treemap-by-topic");
        dashboard.settle(cx);
        assert!(dashboard.shows(cx, "storage-index-unreadable"));
    }

    #[gpui_kit::test]
    fn a_filter_is_worked_out_after_the_frame_that_asks_for_it(cx: &mut TestAppContext) {
        let dashboard = Dashboard::open(cx, &text_files());
        let total = |cx: &mut TestAppContext| {
            dashboard.update(cx, |storage, _| {
                let shown = storage.shown.as_ref().unwrap();
                shown.slice.size(&shown.report, StorageId::ROOT).logical
            })
        };
        assert_eq!(total(cx), 15);
        dashboard.state(cx, |state, cx| state.set_kind(KindFilter::Images, cx));
        assert_eq!(total(cx), 15, "what was there stays up");
        cx.run_until_parked();
        assert_eq!(total(cx), 0);
        dashboard.state(cx, |state, cx| state.set_kind(KindFilter::All, cx));
        assert_eq!(total(cx), 15, "nothing to work out");
    }

    #[gpui_kit::test]
    fn the_newest_report_shows_under_the_newest_filter_in_every_order(cx: &mut TestAppContext) {
        #[derive(Clone, Copy, Debug)]
        enum Step {
            Kind(KindFilter),
            Report,
        }
        let steps = [
            Step::Kind(KindFilter::Images),
            Step::Kind(KindFilter::Text),
            Step::Kind(KindFilter::All),
            Step::Report,
        ];
        let dashboard = Dashboard::open(cx, &text_files());
        let mut orders = 0;
        for order in 0..4_usize.pow(4) {
            let order = [order / 64, order / 16 % 4, order / 4 % 4, order % 4];
            if !(0..4).all(|step| order.contains(&step)) {
                continue;
            }
            for pauses in 0..8 {
                let mut newest = dashboard.report(cx);
                for (at, step) in order.into_iter().enumerate() {
                    match steps[step] {
                        Step::Kind(kind) => dashboard.update(cx, |storage, cx| {
                            storage.last_filter.kind = kind;
                            storage.filter_changed(cx);
                        }),
                        Step::Report => {
                            newest = Arc::new(StorageReport::clone(&newest));
                            let report = Arc::clone(&newest);
                            dashboard.update(cx, |storage, cx| {
                                storage.report_arrived(report, true, cx);
                            });
                        }
                    }
                    if pauses >> at & 1 == 1 {
                        cx.run_until_parked();
                    }
                }
                cx.run_until_parked();
                orders += 1;
                let order = order.map(|step| steps[step]);
                dashboard.update(cx, |storage, _| {
                    let shown = storage.shown.as_ref().unwrap();
                    let told = format!("{order:?}, pauses {pauses:03b}");
                    assert!(Arc::ptr_eq(&shown.report, &newest), "{told}");
                    assert_eq!(shown.filter, storage.active_filter(), "{told}");
                    let afresh = newest.slice(&shown.filter).size(&newest, StorageId::ROOT);
                    assert_eq!(shown.slice.size(&newest, StorageId::ROOT), afresh, "{told}");
                });
            }
        }
        assert_eq!(orders, 24 * 8);
    }

    #[gpui_kit::test]
    fn a_refresh_shows_no_report_that_is_not_whole(cx: &mut TestAppContext) {
        let dashboard = Dashboard::open(cx, &text_files());
        let (root, elsewhere) = (&dashboard.files.root, tempfile::tempdir().unwrap());
        let (notes, away) = (root.join("notes"), elsewhere.path().join("notes"));
        std::fs::rename(&notes, &away).unwrap();
        let partial = explorer::scan_storage(root, &AtomicBool::new(false), None).unwrap();
        std::fs::rename(&away, &notes).unwrap();
        let seen = StorageProgress {
            items_seen: 1,
            ..StorageProgress::default()
        };
        let files = |storage: &StorageView| storage.report().unwrap().node(StorageId::ROOT).files;

        dashboard.drill_into(cx, "notes");
        dashboard.update(cx, |storage, cx| {
            storage.rescan(cx);
            storage.snapshot_arrived(partial.clone(), seen, cx);
            assert_eq!((files(storage), storage.live_progress), (3, seen));
        });
        assert_eq!(dashboard.folder(cx), "notes");

        dashboard.update(cx, |storage, cx| {
            storage.forget_report(cx);
            storage.start_scan(root.clone(), Some(notes), cx);
            storage.snapshot_arrived(partial.clone(), seen, cx);
            assert_eq!(files(storage), 1, "the first scan shows what it has");
            storage.on_hidden(cx);
            storage.sync(cx);
            assert_eq!(storage.scan_phase, ScanPhase::Initial);
        });
        cx.run_until_parked();
        assert_eq!(dashboard.folder(cx), "notes");
    }

    #[gpui_kit::test]
    fn leaving_storage_ends_its_searches_and_coming_back_starts_them_again(
        cx: &mut TestAppContext,
    ) {
        let dashboard = Dashboard::open(cx, &text_files());
        dashboard.update(cx, |storage, cx| {
            storage.tab = StorageTab::Duplicates;
            cx.notify();
        });
        let stop = dashboard.update(cx, |storage, cx| {
            let stop = storage.duplicates.search_stop().unwrap();
            assert!(!stop.load(Ordering::Relaxed));
            storage.on_hidden(cx);
            stop
        });
        assert!(stop.load(Ordering::Relaxed));
        cx.run_until_parked();
        dashboard.update(cx, |storage, _| {
            assert_eq!(storage.duplicates.groups, []);
        });
        dashboard.settle(cx);
        dashboard.update(cx, |storage, _| {
            assert_eq!(storage.duplicates.groups.len(), 1);
        });
    }

    #[test]
    fn the_cache_holds_a_few_reports_of_bounded_size() {
        assert_eq!(oldest_to_evict(&[]), 0);
        assert_eq!(oldest_to_evict(&[10; REPORT_CACHE_CAP]), 0);
        assert_eq!(oldest_to_evict(&[10; REPORT_CACHE_CAP + 1]), 1);
        assert_eq!(oldest_to_evict(&[CACHED_NODES_CAP, 10, 10]), 1);
        assert_eq!(oldest_to_evict(&[10, 10, CACHED_NODES_CAP + 1]), 2);
        assert_eq!(oldest_to_evict(&[CACHED_NODES_CAP + 1]), 0);
    }

    #[gpui_kit::test]
    fn the_top_folder_picked_during_a_scan_is_not_left_again(cx: &mut TestAppContext) {
        let dashboard = Dashboard::open(cx, &text_files());
        let whole = Arc::new(StorageReport::clone(&dashboard.report(cx)));
        let notes = dashboard.files.root.join("notes");
        dashboard.update(cx, |storage, cx| {
            storage.rescan(cx);
            storage.target_path = Some(notes.clone());
            storage.last_explorer_target = Some(notes);
            storage.sync(cx);
            storage.report_arrived(whole, true, cx);
        });
        assert_eq!(dashboard.folder(cx), "");
    }

    #[gpui_kit::test]
    fn the_keyboards_row_is_the_same_item_after_the_order_changes(cx: &mut TestAppContext) {
        let dashboard = Dashboard::open(cx, &text_files());
        let songs = dashboard.files.root.join("songs");
        std::fs::write(songs.join("c.txt"), vec![b'c'; 4_000]).unwrap();
        dashboard.update(cx, StorageView::rescan);
        cx.run_until_parked();
        let pointed = |cx: &mut TestAppContext| {
            dashboard.update(cx, |storage, _| {
                (storage.focused_index, storage.pointed_path())
            })
        };
        dashboard.update(cx, |storage, cx| storage.move_focus(Motion::Last, cx));
        assert_eq!(pointed(cx), (Some(1), Some(songs.clone())));
        dashboard.click(cx, "metric-logical");
        assert_eq!(pointed(cx), (Some(0), Some(songs.clone())));

        std::fs::create_dir(dashboard.files.root.join("albums")).unwrap();
        std::fs::write(
            dashboard.files.root.join("albums/big.txt"),
            vec![b'a'; 90_000],
        )
        .unwrap();
        dashboard.update(cx, StorageView::rescan);
        cx.run_until_parked();
        assert_eq!(pointed(cx), (Some(1), Some(songs)));

        dashboard.state(cx, |state, cx| state.set_query("notes", cx));
        cx.run_until_parked();
        dashboard.update(cx, |storage, _| {
            assert_eq!((storage.focused_index, storage.hovered), (None, None));
        });
    }

    #[gpui_kit::test]
    fn keys_leave_a_breakdown_that_is_not_on_screen_alone(cx: &mut TestAppContext) {
        let dashboard = Dashboard::open(cx, &text_files());
        dashboard.update(cx, |storage, cx| {
            storage.treemap_grouping = TreemapGrouping::ByTopic;
            storage.move_focus(Motion::Down(1), cx);
            assert_eq!(storage.focused_index, None);
            storage.focused_index = Some(0);
            assert_eq!(storage.pointed_path(), Some(dashboard.files.root.clone()));
            storage.open_focused(cx);
        });
        assert_eq!(dashboard.folder(cx), "", "still the whole folder");
    }

    #[test]
    fn a_file_the_report_folds_away_keeps_its_bucket() {
        let dir = tempfile::tempdir().unwrap();
        let root = explorer::canonical(dir.path()).unwrap();
        std::fs::create_dir(root.join(".git")).unwrap();
        std::fs::write(root.join(".gitignore"), "*.bak.png\n").unwrap();
        for ix in 0..20 {
            std::fs::write(root.join(format!("large_{ix}.png")), [0; 256]).unwrap();
        }
        std::fs::write(root.join("a.bak.png"), "a").unwrap();
        std::fs::write(root.join("a.png"), "a").unwrap();
        let report = explorer::scan_storage(&root, &AtomicBool::new(false), None).unwrap();
        let bucket = |name: &str| bucket_of_path(Some(&report), &root, &root.join(name));
        for folded in ["a.bak.png", "a.png"] {
            assert_eq!(report.node_for_abs(&root.join(folded)), None);
        }
        assert_eq!(bucket("a.bak.png"), HiddenBucket::Ignored);
        assert_eq!(bucket("a.png"), HiddenBucket::Visible);
        assert_eq!(bucket("large_0.png"), HiddenBucket::Visible);
    }

    #[test]
    fn bucket_of_path_detects_git_and_dot_ancestors_without_report() {
        let root = Path::new("/tmp/project");
        assert_eq!(
            bucket_of_path(None, root, Path::new("/tmp/project/.git/objects/aa")),
            HiddenBucket::Git
        );
        assert_eq!(
            bucket_of_path(None, root, Path::new("/tmp/project/.cache/thumbs/a.png")),
            HiddenBucket::Dotfile
        );
        assert_eq!(
            bucket_of_path(None, root, Path::new("/tmp/project/src/main.rs")),
            HiddenBucket::Visible
        );
    }

    #[gpui_kit::test]
    fn optimistic_deletion_prunes_storage_and_duplicates_immediately_and_rolls_back(
        cx: &mut TestAppContext,
    ) {
        let dashboard = Dashboard::open(cx, &text_files());
        let notes = dashboard.files.root.join("notes");
        let a_file = notes.join("a.txt");
        let b_file = notes.join("b.txt");
        dashboard.drill_into(cx, "notes");
        let scans_before = dashboard.update(cx, |s, _| s.scan_id);

        let op_id = dashboard.state(cx, |state, cx| {
            state.begin_optimistic_delete(vec![notes.clone()], crate::state::DeleteVerb::Trash, cx)
        });
        dashboard.draw(cx);
        assert_eq!(dashboard.folder(cx), "", "stepped up to surviving parent");
        dashboard.update(cx, |storage, _| {
            assert_eq!(storage.scan_id, scans_before, "pruned without disk scan");
            let report = storage.report().unwrap();
            assert_eq!(report.node(StorageId::ROOT).files, 1);
            assert_eq!(report.node_for_abs(&notes), None);
            assert_eq!(storage.last_delete_activity, None);
        });
        assert!(!dashboard.shows(cx, "storage-rescan-progress"));

        cx.executor().advance_clock(crate::state::SLOW_DELETE);
        cx.run_until_parked();
        dashboard.draw(cx);
        dashboard.update(cx, |storage, _| {
            assert_eq!(
                storage.last_delete_activity.as_deref(),
                Some("Moving 'notes' to Trash…")
            );
            assert!(storage.toolbar_count().contains("Moving 'notes' to Trash…"));
        });
        assert!(dashboard.shows(cx, "storage-rescan-progress"));

        dashboard.state(cx, |state, cx| {
            state.commit_optimistic_delete(op_id, &[], &[], cx);
        });
        dashboard.draw(cx);
        dashboard.update(cx, |storage, _| {
            assert_eq!(storage.scan_id, scans_before, "rollback used base report");
            let report = storage.report().unwrap();
            assert_eq!(report.node(StorageId::ROOT).files, 3);
            assert!(report.node_for_abs(&notes).is_some());
            assert_eq!(storage.last_delete_activity, None);
        });

        dashboard.click_tab(cx, 3);
        dashboard.update(cx, |storage, _| {
            assert_eq!(storage.duplicates.groups.len(), 1);
        });
        let dup_op = dashboard.state(cx, |state, cx| {
            state.begin_optimistic_delete(vec![b_file.clone()], crate::state::DeleteVerb::Trash, cx)
        });
        dashboard.draw(cx);
        dashboard.update(cx, |storage, _| {
            assert_eq!(storage.duplicates.groups.len(), 0);
        });
        dashboard.state(cx, |state, cx| {
            state.commit_optimistic_delete(dup_op, &[], &[], cx);
        });
        dashboard.settle(cx);
        dashboard.update(cx, |storage, _| {
            assert_eq!(storage.duplicates.groups.len(), 1);
            assert!(storage.report().unwrap().node_for_abs(&a_file).is_some());
        });
    }

    #[gpui_kit::test]
    fn committed_delete_stays_pruned_if_explorer_finishes_before_storage_and_runs_one_rescan(
        cx: &mut TestAppContext,
    ) {
        let trash = tempfile::tempdir().unwrap();
        let files = Indexed::new(&text_files());
        let session = crate::Session {
            search_dir: Some(files.store.path().to_owned()),
            folder_layout: FolderLayout::Storage,
            trash_backend: crate::TrashBackend::Directory(trash.path().to_owned()),
            ..crate::Session::default()
        };
        let (handle, view) = crate::testing::open_app(cx, files.root.clone(), session);
        let storage = cx.read_entity(&view, |v, cx| v.stage_entity().read(cx).storage().clone());
        let root_row = cx.read_entity(&view, |v, cx| {
            v.state().read(cx).explorer().unwrap().rows()[0].index()
        });
        cx.update_window(handle, |_, w, cx| {
            w.render_frame(cx);
            w.click(("row", root_row), cx);
        })
        .unwrap();
        cx.run_until_parked();

        let scans_before = cx.read_entity(&storage, |s, _| s.scan_id);
        let target = files.root.join("songs/c.txt");
        let state = cx.read_entity(&view, |v, _| v.state().clone());
        state.update(cx, |_, cx| {
            AppState::request_file_op(crate::state::FileOpRequest::Trash(vec![target.clone()]), cx);
        });
        cx.run_until_parked();
        cx.update_window(handle, |_, w, cx| w.render_frame(cx))
            .unwrap();
        cx.run_until_parked();

        assert!(!target.exists());
        cx.read_entity(&storage, |s, _| {
            assert_eq!(
                s.scan_id,
                scans_before + 1,
                "single Storage rescan without duplicate Listed rescan"
            );
            assert_eq!(s.report().unwrap().node(StorageId::ROOT).files, 2);
            assert_eq!(s.report().unwrap().node_for_abs(&target), None);
        });
    }

    #[gpui_kit::test]
    fn volume_free_colors_reflect_disk_pressure_thresholds(cx: &mut TestAppContext) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::init(cx);
            let theme = cx.theme();
            let palette = StoragePalette::of(cx);
            assert_eq!(volume_free_colors(2.0, &palette, theme).0, theme.danger);
            assert_eq!(volume_free_colors(10.0, &palette, theme).0, theme.warning);
            assert_eq!(
                volume_free_colors(35.0, &palette, theme).0,
                palette.free_text
            );
        });
    }
}
